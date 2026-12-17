package main

import (
	"context"
	"database/sql"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestSQLiteMigrationReplaysOnPrivateWALSnapshot(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	scratch := t.TempDir()
	t.Setenv("TMPDIR", scratch)
	path := filepath.Join(dir, "application.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec(`PRAGMA page_size=8192;
		PRAGMA journal_mode=WAL;
		CREATE TABLE accounts (id INTEGER PRIMARY KEY) STRICT;
		INSERT INTO accounts VALUES (1);`); err != nil {
		t.Fatal(err)
	}
	steps := []migrationStep{
		{Kind: "add-column", Table: "accounts", SQL: `ALTER TABLE main."accounts" ADD COLUMN "note; here" TEXT DEFAULT NULL;`},
		{Kind: "create-table", Table: "tags", SQL: `CREATE TABLE "tags" (id INTEGER PRIMARY KEY AUTOINCREMENT, owner INTEGER REFERENCES accounts(id), name TEXT UNIQUE, memo TEXT DEFAULT ';') STRICT
;
-- generated statement`},
		{Kind: "create-table", Table: "labels", SQL: `CREATE TABLE labels (tag INTEGER REFERENCES tags(id), name TEXT, PRIMARY KEY (tag, name)) WITHOUT ROWID;`},
	}
	req := request{Source: source{Engine: "sqlite", Path: path, ReadOnly: true}, Operation: "validate-sqlite-migration", Migration: steps}
	for attempt := 0; attempt < 2; attempt++ {
		result := assertExecute(t, req)
		if result.MigrationValidated != len(steps) {
			t.Fatalf("validation acknowledgement: %+v", result)
		}
	}
	req.Migration = append(steps, migrationStep{Kind: "create-table", Table: "tags", SQL: `CREATE TABLE tags (id INTEGER);`})
	result, err := execute(context.Background(), req)
	if err == nil || !strings.Contains(err.Error(), "Migration statement 4") || result.MigrationValidated != 0 {
		t.Fatalf("conflicting step got response %+v and error %v", result, err)
	}
	var sourceRows, newTables, addedColumns int
	if err := db.QueryRow(`SELECT (SELECT COUNT(*) FROM accounts),
		(SELECT COUNT(*) FROM sqlite_schema WHERE name IN ('tags','labels')),
		(SELECT COUNT(*) FROM pragma_table_xinfo('accounts') WHERE name = 'note; here')`).Scan(&sourceRows, &newTables, &addedColumns); err != nil {
		t.Fatal(err)
	}
	if sourceRows != 1 || newTables != 0 || addedColumns != 0 {
		t.Fatalf("source mutated: rows=%d tables=%d columns=%d", sourceRows, newTables, addedColumns)
	}
	if files, err := os.ReadDir(scratch); err != nil || len(files) != 0 {
		t.Fatalf("scratch should be empty after both success and failure: %v, %v", files, err)
	}
}

func TestSQLiteMigrationRejectsCommandsOutsideThePreviewContract(t *testing.T) {
	for _, step := range []migrationStep{
		{Kind: "create-table", Table: "t", SQL: "CREATE TABLE t AS SELECT 1"},
		{Kind: "create-table", Table: "t", SQL: "CREATE VIRTUAL TABLE t USING fts5(data)"},
		{Kind: "create-table", Table: "t", SQL: "CREATE TABLE t (id); ATTACH '/tmp/outside.db' AS other"},
		{Kind: "create-table", Table: "t", SQL: "CREATE TEMP TABLE t (id)"},
		{Kind: "create-table", Table: "t", SQL: "CREATE TABLE temp.t (id)"},
		{Kind: "create-table", Table: "t", SQL: "CREATE TABLE IF NOT EXISTS t(id)"},
		{Kind: "create-table", Table: "different", SQL: "CREATE TABLE t (id)"},
		{Kind: "create-table", Table: "t", SQL: "CREATE TABLE t (id)\x00"},
		{Kind: "create-table", Table: "sqlite_sequence", SQL: "CREATE TABLE sqlite_sequence (id)"},
		{Kind: "add-column", Table: "t", SQL: "ALTER TABLE t DROP COLUMN data"},
		{Kind: "add-column", Table: "t", SQL: "ALTER TABLE t RENAME TO changed"},
		{Kind: "add-column", Table: "t", SQL: "ALTER TABLE t ADD COLUMN bad TEXT NOT NULL"},
		{Kind: "add-column", Table: "t", SQL: "ALTER TABLE t ADD COLUMN bad TEXT DEFAULT (load_extension('outside'))"},
		{Kind: "add-column", Table: "t", SQL: "ALTER TABLE t ADD COLUMN bad TEXT; PRAGMA writable_schema=ON"},
		{Kind: "add-column", Table: "t", SQL: "ALTER TABLE t ADD COLUMN bad TEXT; COMMIT"},
	} {
		if err := checkMigrationStep(step); err == nil {
			t.Errorf("accepted SQL outside the preview contract: %q", step.SQL)
		}
	}
}

func TestSQLiteMigrationNativeAuthorizerAndRollback(t *testing.T) {
	ctx := context.Background()
	db, err := sql.Open("dataflect-sqlite", ":memory:")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	conn, err := db.Conn(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	if _, err := conn.ExecContext(ctx, "CREATE TABLE accounts (id INTEGER); INSERT INTO accounts VALUES (7)"); err != nil {
		t.Fatal(err)
	}
	steps := []migrationStep{{Kind: "add-column", Table: "accounts", SQL: "ALTER TABLE accounts ADD COLUMN note TEXT"}}
	if err := replaySQLiteMigration(ctx, conn, steps); err != nil {
		t.Fatal(err)
	}
	for _, step := range []migrationStep{
		{Kind: "add-column", Table: "accounts", SQL: "UPDATE accounts SET id=9"},
		{Kind: "add-column", Table: "accounts", SQL: "SELECT 1"},
		{Kind: "add-column", Table: "accounts", SQL: "ALTER TABLE accounts ADD COLUMN note DEFAULT (load_extension('blocked'))"},
		{Kind: "add-column", Table: "accounts", SQL: "SELECT load_extension('blocked')"},
		{Kind: "create-table", Table: "new_table", SQL: "CREATE TABLE new_table AS SELECT * FROM accounts"},
		{Kind: "create-table", Table: "new_table", SQL: "CREATE VIRTUAL TABLE new_table USING fts5(data)"},
	} {
		if err := replaySQLiteMigration(ctx, conn, []migrationStep{step}); err == nil {
			t.Errorf("native replay accepted %q", step.SQL)
		}
	}
	var id, additions int
	if err := conn.QueryRowContext(ctx, "SELECT id, (SELECT COUNT(*) FROM pragma_table_xinfo('accounts') WHERE name='note') FROM accounts").Scan(&id, &additions); err != nil {
		t.Fatal(err)
	}
	if id != 7 || additions != 0 {
		t.Fatalf("replay transaction remained in memory: id=%d added=%d", id, additions)
	}
}

func TestSQLiteMigrationBoundsAndCancellation(t *testing.T) {
	ctx := context.Background()
	source, err := sql.Open("dataflect-sqlite", ":memory:")
	if err != nil {
		t.Fatal(err)
	}
	defer source.Close()
	if _, err := source.Exec("CREATE TABLE existing (id INTEGER)"); err != nil {
		t.Fatal(err)
	}
	target, err := sql.Open("dataflect-sqlite", ":memory:")
	if err != nil {
		t.Fatal(err)
	}
	defer target.Close()
	conn, err := target.Conn(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	if err := copySQLiteSnapshot(ctx, source, conn, 4096); err == nil || !strings.Contains(err.Error(), "snapshot size limit") {
		t.Fatalf("over-budget snapshot got %v", err)
	}
	var objects int
	if err := conn.QueryRowContext(ctx, "SELECT COUNT(*) FROM sqlite_schema").Scan(&objects); err != nil || objects != 0 {
		t.Fatalf("over-budget snapshot copied pages: objects=%d, error=%v", objects, err)
	}
	steps := []migrationStep{{Kind: "create-table", Table: "t", SQL: "CREATE TABLE t (id INTEGER)"}}
	cancelled, cancel := context.WithCancel(ctx)
	cancel()
	if _, err := validateSQLiteMigration(cancelled, source, "sqlite", steps); !errors.Is(err, context.Canceled) {
		t.Fatalf("cancelled validation got %v", err)
	}
	if _, err := validateSQLiteMigration(ctx, source, "sqlite", make([]migrationStep, migrationStepLimit+1)); err == nil || !strings.Contains(err.Error(), "250 preview statements") {
		t.Fatalf("excessive statement count got %v", err)
	}
	steps[0].SQL += strings.Repeat(" ", migrationSQLLimit)
	if _, err := validateSQLiteMigration(ctx, source, "sqlite", steps); err == nil || !strings.Contains(err.Error(), "60 KiB") {
		t.Fatalf("excessive SQL bytes got %v", err)
	}
}
