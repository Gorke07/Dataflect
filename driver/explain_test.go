package main

import (
	"context"
	"database/sql"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

func TestExplainSQLGuard(t *testing.T) {
	for _, valid := range []struct {
		engine, mode, statement string
	}{
		{"sqlite", "", "/* SQL */ WITH input AS (SELECT ';' AS [in;to]) SELECT [in;to] FROM input; -- tail"},
		{"sqlite", "", "SELECT `semi;colon`, 'it''s literal; DELETE' FROM sample"},
		{"postgres", "", `/* outer /* inner */ tail */ SELECT $tag$;DELETE$tag$, E'\'; UPDATE', column$tag$ FROM sample;`},
		{"mysql", "", `# note` + "\n" + `SELECT 'don\'t execute; DELETE', REPLACE('old', 'o', 'a'); -- tail`},
		{"mysql", "NO_BACKSLASH_ESCAPES,ANSI_QUOTES", `SELECT 'backslash\', "col;umn" FROM sample;`},
	} {
		if err := checkExplainQuery(valid.engine, valid.statement, valid.mode); err != nil {
			t.Errorf("%s rejected %q: %v", valid.engine, valid.statement, err)
		}
	}
	for _, invalid := range []struct {
		engine, mode, statement, expected string
	}{
		{"sqlite", "", "SELECT 1; /* harmless */ DELETE FROM sample", "single SQL statement"},
		{"sqlite", "", "SELECT 1; SELECT 2", "single SQL statement"},
		{"sqlite", "", "SELECT 1;;", "single SQL statement"},
		{"sqlite", "", "; SELECT 1", "SELECT or WITH"},
		{"sqlite", "", "PRAGMA user_version=10", "SELECT or WITH"},
		{"sqlite", "", "EXPLAIN SELECT 1", "SELECT or WITH"},
		{"sqlite", "", "SELECT 1\x00", "NUL"},
		{"sqlite", "", "SELECT 'open", "Close the quoted"},
		{"sqlite", "", "SELECT [open", "Close the bracketed"},
		{"postgres", "", "EXPLAIN ANALYZE SELECT 1", "SELECT or WITH"},
		{"postgres", "", "WITH changed AS (UPDATE sample SET id = 1 RETURNING id) SELECT id FROM changed", "read-only"},
		{"postgres", "", "SELECT * FROM sample FOR /* comment */ SHARE", "read-only"},
		{"postgres", "", "SELECT 1; -- comment\rSELECT 2", "single SQL statement"},
		{"mysql", "", "/*!80000 ANALYZE */ SELECT 1", "Executable comments"},
		{"mysql", "", "SELECT 1; /*M! SELECT 2 */", "Executable comments"},
		{"mysql", "", "SELECT * FROM sample LOCK IN SHARE MODE", "read-only"},
		{"mysql", "", `SELECT 1 INTO OUTFILE '/unused'`, "SELECT INTO"},
		{"mysql", "NO_BACKSLASH_ESCAPES", `SELECT 'ends with \'; SELECT 'another\'`, "single SQL statement"},
	} {
		err := checkExplainQuery(invalid.engine, invalid.statement, invalid.mode)
		if err == nil || !strings.Contains(err.Error(), invalid.expected) {
			t.Errorf("%s %q returned %v, want %q", invalid.engine, invalid.statement, err, invalid.expected)
		}
	}
}

func TestSQLiteExplainReturnsPlanWithoutExecutingQuery(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "plan.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec(`CREATE TABLE orders (id INTEGER, total INTEGER);
		CREATE INDEX orders_by_id ON orders(id);
		INSERT INTO orders VALUES (1, 84);`); err != nil {
		t.Fatal(err)
	}
	req := request{
		Source: source{Engine: "sqlite", Path: path}, Operation: "explain",
		SQL: "SELECT abs(-9223372036854775808) FROM orders WHERE id = 1; -- final delimiter",
	}
	plan := assertExecute(t, req).Grid
	if !slices.Equal(plan.Columns, []string{"id", "parent", "notused", "detail"}) || len(plan.Rows) == 0 ||
		!strings.Contains(plan.Rows[0][3].Text, "orders_by_id") {
		t.Fatalf("expected SQLite index plan: %+v", plan)
	}
	req.Operation = "query"
	if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "integer overflow") {
		t.Fatalf("running the underlying query should raise integer overflow, got %v", err)
	}
	req.Operation = "explain"
	req.SQL = "SELECT load_extension('unused')"
	if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "not authorized") {
		t.Fatalf("SQLite authorizer should reject extension loading during planning, got %v", err)
	}
	req.SQL = "SELECT * FROM orders; DELETE FROM orders"
	if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "single SQL statement") {
		t.Fatalf("expected multi-statement rejection, got %v", err)
	}
}

func TestServerExplainReturnsPlan(t *testing.T) {
	for _, test := range []struct {
		engine, fixture, column, query string
	}{
		{"postgres", "DATAFLECT_DB_TEST_POSTGRES_PORT", "QUERY PLAN", "SELECT 1 / (n - n) FROM generate_series(1, 3) AS n"},
		{"mysql", "DATAFLECT_DB_TEST_MYSQL_PORT", "select_type", "WITH input AS (SELECT 1 AS id) SELECT id FROM input"},
	} {
		t.Run(test.engine, func(t *testing.T) {
			req := request{Source: tlsFixture(t, test.engine, test.fixture), Operation: "explain", SQL: test.query}
			plan := assertExecute(t, req).Grid
			if !slices.Contains(plan.Columns, test.column) || len(plan.Rows) == 0 {
				t.Fatalf("expected %s estimated plan: %+v", test.engine, plan)
			}
			if test.engine == "postgres" {
				req.Operation = "query"
				if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "division by zero") {
					t.Fatalf("running the underlying query should raise division by zero, got %v", err)
				}
			}
		})
	}
}
