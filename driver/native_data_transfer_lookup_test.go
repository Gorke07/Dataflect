package main

import (
	"encoding/json"
	"math"
	"reflect"
	"strings"
	"testing"
)

func TestNativeDataTransferSelectionKeyWire(t *testing.T) {
	digest := strings.Repeat("f", 64)
	for _, tc := range []struct {
		value string
		valid bool
	}{
		{`{"signed_key":[-9223372036854775808,9223372036854775807],"source_revision":"` + digest + `"}`, true},
		{`{"key":["` + digest + `"],"source_revision":"` + digest + `"}`, true},
		{`{"signed_key":[null],"source_revision":"` + digest + `"}`, false},
		{`{"signed_key":null,"source_revision":"` + digest + `"}`, false},
		{`{"signed_key":[],"source_revision":"` + digest + `"}`, false},
		{`{"key":null,"signed_key":[0],"source_revision":"` + digest + `"}`, false},
		{`{"key":["` + digest + `"],"signed_key":[0],"source_revision":"` + digest + `"}`, false},
		{`{"key":["` + digest + `"],"signed_key":null,"source_revision":"` + digest + `"}`, false},
		{`{"signed_key":[9223372036854775808],"source_revision":"` + digest + `"}`, false},
		{`{"signed_key":[1.0],"source_revision":"` + digest + `"}`, false},
		{`{"signed_key":[false],"source_revision":"` + digest + `"}`, false},
	} {
		var selection nativeDataTransferSelection
		err := json.Unmarshal([]byte(tc.value), &selection)
		if (err == nil) != tc.valid {
			t.Errorf("%s: decoded valid=%t, want %t", tc.value, err == nil, tc.valid)
		}
	}
}

func nativeSignedTransferTestRequest() request {
	digest := strings.Repeat("a", 64)
	return request{
		nativeInvocation: true, Operation: nativeDataTransferOperation,
		Source: source{Engine: "postgres", Host: "target", Port: 5432, Database: "work"},
		Object: object{Schema: "public", Name: "items", Kind: "table"},
		NativeDataTransfer: &nativeDataTransferRequest{
			Source: source{Engine: "postgres", Host: "source", Port: 5432, Database: "work", ReadOnly: true},
			Object: object{Schema: "public", Name: "items", Kind: "table"}, Environment: "staging",
			SourceLayout: digest, TargetLayout: digest,
			Rows: []nativeDataTransferSelection{{SourceRevision: &digest, SignedKey: []int64{math.MinInt64, -1}}},
		},
	}
}

func TestNativeDataTransferSignedBatchPolicy(t *testing.T) {
	req := nativeSignedTransferTestRequest()
	row := req.NativeDataTransfer.Rows[0]
	if code := validateNativeDataTransfer(req); code != "" {
		t.Fatal(code)
	}
	for name, mutate := range map[string]func(*request){
		"legacy invocation": func(r *request) { r.nativeInvocation = false },
		"delete": func(r *request) {
			r.NativeDataTransfer.Rows[0].TargetRevision = row.SourceRevision
			r.NativeDataTransfer.Rows[0].SourceRevision = nil
		},
		"duplicate": func(r *request) { r.NativeDataTransfer.Rows = append(r.NativeDataTransfer.Rows, row) },
		"mixed": func(r *request) {
			r.NativeDataTransfer.Rows = append(r.NativeDataTransfer.Rows, nativeDataTransferSelection{Key: []string{*row.SourceRevision}, SourceRevision: row.SourceRevision})
		},
		"width": func(r *request) {
			r.NativeDataTransfer.Rows = append(r.NativeDataTransfer.Rows, nativeDataTransferSelection{SignedKey: []int64{0}, SourceRevision: row.SourceRevision})
		},
	} {
		t.Run(name, func(t *testing.T) {
			r := nativeSignedTransferTestRequest()
			mutate(&r)
			if code := validateNativeDataTransfer(r); code != "invalid_request" {
				t.Fatalf("code=%q", code)
			}
		})
	}
}

func TestNativeDataTransferSignedLookupBindsOrderedKeys(t *testing.T) {
	item := object{Schema: "quoted schema", Name: "items", Kind: "table"}
	columns := []nativeDataColumn{{Name: "left", Kind: "integer"}, {Name: "r side", Kind: "integer"}}
	rows := []nativeDataTransferSelection{{SignedKey: []int64{math.MinInt64, -1}}, {SignedKey: []int64{math.MaxInt64, 2}}}
	names := []string{"r side", "left"}
	args := []any{int64(math.MinInt64), int64(-1), int64(math.MaxInt64), int64(2), int64(3)}
	for _, tc := range []struct{ engine, suffix string }{
		{"postgres", `FROM ONLY "quoted schema"."items" WHERE ("r side"=$1 AND "left"=$2) OR ("r side"=$3 AND "left"=$4) LIMIT $5 FOR UPDATE`},
		{"mysql", "FROM `quoted schema`.`items` FORCE INDEX (`PRIMARY`) WHERE (`r side`=? AND `left`=?) OR (`r side`=? AND `left`=?) LIMIT ? FOR UPDATE"},
	} {
		query := nativeDataKeyLookup(tc.engine, item, columns, names, []nativeDataKey{nativeDataKeyFromInts(rows[0].SignedKey), nativeDataKeyFromInts(rows[1].SignedKey)}, true)
		if !strings.HasSuffix(query.statement, tc.suffix) || !reflect.DeepEqual(query.args, args) {
			t.Errorf("%s: %+v", tc.engine, query)
		}
	}
	legacy := nativeDataTransferSelection{Key: []string{nativeDataDigest("integer", []byte("-9223372036854775808")), nativeDataDigest("integer", []byte("-1"))}}
	if rows[0].identity() != legacy.identity() {
		t.Fatal("signed key does not share the legacy typed fingerprint")
	}
}
