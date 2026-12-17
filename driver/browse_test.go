package main

import (
	"context"
	"crypto/rand"
	"database/sql"
	"fmt"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

func TestSQLiteDataFiltersAndCompositeSortPaging(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "data.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec(`CREATE TABLE events (id INTEGER, tenant INTEGER, score INTEGER, name TEXT, note TEXT,
		enabled BOOLEAN, PRIMARY KEY (tenant,id));
		INSERT INTO events VALUES
		(1,2,10,'Zulu','value%_',TRUE),(2,1,10,'Alpha','value%_',FALSE),
		(1,1,10,'Alpha','VALUE%_',TRUE),(2,2,12,'Bravo',NULL,TRUE),
		(3,3,9007199254740993,'Exact','O''Brien',TRUE),(4,3,9007199254740992,'Next','',TRUE);`); err != nil {
		t.Fatal(err)
	}
	req := request{Source: source{Engine: "sqlite", Path: path}, Operation: "data", Object: object{Name: "events", Kind: "table"}}
	if got := dataIDs(assertExecute(t, req).Grid); !slices.Equal(got, []string{"1", "2", "1", "2", "3", "4"}) {
		t.Fatalf("default composite primary order: %v", got)
	}
	req.Sorts = []dataSort{{Column: "score", Direction: "desc"}, {Column: "name", Direction: "asc"}}
	req.Filters = []filter{{Column: "score", Operator: "less_than", Term: "100"}}
	if got := dataIDs(assertExecute(t, req).Grid); !slices.Equal(got, []string{"2", "1", "2", "1"}) {
		t.Fatalf("explicit sort with ties recovered by PK: %v", got)
	}
	sort := []dataSort{{Column: "score", Direction: "asc"}}
	req.Sorts = sort
	req.Filters = []filter{
		{Column: "note", Operator: "ends_with", Term: "%_"},
		{Column: "score", Operator: "greater_or_equal", Term: "10"},
		{Column: "enabled", Operator: "equals", Term: "true"},
	}
	if got := dataIDs(assertExecute(t, req).Grid); !slices.Equal(got, []string{"1", "1"}) {
		t.Fatalf("literal suffix and typed combined filters: %v", got)
	}
	assertDataFilter(t, req, filter{Column: "score", Operator: "equals", Term: "9007199254740993"}, "3")
	assertDataFilter(t, req, filter{Column: "note", Operator: "is_null"}, "2")
	assertDataFilter(t, req, filter{Column: "note", Operator: "equals"}, "4")
	assertDataFilter(t, req, filter{Column: "note", Operator: "equals", Term: "O'Brien"}, "3")
	assertDataFilter(t, req, filter{Column: "note", Operator: "equals", Term: "' OR 1=1 --"})
	assertDataFilter(t, req, filter{Column: "note", Operator: "starts_with", Term: "vAlUe"}, "1", "2", "1")
	assertDataFilter(t, req, filter{Column: "note", Term: "%_"}, "1", "2", "1")

	if _, err := db.Exec(`CREATE TABLE paging ("order" INTEGER, tenant INTEGER, id INTEGER, PRIMARY KEY(tenant,id));
		WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<55)
		INSERT INTO paging SELECT 1, 1, n FROM seq ORDER BY n DESC;`); err != nil {
		t.Fatal(err)
	}
	req.Object.Name = "paging"
	req.Filters = nil
	req.Sorts = []dataSort{{Column: "order", Direction: "desc"}, {Column: "id", Direction: "desc"}}
	first := assertExecute(t, req).Grid
	req.Page = 1
	second := assertExecute(t, req).Grid
	if len(first.Rows) != pageSize || !first.MoreRows || first.Rows[0][2].Text != "55" || first.Rows[pageSize-1][2].Text != "6" {
		t.Fatalf("unexpected first page: %+v", first)
	}
	if len(second.Rows) != 5 || second.MoreRows || second.Rows[0][2].Text != "5" || second.Rows[4][2].Text != "1" {
		t.Fatalf("unexpected second page: %+v", second)
	}
}

func TestSQLiteOpenObjectRequiresExactVisibleIdentityAndUsesDataPaging(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "favorites.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec(`CREATE TABLE "Saved Rows" (id INTEGER PRIMARY KEY);
		WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<55)
		INSERT INTO "Saved Rows" SELECT n FROM seq;`); err != nil {
		t.Fatal(err)
	}

	req := request{
		Source:    source{Engine: "sqlite", Path: path},
		Operation: "open-object",
		Object:    object{Name: "Saved Rows", Kind: "table"},
		Page:      1,
		Filters:   []filter{{Column: "id", Operator: "greater_than", Term: "2"}},
		Sorts:     []dataSort{{Column: "id", Direction: "desc"}},
	}
	paged := assertExecute(t, req).Grid
	if got := dataIDs(paged); !slices.Equal(got, []string{"5", "4", "3"}) || paged.MoreRows {
		t.Fatalf("unexpected favorite page: %+v", paged)
	}
	for _, stale := range []object{
		{Name: "saved rows", Kind: "table"},
		{Schema: "main", Name: "Saved Rows", Kind: "table"},
		{Name: "Saved Rows"},
		{Name: "Gone", Kind: "table"},
	} {
		probe := req
		probe.Object = stale
		if result, err := execute(context.Background(), probe); err == nil || result.Grid != nil || !strings.Contains(err.Error(), "same catalog identity") {
			t.Fatalf("opened stale identity %+v with result %+v and error %v", stale, result.Grid, err)
		}
	}

	if _, err := db.Exec(`DROP TABLE "Saved Rows"; CREATE VIEW "Saved Rows" AS SELECT 10 AS id;`); err != nil {
		t.Fatal(err)
	}
	req.Page = 0
	req.Filters = nil
	if result, err := execute(context.Background(), req); err == nil || result.Grid != nil || !strings.Contains(err.Error(), "same catalog identity") {
		t.Fatalf("opened replacement view as the old table: %+v (%v)", result.Grid, err)
	}
	viewRequest := req
	viewRequest.Object.Kind = "view"
	if got := dataIDs(assertExecute(t, viewRequest).Grid); !slices.Equal(got, []string{"10"}) {
		t.Fatalf("could not open exact view: %v", got)
	}
	req.Operation = "data"
	if got := dataIDs(assertExecute(t, req).Grid); !slices.Equal(got, []string{"10"}) {
		t.Fatalf("changed existing data behavior: %v", got)
	}
}

func TestSQLiteDataDistantOffsetWithFiltersAndStableSort(t *testing.T) {
	ctx := context.Background()
	db, err := sql.Open("sqlite3", ":memory:")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec(`CREATE TABLE distant (id INTEGER PRIMARY KEY, rank_value INTEGER, note TEXT);
		WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<6314)
		INSERT INTO distant SELECT n, CASE WHEN n%4=2 THEN 1 ELSE 0 END,
			CASE WHEN n%2=0 THEN 'Keep%_' ELSE 'Ignore' END FROM seq;`); err != nil {
		t.Fatal(err)
	}
	req := request{
		Source:  source{Engine: "sqlite"},
		Object:  object{Name: "distant", Kind: "table"},
		Filters: []filter{{Column: "note", Operator: "ends_with", Term: "%_"}},
		Sorts:   []dataSort{{Column: "rank_value", Direction: "desc"}},
	}
	for _, tc := range []struct {
		page, first, length int
		more                bool
	}{
		{page: 40, first: 1688, length: 50, more: true},
		{page: 63, first: 6288, length: 7},
		{page: 64},
		{page: 1000000},
	} {
		req.Page = tc.page
		got, err := browse(ctx, db, req)
		if err != nil {
			t.Fatalf("page %d: %v", tc.page, err)
		}
		want := make([]string, tc.length)
		for i := range want {
			want[i] = fmt.Sprint(tc.first + 4*i)
		}
		if !slices.Equal(dataIDs(got), want) || got.MoreRows != tc.more {
			t.Fatalf("page %d: ids %v, more %v; want ids %v, more %v", tc.page, dataIDs(got), got.MoreRows, want, tc.more)
		}
	}
	req.Page = 1000001
	if got, err := browse(ctx, db, req); err == nil || got != nil || !strings.Contains(err.Error(), "out of range") {
		t.Fatalf("accepted out-of-range page: %+v (%v)", got, err)
	}
}

func TestDataRejectsUnsupportedSortsAndFilters(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "invalid.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec("CREATE TABLE data (id INTEGER PRIMARY KEY, name TEXT)"); err != nil {
		t.Fatal(err)
	}
	base := request{Source: source{Engine: "sqlite", Path: path}, Operation: "data", Object: object{Name: "data", Kind: "table"}}
	for _, tc := range []struct {
		filters []filter
		sorts   []dataSort
		message string
	}{
		{filters: make([]filter, dataFilterLimit+1), message: "five row filters"},
		{sorts: make([]dataSort, dataSortLimit+1), message: "5 sort columns"},
		{sorts: []dataSort{{Column: "id", Direction: "asc; DROP TABLE data"}}, message: "ascending or descending"},
		{sorts: []dataSort{{Column: "id", Direction: "asc"}, {Column: "id", Direction: "desc"}}, message: "at most once"},
		{sorts: []dataSort{{Column: "id OR 1", Direction: "asc"}}, message: "existing column"},
		{filters: []filter{{Column: "name", Operator: "contains", Term: strings.Repeat("é", 129)}}, message: "256 bytes"},
		{filters: []filter{{Column: "name", Operator: "equals", Term: "text\x00suffix"}}, message: "NUL"},
		{filters: []filter{{Column: "name", Operator: "equals --", Term: "text"}}, message: "supported filter operator"},
		{filters: []filter{{Column: "name", Operator: "is_null", Term: "text"}}, message: "do not take"},
		{filters: []filter{{Column: "name", Operator: "greater_than"}}, message: "Enter a search value"},
		{filters: []filter{{Column: "missing", Term: "text"}}, message: "choose a column"},
		{filters: []filter{{Column: "id", Operator: "less_than", Term: "2oops"}}, message: "valid integer"},
	} {
		req := base
		req.Filters, req.Sorts = tc.filters, tc.sorts
		if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), tc.message) {
			t.Errorf("filters %+v sorts %+v got %v, want %q", tc.filters, tc.sorts, err, tc.message)
		}
	}
}

func TestServerDataTypedFiltersAndSorts(t *testing.T) {
	for _, tc := range []struct{ engine, port string }{
		{"postgres", "DATAFLECT_DB_TEST_POSTGRES_PORT"},
		{"mysql", "DATAFLECT_DB_TEST_MYSQL_PORT"},
	} {
		t.Run(tc.engine, func(t *testing.T) {
			config := tlsFixture(t, tc.engine, tc.port)
			req := request{Source: config, Operation: "data", Object: object{Schema: config.Database, Name: "dataflect_filter_" + strings.ToLower(rand.Text()), Kind: "table"}}
			if tc.engine == "postgres" {
				req.Object.Schema = "public"
			}
			table := qualified(tc.engine, req.Object)
			db, err := connect(config, "objects")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			if _, err := db.Exec("CREATE TABLE " + table + " (id INTEGER PRIMARY KEY, amount DECIMAL(24,3), name VARCHAR(4), note TEXT, fixed CHAR(4))"); err != nil {
				t.Fatal(err)
			}
			defer func() {
				if _, err := db.Exec("DROP TABLE " + table); err != nil {
					t.Error(err)
				}
			}()
			if _, err := db.Exec("INSERT INTO " + table + ` VALUES
				(1,9007199254740993.005,'east','Hello%_','east'),
				(2,9007199254740993.004,'west','hello%_','west'),
				(3,9007199254740993.005,'east',NULL,'east')`); err != nil {
				t.Fatal(err)
			}
			req.Sorts = []dataSort{{Column: "amount", Direction: "desc"}, {Column: "name", Direction: "asc"}}
			if got := dataIDs(assertExecute(t, req).Grid); !slices.Equal(got, []string{"1", "3", "2"}) {
				t.Fatalf("expected ordered exact numeric values, got %v", got)
			}
			assertDataFilter(t, req, filter{Column: "amount", Operator: "equals", Term: "9007199254740993.005"}, "1", "3")
			assertDataFilter(t, req, filter{Column: "amount", Operator: "equals", Term: "9007199254740993.0054"})
			assertDataFilter(t, req, filter{Column: "amount", Operator: "less_than", Term: "9007199254740993.0045"}, "2")
			assertDataFilter(t, req, filter{Column: "name", Operator: "equals", Term: "eastern"})
			assertDataFilter(t, req, filter{Column: "fixed", Operator: "equals", Term: "eastern"})
			req.Filters = []filter{
				{Column: "note", Operator: "ends_with", Term: "%_"},
				{Column: "note", Operator: "starts_with", Term: "Hell"},
				{Column: "amount", Operator: "greater_or_equal", Term: "9007199254740993.004"},
			}
			if got := dataIDs(assertExecute(t, req).Grid); !slices.Equal(got, []string{"1", "2"}) {
				t.Fatalf("native binds for combined typed filters: %v", got)
			}
		})
	}
}

func TestPostgresDataFilterTypeInputRunsReadOnly(t *testing.T) {
	config := tlsFixture(t, "postgres", "DATAFLECT_DB_TEST_POSTGRES_PORT")
	schema := quote("postgres", "dataflect_read_only_"+strings.ToLower(rand.Text()))
	db, err := connect(config, "objects")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec("CREATE SCHEMA " + schema); err != nil {
		t.Fatal(err)
	}
	defer func() {
		if _, err := db.Exec("DROP SCHEMA " + schema + " CASCADE"); err != nil {
			t.Error(err)
		}
	}()
	for _, command := range []string{
		fmt.Sprintf("CREATE TABLE %s.audit (value INTEGER)", schema),
		fmt.Sprintf(`CREATE FUNCTION %[1]s.check_filter(value TEXT) RETURNS BOOLEAN LANGUAGE plpgsql AS $body$
			BEGIN INSERT INTO %[1]s.audit VALUES (1); RETURN TRUE; END $body$`, schema),
		fmt.Sprintf("CREATE DOMAIN %[1]s.custom AS TEXT CHECK (%[1]s.check_filter(VALUE))", schema),
		fmt.Sprintf("CREATE TABLE %[1]s.items (id INTEGER PRIMARY KEY, code %[1]s.custom)", schema),
		fmt.Sprintf("INSERT INTO %s.items VALUES (1, 'check')", schema),
		fmt.Sprintf("TRUNCATE %s.audit", schema),
	} {
		if _, err := db.Exec(command); err != nil {
			t.Fatal(err)
		}
	}
	req := request{
		Source: config, Operation: "data", Object: object{Schema: strings.Trim(schema, `"`), Name: "items", Kind: "table"},
		Filters: []filter{{Column: "code", Operator: "equals", Term: "check"}},
	}
	for _, operation := range []string{"data", "count-rows"} {
		req.Operation = operation
		if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "read-only transaction") {
			t.Fatalf("%s custom type input was expected to be read-only, got %v", operation, err)
		}
	}
	var count int
	if err := db.QueryRow("SELECT COUNT(*) FROM " + schema + ".audit").Scan(&count); err != nil || count != 0 {
		t.Fatalf("custom type wrote persistent data: rows %d, error %v", count, err)
	}
}

func assertDataFilter(t *testing.T, req request, match filter, want ...string) {
	t.Helper()
	req.Filters = []filter{match}
	if got := dataIDs(assertExecute(t, req).Grid); !slices.Equal(got, want) {
		t.Errorf("filter %+v gave %v, want %v", match, got, want)
	}
}

func dataIDs(grid *grid) []string {
	ids := make([]string, 0, len(grid.Rows))
	for _, row := range grid.Rows {
		ids = append(ids, row[0].Text)
	}
	return ids
}
