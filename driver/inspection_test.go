package main

import (
	"context"
	"crypto/rand"
	"database/sql"
	"fmt"
	"path/filepath"
	"strings"
	"testing"
)

func TestSQLiteInspectRowUsesExactCompositePrimaryKey(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "inspect.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	_, err = db.Exec(`CREATE TABLE items (tenant INTEGER, code TEXT COLLATE NOCASE, note TEXT, payload TEXT, source TEXT, missing TEXT, empty TEXT, PRIMARY KEY(tenant,code));`)
	if err != nil {
		t.Fatal(err)
	}
	long := strings.Repeat("a", inspectTextLimit-1) + "🪐"
	_, err = db.Exec(`INSERT INTO items VALUES (7, 'Target', ?, zeroblob(100), CAST(X'ff61' AS TEXT), NULL, ''), (8, 'Target', 'other', NULL, NULL, NULL, NULL)`, long)
	if err != nil {
		t.Fatal(err)
	}
	req := request{
		Source: source{Engine: "sqlite", Path: path, ReadOnly: true}, Operation: "inspect-row", Object: object{Name: "items", Kind: "table"},
		Page: 999, Row: map[string]value{
			"tenant": {Kind: "text", Text: "7"}, "code": {Kind: "text", Text: "Target"}, "payload": {Kind: "blob", Text: ""},
		},
	}
	report := assertExecute(t, req).RowInspection
	cells := inspectedByName(report)
	if report.HiddenColumns != 0 || cells["code"].Text != "Target" || cells["note"].Text != strings.Repeat("a", inspectTextLimit-1) ||
		cells["note"].Bytes != int64(len(long)) || !cells["note"].Truncated {
		t.Fatalf("unexpected UTF-8 field preview (key: %+v, note bytes %d, preview bytes %d)", cells["code"], cells["note"].Bytes, len(cells["note"].Text))
	}
	if got := cells["payload"]; got.Kind != "blob" || got.Type != "TEXT" || got.Bytes != 100 || !got.Truncated || got.Text != strings.Repeat("00", inspectBlobLimit) {
		t.Fatalf("dynamic binary preview: %+v", got)
	}
	if got := cells["missing"]; got.Kind != "null" || got.Bytes != 0 || got.Text != "" || got.Truncated {
		t.Fatalf("unexpected NULL preview: %+v", got)
	}
	if got := cells["empty"]; got.Kind != "text" || got.Bytes != 0 || got.Text != "" || got.Truncated {
		t.Fatalf("unexpected empty string: %+v", got)
	}
	if got := cells["source"]; got.Kind != "text" || got.Bytes != 2 || !got.Truncated || got.Text != "�a" {
		t.Fatalf("invalid SQLite TEXT should flag normalization: %+v", got)
	}
	req.Row["code"] = value{Kind: "text", Text: "target"}
	if result, err := execute(context.Background(), req); err == nil || result.RowInspection != nil || !strings.Contains(err.Error(), "exactly one row") {
		t.Fatalf("collation-equivalent stale key returned %#v and %v", result.RowInspection, err)
	}
	for _, kind := range []string{"null", "blob", "truncated"} {
		req.Row["code"] = value{Kind: kind, Text: "Target"}
		if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "visible and complete") {
			t.Fatalf("%s PK got %v", kind, err)
		}
	}
}

func TestSQLiteInspectRowCapsCombinedTextAndColumns(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "wide.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	fields := []string{"id INTEGER PRIMARY KEY"}
	for col := 0; col < inspectColumnLimit+4; col++ {
		fields = append(fields, fmt.Sprintf("field%d TEXT DEFAULT '%s'", col, strings.Repeat("m", inspectTextLimit)))
	}
	if _, err := db.Exec("CREATE TABLE wide (" + strings.Join(fields, ", ") + "); INSERT INTO wide DEFAULT VALUES"); err != nil {
		t.Fatal(err)
	}
	req := request{
		Source: source{Engine: "sqlite", Path: path}, Operation: "inspect-row", Object: object{Name: "wide", Kind: "table"},
		Row: map[string]value{"id": {Kind: "text", Text: "1"}},
	}
	report := assertExecute(t, req).RowInspection
	if len(report.Columns) != inspectColumnLimit || report.HiddenColumns != 5 {
		t.Fatalf("wide row: shown %d hidden %d", len(report.Columns), report.HiddenColumns)
	}
	sum := 0
	for _, field := range report.Columns {
		sum += len(field.Text)
	}
	if last := report.Columns[len(report.Columns)-1]; sum != inspectTotalLimit || !last.Truncated || last.Text != "" || last.Bytes != inspectTextLimit {
		t.Fatalf("aggregate bound %d, last field %+v", sum, last)
	}
}

func TestSQLiteInspectRowTranscodesUTF16Database(t *testing.T) {
	for _, encoding := range []string{"UTF-16le", "UTF-16be"} {
		t.Run(encoding, func(t *testing.T) {
			dir := t.TempDir()
			t.Chdir(dir)
			path := filepath.Join(dir, "utf16.db")
			db, err := sql.Open("sqlite3", path)
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			if _, err := db.Exec("PRAGMA encoding='" + encoding + "'; CREATE TABLE items (id INTEGER PRIMARY KEY, body TEXT, long TEXT)"); err != nil {
				t.Fatal(err)
			}
			long := strings.Repeat("a", inspectTextLimit/2-1) + "🌜"
			if _, err := db.Exec("INSERT INTO items VALUES (1, ?, ?)", "şehir 🌜", long); err != nil {
				t.Fatal(err)
			}
			req := request{Source: source{Engine: "sqlite", Path: path}, Operation: "inspect-row", Object: object{Name: "items", Kind: "table"},
				Row: map[string]value{"id": {Kind: "text", Text: "1"}}}
			cells := inspectedByName(assertExecute(t, req).RowInspection)
			if got := cells["body"]; got.Text != "şehir 🌜" || got.Bytes != 16 || got.Truncated {
				t.Fatalf("unexpected full UTF-16 preview: %+v", got)
			}
			if got := cells["long"]; got.Text != strings.Repeat("a", inspectTextLimit/2-1) || got.Bytes != inspectTextLimit+2 || !got.Truncated {
				t.Fatalf("unexpected UTF-16 truncation: bytes %d, preview length %d, truncated %t", got.Bytes, len(got.Text), got.Truncated)
			}
		})
	}
}

func TestServerInspectRowBoundedTextAndBinary(t *testing.T) {
	for _, fixture := range []struct{ engine, port string }{{"postgres", "DATAFLECT_DB_TEST_POSTGRES_PORT"}, {"mysql", "DATAFLECT_DB_TEST_MYSQL_PORT"}} {
		t.Run(fixture.engine, func(t *testing.T) {
			config := tlsFixture(t, fixture.engine, fixture.port)
			db, err := connect(config, "objects")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			suffix := strings.ToLower(rand.Text())
			item := object{Name: "inspected_" + suffix, Schema: config.Database, Kind: "table"}
			binary := "BLOB"
			binaryInput := "UNHEX(REPEAT('ab', 100))"
			key := "VARCHAR(40) COLLATE utf8mb4_general_ci"
			if fixture.engine == "postgres" {
				item.Schema = "public"
				domain := quote("postgres", "inspected_binary_"+suffix)
				if _, err := db.Exec("CREATE DOMAIN public." + domain + " AS bytea"); err != nil {
					t.Fatal(err)
				}
				defer db.Exec("DROP DOMAIN public." + domain)
				binary = "public." + domain
				binaryInput = "decode(repeat('ab', 100),'hex')"
				key = "text"
			}
			table := qualified(config.Engine, item)
			if _, err := db.Exec("CREATE TABLE " + table + " (id " + key + " PRIMARY KEY, body TEXT, payload " + binary + ", missing TEXT)"); err != nil {
				t.Fatal(err)
			}
			defer db.Exec("DROP TABLE " + table)
			if _, err := db.Exec("INSERT INTO " + table + " VALUES ('Key', REPEAT('ö', 3000), " + binaryInput + ", NULL)"); err != nil {
				t.Fatal(err)
			}
			req := request{Source: config, Operation: "inspect-row", Object: item,
				Row: map[string]value{"id": {Kind: "text", Text: "Key"}}}
			cells := inspectedByName(assertExecute(t, req).RowInspection)
			if cell := cells["body"]; cell.Kind != "text" || cell.Text != strings.Repeat("ö", inspectTextLimit/2) || cell.Bytes != 6000 || !cell.Truncated {
				t.Fatalf("server text preview got size %d, preview length %d, kind %s, truncated %t", cell.Bytes, len(cell.Text), cell.Kind, cell.Truncated)
			}
			if cell := cells["payload"]; cell.Kind != "blob" || cell.Text != strings.Repeat("ab", inspectBlobLimit) || cell.Bytes != 100 || !cell.Truncated {
				t.Fatalf("server binary preview: %+v", cell)
			}
			if cell := cells["missing"]; cell.Kind != "null" || cell.Bytes != 0 {
				t.Fatalf("server NULL: %+v", cell)
			}
		})
	}
}

func inspectedByName(report *rowInspection) map[string]inspectedCell {
	cells := make(map[string]inspectedCell, len(report.Columns))
	for _, cell := range report.Columns {
		cells[cell.Name] = cell
	}
	return cells
}
