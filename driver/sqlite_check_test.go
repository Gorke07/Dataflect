package main

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"testing"
	"time"
)

func newSQLiteCheckFixture(t *testing.T, schema string) (*sql.DB, request) {
	t.Helper()
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "check.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = db.Close() })
	if _, err := db.Exec(schema); err != nil {
		t.Fatal(err)
	}
	return db, request{Source: source{Engine: "sqlite", Path: path}}
}

func TestSQLiteChecksReturnAPristineEmptyGridAndKeepFileBytes(t *testing.T) {
	_, req := newSQLiteCheckFixture(t, `CREATE TABLE parent(id INTEGER PRIMARY KEY);
		CREATE TABLE child(id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES parent(id));
		INSERT INTO parent VALUES(10); INSERT INTO child VALUES(1,10);`)
	before, err := os.ReadFile(req.Source.Path)
	if err != nil {
		t.Fatal(err)
	}
	for _, test := range []struct {
		operation string
		columns   []string
	}{
		{"sqlite-quick-check", []string{"Issue"}},
		{"sqlite-full-check", []string{"Issue"}},
		{"sqlite-foreign-key-check", []string{"Table", "Row ID", "Parent table", "Constraint"}},
	} {
		t.Run(test.operation, func(t *testing.T) {
			req := req
			req.Operation = test.operation
			if operationTimeout(req.Operation) != 90*time.Second {
				t.Fatal("SQLite checks require the bounded maintenance timeout")
			}
			req.SQL = "DELETE FROM child" // Only fixed native statements may run.
			result := assertExecute(t, req).Grid
			if result == nil || !slices.Equal(result.Columns, test.columns) || len(result.Rows) != 0 || result.MoreRows {
				t.Fatalf("unexpected clean check: %+v", result)
			}
			wire, err := json.Marshal(result)
			if err != nil || !bytes.Contains(wire, []byte(`"rows":[]`)) {
				t.Fatalf("unexpected empty check wire: %s (%v)", wire, err)
			}
		})
	}
	if after, err := os.ReadFile(req.Source.Path); err != nil || !bytes.Equal(after, before) {
		t.Fatalf("read-only checks changed the file (%v)", err)
	}
}

func TestSQLiteChecksReportIntegrityIssuesAtAndBeyondCap(t *testing.T) {
	for _, count := range []int{sqliteCheckIssueLimit, sqliteCheckIssueLimit + 1} {
		t.Run(strconv.Itoa(count), func(t *testing.T) {
			db, req := newSQLiteCheckFixture(t, `CREATE TABLE scores (score INTEGER /* no */);
				WITH RECURSIVE series(v) AS (VALUES(1) UNION ALL SELECT v+1 FROM series WHERE v<`+strconv.Itoa(count)+`)
				INSERT INTO scores SELECT NULL FROM series;`)
			// Change only the fixture's schema text, leaving its NULL records in place.
			rewriteSQLiteCheckFixture(t, db, req.Source.Path, "/* no */", "NOT NULL")
			for _, operation := range []string{"sqlite-quick-check", "sqlite-full-check"} {
				req.Operation = operation
				result := assertExecute(t, req).Grid
				if !slices.Equal(result.Columns, []string{"Issue"}) || len(result.Rows) != sqliteCheckIssueLimit || result.MoreRows != (count > sqliteCheckIssueLimit) ||
					!strings.Contains(result.Rows[0][0].Text, "NULL value in scores.score") {
					t.Fatalf("%s expected 100 of %d issues, got %d (more=%v)", operation, count, len(result.Rows), result.MoreRows)
				}
			}
		})
	}
}

func TestSQLiteFullCheckVerifiesIndexContent(t *testing.T) {
	db, req := newSQLiteCheckFixture(t, `CREATE TABLE inventory(id INTEGER PRIMARY KEY, code TEXT);
		CREATE INDEX stale_index ON inventory(code);
		INSERT INTO inventory VALUES(1,'first'),(2,'second');`)
	// Redirect the fixture's index definition while keeping the existing index keys.
	rewriteSQLiteCheckFixture(t, db, req.Source.Path, "ON inventory(code)", "ON inventory(id  )")
	req.Operation = "sqlite-full-check"
	full := assertExecute(t, req).Grid
	if len(full.Rows) != 2 || full.MoreRows || !strings.Contains(full.Rows[0][0].Text, "missing from index stale_index") {
		t.Fatalf("full check did not diagnose the stale index: %+v", full)
	}
	req.Operation = "sqlite-quick-check"
	if quick := assertExecute(t, req).Grid; len(quick.Rows) != 0 || quick.MoreRows {
		t.Fatalf("quick check should skip index content: %+v", quick)
	}
}

func rewriteSQLiteCheckFixture(t *testing.T, db *sql.DB, path, before, after string) {
	t.Helper()
	if err := db.Close(); err != nil {
		t.Fatal(err)
	}
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if len(before) != len(after) || bytes.Count(data, []byte(before)) != 1 {
		t.Fatal("invalid fixture rewrite")
	}
	if err := os.WriteFile(path, bytes.Replace(data, []byte(before), []byte(after), 1), 0600); err != nil {
		t.Fatal(err)
	}
}

func TestSQLiteForeignKeyCheckPreservesMissingRowIDAndCapsRows(t *testing.T) {
	db, req := newSQLiteCheckFixture(t, `PRAGMA foreign_keys=OFF;
		CREATE TABLE parent(id INTEGER PRIMARY KEY);
		CREATE TABLE with_rowid(id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES parent(id));
		CREATE TABLE "without`+"\u202e"+`rowid"(id TEXT PRIMARY KEY, parent_id INTEGER REFERENCES parent(id)) WITHOUT ROWID;
		INSERT INTO with_rowid VALUES(7,404);
		INSERT INTO "without`+"\u202e"+`rowid" VALUES('child',404);`)
	req.Operation = "sqlite-foreign-key-check"
	result := assertExecute(t, req).Grid
	if result.MoreRows || len(result.Rows) != 2 || !slices.Equal(result.Columns, []string{"Table", "Row ID", "Parent table", "Constraint"}) {
		t.Fatalf("unexpected foreign-key result: %+v", result)
	}
	byTable := make(map[string][]value)
	for _, row := range result.Rows {
		byTable[row[0].Text] = row[1:]
	}
	for table, rowID := range map[string]value{"with_rowid": {Kind: "text", Text: "7"}, "without�rowid": {Kind: "null"}} {
		want := []value{rowID, {Kind: "text", Text: "parent"}, {Kind: "text", Text: "0"}}
		if !slices.Equal(byTable[table], want) {
			t.Fatalf("wrong foreign-key issue for %q: %+v", table, byTable[table])
		}
	}
	if _, err := db.Exec(`WITH RECURSIVE series(v) AS (VALUES(1000) UNION ALL SELECT v+1 FROM series WHERE v<1097)
		INSERT INTO with_rowid SELECT v,404 FROM series;`); err != nil {
		t.Fatal(err)
	}
	if grid := assertExecute(t, req).Grid; grid.MoreRows || len(grid.Rows) != sqliteCheckIssueLimit {
		t.Fatalf("exact cap was marked incomplete: more=%v len=%d", grid.MoreRows, len(grid.Rows))
	}
	if _, err := db.Exec("INSERT INTO with_rowid VALUES(1098,404)"); err != nil {
		t.Fatal(err)
	}
	if grid := assertExecute(t, req).Grid; !grid.MoreRows || len(grid.Rows) != sqliteCheckIssueLimit {
		t.Fatalf("extra inspected row did not mark cap: more=%v len=%d", grid.MoreRows, len(grid.Rows))
	}
}

func TestSQLiteCheckErrorsNeverReturnPartialGrid(t *testing.T) {
	_, req := newSQLiteCheckFixture(t, `CREATE TABLE parent(id INTEGER PRIMARY KEY);
		CREATE TABLE bad(id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES parent(missing));`)
	req.Operation = "sqlite-foreign-key-check"
	if result, err := execute(context.Background(), req); err == nil || result.Grid != nil {
		t.Fatalf("unexpected error result: %+v (%v)", result.Grid, err)
	}
	cancelled, cancel := context.WithCancel(context.Background())
	cancel()
	if result, err := execute(cancelled, req); !errors.Is(err, context.Canceled) || result.Grid != nil {
		t.Fatalf("cancelled check returned %+v (%v)", result.Grid, err)
	}
	badFile := filepath.Join(t.TempDir(), "not-a-database.db")
	if err := os.WriteFile(badFile, []byte("not a database"), 0600); err != nil {
		t.Fatal(err)
	}
	req.Operation = "sqlite-quick-check"
	req.Source.Path = badFile
	if result, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "inside its workspace folder") || result.Grid != nil {
		t.Fatalf("outside check did not use existing path scope: %+v (%v)", result.Grid, err)
	}
	req.Source.Path = "invalid.db"
	if err := os.WriteFile(req.Source.Path, []byte("not a database"), 0600); err != nil {
		t.Fatal(err)
	}
	req.Source.Path, _ = filepath.Abs(req.Source.Path)
	if result, err := execute(context.Background(), req); err == nil || result.Grid != nil {
		t.Fatalf("invalid database returned a successful grid: %+v (%v)", result.Grid, err)
	}
	req.Source = source{Engine: "postgres"}
	if result, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "require a workspace SQLite file") || result.Grid != nil {
		t.Fatalf("non-SQLite input did not fail before connecting: %+v (%v)", result.Grid, err)
	}
}
