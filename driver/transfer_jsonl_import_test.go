package main

import (
	"context"
	"database/sql"
	"encoding/json"
	"math"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestJSONLImportRecordRequiresExactFlatObject(t *testing.T) {
	record, err := parseJSONLImportRecord([]byte(`{"\u0061":"\uD83D\uDE80","A":{"$binary":"AP8="},"n":-9223372036854775808,"s":"\\uD800"}`))
	if err != nil || len(record.keys) != 4 || record.fields["a"] != "🚀" || record.fields["s"] != `\uD800` ||
		string(record.fields["A"].([]byte)) != "\x00\xff" || record.fields["n"] != json.Number("-9223372036854775808") {
		t.Fatalf("unexpected exact record %+v, %v", record, err)
	}
	for _, line := range []string{
		"", "null", "{}", "[]", `{"a":1} {"b":2}`, `{"a":1,"\u0061":2}`, `{"a":[]}`,
		`{"a":{"x":"AP8="}}`, `{"a":{"$binary":"AP8=","x":null}}`, `{"a":{"$binary":"AP9="}}`,
		`{"a":{"$binary":"AP8=\n"}}`, `{"\uD800":0}`, `{"a":"\uDC00"}`, `{"a":"\uD800\u0041"}`,
		`{"a":"\uD800\uD800"}`, `{"a":1,}`, `{"a":NaN}`,
	} {
		if _, err := parseJSONLImportRecord([]byte(line)); err == nil {
			t.Errorf("accepted malformed input %q", line)
		}
	}
}

func TestJSONLImportNumbersRejectIncompatibleCoercions(t *testing.T) {
	for _, test := range []struct {
		engine, dataType, comparison, input string
		want                                any
	}{
		{"sqlite", "INTEGER", "", "-9223372036854775808", int64(math.MinInt64)},
		{"sqlite", "REAL", "", "1.2000000000000000", 1.2},
		{"sqlite", "REAL", "", "9007199254740993", nil},
		{"sqlite", "INTEGER", "", "9223372036854775808", nil},
		{"sqlite", "NUMERIC", "", "0.10000000000000001", nil},
		{"sqlite", "BLOB", "", "1e-1000000", nil},
		{"sqlite", "TEXT", "", "1", nil},
		{"mysql", "bigint unsigned", "", "18446744073709551615", "18446744073709551615"},
		{"mysql", "bigint unsigned", "", "18446744073709551616", nil},
		{"mysql", "decimal(5,2)", "", "123.450", "123.450"},
		{"mysql", "decimal(5,2)", "", "123.451", nil},
		{"mysql", "decimal(5,2)", "", "1000", nil},
		{"mysql", "decimal(5,2) unsigned", "", "-1", nil},
		{"postgres", "numeric(4,-2)", "numeric", "100", "100"},
		{"postgres", "numeric(4,-2)", "numeric", "101", nil},
		{"postgres", "numeric", "numeric", "9223372036854775808.002", "9223372036854775808.002"},
		{"postgres", "real", "real", "1.2000000476837158", "1.2000000476837158"},
		{"postgres", "double precision", "double precision", "1e+400", nil},
	} {
		field := column{Type: test.dataType, ComparisonType: test.comparison}
		got, err := bindJSONLImportValue(test.engine, field, json.Number(test.input))
		if (test.want == nil && err == nil) || (test.want != nil && (err != nil || got != test.want)) {
			t.Errorf("%s %s %s produced %#v, %v, want %#v", test.engine, test.dataType, test.input, got, err, test.want)
		}
	}
	if _, err := bindJSONLImportValue("sqlite", column{Type: "NUMERIC"}, " 003.0 "); err == nil {
		t.Error("numeric affinity accepted a string that would be converted")
	}
	got, err := bindJSONLImportValue("postgres", column{Type: "bytea"}, []byte{0, 255})
	if err != nil || got != `\x00ff` {
		t.Errorf("bytea yielded %#v, %v", got, err)
	}
}

func TestSQLiteJSONLImportReviewAndExactValues(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "import.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec(`CREATE TABLE events(id INTEGER PRIMARY KEY, value TEXT, payload BLOB, enabled BOOLEAN NOT NULL,
		computed AS (length(value)) STORED)`); err != nil {
		t.Fatal(err)
	}
	req := request{Operation: "preview-import-jsonl", Source: source{Engine: "sqlite", Path: path},
		Object: object{Name: "events", Kind: "table"}, Transfer: transferRequest{Path: "input.jsonl"}}
	write := func(text string) {
		t.Helper()
		if err := os.WriteFile(req.Transfer.Path, []byte(text), 0600); err != nil {
			t.Fatal(err)
		}
	}
	const first = `{"id":1,"value":"\u0000\n\r🚀","payload":{"$binary":"AP8="},"enabled":true}`
	const second = `{"enabled":false,"value":"","payload":{"$binary":""},"id":2}`
	const third = `{"value":null,"enabled":true,"payload":null,"id":3}`
	original := first + "\r\n" + second + "\n" + third
	write(original)
	review := assertExecute(t, req).Transfer
	if review == nil || len(review.Digest) != 64 || review.Rows != 3 || review.Preview == nil ||
		strings.Join(review.Fields, ",") != "id,value,payload,enabled" || review.Preview.Rows[2][1].Kind != "null" ||
		review.Preview.Rows[1][1].Kind != "text" || review.Preview.Rows[1][1].Text != "" || review.Preview.Rows[0][2].Kind != "blob" {
		t.Fatalf("incorrect review result %+v", review)
	}
	req.Operation, req.Transfer.ReviewedDigest = "import-jsonl", review.Digest
	write(original + "\n")
	if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "changed after review") {
		t.Fatalf("review did not bind exact line ending bytes: %v", err)
	}
	write(original)
	applied := assertExecute(t, req).Transfer
	if applied.Rows != 3 || applied.Preview != nil || applied.Digest != review.Digest {
		t.Fatalf("incorrect apply result %+v", applied)
	}
	rows, err := db.Query("SELECT value, payload, enabled FROM events ORDER BY id")
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	for i := 0; rows.Next(); i++ {
		var text sql.NullString
		var blob []byte
		var enabled bool
		if err := rows.Scan(&text, &blob, &enabled); err != nil {
			t.Fatal(err)
		}
		switch i {
		case 0:
			if !text.Valid || text.String != "\x00\n\r🚀" || string(blob) != "\x00\xff" || !enabled {
				t.Fatalf("first row lost exact values: %+v %x %t", text, blob, enabled)
			}
		case 1:
			if !text.Valid || text.String != "" || blob == nil || len(blob) != 0 || enabled {
				t.Fatalf("second row lost empty vs NULL: %+v %#v %t", text, blob, enabled)
			}
		case 2:
			if text.Valid || blob != nil || !enabled {
				t.Fatalf("third row lost NULLs: %+v %#v %t", text, blob, enabled)
			}
		default:
			t.Fatal("unexpected extra row")
		}
	}
	if err := rows.Err(); err != nil {
		t.Fatal(err)
	}
}

func TestSQLiteJSONLImportRejectsBadRowsAndRollsBackLateConstraints(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "rollback.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec(`CREATE TABLE events (id INTEGER PRIMARY KEY, value TEXT NOT NULL, generated AS (value || id) VIRTUAL);
		INSERT INTO events(id,value) VALUES (9,'existing')`); err != nil {
		t.Fatal(err)
	}
	req := request{Operation: "preview-import-jsonl", Source: source{Engine: "sqlite", Path: path},
		Object: object{Name: "events", Kind: "table"}, Transfer: transferRequest{Path: "input.jsonl"}}
	write := func(text string) {
		t.Helper()
		if err := os.WriteFile(req.Transfer.Path, []byte(text), 0600); err != nil {
			t.Fatal(err)
		}
	}
	for input, message := range map[string]string{
		`{"id":2,"value":"new","generated":"bad"}`: "missing or generated",
		`{"id":2,"value":"new","unknown":"bad"}`:   "missing or generated",
		`{"id":2,"value":null}`:                    "NULL",
		`{"id":2}`:                                 "required column",
		"{\"id\":2,\"value\":\"bad\xff\"}":         "valid UTF-8",
		"{\"id\":2,\"value\":\"new\"}\n{\"id\":3}": "same set",
	} {
		write(input)
		if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), message) {
			t.Errorf("input %q returned %v, want %q", input, err, message)
		}
	}
	write("{\"id\":2,\"value\":\"new\"}\n{\"id\":9,\"value\":\"duplicate\"}")
	review := assertExecute(t, req).Transfer
	req.Operation, req.Transfer.ReviewedDigest = "import-jsonl", review.Digest
	if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "row 2") {
		t.Fatalf("late conflict yielded %v", err)
	}
	var count int
	if err := db.QueryRow("SELECT count(*) FROM events").Scan(&count); err != nil || count != 1 {
		t.Fatalf("rollback left %d rows, error %v", count, err)
	}
}
