package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"reflect"
	"strings"
	"testing"
)

func TestQueryBundleExportWritesPortableValuesWithoutConnectingOrClobbering(t *testing.T) {
	t.Chdir(t.TempDir())
	bundle := queryBundle{Version: 1, Queries: []queryBundleEntry{
		{Name: "  Günlük • 🐚  ", SQL: "\t-- summary\r\nSELECT '{{literal}}', {{value}}, 'a<b';\n\t"},
		{Name: "Status", SQL: "SELECT 1"},
	}}
	req := request{
		Operation:   "export-query-bundle",
		Source:      source{Engine: "unavailable", Password: "outside-the-bundle"},
		QueryBundle: &bundle,
		Transfer:    transferRequest{Path: "saved.dataflect-queries.json"},
	}
	if result := assertExecute(t, req); result.Transfer == nil || result.Transfer.Rows != 0 {
		t.Fatalf("unexpected export result: %+v", result)
	}
	read := func() []byte {
		t.Helper()
		data, err := os.ReadFile(req.Transfer.Path)
		if err != nil {
			t.Fatal(err)
		}
		return data
	}
	original := read()
	want := map[string]any{
		"version": float64(1),
		"queries": []any{
			map[string]any{"name": bundle.Queries[0].Name, "sql": bundle.Queries[0].SQL},
			map[string]any{"name": bundle.Queries[1].Name, "sql": bundle.Queries[1].SQL},
		},
	}
	var got map[string]any
	if err := json.Unmarshal(original, &got); err != nil || !reflect.DeepEqual(got, want) {
		t.Fatalf("bundle differs: %s (%v)", original, err)
	}
	bundle.Queries[0].SQL = "SELECT 2"
	if result, err := execute(context.Background(), req); !errors.Is(err, errExportPathExists) || result.Transfer != nil {
		t.Fatalf("unexpected overwrite result: %+v (%v)", result, err)
	}
	if !bytes.Equal(read(), original) {
		t.Fatal("second export changed the original file")
	}
	files, err := os.ReadDir(".")
	if err != nil || len(files) != 1 || files[0].Name() != req.Transfer.Path {
		t.Fatalf("unexpected published or temporary files: %v (%v)", files, err)
	}
}

func TestQueryBundleExportRejectsInvalidBundlesAndDestinations(t *testing.T) {
	t.Chdir(t.TempDir())
	valid := queryBundleEntry{Name: "Summary", SQL: "SELECT 1"}
	req := request{Operation: "export-query-bundle", Transfer: transferRequest{Path: "saved.dataflect-queries.json"}}
	reject := func() {
		t.Helper()
		if result, err := execute(context.Background(), req); err == nil || result.Transfer != nil {
			t.Fatalf("invalid request exported: %+v (%v)", result, err)
		}
	}
	reject()
	for _, bundle := range []queryBundle{
		{Version: 2, Queries: []queryBundleEntry{valid}},
		{Version: 1},
		{Version: 1, Queries: make([]queryBundleEntry, queryBundleEntryLimit+1)},
		{Version: 1, Queries: []queryBundleEntry{{Name: "\u2000", SQL: valid.SQL}}},
		{Version: 1, Queries: []queryBundleEntry{{Name: "a\nb", SQL: valid.SQL}}},
		{Version: 1, Queries: []queryBundleEntry{{Name: strings.Repeat("🐚", queryBundleNameLimit+1), SQL: valid.SQL}}},
		{Version: 1, Queries: []queryBundleEntry{{Name: valid.Name, SQL: " \t\r\n"}}},
		{Version: 1, Queries: []queryBundleEntry{{Name: valid.Name, SQL: "SELECT\u0080 1"}}},
		{Version: 1, Queries: []queryBundleEntry{{Name: valid.Name, SQL: strings.Repeat("🐚", sqlFileTextLimit+1)}}},
	} {
		req.QueryBundle = &bundle
		reject()
	}
	req.QueryBundle = &queryBundle{Version: 1, Queries: []queryBundleEntry{valid}}
	for _, path := range []string{"draft.json", "draft.dataflect-queries.json.tmp", ".dataflect-queries.json", "../draft.dataflect-queries.json", "/draft.dataflect-queries.json"} {
		req.Transfer.Path = path
		reject()
	}
	if files, err := os.ReadDir("."); err != nil || len(files) != 0 {
		t.Fatalf("invalid requests left files: %v (%v)", files, err)
	}
}

func TestQueryBundleRequestPreservesUnicodeAndRejectsInvalidJSON(t *testing.T) {
	const operation = "export-query-bundle"
	valid := `{"operation":"export-query-bundle","query_bundle":{"version":1,"queries":[{"name":"\uD83D\uDE42","sql":"SELECT 1"}]},"transfer":{"path":"saved.dataflect-queries.json"}}`
	var req request
	if err := decodeRequest(strings.NewReader(valid), operation, &req); err != nil || req.QueryBundle.Queries[0].Name != "🙂" {
		t.Fatalf("escaped Unicode failed to decode: %+v (%v)", req.QueryBundle, err)
	}
	for _, bad := range [][]byte{
		[]byte(strings.ReplaceAll(valid, `\uD83D\uDE42`, `\uD83D`)),
		bytes.ReplaceAll([]byte(valid), []byte(`\uD83D\uDE42`), []byte{0xff}),
		[]byte(valid + ` {"operation":"query"}`),
		[]byte(strings.ReplaceAll(valid, `"sql":"SELECT 1"`, `"sql":"SELECT 1","parameters":[]`)),
		[]byte(strings.ReplaceAll(valid, `"version":1`, `"version":1,"draft":"SELECT 2"`)),
	} {
		if err := decodeRequest(bytes.NewReader(bad), operation, &req); err == nil {
			t.Errorf("accepted invalid JSON request: %q", bad)
		}
	}
}

func TestQueryBundleExportHasDedicatedRequestLimit(t *testing.T) {
	t.Chdir(t.TempDir())
	const operation = "export-query-bundle"
	bundle := queryBundle{Version: 1, Queries: make([]queryBundleEntry, queryBundleEntryLimit)}
	for i := range bundle.Queries {
		bundle.Queries[i] = queryBundleEntry{
			Name: fmt.Sprintf("%s%02d", strings.Repeat("🐚", queryBundleNameLimit-2), i),
			SQL:  strings.Repeat("🙂", sqlFileTextLimit),
		}
	}
	var req request
	encoded, err := json.Marshal(request{Operation: operation, QueryBundle: &bundle, Transfer: transferRequest{Path: "large.dataflect-queries.json"}})
	if err != nil || len(encoded) <= 512*1024 || len(encoded) >= queryBundleRequestLimit {
		t.Fatalf("fixture size %d outside intended range (%v)", len(encoded), err)
	}
	if err := decodeRequest(bytes.NewReader(encoded), operation, &req); err != nil {
		t.Fatalf("valid large bundle rejected: %v", err)
	}
	assertExecute(t, req)
	file, err := os.ReadFile(req.Transfer.Path)
	if err != nil {
		t.Fatal(err)
	}
	var got queryBundle
	if err := json.Unmarshal(file, &got); err != nil || !reflect.DeepEqual(got, bundle) {
		t.Fatalf("large bundle contents changed during export (%v)", err)
	}
	oversized := append(encoded, bytes.Repeat([]byte{' '}, queryBundleRequestLimit-len(encoded)+1)...)
	if err := decodeRequest(bytes.NewReader(oversized), operation, &req); err == nil {
		t.Fatal("request larger than 2 MiB was accepted")
	}
	if err := decodeRequest(bytes.NewReader(encoded), "export-sql-file", &req); err == nil {
		t.Fatal("single export inherited the bundle request cap")
	}
}
