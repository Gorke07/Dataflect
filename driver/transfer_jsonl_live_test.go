package main

import (
	"context"
	"crypto/rand"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"strings"
	"testing"
	"time"
)

func TestJSONLTransferOnServerFixtures(t *testing.T) {
	for _, fixture := range []struct{ engine, portVariable string }{
		{"postgres", "DATAFLECT_DB_TEST_POSTGRES_PORT"},
		{"mysql", "DATAFLECT_DB_TEST_MYSQL_PORT"},
	} {
		t.Run(fixture.engine, func(t *testing.T) {
			config := tlsFixture(t, fixture.engine, fixture.portVariable)
			t.Chdir(t.TempDir())
			db, err := connect(config, "objects")
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { db.Close() })
			engine, schema := config.Engine, config.Database
			boolType, bytesType, timestampType, wideType := "BOOLEAN", "BLOB", "DATETIME(6)", "BIGINT UNSIGNED"
			binary, timestamp := "x'00ff'", "2025-07-01 13:14:15.000006"
			wantBool, wantWide := "1", "18446744073709551615"
			if engine == "postgres" {
				schema = "public"
				bytesType, timestampType, wideType = "BYTEA", "TIMESTAMPTZ", "BIGINT"
				binary, timestamp = "decode('00ff','hex')", timestamp+"+00"
				wantBool, wantWide = "true", "9223372036854775807"
			}
			item := object{Schema: schema, Name: "jsonl_" + strings.ToLower(rand.Text()), Kind: "table"}
			table := qualified(engine, item)
			catalogExec(t, db, fmt.Sprintf(`CREATE TABLE %s (
				id INT PRIMARY KEY, exact_num DECIMAL(50,20), flag_value %s, raw_bytes %s,
				event_time %s, payload JSON, wide_value %s, note TEXT)`, table, boolType, bytesType, timestampType, wideType))
			t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+table) })
			const exact = "123456789012345678901234567890.12345678998765432100"
			for index, note := range []string{"NULL", "'kept'", "''"} {
				catalogExec(t, db, fmt.Sprintf(`INSERT INTO %s VALUES (%d,%s,TRUE,%s,'%s','{"ok":true}',%s,%s)`,
					table, index+1, exact, binary, timestamp, wantWide, note))
			}
			config.ReadOnly = true
			base := request{Source: config, Object: item}

			t.Run("entire object", func(t *testing.T) {
				req := base
				req.Operation, req.Transfer.Path = "export-jsonl", "all.jsonl"
				req.Filters = []filter{{Column: "id", Operator: "equals", Term: "999"}}
				rows := liveJSONLRows(t, req, 3)
				for _, row := range rows {
					if string(row["id"]) != "1" {
						continue
					}
					for name, want := range map[string]string{
						"exact_num": exact, "flag_value": wantBool, "wide_value": wantWide, "note": "null",
						"raw_bytes": `{"$binary":"AP8="}`,
					} {
						if got := string(row[name]); got != want {
							t.Errorf("%s = %s, want %s", name, got, want)
						}
					}
					var temporal, sqlJSON string
					if err := json.Unmarshal(row["event_time"], &temporal); err != nil {
						t.Fatalf("timestamp is not text: %s (%v)", row["event_time"], err)
					}
					if engine == "postgres" {
						instant, err := time.Parse(time.RFC3339Nano, temporal)
						if err != nil || !instant.Equal(time.Date(2025, 7, 1, 13, 14, 15, 6000, time.UTC)) {
							t.Errorf("timestamp lost its instant or fraction: %q (%v)", temporal, err)
						}
					} else if temporal != timestamp {
						t.Errorf("MySQL timestamp = %q, want %q", temporal, timestamp)
					}
					if err := json.Unmarshal(row["payload"], &sqlJSON); err != nil {
						t.Fatalf("SQL JSON is not textual JSON: %s (%v)", row["payload"], err)
					}
					var payload map[string]bool
					if err := json.Unmarshal([]byte(sqlJSON), &payload); err != nil || len(payload) != 1 || !payload["ok"] {
						t.Errorf("wrong SQL JSON text: %q (%v)", sqlJSON, err)
					}
					return
				}
				t.Fatal("entire export omitted row 1")
			})

			t.Run("matching rows and sort ignore grid page", func(t *testing.T) {
				req := base
				req.Operation, req.Transfer.Path = "export-matching-jsonl", "matching.jsonl"
				req.Page = 17
				req.Filters = []filter{{Column: "id", Operator: "less_or_equal", Term: "2"}}
				req.Sorts = []dataSort{{Column: "id", Direction: "desc"}}
				rows := liveJSONLRows(t, req, 2)
				if string(rows[0]["id"]) != "2" || string(rows[1]["id"]) != "1" {
					t.Fatalf("wrong matching order: %+v", rows)
				}
			})

			t.Run("prepared query discovers binds and preserves numeric precision", func(t *testing.T) {
				req := base
				req.Operation, req.Transfer.Path = "export-query-jsonl", "query.jsonl"
				req.SQL = "SELECT wide_value, exact_num, {{message}} AS message, note FROM " + table + " WHERE id = {{row_id}}"
				discovery := assertExecute(t, req)
				if got := discovery.RequiredParameters; strings.Join(got, ",") != "message,row_id" || discovery.Transfer != nil {
					t.Fatalf("wrong query discovery: %+v", discovery)
				}
				assertNoLiveJSONLFile(t, req.Transfer.Path)
				const message = "Braces {{literal}} and\na second line"
				req.Parameters = map[string]queryParameter{"message": {Kind: "text", Text: message}, "row_id": {Kind: "integer", Text: "3"}}
				row := liveJSONLRows(t, req, 1)[0]
				var gotMessage string
				if err := json.Unmarshal(row["message"], &gotMessage); err != nil || gotMessage != message {
					t.Errorf("bound text did not round trip: %s (%v)", row["message"], err)
				}
				if string(row["wide_value"]) != wantWide || string(row["exact_num"]) != exact || string(row["note"]) != `""` {
					t.Errorf("prepared query lost exact numeric or empty-text values: %+v", row)
				}
			})

			t.Run("duplicate column labels publish no file", func(t *testing.T) {
				req := base
				req.Operation, req.Transfer.Path = "export-query-jsonl", "duplicate.jsonl"
				req.SQL = "SELECT id AS duplicate_label, note AS duplicate_label FROM " + table
				result, err := execute(context.Background(), req)
				if err == nil || result.Transfer != nil {
					t.Fatalf("duplicate labels accepted: %+v (%v)", result, err)
				}
				assertNoLiveJSONLFile(t, req.Transfer.Path)
			})
			if engine == "postgres" {
				t.Run("nonfinite number never publishes partially encoded rows", func(t *testing.T) {
					req := base
					req.Operation, req.Transfer.Path = "export-query-jsonl", "nonfinite.jsonl"
					req.SQL = "SELECT CASE WHEN id = 1 THEN exact_num ELSE 'NaN'::numeric END AS value FROM " + table + " ORDER BY id"
					result, err := execute(context.Background(), req)
					if err == nil || result.Transfer != nil {
						t.Fatalf("nonfinite number accepted: %+v (%v)", result, err)
					}
					assertNoLiveJSONLFile(t, req.Transfer.Path)
				})
			}
		})
	}
}

func liveJSONLRows(t *testing.T, req request, count int) []map[string]json.RawMessage {
	t.Helper()
	result := assertExecute(t, req)
	if result.Transfer == nil || result.Transfer.Rows != count {
		t.Fatalf("%s transfer expected %d rows: %+v", req.Operation, count, result.Transfer)
	}
	data, err := os.ReadFile(req.Transfer.Path)
	if err != nil {
		t.Fatal(err)
	}
	lines := strings.Split(string(data), "\n")
	if len(lines) != count+1 || lines[count] != "" {
		t.Fatalf("%s wrote %d lines or omitted final newline, want %d lines", req.Operation, len(lines), count)
	}
	rows := make([]map[string]json.RawMessage, count)
	for i, line := range lines[:count] {
		if err := json.Unmarshal([]byte(line), &rows[i]); err != nil || rows[i] == nil {
			t.Fatalf("%s output row %d is not an object: %q (%v)", req.Operation, i+1, line, err)
		}
	}
	return rows
}

func assertNoLiveJSONLFile(t *testing.T, path string) {
	t.Helper()
	if _, err := os.Stat(path); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("export published %q unexpectedly: %v", path, err)
	}
}
