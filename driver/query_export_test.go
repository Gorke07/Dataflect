package main

import (
	"context"
	"database/sql"
	"encoding/csv"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

func TestSQLiteExportsFullReadOnlyQueryResult(t *testing.T) {
	req := sqliteQueryExport(t)
	req.SQL = `WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<215)
		SELECT n AS [id;key], CASE n WHEN 1 THEN NULL WHEN 2 THEN '' WHEN 3 THEN '\N' ELSE 'word;word' END AS note
		FROM seq ORDER BY n; -- a single statement`
	req.Transfer.Path = "query.csv"
	result := assertExecute(t, req).Transfer
	if result.Rows != 215 {
		t.Fatalf("query export only returned %d rows", result.Rows)
	}
	records := exportedRecords(t, req.Transfer.Path)
	for i, want := range [][]string{{"id;key", "note"}, {"1", csvNull}, {"2", csvEmpty}, {"3", `\\N`}, {"4", "word;word"}} {
		if !slices.Equal(records[i], want) {
			t.Fatalf("record %d = %#v, want %#v", i, records[i], want)
		}
	}
	if last := records[len(records)-1]; !slices.Equal(last, []string{"215", "word;word"}) {
		t.Fatalf("unexpected last row: %v", last)
	}
	before, err := os.ReadFile(req.Transfer.Path)
	if err != nil {
		t.Fatal(err)
	}
	req.SQL = "SELECT 999 AS replaced"
	if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "already exists") {
		t.Fatalf("existing destination got %v", err)
	}
	after, err := os.ReadFile(req.Transfer.Path)
	if err != nil || string(before) != string(after) {
		t.Fatalf("existing output changed, error %v", err)
	}
}

func TestSQLiteQueryExportRejectsUnsafeSQLAndBinaryExpressions(t *testing.T) {
	req := sqliteQueryExport(t)
	for i, input := range []struct {
		sql, message string
	}{
		{"SELECT 1; SELECT 2", "single SQL statement"},
		{"SELECT 1; DELETE FROM source", "single SQL statement"},
		{"SELECT 1; ATTACH DATABASE 'unexpected.db' AS other", "single SQL statement"},
		{"SELECT 1\x00", "NUL"},
		{"PRAGMA user_version", "read-only SELECT"},
		{"EXPLAIN SELECT 1", "read-only SELECT"},
		{"SELECT load_extension('unused')", "not authorized"},
		{"SELECT X'4142' AS payload", "binary values"},
		{strings.Repeat(" ", 128*1024) + "SELECT 1", "128 KiB"},
	} {
		req.SQL = input.sql
		req.Transfer.Path = fmt.Sprintf("rejected-%d.csv", i)
		if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), input.message) {
			t.Errorf("%q returned %v, want %q", input.sql[:min(len(input.sql), 70)], err, input.message)
		}
		expectNoQueryExport(t, req.Transfer.Path)
	}
	if _, err := os.Stat("unexpected.db"); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("a chained ATTACH opened a file: %v", err)
	}
	req.Operation, req.SQL = "query", "SELECT COUNT(*) FROM source"
	if got := assertExecute(t, req).Grid.Rows[0][0].Text; got != "1" {
		t.Fatalf("source data was changed: count %s", got)
	}
}

func TestSQLiteQueryExportPreservesCSVLimits(t *testing.T) {
	req := sqliteQueryExport(t)
	wide := make([]string, transferMaxFields+1)
	for i := range wide {
		wide[i] = fmt.Sprintf("0 AS field%d", i)
	}
	for _, input := range []struct {
		name, sql, message string
	}{
		{"wide.csv", "SELECT " + strings.Join(wide, ", "), "512 fields"},
		{"row-limit.csv", fmt.Sprintf("WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n <= %d) SELECT n FROM seq", transferMaxRows), "100,000-row"},
		{"byte-limit.csv", fmt.Sprintf(`WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n <= %d)
			SELECT printf('%%0*d', 131072, n) AS field FROM seq`, transferMaxBytes/131072), "128 MiB"},
	} {
		req.SQL, req.Transfer.Path = input.sql, input.name
		if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), input.message) {
			t.Errorf("%s returned %v, want %s", input.name, err, input.message)
		}
		expectNoQueryExport(t, input.name)
	}
}

func TestServerQueryExportReadOnlyAndDialectQuoting(t *testing.T) {
	for _, fixture := range []struct{ engine, port string }{
		{"postgres", "DATAFLECT_DB_TEST_POSTGRES_PORT"},
		{"mysql", "DATAFLECT_DB_TEST_MYSQL_PORT"},
	} {
		t.Run(fixture.engine, func(t *testing.T) {
			config := tlsFixture(t, fixture.engine, fixture.port)
			t.Chdir(t.TempDir())
			db, err := connect(config, "export-query-csv")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			db.SetMaxOpenConns(1)
			req := request{Source: config, Operation: "export-query-csv", Transfer: transferRequest{Path: "sql.csv"}}
			expect := []string{"literal;literal", csvNull}
			req.SQL = "SELECT $tag$literal;literal$tag$ AS payload, NULL AS missing; -- comment"
			show := "SHOW transaction_read_only"
			if fixture.engine == "mysql" {
				if _, err := db.Exec("SET SESSION sql_mode='NO_BACKSLASH_ESCAPES,ANSI_QUOTES'"); err != nil {
					t.Fatal(err)
				}
				req.SQL = `SELECT 'literal;literal\' AS "pay;load", NULL AS missing; -- comment`
				expect[0] = `literal;literal\`
				show = "SHOW VARIABLES LIKE 'sql_mode'"
			}
			exported, err := runQueryRequest(context.Background(), db, req)
			if err != nil || exported.Transfer == nil || exported.Transfer.Rows != 1 {
				t.Fatalf("query export returned %+v, error %v", exported.Transfer, err)
			}
			if records := exportedRecords(t, req.Transfer.Path); len(records) != 2 || !slices.Equal(records[1], expect) {
				t.Fatalf("query result %+v, want %+v", records, expect)
			}
			req.Transfer.Path = "show.csv"
			req.SQL = show
			exported, err = runQueryRequest(context.Background(), db, req)
			if err != nil || exported.Transfer == nil || exported.Transfer.Rows != 1 {
				t.Fatalf("SHOW export returned %+v, error %v", exported.Transfer, err)
			}
			showValues := exportedRecords(t, req.Transfer.Path)[1]
			if fixture.engine == "postgres" && !slices.Equal(showValues, []string{"on"}) ||
				fixture.engine == "mysql" && !strings.Contains(showValues[1], "NO_BACKSLASH_ESCAPES") {
				t.Fatalf("unexpected session evidence: %+v", showValues)
			}
			req.Transfer.Path = "chained.csv"
			req.SQL = "SELECT 'a'; SELECT 'b'"
			if fixture.engine == "mysql" {
				req.SQL = `SELECT 'a\'; SELECT 'b\'`
			}
			if _, err := runQueryRequest(context.Background(), db, req); err == nil || !strings.Contains(err.Error(), "single SQL statement") {
				t.Fatalf("chained query returned %v", err)
			}
			expectNoQueryExport(t, req.Transfer.Path)
		})
	}
}

func sqliteQueryExport(t *testing.T) request {
	t.Helper()
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "export.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec("CREATE TABLE source(id INTEGER); INSERT INTO source VALUES (1)"); err != nil {
		t.Fatal(err)
	}
	return request{Source: source{Engine: "sqlite", Path: path}, Operation: "export-query-csv"}
}

func exportedRecords(t *testing.T, path string) [][]string {
	t.Helper()
	file, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	records, err := csv.NewReader(file).ReadAll()
	if err != nil {
		t.Fatal(err)
	}
	return records
}

func expectNoQueryExport(t *testing.T, path string) {
	t.Helper()
	if _, err := os.Stat(path); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("failed query export left a destination at %s: %v", path, err)
	}
	if pending, err := filepath.Glob(".dataflect-export-*"); err != nil || len(pending) != 0 {
		t.Fatalf("failed query export left temporary files: %v (%v)", pending, err)
	}
}
