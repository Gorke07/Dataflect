package main

import (
	"crypto/rand"
	"database/sql"
	"fmt"
	"math"
	"os"
	"slices"
	"strings"
	"testing"
)

func TestLiveNativeUnsignedIndexedData(t *testing.T) {
	cfg := catalogFixture(t, "mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD")
	db := catalogConnection(t, cfg)
	suffix := strings.ToLower(rand.Text())
	from := object{Schema: cfg.Database, Name: "unsigned_from_" + suffix, Kind: "table"}
	to := object{Schema: cfg.Database, Name: "unsigned_to_" + suffix, Kind: "table"}
	fromSQL, toSQL := qualified("mysql", from), qualified("mysql", to)
	const columns = "entry SMALLINT NOT NULL, label VARCHAR(40) NOT NULL, bucket TINYINT UNSIGNED NOT NULL," +
		" tenant INT UNSIGNED NOT NULL, shard MEDIUMINT UNSIGNED NOT NULL, account SMALLINT UNSIGNED NOT NULL," +
		" PRIMARY KEY(tenant,entry,bucket,account,shard)"
	catalogExec(t, db, "CREATE TABLE "+fromSQL+" ("+columns+") ENGINE=InnoDB")
	t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+fromSQL) })
	catalogExec(t, db, "CREATE TABLE "+toSQL+" ("+columns+", CHECK(label <> 'rejected')) ENGINE=InnoDB")
	t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+toSQL) })

	reader, targetReader := cfg, cfg
	reader.ReadOnly, targetReader.ReadOnly = true, true
	if user := os.Getenv("DATAFLECT_DB_TEST_MYSQL_RELATIONSHIP_READER_USER"); user != "" {
		reader.User, reader.Password = user, os.Getenv("DATAFLECT_DB_TEST_MYSQL_RELATIONSHIP_READER_PASSWORD")
		account := quote("mysql", user) + "@'%'"
		catalogExec(t, db, "GRANT SELECT ON "+fromSQL+" TO "+account)
		t.Cleanup(func() { catalogExec(t, db, "REVOKE SELECT ON "+fromSQL+" FROM "+account) })
	}
	const digits = "(SELECT 0 n UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 " +
		"UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9)"
	const fields = "(tenant,entry,bucket,account,shard,label)"
	for _, table := range []string{fromSQL, toSQL} {
		catalogExec(t, db, fmt.Sprintf("INSERT INTO %s %s SELECT 1+a.n*1000+b.n*100+c.n*10+d.n,0,0,0,0,'filler'"+
			" FROM %s a CROSS JOIN %s b CROSS JOIN %s c CROSS JOIN %s d", table, fields, digits, digits, digits, digits),
			"INSERT INTO "+table+" "+fields+" VALUES (0,-32768,0,0,0,'minimum')")
	}
	low := []int64{0, math.MinInt16, 0, 0, 0}
	update := []int64{math.MaxUint32, math.MinInt16, math.MaxUint8, math.MaxUint16, 1<<24 - 1}
	insert := []int64{math.MaxUint32, math.MaxInt16, math.MaxUint8, math.MaxUint16, 1<<24 - 1}
	lastFiller := []int64{10_000, 0, 0, 0, 0}
	values := func(key []int64, label string) string {
		return fmt.Sprintf("(%d,%d,%d,%d,%d,'%s')", key[0], key[1], key[2], key[3], key[4], label)
	}
	catalogExec(t, db,
		"INSERT INTO "+fromSQL+" "+fields+" VALUES "+values(update, "source value")+","+values(insert, "rejected"),
		"INSERT INTO "+toSQL+" "+fields+" VALUES "+values(update, "old target"))

	start := func(conn source, table object, upper []int64) *liveDataScanReceipt {
		t.Helper()
		page := requireLiveDataScan(t, callLiveDataScan(t, conn, table, map[string]any{"limit": 1}))
		if !validNativeTransferDigest(page.LayoutRevision) || !slices.Equal(page.Through, upper) ||
			!page.HasMore || len(page.Rows) != 1 || !slices.Equal(page.Rows[0].Key, low) {
			t.Fatalf("invalid initial unsigned page: %+v", page)
		}
		return page
	}
	first, target := start(reader, from, insert), start(targetReader, to, update)
	tail := requireLiveDataScan(t, callLiveDataScan(t, reader, from, map[string]any{
		"limit": 1, "after": lastFiller, "through": first.Through, "shape": first.Shape,
	}))
	end := requireLiveDataScan(t, callLiveDataScan(t, reader, from, map[string]any{
		"limit": 1, "after": update, "through": first.Through, "shape": first.Shape,
	}))
	if !tail.HasMore || end.HasMore || len(tail.Rows) != 1 || len(end.Rows) != 1 ||
		!slices.Equal(tail.Rows[0].Key, update) || !slices.Equal(end.Rows[0].Key, insert) ||
		!slices.Equal(tail.Through, insert) || !slices.Equal(end.Through, insert) {
		t.Fatalf("wrong unsigned continuation: %+v / %+v", tail, end)
	}

	probe := func(conn source, table object, page *liveDataScanReceipt, keys [][]int64) []*string {
		t.Helper()
		result, issue := runLiveDataProbe(t, conn, table, map[string]any{"layout_revision": page.LayoutRevision, "keys": keys}, true)
		if result == nil || issue != nil || len(result.Revisions) != len(keys) {
			t.Fatalf("probe at unsigned keys returned %+v / %+v", result, issue)
		}
		return result.Revisions
	}
	left := probe(reader, from, first, [][]int64{insert, low, update})
	right := probe(targetReader, to, target, [][]int64{insert, update, low})
	if left[0] == nil || *left[0] != end.Rows[0].Revision || left[1] == nil || *left[1] != first.Rows[0].Revision ||
		left[2] == nil || *left[2] != tail.Rows[0].Revision || right[0] != nil || right[1] == nil || right[2] == nil || *right[2] != *left[1] {
		t.Fatal("probe altered unsigned order/revision or reported a row at an absent key")
	}

	names := []string{"tenant", "entry", "bucket", "account", "shard"}
	binds := dataBindings{engine: "mysql"}
	expectLiveUnsignedPrimaryPlan(t, db, nativeDataScanStatement(&binds, from, first.Columns, names, nativeDataKeyFromInts(lastFiller), nativeDataKeyFromInts(insert), 2), binds.args)
	pointLookup := nativeDataKeyLookup("mysql", to, target.Columns, names, []nativeDataKey{nativeDataKeyFromInts(update), nativeDataKeyFromInts(insert)}, true)
	expectLiveUnsignedPrimaryPlan(t, db, pointLookup.statement, pointLookup.args)

	call := func(rows ...map[string]any) response {
		t.Helper()
		return callLiveIndexedDataTransfer(t, cfg, to, reader, from, first.LayoutRevision, target.LayoutRevision, rows)
	}
	expectTransferIssue := func(result response, code string) {
		t.Helper()
		if result.NativeDataTransfer != nil || result.NativeDataTransferIssue == nil || result.NativeDataTransferIssue.Code != code || result.ChangeOutcomeUnknown {
			t.Fatalf("expected known unsigned transfer refusal %s, got %+v", code, result.NativeDataTransferIssue)
		}
	}
	selectedUpdate := map[string]any{"signed_key": update, "source_revision": *left[2], "target_revision": *right[1]}
	for _, bad := range [][]int64{
		{-1, 0, 0, 0, 0}, {0, 0, -1, 0, 0}, {0, 0, 0, -1, 0}, {0, 0, 0, 0, -1},
		{math.MaxUint32 + 1, 0, 0, 0, 0}, {0, 0, math.MaxUint8 + 1, 0, 0},
		{0, 0, 0, math.MaxUint16 + 1, 0}, {0, 0, 0, 0, 1 << 24},
	} {
		scanAfter, scanThrough := bad, first.Through
		if slices.Compare(scanAfter, scanThrough) >= 0 {
			scanAfter, scanThrough = low, bad
		}
		expectLiveDataScanIssue(t, callLiveDataScan(t, reader, from, map[string]any{
			"limit": 1, "after": scanAfter, "through": scanThrough, "shape": first.Shape,
		}), "invalid_request")
		expectLiveDataProbeIssue(t, reader, from, map[string]any{
			"layout_revision": first.LayoutRevision, "keys": [][]int64{bad},
		}, true, "invalid_request")
		expectTransferIssue(call(selectedUpdate, map[string]any{"signed_key": bad, "source_revision": *left[0]}), "invalid_request")
	}

	// Both unsigned keys fit. The second write fails the target CHECK after
	// the first UPDATE, so the first row must still have its prior revision.
	expectTransferIssue(call(selectedUpdate, map[string]any{"signed_key": insert, "source_revision": *left[0]}), "conflict")
	rolledBack := probe(targetReader, to, target, [][]int64{insert, update})
	if rolledBack[0] != nil || rolledBack[1] == nil || *rolledBack[1] != *right[1] {
		t.Fatal("unsigned transfer did not roll back earlier update")
	}
	catalogExec(t, db, fmt.Sprintf("UPDATE %s SET label='unsigned insert' WHERE tenant=%d AND entry=%d", fromSQL, insert[0], insert[1]))
	reviewedInsert := probe(reader, from, first, [][]int64{insert})[0]
	if reviewedInsert == nil {
		t.Fatal("updated source insert revision is missing")
	}
	transfer := call(selectedUpdate, map[string]any{"signed_key": insert, "source_revision": *reviewedInsert})
	if transfer.NativeDataTransfer == nil || transfer.NativeDataTransfer.Rows != 2 || transfer.NativeDataTransferIssue != nil || transfer.ChangeOutcomeUnknown {
		t.Fatalf("valid unsigned transfer did not commit: %+v", transfer.NativeDataTransferIssue)
	}
	written := probe(targetReader, to, target, [][]int64{insert, update, low})
	if written[0] == nil || *written[0] != *reviewedInsert || written[1] == nil || *written[1] != *left[2] ||
		written[2] == nil || *written[2] != *left[1] {
		t.Fatal("unsigned transfer did not preserve signed ties and exact committed revisions")
	}
}

func expectLiveUnsignedPrimaryPlan(t *testing.T, db *sql.DB, query string, args []any) {
	t.Helper()
	rows, err := db.Query("EXPLAIN "+query, args...)
	if err != nil {
		t.Fatal(err)
	}
	defer rows.Close()
	headers, err := rows.Columns()
	if err != nil {
		t.Fatal(err)
	}
	keyColumn, accessColumn := nativeDataHeader(headers, "key"), nativeDataHeader(headers, "type")
	if keyColumn < 0 || accessColumn < 0 || !rows.Next() {
		t.Fatal("EXPLAIN did not return index access metadata")
	}
	var key, access sql.NullString
	var ignored any
	dest := make([]any, len(headers))
	for i := range dest {
		dest[i] = &ignored
	}
	dest[keyColumn], dest[accessColumn] = &key, &access
	if err := rows.Scan(dest...); err != nil {
		t.Fatal(err)
	}
	if key.String != "PRIMARY" || !slices.Contains([]string{"range", "ref", "const"}, access.String) {
		t.Fatalf("expected indexed unsigned lookup on PRIMARY, got %q access %q", key.String, access.String)
	}
	t.Logf("EXPLAIN uses %s %s access", key.String, access.String)
}
