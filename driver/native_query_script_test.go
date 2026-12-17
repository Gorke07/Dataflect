package main

import (
	"bytes"
	"context"
	"encoding/json"
	"fmt"
	"io"
	"slices"
	"strings"
	"testing"
	"time"
)

func TestNativeQueryScriptExactSpans(t *testing.T) {
	tests := []struct {
		engine string
		mode   string
		first  string
		second string
	}{
		{"postgres", "", "SELECT /* nested /* ; */ comment */ $tag$🙂; $1$tag$;", "SELECT E'\\'; {{literal}}'"},
		{"mysql", "ANSI_QUOTES,NO_BACKSLASH_ESCAPES", "SELECT '🙂; ?' AS \"exact; alias\";", "SELECT 'literal \\', '{{name}}'"},
	}
	for _, tt := range tests {
		t.Run(tt.engine, func(t *testing.T) {
			prefix, separator, suffix := "-- before\r\n", "\r\n/* next */ ", " /* after */\r\n"
			sql := prefix + tt.first + separator + tt.second + suffix
			secondAt := len(prefix) + len(tt.first) + len(separator)
			expected := []querySpan{{len(prefix), len(prefix) + len(tt.first)}, {secondAt, secondAt + len(tt.second)}}
			got, err := scanQuerySpans(tt.engine, tt.mode, sql, -1, nativeQueryScriptLimit)
			if err != nil || len(got) != 2 || got[0] != expected[0] || got[1] != expected[1] {
				t.Fatalf("unexpected spans: %v, %v", got, err)
			}
			for _, span := range got {
				sites, err := scanQueryParameterSites(tt.engine, tt.mode, sql[span.Start:span.End], true)
				if err != nil || len(sites) != 0 {
					t.Fatalf("literal mistaken for a parameter: %v, %v", sites, err)
				}
			}
			emojiByte := strings.Index(sql, "🙂") + 1
			if validQueryScriptSpans(sql, []querySpan{{emojiByte, got[0].End}}) {
				t.Fatal("accepted a span splitting a UTF-8 character")
			}
		})
	}
	for _, script := range []string{
		"SELECT 1; /*! SET SQL_MODE='' */ SELECT 2;",
		"SELECT 1; /*M! SET SQL_MODE='' */ SELECT 2;",
		"SELECT 1;\nDELIMITER //\nSELECT 2//",
		"SELECT 1; SELECT ( 2;",
		strings.Repeat("SELECT 1;", nativeQueryScriptLimit+1),
	} {
		if spans, err := scanQuerySpans("mysql", "", script, -1, nativeQueryScriptLimit); err == nil {
			t.Fatalf("unsafe or malformed script parsed: %q (%v)", script, spans)
		}
	}
}

func TestNativeQueryScriptRejectsMalformedWire(t *testing.T) {
	const operation = nativeQueryScriptOperation
	for _, tc := range []struct {
		args []string
		body string
	}{
		{[]string{operation}, `{"operation":"native-query-script","source":{"engine":"postgres","read_only":true},"sql":"SELECT 1","sql_script":[{"start":0,"end":8}]}`},
		{[]string{nativeProtocolFlag, operation}, `{"operation":"native-query-script","source":{"engine":"mysql","read_only":false},"sql":"SELECT 1","sql_script":[{"start":0,"end":8}]}`},
		{[]string{nativeProtocolFlag, operation}, `{"operation":"native-query-script","source":{"engine":"postgres","read_only":true},"sql":"SELECT 1","sql_script":[{"start":0,"end":12}]}`},
		{[]string{nativeProtocolFlag, operation}, `{"operation":"native-query-script","source":{"engine":"postgres","read_only":true},"sql":"SELECT 1","sql_script":[{"start":0,"end":8}]} {}`},
		{[]string{nativeProtocolFlag, operation}, `{"operation":"native-query-script","source":{"engine":"postgres","read_only":true,"read_only":true},"sql":"SELECT 1","sql_script":[{"start":0,"end":8}]}`},
		{[]string{nativeProtocolFlag, operation}, `{"operation":"native-query-script","source":{"engine":"postgres","read_only":true},"sql":"SELECT 1","sql_script":[{"start":0,"start":0,"end":8}]}`},
		{[]string{nativeProtocolFlag, operation}, `{"operation":"native-query-script","source":{"engine":"postgres","read_only":true},"sql":"SELECT 1","sql_script":[{"end":8}]}`},
		{[]string{nativeProtocolFlag, operation}, `{"operation":"native-query-script","source":{"engine":"postgres","read_only":true},"sql":"SELECT 1","sql_script":[{"start":0,"end":8}],"changes":[]}`},
	} {
		var output bytes.Buffer
		if status := runDriver(tc.args, strings.NewReader(tc.body), &output); status != 0 {
			t.Fatalf("expected typed refusal, exit %d", status)
		}
		var result response
		if err := json.Unmarshal(bytes.TrimPrefix(output.Bytes(), []byte(nativeProtocolBanner)), &result); err != nil {
			t.Fatal(err)
		}
		requireNativeScriptIssue(t, result, "invalid_request", 0)
	}
	for _, rawParameters := range []string{
		`null`, `[]`, `{}`, `{"x":null}`, `{"9x":{"kind":"text"}}`,
		`{"x":{"kind":"text"},"x":{"kind":"null"}}`,
		`{"x":{"kind":"text","kind":"null"}}`,
		`{"x":{"kind":"text","text":null}}`,
		`{"x":{"kind":"text","extra":true}}`,
	} {
		body := `{"operation":"native-query-script","source":{"engine":"postgres","read_only":true},` +
			`"sql":"SELECT {{x}}","sql_script":[{"start":0,"end":12}],"parameters":` + rawParameters + `}`
		var output bytes.Buffer
		if runDriver([]string{nativeProtocolFlag, operation}, strings.NewReader(body), &output) != 0 {
			t.Fatal("expected a typed refusal")
		}
		var result response
		if err := json.Unmarshal(bytes.TrimPrefix(output.Bytes(), []byte(nativeProtocolBanner)), &result); err != nil {
			t.Fatal(err)
		}
		requireNativeScriptIssue(t, result, "invalid_request", 0)
	}
}

func TestNativeQueryScriptParameterBudgets(t *testing.T) {
	check := func(script string) *nativeQueryScriptIssue {
		t.Helper()
		spans, err := scanQuerySpans("postgres", "on", script, -1, nativeQueryScriptLimit)
		if err != nil {
			t.Fatal(err)
		}
		_, _, issue := validateNativeScriptStatements("postgres", "on", script, spans)
		return issue
	}
	part := "SELECT " + strings.Repeat("{{x}},", maxQueryParameterOccurrences/2-1) + "{{x}};"
	if issue := check(part + part); issue != nil {
		t.Fatalf("global occurrence limit should be inclusive: %+v", issue)
	}
	if issue := check(part + part + "SELECT {{x}}"); issue == nil || issue.Code != "invalid_parameters" || issue.Statement != 0 {
		t.Fatalf("global occurrence overflow should be rejected: %+v", issue)
	}
	if issue := check("SELECT " + strings.Repeat("{{x}},", maxQueryParameterOccurrences) + "{{x}}"); issue == nil ||
		issue.Code != "invalid_parameters" || issue.Statement != 0 {
		t.Fatalf("single-statement occurrence overflow should be rejected globally: %+v", issue)
	}
	names := make([]string, maxQueryParameterNames+1)
	markers := make([]string, len(names))
	values := make(map[string]queryParameter)
	for index := range names {
		names[index] = fmt.Sprintf("x%d", index)
		markers[index] = "{{" + names[index] + "}}"
	}
	const split = 12
	if issue := check("SELECT " + strings.Join(markers[:split], ",") + "; SELECT " + strings.Join(markers[split:], ",")); issue == nil ||
		issue.Code != "invalid_parameters" || issue.Statement != 0 {
		t.Fatalf("global distinct-name overflow should be rejected: %+v", issue)
	}
	for _, name := range names[:split] {
		values[name] = queryParameter{Kind: "text", Text: strings.Repeat("a", maxQueryParameterValueBytes)}
	}
	if _, valid := parseNativeScriptParameters(names[:split], values); !valid {
		t.Fatal("valid values at the total byte limit were rejected")
	}
	values[names[split]] = queryParameter{Kind: "text", Text: "a"}
	if _, valid := parseNativeScriptParameters(names[:split+1], values); valid {
		t.Fatal("accepted values exceeding the total byte limit")
	}
}

func TestLivePostgresRecoveryQueryScript(t *testing.T) {
	runLiveNativeScriptTests(t, recoveryFixtureSource(t, "SOURCE", true), "SELECT pg_sleep(4);", "$1", "pg_backend_pid", true)
}

func TestLiveMySQLRecoveryQueryScript(t *testing.T) {
	// Oracle MySQL returns a normal status value if a standalone SLEEP
	// is interrupted. In a row predicate it returns a statement error.
	runLiveNativeScriptTests(t, mysqlRecoveryFixture(t, "SOURCE"), "SELECT 1 FROM accounts WHERE SLEEP(4);", "?", "CONNECTION_ID", false)
}

func runLiveNativeScriptTests(t *testing.T, login source, slow, nativeParameter, sessionFunction string, postgres bool) {
	t.Helper()
	runContext := func(ctx context.Context, statements ...string) response {
		t.Helper()
		var script strings.Builder
		var spans []querySpan
		for _, statement := range statements {
			script.WriteString("/* boundary */\r\n")
			start := script.Len()
			script.WriteString(statement)
			spans = append(spans, querySpan{Start: start, End: script.Len()})
			script.WriteString("\r\n")
		}
		seconds := 1
		return executeNativeQueryScript(ctx, request{
			nativeInvocation: true, Source: login, SQL: script.String(), SQLScript: spans, QueryTimeoutSeconds: &seconds,
		})
	}
	run := func(statements ...string) response { return runContext(context.Background(), statements...) }
	wireScript := "SELECT 7; SELECT 8"
	wireRequest, err := json.Marshal(struct {
		Operation string      `json:"operation"`
		Source    source      `json:"source"`
		SQL       string      `json:"sql"`
		Spans     []querySpan `json:"sql_script"`
	}{nativeQueryScriptOperation, login, wireScript, []querySpan{{0, 9}, {10, len(wireScript)}}})
	if err != nil {
		t.Fatal("could not encode native script fixture")
	}
	var stdout bytes.Buffer
	if runDriver([]string{nativeProtocolFlag, nativeQueryScriptOperation}, bytes.NewReader(wireRequest), &stdout) != 0 {
		t.Fatal("could not run native script")
	}
	var receipt response
	if json.Unmarshal(bytes.TrimPrefix(stdout.Bytes(), []byte(nativeProtocolBanner)), &receipt) != nil ||
		len(receipt.QueryScript) != 2 || receipt.QueryScriptIssue != nil {
		t.Fatalf("native CLI did not produce the two grids: %#v", receipt.QueryScriptIssue)
	}
	result := run("SELECT '🙂; value' AS first;", "SELECT NULL AS second")
	if result.QueryScriptIssue != nil || len(result.QueryScript) != 2 {
		t.Fatalf("script failed: %#v", result.QueryScriptIssue)
	}
	for i, expected := range []value{{Kind: "text", Text: "🙂; value"}, {Kind: "null"}} {
		res := result.QueryScript[i]
		if len(res.Grid.Rows) != 1 || len(res.Grid.Rows[0]) != 1 || res.Grid.Rows[0][0] != expected ||
			res.Span.Start >= res.Span.End || res.ElapsedMS < 0 {
			t.Fatalf("unexpected result %d: %#v", i+1, res)
		}
	}
	sessionSQL := "SELECT " + sessionFunction + "()"
	same := run(sessionSQL+";", sessionSQL)
	if same.QueryScriptIssue != nil || len(same.QueryScript) != 2 ||
		same.QueryScript[0].Grid.Rows[0][0] != same.QueryScript[1].Grid.Rows[0][0] {
		t.Fatal("statements did not share a server session")
	}
	if postgres {
		modes := run("SELECT current_setting('transaction_read_only'), current_setting('transaction_isolation')")
		if modes.QueryScriptIssue != nil || len(modes.QueryScript) != 1 ||
			modes.QueryScript[0].Grid.Rows[0][0].Text != "on" ||
			modes.QueryScript[0].Grid.Rows[0][1].Text != "repeatable read" {
			t.Fatal("wrong PostgreSQL transaction mode")
		}
	}
	// The submitted boundaries must describe the entire parsed script.
	mismatch := executeNativeQueryScript(context.Background(), request{
		nativeInvocation: true, Source: login, SQL: "SELECT 1; SELECT 2", SQLScript: []querySpan{{0, 9}},
	})
	requireNativeScriptIssue(t, mismatch, "invalid_script", 0)
	// The first statement would exceed the shared budget if it ran while a
	// later statement was pending validation. Its timeout must not win.
	requireNativeScriptIssue(t, run(slow, "DELETE FROM missing_table"), "unsupported_statement", 2)
	requireNativeScriptIssue(t, run(slow, "SELECT "+nativeParameter), "unsupported_statement", 2)
	mustDiscoverNativeScript(t, run(slow, "SELECT {{parameter}}"), []string{"parameter"})
	requireNativeScriptIssue(t, run(slow, "SELECT {{parameter}}, "+nativeParameter), "unsupported_statement", 2)
	requireNativeScriptIssue(t, run("SELECT {{parameter}};", "DELETE FROM missing_table"), "unsupported_statement", 2)
	requireNativeScriptIssue(t, run(slow, "SELECT 1 FROM"), "syntax_error", 2)
	requireNativeScriptIssue(t, run("SELECT 1;", slow), "timeout", 2)
	working, cancelWork := context.WithCancel(context.Background())
	defer cancelWork()
	interrupt := time.AfterFunc(250*time.Millisecond, cancelWork)
	defer interrupt.Stop()
	requireNativeScriptIssue(t, runContext(working, "SELECT 1;", slow), "cancelled", 2)
	started := time.Now()
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	requireNativeScriptIssue(t, executeNativeQueryScript(ctx, request{
		nativeInvocation: true, Source: login, SQL: "SELECT 1", SQLScript: []querySpan{{0, 8}},
	}), "cancelled", 0)
	if time.Since(started) > time.Second {
		t.Fatal("cancelled script did not return promptly")
	}
	testNativeScriptTypedWire(t, login, slow)
	t.Run("start signal", func(t *testing.T) { testNativeScriptStartSignal(t, login) })
}

func testNativeScriptStartSignal(t *testing.T, login source) {
	t.Helper()
	var stderr bytes.Buffer
	progress := io.Writer(&stderr)
	run := func(script string, parameters map[string]queryParameter) (response, string) {
		t.Helper()
		spans, err := scanQuerySpans(login.Engine, "on", script, -1, nativeQueryScriptLimit)
		if err != nil {
			t.Fatal(err)
		}
		body := map[string]any{
			"operation": nativeQueryScriptOperation, "source": login, "sql": script, "sql_script": spans,
		}
		if parameters != nil {
			body["parameters"] = parameters
		}
		request, err := json.Marshal(body)
		if err != nil {
			t.Fatal(err)
		}
		var stdout bytes.Buffer
		stderr.Reset()
		if runDriverWithStderr([]string{nativeProtocolFlag, nativeQueryScriptOperation}, bytes.NewReader(request), &stdout, progress) != 0 ||
			!bytes.HasPrefix(stdout.Bytes(), []byte(nativeProtocolBanner)) {
			t.Fatal("native query script did not complete handshake")
		}
		var receipt response
		if err := json.Unmarshal(bytes.TrimPrefix(stdout.Bytes(), []byte(nativeProtocolBanner)), &receipt); err != nil {
			t.Fatal(err)
		}
		return receipt, stderr.String()
	}

	t.Setenv("DATAFLECT_SQL_SCRIPT_PROGRESS", "")
	result, marker := run("SELECT 1; SELECT 2", nil)
	if len(result.QueryScript) != 2 || marker != "" {
		t.Fatalf("default query script: %v, start signal %q", result.QueryScriptIssue, marker)
	}

	t.Setenv("DATAFLECT_SQL_SCRIPT_PROGRESS", "1")
	result, marker = run("SELECT 1; SELECT 2", nil)
	if len(result.QueryScript) != 2 || marker != "DATAFLECT_SQL_SCRIPT_STARTED\n" {
		t.Fatalf("accepted query script: %v, start signal %q", result.QueryScriptIssue, marker)
	}

	result, marker = run("SELECT 1; SELECT 1 FROM", nil)
	requireNativeScriptIssue(t, result, "syntax_error", 2)
	if marker != "" {
		t.Fatalf("later prepare failure emitted a start signal: %q", marker)
	}
	result, marker = run("SELECT 1; DELETE FROM accounts", nil)
	requireNativeScriptIssue(t, result, "unsupported_statement", 2)
	if marker != "" {
		t.Fatalf("unsupported script emitted a start signal: %q", marker)
	}
	result, marker = run("SELECT {{value}}; SELECT 2", nil)
	mustDiscoverNativeScript(t, result, []string{"value"})
	if marker != "" {
		t.Fatalf("parameter discovery emitted a start signal: %q", marker)
	}
	result, marker = run("SELECT {{value}}; SELECT 2", map[string]queryParameter{"value": {Kind: "integer", Text: "42"}})
	if len(result.QueryScript) != 2 || marker != "DATAFLECT_SQL_SCRIPT_STARTED\n" {
		t.Fatalf("bound query script: %v, start signal %q", result.QueryScriptIssue, marker)
	}

	unavailable := &unavailableScriptProgress{}
	progress = unavailable
	result, _ = run("SELECT 1; SELECT 2", nil)
	if len(result.QueryScript) != 2 || unavailable.writes != 1 {
		t.Fatalf("script with an unavailable progress stream: %v, attempted writes %d", result.QueryScriptIssue, unavailable.writes)
	}
}

type unavailableScriptProgress struct{ writes int }

func (stream *unavailableScriptProgress) Write([]byte) (int, error) {
	stream.writes++
	return 0, io.ErrClosedPipe
}

func testNativeScriptTypedWire(t *testing.T, login source, slow string) {
	t.Helper()
	first := "SELECT {{message}} AS body, '🙂; {{quoted}}' AS literal, {{message}} AS again;"
	second := "SELECT {{minimum}} AS min_value, {{fraction}} AS amount, CASE WHEN {{flag}} THEN 'yes' ELSE 'no' END AS flag_value, {{nothing}} AS absent, {{message}} AS body;"
	third := "SELECT 17 AS plain"
	script := first + "\r\n/* {{comment}} */ " + second + "\n" + third
	spans, err := scanQuerySpans(login.Engine, "", script, -1, nativeQueryScriptLimit)
	if err != nil {
		t.Fatal(err)
	}
	run := func(sql string, spans []querySpan, values map[string]queryParameter) response {
		t.Helper()
		wire := map[string]any{
			"operation": nativeQueryScriptOperation, "source": login, "sql": sql, "sql_script": spans, "query_timeout_seconds": 1,
		}
		if values != nil {
			wire["parameters"] = values
		}
		body, err := json.Marshal(wire)
		if err != nil {
			t.Fatal("could not encode native typed script fixture")
		}
		var stdout bytes.Buffer
		if runDriver([]string{nativeProtocolFlag, nativeQueryScriptOperation}, bytes.NewReader(body), &stdout) != 0 ||
			!bytes.HasPrefix(stdout.Bytes(), []byte(nativeProtocolBanner)) {
			t.Fatal("native typed script did not complete handshake")
		}
		var result response
		if json.Unmarshal(bytes.TrimPrefix(stdout.Bytes(), []byte(nativeProtocolBanner)), &result) != nil {
			t.Fatal("invalid native typed script receipt")
		}
		return result
	}
	mustDiscoverNativeScript(t, run(script, spans, nil), []string{"message", "minimum", "fraction", "flag", "nothing"})
	const text = "İstanbul 🌊\n'); -- bound text"
	values := map[string]queryParameter{
		"message":  {Kind: "text", Text: text},
		"minimum":  {Kind: "integer", Text: "-9223372036854775808"},
		"fraction": {Kind: "real", Text: "0.125"},
		"flag":     {Kind: "boolean", Text: "true"},
		"nothing":  {Kind: "null"},
	}
	result := run(script, spans, values)
	if result.QueryScriptIssue != nil || len(result.RequiredParameters) != 0 || len(result.QueryScript) != 3 {
		t.Fatalf("unexpected typed script receipt: %v", result.QueryScriptIssue)
	}
	expectedNames := [][]string{{"message"}, {"minimum", "fraction", "flag", "nothing", "message"}, nil}
	expectedRows := [][]value{
		{{Kind: "text", Text: text}, {Kind: "text", Text: "🙂; {{quoted}}"}, {Kind: "text", Text: text}},
		{{Kind: "text", Text: "-9223372036854775808"}, {Kind: "text", Text: "0.125"}, {Kind: "text", Text: "yes"}, {Kind: "null"}, {Kind: "text", Text: text}},
		{{Kind: "text", Text: "17"}},
	}
	for i, row := range result.QueryScript {
		if row.Span != spans[i] || !slices.Equal(row.ParameterNames, expectedNames[i]) ||
			row.Grid == nil || len(row.Grid.Rows) != 1 || !slices.Equal(row.Grid.Rows[0], expectedRows[i]) {
			t.Fatalf("typed result %d or its name scope does not match: %+v", i+1, row)
		}
	}
	delete(values, "nothing")
	requireNativeScriptIssue(t, run(script, spans, values), "invalid_parameters", 0)
	values["extra"] = queryParameter{Kind: "null"}
	requireNativeScriptIssue(t, run(script, spans, values), "invalid_parameters", 0)
	delete(values, "extra")
	values["nothing"] = queryParameter{Kind: "null"}
	values["minimum"] = queryParameter{Kind: "integer", Text: "9223372036854775808"}
	requireNativeScriptIssue(t, run(script, spans, values), "invalid_parameters", 0)

	// A bound first statement must not run while a later rewritten
	// statement is still pending server preparation.
	bad := strings.Replace(slow, "SELECT ", "SELECT {{first}}, ", 1) + "\nSELECT {{value}} FROM"
	badSpans, err := scanQuerySpans(login.Engine, "", bad, -1, nativeQueryScriptLimit)
	if err != nil {
		t.Fatal(err)
	}
	requireNativeScriptIssue(t, run(bad, badSpans, map[string]queryParameter{
		"first": {Kind: "integer", Text: "1"}, "value": {Kind: "integer", Text: "1"},
	}), "syntax_error", 2)
}

func mustDiscoverNativeScript(t *testing.T, found response, names []string) {
	t.Helper()
	if found.QueryScriptIssue != nil || len(found.QueryScript) != 0 || found.Grid != nil || !slices.Equal(found.RequiredParameters, names) {
		t.Fatalf("expected only discovery names %v, got %v and issue %v", names, found.RequiredParameters, found.QueryScriptIssue)
	}
}

func requireNativeScriptIssue(t *testing.T, result response, code string, ordinal int) {
	t.Helper()
	if len(result.QueryScript) != 0 || len(result.RequiredParameters) != 0 || result.QueryScriptIssue == nil ||
		result.QueryScriptIssue.Code != code || result.QueryScriptIssue.Statement != ordinal {
		t.Fatalf("expected only %s at statement %d, got %d result sets and %#v", code, ordinal, len(result.QueryScript), result.QueryScriptIssue)
	}
}
