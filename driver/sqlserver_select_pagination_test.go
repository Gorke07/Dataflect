package main

import (
	"database/sql"
	"reflect"
	"strings"
	"testing"
)

func TestSQLServerPaginationCompilesPreviewAndExport(t *testing.T) {
	columns := []sqlServerColumn{{name: "id", typeID: 56, readable: true}, {name: "label", typeID: 231, readable: true}}
	for _, tc := range []struct {
		name        string
		statement   string
		order       string
		skip        int64
		previewTake int64
		exportTake  int64
	}{
		{"bounded", "SELECT id FROM fixture.events ORDER BY label DESC, id OFFSET 12 ROWS FETCH NEXT 3 ROWS ONLY",
			"[cy_src].[label] DESC,[cy_src].[id] ASC", 12, 3, 3},
		{"offset only", "SELECT id FROM fixture.events ORDER BY id OFFSET 20 ROWS",
			"[cy_src].[id] ASC", 20, queryLimit + 1, transferMaxRows + 1},
		{"preview sentinel", "SELECT id FROM fixture.events ORDER BY id OFFSET 100000 ROWS FETCH FIRST 100000 ROWS ONLY",
			"[cy_src].[id] ASC", 100000, queryLimit + 1, 100000},
		{"grouped", "SELECT label, COUNT(*) AS total FROM fixture.events GROUP BY label ORDER BY total DESC OFFSET 1 ROW FETCH NEXT 2 ROWS ONLY",
			"[cy_src].[cy_value1] DESC,[cy_src].[cy_value0] ASC", 1, 2, 2},
	} {
		t.Run(tc.name, func(t *testing.T) {
			plan, _, err := prepareSQLServerSelect(tc.statement, nil)
			if err != nil {
				t.Fatal(err)
			}
			assertQuery := func(statement string, args []any, take int64) {
				t.Helper()
				pagination := " ORDER BY " + tc.order + " OFFSET @cy_offset ROWS FETCH NEXT @cy_fetch ROWS ONLY OPTION (EXPAND VIEWS)"
				if !strings.HasSuffix(statement, pagination) || strings.Contains(statement, "TOP (") {
					t.Fatalf("unexpected generated SQL: %s", statement)
				}
				if want := []any{sql.Named("cy_offset", tc.skip), sql.Named("cy_fetch", take)}; !reflect.DeepEqual(args, want) {
					t.Fatalf("bindings = %#v, want %#v", args, want)
				}
			}
			statement, args, names, hidden, err := buildSQLServerSelect(plan, columns)
			if err != nil || hidden != 0 {
				t.Fatalf("preview: %v, hidden = %d", err, hidden)
			}
			assertQuery(statement, args, tc.previewTake)
			statement, args, guard, err := buildSQLServerExport(plan, columns, nil)
			if err != nil || !reflect.DeepEqual(names, guard.names) || !strings.Contains(statement, "CROSS APPLY") {
				t.Fatalf("export: %v, columns = %v, SQL = %s", err, guard.names, statement)
			}
			assertQuery(statement, args, tc.exportTake)
		})
	}
}

func TestSQLServerPaginationDiscoversAndValidatesIntegerBindings(t *testing.T) {
	statement := "SELECT id FROM fixture.events WHERE id >= {{skip}} AND label = {{name}} ORDER BY id " +
		"OFFSET {{skip}} ROWS FETCH NEXT {{take}} ROWS ONLY"
	_, required, err := prepareSQLServerSelect(statement, nil)
	if err != nil || !reflect.DeepEqual(required, []string{"skip", "name", "take"}) {
		t.Fatalf("required = %v, err = %v", required, err)
	}
	parameters := map[string]queryParameter{
		"skip": {Kind: "integer", Text: "2"},
		"name": {Kind: "text", Text: "çağrı"},
		"take": {Kind: "integer", Text: "7"},
	}
	plan, required, err := prepareSQLServerSelect(statement, parameters)
	if err != nil || len(required) != 0 {
		t.Fatalf("bound plan still needs %v: %v", required, err)
	}
	columns := []sqlServerColumn{{name: "id", typeID: 56, readable: true}, {name: "label", typeID: 231, readable: true}}
	_, args, _, _, err := buildSQLServerSelect(plan, columns)
	want := []any{sql.Named("term0", int64(2)), sql.Named("term1", "çağrı"), sql.Named("cy_offset", int64(2)), sql.Named("cy_fetch", int64(7))}
	if err != nil || !reflect.DeepEqual(args, want) {
		t.Fatalf("combined WHERE/page bindings = %#v, want %#v, error = %v", args, want, err)
	}

	for _, tc := range []struct {
		field string
		value queryParameter
	}{
		{"skip", queryParameter{Kind: "integer", Text: "-1"}},
		{"skip", queryParameter{Kind: "integer", Text: "100001"}},
		{"skip", queryParameter{Kind: "null"}},
		{"take", queryParameter{Kind: "integer", Text: "0"}},
		{"take", queryParameter{Kind: "integer", Text: "100001"}},
		{"take", queryParameter{Kind: "real", Text: "2"}},
		{"take", queryParameter{Kind: "text", Text: "2"}},
	} {
		changed := map[string]queryParameter{"skip": parameters["skip"], "name": parameters["name"], "take": parameters["take"]}
		changed[tc.field] = tc.value
		if _, _, err := prepareSQLServerSelect(statement, changed); err != errSQLServerUnsupportedSelect {
			t.Errorf("bound %s=%+v did not fail closed: %v", tc.field, tc.value, err)
		}
	}
}
