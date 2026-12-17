package main

import (
	"context"
	"crypto/rand"
	"encoding/json"
	"fmt"
	"math"
	"os"
	"strconv"
	"strings"
	"testing"
)

func liveUnsigned64Key(tenant uint64, entry int64) json.RawMessage {
	return json.RawMessage(fmt.Sprintf(`[{"unsigned":"%d"},%d]`, tenant, entry))
}

func TestLiveNativeUnsigned64IndexedData(t *testing.T) {
	const aboveSigned = uint64(1 << 63)
	cfg := catalogFixture(t, "mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD")
	db := catalogConnection(t, cfg)
	suffix := strings.ToLower(rand.Text())
	leftObject := object{Schema: cfg.Database, Name: "unsigned64_from_" + suffix, Kind: "table"}
	rightObject := object{Schema: cfg.Database, Name: "unsigned64_to_" + suffix, Kind: "table"}
	leftTable, rightTable := qualified("mysql", leftObject), qualified("mysql", rightObject)
	catalogExec(t, db, "CREATE TABLE "+leftTable+" (entry SMALLINT NOT NULL,label VARCHAR(40) NOT NULL,tenant BIGINT UNSIGNED NOT NULL,PRIMARY KEY(tenant,entry)) ENGINE=InnoDB")
	t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+leftTable) })
	catalogExec(t, db, "CREATE TABLE "+rightTable+" (tenant BIGINT UNSIGNED NOT NULL,label VARCHAR(40) NOT NULL CHECK(label <> 'rejected'),entry SMALLINT NOT NULL,PRIMARY KEY(tenant,entry)) ENGINE=InnoDB")
	t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+rightTable) })

	reader, targetReader := cfg, cfg
	reader.ReadOnly, targetReader.ReadOnly = true, true
	if user := os.Getenv("DATAFLECT_DB_TEST_MYSQL_RELATIONSHIP_READER_USER"); user != "" {
		reader.User, reader.Password = user, os.Getenv("DATAFLECT_DB_TEST_MYSQL_RELATIONSHIP_READER_PASSWORD")
		account := quote("mysql", user) + "@'%'"
		catalogExec(t, db, "GRANT SELECT ON "+leftTable+" TO "+account)
		t.Cleanup(func() { catalogExec(t, db, "REVOKE SELECT ON "+leftTable+" FROM "+account) })
	}
	const digits = "(SELECT 0 n UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 " +
		"UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9)"
	const fields = "(tenant,entry,label)"
	values := func(tenant uint64, entry int64, label string) string {
		return fmt.Sprintf("(%d,%d,'%s')", tenant, entry, label)
	}
	for _, table := range []string{leftTable, rightTable} {
		catalogExec(t, db, fmt.Sprintf(`INSERT INTO %s %s SELECT 1+a.n*1000+b.n*100+c.n*10+d.n,0,'filler'
			FROM %s a CROSS JOIN %s b CROSS JOIN %s c CROSS JOIN %s d`, table, fields, digits, digits, digits, digits),
			"INSERT INTO "+table+fields+" VALUES "+values(0, math.MinInt16, "lowest")+","+
				values(0, math.MaxInt16, "lowest tie")+","+values(aboveSigned, -1, "above signed"))
	}
	catalogExec(t, db,
		"INSERT INTO "+leftTable+fields+" VALUES "+values(math.MaxUint64-1, -1, "source update")+","+values(math.MaxUint64, math.MinInt16, "rejected"),
		"INSERT INTO "+rightTable+fields+" VALUES "+values(math.MaxUint64-1, -1, "old target")+","+values(math.MaxUint64, math.MaxInt16, "target only"))

	startKey := liveUnsigned64Key(0, math.MinInt16)
	lowTieKey := liveUnsigned64Key(0, math.MaxInt16)
	lastOrdinary := liveUnsigned64Key(10_000, 0)
	signedEdgeKey := liveUnsigned64Key(aboveSigned, -1)
	updateKey := liveUnsigned64Key(math.MaxUint64-1, -1)
	insertKey := liveUnsigned64Key(math.MaxUint64, math.MinInt16)
	targetOnlyKey := liveUnsigned64Key(math.MaxUint64, math.MaxInt16)
	page := func(conn source, table object, input map[string]any, more bool, upper json.RawMessage, keys ...json.RawMessage) *liveTypedScanPage {
		t.Helper()
		result, issue := runLiveTypedDataScan(t, conn, table, input)
		if result == nil || issue != nil || result.HasMore != more || !validNativeTransferDigest(result.Shape) ||
			string(result.Through) != string(upper) || len(result.Rows) != len(keys) {
			t.Fatalf("unexpected BIGINT UNSIGNED scan: %+v / %+v", result, issue)
		}
		for i, want := range keys {
			if string(result.Rows[i].Key) != string(want) || !validNativeTransferDigest(result.Rows[i].Revision) {
				t.Fatalf("wrong exact BIGINT UNSIGNED key at position %d: %s", i, result.Rows[i].Key)
			}
		}
		return result
	}
	from := page(reader, leftObject, map[string]any{"limit": 1}, true, insertKey, startKey)
	to := page(targetReader, rightObject, map[string]any{"limit": 1}, true, targetOnlyKey, startKey)
	if !validNativeTransferDigest(from.LayoutRevision) || !validNativeTransferDigest(to.LayoutRevision) {
		t.Fatal("BIGINT UNSIGNED scan did not return first-page layout proof")
	}
	next := func(after json.RawMessage, initial *liveTypedScanPage) map[string]any {
		return map[string]any{"limit": 1, "after": after, "through": initial.Through, "shape": initial.Shape}
	}
	page(reader, leftObject, next(startKey, from), true, insertKey, lowTieKey)
	// The first scan's fence excludes later inserts with the same first key
	// when the signed tie-breaker exceeds its fixed expected value.
	catalogExec(t, db, "INSERT INTO "+leftTable+fields+" VALUES "+values(math.MaxUint64, 0, "above scan fence"))
	firstTail := page(reader, leftObject, next(lastOrdinary, from), true, insertKey, signedEdgeKey)
	update := page(reader, leftObject, next(signedEdgeKey, from), true, insertKey, updateKey)
	insert := page(reader, leftObject, next(updateKey, from), false, insertKey, insertKey)
	if firstTail.LayoutRevision != "" || update.LayoutRevision != "" || insert.LayoutRevision != "" {
		t.Fatal("BIGINT UNSIGNED scan continuation returned another layout proof")
	}

	parsedKey := func(wire json.RawMessage) nativeDataKey {
		t.Helper()
		key, err := decodeNativeDataKey(wire)
		if err != nil {
			t.Fatal(err)
		}
		return key
	}
	names := []string{"tenant", "entry"}
	binds := dataBindings{engine: "mysql"}
	expectLiveUnsignedPrimaryPlan(t, db, nativeDataScanStatement(&binds, leftObject, from.Columns, names, parsedKey(signedEdgeKey), parsedKey(insertKey), 2), binds.args)
	lookup := nativeDataKeyLookup("mysql", rightObject, to.Columns, names, []nativeDataKey{parsedKey(updateKey), parsedKey(insertKey)}, true)
	expectLiveUnsignedPrimaryPlan(t, db, lookup.statement, lookup.args)

	probe := func(conn source, table object, layout string, keys ...json.RawMessage) []*string {
		t.Helper()
		result, issue := runLiveDataProbe(t, conn, table, map[string]any{"layout_revision": layout, "keys": keys}, true)
		if result == nil || issue != nil || len(result.Revisions) != len(keys) {
			t.Fatalf("BIGINT UNSIGNED probe returned %+v / %+v", result, issue)
		}
		return result.Revisions
	}
	expectRevisions := func(revisions []*string, wanted ...string) {
		t.Helper()
		for i, want := range wanted {
			if (want == "" && revisions[i] != nil) ||
				(want != "" && (revisions[i] == nil || *revisions[i] != want || !validNativeTransferDigest(*revisions[i]))) {
				t.Fatalf("BIGINT UNSIGNED probe did not preserve ordered exact revision or absence at position %d", i)
			}
		}
	}
	left := probe(reader, leftObject, from.LayoutRevision, insertKey, targetOnlyKey, updateKey, signedEdgeKey)
	expectRevisions(left, insert.Rows[0].Revision, "", update.Rows[0].Revision, firstTail.Rows[0].Revision)
	right := probe(targetReader, rightObject, to.LayoutRevision, insertKey, updateKey, targetOnlyKey, signedEdgeKey)
	if right[1] == nil || right[2] == nil {
		t.Fatal("BIGINT UNSIGNED destination preimage or target-only row missing")
	}
	old, unaffected := *right[1], *right[2]
	expectRevisions(right, "", old, unaffected, *left[3])

	call := func(rows ...map[string]any) response {
		t.Helper()
		return callLiveIndexedDataTransfer(t, cfg, rightObject, reader, leftObject, from.LayoutRevision, to.LayoutRevision, rows)
	}
	expectIssue := func(reply response, want string) {
		t.Helper()
		if reply.NativeDataTransfer != nil || reply.NativeDataTransferIssue == nil ||
			reply.NativeDataTransferIssue.Code != want || reply.ChangeOutcomeUnknown {
			t.Fatalf("wanted known BIGINT UNSIGNED transfer refusal %s, got %+v", want, reply.NativeDataTransferIssue)
		}
	}
	selectedUpdate := map[string]any{"typed_key": updateKey, "source_revision": *left[2], "target_revision": old}
	for _, bad := range []json.RawMessage{
		json.RawMessage(`[{"unsigned":"18446744073709551616"},0]`),
		json.RawMessage(`[{"unsigned":"09223372036854775808"},0]`),
		json.RawMessage(`[{"unsigned":18446744073709551615},0]`),
		json.RawMessage(`[{"unsigned":"18446744073709551615","unsigned":"0"},0]`),
		json.RawMessage(`[-1,0]`), // Signed atom where the catalog says BIGINT UNSIGNED.
		liveUnsigned64Key(aboveSigned, math.MaxInt16+1),
	} {
		got, issue := runLiveTypedDataScan(t, reader, leftObject, next(bad, from))
		if got != nil || issue == nil || issue.Code != "invalid_request" {
			t.Fatalf("invalid BIGINT UNSIGNED scan key returned %+v / %+v", got, issue)
		}
		expectLiveDataProbeIssue(t, reader, leftObject, map[string]any{
			"layout_revision": from.LayoutRevision, "keys": []json.RawMessage{bad},
		}, true, "invalid_request")
		expectIssue(call(selectedUpdate, map[string]any{"typed_key": bad, "source_revision": *left[0]}), "invalid_request")
	}
	expectIssue(call(map[string]any{"typed_key": targetOnlyKey, "target_revision": unaffected}), "invalid_request")

	// The second mutation violates the destination CHECK. The preceding
	// update must be rolled back and the insertion must not become visible.
	expectIssue(call(selectedUpdate, map[string]any{"typed_key": insertKey, "source_revision": *left[0]}), "conflict")
	expectRevisions(probe(targetReader, rightObject, to.LayoutRevision, updateKey, insertKey, targetOnlyKey), old, "", unaffected)

	catalogExec(t, db, fmt.Sprintf("UPDATE %s SET label='source insert' WHERE tenant=%d AND entry=%d", leftTable, uint64(math.MaxUint64), int64(math.MinInt16)))
	reviewed := probe(reader, leftObject, from.LayoutRevision, insertKey)[0]
	if reviewed == nil || *reviewed == *left[0] {
		t.Fatal("corrected BIGINT UNSIGNED source row returned no fresh revision")
	}
	selectedInsert := map[string]any{"typed_key": insertKey, "source_revision": *reviewed}
	applied := call(selectedUpdate, selectedInsert)
	if applied.NativeDataTransfer == nil || applied.NativeDataTransfer.Rows != 2 || applied.NativeDataTransferIssue != nil || applied.ChangeOutcomeUnknown {
		t.Fatalf("BIGINT UNSIGNED indexed insert/update failed: %+v", applied.NativeDataTransferIssue)
	}
	expectRevisions(probe(targetReader, rightObject, to.LayoutRevision, insertKey, signedEdgeKey, updateKey, targetOnlyKey),
		*reviewed, *left[3], *left[2], unaffected)
	expectIssue(call(selectedUpdate, selectedInsert), "conflict")
	for _, row := range []struct {
		tenant uint64
		entry  int64
		label  string
	}{
		{aboveSigned, -1, "above signed"},
		{math.MaxUint64 - 1, -1, "source update"},
		{math.MaxUint64, math.MinInt16, "source insert"},
		{math.MaxUint64, math.MaxInt16, "target only"},
	} {
		var actualKey, label string
		q := fmt.Sprintf("SELECT CAST(tenant AS CHAR),label FROM %s WHERE tenant=%d AND entry=%d", rightTable, row.tenant, row.entry)
		if err := db.QueryRow(q).Scan(&actualKey, &label); err != nil || actualKey != fmt.Sprint(row.tenant) || label != row.label {
			t.Fatalf("independent database check lost exact unsigned key or row text: %s %q (%v)", actualKey, label, err)
		}
	}
	var count int
	if err := db.QueryRow("SELECT count(*) FROM " + rightTable).Scan(&count); err != nil || count != 10006 {
		t.Fatalf("unexpected destination row count %d: %v", count, err)
	}
}

func TestLiveNativeUnsigned64LegacyDigestTransfer(t *testing.T) {
	cfg := catalogFixture(t, "mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD")
	db := catalogConnection(t, cfg)
	suffix := strings.ToLower(rand.Text())
	from := object{Schema: cfg.Database, Name: "digest64_from_" + suffix, Kind: "table"}
	to := object{Schema: cfg.Database, Name: "digest64_to_" + suffix, Kind: "table"}
	fromSQL, toSQL := qualified("mysql", from), qualified("mysql", to)
	for _, table := range []string{fromSQL, toSQL} {
		catalogExec(t, db, "CREATE TABLE "+table+" (id BIGINT UNSIGNED PRIMARY KEY, amount BIGINT UNSIGNED NOT NULL, note VARCHAR(40) NOT NULL) ENGINE=InnoDB")
		t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+table) })
	}
	const insertID, updateID, neighborID = uint64(math.MaxUint64 - 2), uint64(math.MaxUint64 - 1), uint64(math.MaxUint64)
	values := func(id, amount uint64, note string) string {
		return fmt.Sprintf("(%d,%d,'%s')", id, amount, note)
	}
	catalogExec(t, db,
		"INSERT INTO "+fromSQL+" VALUES "+values(updateID, math.MaxUint64, "source update")+","+values(insertID, math.MaxUint64-1, "source insert"),
		"INSERT INTO "+toSQL+" VALUES "+values(updateID, 1, "old target")+","+values(neighborID, math.MaxUint64-3, "only in target"))
	reader := cfg
	reader.ReadOnly = true
	if user := os.Getenv("DATAFLECT_DB_TEST_MYSQL_RELATIONSHIP_READER_USER"); user != "" {
		reader.User, reader.Password = user, os.Getenv("DATAFLECT_DB_TEST_MYSQL_RELATIONSHIP_READER_PASSWORD")
		account := quote("mysql", user) + "@'%'"
		catalogExec(t, db, "GRANT SELECT ON "+fromSQL+" TO "+account)
		t.Cleanup(func() { catalogExec(t, db, "REVOKE SELECT ON "+fromSQL+" FROM "+account) })
	}

	snapshot := func(conn source, table object) *nativeDataSnapshot {
		t.Helper()
		conn.ReadOnly = true
		got := executeNativeDataSnapshot(context.Background(), request{Operation: nativeDataOperation, Source: conn, Object: table})
		if got.NativeDataIssue != nil || got.NativeDataSnapshot == nil || !validNativeTransferDigest(got.NativeDataSnapshot.LayoutRevision) {
			t.Fatalf("legacy digest snapshot failed: %+v", got.NativeDataIssue)
		}
		return got.NativeDataSnapshot
	}
	find := func(snapshot *nativeDataSnapshot, id uint64) nativeDataRow {
		t.Helper()
		digest := nativeDataDigest("integer", strconv.AppendUint(nil, id, 10))
		for _, row := range snapshot.Rows {
			if len(row.Key) == 1 && row.Key[0] == digest {
				return row
			}
		}
		t.Fatalf("snapshot is missing the exact digest for id %d", id)
		return nativeDataRow{}
	}
	beforeSource, beforeTarget := snapshot(reader, from), snapshot(cfg, to)
	sourceInsert, sourceUpdate := find(beforeSource, insertID), find(beforeSource, updateID)
	targetUpdate, targetNeighbor := find(beforeTarget, updateID), find(beforeTarget, neighborID)
	wire, err := json.Marshal(request{
		Operation: nativeDataTransferOperation,
		Source:    cfg,
		Object:    to,
		NativeDataTransfer: &nativeDataTransferRequest{
			Source: reader, Object: from, Environment: "staging",
			SourceLayout: beforeSource.LayoutRevision, TargetLayout: beforeTarget.LayoutRevision,
			Rows: []nativeDataTransferSelection{
				{Key: sourceUpdate.Key, SourceRevision: &sourceUpdate.Revision, TargetRevision: &targetUpdate.Revision},
				{Key: sourceInsert.Key, SourceRevision: &sourceInsert.Revision},
			},
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	// Use the legacy, unframed invocation and only digest keys. The selected
	// UPDATE and its unchanged neighbor are adjacent at the end of uint64.
	var stdout strings.Builder
	if status := runDriver([]string{nativeDataTransferOperation}, strings.NewReader(string(wire)), &stdout); status != 0 {
		t.Fatalf("legacy digest transfer exited %d", status)
	}
	var applied response
	if err := json.Unmarshal([]byte(stdout.String()), &applied); err != nil {
		t.Fatal(err)
	}
	if applied.NativeDataTransfer == nil || applied.NativeDataTransfer.Rows != 2 || applied.NativeDataTransferIssue != nil || applied.ChangeOutcomeUnknown {
		t.Fatalf("legacy digest transfer failed: %+v", applied.NativeDataTransferIssue)
	}
	after := snapshot(cfg, to)
	if len(after.Rows) != 3 || find(after, insertID).Revision != sourceInsert.Revision ||
		find(after, updateID).Revision != sourceUpdate.Revision || find(after, neighborID).Revision != targetNeighbor.Revision {
		t.Fatal("legacy transfer's exact insert, update, or target-only neighbor revision was incorrect")
	}
	for _, row := range []struct {
		id, amount uint64
		note       string
	}{
		{insertID, math.MaxUint64 - 1, "source insert"},
		{updateID, math.MaxUint64, "source update"},
		{neighborID, math.MaxUint64 - 3, "only in target"},
	} {
		var gotID, gotAmount, gotNote string
		q := fmt.Sprintf("SELECT CAST(id AS CHAR),CAST(amount AS CHAR),note FROM %s WHERE id=%d", toSQL, row.id)
		if err := db.QueryRow(q).Scan(&gotID, &gotAmount, &gotNote); err != nil ||
			gotID != strconv.FormatUint(row.id, 10) || gotAmount != strconv.FormatUint(row.amount, 10) || gotNote != row.note {
			t.Fatalf("legacy digest transfer changed the wrong stored values: %q %q %q (%v)", gotID, gotAmount, gotNote, err)
		}
	}
}
