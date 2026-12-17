package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"os"
	"strings"
	"testing"
)

func queryPreviewCSVRequest(text string, rows int) request {
	return request{
		Operation:  "export-query-preview-csv",
		PreviewCSV: &queryPreviewCSV{Text: text, Rows: &rows},
		Transfer:   transferRequest{Path: "saved.csv"},
	}
}

func TestQueryPreviewCSVExportsExactClipboardBytesWithoutConnecting(t *testing.T) {
	t.Chdir(t.TempDir())
	const raw = "\"note\",\"sum\"\r\n\"İstanbul, \"\"summary\"\"\r\n🐚\",\"'=1+1\"\r\n\"\",\"42\""
	req := queryPreviewCSVRequest(raw, 2)
	req.Source = source{Engine: "unavailable"}
	if reply := assertExecute(t, req); reply.Transfer == nil || reply.Transfer.Rows != 2 {
		t.Fatalf("unexpected transfer: %+v", reply.Transfer)
	}
	if data, err := os.ReadFile(req.Transfer.Path); err != nil || string(data) != raw {
		t.Fatalf("export changed the CSV: %q (%v)", data, err)
	}
	replacement := queryPreviewCSVRequest(`"different"`, 0)
	if reply, err := execute(context.Background(), replacement); !errors.Is(err, errExportPathExists) || reply.Transfer != nil {
		t.Fatalf("unexpected overwrite result: %+v (%v)", reply.Transfer, err)
	}
	if data, err := os.ReadFile(req.Transfer.Path); err != nil || string(data) != raw {
		t.Fatalf("repeated export changed the file: %q (%v)", data, err)
	}
	if files, err := os.ReadDir("."); err != nil || len(files) != 1 || files[0].Name() != req.Transfer.Path {
		t.Fatalf("unexpected workspace files: %v (%v)", files, err)
	}
}

func TestQueryPreviewCSVSupportsHeaderOnly(t *testing.T) {
	t.Chdir(t.TempDir())
	req := queryPreviewCSVRequest(`""`, 0)
	if reply := assertExecute(t, req); reply.Transfer == nil || reply.Transfer.Rows != 0 {
		t.Fatalf("unexpected transfer: %+v", reply.Transfer)
	}
	if data, err := os.ReadFile(req.Transfer.Path); err != nil || string(data) != req.PreviewCSV.Text {
		t.Fatalf("export changed the empty-named header: %q (%v)", data, err)
	}
}

func TestQueryPreviewCSVSupportsOneThousandRows(t *testing.T) {
	t.Chdir(t.TempDir())
	raw := `"number"` + strings.Repeat("\r\n\"42\"", maxQueryPreviewRows)
	req := queryPreviewCSVRequest(raw, maxQueryPreviewRows)
	if reply := assertExecute(t, req); reply.Transfer == nil || reply.Transfer.Rows != maxQueryPreviewRows {
		t.Fatalf("unexpected extended preview transfer: %+v", reply.Transfer)
	}
	if data, err := os.ReadFile(req.Transfer.Path); err != nil || string(data) != raw {
		t.Fatalf("export changed the extended preview: %d bytes (%v)", len(data), err)
	}
}

func TestQueryPreviewCSVRejectsInvalidShapeAndPaths(t *testing.T) {
	t.Chdir(t.TempDir())
	ctx := context.Background()
	for _, input := range []struct {
		text string
		rows int
	}{
		{"", 0},
		{"\r\n\"header\"", 0},
		{"\"header\"\r\n\r\n\"row\"", 1},
		{"\"header\"\r\n\r\n", 0},
		{"\"header\"\r\n\"unterminated", 1},
		{"\"header\"\r\n\"x\",\"extra\"", 1},
		{"\"header\",\"extra\"\r\n\"x\"", 1},
		{"\"header\"\r\n\"row\"", 0},
		{"\"header\"", 1},
		{"\"header\"", -1},
		{"\"header\"", maxQueryPreviewRows + 1},
		{"\"header\"" + strings.Repeat("\r\n\"row\"", maxQueryPreviewRows+1), maxQueryPreviewRows},
		{strings.Repeat(`"column",`, columnLimit) + `"overflow"`, 0},
		{strings.Repeat("a", queryPreviewCSVTextLimit+1), 0},
		{"\xff", 0},
	} {
		if reply, err := execute(ctx, queryPreviewCSVRequest(input.text, input.rows)); err == nil || reply.Transfer != nil {
			t.Errorf("accepted invalid CSV of %d bytes with %d rows: %+v (%v)", len(input.text), input.rows, reply.Transfer, err)
		}
	}
	req := queryPreviewCSVRequest(`"header"`, 0)
	missing := req
	missing.PreviewCSV = nil
	if reply, err := execute(ctx, missing); err == nil || reply.Transfer != nil {
		t.Fatal("accepted missing preview")
	}
	missing.PreviewCSV = &queryPreviewCSV{Text: `"header"`}
	if reply, err := execute(ctx, missing); err == nil || reply.Transfer != nil {
		t.Fatal("accepted missing rows for header-only preview")
	}
	for _, path := range []string{"../saved.csv", "/saved.csv", "sub/../saved.csv", ".private/saved.csv", "saved.csv.tmp"} {
		req.Transfer.Path = path
		if reply, err := execute(ctx, req); err == nil || reply.Transfer != nil {
			t.Errorf("accepted unsafe output path %q", path)
		}
	}
	req.Transfer.Path = "cancelled.csv"
	cancelled, cancel := context.WithCancel(ctx)
	cancel()
	if reply, err := execute(cancelled, req); !errors.Is(err, context.Canceled) || reply.Transfer != nil {
		t.Fatal("accepted a cancelled preview request")
	}
	if files, err := os.ReadDir("."); err != nil || len(files) != 0 {
		t.Fatalf("invalid requests left workspace files: %v (%v)", files, err)
	}
}

func TestQueryPreviewCSVRequestStrictWireValidationWithLargePreview(t *testing.T) {
	t.Chdir(t.TempDir())
	const operation = "export-query-preview-csv"
	row := strings.Repeat(`"`+strings.Repeat("a", 192)+`",`, columnLimit-1) + `"last"`
	large := queryPreviewCSVRequest(row+strings.Repeat("\r\n"+row, queryLimit), queryLimit)
	encoded, err := json.Marshal(large)
	if err != nil || len(large.PreviewCSV.Text) <= 1<<20 {
		t.Fatalf("expected a valid preview larger than 1 MiB (%v)", err)
	}
	var req request
	if err := decodeRequest(bytes.NewReader(encoded), operation, &req); err != nil {
		t.Fatalf("failed to decode full-size preview: %v", err)
	}
	if result := assertExecute(t, req); result.Transfer == nil || result.Transfer.Rows != queryLimit {
		t.Fatalf("unexpected large preview transfer: %+v", result.Transfer)
	}
	if data, err := os.ReadFile(req.Transfer.Path); err != nil || string(data) != large.PreviewCSV.Text {
		t.Fatalf("large export changed bytes: %d (%v)", len(data), err)
	}
	largeWire := append(encoded, bytes.Repeat([]byte{' '}, queryBundleRequestLimit-len(encoded)+1)...)
	if err := decodeRequest(bytes.NewReader(largeWire), operation, &req); err != nil {
		t.Fatalf("preview did not receive its dedicated wire cap: %v", err)
	}
	if err := decodeRequest(bytes.NewReader(largeWire), "export-query-bundle", &req); err == nil {
		t.Fatal("other export inherited the preview wire cap")
	}
	valid := `{"operation":"export-query-preview-csv","preview_csv":{"text":"\"\uD83D\uDE42\"","rows":0},"transfer":{"path":"saved.csv"}}`
	if err := decodeRequest(strings.NewReader(valid), operation, &req); err != nil || req.PreviewCSV == nil || req.PreviewCSV.Text != `"🙂"` {
		t.Fatalf("valid escaped text decoded incorrectly: %+v (%v)", req.PreviewCSV, err)
	}
	for _, bad := range [][]byte{
		[]byte(strings.Replace(valid, `\uD83D\uDE42`, `\uD83D`, 1)),
		bytes.Replace([]byte(valid), []byte(`\uD83D\uDE42`), []byte{0xff}, 1),
		[]byte(valid + ` {}`),
		[]byte(valid[:len(valid)-1]),
		[]byte(strings.Replace(valid, `"rows":0`, `"rows":0,"columns":1`, 1)),
		append([]byte(valid), bytes.Repeat([]byte{' '}, queryPreviewCSVRequestLimit-len(valid)+1)...),
	} {
		if err := decodeRequest(bytes.NewReader(bad), operation, &req); err == nil {
			t.Errorf("accepted invalid or oversized JSON request of %d bytes", len(bad))
		}
	}
}
