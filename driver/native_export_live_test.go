package main

import (
	"bytes"
	"context"
	"crypto/rand"
	"encoding/csv"
	"encoding/json"
	"fmt"
	"os"
	"reflect"
	"strconv"
	"strings"
	"testing"
)

func TestLiveNativeServerExport(t *testing.T) {
	for _, fixture := range []struct{ engine, port, password string }{
		{"postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD"},
		{"mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD"},
	} {
		t.Run(fixture.engine, func(t *testing.T) {
			config := catalogFixture(t, fixture.engine, fixture.port, fixture.password)
			db := catalogConnection(t, config)
			schema, binaryType, binaryValue := config.Database, "BLOB", "x'00ff'"
			if fixture.engine == "postgres" {
				schema, binaryType, binaryValue = "public", "BYTEA", "decode('00ff','hex')"
			}
			item := object{Schema: schema, Name: "native_export_" + strings.ToLower(rand.Text()), Kind: "table"}
			table := qualified(fixture.engine, item)
			catalogExec(t, db, fmt.Sprintf(`CREATE TABLE %s (
				id INT PRIMARY KEY, tag VARCHAR(16), exact_num DECIMAL(50,20), raw_bytes %s, note TEXT)`, table, binaryType))
			t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+table) })

			const exact = "12345678901234567890123456789.12345678998765432100"
			const matching = 61
			var inserts []string
			for id := 1; id <= matching+2; id++ {
				tag, note := "KEEP_%", "'kept'"
				switch id {
				case 1:
					note = "'=1+1'"
				case 2:
					note = "NULL"
				case 3:
					note = "''"
				case matching + 1:
					tag = "keepXX"
				case matching + 2:
					tag = "keep_"
				}
				inserts = append(inserts, fmt.Sprintf("(%d,'%s',%s,%s,%s)", id, tag, exact, binaryValue, note))
			}
			catalogExec(t, db, "INSERT INTO "+table+" VALUES "+strings.Join(inserts, ","))

			config.ReadOnly = true
			t.Run("JSONL matches literal filter and returns every row in sort order", func(t *testing.T) {
				req := nativeExportRequest{Operation: nativeExportJSONL, Source: config, Object: &item,
					Browse: &remoteBrowse{Filters: []remoteBrowseFilter{{Column: "tag", Value: "keep_%"}},
						Sorts: []remoteBrowseSort{{Column: "id", Descending: true}}}}
				payload, count := liveNativeExport(t, req, nil)
				lines := bytes.Split(payload, []byte{'\n'})
				if count != matching || len(lines) != matching+1 || len(lines[matching]) != 0 {
					t.Fatalf("got %d streamed rows and %d lines, want %d rows", count, len(lines), matching)
				}
				for index, line := range lines[:matching] {
					var row map[string]json.RawMessage
					if err := json.Unmarshal(line, &row); err != nil {
						t.Fatalf("invalid JSONL row %d: %v", index+1, err)
					}
					id := matching - index
					if string(row["id"]) != strconv.Itoa(id) || string(row["tag"]) != `"KEEP_%"` ||
						string(row["exact_num"]) != exact || string(row["raw_bytes"]) != `{"$binary":"AP8="}` {
						t.Fatalf("row %d lost sort, literal match or exact typed values: %s", id, line)
					}
				}
			})

			t.Run("single query CSV retains sentinels and protects formulas", func(t *testing.T) {
				statement := "SELECT id, note AS " + quote(fixture.engine, "@note") + ", -exact_num AS amount FROM " + table + " WHERE id<=3 ORDER BY id;"
				payload, count := liveNativeExport(t, nativeExportRequest{Operation: nativeExportCSV, Source: config, SQL: &statement}, nil)
				got, err := csv.NewReader(bytes.NewReader(payload)).ReadAll()
				want := [][]string{
					{"id", "'@note", "amount"},
					{"1", "'=1+1", "-" + exact},
					{"2", csvNull, "-" + exact},
					{"3", csvEmpty, "-" + exact},
				}
				if err != nil || count != 3 || !reflect.DeepEqual(got, want) {
					t.Fatalf("CSV rows=%d got=%q want=%q error=%v", count, got, want, err)
				}
			})

			t.Run("single query JSONL crosses frame boundaries", func(t *testing.T) {
				statement := "SELECT REPEAT('x', 140000) AS payload, exact_num, raw_bytes FROM " + table + " WHERE id=1"
				var frameSizes []uint32
				payload, count := liveNativeExport(t, nativeExportRequest{Operation: nativeExportJSONL, Source: config, SQL: &statement}, &frameSizes)
				var row map[string]json.RawMessage
				if err := json.Unmarshal(payload, &row); err != nil || len(frameSizes) < 3 || count != 1 || len(row["payload"]) != 140002 ||
					string(row["exact_num"]) != exact || string(row["raw_bytes"]) != `{"$binary":"AP8="}` {
					t.Fatalf("JSONL query lost data: rows=%d frames=%v fields=%d error=%v", count, frameSizes, len(row), err)
				}
			})

			t.Run("unsafe queries and binary CSV have no success trailer", func(t *testing.T) {
				for _, statement := range []string{
					"DELETE FROM " + table,
					"SELECT id FROM " + table + "; DELETE FROM " + table,
					"SELECT raw_bytes FROM " + table,
				} {
					assertLiveNativeExportFails(t, nativeExportRequest{Operation: nativeExportCSV, Source: config, SQL: &statement})
				}
				var total int
				if err := db.QueryRowContext(context.Background(), "SELECT COUNT(*) FROM "+table).Scan(&total); err != nil || total != matching+2 {
					t.Fatalf("fixture rows changed: count=%d error=%v", total, err)
				}
			})

			t.Run("SELECT-only role exports only visible relations", func(t *testing.T) {
				prefix := "DATAFLECT_DB_TEST_" + strings.ToUpper(fixture.engine) + "_RELATIONSHIP_READER_"
				user := os.Getenv(prefix + "USER")
				if user == "" {
					t.Skip("requires the dedicated restricted reader configured by scripts/test-live.sh")
				}
				grantee := quote(fixture.engine, user)
				if fixture.engine == "mysql" {
					grantee += "@'%'"
				}
				catalogExec(t, db, "GRANT SELECT ON "+table+" TO "+grantee)
				t.Cleanup(func() { catalogExec(t, db, "REVOKE SELECT ON "+table+" FROM "+grantee) })
				reader := config
				reader.User, reader.Password = user, os.Getenv(prefix+"PASSWORD")
				statement := "SELECT id FROM " + table + " WHERE id=1"
				_, count := liveNativeExport(t, nativeExportRequest{Operation: nativeExportJSONL, Source: reader, SQL: &statement}, nil)
				if count != 1 {
					t.Fatalf("read-only role saw %d rows, want 1", count)
				}
				hidden := item
				hidden.Name += "_hidden"
				hiddenTable := qualified(fixture.engine, hidden)
				catalogExec(t, db, "CREATE TABLE "+hiddenTable+" (id INT)")
				t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+hiddenTable) })
				assertLiveNativeExportFails(t, nativeExportRequest{Operation: nativeExportJSONL, Source: reader, Object: &hidden})
				statement = "DELETE FROM " + table
				assertLiveNativeExportFails(t, nativeExportRequest{Operation: nativeExportJSONL, Source: reader, SQL: &statement})
			})
		})
	}
}

func runLiveNativeExport(t *testing.T, req nativeExportRequest) ([]byte, error) {
	t.Helper()
	input, err := json.Marshal(req)
	if err != nil {
		t.Fatal(err)
	}
	var output bytes.Buffer
	err = runNativeExportCLI(t.Context(), req.Operation, false, bytes.NewReader(input), &output)
	return output.Bytes(), err
}

func liveNativeExport(t *testing.T, req nativeExportRequest, sizes *[]uint32) ([]byte, uint32) {
	t.Helper()
	wire, err := runLiveNativeExport(t, req)
	if err != nil {
		t.Fatalf("%s live stream failed: %v", req.Operation, err)
	}
	payload, count, err := readNativeTestFrames(wire, sizes)
	if err != nil {
		t.Fatalf("%s returned invalid wire framing: %v", req.Operation, err)
	}
	return payload, count
}

func assertLiveNativeExportFails(t *testing.T, req nativeExportRequest) {
	t.Helper()
	wire, err := runLiveNativeExport(t, req)
	if err == nil {
		t.Fatalf("%s unexpectedly succeeded", req.Operation)
	}
	if _, _, err := readNativeTestFrames(wire, nil); err == nil {
		t.Fatalf("failed %s contains a complete success trailer", req.Operation)
	}
}
