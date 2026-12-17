package main

import (
	"database/sql"
	"errors"
	"reflect"
	"strings"
	"testing"
)

func TestSQLServerDecimalPredicatesShareExactPreviewAndExportBindings(t *testing.T) {
	const exact = "123456789012345678901234567890.12345678"
	const neighbor = "123456789012345678901234567890.12345679"
	statement := "SELECT id FROM fixture.items WHERE (amount BETWEEN {{floor}} AND " + neighbor +
		" OR amount NOT BETWEEN NULL AND {{floor}}) AND amount IN (" + exact + ",{{missing}},2)" +
		" AND amount <> '0.1' AND label = '0.1' ORDER BY id"
	_, required, err := prepareSQLServerSelect(statement, nil)
	if err != nil || !reflect.DeepEqual(required, []string{"floor", "missing"}) {
		t.Fatalf("unexpected decimal discovery: %v (%v)", required, err)
	}
	plan, _, err := prepareSQLServerSelect(statement, map[string]queryParameter{
		"floor": {Kind: "text", Text: exact}, "missing": {Kind: "null"},
	})
	if err != nil {
		t.Fatal(err)
	}
	columns := []sqlServerColumn{
		{name: "id", typeID: 56, readable: true},
		{name: "amount", typeID: sqlServerTypeDecimal, precision: 38, scale: 8, readable: true},
		{name: "label", typeID: 231, readable: true},
	}
	const predicate = " WHERE ([cy_src].[amount] BETWEEN CONVERT(decimal(38,8),@term0_0) AND CONVERT(decimal(38,8),@term0_1)" +
		" OR [cy_src].[amount] NOT BETWEEN CONVERT(decimal(38,8),NULL) AND CONVERT(decimal(38,8),@term1_1))" +
		" AND [cy_src].[amount] IN (CONVERT(decimal(38,8),@term2_0),CONVERT(decimal(38,8),NULL),@term2_2)" +
		" AND [cy_src].[amount] <> CONVERT(decimal(38,8),@term3) AND [cy_src].[label] = @term4" +
		" ORDER BY [cy_src].[id] ASC OPTION (EXPAND VIEWS)"
	want := []any{sql.Named("term0_0", exact), sql.Named("term0_1", neighbor), sql.Named("term1_1", exact),
		sql.Named("term2_0", exact), sql.Named("term2_2", int64(2)), sql.Named("term3", "0.1"), sql.Named("term4", "0.1")}
	preview, args, _, _, previewErr := buildSQLServerSelect(plan, columns)
	export, exportArgs, _, exportErr := buildSQLServerExport(plan, columns, nil)
	if previewErr != nil || exportErr != nil || !strings.HasSuffix(preview, predicate) || !strings.HasSuffix(export, predicate) ||
		!reflect.DeepEqual(args, want) || !reflect.DeepEqual(exportArgs, want) {
		t.Fatalf("exact decimal bindings diverged: preview %q %v %v; export %q %v %v", preview, args, previewErr, export, exportArgs, exportErr)
	}
}

func TestSQLServerDecimalPredicatesCheckPrecisionScaleAndType(t *testing.T) {
	for _, tc := range []struct {
		typeID, precision, scale int
		predicate, marker        string
		parameter                queryParameter
	}{
		{108, 9, 2, ">= -1234567", ">= @term0", queryParameter{}},
		{108, 9, 2, "< 12345678", "", queryParameter{}},
		{108, 9, 2, "= 9223372036854775807", "= @term0", queryParameter{}},
		{108, 9, 2, "NOT IN (9223372036854775807,NULL)", "NOT IN (@term0_0,CONVERT(decimal(9,2),NULL))", queryParameter{}},
		{108, 2, 2, "= 0.99", "= CONVERT(decimal(2,2),@term0)", queryParameter{}},
		{108, 2, 2, "= 1.01", "", queryParameter{}},
		{108, 9, 2, "= 1.230", "", queryParameter{}},
		{108, 9, 2, "= 01.23", "", queryParameter{}},
		{108, 9, 2, "= +1.23", "", queryParameter{}},
		{108, 9, 2, "= 1.23e2", "", queryParameter{}},
		{108, 9, 2, "= {{v}}", "", queryParameter{Kind: "real", Text: "1.23"}},
		{108, 9, 2, "BETWEEN 0 AND {{v}}", "", queryParameter{Kind: "integer", Text: "12345678"}},
		{108, 9, 2, "= {{v}}", "= CONVERT(decimal(9,2),@term0)", queryParameter{Kind: "text", Text: "1.2"}},
		{108, 39, 2, "= 1.23", "", queryParameter{}},
		{108, 2, 3, "NOT BETWEEN NULL AND NULL", "", queryParameter{}},
		{56, 10, 0, "= 1.0", "", queryParameter{}},
		{56, 10, 0, "> '1'", "", queryParameter{}},
		{62, 53, 0, "= 1.0", "", queryParameter{}},
		{231, 0, 0, "= 1.0", "", queryParameter{}},
		{231, 0, 0, "= '1.0'", "= @term0", queryParameter{}},
	} {
		t.Run(tc.predicate, func(t *testing.T) {
			var values map[string]queryParameter
			if tc.parameter.Kind != "" {
				values = map[string]queryParameter{"v": tc.parameter}
			}
			plan, _, err := prepareSQLServerSelect("SELECT id FROM fixture.items WHERE value "+tc.predicate, values)
			if tc.marker == "" && errors.Is(err, errSQLServerUnsupportedSelect) {
				return
			}
			if err != nil {
				t.Fatal(err)
			}
			columns := []sqlServerColumn{{name: "id", typeID: 56, readable: true},
				{name: "value", typeID: tc.typeID, precision: tc.precision, scale: tc.scale, readable: true}}
			preview, _, _, _, previewErr := buildSQLServerSelect(plan, columns)
			export, _, _, exportErr := buildSQLServerExport(plan, columns, nil)
			if tc.marker == "" {
				if !errors.Is(previewErr, errSQLServerUnsupportedSelect) || !errors.Is(exportErr, errSQLServerUnsupportedSelect) {
					t.Fatalf("unexpected SQL for type %d: %q (%v), %q (%v)", tc.typeID, preview, previewErr, export, exportErr)
				}
			} else if previewErr != nil || exportErr != nil || !strings.Contains(preview, tc.marker) || !strings.Contains(export, tc.marker) {
				t.Fatalf("missing %q: %q (%v), %q (%v)", tc.marker, preview, previewErr, export, exportErr)
			}
		})
	}
}
