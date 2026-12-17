package main

import (
	"database/sql"
	"errors"
	"fmt"
	"reflect"
	"strings"
	"testing"
)

func TestSQLServerSelectCountUsesNativeAggregateAndBoundFilters(t *testing.T) {
	const input = "SELECT TOP (0) COUNT(*), COUNT_BIG(e.[note]])]) AS [held]]keys] FROM fixture.items AS e WHERE e.id IN ({{key}},NULL)"
	_, required, err := prepareSQLServerSelect(input, nil)
	if err != nil || !reflect.DeepEqual(required, []string{"key"}) {
		t.Fatalf("unexpected count parameter discovery: %v, %v", required, err)
	}
	plan, _, err := prepareSQLServerSelect(input, map[string]queryParameter{"key": {Kind: "integer", Text: "17"}})
	if err != nil {
		t.Fatal(err)
	}
	columns := []sqlServerColumn{{name: "id", typeID: 127, readable: true}, {name: "note])", typeID: 231, readable: true},
		{name: "hidden_count", typeID: 127}}
	preview, previewArgs, names, hidden, err := buildSQLServerSelect(plan, columns)
	exported, exportArgs, guard, exportErr := buildSQLServerExport(plan, columns, nil)
	const projection = "SELECT TOP (@cy_top) COUNT(*) AS [count],COUNT_BIG([cy_src].[note]])]) AS [held]]keys]"
	const from = " FROM [fixture].[items] AS [cy_src] WHERE [cy_src].[id] IN (@term0_0,NULL) OPTION (EXPAND VIEWS)"
	wantNames := []string{"count", "held]keys"}
	wantArgs := []any{sql.Named("term0_0", int64(17)), sql.Named("cy_top", int64(0))}
	if err != nil || exportErr != nil || hidden != 0 || preview != projection+from ||
		exported != projection+",CAST(0 AS bit) AS [__dataflect_export_oversized]"+from ||
		!reflect.DeepEqual(names, wantNames) || !reflect.DeepEqual(guard.names, wantNames) ||
		!reflect.DeepEqual(previewArgs, wantArgs) || !reflect.DeepEqual(exportArgs, wantArgs) {
		t.Fatalf("wrong native count query/argument shape: %q, %q (%v, %v)", preview, exported, err, exportErr)
	}
	for _, resultName := range []string{"count", "count_big", "held]keys"} {
		augmented := sqlServerExportGuard{names: []string{resultName}}
		if err := augmented.verifyRow([]any{int64(0), false}); err != nil {
			t.Fatalf("bounded aggregate result could not stream: %v", err)
		}
	}
}

func TestSQLServerSelectCountBoundsAndRefusesUnsupportedProjection(t *testing.T) {
	const from = " FROM fixture.items"
	aggregates := make([]string, sqlServerSelectCountLimit+1)
	for i := range aggregates {
		aggregates[i] = fmt.Sprintf("COUNT(*) AS c%d", i)
	}
	for _, statement := range []string{
		"SELECT " + strings.Join(aggregates[:sqlServerSelectCountLimit], ",") + from,
		"SELECT COUNT(*), COUNT_BIG(*)" + from,
		"SELECT COUNT(DISTINCT [DISTINCT])" + from,
		"SELECT count, [COUNT_BIG]" + from,
	} {
		if _, err := parseSQLServerSelect(statement); err != nil {
			t.Errorf("supported count projection rejected: %q (%v)", statement, err)
		}
	}
	for _, statement := range []string{
		"SELECT " + strings.Join(aggregates, ",") + from,
		"SELECT i, COUNT(*)" + from,
		"SELECT COUNT(*), i" + from,
		"SELECT COUNT(*)," + from,
		"SELECT COUNT(*), COUNT(*)" + from,
		"SELECT COUNT(*) AS total, COUNT_BIG(*) AS [TOTAL]" + from,
		"SELECT COUNT(*) AS [__DATAFLECT_EXPORT_OVERSIZED]" + from,
		"SELECT COUNT(*) total" + from,
		"SELECT COUNT(DISTINCT *)" + from,
		"SELECT COUNT_BIG(DISTINCT *)" + from,
		"SELECT COUNT(DISTINCT)" + from,
		"SELECT COUNT(DISTINCT DISTINCT)" + from,
		"SELECT COUNT(DISTINCT i,j)" + from,
		"SELECT COUNT_BIG(DISTINCT i+1)" + from,
		"SELECT COUNT(DISTINCT {{parameter}})" + from,
		"SELECT COUNT(DISTINCT (SELECT i FROM fixture.items))" + from,
		"SELECT COUNT_BIG(DISTINCT e.*)" + from + " AS e",
		"SELECT COUNT(DISTINCT others.i)" + from + " AS e",
		"SELECT COUNT(DISTINCT i) OVER ()" + from,
		"SELECT COUNT(ALL i)" + from,
		"SELECT COUNT(1)" + from,
		"SELECT COUNT({{field}})" + from,
		"SELECT COUNT((i))" + from,
		"SELECT COUNT(i+1)" + from,
		"SELECT COUNT((SELECT i FROM fixture.items))" + from,
		"SELECT COUNT(others.i)" + from + " AS chosen",
		"SELECT COUNT(e.*)" + from + " AS e",
		"SELECT COUNT(*) OVER ()" + from,
		"SELECT COUNT(*)" + from + " ORDER BY count",
		"SELECT COUNT(*)" + from + " GROUP BY i",
		"SELECT COUNT(*)" + from + " HAVING COUNT(*)>0",
	} {
		if _, err := parseSQLServerSelect(statement); !errors.Is(err, errSQLServerUnsupportedSelect) {
			t.Errorf("unsupported aggregate accepted: %q (%v)", statement, err)
		}
	}
}

func TestSQLServerSelectCountDistinctBuildsGlobalAndGroupedSQL(t *testing.T) {
	columns := []sqlServerColumn{{name: "tenant", typeID: 56, readable: true},
		{name: "tag]", typeID: 231, readable: true}, {name: "date", typeID: 40, readable: true}}
	for _, test := range []struct {
		query string
		names []string
		parts []string
	}{
		{"SELECT COUNT(diStincT e.[tag]]]), COUNT_BIG(DISTINCT [date]) FROM fixture.items AS e WHERE e.tenant={{id}}",
			[]string{"count", "count_big"}, []string{
				"COUNT(DISTINCT [cy_src].[tag]]]) AS [count],COUNT_BIG(DISTINCT [cy_src].[date]) AS [count_big]",
				" WHERE [cy_src].[tenant] = @term0",
			}},
		{"SELECT e.tenant, COUNT_BIG(DISTINCT e.[tag]]]) AS unique_tags, COUNT(e.[tag]]]) AS all_tags FROM fixture.items AS e WHERE e.tenant={{id}} GROUP BY e.tenant ORDER BY unique_tags DESC",
			[]string{"tenant", "unique_tags", "all_tags"}, []string{
				"COUNT_BIG(DISTINCT [cy_src].[tag]]]) AS [cy_value1],COUNT([cy_src].[tag]]]) AS [cy_value2]",
				" WHERE [cy_src].[tenant] = @term0 GROUP BY [cy_src].[tenant]) AS [cy_src]",
				" ORDER BY [cy_src].[cy_value1] DESC,[cy_src].[cy_value0] ASC",
			}},
	} {
		plan, _, err := prepareSQLServerSelect(test.query, map[string]queryParameter{"id": {Kind: "integer", Text: "17"}})
		if err != nil {
			t.Fatal(err)
		}
		preview, previewArgs, names, hidden, err := buildSQLServerSelect(plan, columns)
		exported, exportArgs, guard, exportErr := buildSQLServerExport(plan, columns, nil)
		wantArgs := []any{sql.Named("term0", int64(17))}
		if err != nil || exportErr != nil || hidden != 0 || !reflect.DeepEqual(names, test.names) ||
			!reflect.DeepEqual(guard.names, names) || !reflect.DeepEqual(previewArgs, wantArgs) || !reflect.DeepEqual(exportArgs, wantArgs) {
			t.Fatalf("preview/export differed in distinct result shape or bindings: %q, %q (%v, %v)", preview, exported, err, exportErr)
		}
		for _, part := range test.parts {
			if !strings.Contains(preview, part) || !strings.Contains(exported, part) {
				t.Fatalf("expected %q in rebuilt preview and export: %q, %q", part, preview, exported)
			}
		}
	}
}

func TestSQLServerSelectCountDistinctNeedsReadableComparableMetadata(t *testing.T) {
	for _, test := range []struct {
		typeID   int
		readable bool
		want     bool
	}{
		{40, true, true}, {104, true, true}, {106, true, true}, {127, true, true}, {165, true, true}, {231, true, true},
		{34, true, false}, {35, true, false}, {99, true, false}, {98, true, false}, {240, true, false}, {241, true, false},
		{231, false, false}, {127, false, false},
	} {
		columns := []sqlServerColumn{{name: "id", typeID: 56, readable: true}, {name: "target", typeID: test.typeID, readable: test.readable}}
		for _, input := range []string{
			"SELECT COUNT(DISTINCT target) FROM fixture.items",
			"SELECT id, COUNT_BIG(DISTINCT target) FROM fixture.items GROUP BY id",
		} {
			plan, err := parseSQLServerSelect(input)
			if err != nil {
				t.Fatal(err)
			}
			_, _, _, _, previewErr := buildSQLServerSelect(plan, columns)
			_, _, _, exportErr := buildSQLServerExport(plan, columns, nil)
			if test.want && (previewErr != nil || exportErr != nil) ||
				!test.want && (!errors.Is(previewErr, errSQLServerUnsupportedSelect) || !errors.Is(exportErr, errSQLServerUnsupportedSelect)) {
				t.Errorf("type=%d readable=%t SQL %q wanted support %t, got (%v, %v)", test.typeID, test.readable, input, test.want, previewErr, exportErr)
			}
		}
	}
}

func TestSQLServerSelectCountRequiresScopedReadableStoredCatalog(t *testing.T) {
	columns := []sqlServerColumn{
		{name: "xml_value", typeID: 241, readable: true},
		{name: "image_value", typeID: 34, readable: true},
		{name: "text_value", typeID: 35, readable: true},
		{name: "ntext_value", typeID: 99, readable: true},
		{name: "unreadable", typeID: 127},
	}
	for _, test := range []struct {
		expression string
		valid      bool
	}{
		{"COUNT(*)", true},
		{"COUNT_BIG(xml_value)", true},
		{"COUNT(unreadable)", false},
		{"COUNT(nonexistent)", false},
		{"COUNT(image_value)", false},
		{"COUNT(text_value)", false},
		{"COUNT(ntext_value)", false},
	} {
		plan, err := parseSQLServerSelect("SELECT TOP 2 " + test.expression + " FROM fixture.items")
		if err != nil {
			t.Fatal(err)
		}
		preview, args, _, _, err := buildSQLServerSelect(plan, columns)
		_, _, _, exportErr := buildSQLServerExport(plan, columns, nil)
		if test.valid {
			if err != nil || exportErr != nil || !strings.HasPrefix(preview, "SELECT TOP (@cy_top) ") ||
				!reflect.DeepEqual(args, []any{sql.Named("cy_top", int64(1))}) {
				t.Errorf("authorized aggregate %q rejected or exceeded one output row: %v, %v", test.expression, err, exportErr)
			}
		} else if !errors.Is(err, errSQLServerUnsupportedSelect) || !errors.Is(exportErr, errSQLServerUnsupportedSelect) {
			t.Errorf("unauthorized aggregate %q reached compilation: %v, %v", test.expression, err, exportErr)
		}
		if _, _, _, _, err := buildSQLServerSelect(plan, columns[4:]); !errors.Is(err, errSQLServerUnsupportedSelect) {
			t.Errorf("no-readable-column catalog was accepted for %q", test.expression)
		}
	}
}
