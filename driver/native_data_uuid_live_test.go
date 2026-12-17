package main

import (
	"crypto/rand"
	"encoding/json"
	"fmt"
	"math"
	"os"
	"strings"
	"testing"
)

const (
	nativeUUIDFirst = "00000000-0000-0000-0000-000000000000"
	nativeUUIDLater = "f1000000-0000-0000-0000-000000000000"
	nativeUUIDTail  = "f0000000-0000-0000-0000-000000000000"
	nativeUUIDLast  = "ffffffff-ffff-ffff-ffff-ffffffffffff"
)

func liveUUIDKey(id string, entry int64) json.RawMessage {
	return json.RawMessage(fmt.Sprintf(`[{"uuid":%q},%d]`, id, entry))
}

type liveTypedScanPage struct {
	Shape          string             `json:"shape"`
	LayoutRevision string             `json:"layout_revision"`
	Columns        []nativeDataColumn `json:"columns"`
	Through        json.RawMessage    `json:"through"`
	HasMore        bool               `json:"has_more"`
	Rows           []struct {
		Key      json.RawMessage `json:"key"`
		Revision string          `json:"revision"`
	} `json:"rows"`
}

func runLiveTypedDataScan(t *testing.T, cfg source, table object, input any) (*liveTypedScanPage, *nativeDataIssue) {
	t.Helper()
	wire, err := json.Marshal(map[string]any{
		"operation": liveDataScanOperation, "object": table, "source": cfg, "native_data_scan": input,
	})
	if err != nil {
		t.Fatal(err)
	}
	var output strings.Builder
	if status := runDriver([]string{nativeProtocolFlag, liveDataScanOperation}, strings.NewReader(string(wire)), &output); status != 0 {
		t.Fatalf("typed scan invocation status %d", status)
	}
	body, framed := strings.CutPrefix(output.String(), nativeProtocolBanner)
	var envelope struct {
		Scan  json.RawMessage  `json:"native_data_scan"`
		Issue *nativeDataIssue `json:"native_data_issue"`
	}
	if err := json.Unmarshal([]byte(body), &envelope); !framed || err != nil {
		t.Fatalf("invalid typed scan receipt: %v", err)
	}
	var scan *liveTypedScanPage
	if len(envelope.Scan) != 0 {
		decoder := json.NewDecoder(strings.NewReader(string(envelope.Scan)))
		decoder.DisallowUnknownFields()
		if err := decoder.Decode(&scan); err != nil {
			t.Fatal(err)
		}
	}
	return scan, envelope.Issue
}

func TestLiveNativeUUIDIndexedData(t *testing.T) {
	cfg := catalogFixture(t, "postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD")
	db := catalogConnection(t, cfg)
	suffix := strings.ToLower(rand.Text())
	from := object{Schema: "public", Name: "uuid_from_" + suffix, Kind: "table"}
	to := object{Schema: "public", Name: "uuid_to_" + suffix, Kind: "table"}
	fromSQL, toSQL := qualified("postgres", from), qualified("postgres", to)
	catalogExec(t, db, "CREATE TABLE "+fromSQL+" (entry BIGINT NOT NULL, label TEXT NOT NULL, tenant UUID NOT NULL, PRIMARY KEY(tenant,entry))")
	t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+fromSQL) })
	catalogExec(t, db, "CREATE TABLE "+toSQL+" (tenant UUID NOT NULL, label TEXT NOT NULL CHECK (label <> 'rejected'), entry BIGINT NOT NULL, PRIMARY KEY(tenant,entry))")
	t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+toSQL) })

	reader, targetReader := cfg, cfg
	reader.ReadOnly, targetReader.ReadOnly = true, true
	if user := os.Getenv("DATAFLECT_DB_TEST_POSTGRES_RELATIONSHIP_READER_USER"); user != "" {
		reader.User, reader.Password = user, os.Getenv("DATAFLECT_DB_TEST_POSTGRES_RELATIONSHIP_READER_PASSWORD")
		account := quote("postgres", user)
		catalogExec(t, db, "GRANT SELECT ON "+fromSQL+" TO "+account)
		t.Cleanup(func() { catalogExec(t, db, "REVOKE SELECT ON "+fromSQL+" FROM "+account) })
	}

	// Both tables exceed the complete snapshot limit before the rows
	// selected for transfer. Physical column order differs across tables.
	for _, name := range []string{fromSQL, toSQL} {
		catalogExec(t, db, fmt.Sprintf(`INSERT INTO %s(tenant,entry,label)
			SELECT ('80000000-0000-0000-0000-' || lpad(to_hex(n),12,'0'))::uuid,0,'filler' FROM generate_series(1,10000) n`, name),
			fmt.Sprintf("INSERT INTO %s(tenant,entry,label) VALUES ('%s',%d,'first'),('%s',0,'first tie')", name, nativeUUIDFirst, int64(math.MinInt64), nativeUUIDFirst))
	}
	catalogExec(t, db,
		fmt.Sprintf("INSERT INTO %s(tenant,entry,label) VALUES ('%s',%d,'source 東京'),('%s',%d,'rejected')", fromSQL, nativeUUIDTail, int64(math.MinInt64), nativeUUIDTail, int64(math.MaxInt64)),
		fmt.Sprintf("INSERT INTO %s(tenant,entry,label) VALUES ('%s',%d,'old target'),('%s',0,'target only')", toSQL, nativeUUIDTail, int64(math.MinInt64), nativeUUIDLast),
	)
	firstKey := liveUUIDKey(nativeUUIDFirst, math.MinInt64)
	firstTie := liveUUIDKey(nativeUUIDFirst, 0)
	updateKey := liveUUIDKey(nativeUUIDTail, math.MinInt64)
	insertKey := liveUUIDKey(nativeUUIDTail, math.MaxInt64)
	targetOnly := liveUUIDKey(nativeUUIDLast, 0)
	lastFiller := liveUUIDKey("80000000-0000-0000-0000-000000002710", 0)

	scan := func(conn source, table object, input map[string]any, expectedMore bool, expectedUpper json.RawMessage, expectedKeys ...json.RawMessage) *liveTypedScanPage {
		t.Helper()
		page, issue := runLiveTypedDataScan(t, conn, table, input)
		if page == nil || issue != nil || len(page.Rows) != len(expectedKeys) ||
			string(page.Through) != string(expectedUpper) || page.HasMore != expectedMore || !validNativeTransferDigest(page.Shape) {
			t.Fatalf("unexpected mixed UUID scan page or issue: %+v / %+v", page, issue)
		}
		for i, key := range expectedKeys {
			if string(page.Rows[i].Key) != string(key) || !validNativeTransferDigest(page.Rows[i].Revision) {
				t.Fatalf("unexpected typed key or revision at position %d: %s", i, page.Rows[i].Key)
			}
		}
		return page
	}
	first := scan(reader, from, map[string]any{"limit": 1}, true, insertKey, firstKey)
	target := scan(targetReader, to, map[string]any{"limit": 1}, true, targetOnly, firstKey)
	if !validNativeTransferDigest(first.LayoutRevision) || !validNativeTransferDigest(target.LayoutRevision) {
		t.Fatal("UUID scan omitted a usable first-page layout")
	}
	cursor := func(after json.RawMessage, page *liveTypedScanPage) map[string]any {
		return map[string]any{"limit": 1, "after": after, "through": page.Through, "shape": page.Shape}
	}
	// A later committed key is above the original fence and must not appear
	// in its last page. The fixture keeps the other selected rows unchanged.
	catalogExec(t, db, fmt.Sprintf("INSERT INTO %s(tenant,entry,label) VALUES ('%s',0,'later')", fromSQL, nativeUUIDLater))
	tie := scan(reader, from, cursor(firstKey, first), true, insertKey, firstTie)
	earlyTail := scan(reader, from, cursor(lastFiller, first), true, insertKey, updateKey)
	tail := scan(reader, from, cursor(updateKey, first), false, insertKey, insertKey)
	if tie.LayoutRevision != "" || earlyTail.LayoutRevision != "" || tail.LayoutRevision != "" {
		t.Fatal("scan continuation returned a new transfer layout")
	}

	probe := func(conn source, table object, layout string, keys ...json.RawMessage) []*string {
		t.Helper()
		result, issue := runLiveDataProbe(t, conn, table, map[string]any{"layout_revision": layout, "keys": keys}, true)
		if result == nil || issue != nil || len(result.Revisions) != len(keys) {
			t.Fatalf("UUID probe returned %+v / %+v", result, issue)
		}
		return result.Revisions
	}
	expectRevisions := func(revisions []*string, wanted ...string) {
		t.Helper()
		for i, want := range wanted {
			if (want == "" && revisions[i] != nil) ||
				(want != "" && (revisions[i] == nil || *revisions[i] != want || !validNativeTransferDigest(*revisions[i]))) {
				t.Fatalf("UUID probe lost order, exact revision, or absence at position %d", i)
			}
		}
	}
	left := probe(reader, from, first.LayoutRevision, insertKey, targetOnly, updateKey, firstKey)
	expectRevisions(left, tail.Rows[0].Revision, "", earlyTail.Rows[0].Revision, first.Rows[0].Revision)
	right := probe(targetReader, to, target.LayoutRevision, insertKey, updateKey, targetOnly, firstKey)
	if right[1] == nil || right[2] == nil {
		t.Fatal("missing destination review revisions")
	}
	old, untouched := *right[1], *right[2]
	expectRevisions(right, "", old, untouched, first.Rows[0].Revision)

	call := func(rows ...map[string]any) response {
		t.Helper()
		return callLiveIndexedDataTransfer(t, cfg, to, reader, from, first.LayoutRevision, target.LayoutRevision, rows)
	}
	expectIssue := func(reply response, code string) {
		t.Helper()
		if reply.NativeDataTransfer != nil || reply.NativeDataTransferIssue == nil ||
			reply.NativeDataTransferIssue.Code != code || reply.ChangeOutcomeUnknown {
			t.Fatalf("expected known UUID transfer refusal %s, got %+v", code, reply.NativeDataTransferIssue)
		}
	}
	selectedUpdate := map[string]any{"typed_key": updateKey, "source_revision": *left[2], "target_revision": old}
	for _, bad := range []json.RawMessage{
		liveUUIDKey(strings.ToUpper(nativeUUIDTail), 0),
		liveUUIDKey(strings.ReplaceAll(nativeUUIDTail, "-", ""), 0),
		json.RawMessage(`["f0000000-0000-0000-0000-000000000000",0]`),
		json.RawMessage(`[{"uuid":"f0000000-0000-0000-0000-000000000000","uuid":"f0000000-0000-0000-0000-000000000001"},0]`),
	} {
		page, issue := runLiveTypedDataScan(t, reader, from, cursor(bad, first))
		if page != nil || issue == nil || issue.Code != "invalid_request" {
			t.Fatalf("malformed UUID scan key returned %+v / %+v", page, issue)
		}
		expectLiveDataProbeIssue(t, reader, from, map[string]any{"layout_revision": first.LayoutRevision, "keys": []json.RawMessage{bad}}, true, "invalid_request")
		expectIssue(call(selectedUpdate, map[string]any{"typed_key": bad, "source_revision": *left[0]}), "invalid_request")
	}
	expectIssue(call(map[string]any{"typed_key": targetOnly, "target_revision": untouched}), "invalid_request")
	expectIssue(call(map[string]any{"typed_key": insertKey, "signed_key": []int64{1, 2}, "source_revision": *left[0]}), "invalid_request")

	// The second write violates the target check after the first update.
	// Exact read-only probes must still observe the entire preimage.
	expectIssue(call(selectedUpdate, map[string]any{"typed_key": insertKey, "source_revision": *left[0]}), "conflict")
	expectRevisions(probe(targetReader, to, target.LayoutRevision, insertKey, updateKey, targetOnly), "", old, untouched)
	catalogExec(t, db, fmt.Sprintf("UPDATE %s SET label='inserted' WHERE tenant='%s' AND entry=%d", fromSQL, nativeUUIDTail, int64(math.MaxInt64)))
	reviewed := probe(reader, from, first.LayoutRevision, insertKey)
	if reviewed[0] == nil || *reviewed[0] == *left[0] {
		t.Fatal("corrected UUID source row returned no fresh revision")
	}
	selectedInsert := map[string]any{"typed_key": insertKey, "source_revision": *reviewed[0]}
	applied := call(selectedUpdate, selectedInsert)
	if applied.NativeDataTransfer == nil || applied.NativeDataTransfer.Rows != 2 || applied.NativeDataTransferIssue != nil || applied.ChangeOutcomeUnknown {
		t.Fatalf("UUID indexed transfer failed: %+v", applied.NativeDataTransferIssue)
	}
	expectRevisions(probe(targetReader, to, target.LayoutRevision, insertKey, updateKey, targetOnly), *reviewed[0], *left[2], untouched)
	expectIssue(call(selectedUpdate, selectedInsert), "conflict")
	var count int
	var updated string
	if err := db.QueryRow("SELECT count(*) FROM " + toSQL).Scan(&count); err != nil || count != 10005 {
		t.Fatalf("unexpected destination row count %d: %v", count, err)
	}
	if err := db.QueryRow("SELECT label FROM "+toSQL+" WHERE tenant=$1 AND entry=$2", nativeUUIDTail, int64(math.MinInt64)).Scan(&updated); err != nil || updated != "source 東京" {
		t.Fatalf("destination UUID update label %q: %v", updated, err)
	}
}
