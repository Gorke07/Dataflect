package main

import (
	"bytes"
	"encoding/json"
	"slices"
	"strings"
	"testing"
)

func TestNativeSQLiteTypedParameters(t *testing.T) {
	_, fixture := newSQLiteCheckFixture(t, "CREATE TABLE items(id INTEGER PRIMARY KEY); INSERT INTO items VALUES(1)")
	assertNativeTypedParameters(t, fixture.Source)
}

func TestLivePostgresRecoveryTypedParameters(t *testing.T) {
	assertNativeTypedParameters(t, recoveryFixtureSource(t, "SOURCE", true))
}

func TestLiveMySQLRecoveryTypedParameters(t *testing.T) {
	assertNativeTypedParameters(t, mysqlRecoveryFixture(t, "SOURCE"))
}

func assertNativeTypedParameters(t *testing.T, login source) {
	t.Helper()
	type queryRequest struct {
		Operation string                    `json:"operation"`
		Source    source                    `json:"source"`
		SQL       string                    `json:"sql"`
		Cursor    *int                      `json:"sql_cursor,omitempty"`
		Span      *querySpan                `json:"sql_span,omitempty"`
		Values    map[string]queryParameter `json:"parameters,omitempty"`
	}
	run := func(input queryRequest) response {
		t.Helper()
		body, err := json.Marshal(input)
		if err != nil {
			t.Fatal("fixture could not encode SQL request")
		}
		var output bytes.Buffer
		if runDriver([]string{nativeProtocolFlag, input.Operation}, bytes.NewReader(body), &output) != 0 ||
			!bytes.HasPrefix(output.Bytes(), []byte(nativeProtocolBanner)) {
			t.Fatal("native query did not complete handshake")
		}
		var result response
		if json.Unmarshal(bytes.TrimPrefix(output.Bytes(), []byte(nativeProtocolBanner)), &result) != nil {
			t.Fatal("native query response is not valid JSON")
		}
		return result
	}
	const prefix = "SELECT '🧭; {{ignored}}' AS elsewhere;\r\n-- {{comment}}\r\n  "
	const statement = "SELECT {{message}} AS parameter_text, {{minimum}} AS minimum_value, {{fraction}} AS fraction_value, " +
		"CASE WHEN {{flag}} THEN 'yes' ELSE 'no' END AS flag_value, {{nothing}} AS null_value, 'text {{quoted}}' AS quoted_value, {{message}} AS repeated_value;"
	const suffix = "\r\nSELECT {{later}} AS irrelevant;"
	cursor := len(prefix) + strings.Index(statement, "{{message}}")
	span := querySpan{Start: len(prefix), End: len(prefix) + len(statement)}
	request := queryRequest{Operation: "query", Source: login, SQL: prefix + statement + suffix, Cursor: &cursor}
	discovered := run(request)
	wantNames := []string{"message", "minimum", "fraction", "flag", "nothing"}
	if discovered.Grid != nil || discovered.NativeReadIssue != nil || discovered.Error != "" ||
		discovered.QueryElapsedMs != nil || discovered.SQLSpan == nil || *discovered.SQLSpan != span ||
		!slices.Equal(discovered.RequiredParameters, wantNames) {
		t.Fatalf("cursor discovery did not return precisely the selected statement's five names and byte span: %+v", discovered)
	}

	const text = "İstanbul 🌊\n'); SELECT 999; --"
	request.Values = map[string]queryParameter{
		"message":  {Kind: "text", Text: text},
		"minimum":  {Kind: "integer", Text: "-9223372036854775808"},
		"fraction": {Kind: "real", Text: "0.125"},
		"flag":     {Kind: "boolean", Text: "true"},
		"nothing":  {Kind: "null"},
	}
	request.Span = discovered.SQLSpan
	bound := run(request)
	if bound.Grid == nil || bound.NativeReadIssue != nil || bound.Error != "" || bound.QueryElapsedMs == nil ||
		bound.SQLSpan == nil || *bound.SQLSpan != span || len(bound.RequiredParameters) != 0 ||
		len(bound.Grid.Rows) != 1 || len(bound.Grid.Rows[0]) != 7 {
		t.Fatalf("bound cursor retry did not return a single timed grid at the reviewed span: %+v", bound)
	}
	wantCells := []value{
		{Kind: "text", Text: text},
		{Kind: "text", Text: "-9223372036854775808"},
		{Kind: "text", Text: "0.125"},
		{Kind: "text", Text: "yes"},
		{Kind: "null"},
		{Kind: "text", Text: "text {{quoted}}"},
		{Kind: "text", Text: text},
	}
	if !slices.Equal(bound.Grid.Rows[0], wantCells) {
		t.Fatalf("bound parameter values were altered on %s: %v", login.Engine, bound.Grid.Rows[0])
	}
	incorrect := querySpan{Start: span.Start + 1, End: span.End}
	request.Span = &incorrect
	if stale := run(request); stale.Grid != nil || stale.SQLSpan != nil || stale.NativeReadIssue == nil && stale.Error == "" {
		t.Fatal("stale cursor span executed a statement")
	}

	request = queryRequest{Operation: "explain", Source: login, SQL: "SELECT 1 WHERE {{provided}} IS NULL"}
	// PostgreSQL requires a target type for a bare SQL NULL in IS NULL.
	if login.Engine == "postgres" {
		request.SQL = "SELECT 1 WHERE CAST({{provided}} AS text) IS NULL"
	}
	if receipt := run(request); receipt.Grid != nil || receipt.QueryElapsedMs != nil || receipt.SQLSpan != nil ||
		!slices.Equal(receipt.RequiredParameters, []string{"provided"}) {
		t.Fatalf("explain did not discover its argument without running a plan: %+v", receipt)
	}
	request.Values = map[string]queryParameter{"provided": {Kind: "null"}}
	if receipt := run(request); receipt.Grid == nil || receipt.QueryElapsedMs == nil || receipt.SQLSpan != nil || len(receipt.RequiredParameters) != 0 {
		t.Fatalf("explain did not produce a plan using typed NULL: %+v", receipt)
	}
}
