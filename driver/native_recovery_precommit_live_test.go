package main

import (
	"bytes"
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/stdlib"
)

func TestLivePostgresRecoveryCancelsWithinRestoreTransaction(t *testing.T) {
	const fixtureSource = "recovery_partial_source"
	const destination = "recovery_partial_target"
	reader := recoveryFixtureSource(t, "SOURCE", true)
	maintenance := recoveryFixtureSource(t, "MAINTENANCE", true)
	socket := os.Getenv(recoveryFixturePrefix + "SOCKET")
	if !filepath.IsAbs(socket) || !strings.HasPrefix(filepath.Base(socket), "cydbr.") ||
		filepath.Dir(os.Getenv(recoveryFixturePrefix+"ROOT")) != socket {
		t.Fatal("a disposable recovery fixture Unix socket is required")
	}
	policyPath := filepath.Join(t.TempDir(), "policy.json")
	if err := os.WriteFile(policyPath, []byte(`{"version":1,"allowed_write_environments":["development"]}`), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("DATAFLECT_DATABASE_POLICY", policyPath)
	ctx, stop := context.WithTimeout(context.Background(), 25*time.Second)
	defer stop()

	adminConfig, err := pgx.ParseConfig("dbname=postgres user=recovery_fixture_admin sslmode=disable")
	if err != nil {
		t.Fatal(err)
	}
	adminConfig.Host, adminConfig.Port = socket, reader.Port
	admin := stdlib.OpenDB(*adminConfig)
	defer admin.Close()
	if _, err := admin.ExecContext(ctx, "CREATE DATABASE "+fixtureSource+" OWNER recovery_source_owner"); err != nil {
		t.Fatal(err)
	}
	adminConfig.Database = fixtureSource
	seed := stdlib.OpenDB(*adminConfig)
	defer seed.Close()
	// The guard pauses only on the target and after a first row was loaded.
	if _, err := seed.ExecContext(ctx, `
		REVOKE CONNECT ON DATABASE recovery_partial_source FROM PUBLIC;
		GRANT CONNECT ON DATABASE recovery_partial_source TO recovery_reader;
		CREATE SCHEMA restore_partial_lab AUTHORIZATION recovery_source_owner;
		GRANT CREATE ON SCHEMA public TO recovery_source_owner;
		SET ROLE recovery_source_owner;
		CREATE TABLE public.a_marker (id integer PRIMARY KEY);
		INSERT INTO public.a_marker VALUES (7);
		CREATE FUNCTION restore_partial_lab.pause_restore() RETURNS boolean
		LANGUAGE plpgsql AS $guard$
		BEGIN
			IF pg_catalog.current_database() = 'recovery_partial_target' THEN
				IF NOT EXISTS (SELECT FROM public.a_marker WHERE id = 7) THEN
					RAISE EXCEPTION 'disposable precondition';
				END IF;
				PERFORM pg_catalog.pg_sleep(4);
			END IF;
			RETURN true;
		END;
		$guard$;
		CREATE TABLE restore_partial_lab.z_paused (id integer PRIMARY KEY,
			CHECK (restore_partial_lab.pause_restore()));
		INSERT INTO restore_partial_lab.z_paused VALUES (11);
		RESET ROLE;
		GRANT USAGE ON SCHEMA restore_partial_lab TO recovery_reader;
		GRANT SELECT ON public.a_marker, restore_partial_lab.z_paused TO recovery_reader;
	`); err != nil {
		t.Fatal(err)
	}

	controlDB := catalogConnection(t, maintenance)
	exists := func() bool {
		return recoveryQuery[bool](t, ctx, controlDB, "SELECT EXISTS (SELECT FROM pg_database WHERE datname=$1)", destination)
	}
	if exists() {
		t.Fatal("cancelled restore requires an absent destination")
	}
	reader.Database = fixtureSource
	var archive bytes.Buffer
	if _, err := writePostgresBackup(ctx, reader, &archive); err != nil {
		t.Fatal(err)
	}
	if _, err := reviewPostgresRestore(ctx, reader, bytes.NewReader(archive.Bytes()), destination, "development"); !errors.Is(err, errPostgresRestorePermissions) || exists() {
		t.Fatalf("a reader without CREATEDB must be refused before creating the target: %v", err)
	}
	review, err := reviewPostgresRestore(ctx, maintenance, bytes.NewReader(archive.Bytes()), destination, "development")
	if err != nil || exists() {
		t.Fatalf("restore review should leave the destination absent: %v", err)
	}

	apply := maintenance
	apply.ReadOnly = false
	restoreCtx, cancel := context.WithCancel(ctx)
	defer cancel()
	type completedRestore struct {
		result postgresRestoreResult
		err    error
	}
	completed := make(chan completedRestore, 1)
	go func() {
		result, err := restorePostgresBackup(restoreCtx, apply, bytes.NewReader(archive.Bytes()), review)
		completed <- completedRestore{result, err}
	}()
	poll := time.NewTicker(20 * time.Millisecond)
	defer poll.Stop()
	waitFor := func(query string, args ...any) int {
		t.Helper()
		for {
			if value := recoveryQuery[int](t, ctx, controlDB, query, args...); value != 0 {
				return value
			}
			select {
			case response := <-completed:
				t.Fatalf("restore exited before the transaction could be interrupted: outcome=%q err=%v", response.result.Outcome, response.err)
			case <-ctx.Done():
				t.Fatal("fixture did not reach the required live restore state")
			case <-poll.C:
			}
		}
	}
	pid := waitFor(`SELECT COALESCE((
		SELECT pid FROM pg_stat_activity WHERE datname=$1 AND usename=current_user
		AND application_name='DataflectRestore' AND xact_start IS NOT NULL
		AND wait_event='PgSleep' AND query LIKE 'COPY restore_partial_lab.z_paused%'
	), 0)`, destination)
	cancelledAt := time.Now()
	cancel()
	select {
	case response := <-completed:
		if response.result.Outcome != postgresRestoreUnknown || response.result.Objects != 0 ||
			!errors.Is(response.err, context.Canceled) || nativePostgresRestoreIssueCode(response.err) != "cancelled" {
			t.Fatalf("interrupted restore must report the commit as unknown, got outcome=%q err=%v", response.result.Outcome, response.err)
		}
	case <-ctx.Done():
		t.Fatal("restore utility did not return after cancellation")
	}
	waitFor("SELECT (NOT EXISTS (SELECT FROM pg_stat_activity WHERE pid=$1))::int", pid)
	if !exists() {
		t.Fatal("the newly created database disappeared")
	}
	target := maintenance
	target.Database = destination
	targetDB := catalogConnection(t, target)
	if recoveryQuery[bool](t, ctx, targetDB, `SELECT
		to_regclass('public.a_marker') IS NOT NULL OR to_regnamespace('restore_partial_lab') IS NOT NULL
		OR has_database_privilege('recovery_reader', current_database(), 'CONNECT')`) {
		t.Fatal("interrupted restore left partial objects or exposed the fresh database to the reader")
	}
	sourceDB := catalogConnection(t, reader)
	if recoveryQuery[int](t, ctx, sourceDB, "SELECT id FROM public.a_marker") != 7 ||
		recoveryQuery[int](t, ctx, sourceDB, "SELECT id FROM restore_partial_lab.z_paused") != 11 {
		t.Fatal("interrupted restore changed the source rows")
	}
	t.Logf("independent private empty destination verified %s after cancellation during COPY", time.Since(cancelledAt).Round(time.Millisecond))
}
