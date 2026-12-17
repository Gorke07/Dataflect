package main

import (
	"fmt"
	"reflect"
	"strings"
	"testing"
)

func TestQueryParameterBindingKeepsValuesOutOfSQL(t *testing.T) {
	injectedText := "Résumé\n'); SELECT 99; --"
	values := map[string]queryParameter{
		"query": {Kind: "text", Text: injectedText},
		"Min":   {Kind: "integer", Text: "-9223372036854775808"},
		"rate":  {Kind: "real", Text: "+1.25e-2"},
		"found": {Kind: "boolean", Text: "true"},
		"_none": {Kind: "null"},
	}
	statement := "SELECT {{query}}, {{Min}}, {{rate}}, {{found}}, {{_none}}, {{query}}"
	required := []string{"query", "Min", "rate", "found", "_none"}
	args := []any{injectedText, int64(-9223372036854775808), 0.0125, true, nil, injectedText}
	for _, test := range []struct {
		engine, bound, discovery string
	}{
		{"sqlite", "SELECT ?, ?, ?, ?, ?, ?", "SELECT ?, ?, ?, ?, ?, ?"},
		{"mysql", "SELECT ?, ?, ?, ?, ?, ?", "SELECT ?, ?, ?, ?, ?, ?"},
		{"postgres", "SELECT $1, ($2::bigint), ($3::double precision), ($4::boolean), $5, $6", "SELECT $1, $2, $3, $4, $5, $6"},
	} {
		t.Run(test.engine, func(t *testing.T) {
			sql, gotArgs, gotRequired, err := bindQueryParameters(test.engine, "", statement, nil)
			if err != nil || sql != test.discovery || gotArgs != nil || !reflect.DeepEqual(gotRequired, required) {
				t.Fatalf("discover = %q, %#v, %#v, %v", sql, gotArgs, gotRequired, err)
			}
			sql, gotArgs, gotRequired, err = bindQueryParameters(test.engine, "", statement, values)
			if err != nil || sql != test.bound || !reflect.DeepEqual(gotArgs, args) || !reflect.DeepEqual(gotRequired, required) {
				t.Fatalf("bind = %q, %#v, %#v, %v", sql, gotArgs, gotRequired, err)
			}
		})
	}
}

func TestQueryParameterLexingUsesDialectQuotesAndComments(t *testing.T) {
	for _, test := range []struct {
		name, engine, mode, prefix, suffix string
	}{
		{"sqlite", "sqlite", "", "SELECT '{{literal}}', \"a{{identifier}}\", `{{tick}}`, [x{{bracket}}], col$1, /* {{bad name}} */ ", " -- {{comment}}\r {{same comment}}"},
		{"mysql_default", "mysql", "", "SELECT 'a\\'{{single}}', \"x\\\"{{double}}\", `a``{{tick}}`, # {{line}}\n /* {{block}} */ ", " -- {{tail}}"},
		{"mysql_ansi", "mysql", "STRICT_TRANS_TABLES,ANSI_QUOTES", "SELECT \"ends with \\\", 'it\\'s {{literal}}', ", ""},
		{"mysql_no_escapes", "mysql", "NO_BACKSLASH_ESCAPES", "SELECT 'ends with \\', \"ends with \\\", ", ""},
		{"mysql_dash_requires_whitespace", "mysql", "", "SELECT 1--3, ", ""},
		{"postgres", "postgres", "", "SELECT E'it\\'s {{escaped}}', U&'\\0061{{unicode}}', $$ {{untagged}} $$, $tag$ {{tagged}} $tag$, $fóó$ {{tagged}} $fóó$, \"{{identifier}}\", col$1, /* /* {{inner}} */ {{outer}} */ -- {{skip}}\r ", " -- {{tail}}"},
		{"postgres_standard_string", "postgres", "", "SELECT 'ends with \\', ", ""},
		{"postgres_question_operator", "postgres", "", "SELECT '{}'::jsonb ? 'a', ", ""},
	} {
		t.Run(test.name, func(t *testing.T) {
			statement := test.prefix + "{{actual}}" + test.suffix
			marker := "?"
			if test.engine == "postgres" {
				marker = "$1"
			}
			sql, _, names, err := bindQueryParameters(test.engine, test.mode, statement, nil)
			if err != nil || sql != test.prefix+marker+test.suffix || !reflect.DeepEqual(names, []string{"actual"}) {
				t.Fatalf("bind = %q, %#v, %v", sql, names, err)
			}
		})
	}
}

func TestQueryParameterLegacyQueryPassesThrough(t *testing.T) {
	for _, test := range []struct {
		engine, sql string
	}{
		{"postgres", "SELECT $1, '{{bad name}}', $$ literal {{ $$"},
		{"mysql", "SELECT @var, ? /* {{ignored}} */"},
		{"sqlite", "SELECT ?, $value::array({{index}}), '{{ignored}}', :old -- {{opaque}}"},
		{"postgres", "SELECT 1; SELECT 2;"},
		{"sqlite", "PRAGMA table_info('x')"},
	} {
		sql, args, names, err := bindQueryParameters(test.engine, "", test.sql, nil)
		if err != nil || sql != test.sql || args != nil || names != nil {
			t.Errorf("bind = %q, %#v, %#v, %v", sql, args, names, err)
		}
	}
}

func TestQueryParameterRejectsMalformedOrMixedPlaceholders(t *testing.T) {
	for _, test := range []struct {
		engine, statement, message string
	}{
		{"postgres", "SELECT {{a}}, $1", "Use only"},
		{"sqlite", "SELECT {{a}}, ?", "Use only"},
		{"sqlite", "SELECT ?12, {{a}}", "Use only"},
		{"sqlite", "SELECT {{a}}, :item", "Use only"},
		{"sqlite", "SELECT {{a}}, @item", "Use only"},
		{"sqlite", "SELECT {{a}}, $::item", "Use only"},
		{"sqlite", "SELECT {{a}}, #item", "Use only"},
		{"mysql", "SELECT {{a}}, ?", "Use only"},
		{"mysql", "SELECT {{a}}, {{}}", "ASCII"},
		{"sqlite", "SELECT {{1a}}", "ASCII"},
		{"sqlite", "SELECT {{täg}}", "ASCII"},
		{"postgres", "SELECT {{a-b}}", "ASCII"},
		{"postgres", "SELECT {{a", "ASCII"},
		{"postgres", "SELECT '{{a}}", "Close"},
		{"sqlite", "SELECT 1 /* {{a}}", "Close"},
		{"postgres", "SELECT $q$ {{a}}", "Close"},
		{"sqlite", "SELECT [{{a}}", "Close"},
		{"sqlite", "SELECT {{a}}12", "adjacent"},
		{"postgres", "SELECT col{{a}}", "adjacent"},
		{"postgres", "SELECT {{" + strings.Repeat("a", maxQueryParameterNameBytes+1) + "}}", "ASCII"},
	} {
		_, _, _, err := bindQueryParameters(test.engine, "", test.statement, nil)
		if err == nil || !strings.Contains(err.Error(), test.message) {
			t.Errorf("%s %q returned %v, want %q", test.engine, test.statement, err, test.message)
		}
	}
}

func TestQueryParameterValueValidation(t *testing.T) {
	for _, test := range []struct {
		name, statement, message string
		values                   map[string]queryParameter
	}{
		{"missing", "SELECT {{a}}", "Provide", map[string]queryParameter{}},
		{"extra", "SELECT {{a}}", "Remove", map[string]queryParameter{"a": {Kind: "text"}, "b": {Kind: "text"}}},
		{"unexpected", "SELECT 1", "no SQL parameters", map[string]queryParameter{"a": {Kind: "text"}}},
	} {
		t.Run(test.name, func(t *testing.T) {
			_, _, _, err := bindQueryParameters("sqlite", "", test.statement, test.values)
			if err == nil || !strings.Contains(err.Error(), test.message) {
				t.Fatalf("got %v, want %q", err, test.message)
			}
		})
	}
	for _, test := range []struct {
		kind, input string
	}{
		{"invalid-kind", "secret-invalid-type"},
		{"null", "secret-for-null"},
		{"text", "secret\x00null"},
		{"text", "\xffsecret"},
		{"text", strings.Repeat("é", maxQueryParameterValueBytes/2+1)},
		{"integer", "9223372036854775808"},
		{"integer", " 13 "},
		{"integer", "1_100"},
		{"real", "0x1p2"},
		{"real", "NaN"},
		{"real", "1e500"},
		{"real", "1_100.2"},
		{"boolean", "True"},
		{"boolean", "1"},
	} {
		value := queryParameter{Kind: test.kind, Text: test.input}
		_, _, _, err := bindQueryParameters("postgres", "", "SELECT {{amount}}", map[string]queryParameter{"amount": value})
		if err == nil || !strings.Contains(err.Error(), "amount") {
			t.Fatalf("%s %q: expected validation error referencing name; got %v", test.kind, test.input, err)
		}
		if strings.Contains(test.input, "secret") && strings.Contains(err.Error(), "secret") {
			t.Errorf("error disclosed input: %v", err)
		}
	}

	sql, args, _, err := bindQueryParameters("sqlite", "", "SELECT {{blank}}, {{zero}}, {{flag}}", map[string]queryParameter{
		"blank": {Kind: "text"},
		"zero":  {Kind: "integer", Text: "+0"},
		"flag":  {Kind: "boolean", Text: "false"},
	})
	if err != nil || sql != "SELECT ?, ?, ?" || !reflect.DeepEqual(args, []any{"", int64(0), false}) {
		t.Fatalf("bind = %q, %#v, %v", sql, args, err)
	}
}

func TestQueryParameterLimits(t *testing.T) {
	maxName := strings.Repeat("a", maxQueryParameterNameBytes)
	maxValue := strings.Repeat("é", maxQueryParameterValueBytes/2)
	statement := "SELECT " + strings.TrimSuffix(strings.Repeat("{{"+maxName+"}}, ", maxQueryParameterOccurrences), ", ")
	values := map[string]queryParameter{maxName: {Kind: "text", Text: maxValue}}
	if _, args, names, err := bindQueryParameters("sqlite", "", statement, values); err != nil ||
		len(args) != maxQueryParameterOccurrences || !reflect.DeepEqual(names, []string{maxName}) {
		t.Fatalf("exact occurrence/name/value limit failed: %d args, %#v, %v", len(args), names, err)
	}
	if _, _, _, err := bindQueryParameters("sqlite", "", statement+", {{extra}}", nil); err == nil {
		t.Fatal("occurrence overflow was accepted")
	}
	var placeholders []string
	for index := 0; index < maxQueryParameterNames+1; index++ {
		placeholders = append(placeholders, fmt.Sprintf("{{name%d}}", index))
	}
	if _, _, names, err := bindQueryParameters("postgres", "", "SELECT "+strings.Join(placeholders[:maxQueryParameterNames], ", "), nil); err != nil ||
		len(names) != maxQueryParameterNames {
		t.Fatalf("exact name count failed: %#v, %v", names, err)
	}
	if _, _, _, err := bindQueryParameters("postgres", "", "SELECT "+strings.Join(placeholders, ", "), nil); err == nil {
		t.Fatal("distinct name overflow was accepted")
	}
	values = make(map[string]queryParameter)
	total := maxQueryParameterTotalBytes / maxQueryParameterValueBytes
	for index := 0; index < total; index++ {
		values[fmt.Sprintf("name%d", index)] = queryParameter{Kind: "text", Text: maxValue}
	}
	if _, _, _, err := bindQueryParameters("mysql", "", "SELECT "+strings.Join(placeholders[:total], ", "), values); err != nil {
		t.Fatalf("exact total bytes failed: %v", err)
	}
	values[fmt.Sprintf("name%d", total)] = queryParameter{Kind: "text", Text: "x"}
	if _, _, _, err := bindQueryParameters("mysql", "", "SELECT "+strings.Join(placeholders[:total+1], ", "), values); err == nil ||
		!strings.Contains(err.Error(), "in total") {
		t.Fatalf("total overflow returned %v", err)
	}
}
