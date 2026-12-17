package main

import (
	"context"
	"database/sql"
	"database/sql/driver"
	"errors"
	"reflect"
	"slices"
	"strconv"
	"strings"
	"testing"
	"time"
)

func TestSQLServerSelectRebuildsOnlyApprovedNamesAndBindsValues(t *testing.T) {
	plan, err := parseSQLServerSelect("select [label], [id] from [Sales].[Order]]Items] where [label] = N'O''Brien_%' AND [id] = -42 AND [note] IS NULL order by [label] DESC;")
	if err != nil {
		t.Fatal(err)
	}
	columns := []sqlServerColumn{
		{name: "id", typeID: 127, readable: true}, {name: "label", typeID: 231, readable: true}, {name: "note", typeID: 231, readable: true},
		{name: "computed", typeID: 231},
	}
	statement, args, names, hidden, err := buildSQLServerSelect(plan, columns)
	if err != nil {
		t.Fatal(err)
	}
	expected := "SELECT TOP (201) SUBSTRING([label],1,193) AS [label],[id] FROM [Sales].[Order]]Items] AS [cy_src]" +
		" WHERE [cy_src].[label] = @term0 AND [cy_src].[id] = @term1 AND [cy_src].[note] IS NULL ORDER BY [cy_src].[label] DESC OPTION (EXPAND VIEWS)"
	if statement != expected || !slices.Equal(names, []string{"label", "id"}) || hidden != 0 ||
		!reflect.DeepEqual(args, []any{sql.Named("term0", "O'Brien_%"), sql.Named("term1", int64(-42))}) {
		t.Fatalf("unexpected preview plan: %q, names=%v, hidden=%d", statement, names, hidden)
	}
}

func TestSQLServerSelectAliasSharesCanonicalPreviewAndExport(t *testing.T) {
	const input = "SELECT [alias]]name].[id] FROM [fixture].[items] AS [alias]]name] WHERE [alias]]name].[label] = {{value}} ORDER BY [alias]]name].[id]"
	parameters := map[string]queryParameter{"value": {Kind: "text", Text: "O'Brien"}}
	_, required, err := prepareSQLServerSelect(input, nil)
	if err != nil || !slices.Equal(required, []string{"value"}) {
		t.Fatalf("alias changed parameter discovery: %v, %v", required, err)
	}
	plan, _, err := prepareSQLServerSelect(input, parameters)
	if err != nil {
		t.Fatal(err)
	}
	columns := []sqlServerColumn{{name: "id", typeID: 127, readable: true}, {name: "label", typeID: 231, readable: true}}
	preview, previewArgs, names, _, err := buildSQLServerSelect(plan, columns)
	export, exportArgs, guard, exportErr := buildSQLServerExport(plan, columns, nil)
	const clauses = " WHERE [cy_src].[label] = @term0 ORDER BY [cy_src].[id] ASC OPTION (EXPAND VIEWS)"
	wantArgs := []any{sql.Named("term0", "O'Brien")}
	if err != nil || exportErr != nil || !slices.Equal(names, []string{"id"}) || !slices.Equal(guard.names, names) ||
		!strings.HasSuffix(preview, clauses) || !strings.HasSuffix(export, clauses) ||
		strings.Contains(preview+export, "alias") || !reflect.DeepEqual(previewArgs, wantArgs) || !reflect.DeepEqual(exportArgs, wantArgs) {
		t.Fatalf("alias changed verified preview/export compilation: %q, %q (%v, %v)", preview, export, err, exportErr)
	}
}

func TestSQLServerSelectComparisonsAgreeAcrossPreviewAndExport(t *testing.T) {
	plan, err := parseSQLServerSelect("SELECT id FROM fixture.items WHERE id >= -42 AND id < 7 AND label != N'O''Brien; --' AND label IS NOT NULL")
	if err != nil {
		t.Fatal(err)
	}
	columns := []sqlServerColumn{{name: "id", typeID: 127, readable: true}, {name: "label", typeID: 231, readable: true}}
	preview, previewArgs, _, _, err := buildSQLServerSelect(plan, columns)
	if err != nil {
		t.Fatal(err)
	}
	exported, exportArgs, _, err := buildSQLServerExport(plan, columns, nil)
	if err != nil {
		t.Fatal(err)
	}
	wantClause := " WHERE [cy_src].[id] >= @term0 AND [cy_src].[id] < @term1 AND [cy_src].[label] <> @term2 AND [cy_src].[label] IS NOT NULL OPTION (EXPAND VIEWS)"
	wantArgs := []any{sql.Named("term0", int64(-42)), sql.Named("term1", int64(7)), sql.Named("term2", "O'Brien; --")}
	for _, check := range []struct {
		statement string
		args      []any
	}{{preview, previewArgs}, {exported, exportArgs}} {
		if !strings.HasSuffix(check.statement, wantClause) || strings.Contains(check.statement, "O'Brien") || !reflect.DeepEqual(check.args, wantArgs) {
			t.Fatalf("incorrect comparison plan: %q", check.statement)
		}
	}
}

func TestSQLServerSelectLikeRebuildsExactTextBindingsForPreviewAndExport(t *testing.T) {
	const statement = "SELECT id FROM fixture.items WHERE letter LIKE N'O''Brien%[_]' AND label NOT LIKE {{pattern}} ORDER BY id"
	values := map[string]queryParameter{"pattern": {Kind: "text", Text: "%';--[a-z]_ "}}
	plan, required, err := prepareSQLServerSelect(statement, values)
	if err != nil || len(required) != 0 {
		t.Fatalf("binding LIKE: %v %v", required, err)
	}
	for _, textType := range []int{167, 175, 231, 239} {
		columns := []sqlServerColumn{{name: "id", typeID: 127, readable: true}, {name: "letter", typeID: textType, readable: true}, {name: "label", typeID: textType, readable: true}}
		preview, args, _, _, err := buildSQLServerSelect(plan, columns)
		exported, exportArgs, _, exportErr := buildSQLServerExport(plan, columns, nil)
		wantArgs := []any{sql.Named("term0", "O'Brien%[_]"), sql.Named("term1", values["pattern"].Text)}
		const suffix = " WHERE [cy_src].[letter] LIKE @term0 AND [cy_src].[label] NOT LIKE @term1 ORDER BY [cy_src].[id] ASC OPTION (EXPAND VIEWS)"
		if err != nil || exportErr != nil || !strings.HasSuffix(preview, suffix) || !strings.HasSuffix(exported, suffix) ||
			!reflect.DeepEqual(args, wantArgs) || !reflect.DeepEqual(exportArgs, wantArgs) {
			t.Fatalf("type %d did not preserve the canonical bound patterns: %v %v", textType, err, exportErr)
		}
	}
	for _, typeID := range []int{35, 99, 127, 165} {
		if sqlServerSelectPredicateFits(sqlServerColumn{typeID: typeID}, plan.filters[0]) {
			t.Errorf("LIKE accepted unsupported type %d", typeID)
		}
	}
}

func TestSQLServerSelectTopRespectsPreviewAndExportSentinels(t *testing.T) {
	columns := []sqlServerColumn{{name: "id", typeID: 127, readable: true}}
	for _, test := range []struct {
		top          string
		previewCount int64
		exportCount  int64
	}{
		{"0", 0, 0}, {"2", 2, 2}, {"200", 200, 200}, {"201", 201, 201}, {"100000", 201, 100_000},
	} {
		t.Run(test.top, func(t *testing.T) {
			plan, err := parseSQLServerSelect("SELECT TOP (" + test.top + ") id FROM fixture.items WHERE id >= -42 ORDER BY id")
			if err != nil {
				t.Fatal(err)
			}
			preview, previewArgs, names, hidden, err := buildSQLServerSelect(plan, columns)
			if err != nil || !slices.Equal(names, []string{"id"}) || hidden != 0 {
				t.Fatalf("TOP changed preview headers: %v, %v", names, err)
			}
			export, exportArgs, guard, err := buildSQLServerExport(plan, columns, nil)
			if err != nil || !slices.Equal(guard.names, names) {
				t.Fatalf("TOP changed export headers: %v, %v", guard.names, err)
			}
			for _, query := range []struct {
				statement string
				args      []any
				count     int64
			}{{preview, previewArgs, test.previewCount}, {export, exportArgs, test.exportCount}} {
				if !strings.HasPrefix(query.statement, "SELECT TOP (@cy_top) ") ||
					!strings.HasSuffix(query.statement, "WHERE [cy_src].[id] >= @term0 ORDER BY [cy_src].[id] ASC OPTION (EXPAND VIEWS)") ||
					!reflect.DeepEqual(query.args, []any{sql.Named("term0", int64(-42)), sql.Named("cy_top", query.count)}) {
					t.Fatalf("unexpected bound limit: %q, %v", query.statement, query.args)
				}
			}
		})
	}
}

func TestSQLServerSelectRejectsUnavailableColumnsAndWrongPredicateTypes(t *testing.T) {
	columns := []sqlServerColumn{
		{name: "id", typeID: 127, readable: true}, {name: "label", typeID: 231, readable: true}, {name: "private", typeID: 127},
		{name: "payload", typeID: 34, readable: true}, {name: "xml_doc", typeID: 241, readable: true},
		{name: "exact_decimal", typeID: 106, precision: 9, scale: 2, readable: true}, {name: "tiny", typeID: 48, readable: true},
	}
	for _, statement := range []string{
		"SELECT [ID] FROM Sales.items", "SELECT private FROM Sales.items", "SELECT xml_doc FROM Sales.items", "SELECT * FROM Sales.items",
		"SELECT id FROM Sales.items WHERE id = '1'", "SELECT id FROM Sales.items WHERE label = 1", "SELECT id FROM Sales.items WHERE private IS NULL",
		"SELECT id FROM Sales.items ORDER BY payload", "SELECT id FROM Sales.items WHERE label > 1",
		"SELECT id FROM Sales.items WHERE exact_decimal <= 1.001", "SELECT id FROM Sales.items WHERE tiny > 1",
		"SELECT id FROM Sales.items WHERE id != '1'", "SELECT id FROM Sales.items WHERE private IS NOT NULL",
	} {
		plan, err := parseSQLServerSelect(statement)
		if err != nil {
			t.Fatalf("test must first parse: %q: %v", statement, err)
		}
		generated, args, names, hidden, err := buildSQLServerSelect(plan, columns)
		if !errors.Is(err, errSQLServerUnsupportedSelect) || generated != "" || args != nil || names != nil || hidden != 0 {
			t.Fatalf("unsupported preview should produce no executable output: %q", statement)
		}
	}
}

func TestSQLServerSelectRejectsUnknownOrContradictoryPredicates(t *testing.T) {
	for _, filter := range []sqlServerSelectFilter{
		{column: "id", operator: sqlServerSelectOperator("OR"), value: int64(1)},
		{column: "id", operator: sqlServerSelectEqual},
		{column: "id", operator: sqlServerSelectIsNotNull, value: int64(2)},
		{column: "id", operator: sqlServerSelectGreater, value: "2"},
	} {
		_, _, _, err := sqlServerSelectClauses(sqlServerSelect{filters: []sqlServerSelectFilter{filter}}, map[string]sqlServerColumn{
			"id": {name: "id", typeID: 127, readable: true},
		})
		if !errors.Is(err, errSQLServerUnsupportedSelect) {
			t.Fatalf("unexpected predicate was accepted: %+v", filter)
		}
	}
}

func TestSQLServerSelectWildcardUsesBoundedResultWidth(t *testing.T) {
	plan, err := parseSQLServerSelect("SELECT * FROM Sales.items")
	if err != nil {
		t.Fatal(err)
	}
	columns := make([]sqlServerColumn, columnLimit+1)
	for i := range columns {
		columns[i] = sqlServerColumn{name: "column_" + strconv.Itoa(i), typeID: 56, readable: true}
	}
	columns[columnLimit].name = "omitted_tail"
	statement, _, names, hidden, err := buildSQLServerSelect(plan, columns)
	if err != nil || len(names) != columnLimit || hidden != 1 || strings.Contains(statement, "omitted_tail") {
		t.Fatalf("wide preview should send only %d columns: %d names, %d hidden: %v", columnLimit, len(names), hidden, err)
	}
}

func TestSQLServerSelectDoesNotPublishAnUnverifiedTableResult(t *testing.T) {
	plan, err := parseSQLServerSelect("SELECT id FROM Sales.items WHERE id = 1")
	if err != nil {
		t.Fatal(err)
	}
	for _, test := range []struct {
		name, returnedColumn string
		firstID, lastID      int64
		calls                int
		ok                   bool
	}{
		{name: "verified", returnedColumn: "id", firstID: 1, lastID: 1, calls: 4, ok: true},
		{name: "unavailable", calls: 1},
		{name: "changed object", returnedColumn: "id", firstID: 1, lastID: 2, calls: 4},
		{name: "different result shape", returnedColumn: "other", firstID: 1, lastID: 1, calls: 3},
	} {
		t.Run(test.name, func(t *testing.T) {
			calls := 0
			instant := time.Unix(12345, 0).UTC()
			db := sql.OpenDB(sqlServerStructureMock(func(statement string, args []driver.NamedValue) (driver.Rows, error) {
				calls++
				if calls == 3 {
					if len(args) != 1 || args[0].Name != "term0" || args[0].Value != int64(1) || !strings.Contains(statement, "WHERE [cy_src].[id] = @term0") {
						t.Fatal("the bounded preview must use the reconstructed literal binding")
					}
					return &sqlServerStructureRows{columns: []string{test.returnedColumn}, rows: [][]driver.Value{{int64(1)}}}, nil
				}
				assertSQLServerStructureArgs(t, args, 0, object{Schema: "Sales", Name: "items", Kind: "table"})
				if calls == 2 {
					return newSQLServerStructureRows(6, []driver.Value{"id", int64(127), int64(19), int64(0), int64(1), true}), nil
				}
				if statement != sqlServerSelectLocalTable {
					t.Fatal("preview must query the fixed local table witness")
				}
				id := test.firstID
				if calls == 4 {
					id = test.lastID
				}
				if id == 0 {
					return newSQLServerStructureRows(3), nil
				}
				return newSQLServerStructureRows(3, []driver.Value{id, instant, instant}), nil
			}))
			defer db.Close()
			reply, err := runSQLServerSelect(context.Background(), db, plan)
			if calls != test.calls {
				t.Fatalf("unexpected number of SQL calls: %d", calls)
			}
			if test.ok {
				if err != nil || reply.Grid == nil || len(reply.Grid.Rows) != 1 || reply.QueryElapsedMs == nil {
					t.Fatalf("verified limited result unavailable: %v", err)
				}
			} else if !errors.Is(err, errSQLServerUnsupportedSelect) || reply.Grid != nil || reply.QueryElapsedMs != nil {
				t.Fatalf("unverified result published: %+v, %v", reply, err)
			}
		})
	}
}
