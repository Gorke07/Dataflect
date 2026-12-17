package main

import (
	"bytes"
	"database/sql"
	"encoding/json"
	"errors"
	"reflect"
	"strings"
	"testing"
)

const sqlServerParameterQuery = `{"operation":"query","source":{"engine":"sqlserver","host":"localhost","port":1433,"database":"fixture","user":"reader","password":"fixture-only","read_only":true,"ca_certificate_pem":"intentionally invalid CA"},"sql":"SELECT id FROM fixture.items WHERE id >= {{floor}} AND label != {{tag}} AND id <> {{floor}}"}`

func TestSQLServerSelectParameterDiscoveryAndRefusalBeforeConnection(t *testing.T) {
	withParameters := func(parameters string) string {
		return strings.TrimSuffix(sqlServerParameterQuery, "}") + `,"parameters":` + parameters + `}`
	}
	for _, test := range []struct {
		name string
		wire string
		want string
	}{
		{"discovery", sqlServerParameterQuery, `{"required_parameters":["floor","tag"]}`},
		{"no implicit ordered text", withParameters(`{"floor":{"kind":"text","text":"three"},"tag":{"kind":"text","text":"name"}}`), `{"native_read_issue":{"code":"syntax_error"}}`},
		{"no null range", withParameters(`{"floor":{"kind":"null"},"tag":{"kind":"text","text":"name"}}`), `{"native_read_issue":{"code":"syntax_error"}}`},
		{"missing", withParameters(`{"floor":{"kind":"integer","text":"3"}}`), `{"native_read_issue":{"code":"syntax_error"}}`},
		{"extra", withParameters(`{"floor":{"kind":"integer","text":"3"},"tag":{"kind":"text"},"extra":{"kind":"text"}}`), `{"native_read_issue":{"code":"syntax_error"}}`},
		{"invalid type value", withParameters(`{"floor":{"kind":"integer","text":"9223372036854775808"},"tag":{"kind":"text"}}`), `{"native_read_issue":{"code":"syntax_error"}}`},
		{"duplicate names", withParameters(`{"floor":{"kind":"integer","text":"1"},"floor":{"kind":"integer","text":"2"},"tag":{"kind":"text"}}`), `{"error":"Invalid database request."}`},
		{"duplicate value fields", withParameters(`{"floor":{"kind":"integer","text":"1","text":"2"},"tag":{"kind":"text"}}`), `{"error":"Invalid database request."}`},
		{"null map", withParameters(`null`), `{"error":"Invalid database request."}`},
		{"empty map", withParameters(`{}`), `{"error":"Invalid database request."}`},
		{"duplicate maps", strings.TrimSuffix(withParameters(`{}`), "}") + `,"parameters":{"floor":{"kind":"integer","text":"1"},"tag":{"kind":"text"}}}`, `{"error":"Invalid database request."}`},
		{"duplicate source field", strings.Replace(sqlServerParameterQuery, `"read_only":true`, `"read_only":false,"read_only":true`, 1), `{"error":"Invalid database request."}`},
		{"trailing data", sqlServerParameterQuery + `{}`, `{"error":"Invalid database request."}`},
	} {
		t.Run(test.name, func(t *testing.T) {
			var output bytes.Buffer
			status := runDriver([]string{nativeProtocolFlag, "query"}, strings.NewReader(test.wire), &output)
			// The invalid CA deliberately makes even a connection setup give a
			// different fixed code. Neither discovery nor validation gets there.
			if status != 0 || output.String() != nativeProtocolBanner+test.want+"\n" {
				t.Fatalf("expected pre-connection reply %s; status %d, got %q", test.want, status, output.String())
			}
		})
	}
	var compatibility request
	if err := decodeRequest(strings.NewReader(`{"operation":"query","source":{"engine":"postgres"},"sql":"SELECT 1"}{}`), "query", &compatibility); err != nil {
		t.Fatalf("strict SQL Server route changed the existing query decoder: %v", err)
	}
}

func TestSQLServerSelectTypedParametersMatchAcrossPreviewAndExport(t *testing.T) {
	const query = "SELECT TOP 2 id FROM fixture.items WHERE id >= {{limit}} AND real_val = {{ratio}} AND float_val <> {{ratio}} AND flag != {{set}} AND label = {{text}} ORDER BY id"
	values := map[string]queryParameter{
		"limit": {Kind: "integer", Text: "-42"}, "ratio": {Kind: "real", Text: "0.1"},
		"set": {Kind: "boolean", Text: "false"}, "text": {Kind: "text", Text: "O'Brien; -- {{ignored}}"},
	}
	plan, required, err := prepareSQLServerSelect(query, values)
	if err != nil || required != nil {
		t.Fatalf("typed operands were not bound: %v %v", required, err)
	}
	columns := []sqlServerColumn{
		{name: "id", typeID: 127, readable: true}, {name: "real_val", typeID: 59, readable: true}, {name: "float_val", typeID: 62, readable: true},
		{name: "flag", typeID: 104, readable: true}, {name: "label", typeID: 231, readable: true},
	}
	preview, previewArgs, _, _, err := buildSQLServerSelect(plan, columns)
	if err != nil {
		t.Fatal(err)
	}
	exported, exportArgs, _, err := buildSQLServerExport(plan, columns, nil)
	if err != nil {
		t.Fatal(err)
	}
	wantArgs := []any{sql.Named("term0", int64(-42)), sql.Named("term1", float32(0.1)), sql.Named("term2", float64(0.1)),
		sql.Named("term3", false), sql.Named("term4", values["text"].Text), sql.Named("cy_top", int64(2))}
	const predicate = " WHERE [cy_src].[id] >= @term0 AND [cy_src].[real_val] = @term1 AND [cy_src].[float_val] <> @term2 AND [cy_src].[flag] <> @term3 AND [cy_src].[label] = @term4 ORDER BY [cy_src].[id] ASC OPTION (EXPAND VIEWS)"
	if !strings.HasSuffix(preview, predicate) || !strings.HasSuffix(exported, predicate) ||
		!reflect.DeepEqual(previewArgs, wantArgs) || !reflect.DeepEqual(exportArgs, wantArgs) {
		t.Fatal("a SQL Server path changed the independent typed bindings or interpolated input")
	}
	for _, wrong := range []struct {
		column string
		value  queryParameter
	}{
		{"id", queryParameter{Kind: "boolean", Text: "true"}},
		{"label", queryParameter{Kind: "real", Text: "1"}},
		{"real_val", queryParameter{Kind: "real", Text: "1e100"}},
	} {
		plan, _, err := prepareSQLServerSelect("SELECT id FROM fixture.items WHERE "+wrong.column+" = {{value}}", map[string]queryParameter{"value": wrong.value})
		if err != nil {
			t.Fatalf("bound value should reach catalog verification: %v", err)
		}
		if _, _, _, _, err := buildSQLServerSelect(plan, columns); !errors.Is(err, errSQLServerUnsupportedSelect) {
			t.Fatalf("preview accepted incompatible operand on %s", wrong.column)
		}
		if _, _, _, err := buildSQLServerExport(plan, columns, nil); !errors.Is(err, errSQLServerUnsupportedSelect) {
			t.Fatalf("export accepted incompatible operand on %s", wrong.column)
		}
	}
}

func TestSQLServerSelectBoundNullPreservesANSIComparisonSemantics(t *testing.T) {
	quoted, discovered, err := prepareSQLServerSelect("SELECT id FROM fixture.items WHERE label = '{{literal}}'", nil)
	if err != nil || discovered != nil || quoted.filters[0].value != "{{literal}}" {
		t.Fatal("quoted braces are text, not a parameter")
	}
	for _, operator := range []string{"=", "!="} {
		plan, _, err := prepareSQLServerSelect("SELECT id FROM fixture.items WHERE label "+operator+" {{nil}} AND label IS NULL", map[string]queryParameter{"nil": {Kind: "null"}})
		if err != nil {
			t.Fatal(err)
		}
		columns := []sqlServerColumn{{name: "id", typeID: 127, readable: true}, {name: "label", typeID: 231, readable: true}}
		statement, args, _, _, err := buildSQLServerSelect(plan, columns)
		if err != nil || len(args) != 0 || !strings.Contains(statement, "WHERE 1=0 AND [cy_src].[label] IS NULL") {
			t.Fatalf("bound NULL comparison must match no row, independently of server settings: %s, %v", statement, err)
		}
		if _, _, _, _, err := buildSQLServerSelect(plan, columns[:1]); !errors.Is(err, errSQLServerUnsupportedSelect) {
			t.Fatal("NULL comparison bypassed catalog validation")
		}
	}
	var params map[string]queryParameter
	if err := json.Unmarshal([]byte(`{"x":{"kind":"real","text":"NaN"}}`), &params); err != nil {
		t.Fatal(err)
	}
	if _, _, err := prepareSQLServerSelect("SELECT id FROM fixture.items WHERE real_val = {{x}}", params); !errors.Is(err, errSQLServerUnsupportedSelect) {
		t.Fatal("non-finite bound reals must fail before catalog access")
	}
}

func TestSQLServerSelectLikeDiscoversAndValidatesNamedOperands(t *testing.T) {
	const statement = "SELECT id FROM fixture.items WHERE label LIKE {{query}} AND note NOT LIKE {{query}}"
	_, required, err := prepareSQLServerSelect(statement, nil)
	if err != nil || !reflect.DeepEqual(required, []string{"query"}) {
		t.Fatalf("LIKE did not discover the repeated name once: %v %v", required, err)
	}
	for _, invalid := range []queryParameter{
		{Kind: "integer", Text: "1"}, {Kind: "real", Text: "1.0"}, {Kind: "boolean", Text: "true"},
		{Kind: "text", Text: strings.Repeat("x", 4_001)}, {Kind: "text", Text: "x\x00y"},
	} {
		if _, _, err := prepareSQLServerSelect(statement, map[string]queryParameter{"query": invalid}); !errors.Is(err, errSQLServerUnsupportedSelect) {
			t.Errorf("LIKE failed to reject invalid typed %s operand before connecting: %v", invalid.Kind, err)
		}
	}
	columns := []sqlServerColumn{{name: "id", typeID: 127, readable: true}, {name: "label", typeID: 231, readable: true}, {name: "note", typeID: 167, readable: true}}
	plan, _, err := prepareSQLServerSelect(statement, map[string]queryParameter{"query": {Kind: "null"}})
	if err != nil {
		t.Fatal(err)
	}
	statementSQL, args, _, _, err := buildSQLServerSelect(plan, columns)
	if err != nil || len(args) != 0 || !strings.Contains(statementSQL, "WHERE 1=0 AND 1=0 OPTION (EXPAND VIEWS)") {
		t.Fatalf("LIKE and NOT LIKE comparisons with NULL must match no rows: %s, %v", statementSQL, err)
	}
}
