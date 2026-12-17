package main

import (
	"context"
	"crypto/rand"
	"database/sql"
	"encoding/csv"
	"errors"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"
)

func TestCSVTransferRoundTripAndRollback(t *testing.T) {
	ctx := context.Background()
	dir := t.TempDir()
	t.Chdir(dir)
	db, err := sql.Open("sqlite3", filepath.Join(dir, "transfer.db"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	_, err = db.Exec(`CREATE TABLE src (id INTEGER PRIMARY KEY, value TEXT);
		CREATE TABLE dst (id INTEGER PRIMARY KEY, value TEXT);
		INSERT INTO src VALUES (1, NULL), (2, '\N'), (3, ''), (4, 'a,b');
	`)
	if err != nil {
		t.Fatal(err)
	}

	source := source{Engine: "sqlite", Path: filepath.Join(dir, "transfer.db")}
	req := request{Source: source, Operation: "export-csv", Object: object{Name: "src", Kind: "table"}, Transfer: transferRequest{Path: "transfer.csv"}}
	result, err := execute(ctx, req)
	if err != nil || result.Transfer.Rows != 4 {
		t.Fatalf("export: %+v, %v", result, err)
	}
	before, err := os.ReadFile("transfer.csv")
	if err != nil {
		t.Fatal(err)
	}
	if _, err := execute(ctx, req); err == nil || !strings.Contains(err.Error(), "already exists") {
		t.Fatalf("overwrite attempt: %v", err)
	}
	after, err := os.ReadFile("transfer.csv")
	if err != nil || string(before) != string(after) {
		t.Fatal("overwrite attempt changed original file")
	}

	req.Operation = "preview-import-csv"
	req.Object.Name = "dst"
	review, err := execute(ctx, req)
	if err != nil || review.Transfer.Rows != 4 || review.Transfer.Preview.Rows[0][1].Kind != "null" {
		t.Fatalf("preview: %+v, %v", review, err)
	}
	req.Operation = "import-csv"
	req.Transfer.ReviewedDigest = review.Transfer.Digest
	if err := os.WriteFile("transfer.csv", append(append([]byte(nil), before...), []byte("5,tampered\n")...), 0600); err != nil {
		t.Fatal(err)
	}
	if _, err := execute(ctx, req); err == nil || !strings.Contains(err.Error(), "changed after review") {
		t.Fatalf("expected stale review failure: %v", err)
	}
	var imported int
	if err := db.QueryRow("SELECT count(*) FROM dst").Scan(&imported); err != nil || imported != 0 {
		t.Fatalf("stale import wrote rows: %d (%v)", imported, err)
	}
	if err := os.WriteFile("transfer.csv", before, 0600); err != nil {
		t.Fatal(err)
	}
	applied, err := execute(ctx, req)
	if err != nil || applied.Transfer.Rows != 4 {
		t.Fatalf("apply: %+v, %v", applied, err)
	}
	var differences int
	if err := db.QueryRow("SELECT count(*) FROM (SELECT * FROM src EXCEPT SELECT * FROM dst)").Scan(&differences); err != nil || differences != 0 {
		t.Fatalf("round-trip differences: %d (%v)", differences, err)
	}
}

func TestCSVTransferRejectsPathsOutsideWorkspace(t *testing.T) {
	for _, path := range []string{"../outside.csv", "a/../outside.csv", "/tmp/outside.csv", ".git/data.csv", "sample.txt"} {
		if _, err := transferPath(path); err == nil {
			t.Fatalf("accepted %q", path)
		}
	}
	dir := t.TempDir()
	t.Chdir(dir)
	db, err := sql.Open("sqlite3", ":memory:")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if err := os.Symlink(t.TempDir(), "outside"); err != nil {
		t.Skip(err)
	}
	req := request{Source: source{Engine: "sqlite"}, Object: object{Name: "table", Kind: "table"}, Transfer: transferRequest{Path: "outside/escaped.csv"}}
	if _, err := exportObject(context.Background(), db, req); err == nil || errors.Is(err, sql.ErrNoRows) {
		t.Fatalf("unexpected export result: %v", err)
	}
}

func TestMatchingCSVUsesGridOrderAcrossPages(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "matching.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec(`CREATE TABLE items (id INTEGER PRIMARY KEY, amount INTEGER, note TEXT);
		WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<65)
		INSERT INTO items SELECT n, n%2, IIF(n<=55, 'Keep%_', 'Ignore') FROM seq ORDER BY n DESC;`); err != nil {
		t.Fatal(err)
	}
	req := request{
		Source: source{Engine: "sqlite", Path: path, ReadOnly: true}, Operation: "data", Object: object{Name: "items", Kind: "table"},
		Filters: []filter{{Column: "note", Operator: "ends_with", Term: "%_"}, {Column: "amount", Operator: "greater_or_equal", Term: "0"}},
		Sorts:   []dataSort{{Column: "amount", Direction: "desc"}, {Column: "note", Direction: "asc"}},
	}
	first := assertExecute(t, req).Grid
	req.Page = 1
	second := assertExecute(t, req).Grid
	if len(first.Rows) != pageSize || len(second.Rows) != 5 {
		t.Fatalf("grid page lengths = %d and %d", len(first.Rows), len(second.Rows))
	}
	want := append(dataIDs(first), dataIDs(second)...)
	req.Operation = "export-matching-csv"
	req.Transfer.Path = "matching.csv"
	assertExportIDs(t, req, want)
	if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "already exists") {
		t.Fatalf("matching export overwrote current destination: %v", err)
	}

	req.Transfer.Path = "empty.csv"
	req.Filters = []filter{{Column: "id", Operator: "equals", Term: "100"}}
	assertExportIDs(t, req, nil)

	req.Transfer.Path = "invalid.csv"
	req.Filters[0].Term = "SQL is not an integer"
	if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "valid integer") {
		t.Fatalf("invalid filter returned %v", err)
	}
	if _, err := os.Stat(req.Transfer.Path); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("invalid export left destination: %v", err)
	}

	req.Operation = "export-csv"
	req.Transfer.Path = "all.csv"
	req.Sorts[0].Direction = "invalid"
	if got := assertExecute(t, req).Transfer.Rows; got != 65 {
		t.Fatalf("full export inherited matching constraints: got %d rows", got)
	}
}

func TestMatchingCSVRejectsOverflowWithoutPublishing(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "overflow.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec(`CREATE TABLE items (id INTEGER PRIMARY KEY);
		WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<=100000)
		INSERT INTO items SELECT n FROM seq;`); err != nil {
		t.Fatal(err)
	}
	req := request{
		Source: source{Engine: "sqlite", Path: path}, Operation: "export-matching-csv", Object: object{Name: "items", Kind: "table"},
		Transfer: transferRequest{Path: "overflow.csv"}, Filters: []filter{{Column: "id", Operator: "greater_than", Term: "0"}},
	}
	if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "100,000-row") {
		t.Fatalf("overflow export returned %v", err)
	}
	for _, pattern := range []string{"overflow.csv", ".dataflect-export-*"} {
		if files, err := filepath.Glob(pattern); err != nil || len(files) > 0 {
			t.Fatalf("overflow left files: %v (%v)", files, err)
		}
	}
}

func assertExportIDs(t *testing.T, req request, want []string) {
	t.Helper()
	exported := assertExecute(t, req).Transfer
	if exported.Rows != len(want) {
		t.Fatalf("export count %d, expected %d", exported.Rows, len(want))
	}
	file, err := os.Open(req.Transfer.Path)
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	records, err := csv.NewReader(file).ReadAll()
	if err != nil || len(records) != len(want)+1 || len(records[0]) == 0 || records[0][0] != "id" {
		t.Fatalf("unexpected CSV records %v, error %v", records, err)
	}
	got := make([]string, 0, len(want))
	for _, record := range records[1:] {
		got = append(got, record[0])
	}
	if !slices.Equal(got, want) {
		t.Fatalf("CSV order = %v, grid = %v", got, want)
	}
}

func TestCSVRoundTripPreservesEmptyRecordAndCarriageReturns(t *testing.T) {
	var file strings.Builder
	writer := csv.NewWriter(&file)
	inputs := []string{"", "a\r\nb", "literal", `\N`, `\E`, `\Q"text"`}
	for _, input := range inputs {
		cell, err := encodeCSVCell(input, "TEXT")
		if err != nil {
			t.Fatal(err)
		}
		if err := writer.Write([]string{cell}); err != nil {
			t.Fatal(err)
		}
	}
	writer.Flush()
	reader := csv.NewReader(strings.NewReader(file.String()))
	for _, want := range inputs {
		row, err := reader.Read()
		if err != nil {
			t.Fatal(err)
		}
		got, err := decodeCSVCell(row[0])
		if err != nil || got != want {
			t.Fatalf("round trip of %q = %#v (%v)", want, got, err)
		}
	}
}

func TestCSVTransferOnServerFixtures(t *testing.T) {
	for _, fixture := range []struct{ engine, portVariable string }{
		{"postgres", "DATAFLECT_DB_TEST_POSTGRES_PORT"},
		{"mysql", "DATAFLECT_DB_TEST_MYSQL_PORT"},
	} {
		t.Run(fixture.engine, func(t *testing.T) {
			config := tlsFixture(t, fixture.engine, fixture.portVariable)
			t.Chdir(t.TempDir())
			ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
			defer cancel()
			db, err := connect(config, "objects")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()

			suffix := strings.ToLower(rand.Text())
			schema := config.Database
			if fixture.engine == "postgres" {
				schema = "public"
			}
			original := object{Schema: schema, Name: "source_" + suffix, Kind: "table"}
			target := object{Schema: schema, Name: "target_" + suffix, Kind: "table"}
			from, to := qualified(config.Engine, original), qualified(config.Engine, target)
			for _, table := range []string{from, to} {
				statement := "CREATE TABLE " + table + " (id INTEGER PRIMARY KEY, note TEXT)"
				if fixture.engine == "mysql" {
					statement += " ENGINE=InnoDB"
				}
				if _, err := db.ExecContext(ctx, statement); err != nil {
					t.Fatal(err)
				}
				defer db.Exec("DROP TABLE " + table)
			}
			if _, err := db.ExecContext(ctx, "INSERT INTO "+from+" VALUES (1, 'first'), (2, NULL)"); err != nil {
				t.Fatal(err)
			}

			req := request{Source: config, Operation: "export-csv", Object: original, Transfer: transferRequest{Path: "server.csv"}}
			exported := assertExecute(t, req)
			if exported.Transfer.Rows != 2 {
				t.Fatalf("export has %d rows", exported.Transfer.Rows)
			}
			matching := req
			matching.Operation = "export-matching-csv"
			matching.Transfer.Path = "matching.csv"
			matching.Filters = []filter{{Column: "id", Operator: "greater_or_equal", Term: "1"}}
			matching.Sorts = []dataSort{{Column: "id", Direction: "desc"}}
			assertExportIDs(t, matching, []string{"2", "1"})
			req.Operation, req.Object = "preview-import-csv", target
			preview := assertExecute(t, req)
			req.Operation = "import-csv"
			req.Transfer.ReviewedDigest = preview.Transfer.Digest
			imported := assertExecute(t, req)
			if imported.Transfer.Rows != 2 {
				t.Fatalf("import has %d rows", imported.Transfer.Rows)
			}
			var note sql.NullString
			if err := db.QueryRowContext(ctx, "SELECT note FROM "+to+" WHERE id=2").Scan(&note); err != nil || note.Valid {
				t.Fatalf("expected SQL NULL on target, got %v, %v", note, err)
			}
			req.Source.ReadOnly = true
			if _, err := execute(ctx, req); err == nil {
				t.Fatal("read-only profile allowed import")
			}
		})
	}
}

func TestMySQLReadQueryUsesConnectionStringMode(t *testing.T) {
	if err := checkServerQueryWithMode("mysql", `SELECT 'don\'t use INTO'`, "STRICT_TRANS_TABLES"); err != nil {
		t.Fatal(err)
	}
	if err := checkServerQueryWithMode("mysql", `SELECT 'ends in \', 'INTO'`, "NO_BACKSLASH_ESCAPES"); err != nil {
		t.Fatal(err)
	}
	if err := checkServerQueryWithMode("mysql", `SELECT "quoted\" FROM sample INTO OUTFILE 'sample.csv'`, "ANSI_QUOTES"); err == nil {
		t.Fatal("file output accepted in ANSI_QUOTES mode")
	}
}
