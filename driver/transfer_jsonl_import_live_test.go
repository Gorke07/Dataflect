package main

import (
	"bytes"
	"context"
	"crypto/rand"
	"database/sql"
	"fmt"
	"os"
	"slices"
	"strings"
	"testing"
	"time"
)

func TestJSONLImportOnServerFixtures(t *testing.T) {
	for _, fixture := range []struct{ engine, portVariable, passwordVariable string }{
		{"postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD"},
		{"mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD"},
	} {
		t.Run(fixture.engine, func(t *testing.T) {
			config := catalogFixture(t, fixture.engine, fixture.portVariable, fixture.passwordVariable)
			t.Chdir(t.TempDir())
			db := catalogConnection(t, config)
			engine, schema := config.Engine, config.Database
			binaryType, wideType, timestampType := "BLOB", "BIGINT UNSIGNED", "DATETIME(6)"
			wide, timestamp := "18446744073709551615", "2025-07-01 13:14:15.000006"
			if engine == "postgres" {
				schema = "public"
				binaryType, wideType, timestampType = "BYTEA", "BIGINT", "TIMESTAMPTZ"
				wide, timestamp = "9223372036854775807", "2025-07-01T13:14:15.000006Z"
			}
			item := object{Schema: schema, Name: "jsonl_import_" + strings.ToLower(rand.Text()), Kind: "table"}
			table := qualified(engine, item)
			ddl := fmt.Sprintf(`CREATE TABLE %s (id INTEGER PRIMARY KEY, amount DECIMAL(50,20) NOT NULL,
				wide_value %s NOT NULL, payload %s, note TEXT, enabled BOOLEAN NOT NULL, observed %s NOT NULL)`,
				table, wideType, binaryType, timestampType)
			if engine == "mysql" {
				ddl += " ENGINE=InnoDB"
			}
			catalogExec(t, db, ddl)
			t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+table) })

			const exact = "123456789012345678901234567890.12345678998765432100"
			first := fmt.Sprintf(`{"id":1,"amount":%s,"wide_value":%s,"payload":{"$binary":"AP8="},"note":null,"enabled":true,"observed":%q}`,
				exact, wide, timestamp)
			second := fmt.Sprintf(`{"observed":%q,"enabled":false,"note":"","payload":{"$binary":""},"wide_value":%s,"amount":%s,"id":2}`,
				timestamp, wide, exact)
			const path = "rows.jsonl"
			write := func(t *testing.T, lines ...string) {
				t.Helper()
				if err := os.WriteFile(path, []byte(strings.Join(lines, "\n")+"\n"), 0600); err != nil {
					t.Fatal(err)
				}
			}
			base := request{
				Source: config, Object: item, Operation: "preview-import-jsonl",
				Transfer: transferRequest{Path: path},
			}
			preview := func(t *testing.T, req request, count int) request {
				t.Helper()
				result := assertExecute(t, req).Transfer
				if result == nil || result.Rows != count || len(result.Digest) != 64 || result.Preview == nil {
					t.Fatalf("incomplete import preview: %+v", result)
				}
				if !slices.Equal(result.Fields, []string{"id", "amount", "wide_value", "payload", "note", "enabled", "observed"}) {
					t.Fatalf("preview changed first-record field order: %+v", result.Fields)
				}
				req.Operation = "import-jsonl"
				req.Transfer.ReviewedDigest = result.Digest
				return req
			}
			count := func(t *testing.T, want int) {
				t.Helper()
				var rows int
				if err := db.QueryRow("SELECT COUNT(*) FROM " + table).Scan(&rows); err != nil || rows != want {
					t.Fatalf("destination contains %d rows, want %d (%v)", rows, want, err)
				}
			}

			write(t, first, second)
			apply := preview(t, base, 2)
			count(t, 0)
			readOnly := apply
			readOnly.Source.ReadOnly = true
			if result, err := execute(context.Background(), readOnly); err == nil || result.Transfer != nil || !strings.Contains(strings.ToLower(err.Error()), "read-only") {
				t.Fatalf("read-only connection applied JSON Lines: %+v (%v)", result, err)
			}
			count(t, 0)
			write(t, strings.Replace(first, `"id":1`, `"id":4`, 1), second)
			if result, err := execute(context.Background(), apply); err == nil || result.Transfer != nil || !strings.Contains(err.Error(), "changed after review") {
				t.Fatalf("changed file accepted: %+v (%v)", result, err)
			}
			count(t, 0)

			write(t, first, second)
			schemaReview := preview(t, base, 2)
			catalogExec(t, db, "ALTER TABLE "+table+" ADD COLUMN revision TEXT")
			if result, err := execute(context.Background(), schemaReview); err == nil || result.Transfer != nil || !strings.Contains(err.Error(), "changed after review") {
				t.Fatalf("changed destination schema accepted: %+v (%v)", result, err)
			}
			count(t, 0)

			applied := assertExecute(t, preview(t, base, 2)).Transfer
			if applied == nil || applied.Rows != 2 {
				t.Fatalf("reviewed import did not insert both rows: %+v", applied)
			}
			count(t, 2)
			for id := 1; id <= 2; id++ {
				var amount, storedWide string
				var note sql.NullString
				var raw []byte
				var binaryNull, enabled bool
				var observed any
				statement := "SELECT amount,wide_value,payload,payload IS NULL,note,enabled,observed FROM " + table + " WHERE id=" + fmt.Sprint(id)
				if err := db.QueryRow(statement).Scan(&amount, &storedWide, &raw, &binaryNull, &note, &enabled, &observed); err != nil {
					t.Fatal(err)
				}
				if amount != exact || storedWide != wide {
					t.Errorf("row %d lost numeric precision: %q, %q", id, amount, storedWide)
				}
				if binaryNull || (id == 1 && !bytes.Equal(raw, []byte{0, 255})) || (id == 2 && len(raw) != 0) {
					t.Errorf("row %d lost binary or empty-binary identity: %v (NULL=%v)", id, raw, binaryNull)
				}
				if note.Valid != (id == 2) || note.String != "" || enabled != (id == 1) {
					t.Errorf("row %d lost NULL/empty or bool identity: %+v, %v", id, note, enabled)
				}
				if engine == "postgres" {
					instant, ok := observed.(time.Time)
					if !ok || !instant.Equal(time.Date(2025, 7, 1, 13, 14, 15, 6000, time.UTC)) {
						t.Errorf("PostgreSQL timestamp lost its instant: %#v", observed)
					}
				} else if value, ok := observed.([]byte); !ok || string(value) != timestamp {
					t.Errorf("MySQL timestamp changed: %#v", observed)
				}
			}

			fresh := strings.Replace(first, `"id":1`, `"id":3`, 1)
			write(t, fresh, first)
			rollback := preview(t, base, 2)
			result, err := execute(context.Background(), rollback)
			if err == nil || result.Transfer != nil || !strings.Contains(err.Error(), "row 2") {
				t.Fatalf("late constraint violation applied: %+v (%v)", result, err)
			}
			count(t, 2)
			var after int
			if err := db.QueryRow("SELECT COUNT(*) FROM " + table + " WHERE id=3").Scan(&after); err != nil || after != 0 {
				t.Fatalf("first row of failing import escaped rollback: %d (%v)", after, err)
			}

			t.Run("preview rejects repeated keys and inconsistent fields", func(t *testing.T) {
				for _, badLine := range []string{
					`{"id":3,` + fresh[1:],
					strings.Replace(second, `"id":2`, `"unknown_key":2`, 1),
					`[` + second + `]`,
				} {
					write(t, fresh, badLine)
					result, err := execute(context.Background(), base)
					if err == nil || result.Transfer != nil || !strings.Contains(err.Error(), "row 2") {
						t.Fatalf("unexpected preview for invalid second row: %+v (%v)", result, err)
					}
				}
				count(t, 2)
			})

			t.Run("server denies insert to a SELECT-only login", func(t *testing.T) {
				readerPrefix := "DATAFLECT_DB_TEST_" + strings.ToUpper(engine) + "_RELATIONSHIP_READER_"
				user := os.Getenv(readerPrefix + "USER")
				if user == "" {
					t.Skip("requires a dedicated restricted reader login")
				}
				grantee := quote(engine, user)
				if engine == "mysql" {
					grantee += "@'%'"
				}
				catalogExec(t, db, "GRANT SELECT ON "+table+" TO "+grantee)
				t.Cleanup(func() { catalogExec(t, db, "REVOKE SELECT ON "+table+" FROM "+grantee) })
				write(t, fresh)
				reader := base
				reader.Source.User, reader.Source.Password = user, os.Getenv(readerPrefix+"PASSWORD")
				result, err := execute(context.Background(), preview(t, reader, 1))
				if err == nil || result.Transfer != nil || !strings.Contains(strings.ToLower(err.Error()), "denied") {
					t.Fatalf("SELECT-only role imported a row: %+v (%v)", result, err)
				}
				count(t, 2)
			})
		})
	}
}
