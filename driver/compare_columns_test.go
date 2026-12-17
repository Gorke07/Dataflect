package main

import (
	"context"
	"crypto/rand"
	"database/sql"
	"encoding/json"
	"fmt"
	"path/filepath"
	"strings"
	"testing"
)

func TestSQLiteCompareColumnsPreservesFullValuesAndOrderOnWideObjects(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "column-comparison.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	prefix := strings.Repeat("é", 200)
	makeFields := func(a, b string) []string {
		fields := []string{`"id" INTEGER PRIMARY KEY`, `"" TEXT`}
		for i := 0; i < 325; i++ {
			fields = append(fields, fmt.Sprintf("c%03d INT", i))
		}
		fields = append(fields, `required INTEGER NOT NULL`,
			quote("sqlite", prefix+a)+" TEXT", quote("sqlite", prefix+b)+" TEXT",
			"value TEXT DEFAULT '"+prefix+a+"'",
			`derived AS (required * 2) STORED`)
		return fields
	}
	for table, args := range map[string][2]string{"Before": {"A", "B"}, "After": {"B", "A"}} {
		if _, err := db.Exec("CREATE TABLE " + quote("sqlite", table) + " (" + strings.Join(makeFields(args[0], args[1]), ",") + ")"); err != nil {
			t.Fatal(err)
		}
	}
	if _, err := db.Exec(`CREATE VIEW "View Case" AS SELECT required AS exact_name FROM Before`); err != nil {
		t.Fatal(err)
	}
	req := request{Source: source{Engine: "sqlite", Path: path}, Operation: "compare-columns", Object: object{Name: "Before", Kind: "table"}}
	read := func(r request) []catalogColumn {
		t.Helper()
		snapshot := assertExecute(t, r).Snapshot
		if snapshot == nil || len(snapshot.Tables) != 1 || snapshot.Tables[0].Object != r.Object || snapshot.Engine != "sqlite" {
			t.Fatalf("unexpected snapshot %+v", snapshot)
		}
		table := snapshot.Tables[0]
		if table.Facets == nil || table.ForeignKeys == nil || len(table.Facets) != 0 || len(table.ForeignKeys) != 0 {
			t.Fatalf("unexpected comparison metadata: %+v", table)
		}
		return table.Columns
	}
	before := read(req)
	req.Object.Name = "After"
	after := read(req)
	if len(before) != 332 || len(after) != len(before) {
		t.Fatalf("unexpected comparison width %d / %d", len(before), len(after))
	}
	for i, want := range map[int]string{0: "id", 1: "", 326: "c324", 327: "required", 328: prefix + "A", 329: prefix + "B", 330: "value", 331: "derived"} {
		if before[i].Name != want {
			t.Fatalf("column %d: got %q, want %q", i, before[i].Name, want)
		}
	}
	if after[328].Name != before[329].Name || after[329].Name != before[328].Name || after[330].Default == nil || before[330].Default == nil ||
		*before[330].Default != "'"+prefix+"A'" || *after[330].Default != "'"+prefix+"B'" {
		t.Fatal("comparison lost long default text or declaration order")
	}
	if before[0].Nullable || before[0].PrimaryKey != 1 || !before[1].Nullable || before[327].Nullable ||
		before[330].Options != "" || before[331].Options != "Stored generated column" {
		t.Fatalf("unexpected nullable/PK/generated metadata: %+v %+v %+v", before[0], before[327], before[331])
	}
	req.Object = object{Name: "View Case", Kind: "view"}
	if view := read(req); len(view) != 1 || view[0].Name != "exact_name" {
		t.Fatalf("visible view metadata = %+v", view)
	}
	for _, invalid := range []object{{Name: "before", Kind: "table"}, {Name: "Before", Kind: "view"}, {Schema: "main", Name: "Before", Kind: "table"}} {
		req.Object = invalid
		if result, err := execute(context.Background(), req); err == nil || result.Snapshot != nil {
			t.Fatalf("forged object %+v returned %+v, %v", invalid, result, err)
		}
	}

	req.Operation = "columns"
	req.Object = object{Name: "Before", Kind: "table"}
	legacy := assertExecute(t, req).Grid
	if legacy.Rows[330][3].Kind != "truncated" || legacy.Rows[328][0].Kind != "truncated" {
		t.Fatalf("legacy columns display was changed")
	}
}

func TestLiveCompareColumnsPostgres(t *testing.T) {
	config := catalogFixture(t, "postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD")
	verifyLiveColumnComparison(t, config, "public")
}

func TestLiveCompareColumnsMySQL(t *testing.T) {
	config := catalogFixture(t, "mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD")
	verifyLiveColumnComparison(t, config, config.Database)
}

func verifyLiveColumnComparison(t *testing.T, config source, schema string) {
	t.Helper()
	db := catalogConnection(t, config)
	prefix := "cmp_" + strings.ToLower(rand.Text())
	obj := object{Schema: schema, Name: prefix, Kind: "table"}
	tableSQL := qualified(config.Engine, obj)
	defaultText := strings.Repeat("sound", 65) + "_end"
	catalogExec(t, db, "CREATE TABLE "+tableSQL+" (first INT, second INT, note VARCHAR(500) DEFAULT '"+defaultText+"', PRIMARY KEY (second,first))")
	t.Cleanup(func() {
		if _, err := db.Exec("DROP TABLE " + tableSQL); err != nil {
			t.Errorf("drop comparison table: %v", err)
		}
	})
	req := request{Source: config, Operation: "compare-columns", Object: obj}
	got := assertExecute(t, req).Snapshot
	if got == nil || len(got.Tables) != 1 || got.Tables[0].Object != obj {
		t.Fatalf("unexpected live comparison identity: %+v", got)
	}
	fields := got.Tables[0].Columns
	if len(fields) != 3 || fields[0].Name != "first" || fields[0].PrimaryKey != 2 || fields[1].Name != "second" ||
		fields[1].PrimaryKey != 1 || fields[2].Name != "note" || fields[2].Default == nil || !strings.Contains(*fields[2].Default, defaultText) {
		t.Fatalf("unexpected live column metadata: %+v", fields)
	}
	view := object{Schema: schema, Name: prefix + "_view", Kind: "view"}
	viewSQL := qualified(config.Engine, view)
	catalogExec(t, db, "CREATE VIEW "+viewSQL+" AS SELECT note AS renamed FROM "+tableSQL)
	t.Cleanup(func() {
		if _, err := db.Exec("DROP VIEW " + viewSQL); err != nil {
			t.Errorf("drop comparison view: %v", err)
		}
	})
	req.Object = view
	viewFields := assertExecute(t, req).Snapshot.Tables[0].Columns
	if len(viewFields) != 1 || viewFields[0].Name != "renamed" {
		t.Fatalf("unexpected live view metadata: %+v", viewFields)
	}

	if config.Engine == "postgres" {
		empty := object{Schema: schema, Name: prefix + "_empty", Kind: "table"}
		emptySQL := qualified(config.Engine, empty)
		catalogExec(t, db, "CREATE TABLE "+emptySQL+" ()")
		t.Cleanup(func() {
			if _, err := db.Exec("DROP TABLE " + emptySQL); err != nil {
				t.Errorf("drop empty table: %v", err)
			}
		})
		req.Object = empty
		emptyFields := assertExecute(t, req).Snapshot.Tables[0].Columns
		if emptyFields == nil || len(emptyFields) != 0 {
			t.Fatalf("unexpected live empty table metadata: %+v", emptyFields)
		}
	}
}

func TestSQLiteCompareColumnsRejectsOversizedJSONAndInvalidUTF8(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "column-limit.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	defaultText := strings.Repeat("&", compareColumnBytes/6)
	if _, err := db.Exec("CREATE TABLE fit (entry TEXT DEFAULT '" + defaultText[:len(defaultText)-200] + "')"); err != nil {
		t.Fatal(err)
	}
	if _, err := db.Exec("CREATE TABLE too_much (entry TEXT DEFAULT '" + defaultText + "')"); err != nil {
		t.Fatal(err)
	}
	if _, err := db.Exec("CREATE TABLE invalid (entry TEXT DEFAULT 'invalid" + string([]byte{0xff}) + "')"); err != nil {
		t.Fatal(err)
	}
	req := request{Source: source{Engine: "sqlite", Path: path}, Operation: "compare-columns", Object: object{Name: "fit", Kind: "table"}}
	wire, err := json.Marshal(assertExecute(t, req))
	if err != nil || len(wire)+1 > compareColumnBytes || len(wire) < compareColumnBytes-2000 {
		t.Fatalf("expected tightly bounded exact encodable metadata, got %d bytes (%v)", len(wire), err)
	}
	for name, message := range map[string]string{"too_much": "exceeds 1 MiB", "invalid": "invalid UTF-8"} {
		req.Object.Name = name
		result, err := execute(context.Background(), req)
		if err == nil || !strings.Contains(err.Error(), message) || result.Snapshot != nil {
			t.Fatalf("%s returned snapshot=%t, error=%v", name, result.Snapshot != nil, err)
		}
	}
}
