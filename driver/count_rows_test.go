package main

import (
	"context"
	"crypto/rand"
	"database/sql"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strconv"
	"strings"
	"testing"
)

func TestSQLiteExactFilteredRowCount(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	config := source{Engine: "sqlite", Path: filepath.Join(dir, "count.db")}
	db, err := sql.Open("sqlite3", config.Path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	testExactFilteredRowCount(t, db, config, object{Name: "count_fixture", Kind: "table"})
}

func TestServerExactFilteredRowCount(t *testing.T) {
	for _, fixture := range []struct{ engine, port string }{
		{"postgres", "DATAFLECT_DB_TEST_POSTGRES_PORT"},
		{"mysql", "DATAFLECT_DB_TEST_MYSQL_PORT"},
	} {
		t.Run(fixture.engine, func(t *testing.T) {
			config := tlsFixture(t, fixture.engine, fixture.port)
			table := object{Schema: config.Database, Name: "count_" + strings.ToLower(rand.Text()), Kind: "table"}
			if fixture.engine == "postgres" {
				table.Schema = "public"
			}
			db := catalogConnection(t, config)
			testExactFilteredRowCount(t, db, config, table)
		})
	}
}

func testExactFilteredRowCount(t *testing.T, db *sql.DB, config source, item object) {
	t.Helper()
	ctx := context.Background()
	table := qualified(config.Engine, item)
	catalogExec(t, db, "CREATE TABLE "+table+" (id INT PRIMARY KEY, note TEXT, enabled BOOLEAN NOT NULL)")
	// Drop fixture tables before catalogConnection's cleanup closes the database.
	defer catalogExec(t, db, "DROP TABLE "+table)

	const suspicious = "x' OR 1=1 -- /* %_ */"
	const total = pageSize + 30
	const through = pageSize + 16
	tx, err := db.BeginTx(ctx, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer tx.Rollback()
	for id := 1; id <= total; id++ {
		var note any = "prefix-Literal%_"
		enabled := true
		switch id {
		case 10:
			note = "prefix-wildcardXY"
		case through - 1:
			enabled = false
		case through:
			note = nil
		case through + 1:
			note = suspicious
		}
		binds := dataBindings{engine: config.Engine}
		args := []string{binds.add(id), binds.add(note), binds.add(enabled)}
		if _, err := tx.ExecContext(ctx, "INSERT INTO "+table+" VALUES ("+strings.Join(args, ",")+")", binds.args...); err != nil {
			t.Fatal(err)
		}
	}
	if err := tx.Commit(); err != nil {
		t.Fatal(err)
	}

	config.ReadOnly = true
	enabled := "true"
	if config.Engine == "mysql" {
		enabled = "1" // MySQL exposes BOOLEAN as its TINYINT alias.
	}
	browseRequest := request{
		Source: config, Operation: "data", Object: item,
		Sorts: []dataSort{{Column: "id", Direction: "desc"}},
		Filters: []filter{
			{Column: "id", Operator: "greater_or_equal", Term: "1"},
			{Column: "id", Operator: "less_or_equal", Term: strconv.Itoa(through)},
			{Column: "note", Operator: "starts_with", Term: "prefix-"},
			{Column: "note", Operator: "ends_with", Term: "%_"},
			{Column: "enabled", Operator: "equals", Term: enabled},
		},
	}
	first := assertExecute(t, browseRequest).Grid
	browseRequest.Page = 1
	second := assertExecute(t, browseRequest).Grid
	if first == nil || second == nil || len(first.Rows) != pageSize || !first.MoreRows || second.MoreRows {
		t.Fatalf("fixture did not span the expected browse pages: %+v / %+v", first, second)
	}
	if len(second.Rows) != through-3-pageSize || first.Rows[0][0].Text != strconv.Itoa(through-2) || second.Rows[0][0].Text != strconv.Itoa(through-2-pageSize) {
		t.Fatalf("unexpected filtered grid positions or size: first %+v, second %+v", first.Rows[0], second.Rows)
	}
	wantMatched := int64(len(first.Rows) + len(second.Rows))
	count := browseRequest
	count.Operation = "count-rows"
	// Counting intentionally ignores malformed sort and page state.
	count.Page = -9
	count.Sorts = []dataSort{{Column: "id); DROP TABLE count_fixture; --", Direction: "broken"}}
	assertExactRowCount(t, count, wantMatched)
	after := assertExecute(t, browseRequest).Grid
	if !reflect.DeepEqual(second, after) {
		t.Fatalf("count changed the configured browse order or page")
	}

	count.Filters = nil
	assertExactRowCount(t, count, total)
	count.Filters = []filter{{Column: "note", Operator: "equals", Term: suspicious}}
	assertExactRowCount(t, count, 1)
	check := browseRequest
	check.Page, check.Filters = 0, count.Filters
	if got := dataIDs(assertExecute(t, check).Grid); !slices.Equal(got, []string{strconv.Itoa(through + 1)}) {
		t.Fatalf("literal filter matched the wrong data: %v", got)
	}
	count.Filters[0].Term += " absent"
	zero := assertExactRowCount(t, count, 0)
	encoded, err := json.Marshal(zero)
	if err != nil || !strings.Contains(string(encoded), `"row_count":0`) {
		t.Fatalf("zero count must be present on the wire: %s, %v", encoded, err)
	}
	for _, tc := range []struct {
		item filter
		want string
	}{
		{filter{Column: "id", Operator: "greater_than", Term: "0 OR 1=1"}, "integer"},
		{filter{Column: "not_a_column", Operator: "equals", Term: "x"}, "choose a column"},
		{filter{Column: "note", Operator: "invalid_operator", Term: "x"}, "supported filter operator"},
	} {
		count.Filters = []filter{tc.item}
		result, err := execute(ctx, count)
		if err == nil || !strings.Contains(err.Error(), tc.want) || result.RowCount != nil {
			t.Errorf("invalid filter %+v returned %+v, %v; expected %q", tc.item, result, err, tc.want)
		}
	}
	view := object{Schema: item.Schema, Name: item.Name + "_view", Kind: "view"}
	viewSQL := qualified(config.Engine, view)
	catalogExec(t, db, "CREATE VIEW "+viewSQL+" AS SELECT * FROM "+table+" WHERE id<10")
	defer catalogExec(t, db, "DROP VIEW "+viewSQL)
	count.Object, count.Filters = view, nil
	assertExactRowCount(t, count, 9)
	count.Object.Kind = "table"
	if result, err := execute(ctx, count); err == nil || result.RowCount != nil {
		t.Fatalf("count accepted a stale view identity: %+v, %v", result, err)
	}
	count.Object = item
	canceled, cancel := context.WithCancel(ctx)
	cancel()
	if result, err := execute(canceled, count); !errors.Is(err, context.Canceled) || result.RowCount != nil {
		t.Fatalf("count ignored cancellation: %+v, %v", result, err)
	}
}

func assertExactRowCount(t *testing.T, req request, want int64) response {
	t.Helper()
	result := assertExecute(t, req)
	if result.RowCount == nil || *result.RowCount != want || result.Grid != nil {
		t.Fatalf("row count response = %+v, want exact row count %d with no grid", result, want)
	}
	return result
}

func TestMySQLRowCountRejectsColumnOnlyReader(t *testing.T) {
	config := catalogFixture(t, "mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD")
	reader := config
	reader.User = os.Getenv("DATAFLECT_DB_TEST_MYSQL_RELATIONSHIP_READER_USER")
	if reader.User == "" {
		t.Skip("requires a dedicated restricted reader login")
	}
	reader.Password = os.Getenv("DATAFLECT_DB_TEST_MYSQL_RELATIONSHIP_READER_PASSWORD")
	reader.ReadOnly = true
	item := object{Schema: config.Database, Name: "count_acl_" + strings.ToLower(rand.Text()), Kind: "table"}
	table := qualified(config.Engine, item)
	db := catalogConnection(t, config)
	catalogExec(t, db, "CREATE TABLE "+table+" (id int PRIMARY KEY, concealed text)", "INSERT INTO "+table+" VALUES (1, 'private')")
	t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+table) })
	identity := quote(config.Engine, reader.User) + "@'%'"
	req := request{Source: reader, Operation: "count-rows", Object: item, Filters: []filter{{Column: "id", Operator: "equals", Term: "1"}}}
	t.Run("column grant", func(t *testing.T) {
		catalogExec(t, db, "GRANT SELECT (id) ON "+table+" TO "+identity)
		t.Cleanup(func() { catalogExec(t, db, "REVOKE SELECT (id) ON "+table+" FROM "+identity) })
		if result, err := execute(context.Background(), req); err == nil || result.RowCount != nil {
			t.Fatalf("column-only reader could count rows hidden from the grid: %+v, %v", result, err)
		}
	})
	t.Run("table grant", func(t *testing.T) {
		catalogExec(t, db, "GRANT SELECT ON "+table+" TO "+identity)
		t.Cleanup(func() { catalogExec(t, db, "REVOKE SELECT ON "+table+" FROM "+identity) })
		assertExactRowCount(t, req, 1)
	})
}
