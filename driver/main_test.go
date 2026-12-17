package main

import (
	"context"
	"crypto/rand"
	"database/sql"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"testing"
)

func assertExecute(t *testing.T, req request) response {
	t.Helper()
	result, err := execute(context.Background(), req)
	if err != nil {
		t.Fatal(err)
	}
	return result
}

func TestSQLiteLiveWALAndStagedTransaction(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "orders.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()

	_, err = db.Exec(`PRAGMA journal_mode=WAL;
		CREATE TABLE "orders ""2026""" (id INTEGER PRIMARY KEY, amount INTEGER, note TEXT, payload BLOB);
		INSERT INTO "orders ""2026""" VALUES (1,42,NULL,zeroblob(9*1024*1024)), (2,84,'start',NULL);
	`)
	if err != nil {
		t.Fatal(err)
	}
	base := request{Source: source{Engine: "sqlite", Path: path}, Operation: "objects"}
	result := assertExecute(t, base)
	if len(result.Objects) != 1 {
		t.Fatalf("expected one object: %+v", result.Objects)
	}
	base.Object = result.Objects[0]
	base.Operation = "data"
	data := assertExecute(t, base).Grid
	if len(data.Rows) != 2 || data.Rows[0][2].Kind != "null" || data.Rows[0][3].Kind != "blob" {
		t.Fatalf("unexpected grid: %+v", data)
	}

	base.Filters = []filter{{Column: "note", Term: "STA"}}
	if filtered := assertExecute(t, base).Grid; len(filtered.Rows) != 1 || filtered.Rows[0][0].Text != "2" {
		t.Fatalf("unexpected filtered data: %+v", filtered)
	}
	base.Filters = nil
	base.Operation = "query"
	base.SQL = `SELECT sum(amount) FROM "orders ""2026"""`
	if got := assertExecute(t, base).Grid.Rows[0][0].Text; got != "126" {
		t.Fatalf("sum = %s", got)
	}
	base.SQL = `DELETE FROM "orders ""2026"""`
	if _, err := execute(context.Background(), base); err == nil {
		t.Fatal("read-only mode allowed DELETE")
	}
	base.SQL = `ATTACH DATABASE 'outside.db' AS outside`
	if _, err := execute(context.Background(), base); err == nil {
		t.Fatal("read-only mode allowed ATTACH")
	}

	changeFor := func(row int, replacement string) change {
		before := make(map[string]value, len(data.Columns))
		for index, column := range data.Columns {
			before[column] = data.Rows[row][index]
		}
		return change{Column: "amount", Original: before, Replacement: value{Kind: "text", Text: replacement}}
	}
	base.Operation = "plan"
	base.Changes = []change{changeFor(0, "43"), changeFor(1, "85")}
	if got := assertExecute(t, base).Updates[0]; len(got.Args) != 3 {
		t.Fatalf("invalid plan: %+v", got)
	}
	_, err = db.Exec(`UPDATE "orders ""2026""" SET amount=100 WHERE id=2`)
	if err != nil {
		t.Fatal(err)
	}
	base.Operation = "apply"
	if _, err := execute(context.Background(), base); err == nil {
		t.Fatal("expected optimistic conflict")
	}
	var current int
	if err := db.QueryRow(`SELECT amount FROM "orders ""2026""" WHERE id=1`).Scan(&current); err != nil || current != 42 {
		t.Fatalf("first edit was not rolled back: value %d, error %v", current, err)
	}
	base.Changes = base.Changes[:1]
	assertExecute(t, base)
	if err := db.QueryRow(`SELECT amount FROM "orders ""2026""" WHERE id=1`).Scan(&current); err != nil || current != 43 {
		t.Fatalf("edit was not applied: value %d, error %v", current, err)
	}
}

func TestPostgresDriver(t *testing.T) {
	port := os.Getenv("DATAFLECT_DB_TEST_POSTGRES_PORT")
	if port == "" {
		t.Skip("requires isolated PostgreSQL fixture")
	}
	base := request{Source: source{
		Engine: "postgres", Host: "127.0.0.1", Port: parseTestPort(t, port), Database: "postgres",
		User: "db_test", Password: os.Getenv("DATAFLECT_DB_TEST_POSTGRES_PASSWORD"), LocalPlaintext: true,
	}, Operation: "objects"}
	setup, err := connect(base.Source, "objects")
	if err != nil {
		t.Fatal(err)
	}
	defer setup.Close()
	schema := "dataflect_driver_" + strings.ToLower(rand.Text())
	base.Object = object{Schema: schema, Name: "orders", Kind: "table"}
	table := qualified(base.Source.Engine, base.Object)
	if _, err := setup.Exec("CREATE SCHEMA " + quote("postgres", schema)); err != nil {
		t.Fatal(err)
	}
	defer func() {
		if _, err := setup.Exec("DROP SCHEMA " + quote("postgres", schema) + " CASCADE"); err != nil {
			t.Error(err)
		}
	}()
	if _, err := setup.Exec("CREATE TABLE " + table + " (id integer PRIMARY KEY, amount numeric NOT NULL)"); err != nil {
		t.Fatal(err)
	}
	if _, err := setup.Exec("INSERT INTO " + table + " VALUES (1, 42)"); err != nil {
		t.Fatal(err)
	}
	result := assertExecute(t, base)
	if !slices.Contains(result.Objects, base.Object) {
		t.Fatalf("unexpected objects: %+v", result.Objects)
	}
	base.Operation = "columns"
	if got := assertExecute(t, base).Grid.Rows[0][4].Text; got != "1" {
		t.Fatalf("primary key = %s", got)
	}
	base.Operation = "definition"
	if got := assertExecute(t, base).Definition; len(got) < 50 {
		t.Fatalf("short definition: %s", got)
	}
	base.Operation = "query"
	base.SQL = "SELECT current_setting('application_name')"
	if got := assertExecute(t, base).Grid.Rows[0][0].Text; got != "Dataflect Database Manager" {
		t.Fatalf("connection audit application name = %s", got)
	}
	base.SQL = "/* outer /* nested */ INTO */ SELECT $literal$INTO$literal$"
	if got := assertExecute(t, base).Grid.Rows[0][0].Text; got != "INTO" {
		t.Fatalf("dollar-quoted scalar = %s", got)
	}
	base.SQL = "SELECT amount FROM " + table
	if got := assertExecute(t, base).Grid.Rows[0][0].Text; got != "42" {
		t.Fatalf("amount = %s", got)
	}
	base.SQL = "WITH edited AS (UPDATE " + table + " SET amount=999 RETURNING amount) SELECT * FROM edited"
	if _, err := execute(context.Background(), base); err == nil {
		t.Fatal("read-only mode allowed UPDATE")
	}
	base.Operation = "apply"
	base.Changes = []change{{Column: "amount", Original: map[string]value{"id": {Kind: "text", Text: "1"}, "amount": {Kind: "text", Text: "42"}}, Replacement: value{Kind: "text", Text: "43"}}}
	assertExecute(t, base)
	base.Operation = "query"
	base.SQL = "SELECT amount FROM " + table
	if got := assertExecute(t, base).Grid.Rows[0][0].Text; got != "43" {
		t.Fatalf("updated amount = %s", got)
	}
}

func TestSQLiteRejectsNonRegularFiles(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "directory.db")
	if err := os.Mkdir(path, 0o700); err != nil {
		t.Fatal(err)
	}
	if _, err := connect(source{Engine: "sqlite", Path: path}, "objects"); err == nil {
		t.Fatal("accepted a directory as a SQLite file")
	}
}

func parseTestPort(t *testing.T, text string) uint16 {
	t.Helper()
	port, err := strconv.ParseUint(text, 10, 16)
	if err != nil {
		t.Fatal(err)
	}
	return uint16(port)
}

func TestServerQueryBlocksFileOutput(t *testing.T) {
	for _, query := range []string{
		"SELECT 1 INTO OUTFILE '/tmp/output'",
		"SELECT 2--1 INTO /* ignored */ OUTFILE '/tmp/output'",
		"SELECT 1 /*! INTO OUTFILE '/tmp/output' */",
	} {
		if checkServerQuery("mysql", query) == nil {
			t.Fatalf("query accepted: %s", query)
		}
	}
	if err := checkServerQuery("mysql", "SELECT 'INTO' -- comment"); err != nil {
		t.Fatal(err)
	}
}

func TestPostgresReadQueriesAcceptDialectQuoting(t *testing.T) {
	for _, query := range []string{
		"/* outer /* inner */ INTO */ SELECT $$INTO$$",
		"SELECT $memo$INTO 'literal'$memo$",
		"SELECT E'it\\'s INTO a literal'",
	} {
		if err := checkServerQuery("postgres", query); err != nil {
			t.Fatalf("unexpected error for %q: %v", query, err)
		}
	}
}

func TestConnectionRejectsUnverifiedTransportOptions(t *testing.T) {
	for _, config := range []source{
		{Host: "db.example.com", LocalPlaintext: true},
		{Host: "127.0.0.1", LocalPlaintext: true, CACertificatePEM: "pem"},
		{Host: "db.example.com", CACertificatePEM: "   "},
		{Host: "db.example.com", CACertificatePEM: "pem"},
	} {
		if _, err := tlsSettings(config); err == nil {
			t.Fatalf("accepted invalid TLS settings: %+v", config)
		}
	}
}

func TestReadOnlyConnectionRejectsWrites(t *testing.T) {
	config := source{Engine: "postgres", ReadOnly: true}
	for _, operation := range []string{"apply", "import-csv"} {
		if _, err := connect(config, operation); err == nil || err.Error() != "This connection is read-only." {
			t.Fatalf("unexpected result for %s: %v", operation, err)
		}
	}
}
