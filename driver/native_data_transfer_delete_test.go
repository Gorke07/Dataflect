package main

import (
	"context"
	"crypto/rand"
	"os"
	"strings"
	"testing"
	"time"
)

func TestLiveNativeDataTransferPostgresDeletes(t *testing.T) {
	config := catalogFixture(t, "postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD")
	db := catalogConnection(t, config)
	key := strings.ToLower(rand.Text())
	from := object{Schema: "public", Name: "transfer_delete_source_" + key, Kind: "table"}
	to := object{Schema: "public", Name: "transfer_delete_target_" + key, Kind: "table"}
	fromSQL, toSQL := qualified("postgres", from), qualified("postgres", to)
	for _, table := range []string{fromSQL, toSQL} {
		catalogExec(t, db, "CREATE TABLE "+table+" (id bigint, team int, label text, PRIMARY KEY (team,id))")
		t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+table) })
	}
	catalogExec(t, db, "INSERT INTO "+fromSQL+" VALUES (1,7,'source changed'),(3,7,'source new')",
		"INSERT INTO "+toSQL+" VALUES (1,7,'target prior'),(2,7,'target only'),(5,7,'keep')")
	readonly := config
	readonly.ReadOnly = true
	snapshot := func(item object) *nativeDataSnapshot {
		t.Helper()
		receipt := executeNativeDataSnapshot(context.Background(), request{Operation: nativeDataOperation, Source: readonly, Object: item})
		if receipt.NativeDataIssue != nil || receipt.NativeDataSnapshot == nil || receipt.NativeDataSnapshot.LayoutRevision == "" {
			t.Fatalf("snapshot failed or had no transfer proof: %+v", receipt.NativeDataIssue)
		}
		return receipt.NativeDataSnapshot
	}
	snapshotRows := func(snapshot *nativeDataSnapshot) map[string]nativeDataRow {
		rows := map[string]nativeDataRow{}
		for _, row := range snapshot.Rows {
			rows[row.Cells[0].Display.Text] = row
		}
		return rows
	}
	sourceBefore, targetBefore := snapshot(from), snapshot(to)
	if !targetBefore.DeletionSupported {
		t.Fatal("the verified target without mutating dependencies did not advertise deletion support")
	}
	origin, destination := snapshotRows(sourceBefore), snapshotRows(targetBefore)
	changeFrom, changeTo, remove, insert := origin["1"], destination["1"], destination["2"], origin["3"]
	input := &nativeDataTransferRequest{Source: readonly, Object: from, Environment: "development",
		SourceLayout: sourceBefore.LayoutRevision, TargetLayout: targetBefore.LayoutRevision,
		Rows: []nativeDataTransferSelection{
			{Key: remove.Key, TargetRevision: &remove.Revision},
			{Key: changeFrom.Key, SourceRevision: &changeFrom.Revision, TargetRevision: &changeTo.Revision},
			{Key: insert.Key, SourceRevision: &insert.Revision},
		}}
	req := request{Operation: nativeDataTransferOperation, Source: config, Object: to, NativeDataTransfer: input}
	assertIssue := func(t *testing.T, result response, code string) {
		t.Helper()
		if result.NativeDataTransferIssue == nil || result.NativeDataTransferIssue.Code != code ||
			result.NativeDataTransfer != nil || result.ChangeOutcomeUnknown {
			t.Fatalf("transfer yielded %+v, want known %s", result.NativeDataTransferIssue, code)
		}
	}
	assertOriginalTarget := func(t *testing.T) {
		t.Helper()
		got := snapshotRows(snapshot(to))
		if len(got) != len(destination) {
			t.Fatalf("rejected batch changed destination row count: %d", len(got))
		}
		for id, before := range destination {
			if got[id].Revision != before.Revision {
				t.Fatalf("rejected batch changed original destination row %s", id)
			}
		}
	}

	catalogExec(t, db, "UPDATE "+toSQL+" SET label='target moved' WHERE id=2")
	assertIssue(t, executeNativeDataTransfer(context.Background(), req), "conflict")
	catalogExec(t, db, "UPDATE "+toSQL+" SET label='target only' WHERE id=2")
	assertOriginalTarget(t)

	catalogExec(t, db, "INSERT INTO "+fromSQL+" VALUES (2,7,'already present again')")
	assertIssue(t, executeNativeDataTransfer(context.Background(), req), "conflict")
	catalogExec(t, db, "DELETE FROM "+fromSQL+" WHERE id=2")
	assertOriginalTarget(t)

	t.Run("source reappears after first read", func(t *testing.T) {
		ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
		defer cancel()
		guard, err := db.BeginTx(ctx, nil)
		if err != nil {
			t.Fatal(err)
		}
		defer guard.Rollback()
		if _, err := guard.ExecContext(ctx, "LOCK TABLE "+toSQL+" IN SHARE ROW EXCLUSIVE MODE"); err != nil {
			t.Fatal(err)
		}
		done := make(chan response, 1)
		go func() { done <- executeNativeDataTransfer(ctx, req) }()
		deadline := time.Now().Add(4 * time.Second)
		for {
			var blocked bool
			err := db.QueryRowContext(ctx, `SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_locks
				WHERE relation=$1::pg_catalog.regclass AND mode='ShareRowExclusiveLock' AND NOT granted)`, toSQL).Scan(&blocked)
			if err != nil {
				t.Fatal(err)
			}
			if blocked {
				break
			}
			if time.Now().After(deadline) {
				t.Fatal("transfer never reached its target write lock after the first source read")
			}
			time.Sleep(20 * time.Millisecond)
		}
		catalogExec(t, db, "INSERT INTO "+fromSQL+" VALUES (2,7,'reappeared after the source read')")
		t.Cleanup(func() { catalogExec(t, db, "DELETE FROM "+fromSQL+" WHERE id=2") })
		if err := guard.Rollback(); err != nil {
			t.Fatal(err)
		}
		assertIssue(t, <-done, "conflict")
		assertOriginalTarget(t)
	})

	t.Run("mutating foreign keys across schemas", func(t *testing.T) {
		env := "DATAFLECT_DB_TEST_POSTGRES_RELATIONSHIP_READER_"
		restricted := config
		restricted.User, restricted.Password = os.Getenv(env+"USER"), os.Getenv(env+"PASSWORD")
		if restricted.User == "" {
			t.Skip("requires the restricted catalog reader fixture")
		}
		actor := quote("postgres", restricted.User)
		catalogExec(t, db, "GRANT SELECT, INSERT, UPDATE, DELETE ON "+toSQL+" TO "+actor)
		t.Cleanup(func() { catalogExec(t, db, "REVOKE SELECT, INSERT, UPDATE, DELETE ON "+toSQL+" FROM "+actor) })
		namespace := quote("postgres", "transfer_delete_hidden_"+key)
		child := namespace + ".child"
		catalogExec(t, db, "CREATE SCHEMA "+namespace)
		t.Cleanup(func() { catalogExec(t, db, "DROP SCHEMA "+namespace+" CASCADE") })
		limitedReq := req
		limitedReq.Source = restricted
		restricted.ReadOnly = true
		for _, action := range []string{"CASCADE", "SET NULL", "SET DEFAULT"} {
			catalogExec(t, db, "CREATE TABLE "+child+" (team int, id bigint, FOREIGN KEY (team,id) REFERENCES "+toSQL+
				" (team,id) ON DELETE "+action+")", "INSERT INTO "+child+" VALUES (7,2)")
			var visible bool
			if err := db.QueryRow("SELECT pg_catalog.has_schema_privilege($1,$2,'USAGE')", restricted.User, "transfer_delete_hidden_"+key).Scan(&visible); err != nil || visible {
				t.Fatalf("repair fixture incomplete: child schema must be hidden to target login: %v (%v)", visible, err)
			}
			review := executeNativeDataSnapshot(context.Background(), request{Operation: nativeDataOperation, Source: restricted, Object: to})
			if review.NativeDataIssue != nil || review.NativeDataSnapshot == nil || review.NativeDataSnapshot.LayoutRevision == "" {
				t.Fatalf("target's restricted snapshot failed: %+v", review.NativeDataIssue)
			}
			if review.NativeDataSnapshot.DeletionSupported {
				t.Fatalf("restricted target advertised deletion support despite a hidden ON DELETE %s dependency", action)
			}
			limitedInput := *input
			limitedInput.TargetLayout = review.NativeDataSnapshot.LayoutRevision
			limitedReq.NativeDataTransfer = &limitedInput
			assertIssue(t, executeNativeDataTransfer(context.Background(), limitedReq), "delete_dependencies")
			assertOriginalTarget(t)
			var childCount int
			if err := db.QueryRow("SELECT count(*) FROM " + child + " WHERE team=7 AND id=2").Scan(&childCount); err != nil || childCount != 1 {
				t.Fatalf("rejected cascade changed the hidden child: %d (%v)", childCount, err)
			}
			catalogExec(t, db, "DROP TABLE "+child)
		}
		if !snapshot(to).DeletionSupported {
			t.Fatal("removing the mutating dependencies did not restore deletion support")
		}
	})

	applied := executeNativeDataTransfer(context.Background(), req)
	if applied.NativeDataTransfer == nil || applied.NativeDataTransfer.Rows != 3 || applied.NativeDataTransferIssue != nil {
		t.Fatalf("mixed insert/update/delete failed: %+v", applied.NativeDataTransferIssue)
	}
	after := snapshotRows(snapshot(to))
	if len(after) != 3 || after["1"].Revision != changeFrom.Revision || after["3"].Revision != insert.Revision ||
		after["5"].Revision != destination["5"].Revision {
		t.Fatalf("mixed transfer did not delete exactly the intended destination key: %+v", after)
	}
	assertIssue(t, executeNativeDataTransfer(context.Background(), req), "conflict")
}
