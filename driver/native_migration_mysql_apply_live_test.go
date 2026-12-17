package main

import (
	"context"
	"database/sql"
	"encoding/json"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	"github.com/go-sql-driver/mysql"
)

func TestLiveNativeMySQLMigrationApply(t *testing.T) {
	script := os.Getenv("DATAFLECT_TEST_NATIVE_MYSQL_SCHEMA_APPLY_SCRIPT")
	if script == "" {
		t.Skip("requires scripts/test-native-mysql-schema-apply.sh")
	}
	state := os.Getenv("DATAFLECT_STATE_DIR")
	socket := os.Getenv("DATAFLECT_TEST_NATIVE_MYSQL_RECOVERY_SOCKET")
	root := filepath.Dir(socket)
	if !filepath.IsAbs(root) || !strings.HasPrefix(filepath.Base(root), "cydbrm.") || filepath.Base(socket) != "mysql.sock" ||
		state != filepath.Join(root, "state") {
		t.Fatal("expected disposable MySQL fixture")
	}
	if info, err := os.Stat(socket); err != nil || info.Mode()&os.ModeSocket == 0 {
		t.Fatal("expected live fixture socket")
	}

	ca, err := os.ReadFile(os.Getenv("DATAFLECT_TEST_NATIVE_MYSQL_SCHEMA_APPLY_CA"))
	if err != nil {
		t.Fatal(err)
	}
	config := func(side, user, database string) source {
		t.Helper()
		key := "DATAFLECT_TEST_NATIVE_MYSQL_SCHEMA_APPLY_" + side
		address, ok := strings.CutPrefix(os.Getenv(key), user+"@")
		hostPort, db, separated := strings.Cut(address, " ")
		host, port, err := net.SplitHostPort(hostPort)
		if !ok || !separated || err != nil || host != "127.0.0.1" || db != database || os.Getenv(key+"_PASSWORD") == "" {
			t.Fatal("invalid disposable fixture endpoint")
		}
		return source{
			Engine: "mysql", Host: host, Port: parseTestPort(t, port), User: user, Database: database,
			Password: os.Getenv(key + "_PASSWORD"), CACertificatePEM: string(ca), ReadOnly: true,
		}
	}
	desired := config("SOURCE", "migration_reader", "cmp_source")
	target := config("TARGET", "migration_writer", "cmp_target")
	limited := target
	limited.User = "migration_limited"
	limited.Password = os.Getenv("DATAFLECT_TEST_NATIVE_MYSQL_SCHEMA_APPLY_LIMITED_PASSWORD")
	if limited.Password == "" {
		t.Fatal("expected restricted fixture account")
	}

	adminConfig := mysql.NewConfig()
	adminConfig.User, adminConfig.Net, adminConfig.Addr, adminConfig.DBName = "root", "unix", socket, target.Database
	admin, err := sql.Open("mysql", adminConfig.FormatDSN())
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { admin.Close() })
	ctx, stop := context.WithTimeout(context.Background(), 45*time.Second)
	defer stop()
	sourceDB := catalogConnection(t, desired)
	targetDB := catalogConnection(t, target)
	readTable := func(db *sql.DB, name string) catalogTable {
		t.Helper()
		snapshot, err := readNativeSchemaSnapshot(ctx, db, "mysql", name)
		if err != nil || snapshot == nil || snapshot.ScopeComplete == nil || !*snapshot.ScopeComplete {
			t.Fatalf("complete fixture snapshot unavailable: %v", err)
		}
		return catalogTableNamed(t, snapshot, name, "items")
	}

	policyPath := filepath.Join(t.TempDir(), "policy.json")
	t.Setenv("DATAFLECT_DATABASE_POLICY", policyPath)
	policy := func(allowed string) {
		t.Helper()
		if err := os.WriteFile(policyPath, []byte(`{"version":1,"allowed_write_environments":`+allowed+`}`), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	policy(`["staging"]`)

	createRequest := func(columns ...string) nativeMigrationRequest {
		t.Helper()
		left, right := readTable(sourceDB, desired.Database), readTable(targetDB, target.Database)
		if left.MigrationAppend == nil || right.MigrationAppend == nil {
			t.Fatal("fixture did not produce append proofs")
		}
		if len(columns) == 0 {
			columns = []string{"tag"}
		}
		result := nativeMigrationRequest{Source: desired, SourceSchema: desired.Database, TargetSchema: target.Database, Environment: "staging"}
		for _, column := range columns {
			result.Steps = append(result.Steps, nativeMigrationStep{
				Table: "items", Column: column, AddType: "int", DataType: "int",
				SourceWitness: nativeMigrationWitness(left.MigrationAppend), TargetWitness: nativeMigrationWitness(right.MigrationAppend),
			})
		}
		return result
	}
	review := func(input nativeMigrationRequest) nativeMigrationRequest {
		t.Helper()
		reply := callMySQLMigrationFixture(t, target, nativeMigrationReview, input)
		statement := "ALTER TABLE `cmp_target`.`items` ADD COLUMN `tag` INT NULL DEFAULT NULL, ALGORITHM=INSTANT;"
		if reply.NativeMigration == nil || !validNativeTransferDigest(reply.NativeMigration.Digest) ||
			!reflect.DeepEqual(reply.NativeMigration.Statements, []string{statement}) {
			t.Fatalf("review did not return the expected typed instant statement: %+v / %+v", reply.NativeMigrationIssue, reply.NativeMigration)
		}
		input.Digest = reply.NativeMigration.Digest
		return input
	}
	write := target
	write.ReadOnly = false
	expectIssue := func(reply response, code string) {
		t.Helper()
		if reply.NativeMigration != nil || reply.NativeMigrationIssue == nil || reply.NativeMigrationIssue.Code != code || reply.ChangeOutcomeUnknown {
			t.Fatalf("expected %s: %+v / %+v", code, reply.NativeMigrationIssue, reply.NativeMigration)
		}
	}
	assertMissing := func() {
		t.Helper()
		var count int
		err := admin.QueryRowContext(ctx, "SELECT COUNT(*) FROM information_schema.COLUMNS WHERE TABLE_SCHEMA='cmp_target' AND COLUMN_NAME IN ('tag','memo')").Scan(&count)
		if err != nil || count != 0 {
			t.Fatalf("unexpected target columns: %d (%v)", count, err)
		}
	}

	atomic := func(t *testing.T) {
		const statement = "ALTER TABLE `cmp_target`.`items` ADD COLUMN `tag` INT NULL DEFAULT NULL, ADD COLUMN `rank_hint` INT NULL DEFAULT NULL, ALGORITHM=INSTANT;"
		columns := func() string {
			t.Helper()
			var names string
			err := admin.QueryRowContext(ctx, `SELECT COALESCE(GROUP_CONCAT(COLUMN_NAME ORDER BY ORDINAL_POSITION),'') FROM information_schema.COLUMNS
				WHERE TABLE_SCHEMA='cmp_target' AND TABLE_NAME='items' AND COLUMN_NAME IN ('tag','rank_hint')`).Scan(&names)
			if err != nil {
				t.Fatal(err)
			}
			return names
		}
		expectMissing := func() {
			t.Helper()
			if got := columns(); got != "" {
				t.Fatalf("migration unexpectedly left target columns: %q", got)
			}
		}
		expectRefusal := func(reply response, code string) {
			t.Helper()
			if reply.NativeMigration != nil || reply.NativeMigrationIssue == nil ||
				reply.NativeMigrationIssue.Code != code || reply.ChangeOutcomeUnknown {
				t.Fatalf("expected known %s: %+v / %+v", code, reply.NativeMigrationIssue, reply.NativeMigration)
			}
			expectMissing()
		}
		reviewAll := func(endpoint source) nativeMigrationRequest {
			t.Helper()
			pending := createRequest("tag", "rank_hint")
			got := callMySQLMigrationFixture(t, endpoint, nativeMigrationReview, pending)
			if got.NativeMigration == nil || !validNativeTransferDigest(got.NativeMigration.Digest) ||
				!reflect.DeepEqual(got.NativeMigration.Statements, []string{statement}) || got.ChangeOutcomeUnknown {
				t.Fatalf("review did not produce one exact two-column statement: %+v / %+v", got.NativeMigrationIssue, got.NativeMigration)
			}
			pending.Digest = got.NativeMigration.Digest
			expectMissing()
			return pending
		}
		assertResult := func() {
			t.Helper()
			if got := columns(); got != "tag,rank_hint" {
				t.Fatalf("combined ALTER did not append both columns in exact order: %q", got)
			}
			var rowCount, nullCount int
			var labels string
			err := admin.QueryRowContext(ctx, `SELECT COUNT(*), SUM(tag IS NULL AND rank_hint IS NULL),
				GROUP_CONCAT(label ORDER BY id SEPARATOR '|') FROM cmp_target.items`).Scan(&rowCount, &nullCount, &labels)
			if err != nil || rowCount != 2 || nullCount != 2 || labels != "keep me|preserve me" {
				t.Fatalf("atomic append did not preserve prior rows and NULL values: %d %d %q (%v)", rowCount, nullCount, labels, err)
			}
		}

		// Even a compatible first change cannot be reviewed in isolation.
		for _, ordered := range [][]string{{"tag"}, {"rank_hint", "tag"}} {
			expectRefusal(callMySQLMigrationFixture(t, target, nativeMigrationReview, createRequest(ordered...)), "unsupported_plan")
		}
		catalogExec(t, admin, "ALTER TABLE cmp_source.items MODIFY COLUMN rank_hint BIGINT NULL DEFAULT NULL")
		expectRefusal(callMySQLMigrationFixture(t, target, nativeMigrationReview, createRequest("tag", "rank_hint")), "unsupported_plan")
		catalogExec(t, admin, "ALTER TABLE cmp_source.items MODIFY COLUMN rank_hint INT NULL DEFAULT NULL")

		pending := reviewAll(target)
		catalogExec(t, admin, "ALTER TABLE cmp_target.items ALTER COLUMN id SET DEFAULT -987")
		expectRefusal(callMySQLMigrationFixture(t, write, nativeMigrationApply, pending), "stale")
		catalogExec(t, admin, "ALTER TABLE cmp_target.items ALTER COLUMN id DROP DEFAULT")
		pending = reviewAll(target)
		applied := callMySQLMigrationFixture(t, write, nativeMigrationApply, pending)
		if applied.NativeMigration == nil || applied.NativeMigration.Applied != 2 || applied.NativeMigrationIssue != nil || applied.ChangeOutcomeUnknown {
			t.Fatalf("combined ALTER did not report two applied columns: %+v / %+v", applied.NativeMigrationIssue, applied.NativeMigration)
		}
		assertResult()
		replay := callMySQLMigrationFixture(t, write, nativeMigrationApply, pending)
		if replay.NativeMigration != nil || replay.NativeMigrationIssue == nil ||
			replay.NativeMigrationIssue.Code != "stale" || replay.ChangeOutcomeUnknown {
			t.Fatalf("combined receipt replay was not rejected as stale: %+v", replay.NativeMigrationIssue)
		}
		assertResult()

		t.Run("lost acknowledgement", func(t *testing.T) {
			catalogExec(t, admin, "ALTER TABLE cmp_target.items DROP COLUMN tag, DROP COLUMN rank_hint, ALGORITHM=INSTANT")
			relay := startMySQLMigrationReplyLossRelay(t, target, root)
			relayed := target
			relayed.Port = relay.port
			pending := reviewAll(relayed)
			relayed.ReadOnly = false
			result := callMySQLMigrationFixture(t, relayed, nativeMigrationApply, pending)
			if result.NativeMigration != nil || result.NativeMigrationIssue == nil ||
				result.NativeMigrationIssue.Code != "commit_unconfirmed" || !result.ChangeOutcomeUnknown {
				t.Fatalf("lost combined ALTER acknowledgement did not report an unconfirmed commit: %+v", result.NativeMigrationIssue)
			}
			if relay.acknowledged.Load() != 1 || relay.requests.Load() != 1 {
				t.Fatalf("expected one sent and acknowledged combined ALTER, got %d sent and %d acknowledged", relay.requests.Load(), relay.acknowledged.Load())
			}
			assertResult()
		})
	}
	if os.Getenv("DATAFLECT_TEST_NATIVE_MYSQL_SCHEMA_APPLY_MULTI") == "1" {
		t.Run("atomic same-table suffix", atomic)
		return
	}

	input := createRequest()
	expectIssue(callMySQLMigrationFixture(t, limited, nativeMigrationReview, input), "requires_review_privileges")
	approved := review(input)
	policy("[]")
	denied := callMySQLMigrationFixture(t, write, nativeMigrationApply, approved)
	if !denied.PolicyDenied || denied.NativeMigration != nil || denied.ChangeOutcomeUnknown {
		t.Fatalf("revoked policy returned unexpected result: %+v", denied.NativeMigrationIssue)
	}
	assertMissing()
	policy(`["staging"]`)

	// A queued external ALTER takes the table first when the third session
	// releases the read lock. The previously approved write must see its DDL.
	if err := queueMySQLMigrationFixtureAlter(ctx, admin, func() response {
		return callMySQLMigrationFixture(t, write, nativeMigrationApply, approved)
	}, func(reply response) { expectIssue(reply, "stale") }); err != nil {
		t.Fatal(err)
	}
	assertMissing()
	catalogExec(t, admin, "ALTER TABLE cmp_target.items ALTER COLUMN id DROP DEFAULT")

	approved = review(createRequest())
	old := readTable(targetDB, target.Database).MigrationAppend
	catalogExec(t, admin,
		"CREATE TABLE cmp_target.replacement LIKE cmp_target.items",
		"INSERT INTO cmp_target.replacement SELECT * FROM cmp_target.items",
		"RENAME TABLE cmp_target.items TO cmp_target.old_items, cmp_target.replacement TO cmp_target.items",
		"DROP TABLE cmp_target.old_items")
	replacement := readTable(targetDB, target.Database).MigrationAppend
	if !reflect.DeepEqual(old, replacement) {
		t.Fatal("replacement table did not preserve the approved declaration")
	}
	expectIssue(callMySQLMigrationFixture(t, write, nativeMigrationApply, approved), "stale")
	assertMissing()

	approved = review(createRequest())
	applied, err := applyWhileMySQLFixtureSourceDDLWaits(ctx, admin, func() response {
		return callMySQLMigrationFixture(t, write, nativeMigrationApply, approved)
	})
	if err != nil {
		t.Fatal(err)
	}
	catalogExec(t, admin, "ALTER TABLE cmp_source.items ALTER COLUMN id DROP DEFAULT")
	if applied.NativeMigrationIssue != nil && applied.NativeMigrationIssue.Code == "lock_unavailable" {
		// Oracle can also queue its target metadata inspection behind the
		// competing source DDL when both schemas share the same server.
		expectIssue(applied, "lock_unavailable")
		assertMissing()
		approved = review(createRequest())
		applied = callMySQLMigrationFixture(t, write, nativeMigrationApply, approved)
	}
	if applied.NativeMigration == nil || applied.NativeMigration.Applied != 1 || applied.ChangeOutcomeUnknown {
		t.Fatalf("approved migration did not apply exactly once: %+v / %+v", applied.NativeMigrationIssue, applied.NativeMigration)
	}
	var rowCount, nullCount int
	var labels string
	err = admin.QueryRowContext(ctx, `SELECT COUNT(*), SUM(tag IS NULL), GROUP_CONCAT(label ORDER BY id SEPARATOR '|') FROM cmp_target.items`).Scan(&rowCount, &nullCount, &labels)
	if err != nil || rowCount != 2 || nullCount != 2 || labels != "keep me|preserve me" {
		t.Fatalf("original rows did not survive the append: %d %d %q (%v)", rowCount, nullCount, labels, err)
	}
	var manual int
	if err := admin.QueryRowContext(ctx, `SELECT COUNT(*) FROM information_schema.COLUMNS WHERE TABLE_SCHEMA='cmp_target' AND COLUMN_NAME='memo'`).Scan(&manual); err != nil || manual != 0 {
		t.Fatalf("manual change was applied: %d (%v)", manual, err)
	}
	expectIssue(callMySQLMigrationFixture(t, write, nativeMigrationApply, approved), "stale")

	t.Run("disconnect after acknowledged ALTER", func(t *testing.T) {
		catalogExec(t, admin, "ALTER TABLE cmp_target.items DROP COLUMN tag, ALGORITHM=INSTANT")
		relay := startMySQLMigrationReplyLossRelay(t, target, root)
		relayed := target
		relayed.Port = relay.port
		pending := createRequest()
		reviewed := callMySQLMigrationFixture(t, relayed, nativeMigrationReview, pending)
		if reviewed.NativeMigration == nil || !validNativeTransferDigest(reviewed.NativeMigration.Digest) {
			t.Fatalf("review through fixture relay failed: %+v", reviewed.NativeMigrationIssue)
		}
		pending.Digest = reviewed.NativeMigration.Digest
		relayed.ReadOnly = false
		result := callMySQLMigrationFixture(t, relayed, nativeMigrationApply, pending)
		if result.NativeMigration != nil || result.NativeMigrationIssue == nil ||
			result.NativeMigrationIssue.Code != "commit_unconfirmed" || !result.ChangeOutcomeUnknown {
			t.Fatalf("missing server acknowledgement did not produce an unconfirmed commit: %+v / %+v",
				result.NativeMigrationIssue, result.NativeMigration)
		}
		if relay.acknowledged.Load() != 1 || relay.requests.Load() != 1 {
			t.Fatalf("expected exactly one server-acknowledged ALTER, sent=%d acknowledged=%d", relay.requests.Load(), relay.acknowledged.Load())
		}
		if err := admin.QueryRowContext(ctx, "SELECT COUNT(*) FROM cmp_target.items WHERE tag IS NULL").Scan(&rowCount); err != nil || rowCount != 2 {
			t.Fatalf("independent connection did not observe the persisted ALTER and preserved rows: %d (%v)", rowCount, err)
		}
	})
	catalogExec(t, admin,
		"ALTER TABLE cmp_target.items DROP COLUMN tag, ALGORITHM=INSTANT",
		"ALTER TABLE cmp_source.items ADD COLUMN rank_hint INT NULL DEFAULT NULL")
	t.Run("atomic same-table suffix", atomic)
}

func callMySQLMigrationFixture(t *testing.T, target source, operation string, input nativeMigrationRequest) response {
	t.Helper()
	wire, err := json.Marshal(request{Operation: operation, Source: target, NativeMigration: &input})
	if err != nil {
		t.Error(err)
		return response{}
	}
	var output strings.Builder
	if status := runDriver([]string{nativeProtocolFlag, operation}, strings.NewReader(string(wire)), &output); status != 0 {
		t.Errorf("native invocation status %d", status)
		return response{}
	}
	contents, ok := strings.CutPrefix(output.String(), nativeProtocolBanner)
	var reply response
	if !ok || json.Unmarshal([]byte(contents), &reply) != nil {
		t.Error("invalid native migration receipt")
		return response{}
	}
	return reply
}

func queueMySQLMigrationFixtureAlter(ctx context.Context, admin *sql.DB, apply func() response, check func(response)) error {
	hold, err := admin.Conn(ctx)
	if err != nil {
		return err
	}
	defer hold.Close()
	if _, err := hold.ExecContext(ctx, "LOCK TABLES cmp_target.items READ"); err != nil {
		return err
	}
	defer hold.ExecContext(context.Background(), "UNLOCK TABLES")
	competing, err := admin.Conn(ctx)
	if err != nil {
		return err
	}
	waitForDDL, cancelDDL := context.WithCancel(ctx)
	defer func() {
		cancelDDL()
		competing.Close()
	}()
	var id int
	if err := competing.QueryRowContext(ctx, "SELECT CONNECTION_ID()").Scan(&id); err != nil {
		return err
	}
	done := make(chan error, 1)
	go func() {
		_, err := competing.ExecContext(waitForDDL, "ALTER TABLE cmp_target.items ALTER COLUMN id SET DEFAULT -987")
		done <- err
	}()
	if err := waitMySQLMigrationFixtureLock(ctx, admin, "ID = ?", id); err != nil {
		return err
	}
	applied := make(chan response, 1)
	go func() { applied <- apply() }()
	if err := waitMySQLMigrationFixtureLock(ctx, admin, "USER = ?", "migration_writer"); err != nil {
		return err
	}
	if _, err := hold.ExecContext(ctx, "UNLOCK TABLES"); err != nil {
		return err
	}
	select {
	case err := <-done:
		if err != nil {
			return err
		}
	case <-ctx.Done():
		return ctx.Err()
	}
	select {
	case reply := <-applied:
		check(reply)
		return nil
	case <-ctx.Done():
		return ctx.Err()
	}
}

func applyWhileMySQLFixtureSourceDDLWaits(ctx context.Context, admin *sql.DB, apply func() response) (response, error) {
	hold, err := admin.Conn(ctx)
	if err != nil {
		return response{}, err
	}
	defer hold.Close()
	if _, err := hold.ExecContext(ctx, "LOCK TABLES cmp_target.items READ"); err != nil {
		return response{}, err
	}
	defer hold.ExecContext(context.Background(), "UNLOCK TABLES")
	pending := make(chan response, 1)
	go func() { pending <- apply() }()
	if err := waitMySQLMigrationFixtureLock(ctx, admin, "USER = ?", "migration_writer"); err != nil {
		return response{}, err
	}
	sourceDDL, err := admin.Conn(ctx)
	if err != nil {
		return response{}, err
	}
	queryCtx, cancel := context.WithCancel(ctx)
	defer func() {
		cancel()
		sourceDDL.Close()
	}()
	var id int
	if err := sourceDDL.QueryRowContext(ctx, "SELECT CONNECTION_ID()").Scan(&id); err != nil {
		return response{}, err
	}
	changed := make(chan error, 1)
	go func() {
		_, err := sourceDDL.ExecContext(queryCtx, "ALTER TABLE cmp_source.items ALTER COLUMN id SET DEFAULT -987")
		changed <- err
	}()
	if err := waitMySQLMigrationFixtureLock(ctx, admin, "ID = ?", id); err != nil {
		return response{}, err
	}
	if _, err := hold.ExecContext(ctx, "UNLOCK TABLES"); err != nil {
		return response{}, err
	}
	select {
	case reply := <-pending:
		select {
		case err := <-changed:
			return reply, err
		case <-ctx.Done():
			return response{}, ctx.Err()
		}
	case <-ctx.Done():
		return response{}, ctx.Err()
	}
}

func waitMySQLMigrationFixtureLock(ctx context.Context, admin *sql.DB, filter string, arg any) error {
	wait, stop := context.WithTimeout(ctx, 3*time.Second)
	defer stop()
	tick := time.NewTicker(10 * time.Millisecond)
	defer tick.Stop()
	query := "SELECT COUNT(*) FROM information_schema.PROCESSLIST WHERE " + filter + " AND LOWER(STATE) LIKE '%metadata lock%'"
	for {
		var count int
		if err := admin.QueryRowContext(wait, query, arg).Scan(&count); err != nil {
			return err
		}
		if count > 0 {
			return nil
		}
		select {
		case <-tick.C:
		case <-wait.Done():
			return fmt.Errorf("expected metadata lock wait for %s: %w", filter, wait.Err())
		}
	}
}
