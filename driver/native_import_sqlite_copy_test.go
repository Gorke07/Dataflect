package main

import (
	"context"
	"crypto/rand"
	"encoding/base64"
	"os"
	"strings"
	"testing"
)

func TestSQLiteCopyRequiresCompleteMatchingColumns(t *testing.T) {
	columns := []column{{Name: "id", Type: "bigint"}, {Name: "b", Type: "bytea"}}
	names := []string{"source_id", "data"}
	input := nativeImportInput{Mapping: []nativeImportMapping{{"source_id", "id"}, {"data", "b"}}, SourceTypes: map[string]string{"source_id": "BIGINT", "data": "BYTEA"}}
	if err := checkSQLiteCopyMapping(&input, names, columns, len(columns)); err != nil {
		t.Fatal(err)
	}
	input.SourceTypes["source_id"] = "TEXT"
	if err := checkSQLiteCopyMapping(&input, names, columns, len(columns)); err == nil {
		t.Fatal("accepted a different declared type for a nullable source")
	}
	input.SourceTypes = nil
	if err := checkSQLiteCopyMapping(&input, names, columns, len(columns)); err == nil {
		t.Fatal("accepted renamed columns without declared types")
	}
	input.Mapping = input.Mapping[:1]
	if err := checkSQLiteCopyMapping(&input, names, columns, len(columns)); err == nil {
		t.Fatal("accepted partial mapping")
	}
	for _, field := range []column{{Type: "integer"}, {Type: "bigint", Identity: true}, {Type: "text", Generated: true}} {
		if err := checkSQLiteCopyColumns([]column{field}); err == nil {
			t.Fatalf("accepted destination column %+v", field)
		}
	}
}

func TestSQLiteCopyDigestBindsRenamedMappingAndSourceTypes(t *testing.T) {
	columns := []column{{Name: "first", Type: "text"}, {Name: "second", Type: "text"}}
	in := nativeImportInput{Format: sqliteCopyFormat, Environment: "staging", Mapping: []nativeImportMapping{{"a", "first"}, {"b", "second"}}, SourceTypes: map[string]string{"a": "TEXT", "b": "TEXT"}}
	req := request{NativeImport: &in}
	digest := func() string {
		result, err := nativeImportDigest(req, []byte(`{"a":null,"b":null}`), "snapshot", columns)
		if err != nil {
			t.Fatal(err)
		}
		return result
	}
	reviewed := digest()
	in.Mapping[0].Target, in.Mapping[1].Target = "second", "first"
	if digest() == reviewed {
		t.Fatal("changing the mapping retained a stale review")
	}
	in.Mapping[0].Target, in.Mapping[1].Target = "first", "second"
	in.SourceTypes["b"] = "BIGINT"
	if digest() == reviewed {
		t.Fatal("changing a null-only source's declared type retained a stale review")
	}
}

func TestLiveSQLiteCopy(t *testing.T) {
	var config source
	if os.Getenv(recoveryFixturePrefix+"TARGET") != "" {
		config = recoveryFixtureSource(t, "TARGET", false)
	} else {
		config = catalogFixture(t, "postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD")
	}
	db := catalogConnection(t, config)
	item := object{Schema: "public", Name: "sqlite_copy_" + strings.ToLower(rand.Text()), Kind: "table"}
	table := qualified("postgres", item)
	catalogExec(t, db, "CREATE TABLE "+table+` ("odd name" bytea, id bigint CHECK (id<>99), note text, f double precision)`)
	t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+table) })
	mapping := []nativeImportMapping{{"source_note", "note"}, {"source_id", "id"}, {"f", "f"}, {"odd name", "odd name"}}
	const one = `{"source_id":9223372036854775807,"source_note":"İstanbul","odd name":{"$binary":"AP8="},"f":-0.0}` + "\n"
	const two = `{"source_id":-9223372036854775808,"source_note":"","odd name":{"$binary":""},"f":1.2345678901234567}` + "\n"
	const three = `{"source_id":null,"source_note":null,"odd name":null,"f":null}` + "\n"
	const data = one + two + three + three
	call := func(op, input, digest string) response {
		target := config
		target.ReadOnly = op != nativeImportApply
		in := &nativeImportInput{Format: sqliteCopyFormat, Contents: base64.StdEncoding.EncodeToString([]byte(input)), Environment: "staging", Digest: digest, SourceTypes: map[string]string{"source_note": "TEXT", "source_id": "BIGINT", "f": "DOUBLE PRECISION", "odd name": "BYTEA"}}
		if op != nativeImportInspect {
			in.Mapping = mapping
		}
		reply, err := execute(context.Background(), request{Source: target, Operation: op, Object: item, NativeImport: in})
		if err != nil {
			return response{Error: err.Error()}
		}
		return reply
	}
	accept := func(r response) *nativeImportReceipt {
		t.Helper()
		if r.NativeImport == nil {
			t.Fatalf("unexpected reply: error=%v issue=%+v", r.Error, r.NativeImportIssue)
		}
		return r.NativeImport
	}
	reject := func(r response, code string) {
		t.Helper()
		if r.NativeImportIssue == nil || r.NativeImportIssue.Code != code {
			t.Fatalf("expected %s, got error=%v issue=%+v", code, r.Error, r.NativeImportIssue)
		}
	}
	count := func() int {
		t.Helper()
		var n int
		if err := db.QueryRow("SELECT count(*) FROM " + table).Scan(&n); err != nil {
			t.Fatal(err)
		}
		return n
	}
	if receipt := accept(call(nativeImportInspect, data, "")); receipt.Rows != 4 || len(receipt.SourceFields) != 4 {
		t.Fatal("bad inspection")
	}
	reject(call(nativeImportPreview, strings.Replace(one, "9223372036854775807", "9223372036854775808", 1), ""), "invalid_value")
	bad := one + strings.Replace(one, "9223372036854775807", "99", 1)
	badReview := accept(call(nativeImportPreview, bad, ""))
	reject(call(nativeImportApply, bad, badReview.Digest), "conflict")
	if count() != 0 {
		t.Fatal("failed copy left partial rows")
	}
	review := accept(call(nativeImportPreview, data, ""))
	if review.AlreadyMatches || review.Rows != 4 || count() != 0 {
		t.Fatal("bad empty-target preview")
	}
	results := make(chan response, 2)
	for range 2 {
		go func() { results <- call(nativeImportApply, data, review.Digest) }()
	}
	for range 2 {
		if accept(<-results).Rows != 4 {
			t.Fatal("bad apply receipt")
		}
	}
	if count() != 4 {
		t.Fatal("concurrent retries duplicated rows")
	}
	same := accept(call(nativeImportPreview, three+one+three+two, ""))
	if !same.AlreadyMatches {
		t.Fatal("identical rows in a different order were not recognized")
	}
	reject(call(nativeImportPreview, one+two+three, ""), "conflict")
	catalogExec(t, db, "UPDATE "+table+" SET f=0.0 WHERE id>0")
	reject(call(nativeImportPreview, data, ""), "conflict")
	catalogExec(t, db, "TRUNCATE "+table)
	reject(call(nativeImportApply, three+one+three+two, same.Digest), "review_changed")
	if count() != 0 {
		t.Fatal("an already-matching review authorized insertions after a concurrent truncate")
	}
}
