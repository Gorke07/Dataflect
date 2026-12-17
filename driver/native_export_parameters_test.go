package main

import (
	"bytes"
	"encoding/csv"
	"encoding/json"
	"reflect"
	"strings"
	"testing"
)

func TestNativeExportParameterWireRequiresOneExactMap(t *testing.T) {
	const base = `{"operation":"native-export-csv","source":{"engine":"postgres","read_only":true},`
	const query = `"sql":"SELECT {{arg}}"`
	const bindings = `"parameters":{"arg":{"kind":"text","text":"literal"}}`
	req, err := decodeNativeExportRequest(strings.NewReader(base+query+","+bindings+"}"), nativeExportCSV, false)
	if err != nil || !reflect.DeepEqual(req.Parameters, map[string]queryParameter{"arg": {Kind: "text", Text: "literal"}}) {
		t.Fatalf("can't load valid native parameters: %v", err)
	}

	for _, wrong := range []string{
		base + query + `,"parameters":null}`,
		base + query + `,"parameters":{}}`,
		base + query + `,"parameters":{"1wrong":{"kind":"null"}}}`,
		base + query + `,"parameters":{"arg":null}}`,
		base + query + `,"parameters":{"arg":{"kind":"text","text":null}}}`,
		base + query + `,"parameters":{"arg":{"kind":"null","kind":"text"}}}`,
		base + query + `,"parameters":{"arg":{"kind":"null"},"arg":{"kind":"text"}}}`,
		base + query + "," + bindings + "," + bindings + "}",
		base + `"object":{"schema":"public","name":"items","kind":"table"},` + bindings + "}",
	} {
		var stdout bytes.Buffer
		if code := runDriver([]string{nativeProtocolFlag, nativeExportCSV}, strings.NewReader(wrong), &stdout); code == 0 || stdout.String() != nativeProtocolBanner {
			t.Fatalf("invalid parameter request emitted a stream: exit=%d, %d bytes", code, stdout.Len())
		}
	}
}

func TestLivePostgresRecoveryBoundNativeExport(t *testing.T) {
	assertLiveBoundNativeExport(t, recoveryFixtureSource(t, "SOURCE", true))
}

func TestLiveMySQLRecoveryBoundNativeExport(t *testing.T) {
	assertLiveBoundNativeExport(t, mysqlRecoveryFixture(t, "SOURCE"))
}

func assertLiveBoundNativeExport(t *testing.T, login source) {
	t.Helper()
	value := "O'Reilly 🌊; SELECT 98;"
	sql := "SELECT {{text}} AS payload, {{empty}} AS empty_text, {{nil}} AS null_field, {{minimum}} AS signed_minimum, " +
		"{{rate}} AS ratio, CASE WHEN {{take}} THEN 'yes' ELSE 'no' END AS flag_value, {{text}} AS repeated, '{{not_a_parameter}}' AS literal"
	bindings := map[string]queryParameter{
		"text":    {Kind: "text", Text: value},
		"empty":   {Kind: "text"},
		"nil":     {Kind: "null"},
		"minimum": {Kind: "integer", Text: "-9223372036854775808"},
		"rate":    {Kind: "real", Text: "0.125"},
		"take":    {Kind: "boolean", Text: "true"},
	}
	run := func(operation string, sql string, values map[string]queryParameter) ([]byte, int) {
		t.Helper()
		body, err := json.Marshal(nativeExportRequest{Operation: operation, Source: login, SQL: &sql, Parameters: values})
		if err != nil {
			t.Fatal("fixture could not encode export request")
		}
		var stdout bytes.Buffer
		status := runDriver([]string{nativeProtocolFlag, operation}, bytes.NewReader(body), &stdout)
		wire, header := bytes.CutPrefix(stdout.Bytes(), []byte(nativeProtocolBanner))
		if !header {
			t.Fatal("native export did not complete protocol negotiation")
		}
		return wire, status
	}
	for _, operation := range []string{nativeExportCSV, nativeExportJSONL} {
		wire, status := run(operation, sql, bindings)
		payload, count, err := readNativeTestFrames(wire, nil)
		if status != 0 || err != nil || count != 1 {
			t.Fatalf("bound %s did not return one complete row: exit=%d count=%d err=%v", operation, status, count, err)
		}
		if operation == nativeExportCSV {
			got, err := csv.NewReader(bytes.NewReader(payload)).ReadAll()
			want := [][]string{
				{"payload", "empty_text", "null_field", "signed_minimum", "ratio", "flag_value", "repeated", "literal"},
				{value, csvEmpty, csvNull, "-9223372036854775808", "0.125", "yes", value, "{{not_a_parameter}}"},
			}
			if err != nil || !reflect.DeepEqual(got, want) {
				t.Fatalf("wrong bound CSV rows %q, err=%v", got, err)
			}
		} else {
			var row map[string]json.RawMessage
			text, _ := json.Marshal(value)
			if err := json.Unmarshal(payload, &row); err != nil || len(row) != 8 ||
				string(row["payload"]) != string(text) || string(row["repeated"]) != string(text) ||
				string(row["empty_text"]) != `""` || string(row["null_field"]) != "null" ||
				string(row["signed_minimum"]) != "-9223372036854775808" || string(row["ratio"]) != "0.125" ||
				string(row["flag_value"]) != `"yes"` || string(row["literal"]) != `"{{not_a_parameter}}"` {
				t.Fatalf("wrong typed bound JSONL row: %s (%v)", payload, err)
			}
		}
		invalidType := map[string]queryParameter{"x": {Kind: "integer", Text: "9223372036854775808"}}
		exact := map[string]queryParameter{"x": {Kind: "text", Text: "123"}}
		for _, rejected := range []struct {
			sql    string
			values map[string]queryParameter
		}{
			{sql, nil},
			{sql, exact},
			{"SELECT {{x}}", invalidType},
			{"SELECT {{x}}; SELECT 2;", exact},
			{"UPDATE accounts SET code={{x}}", exact},
		} {
			stream, status := run(operation, rejected.sql, rejected.values)
			if status == 0 || len(stream) != 0 {
				t.Fatalf("rejected bound %s emitted a stream: status=%d bytes=%d", operation, status, len(stream))
			}
		}
	}
}
