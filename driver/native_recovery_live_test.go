package main

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/binary"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/stdlib"
)

const recoveryFixturePrefix = "DATAFLECT_TEST_NATIVE_PG_RECOVERY_"

func recoveryFixtureSource(t *testing.T, role string, readOnly bool) source {
	t.Helper()
	if os.Getenv(recoveryFixturePrefix+"SOURCE") == "" {
		t.Skip("requires the disposable PostgreSQL recovery TLS fixture")
	}
	parts := strings.Fields(os.Getenv(recoveryFixturePrefix + role))
	if len(parts) != 2 {
		t.Fatalf("missing recovery fixture address for %s", role)
	}
	user, network, ok := strings.Cut(parts[0], "@")
	host, port, hasPort := strings.Cut(network, ":")
	if !ok || !hasPort || host != "127.0.0.1" || user == "" || !strings.HasPrefix(parts[1], "recovery_") {
		t.Fatalf("refusing unexpected recovery fixture scope for %s", role)
	}
	ca, err := os.ReadFile(os.Getenv(recoveryFixturePrefix + "CA"))
	if err != nil {
		t.Fatal(err)
	}
	passwordRole := role
	if role == "OCCUPIED" {
		passwordRole = "TARGET"
	}
	password := os.Getenv(recoveryFixturePrefix + passwordRole + "_PASSWORD")
	if password == "" {
		t.Fatalf("no password for recovery fixture role %s", role)
	}
	return source{Engine: "postgres", Host: host, Port: parseTestPort(t, port), Database: parts[1], User: user,
		Password: password, CACertificatePEM: string(ca), ReadOnly: readOnly}
}

func recoveryQuery[T any](t *testing.T, ctx context.Context, db *sql.DB, query string, arguments ...any) T {
	t.Helper()
	var value T
	if err := db.QueryRowContext(ctx, query, arguments...).Scan(&value); err != nil {
		t.Fatalf("querying recovery fixtures: %v", err)
	}
	return value
}

func recoverySnapshot(t *testing.T, ctx context.Context, db *sql.DB) string {
	t.Helper()
	const query = `
	SELECT json_build_object(
		'events', (SELECT json_agg(json_build_array(tenant_id,event_id,account_id,
			CASE WHEN length(label)<100 THEN label END, length(label), md5(label), note,
			encode(payload,'hex'), amount::text, sequence_id, label_chars)
			ORDER BY tenant_id,event_id) FROM recovery_lab.events),
		'accounts', (SELECT json_agg(json_build_array(tenant_id,account_id,code)
			ORDER BY tenant_id,account_id) FROM recovery_lab.accounts),
		'constraints', (SELECT json_agg(json_build_array(conname,pg_get_constraintdef(oid)) ORDER BY conname)
			FROM pg_constraint WHERE connamespace='recovery_lab'::regnamespace),
		'index', pg_get_indexdef('recovery_lab.recovery_event_label'::regclass),
		'view', pg_get_viewdef('recovery_lab.visible_events'::regclass),
		'sequence', (SELECT json_build_array(start_value,increment_by,last_value)
			FROM pg_sequences WHERE schemaname='recovery_lab' AND sequencename='events_sequence_id_seq'),
		'generated', (SELECT json_agg(json_build_array(column_name,is_generated,generation_expression,is_identity,identity_generation)
			ORDER BY ordinal_position) FROM information_schema.columns WHERE table_schema='recovery_lab' AND table_name='events')
	)::text`
	return recoveryQuery[string](t, ctx, db, query)
}

func TestLivePostgresRecoveryRestoresOnlyFreshDatabase(t *testing.T) {
	backupSource := recoveryFixtureSource(t, "SOURCE", true)
	reviewSource := recoveryFixtureSource(t, "MAINTENANCE", true)
	occupied := recoveryFixtureSource(t, "OCCUPIED", true)
	destination := os.Getenv(recoveryFixturePrefix + "NEW_DATABASE")
	badDestination := os.Getenv(recoveryFixturePrefix + "NEW_CORRUPT_DATABASE")
	if destination != "recovery_created" || badDestination != "recovery_bad_archive" {
		t.Fatal("recovery fixture database names have changed")
	}
	policyPath := filepath.Join(t.TempDir(), "policy.json")
	if err := os.WriteFile(policyPath, []byte(`{"version":1,"allowed_write_environments":["development"]}`), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("DATAFLECT_DATABASE_POLICY", policyPath)
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()

	sourceDB := catalogConnection(t, backupSource)
	maintenanceDB := catalogConnection(t, reviewSource)
	occupiedDB := catalogConnection(t, occupied)
	if recoveryQuery[bool](t, ctx, sourceDB, "SELECT has_table_privilege('recovery_lab.events','INSERT')") {
		t.Fatal("backup login unexpectedly has INSERT")
	}
	if !recoveryQuery[bool](t, ctx, maintenanceDB, "SELECT rolcreatedb AND NOT rolsuper FROM pg_roles WHERE rolname=current_user") {
		t.Fatal("restore must run as a non-superuser CREATEDB login")
	}
	isDatabase := func(name string) bool {
		return recoveryQuery[bool](t, ctx, maintenanceDB, "SELECT EXISTS (SELECT FROM pg_database WHERE datname=$1)", name)
	}
	if isDatabase(destination) || isDatabase(badDestination) {
		t.Fatal("recovery destinations must not exist")
	}
	before := recoverySnapshot(t, ctx, sourceDB)
	normalized := strings.ReplaceAll(before, " ", "")
	for _, field := range []string{"çağrı 🌊", "東京", "00ff80", "1234567890123456789012345.12345678901234567890", "[101,7,122]"} {
		if !strings.Contains(normalized, strings.ReplaceAll(field, " ", "")) {
			t.Fatalf("missing fixture evidence %q", field)
		}
	}

	var data bytes.Buffer
	backup, err := writePostgresBackup(ctx, backupSource, &data)
	if err != nil || backup == nil || !backup.Verified || backup.Bytes != int64(data.Len()) || !bytes.HasPrefix(data.Bytes(), []byte("PGDMP")) {
		t.Fatalf("verified custom backup was not produced: %v", err)
	}
	if _, err := reviewPostgresRestore(ctx, reviewSource, bytes.NewReader(data.Bytes()), occupied.Database, "development"); !errors.Is(err, errPostgresRestoreOccupied) {
		t.Fatalf("existing target was not rejected before restoration: %v", err)
	}
	if recoveryQuery[string](t, ctx, occupiedDB, "SELECT note FROM public.occupied WHERE id=1") != "keep me" {
		t.Fatal("occupied target was modified")
	}
	truncated := data.Bytes()[:data.Len()/2]
	if _, err := reviewPostgresRestore(ctx, reviewSource, bytes.NewReader(truncated), badDestination, "development"); !errors.Is(err, errPostgresRestoreArchive) {
		t.Fatalf("truncated custom archive was not rejected: %v", err)
	}
	if isDatabase(badDestination) {
		t.Fatal("review of invalid archive created a database")
	}

	review, err := reviewPostgresRestore(ctx, reviewSource, bytes.NewReader(data.Bytes()), destination, "development")
	if err != nil || review.Destination != destination || review.Environment != "development" || review.Bytes != backup.Bytes || review.Objects == 0 || review.Digest == "" {
		t.Fatalf("archive review is missing its verified scope: %v", err)
	}
	if isDatabase(destination) {
		t.Fatal("review wrote to PostgreSQL")
	}
	applySource := reviewSource
	applySource.ReadOnly = false
	modified := append(bytes.Clone(data.Bytes()), 0x10)
	failed, err := restorePostgresBackup(ctx, applySource, bytes.NewReader(modified), review)
	if err == nil || failed.Outcome != postgresRestoreBeforeCreation || isDatabase(destination) {
		t.Fatalf("different artifact entered a previously reviewed restore: %v", err)
	}

	result, err := restorePostgresBackup(ctx, applySource, bytes.NewReader(data.Bytes()), review)
	if err != nil || result.Outcome != postgresRestoreRestored || result.Objects == 0 {
		t.Fatalf("reviewed restore did not complete: %v", err)
	}
	target := reviewSource
	target.Database = destination
	targetDB := catalogConnection(t, target)
	if actual := recoverySnapshot(t, ctx, targetDB); before != actual {
		t.Fatal("restored schema, typed values, sequence or constraints differ from source")
	}
	if recoveryQuery[bool](t, ctx, targetDB, "SELECT has_database_privilege('recovery_reader',current_database(),'CONNECT')") {
		t.Fatal("new database granted CONNECT publicly")
	}
	if owner := recoveryQuery[string](t, ctx, targetDB, "SELECT tableowner FROM pg_tables WHERE schemaname='recovery_lab' AND tablename='events'"); owner != applySource.User {
		t.Fatalf("restored table has unexpected owner %q", owner)
	}
	if result, err := restorePostgresBackup(ctx, applySource, bytes.NewReader(data.Bytes()), review); !errors.Is(err, errPostgresRestoreOccupied) || result.Outcome != postgresRestoreBeforeCreation {
		t.Fatalf("replaying a successful restore touched the now-occupied target: %v", err)
	}
}

func TestLivePostgresRecoveryBackupCancellationLeavesNoOutput(t *testing.T) {
	config := recoveryFixtureSource(t, "SOURCE", true)
	socket := os.Getenv(recoveryFixturePrefix + "SOCKET")
	if !filepath.IsAbs(socket) || filepath.Dir(os.Getenv(recoveryFixturePrefix+"ROOT")) != socket {
		t.Fatal("a disposable recovery fixture Unix socket is required")
	}
	adminConfig, err := pgx.ParseConfig("dbname=recovery_source user=recovery_fixture_admin sslmode=disable")
	if err != nil {
		t.Fatal(err)
	}
	adminConfig.Host, adminConfig.Port = socket, config.Port
	admin := stdlib.OpenDB(*adminConfig)
	defer admin.Close()
	adminCtx, stop := context.WithTimeout(context.Background(), 7*time.Second)
	defer stop()
	lock, err := admin.BeginTx(adminCtx, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer lock.Rollback()
	if _, err := lock.ExecContext(adminCtx, "LOCK TABLE recovery_lab.accounts, recovery_lab.events IN ACCESS EXCLUSIVE MODE"); err != nil {
		t.Fatal(err)
	}

	probeCtx, cancel := context.WithCancel(adminCtx)
	defer cancel()
	type cancelledBackup struct {
		report *backupResult
		output int
		err    error
	}
	result := make(chan cancelledBackup, 1)
	go func() {
		var output bytes.Buffer
		report, err := writePostgresBackup(probeCtx, config, &output)
		result <- cancelledBackup{report, output.Len(), err}
	}()
	const waiting = `SELECT EXISTS (
		SELECT FROM pg_locks WHERE relation='recovery_lab.accounts'::regclass
		AND mode='AccessShareLock' AND NOT granted)`
	poll := time.NewTicker(15 * time.Millisecond)
	defer poll.Stop()
	for !recoveryQuery[bool](t, adminCtx, admin, waiting) {
		select {
		case response := <-result:
			t.Fatalf("backup finished before its lock was observed: %v", response.err)
		case <-adminCtx.Done():
			t.Fatal("backup did not block on the fixture table")
		case <-poll.C:
		}
	}

	cancel()
	select {
	case response := <-result:
		if !errors.Is(response.err, context.Canceled) || response.output != 0 || response.report != nil {
			t.Fatalf("cancelled backup returned an archive or receipt: %+v", response)
		}
	case <-adminCtx.Done():
		t.Fatal("backup did not stop after cancellation")
	}
}

func TestLivePostgresRecoveryRestoreWireScopes(t *testing.T) {
	backupSource := recoveryFixtureSource(t, "SOURCE", true)
	maintenance := recoveryFixtureSource(t, "MAINTENANCE", true)
	other := os.Getenv(recoveryFixturePrefix + "OTHER_MAINTENANCE")
	destination := os.Getenv(recoveryFixturePrefix + "NEW_WIRE_DATABASE")
	wrongDestination := os.Getenv(recoveryFixturePrefix + "NEW_CORRUPT_DATABASE")
	if other != "recovery_other_maintenance" || destination != "recovery_wire" || wrongDestination != "recovery_bad_archive" {
		t.Fatal("use the disposable framed restore fixture")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()
	policyFile := filepath.Join(t.TempDir(), "policy.json")
	t.Setenv("DATAFLECT_DATABASE_POLICY", policyFile)
	setPolicy := func(targetEnvironment string) {
		t.Helper()
		endpoint := func(database, environment string) map[string]any {
			return map[string]any{
				"engine": maintenance.Engine, "host": maintenance.Host, "port": maintenance.Port,
				"database": database, "environment": environment,
			}
		}
		policy := map[string]any{
			"version": 2, "allowed_write_environments": []string{"development"},
			"endpoints": []map[string]any{
				endpoint(maintenance.Database, "development"), endpoint(other, "development"),
				endpoint(destination, targetEnvironment), endpoint(wrongDestination, "development"),
			},
		}
		encoded, err := json.Marshal(policy)
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(policyFile, encoded, 0o600); err != nil {
			t.Fatal(err)
		}
	}

	var archive bytes.Buffer
	if _, err := writePostgresBackup(ctx, backupSource, &archive); err != nil {
		t.Fatal(err)
	}
	request := func(operation string, connection source, target string, reviewed *postgresRestoreReview) nativePostgresRestoreReply {
		t.Helper()
		metadata, err := json.Marshal(struct {
			Operation   string                 `json:"operation"`
			Source      source                 `json:"source"`
			Destination string                 `json:"destination"`
			Environment string                 `json:"environment"`
			Review      *postgresRestoreReview `json:"review,omitempty"`
		}{operation, connection, target, "development", reviewed})
		if err != nil {
			t.Fatal(err)
		}
		var framed bytes.Buffer
		if err := binary.Write(&framed, binary.BigEndian, uint32(len(metadata))); err != nil {
			t.Fatal(err)
		}
		framed.Write(metadata)
		framed.Write(archive.Bytes())
		return getNativeServerRestoreReply(ctx, &framed, "postgres")
	}
	db := catalogConnection(t, maintenance)
	blocked := func(reply nativePostgresRestoreReply, code string) {
		t.Helper()
		if reply.Issue == nil || reply.Issue.Code != code || reply.Issue.Outcome != postgresRestoreBeforeCreation || reply.Review != nil || reply.Result != nil {
			t.Fatalf("expected framed issue %s before creation, got %+v", code, reply.Issue)
		}
		for _, name := range []string{destination, wrongDestination} {
			if recoveryQuery[bool](t, ctx, db, "SELECT EXISTS (SELECT FROM pg_database WHERE datname=$1)", name) {
				t.Fatalf("rejected request created %q", name)
			}
		}
	}

	setPolicy("development")
	reply := request(nativePostgresRestoreReview, maintenance, destination, nil)
	if reply.Review == nil || reply.Issue != nil || reply.Review.Bytes != int64(archive.Len()) || reply.Review.Objects == 0 {
		t.Fatalf("missing framed review: %+v", reply.Issue)
	}
	approved := reply.Review

	setPolicy("production")
	maintenance.ReadOnly = false
	blocked(request(nativePostgresRestoreApply, maintenance, destination, approved), "policy_denied")
	setPolicy("development")

	changedMaintenance := maintenance
	changedMaintenance.Database = other
	blocked(request(nativePostgresRestoreApply, changedMaintenance, destination, approved), "review_changed")

	tampered := *approved
	tampered.Destination = wrongDestination
	blocked(request(nativePostgresRestoreApply, maintenance, wrongDestination, &tampered), "review_changed")

	finished := request(nativePostgresRestoreApply, maintenance, destination, approved)
	if finished.Result == nil || finished.Result.Outcome != postgresRestoreRestored || finished.Result.Objects == 0 || finished.Issue != nil {
		t.Fatalf("exact bound scope failed framed restore: %+v", finished.Issue)
	}
	maintenance.Database = destination
	maintenance.ReadOnly = true
	sourceDB, targetDB := catalogConnection(t, backupSource), catalogConnection(t, maintenance)
	if recoverySnapshot(t, ctx, sourceDB) != recoverySnapshot(t, ctx, targetDB) {
		t.Fatal("framed restore did not preserve source schema and data")
	}
}
