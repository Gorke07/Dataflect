package main

import (
	"bytes"
	"database/sql"
	"encoding/json"
	"errors"
	"reflect"
	"slices"
	"strings"
	"testing"
)

func TestSQLServerSelectBooleanPrecedenceMatchesAcrossPreviewAndExport(t *testing.T) {
	const base = "SELECT [scope]]1].[id] FROM [fixture].[items] AS [scope]]1] WHERE "
	const rawText = "O'Brien (AND OR) {{literal}}"
	params := map[string]queryParameter{"zfloor": {Kind: "integer", Text: "-2"}, "aneedle": {Kind: "text", Text: "x%"}}
	columns := []sqlServerColumn{
		{name: "id", typeID: 127, readable: true},
		{name: "OR", typeID: 231, readable: true},
		{name: "flag", typeID: 104, readable: true},
		{name: "label", typeID: 231, readable: true},
	}
	for _, test := range []struct {
		name, expression, canonical string
		required                    []string
		parameters                  map[string]queryParameter
		args                        []any
	}{
		{
			name:       "and binds before or",
			expression: "[id] = 1 oR [id] > 4 AnD [OR] = N'O''Brien (AND OR) {{literal}}'",
			canonical:  "[cy_src].[id] = @term0 OR [cy_src].[id] > @term1 AND [cy_src].[OR] = @term2",
			args:       []any{sql.Named("term0", int64(1)), sql.Named("term1", int64(4)), sql.Named("term2", rawText)},
		},
		{
			name:       "explicit group overrides precedence",
			expression: "([id] = 1 OR [id] > 4) AND [OR] = N'O''Brien (AND OR) {{literal}}'",
			canonical:  "([cy_src].[id] = @term0 OR [cy_src].[id] > @term1) AND [cy_src].[OR] = @term2",
			args:       []any{sql.Named("term0", int64(1)), sql.Named("term1", int64(4)), sql.Named("term2", rawText)},
		},
		{
			name: "nested groups and repeated names",
			expression: "(([scope]]1].[id] >= {{zfloor}} OR [OR] = N'O''Brien (AND OR) {{literal}}') AND " +
				"([id] <> {{zfloor}} OR ([flag] IS NULL AND [label] NOT LIKE {{aneedle}})))",
			canonical: "(([cy_src].[id] >= @term0 OR [cy_src].[OR] = @term1) AND " +
				"([cy_src].[id] <> @term2 OR ([cy_src].[flag] IS NULL AND [cy_src].[label] NOT LIKE @term4)))",
			required:   []string{"zfloor", "aneedle"},
			parameters: params,
			args:       []any{sql.Named("term0", int64(-2)), sql.Named("term1", rawText), sql.Named("term2", int64(-2)), sql.Named("term4", "x%")},
		},
		{
			name:       "null comparison inside or",
			expression: "([id] = {{missing}} OR [flag] IS NOT NULL) AND [id] = {{key}}",
			canonical:  "(1=0 OR [cy_src].[flag] IS NOT NULL) AND [cy_src].[id] = @term2",
			required:   []string{"missing", "key"},
			parameters: map[string]queryParameter{"missing": {Kind: "null"}, "key": {Kind: "integer", Text: "7"}},
			args:       []any{sql.Named("term2", int64(7))},
		},
	} {
		t.Run(test.name, func(t *testing.T) {
			statement := base + test.expression + " ORDER BY [scope]]1].[id]"
			if _, required, err := prepareSQLServerSelect(statement, nil); err != nil || !slices.Equal(required, test.required) {
				t.Fatalf("unexpected parameter discovery: %v, %v", required, err)
			}
			plan, required, err := prepareSQLServerSelect(statement, test.parameters)
			if err != nil || len(required) != 0 {
				t.Fatalf("unexpected bound plan: %v, %v", required, err)
			}
			preview, previewArgs, names, hidden, err := buildSQLServerSelect(plan, columns)
			export, exportArgs, guard, exportErr := buildSQLServerExport(plan, columns, nil)
			wantClause := " WHERE " + test.canonical + " ORDER BY [cy_src].[id] ASC OPTION (EXPAND VIEWS)"
			if err != nil || exportErr != nil || hidden != 0 || !slices.Equal(names, []string{"id"}) || !slices.Equal(guard.names, names) {
				t.Fatalf("building select: %v, %v, visible %v, hidden %d", err, exportErr, names, hidden)
			}
			if !strings.HasSuffix(preview, wantClause) || !strings.HasSuffix(export, wantClause) ||
				!reflect.DeepEqual(previewArgs, test.args) || !reflect.DeepEqual(exportArgs, test.args) {
				t.Fatalf("expected canonical SQL and lexical arguments\npreview: %s (%v)\nexport: %s (%v)", preview, previewArgs, export, exportArgs)
			}
		})
	}
}

func TestSQLServerSelectBooleanLimitsAndPreConnectionRefusals(t *testing.T) {
	const base = "SELECT id FROM fixture.items WHERE "
	const maxGroupDepth = 8
	grouped := func(depth int, predicate string) string {
		return strings.Repeat("(", depth) + predicate + strings.Repeat(")", depth)
	}
	for _, valid := range []string{
		"id IS NOT NULL OR id = 1",
		grouped(maxGroupDepth, "id = 1"),
		grouped(maxGroupDepth, "id = 1") + strings.Repeat(" OR (id = 1)", dataFilterLimit-1),
	} {
		if _, err := parseSQLServerSelect(base + valid); err != nil {
			t.Fatalf("a predicate at the grammar boundary failed: %q: %v", valid, err)
		}
	}
	login := source{Engine: "sqlserver", Host: "127.0.0.1", Port: 1433, Database: "fixture", User: "reader",
		Password: "fixture-only", CACertificatePEM: "intentionally invalid CA", ReadOnly: true}
	for _, invalid := range []string{
		grouped(maxGroupDepth+1, "id = 1"),
		grouped(2, "id = 1"+strings.Repeat(" OR (id = 1)", dataFilterLimit)),
		"()", "(id = 1", "id = 1)", "((id = 1) OR ())",
		"OR id = 1", "id = 1 OR", "(id = 1 AND)", "id = 1 OR OR id = 2", "(id = 1)(id = 2)",
		"NOT (id = 1 OR id = 2)", "id = 1 OR (1 = 1)", "(id) = 1",
		"id = 1 OR (SELECT id FROM fixture.items)", "(id = 1 OR /* comment */ id = 2)",
		"(id = 1); SELECT id FROM fixture.items", "OR = 1",
	} {
		t.Run(invalid, func(t *testing.T) {
			statement := base + invalid
			wire := func(operation string) []byte {
				t.Helper()
				payload, err := json.Marshal(map[string]any{"operation": operation, "source": login, "sql": statement})
				if err != nil {
					t.Fatal(err)
				}
				return payload
			}
			var output bytes.Buffer
			status := runDriver([]string{nativeProtocolFlag, "query"}, bytes.NewReader(wire("query")), &output)
			if status != 0 || output.String() != nativeProtocolBanner+`{"native_read_issue":{"code":"syntax_error"}}`+"\n" {
				t.Fatalf("preview did not reject before using its invalid CA: status %d, %q", status, output.String())
			}
			for _, operation := range []string{nativeExportCSV, nativeExportJSONL} {
				output.Reset()
				err := runNativeExportCLI(t.Context(), operation, true, bytes.NewReader(wire(operation)), &output)
				if !errors.Is(err, errSQLServerUnsupportedSelect) || output.Len() != 0 {
					t.Fatalf("%s did not reject before opening a stream: %v, %q", operation, err, output.String())
				}
			}
		})
	}
}

func TestSQLServerSelectBooleanChecksNonMatchingBranchesAgainstCatalog(t *testing.T) {
	plan, _, err := prepareSQLServerSelect("SELECT id FROM fixture.items WHERE (id = 1 OR hidden <> {{missing}})",
		map[string]queryParameter{"missing": {Kind: "null"}})
	if err != nil {
		t.Fatal(err)
	}
	columns := []sqlServerColumn{{name: "id", typeID: 127, readable: true}, {name: "hidden", typeID: 127}}
	if _, _, _, _, err := buildSQLServerSelect(plan, columns); !errors.Is(err, errSQLServerUnsupportedSelect) {
		t.Fatalf("preview ignored an unreadable column in a non-matching branch: %v", err)
	}
	if _, _, _, err := buildSQLServerExport(plan, columns, nil); !errors.Is(err, errSQLServerUnsupportedSelect) {
		t.Fatalf("export ignored an unreadable column in a non-matching branch: %v", err)
	}
}
