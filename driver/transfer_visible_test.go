package main

import (
	"context"
	"crypto/rand"
	"database/sql"
	"encoding/csv"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"strconv"
	"strings"
	"testing"
)

const (
	visibleExportQuotedColumn = "a\" quote`"
	visibleExportStaleColumn  = "legacy field"
	visibleExportTailColumn   = "outside preview"
)

func TestSQLiteVisibleFileExports(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	config := source{Engine: "sqlite", Path: filepath.Join(dir, "visible.db")}
	db, err := sql.Open("sqlite3", config.Path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	testVisibleFileExports(t, db, config, object{Name: "fixture \" table`", Kind: "table"})
}

func TestServerVisibleFileExports(t *testing.T) {
	for _, fixture := range []struct{ engine, port string }{
		{"postgres", "DATAFLECT_DB_TEST_POSTGRES_PORT"},
		{"mysql", "DATAFLECT_DB_TEST_MYSQL_PORT"},
	} {
		t.Run(fixture.engine, func(t *testing.T) {
			t.Chdir(t.TempDir())
			config := tlsFixture(t, fixture.engine, fixture.port)
			db := catalogConnection(t, config)
			item := object{Schema: config.Database, Name: "visible_" + strings.ToLower(rand.Text()) + "_\" table`", Kind: "table"}
			if fixture.engine == "postgres" {
				item.Schema = "public"
			}
			testVisibleFileExports(t, db, config, item)
		})
	}
}

func testVisibleFileExports(t *testing.T, db *sql.DB, config source, item object) {
	t.Helper()
	ctx := context.Background()
	engine, table := config.Engine, qualified(config.Engine, item)
	binaryType := "BLOB"
	if engine == "postgres" {
		binaryType = "BYTEA"
	}
	extraFields := make([]string, 0, columnLimit-6)
	extraFields = append(extraFields, quote(engine, visibleExportStaleColumn)+" TEXT")
	for i := 7; i < columnLimit; i++ {
		extraFields = append(extraFields, fmt.Sprintf("filler_%d INTEGER", i))
	}
	extraFields = append(extraFields, quote(engine, visibleExportTailColumn)+" TEXT")
	catalogExec(t, db,
		"CREATE TABLE "+table+" (id INTEGER PRIMARY KEY, sort_rank INTEGER, note TEXT, "+quote(engine, "select")+
			" TEXT, "+quote(engine, visibleExportQuotedColumn)+" TEXT, "+quote(engine, "binary field")+" "+binaryType+", "+strings.Join(extraFields, ", ")+")",
	)
	defer catalogExec(t, db, "DROP TABLE "+table)
	const matching, total = pageSize + 5, pageSize + 15
	tx, err := db.BeginTx(ctx, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer tx.Rollback()
	for id := 1; id <= total; id++ {
		note := "IgnoreXY"
		if id <= matching {
			note = "Keep%_"
		}
		var selected, binary any = fmt.Sprintf("entry_%d", id), nil
		if id == 1 {
			selected, binary = nil, []byte{0, 255}
		} else if id == 2 {
			selected = ""
		}
		binds := dataBindings{engine: engine}
		params := []string{binds.add(id), binds.add(id % 3), binds.add(note), binds.add(selected), binds.add("O'Reilly"), binds.add(binary)}
		names := []string{"id", "sort_rank", "note", quote(engine, "select"), quote(engine, visibleExportQuotedColumn), quote(engine, "binary field")}
		statement := "INSERT INTO " + table + " (" + strings.Join(names, ", ") + ") VALUES (" + strings.Join(params, ", ") + ")"
		if _, err := tx.ExecContext(ctx, statement, binds.args...); err != nil {
			t.Fatal(err)
		}
	}
	if err := tx.Commit(); err != nil {
		t.Fatal(err)
	}
	config.ReadOnly = true
	req := request{
		Operation: "data", Source: config, Object: item,
		Filters: []filter{{Column: "note", Operator: "ends_with", Term: "%_"}},
		Sorts:   []dataSort{{Column: "sort_rank", Direction: "desc"}},
	}
	first := assertExecute(t, req).Grid
	req.Page = 1
	second := assertExecute(t, req).Grid
	wantIDs := append(dataIDs(first), dataIDs(second)...)
	if len(first.Rows) != pageSize || len(wantIDs) != matching || wantIDs[0] != "2" || wantIDs[1] != "5" ||
		first.HiddenColumns != 1 || len(first.Columns) != columnLimit {
		t.Fatalf("fixture browse did not establish a bounded multi-page sort: %v", wantIDs)
	}

	projected := []string{visibleExportQuotedColumn, "select", "id"}
	csvRequest := req
	csvRequest.Operation, csvRequest.Transfer = "export-visible-csv", transferRequest{Path: "visible.csv", Columns: projected}
	jsonRequest := req
	jsonRequest.Operation, jsonRequest.Transfer = "export-visible-jsonl", transferRequest{Path: "visible.jsonl", Columns: projected}

	for _, export := range []request{csvRequest, jsonRequest} {
		if result := assertExecute(t, export).Transfer; result == nil || result.Rows != matching {
			t.Fatalf("%s result %v, expected %d rows", export.Operation, result, matching)
		}
		before := visibleExportContents(t, export.Transfer.Path)
		// A valid second export may not replace the first complete file.
		if result, err := execute(ctx, export); !errors.Is(err, errExportPathExists) || result.Transfer != nil {
			t.Fatalf("%s overwrite returned %v, %v", export.Operation, result, err)
		}
		if got := visibleExportContents(t, export.Transfer.Path); got != before {
			t.Fatalf("%s overwrite altered published bytes", export.Operation)
		}
	}

	records, err := csv.NewReader(strings.NewReader(visibleExportContents(t, csvRequest.Transfer.Path))).ReadAll()
	if err != nil || len(records) != matching+1 || !reflect.DeepEqual(records[0], projected) {
		t.Fatalf("CSV projection header/count: %v, %v", records, err)
	}
	jsonLines := strings.Split(strings.TrimSuffix(visibleExportContents(t, jsonRequest.Transfer.Path), "\n"), "\n")
	if len(jsonLines) != matching {
		t.Fatalf("JSON Lines projection count: %d", len(jsonLines))
	}
	quotedKey, err := json.Marshal(visibleExportQuotedColumn)
	if err != nil {
		t.Fatal(err)
	}
	for index, id := range wantIDs {
		csvCell, jsonCell := "entry_"+id, strconv.Quote("entry_"+id)
		switch id {
		case "1":
			csvCell, jsonCell = csvNull, "null"
		case "2":
			csvCell, jsonCell = csvEmpty, `""`
		}
		if want := []string{"O'Reilly", csvCell, id}; !reflect.DeepEqual(records[index+1], want) {
			t.Fatalf("CSV row %d = %v, want %v", index, records[index+1], want)
		}
		if want := fmt.Sprintf(`{%s:"O'Reilly","select":%s,"id":%s}`, quotedKey, jsonCell, id); jsonLines[index] != want {
			t.Fatalf("JSON Lines row %d = %s, want %s", index, jsonLines[index], want)
		}
	}

	// A visible binary value still follows each format's existing contract.
	csvRequest.Filters = []filter{{Column: "id", Operator: "equals", Term: "1"}}
	csvRequest.Transfer = transferRequest{Path: "binary.csv", Columns: []string{"binary field", "id"}}
	assertVisibleExportRefused(t, csvRequest, "binary values")
	jsonRequest.Filters = csvRequest.Filters
	jsonRequest.Transfer = transferRequest{Path: "binary.jsonl", Columns: csvRequest.Transfer.Columns}
	if result := assertExecute(t, jsonRequest).Transfer; result == nil || result.Rows != 1 {
		t.Fatalf("binary JSON Lines result: %+v", result)
	}
	if got := visibleExportContents(t, jsonRequest.Transfer.Path); got != `{"binary field":{"$binary":"AP8="},"id":1}`+"\n" {
		t.Fatalf("binary JSON Lines = %q", got)
	}

	for _, format := range []string{"csv", "jsonl"} {
		refusal := req
		refusal.Operation, refusal.Transfer.Path = "export-visible-"+format, "refused."+format
		for _, bad := range []struct {
			columns []string
			message string
		}{
			{nil, "1 to 32"},
			{[]string{}, "1 to 32"},
			{make([]string, columnLimit+1), "1 to 32"},
			{[]string{"id", "id"}, "only once"},
			{[]string{"iD"}, "no longer visible"},
			{[]string{"id", "unknown"}, "no longer visible"},
			{[]string{visibleExportTailColumn}, "no longer visible"},
		} {
			refusal.Transfer.Columns = bad.columns
			assertVisibleExportRefused(t, refusal, bad.message)
		}
		refusal.Transfer.Columns = projected
		refusal.Filters = []filter{{Column: "no such column", Operator: "equals", Term: "x"}}
		assertVisibleExportRefused(t, refusal, "choose a column")
		refusal.Filters = nil
		refusal.Object.Kind = "view"
		assertVisibleExportRefused(t, refusal, "catalog identity")

		for _, operation := range []string{"export-" + format, "export-matching-" + format} {
			legacy := req
			legacy.Operation = operation
			legacy.Transfer = transferRequest{Path: "legacy." + format, Columns: projected}
			assertVisibleExportRefused(t, legacy, "Use visible-column export to select columns")
		}
	}

	// Revalidate the exact list after a real schema change instead of silently
	// replacing it with whichever preview columns are now available.
	catalogExec(t, db, "ALTER TABLE "+table+" DROP COLUMN "+quote(engine, visibleExportStaleColumn))
	for _, format := range []string{"csv", "jsonl"} {
		stale := req
		stale.Operation = "export-visible-" + format
		stale.Transfer = transferRequest{Path: "stale." + format, Columns: []string{"id", visibleExportStaleColumn}}
		assertVisibleExportRefused(t, stale, "no longer visible")
	}
}

func TestMySQLVisibleFileExportRequiresPreviewPermission(t *testing.T) {
	t.Chdir(t.TempDir())
	config := catalogFixture(t, "mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD")
	reader := config
	reader.User = os.Getenv("DATAFLECT_DB_TEST_MYSQL_RELATIONSHIP_READER_USER")
	if reader.User == "" {
		t.Skip("requires a dedicated restricted reader login")
	}
	reader.Password = os.Getenv("DATAFLECT_DB_TEST_MYSQL_RELATIONSHIP_READER_PASSWORD")
	reader.ReadOnly = true
	item := object{Schema: config.Database, Name: "visible_acl_" + strings.ToLower(rand.Text()), Kind: "table"}
	table := qualified(config.Engine, item)
	db := catalogConnection(t, config)
	catalogExec(t, db, "CREATE TABLE "+table+" (id int PRIMARY KEY, concealed text)", "INSERT INTO "+table+" VALUES (1, 'private')")
	t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+table) })
	identity := quote(config.Engine, reader.User) + "@'%'"
	catalogExec(t, db, "GRANT SELECT (id) ON "+table+" TO "+identity)
	t.Cleanup(func() { catalogExec(t, db, "REVOKE SELECT (id) ON "+table+" FROM "+identity) })
	req := request{Source: reader, Object: item}
	for _, format := range []string{"csv", "jsonl"} {
		req.Operation = "export-visible-" + format
		req.Transfer = transferRequest{Path: "forbidden." + format, Columns: []string{"id"}}
		assertVisibleExportRefused(t, req, "")
	}
}

func assertVisibleExportRefused(t *testing.T, req request, expected string) {
	t.Helper()
	result, err := execute(context.Background(), req)
	if err == nil || !strings.Contains(err.Error(), expected) || result.Transfer != nil {
		t.Fatalf("%s %q (%v) returned %+v, %v; expected %q", req.Operation, req.Transfer.Path, req.Transfer.Columns, result, err, expected)
	}
	if _, err := os.Stat(req.Transfer.Path); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("refused export left destination %q: %v", req.Transfer.Path, err)
	}
	if pending, err := filepath.Glob(".dataflect-export-*"); err != nil || len(pending) != 0 {
		t.Fatalf("refused export left pending files: %v, %v", pending, err)
	}
}

func visibleExportContents(t *testing.T, path string) string {
	t.Helper()
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	return string(data)
}
