package main

import (
	"context"
	"crypto/rand"
	"database/sql"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestLiveNativeDataTransferMySQLDeletes(t *testing.T) {
	src := mysqlRecoveryFixture(t, "SOURCE")
	admin := mysqlRecoveryAdmin(t)
	suffix := strings.ToLower(rand.Text())
	dst := src
	dst.Database, dst.User, dst.Password, dst.ReadOnly = "xfer_target_"+suffix, "xfer_"+suffix, rand.Text(), false
	hidden := "xfer_hidden_" + suffix
	from := object{Schema: src.Database, Name: "xfer_from_" + suffix, Kind: "table"}
	to := object{Schema: dst.Database, Name: "Currently_Reviewed", Kind: "table"}
	var caseMode int
	if err := admin.QueryRow("SELECT @@lower_case_table_names").Scan(&caseMode); err != nil {
		t.Fatal(err)
	}
	if caseMode == 1 {
		to.Name = strings.ToLower(to.Name)
	}
	fromSQL, toSQL := qualified("mysql", from), qualified("mysql", to)
	actor := quote("mysql", dst.User) + "@'127.0.0.1'"
	catalogExec(t, admin, "CREATE DATABASE "+quote("mysql", dst.Database), "CREATE DATABASE "+quote("mysql", hidden))
	t.Cleanup(func() {
		catalogExec(t, admin, "DROP DATABASE "+quote("mysql", hidden), "DROP DATABASE "+quote("mysql", dst.Database))
	})
	if _, err := admin.Exec("CREATE USER " + actor + " IDENTIFIED BY '" + dst.Password + "' REQUIRE SSL"); err != nil {
		t.Fatal("could not create disposable TLS writer")
	}
	t.Cleanup(func() { catalogExec(t, admin, "DROP USER "+actor) })
	for _, table := range []string{fromSQL, toSQL} {
		catalogExec(t, admin, "CREATE TABLE "+table+" (id bigint, team int, payload text, PRIMARY KEY (team,id)) ENGINE=InnoDB")
	}
	t.Cleanup(func() { catalogExec(t, admin, "DROP TABLE "+fromSQL) })
	catalogExec(t, admin, "GRANT SELECT, INSERT, UPDATE, DELETE, TRIGGER ON "+toSQL+" TO "+actor,
		"INSERT INTO "+fromSQL+" VALUES (1,7,'source change'),(3,7,'source new')",
		"INSERT INTO "+toSQL+" VALUES (1,7,'original'),(2,7,'delete'),(2,9,'same ID, different key'),(5,7,'keep')")
	snapshot := func(connection source, table object) *nativeDataSnapshot {
		t.Helper()
		connection.ReadOnly = true
		reply := executeNativeDataSnapshot(context.Background(), request{Operation: nativeDataOperation, Source: connection, Object: table})
		if reply.NativeDataSnapshot == nil || reply.NativeDataSnapshot.LayoutRevision == "" {
			t.Fatalf("could not review fixture table: %+v", reply.NativeDataIssue)
		}
		return reply.NativeDataSnapshot
	}
	rows := func(snapshot *nativeDataSnapshot) map[string]nativeDataRow {
		byKey := map[string]nativeDataRow{}
		for _, row := range snapshot.Rows {
			byKey[row.Cells[1].Display.Text+"/"+row.Cells[0].Display.Text] = row
		}
		return byKey
	}
	fromReview, toReview := snapshot(src, from), snapshot(dst, to)
	canDelete := os.Getenv(mysqlRecoveryFixturePrefix+"FLAVOR") == "mysql"
	if toReview.DeletionSupported {
		t.Fatal("a target without permission to read the global InnoDB dictionary advertised deletion support")
	}
	origin, destination := rows(fromReview), rows(toReview)
	changeFrom, changeTo, remove, insert := origin["7/1"], destination["7/1"], destination["7/2"], origin["7/3"]
	input := &nativeDataTransferRequest{Source: src, Object: from, Environment: "development",
		SourceLayout: fromReview.LayoutRevision, TargetLayout: toReview.LayoutRevision,
		Rows: []nativeDataTransferSelection{
			{Key: remove.Key, TargetRevision: &remove.Revision},
			{Key: changeFrom.Key, SourceRevision: &changeFrom.Revision, TargetRevision: &changeTo.Revision},
			{Key: insert.Key, SourceRevision: &insert.Revision},
		}}
	req := request{Operation: nativeDataTransferOperation, Source: dst, Object: to, NativeDataTransfer: input}
	assertIssue := func(t *testing.T, result response, code string) {
		t.Helper()
		if result.NativeDataTransferIssue == nil || result.NativeDataTransferIssue.Code != code ||
			result.NativeDataTransfer != nil || result.ChangeOutcomeUnknown {
			t.Fatalf("transfer yielded %+v, want known %s", result.NativeDataTransferIssue, code)
		}
		assertOriginalMySQLDeleteRows(t, rows(snapshot(dst, to)), destination)
	}
	assertIssue(t, executeNativeDataTransfer(context.Background(), req), "delete_verification")
	t.Run("managed SQL delete requires global dictionary access", func(t *testing.T) {
		verifyClassifiedMySQLDeleteSQL(t, dst, to, "5", false)
		assertOriginalMySQLDeleteRows(t, rows(snapshot(dst, to)), destination)
	})
	catalogExec(t, admin, "GRANT PROCESS ON *.* TO "+actor)
	if got := snapshot(dst, to).DeletionSupported; got != canDelete {
		t.Fatalf("unexpected selected deletion support after granting PROCESS: %v, want %v", got, canDelete)
	}
	t.Run("managed SQL delete requires the vendor topology fence", func(t *testing.T) {
		verifyClassifiedMySQLDeleteSQL(t, dst, to, "5", canDelete)
		after := rows(snapshot(dst, to))
		if canDelete {
			if len(after) != len(destination)-1 || after["7/5"].Revision != "" {
				t.Fatal("confirmed managed SQL delete did not remove the exact selected row")
			}
			catalogExec(t, admin, "INSERT INTO "+toSQL+" VALUES (5,7,'keep')")
			after = rows(snapshot(dst, to))
		}
		assertOriginalMySQLDeleteRows(t, after, destination)
	})
	child := qualified("mysql", object{Schema: hidden, Name: "child"})
	dependency := "FOREIGN KEY (team,id) REFERENCES " + toSQL + " (team,id) ON DELETE CASCADE"
	if !canDelete {
		t.Run("incoming foreign key DDL can bypass ordinary target locks", func(t *testing.T) {
			writer := catalogConnection(t, dst)
			otherChild := qualified("mysql", object{Schema: hidden, Name: "existing_child"})
			catalogExec(t, admin, "CREATE TABLE "+otherChild+" (team int, id bigint) ENGINE=InnoDB")
			verifyMariaDBTransferDeleteTopologyRace(t, writer, admin, req, nativeDataStatement("mysql", to, toReview.Columns)+" FOR UPDATE",
				"CREATE TABLE "+child+" (team int, id bigint, "+dependency+") ENGINE=InnoDB",
				"ALTER TABLE "+otherChild+" ADD "+dependency)
			catalogExec(t, admin, "INSERT INTO "+child+" VALUES (7,2)", "INSERT INTO "+otherChild+" VALUES (7,2)")
			for _, reference := range []string{child, otherChild} {
				var count int
				if err := writer.QueryRow("SELECT count(*) FROM " + reference).Scan(&count); err == nil {
					t.Fatal("hidden foreign-key child is visible through target account")
				}
			}
			if snapshot(dst, to).DeletionSupported {
				t.Fatal("MariaDB advertised deletion support with concurrent inbound foreign-key DDL")
			}
			assertIssue(t, executeNativeDataTransfer(context.Background(), req), "delete_verification")
			verifyClassifiedMySQLDeleteSQL(t, dst, to, "2", false)
			assertOriginalMySQLDeleteRows(t, rows(snapshot(dst, to)), destination)
			for _, reference := range []string{child, otherChild} {
				var children int
				if err := admin.QueryRow("SELECT count(*) FROM " + reference + " WHERE team=7 AND id=2").Scan(&children); err != nil || children != 1 {
					t.Fatalf("rejected transfer changed a hidden child: %d (%v)", children, err)
				}
			}
			catalogExec(t, admin, "DROP TABLE "+child, "DROP TABLE "+otherChild)
		})
		input.Rows = input.Rows[1:]
		applied := executeNativeDataTransfer(context.Background(), req)
		if applied.NativeDataTransfer == nil || applied.NativeDataTransfer.Rows != 2 || applied.NativeDataTransferIssue != nil {
			t.Fatalf("MariaDB insert/update regression: %+v", applied.NativeDataTransferIssue)
		}
		after := rows(snapshot(dst, to))
		if len(after) != len(destination)+1 || after["7/2"].Revision != remove.Revision || after["7/1"].Revision != changeFrom.Revision ||
			after["7/3"].Revision != insert.Revision || after["9/2"].Revision != destination["9/2"].Revision {
			t.Fatal("MariaDB insert/update changed an unselected target-only row")
		}
		return
	}

	writer := catalogConnection(t, dst)
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	guard, err := admin.BeginTx(ctx, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer guard.Rollback()
	var locked int
	if err := guard.QueryRowContext(ctx, "SELECT 1 FROM "+toSQL+" WHERE team=7 AND id=2 FOR UPDATE").Scan(&locked); err != nil {
		t.Fatal(err)
	}
	done := make(chan response, 1)
	go func() { done <- executeNativeDataTransfer(ctx, req) }()
	expected := nativeDataStatement("mysql", to, toReview.Columns) + " FOR UPDATE"
	deadline := time.Now().Add(4 * time.Second)
	for {
		select {
		case result := <-done:
			t.Fatalf("transfer exited before the target locking read: %+v", result.NativeDataTransferIssue)
		default:
		}
		var blocked bool
		err := admin.QueryRowContext(ctx, "SELECT EXISTS(SELECT 1 FROM INFORMATION_SCHEMA.PROCESSLIST WHERE DB=? AND BINARY INFO=BINARY ?)",
			dst.Database, expected).Scan(&blocked)
		if err != nil {
			t.Fatal(err)
		}
		if blocked {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("transfer did not reach target row lock after its first source read")
		}
		time.Sleep(20 * time.Millisecond)
	}
	catalogExec(t, admin, "INSERT INTO "+fromSQL+" VALUES (2,7,'reappeared after first read')")
	if err := guard.Rollback(); err != nil {
		t.Fatal(err)
	}
	assertIssue(t, <-done, "conflict")
	catalogExec(t, admin, "DELETE FROM "+fromSQL+" WHERE team=7 AND id=2")

	// A foreign-key definition must wait even if a competing administrator
	// disables validation on the child ALTER/CREATE session.
	verifyMySQLTransferDeleteTopologyLock(t, writer, admin, req, expected,
		"CREATE TABLE "+child+" (team int, id bigint, "+dependency+") ENGINE=InnoDB")
	catalogExec(t, admin, "DROP TABLE "+child, "CREATE TABLE "+child+" (team int, id bigint) ENGINE=InnoDB")
	verifyMySQLTransferDeleteTopologyLock(t, writer, admin, req, expected,
		"ALTER TABLE "+child+" ADD "+dependency)
	catalogExec(t, admin, "DROP TABLE "+child)
	for _, action := range []string{"CASCADE", "SET NULL", "RESTRICT"} {
		catalogExec(t, admin, "CREATE TABLE "+child+" (team int, id bigint, FOREIGN KEY (team,id) REFERENCES "+toSQL+
			" (team,id) ON DELETE "+action+") ENGINE=InnoDB", "INSERT INTO "+child+" VALUES (7,2)")
		var ignored int
		if err := writer.QueryRow("SELECT count(*) FROM " + child).Scan(&ignored); err == nil {
			t.Fatal("hidden foreign-key child is visible through target account")
		}
		blocked := snapshot(dst, to)
		if blocked.DeletionSupported {
			t.Fatalf("target advertised deletion support despite a hidden ON DELETE %s dependency", action)
		}
		input.TargetLayout = blocked.LayoutRevision
		assertIssue(t, executeNativeDataTransfer(context.Background(), req), "delete_dependencies")
		t.Run("managed SQL delete refuses hidden "+action, func(t *testing.T) {
			verifyClassifiedMySQLDeleteSQL(t, dst, to, "2", false)
			assertOriginalMySQLDeleteRows(t, rows(snapshot(dst, to)), destination)
		})
		var children int
		if err := admin.QueryRow("SELECT count(*) FROM " + child + " WHERE team=7 AND id=2").Scan(&children); err != nil || children != 1 {
			t.Fatalf("rejected transfer changed the hidden child: %d (%v)", children, err)
		}
		catalogExec(t, admin, "DROP TABLE "+child)
	}
	if caseMode == 0 {
		// Case-sensitive servers can have another physical target with the
		// same folded spelling. Its dependencies must not block our table.
		other := qualified("mysql", object{Schema: dst.Database, Name: strings.ToLower(to.Name)})
		catalogExec(t, admin, "CREATE TABLE "+other+" LIKE "+toSQL,
			"CREATE TABLE "+child+" (team int, id bigint, FOREIGN KEY (team,id) REFERENCES "+other+
				" (team,id) ON DELETE CASCADE) ENGINE=InnoDB")
	}
	eligible := snapshot(dst, to)
	if !eligible.DeletionSupported {
		t.Fatal("removing the exact target's inbound dependencies did not restore deletion support")
	}
	input.TargetLayout = eligible.LayoutRevision
	applied := executeNativeDataTransfer(context.Background(), req)
	if applied.NativeDataTransfer == nil || applied.NativeDataTransfer.Rows != 3 || applied.NativeDataTransferIssue != nil {
		t.Fatalf("mixed insert/update/delete failed: %+v", applied.NativeDataTransferIssue)
	}
	after := rows(snapshot(dst, to))
	if len(after) != len(destination) || after["7/2"].Revision != "" || after["7/1"].Revision != changeFrom.Revision ||
		after["7/3"].Revision != insert.Revision || after["9/2"].Revision != destination["9/2"].Revision ||
		after["7/5"].Revision != destination["7/5"].Revision {
		t.Fatal("mixed transfer did not preserve exact composite identity and unaffected rows")
	}
}

func verifyClassifiedMySQLDeleteSQL(t *testing.T, target source, table object, id string, allowed bool) {
	t.Helper()
	const environment = "development"
	path := filepath.Join(t.TempDir(), "database-policy.json")
	t.Setenv("DATAFLECT_DATABASE_POLICY", path)
	putDatabasePolicy(t, path, fixtureClassifiedDatabasePolicy(t, target, environment))
	readonly := target
	readonly.ReadOnly = true
	statement := "DELETE FROM " + qualified("mysql", table) + " WHERE team = 7 AND id = " + id
	input := &nativeSQLWriteRequest{Environment: environment}
	review := executeNativeSQLWrite(context.Background(), request{Operation: nativeSQLWriteReview, SQL: statement, Source: readonly, NativeSQLWrite: input})
	if review.NativeSQLWrite == nil || review.NativeSQLWrite.MatchedRows == nil || *review.NativeSQLWrite.MatchedRows != 1 || !validNativeTransferDigest(review.NativeSQLWrite.Digest) {
		t.Fatalf("read-only managed SQL DELETE review failed: %+v", review.NativeSQLWriteIssue)
	}
	input.Digest = review.NativeSQLWrite.Digest
	result := executeNativeSQLWrite(context.Background(), request{Operation: nativeSQLWriteApply, SQL: statement, Source: target, NativeSQLWrite: input})
	if allowed {
		if result.PolicyDenied || result.ChangeOutcomeUnknown || result.NativeSQLWrite == nil || result.NativeSQLWrite.Rows == nil || *result.NativeSQLWrite.Rows != 1 {
			t.Fatalf("managed SQL DELETE did not confirm exactly one row: %+v", result.NativeSQLWriteIssue)
		}
	} else if !result.PolicyDenied || result.ChangeOutcomeUnknown || result.NativeSQLWrite != nil {
		t.Fatalf("managed SQL DELETE should be denied before dispatch: %+v", result.NativeSQLWriteIssue)
	}
}

func assertOriginalMySQLDeleteRows(t *testing.T, current, original map[string]nativeDataRow) {
	t.Helper()
	if len(current) != len(original) {
		t.Fatal("rejected batch changed destination count")
	}
	for key, before := range original {
		if current[key].Revision != before.Revision {
			t.Fatalf("rejected batch changed original key %s", key)
		}
	}
}

func verifyMariaDBTransferDeleteTopologyRace(t *testing.T, writer, admin *sql.DB, req request, lockingRead string, statements ...string) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	target, err := writer.BeginTx(ctx, &sql.TxOptions{Isolation: sql.LevelRepeatableRead})
	if err != nil {
		t.Fatal(err)
	}
	defer target.Rollback()
	if _, err := lockNativeImportTarget(ctx, target, request{Operation: nativeImportApply, Source: req.Source, Object: req.Object}); err != nil {
		t.Fatal(err)
	}
	if _, err := target.ExecContext(ctx, lockingRead); err != nil {
		t.Fatal(err)
	}
	ddl, err := admin.Conn(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer ddl.Close()
	if _, err := ddl.ExecContext(ctx, "SET SESSION foreign_key_checks=0, lock_wait_timeout=1"); err != nil {
		t.Fatal(err)
	}
	defer ddl.ExecContext(context.Background(), "SET SESSION foreign_key_checks=DEFAULT, lock_wait_timeout=DEFAULT")
	for _, statement := range statements {
		if _, err := ddl.ExecContext(ctx, statement); err != nil {
			t.Fatalf("expected incoming foreign-key DDL to finish while MariaDB held the target lock: %v", err)
		}
	}
}

func verifyMySQLTransferDeleteTopologyLock(t *testing.T, writer, admin *sql.DB, req request, lockRows, statement string) {
	t.Helper()
	ctx, cancel := context.WithTimeout(context.Background(), 12*time.Second)
	defer cancel()
	target, err := writer.BeginTx(ctx, &sql.TxOptions{Isolation: sql.LevelRepeatableRead})
	if err != nil {
		t.Fatal(err)
	}
	defer target.Rollback()
	_, err = lockNativeImportTarget(ctx, target, request{Operation: nativeImportApply, Source: req.Source, Object: req.Object})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := target.ExecContext(ctx, lockRows); err != nil {
		t.Fatal(err)
	}
	if err := verifyNativeTransferDelete(ctx, target, "mysql", req.Object); err != nil {
		t.Fatal(err)
	}
	ddl, err := admin.Conn(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer ddl.Close()
	if _, err := ddl.ExecContext(ctx, "SET SESSION foreign_key_checks=0"); err != nil {
		t.Fatal(err)
	}
	defer ddl.ExecContext(ctx, "SET SESSION foreign_key_checks=1")
	finished := make(chan error, 1)
	go func() {
		_, err := ddl.ExecContext(ctx, statement)
		finished <- err
	}()
	deadline := time.Now().Add(4 * time.Second)
	for {
		select {
		case err := <-finished:
			t.Fatalf("inbound FK DDL finished while the transfer held its target lock: %v", err)
		default:
		}
		var blocked bool
		err := admin.QueryRowContext(ctx, `SELECT EXISTS(SELECT 1 FROM INFORMATION_SCHEMA.PROCESSLIST
			WHERE BINARY INFO=BINARY ? AND LOWER(STATE) LIKE '%lock%')`, statement).Scan(&blocked)
		if err != nil {
			t.Fatal(err)
		}
		if blocked {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("inbound FK DDL did not wait on a metadata lock")
		}
		time.Sleep(20 * time.Millisecond)
	}
	if err := target.Rollback(); err != nil {
		t.Fatal(err)
	}
	if err := <-finished; err != nil {
		t.Fatalf("incoming FK DDL failed after the transfer released its target lock: %v", err)
	}
}
