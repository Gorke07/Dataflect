package main

import (
	"database/sql"
	"math"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"unicode/utf8"
)

func TestSQLitePreviewUsesRuntimeStorageTypes(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "storage.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec(`CREATE TABLE stored (
		id INTEGER PRIMARY KEY, mixed TEXT, declared_blob BLOB, malformed TEXT, note TEXT, optional TEXT
	);
	INSERT INTO stored VALUES (1, x'FF0042', 'text in a BLOB column', CAST(x'41FF42' AS TEXT), 'İstanbul', NULL);`); err != nil {
		t.Fatal(err)
	}
	testSource := source{Engine: "sqlite", Path: path}
	wantStored := []value{
		{Kind: "text", Text: "1"},
		{Kind: "blob", Text: "ff0042"},
		{Kind: "text", Text: "text in a BLOB column"},
		{Kind: "truncated", Text: "A�B…"},
		{Kind: "text", Text: "İstanbul"},
		{Kind: "null"},
	}
	expressions := `SELECT x'FF0042' AS payload, zeroblob(65) AS long_payload, x'' AS empty_payload, CAST(x'41FF42' AS TEXT) AS malformed`
	wantExpressions := []value{
		{Kind: "blob", Text: "ff0042"},
		{Kind: "blob", Text: strings.Repeat("00", 64) + "…"},
		{Kind: "blob"},
		{Kind: "truncated", Text: "A�B…"},
	}
	for _, test := range []struct {
		name string
		req  request
		want []value
	}{
		{"Data", request{Source: testSource, Operation: "data", Object: object{Name: "stored", Kind: "table"}}, wantStored},
		{"Run", request{Source: testSource, Operation: "query", SQL: expressions}, wantExpressions},
		{"Bound Run", request{
			Source: testSource, Operation: "query", SQL: expressions + " WHERE {{key}} = 1",
			Parameters: map[string]queryParameter{"key": {Kind: "integer", Text: "1"}},
		}, wantExpressions},
	} {
		t.Run(test.name, func(t *testing.T) {
			result := assertExecute(t, test.req).Grid
			if result == nil || len(result.Rows) != 1 || !slices.Equal(result.Rows[0], test.want) {
				t.Fatalf("grid = %+v, want exact row %+v", result, test.want)
			}
		})
	}
}

func TestFormatValuePrintsFloatsInPlainNotation(t *testing.T) {
	for _, tc := range []struct {
		raw  any
		want string
	}{
		{1234567.5, "1234567.5"},
		{1e8, "100000000"},
		{0.1, "0.1"},
		{-0.00012, "-0.00012"},
		{0.0, "0"},
		{999999999999999.9, "999999999999999.9"},
		{1e15, "1e+15"},
		{0.00001, "1e-05"},
		{float32(0.1), "0.1"},
		{float32(1234567.5), "1234567.5"},
		{math.NaN(), "NaN"},
		{math.Inf(1), "Infinity"},
		{math.Inf(-1), "-Infinity"},
	} {
		if got := formatValue(tc.raw, "FLOAT8"); got != (value{Kind: "text", Text: tc.want}) {
			t.Errorf("formatValue(%v) = %+v, want %q", tc.raw, got, tc.want)
		}
	}
}

func TestBoundedTextCutsOnACharacterBoundary(t *testing.T) {
	for _, tc := range []struct{ name, text, want string }{
		{"Turkish two-byte letter across the limit", strings.Repeat("a", 191) + "ğüş", strings.Repeat("a", 191)},
		{"CJK three-byte character across the limit", strings.Repeat("a", 190) + "茶茶", strings.Repeat("a", 190)},
		{"emoji four-byte character across the limit", strings.Repeat("a", 189) + "🐈x", strings.Repeat("a", 189)},
		{"character ending at the limit", strings.Repeat("a", 190) + "ğ" + "rest", strings.Repeat("a", 190) + "ğ"},
		{"invalid bytes keep the byte limit", strings.Repeat("\x80", 200), strings.Repeat("�", 1)},
	} {
		got := boundedText(tc.text)
		if got != (value{Kind: "truncated", Text: tc.want + "…"}) {
			t.Errorf("%s: got %q", tc.name, got.Text)
		}
		if strings.ContainsRune(strings.TrimPrefix(tc.want, "�"), utf8.RuneError) {
			t.Errorf("%s: replacement character in the preview", tc.name)
		}
	}
}
