package main

import (
	"context"
	"encoding/json"
	"slices"
	"strconv"
	"strings"
	"testing"
)

const previewNumbers = "WITH RECURSIVE nums(n) AS (VALUES (1) UNION ALL SELECT n + 1 FROM nums WHERE n < "

func TestSQLiteQueryPreviewUsesRequestedRowLimit(t *testing.T) {
	_, base := newSQLiteCheckFixture(t, "CREATE TABLE fixture(id INTEGER)")
	base.Operation = "query"
	base.SQL = previewNumbers + "1200) SELECT n FROM nums"
	for _, limit := range []int{0, 50, queryLimit, 500, maxQueryPreviewRows} {
		req := base
		want := limit
		if limit == 0 {
			want = queryLimit
		} else {
			req.QueryRowLimit = &limit
		}
		result := assertExecute(t, req)
		if result.Grid == nil || len(result.Grid.Rows) != want || !result.Grid.MoreRows || result.Grid.Rows[want-1][0].Text != strconv.Itoa(want) {
			t.Fatalf("unexpected preview for requested limit %d", limit)
		}
	}
	limit := 50
	base.QueryRowLimit = &limit
	base.SQL = previewNumbers + "50) SELECT n FROM nums"
	if result := assertExecute(t, base); result.Grid == nil || len(result.Grid.Rows) != limit || result.Grid.MoreRows {
		t.Fatal("a result exactly at the row limit should report completion")
	}
}

func TestSQLiteWideQueryPreviewStopsAtEncodedByteBudget(t *testing.T) {
	_, req := newSQLiteCheckFixture(t, "CREATE TABLE fixture(id INTEGER)")
	req.Operation = "query"
	projection := make([]string, columnLimit+1)
	for index := range projection {
		projection[index] = "'" + strings.Repeat("<", 192) + "' AS c" + strconv.Itoa(index)
	}
	req.SQL = previewNumbers + "1200) SELECT " + strings.Join(projection, ", ") + " FROM nums"
	extended := maxQueryPreviewRows
	req.QueryRowLimit = &extended
	result := assertExecute(t, req)
	if result.Grid == nil || !result.Grid.MoreRows || result.Grid.HiddenColumns != 1 ||
		len(result.Grid.Columns) != columnLimit || len(result.Grid.Rows) <= 50 || len(result.Grid.Rows) >= queryLimit {
		t.Fatal("expected exact encoded-byte cap before default row count for escaped wide rows")
	}
	wire, err := json.Marshal(result)
	if err != nil || len(wire) > 3<<20 || len(wire) < (3<<20)-128*1024 {
		t.Fatalf("budgeted escaped preview response has %d bytes (%v)", len(wire), err)
	}
	req.QueryRowLimit = nil
	if ordinary := assertExecute(t, req); ordinary.Grid == nil || len(ordinary.Grid.Rows) != len(result.Grid.Rows) || !ordinary.Grid.MoreRows {
		t.Fatal("expanding the requested row limit must not shrink the visible result")
	}
}

func TestSQLiteQueryRowLimitAppliesToBoundCursorPreview(t *testing.T) {
	_, req := newSQLiteCheckFixture(t, "CREATE TABLE fixture(id INTEGER)")
	req.Operation = "query"
	const head = "SELECT 'different statement';\n"
	const selected = previewNumbers + "{{max}}) SELECT n FROM nums;"
	req.SQL = head + selected + "\nSELECT 0;"
	cursor := len(head) + 4
	limit := 50
	req.SQLCursor = &cursor
	req.QueryRowLimit = &limit
	discovery := assertExecute(t, req)
	if discovery.Grid != nil || discovery.SQLSpan == nil || !slices.Equal(discovery.RequiredParameters, []string{"max"}) {
		t.Fatal("row limit interfered with cursor parameter discovery")
	}
	req.SQLSpan = discovery.SQLSpan
	req.Parameters = map[string]queryParameter{"max": {Kind: "integer", Text: "150"}}
	result := assertExecute(t, req)
	if result.Grid == nil || len(result.Grid.Rows) != limit || !result.Grid.MoreRows || result.SQLSpan == nil || *result.SQLSpan != *discovery.SQLSpan {
		t.Fatal("bound cursor query did not retain its row limit or span")
	}
}

func TestQueryPreviewRejectsInvalidAndNonQueryRowLimits(t *testing.T) {
	ctx := context.Background()
	for _, limit := range []int{-1, 0, 51, 201, 501, 1001} {
		result, err := execute(ctx, request{Operation: "query", QueryRowLimit: &limit})
		if err == nil || !strings.Contains(err.Error(), "Choose a query preview limit") || result.Grid != nil {
			t.Fatalf("invalid query row limit %d did not fail before connecting (%v)", limit, err)
		}
	}
	limit := maxQueryPreviewRows
	for _, operation := range []string{"objects", "explain", "export-query-csv", "export-query-jsonl", "export-query-preview-csv"} {
		result, err := execute(ctx, request{Operation: operation, QueryRowLimit: &limit})
		if err == nil || !strings.Contains(err.Error(), "only when running a query") || result.Grid != nil || result.Transfer != nil {
			t.Fatalf("non-query operation %s accepted a preview row limit (%v)", operation, err)
		}
	}
}
