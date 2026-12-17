package main

import (
	"database/sql"
	"reflect"
	"strings"
	"testing"
)

func TestSQLServerBetweenGeneratesSharedOrderedPredicate(t *testing.T) {
	const statement = "SELECT id FROM fixture.events " +
		"WHERE (amount BETWEEN {{lower}} AND {{upper}} OR amount NOT BETWEEN {{missing}} AND {{upper}}) " +
		"AND id = {{id}} ORDER BY id"
	_, required, err := prepareSQLServerSelect(statement, nil)
	if err != nil || !reflect.DeepEqual(required, []string{"lower", "upper", "missing", "id"}) {
		t.Fatalf("required = %v, err = %v", required, err)
	}
	plan, required, err := prepareSQLServerSelect(statement, map[string]queryParameter{
		"lower":   {Kind: "integer", Text: "-3"},
		"upper":   {Kind: "integer", Text: "12"},
		"missing": {Kind: "null"},
		"id":      {Kind: "integer", Text: "44"},
	})
	if err != nil || len(required) != 0 {
		t.Fatalf("binding failed: %v, %v", required, err)
	}
	columns := []sqlServerColumn{{name: "id", typeID: 56, readable: true}, {name: "amount", typeID: 56, readable: true}}
	expected := " WHERE ([cy_src].[amount] BETWEEN @term0_0 AND @term0_1 OR " +
		"[cy_src].[amount] NOT BETWEEN NULL AND @term1_1) AND [cy_src].[id] = @term2 ORDER BY [cy_src].[id] ASC"
	expectedArgs := []any{sql.Named("term0_0", int64(-3)), sql.Named("term0_1", int64(12)),
		sql.Named("term1_1", int64(12)), sql.Named("term2", int64(44))}
	preview, args, names, _, err := buildSQLServerSelect(plan, columns)
	if err != nil || !strings.Contains(preview, expected) || !reflect.DeepEqual(args, expectedArgs) {
		t.Fatalf("preview = %s %#v, err = %v", preview, args, err)
	}
	export, args, guard, err := buildSQLServerExport(plan, columns, nil)
	if err != nil || !strings.Contains(export, expected) || !reflect.DeepEqual(args, expectedArgs) || !reflect.DeepEqual(guard.names, names) {
		t.Fatalf("export = %s %#v, err = %v", export, args, err)
	}
}

func TestSQLServerBetweenUsesEachColumnsOrderedTypes(t *testing.T) {
	for _, tc := range []struct {
		column  string
		typeID  int
		bounds  string
		portion string
	}{
		{"day", sqlServerTypeDate, "'2024-02-29' AND NULL", "BETWEEN CONVERT(date,@term0_0,23) AND CONVERT(date,NULL,23)"},
		{"time", sqlServerTypeDateTime2, "'2024-02-29T01:00:00.0000001' AND '2024-02-29T01:00:00.0000002'",
			"BETWEEN CONVERT(datetime2(7),@term0_0,126) AND CONVERT(datetime2(7),@term0_1,126)"},
		{"x", 127, "12 AND -1", "BETWEEN @term0_0 AND @term0_1"},
		{"x", 52, "NULL AND 10", "BETWEEN NULL AND @term0_1"},
		{"x", 231, "NULL AND NULL", ""},
		{"day", sqlServerTypeDate, "1 AND NULL", ""},
		{"day", sqlServerTypeDate, "'2024-02-29' AND '2024-02-29T01:00:00'", ""},
		{"x", 56, "'2024-02-29' AND 3", ""},
	} {
		t.Run(tc.bounds+tc.column, func(t *testing.T) {
			plan, _, err := prepareSQLServerSelect("SELECT id FROM fixture.events WHERE ["+tc.column+"] BETWEEN "+tc.bounds, nil)
			if err != nil {
				t.Fatal(err)
			}
			columns := []sqlServerColumn{{name: "id", typeID: 56, readable: true}, {name: tc.column, typeID: tc.typeID, readable: true}}
			query, _, _, _, queryErr := buildSQLServerSelect(plan, columns)
			export, _, _, exportErr := buildSQLServerExport(plan, columns, nil)
			if tc.portion == "" {
				if queryErr != errSQLServerUnsupportedSelect || exportErr != errSQLServerUnsupportedSelect {
					t.Fatalf("incompatible bounds: preview %v, export %v", queryErr, exportErr)
				}
			} else if queryErr != nil || exportErr != nil || !strings.Contains(query, tc.portion) || !strings.Contains(export, tc.portion) {
				t.Fatalf("preview = %s, err = %v; export = %s, err = %v", query, queryErr, export, exportErr)
			}
		})
	}

	for _, bad := range []queryParameter{{Kind: "real", Text: "1.5"}, {Kind: "boolean", Text: "true"}, {Kind: "text", Text: "not a date"}} {
		_, _, err := prepareSQLServerSelect("SELECT id FROM fixture.events WHERE id BETWEEN 0 AND {{bound}}", map[string]queryParameter{"bound": bad})
		if err != errSQLServerUnsupportedSelect {
			t.Errorf("unexpected bound acceptance: %+v, %v", bad, err)
		}
	}
}
