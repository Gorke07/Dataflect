package main

import (
	"database/sql"
	"errors"
	"reflect"
	"strings"
	"testing"
)

func TestSQLServerSelectGroupedCountOrdersByRawKeysAndSharesBindings(t *testing.T) {
	const input = "SELECT TOP (500) t.[label]],], t.day, COUNT(*) AS total, COUNT_BIG(t.id) FROM fixture.items AS t WHERE t.day IN ({{start}},NULL) GROUP BY day, t.[label]],] ORDER BY total DESC, day;"
	plan, _, err := prepareSQLServerSelect(input, map[string]queryParameter{"start": {Kind: "text", Text: "2024-02-29"}})
	if err != nil {
		t.Fatal(err)
	}
	columns := []sqlServerColumn{{name: "label],", typeID: 231, readable: true}, {name: "day", typeID: sqlServerTypeDate, readable: true},
		{name: "id", typeID: 127, readable: true}}
	preview, previewArgs, names, hidden, err := buildSQLServerSelect(plan, columns)
	exported, exportArgs, guard, exportErr := buildSQLServerExport(plan, columns, nil)
	const projected = "SELECT TOP (@cy_top) SUBSTRING([cy_value0],1,193) AS [label]],],[cy_value1] AS [day],[cy_value2] AS [total],[cy_value3] AS [count_big] FROM "
	const grouped = "(SELECT [cy_src].[label]],] AS [cy_value0],[cy_src].[day] AS [cy_value1],COUNT(*) AS [cy_value2],COUNT_BIG([cy_src].[id]) AS [cy_value3]" +
		" FROM [fixture].[items] AS [cy_src] WHERE [cy_src].[day] IN (CONVERT(date,@term0_0,23),CONVERT(date,NULL,23))" +
		" GROUP BY [cy_src].[label]],],[cy_src].[day]) AS [cy_src]"
	const ordered = " ORDER BY [cy_src].[cy_value2] DESC,[cy_src].[cy_value1] ASC,[cy_src].[cy_value0] ASC OPTION (EXPAND VIEWS)"
	wantNames := []string{"label],", "day", "total", "count_big"}
	if err != nil || exportErr != nil || hidden != 0 || preview != projected+grouped+ordered ||
		!strings.Contains(exported, " FROM "+grouped+" CROSS APPLY") || !strings.HasSuffix(exported, ordered) ||
		!strings.Contains(exported, "DATALENGTH(CONVERT(nvarchar(max),[cy_src].[cy_value0]))") ||
		!strings.Contains(exported, "CASE WHEN [cy_guard].[oversized]=0 THEN CONVERT(nvarchar(max),[cy_src].[cy_value0]) END AS [label]],]") ||
		!reflect.DeepEqual(names, wantNames) || !reflect.DeepEqual(guard.names, wantNames) {
		t.Fatalf("grouped projection or bound export was incorrect: %q, %q (%v, %v)", preview, exported, err, exportErr)
	}
	term := sql.Named("term0_0", "2024-02-29")
	if !reflect.DeepEqual(previewArgs, []any{term, sql.Named("cy_top", int64(queryLimit+1))}) ||
		!reflect.DeepEqual(exportArgs, []any{term, sql.Named("cy_top", int64(500))}) {
		t.Fatalf("group TOP or temporal parameter invalid: preview %+v, export %+v", previewArgs, exportArgs)
	}
}

func TestSQLServerSelectGroupedCountRequiresExactProjectionGroupAndSort(t *testing.T) {
	const source = " FROM fixture.items AS t"
	for _, statement := range []string{
		"SELECT a, t.b, c, COUNT_BIG(*)" + source + " GROUP BY c, a, t.b",
		"SELECT a, COUNT(*) AS [by]]key]" + source + " GROUP BY a ORDER BY [by]]key]",
		"SELECT a, COUNT(*)" + source + " GROUP BY a ORDER BY count",
	} {
		if _, err := parseSQLServerSelect(statement); err != nil {
			t.Errorf("grouped count rejected: %q (%v)", statement, err)
		}
	}
	for _, test := range []struct{ projection, clauses string }{
		{"a, COUNT(*)", ""},
		{"a, COUNT(*)", " GROUP BY a,b"},
		{"a, COUNT(*)", " GROUP BY a, ORDER BY a"},
		{"a, b, COUNT(*)", " GROUP BY a"},
		{"a, b, COUNT(*)", " GROUP BY a,a"},
		{"a, b, COUNT(*)", " GROUP BY a,c"},
		{"a, b, c, d, COUNT(*)", " GROUP BY a,b,c,d"},
		{"a, A, COUNT(*)", " GROUP BY a,A"},
		{"a, COUNT(*) AS A", " GROUP BY a"},
		{"[__Dataflect_export_oversized], COUNT(*)", " GROUP BY [__Dataflect_export_oversized]"},
		{"a AS renamed, COUNT(*)", " GROUP BY a"},
		{"a, COUNT(*), b", " GROUP BY a,b"},
		{"*, COUNT(*)", " GROUP BY a"},
		{"a", " GROUP BY a"},
		{"COUNT(*)", " GROUP BY a"},
		{"a, COUNT(*)", " GROUP BY bad.a"},
		{"a, COUNT(*)", " GROUP BY a ORDER BY t.a"},
		{"a, COUNT(*)", " GROUP BY a ORDER BY COUNT(*)"},
		{"a, COUNT(*)", " GROUP BY a ORDER BY missing"},
		{"a, COUNT(*)", " GROUP BY a ORDER BY count ASC,count DESC"},
		{"a, COUNT(*)", " GROUP BY a DESC"},
		{"a, COUNT(*)", " GROUP BY [A]"},
		{"a, COUNT(*)", " GROUP BY (a)"},
		{"a, COUNT(*)", " GROUP BY a HAVING COUNT(*)>0"},
	} {
		statement := "SELECT " + test.projection + source + test.clauses
		if _, err := parseSQLServerSelect(statement); !errors.Is(err, errSQLServerUnsupportedSelect) {
			t.Errorf("invalid grouped count accepted: %q (%v)", statement, err)
		}
	}
}

func TestSQLServerSelectGroupedCountChecksReadableComparableKeys(t *testing.T) {
	const input = "SELECT TOP 0 [key], COUNT(*) FROM fixture.items GROUP BY [key]"
	plan, err := parseSQLServerSelect(input)
	if err != nil {
		t.Fatal(err)
	}
	for _, test := range []struct {
		typeID   int
		readable bool
		want     bool
	}{
		{sqlServerTypeDate, true, true}, {231, true, true}, {165, true, true}, {127, false, false},
		{34, true, false}, {35, true, false}, {99, true, false}, {241, true, false},
	} {
		columns := []sqlServerColumn{{name: "key", typeID: test.typeID, readable: test.readable}, {name: "other", typeID: 56, readable: true}}
		query, args, names, _, err := buildSQLServerSelect(plan, columns)
		if !test.want {
			if !errors.Is(err, errSQLServerUnsupportedSelect) {
				t.Errorf("ineligible key type %d accepted (%v)", test.typeID, err)
			}
			continue
		}
		if err != nil || !strings.HasSuffix(query, " ORDER BY [cy_src].[cy_value0] ASC OPTION (EXPAND VIEWS)") ||
			!reflect.DeepEqual(names, []string{"key", "count"}) || !reflect.DeepEqual(args, []any{sql.Named("cy_top", int64(0))}) {
			t.Errorf("eligible key type %d did not compile with TOP 0 and default key order (%v)", test.typeID, err)
		}
	}
}
