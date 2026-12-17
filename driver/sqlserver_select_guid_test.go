package main

import (
	"database/sql"
	"errors"
	"reflect"
	"strings"
	"testing"
)

const (
	sqlServerFixtureGUIDLower = "0e984725-c51c-4bf4-9960-e1c80e27aba0"
	sqlServerFixtureGUIDUpper = "A987FBC9-4BED-3078-CF07-9141BA07C9F3"
)

func TestSQLServerSelectGUIDsShareBoundPreviewAndExport(t *testing.T) {
	statement := "SELECT id FROM fixture.items WHERE (guid = {{needle}} OR guid != N'" + sqlServerFixtureGUIDUpper +
		"') AND guid IN ({{needle}}, '" + sqlServerFixtureGUIDUpper + "', NULL) AND guid NOT IN ({{other}}, {{missing}}) AND label = {{needle}} ORDER BY id"
	_, required, err := prepareSQLServerSelect(statement, nil)
	if err != nil || !reflect.DeepEqual(required, []string{"needle", "other", "missing"}) {
		t.Fatalf("unexpected GUID parameter discovery: %v (%v)", required, err)
	}
	plan, required, err := prepareSQLServerSelect(statement, map[string]queryParameter{
		"needle":  {Kind: "text", Text: sqlServerFixtureGUIDLower},
		"other":   {Kind: "text", Text: sqlServerFixtureGUIDUpper},
		"missing": {Kind: "null"},
	})
	if err != nil || len(required) != 0 {
		t.Fatalf("could not prepare the GUID query: %v (%v)", required, err)
	}
	columns := []sqlServerColumn{
		{name: "id", typeID: 56, readable: true}, {name: "guid", typeID: 36, readable: true}, {name: "label", typeID: 231, readable: true},
	}
	const predicate = " WHERE ([cy_src].[guid] = CONVERT(uniqueidentifier,@term0) OR [cy_src].[guid] <> CONVERT(uniqueidentifier,@term1))" +
		" AND [cy_src].[guid] IN (CONVERT(uniqueidentifier,@term2_0),CONVERT(uniqueidentifier,@term2_1),CONVERT(uniqueidentifier,NULL))" +
		" AND [cy_src].[guid] NOT IN (CONVERT(uniqueidentifier,@term3_0),CONVERT(uniqueidentifier,NULL))" +
		" AND [cy_src].[label] = @term4 ORDER BY [cy_src].[id] ASC OPTION (EXPAND VIEWS)"
	wantArgs := []any{
		sql.Named("term0", sqlServerFixtureGUIDLower), sql.Named("term1", sqlServerFixtureGUIDUpper),
		sql.Named("term2_0", sqlServerFixtureGUIDLower), sql.Named("term2_1", sqlServerFixtureGUIDUpper),
		sql.Named("term3_0", sqlServerFixtureGUIDUpper), sql.Named("term4", sqlServerFixtureGUIDLower),
	}
	preview, previewArgs, _, _, err := buildSQLServerSelect(plan, columns)
	exported, exportArgs, _, exportErr := buildSQLServerExport(plan, columns, nil)
	for _, route := range []struct {
		name string
		sql  string
		args []any
		err  error
	}{{"preview", preview, previewArgs, err}, {"export", exported, exportArgs, exportErr}} {
		if route.err != nil || !strings.HasSuffix(route.sql, predicate) || !reflect.DeepEqual(route.args, wantArgs) ||
			strings.Contains(route.sql, sqlServerFixtureGUIDLower) || strings.Contains(route.sql, sqlServerFixtureGUIDUpper) {
			t.Errorf("%s did not bind the GUID predicate: %q, args=%v, err=%v", route.name, route.sql, route.args, route.err)
		}
	}
}

func TestSQLServerSelectGUIDsRejectMalformedOrIncompatibleOperands(t *testing.T) {
	columns := []sqlServerColumn{{name: "id", typeID: 56, readable: true}, {name: "guid", typeID: 36, readable: true}}
	const prefix = "SELECT id FROM fixture.items WHERE "
	assertRejected := func(t *testing.T, sql string, parameters map[string]queryParameter) {
		t.Helper()
		plan, _, err := prepareSQLServerSelect(prefix+sql, parameters)
		if errors.Is(err, errSQLServerUnsupportedSelect) {
			return
		}
		if err != nil {
			t.Fatal(err)
		}
		if _, _, _, _, err := buildSQLServerSelect(plan, columns); !errors.Is(err, errSQLServerUnsupportedSelect) {
			t.Errorf("preview accepted %q (%v)", sql, err)
		}
		if _, _, _, err := buildSQLServerExport(plan, columns, nil); !errors.Is(err, errSQLServerUnsupportedSelect) {
			t.Errorf("export accepted %q (%v)", sql, err)
		}
	}
	for _, malformed := range []string{
		"", sqlServerFixtureGUIDLower[:35], sqlServerFixtureGUIDLower + "suffix", sqlServerFixtureGUIDLower + " ",
		" " + sqlServerFixtureGUIDLower, strings.ReplaceAll(sqlServerFixtureGUIDLower, "-", ""), "{" + sqlServerFixtureGUIDLower + "}",
		"0e98472g" + sqlServerFixtureGUIDLower[8:], "０" + sqlServerFixtureGUIDLower[1:],
		strings.Replace(sqlServerFixtureGUIDLower, "-", "_", 1),
	} {
		t.Run("malformed "+malformed, func(t *testing.T) {
			assertRejected(t, "guid = {{candidate}}", map[string]queryParameter{"candidate": {Kind: "text", Text: malformed}})
			assertRejected(t, "guid IN ('"+sqlServerFixtureGUIDLower+"', '"+malformed+"')", nil)
		})
	}
	for _, parameter := range []queryParameter{{Kind: "integer", Text: "1"}, {Kind: "real", Text: "1.0"}, {Kind: "boolean", Text: "true"}} {
		t.Run(parameter.Kind, func(t *testing.T) {
			assertRejected(t, "guid <> {{candidate}}", map[string]queryParameter{"candidate": parameter})
		})
	}
	for _, predicate := range []string{
		"guid > {{candidate}}", "guid BETWEEN {{candidate}} AND NULL", "guid NOT BETWEEN NULL AND {{candidate}}",
		"guid LIKE {{candidate}}", "id = {{candidate}}",
	} {
		t.Run(predicate, func(t *testing.T) {
			assertRejected(t, predicate, map[string]queryParameter{"candidate": {Kind: "text", Text: sqlServerFixtureGUIDLower}})
		})
	}
}
