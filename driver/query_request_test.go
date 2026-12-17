package main

import (
	"context"
	"encoding/json"
	"slices"
	"strings"
	"testing"
)

func TestSQLiteQueryAtCursorUsesExactSpanForParameterDiscoveryAndExecution(t *testing.T) {
	db, req := newSQLiteCheckFixture(t, "CREATE TABLE items(id INTEGER PRIMARY KEY, total INTEGER); INSERT INTO items VALUES(1, 11)")
	const target = "SELECT {{requested}} AS chosen;"
	const script = "SELECT '🐚; ignored' AS first;\n-- prior comment with ;\n  " + target + "\nUPDATE items SET total=99;"
	start := strings.Index(script, target)
	span := querySpan{Start: start, End: start + len(target)}
	cursor := strings.Index(script, "requested")
	req.Operation = "query"
	req.SQL = script
	req.SQLCursor = &cursor
	discovery := assertExecute(t, req)
	if discovery.Grid != nil || discovery.QueryElapsedMs != nil || discovery.SQLSpan == nil || *discovery.SQLSpan != span ||
		!slices.Equal(discovery.RequiredParameters, []string{"requested"}) {
		t.Fatalf("unexpected cursor parameter discovery: %+v", discovery)
	}
	req.Parameters = map[string]queryParameter{"requested": {Kind: "text", Text: "🗃️; chosen"}}
	req.SQLSpan = &span
	result := assertExecute(t, req)
	if result.SQLSpan == nil || *result.SQLSpan != span || result.Grid == nil || result.QueryElapsedMs == nil || !slices.Equal(result.Grid.Columns, []string{"chosen"}) ||
		len(result.Grid.Rows) != 1 || !slices.Equal(result.Grid.Rows[0], []value{{Kind: "text", Text: "🗃️; chosen"}}) {
		t.Fatalf("unexpected bound cursor query: %+v", result)
	}
	wire, err := json.Marshal(result)
	if err != nil || !strings.Contains(string(wire), `"sql_span":{"start":`) {
		t.Fatalf("response missed byte span: %s (%v)", wire, err)
	}

	req.SQLSpan = &querySpan{Start: span.Start + 1, End: span.End}
	req.Parameters = map[string]queryParameter{} // A mismatched span must fail before parameter validation.
	if result, err := execute(context.Background(), req); err == nil || result.Grid != nil || result.SQLSpan != nil || !strings.Contains(err.Error(), "cursor changed") {
		t.Fatalf("unexpected stale-span result: %+v (%v)", result, err)
	}
	req.Parameters = nil
	req.SQLSpan = nil
	updateCursor := strings.Index(script, "total=99")
	req.SQLCursor = &updateCursor
	if result, err := execute(context.Background(), req); err == nil || result.Grid != nil || result.SQLSpan != nil || !strings.Contains(err.Error(), "read-only") {
		t.Fatalf("cursor query did not reject UPDATE: %+v (%v)", result, err)
	}
	var total int
	if err := db.QueryRow("SELECT total FROM items WHERE id=1").Scan(&total); err != nil || total != 11 {
		t.Fatalf("cursor-selected SELECT or rejected UPDATE affected the database: %d (%v)", total, err)
	}

	for _, invalid := range []int{-1, len(script) + 1, strings.Index(script, "🐚") + 1, strings.Index(script, "prior comment")} {
		req.SQLCursor = &invalid
		if result, err := execute(context.Background(), req); err == nil || result.Grid != nil || result.SQLSpan != nil {
			t.Fatalf("invalid cursor %d ran a statement: %+v (%v)", invalid, result, err)
		}
	}
}

func TestSQLiteQueryTimingIsOnlyForSuccessfulPreviews(t *testing.T) {
	_, base := newSQLiteCheckFixture(t, "CREATE TABLE numbers(number INTEGER); INSERT INTO numbers VALUES(1)")
	for _, operation := range []string{"query", "explain"} {
		req := base
		req.Operation = operation
		req.SQL = "SELECT number FROM numbers WHERE number < 0"
		result := assertExecute(t, req)
		if result.Grid == nil || result.QueryElapsedMs == nil || *result.QueryElapsedMs < 0 {
			t.Fatalf("%s did not return a timed preview: %+v", operation, result)
		}
		if operation == "query" && len(result.Grid.Rows) != 0 {
			t.Fatalf("fixture expected a successful empty grid: %+v", result.Grid)
		}
		req.SQL = "SELECT {{floor}} + number FROM numbers"
		if discovery := assertExecute(t, req); discovery.Grid != nil || discovery.QueryElapsedMs != nil || !slices.Equal(discovery.RequiredParameters, []string{"floor"}) {
			t.Fatalf("%s timed a parameter discovery: %+v", operation, discovery)
		}
		req.Parameters = map[string]queryParameter{"floor": {Kind: "integer", Text: "10"}}
		if result := assertExecute(t, req); result.Grid == nil || result.QueryElapsedMs == nil || *result.QueryElapsedMs < 0 {
			t.Fatalf("%s did not time a bound query: %+v", operation, result)
		}
		req.Parameters = nil
		req.SQL = "SELECT missing_column FROM numbers"
		if result, err := execute(context.Background(), req); err == nil || result.QueryElapsedMs != nil {
			t.Fatalf("%s timed a failed query: %+v (%v)", operation, result, err)
		}
	}
	for _, operation := range []string{"objects", "export-query-csv", "export-query-jsonl"} {
		req := base
		req.Operation = operation
		req.SQL = "SELECT number FROM numbers"
		req.Transfer.Path = "numbers." + strings.TrimPrefix(operation, "export-query-")
		if result := assertExecute(t, req); result.QueryElapsedMs != nil {
			t.Fatalf("%s reported query timing: %+v", operation, result)
		}
	}
	zero := int64(0)
	wire, err := json.Marshal(response{QueryElapsedMs: &zero})
	if err != nil || string(wire) != `{"query_elapsed_ms":0}` {
		t.Fatalf("zero timing was omitted: %s (%v)", wire, err)
	}
}

func TestQueryCursorFieldsCannotChangeUnrelatedOperations(t *testing.T) {
	ctx := context.Background()
	zero := 0
	req := request{Operation: "explain", SQL: "SELECT 1", SQLCursor: &zero}
	for _, operation := range []string{"explain", "objects", "export-query-csv"} {
		req.Operation = operation
		if result, err := execute(ctx, req); err == nil || result.Grid != nil || !strings.Contains(err.Error(), "only for a query at the cursor") {
			t.Fatalf("%s accepted a query cursor: %+v (%v)", operation, result, err)
		}
	}
	req.Operation = "query"
	req.SQLCursor = nil
	req.SQLSpan = &querySpan{Start: 0, End: 8}
	if result, err := execute(ctx, req); err == nil || result.Grid != nil || !strings.Contains(err.Error(), "only for a query at the cursor") {
		t.Fatalf("stray span accepted without a cursor: %+v (%v)", result, err)
	}
}

func TestPostgresQueryAtCursorRequiresStandardStringsAndSupportsContinuedEscapeStrings(t *testing.T) {
	config := tlsFixture(t, "postgres", "DATAFLECT_DB_TEST_POSTGRES_PORT")
	db, err := connect(config, "query")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	db.SetMaxOpenConns(1)
	ctx := context.Background()
	const prefix = "SELECT $$before; script$$;\n"
	const target = "SELECT E'first'\n'second\\'{{ignored_literal}}' AS literal, {{picked}}::text AS picked;"
	const script = prefix + target + "\nSELECT 'after' AS last;"
	cursor := strings.Index(script, "{{picked}}")
	span := querySpan{Start: len(prefix), End: len(prefix) + len(target)}
	req := request{Operation: "query", Source: config, SQL: script, SQLCursor: &cursor}
	if _, err := db.Exec("SET standard_conforming_strings = off"); err != nil {
		t.Fatal(err)
	}
	if result, err := runQueryRequest(ctx, db, req); err == nil || !strings.Contains(err.Error(), "standard_conforming_strings") || result.SQLSpan != nil {
		t.Fatalf("allowed cursor query with incompatible string mode: %+v (%v)", result, err)
	}
	if result, err := runQueryRequest(ctx, db, request{Operation: "query", Source: config, SQL: "SELECT 1"}); err != nil || result.Grid == nil || result.SQLSpan != nil {
		t.Fatalf("non-cursor query behavior changed: %+v (%v)", result, err)
	}
	if _, err := db.Exec("SET standard_conforming_strings = on"); err != nil {
		t.Fatal(err)
	}
	discovery, err := runQueryRequest(ctx, db, req)
	if err != nil || discovery.SQLSpan == nil || *discovery.SQLSpan != span || !slices.Equal(discovery.RequiredParameters, []string{"picked"}) {
		t.Fatalf("continued escape string disturbed parameter discovery: %+v (%v)", discovery, err)
	}
	req.SQLSpan = &span
	req.Parameters = map[string]queryParameter{"picked": {Kind: "text", Text: "ready"}}
	result, err := runQueryRequest(ctx, db, req)
	if err != nil || result.Grid == nil || len(result.Grid.Rows) != 1 || !slices.Equal(result.Grid.Rows[0], []value{
		{Kind: "text", Text: "firstsecond'{{ignored_literal}}"}, {Kind: "text", Text: "ready"},
	}) || result.SQLSpan == nil || *result.SQLSpan != span {
		t.Fatalf("unexpected continued escape string query result: %+v (%v)", result, err)
	}
}
