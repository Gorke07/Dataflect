package main

import (
	"bytes"
	"context"
	"errors"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"
)

func TestLivePostgresRecoveryLosesAcknowledgementAfterRestoreCommit(t *testing.T) {
	original := recoveryFixtureSource(t, "SOURCE", true)
	maintenance := recoveryFixtureSource(t, "MAINTENANCE", true)
	occupied := recoveryFixtureSource(t, "OCCUPIED", true)
	if runtime.GOOS == "windows" {
		t.Skip("fixture requires the supported PostgreSQL custom archive tools and POSIX shell")
	}
	const destination = "recovery_interrupted"
	directory := t.TempDir()
	policy := filepath.Join(directory, "policy.json")
	if err := os.WriteFile(policy, []byte(`{"version":1,"allowed_write_environments":["development"]}`), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("DATAFLECT_DATABASE_POLICY", policy)
	ctx, stop := context.WithTimeout(context.Background(), 25*time.Second)
	defer stop()

	sourceDB := catalogConnection(t, original)
	controlDB := catalogConnection(t, maintenance)
	occupiedDB := catalogConnection(t, occupied)
	if recoveryQuery[bool](t, ctx, sourceDB, "SELECT has_table_privilege('recovery_lab.events','INSERT')") ||
		!recoveryQuery[bool](t, ctx, controlDB, "SELECT rolcreatedb AND NOT rolsuper FROM pg_roles WHERE rolname=current_user") {
		t.Fatal("expected separate read-only backup and non-superuser restore roles")
	}
	if recoveryQuery[bool](t, ctx, controlDB, "SELECT EXISTS (SELECT FROM pg_database WHERE datname=$1)", destination) {
		t.Fatal("interrupted restore requires its own absent disposable destination")
	}
	before := recoverySnapshot(t, ctx, sourceDB)
	occupiedBefore := recoveryQuery[string](t, ctx, occupiedDB, "SELECT note FROM public.occupied WHERE id=1")

	var archive bytes.Buffer
	if _, err := writePostgresBackup(ctx, original, &archive); err != nil {
		t.Fatal(err)
	}
	review, err := reviewPostgresRestore(ctx, maintenance, bytes.NewReader(archive.Bytes()), destination, "development")
	if err != nil {
		t.Fatal(err)
	}
	tools, err := postgresBackupTools()
	if err != nil {
		t.Fatal(err)
	}

	// Forward every archive verification call. For apply, run the exact
	// underlying utility and suppress its success until the fixture cancels.
	// The notification can only appear after real pg_restore exited zero.
	// exec makes the wait process replace the shell rather than outlive it.
	marker := filepath.Join(directory, "restore-committed")
	shLiteral := func(value string) string {
		return "'" + strings.ReplaceAll(value, "'", "'\\''") + "'"
	}
	script := "#!/bin/sh\n" +
		"for arg in \"$@\"; do\n" +
		"  if [ \"$arg\" = '--single-transaction' ]; then\n" +
		"    " + shLiteral(tools.restore) + " \"$@\" || exit \"$?\"\n" +
		"    printf 'committed\\n' > " + shLiteral(marker) + " || exit 1\n" +
		"    exec /bin/sleep 60\n" +
		"  fi\n" +
		"done\n" +
		"exec " + shLiteral(tools.restore) + " \"$@\"\n"
	wrapper := filepath.Join(directory, "lose-pg-restore-receipt")
	if err := os.WriteFile(wrapper, []byte(script), 0o700); err != nil {
		t.Fatal(err)
	}
	tools.restore = wrapper
	maintenance.ReadOnly = false
	restoreCtx, cancel := context.WithCancel(ctx)
	defer cancel()
	type completedRestore struct {
		result postgresRestoreResult
		err    error
	}
	completed := make(chan completedRestore, 1)
	started := time.Now()
	go func() {
		result, err := restorePostgresBackupWithTools(restoreCtx, maintenance, bytes.NewReader(archive.Bytes()), review, func() (postgresTools, error) {
			return tools, nil
		})
		completed <- completedRestore{result, err}
	}()
	poll := time.NewTicker(15 * time.Millisecond)
	defer poll.Stop()
waitForCommit:
	for {
		if _, err := os.Stat(marker); err == nil {
			break waitForCommit
		} else if !errors.Is(err, os.ErrNotExist) {
			t.Fatal(err)
		}
		select {
		case response := <-completed:
			t.Fatalf("restore returned before fault injection: outcome=%q, err=%v", response.result.Outcome, response.err)
		case <-ctx.Done():
			t.Fatal("real pg_restore never completed the disposable transaction")
		case <-poll.C:
		}
	}
	committedIn := time.Since(started)
	cancelled := time.Now()
	cancel()
	var response completedRestore
	select {
	case response = <-completed:
	case <-ctx.Done():
		t.Fatal("restore companion did not report cancellation")
	}
	if response.result.Outcome != postgresRestoreUnknown || response.result.Objects != 0 ||
		!errors.Is(response.err, context.Canceled) || nativePostgresRestoreIssueCode(response.err) != "cancelled" {
		t.Fatalf("lost acknowledgement must report unknown, got outcome=%q err=%v", response.result.Outcome, response.err)
	}

	target := maintenance
	target.Database = destination
	target.ReadOnly = true
	targetDB := catalogConnection(t, target)
	if after := recoverySnapshot(t, ctx, targetDB); after != before {
		t.Fatal("committed recovery differs from source schema or typed data")
	}
	if recoveryQuery[bool](t, ctx, targetDB, "SELECT has_database_privilege('recovery_reader',current_database(),'CONNECT')") {
		t.Fatal("interrupted flow exposed target to the reader profile")
	}
	if replay, err := restorePostgresBackup(ctx, maintenance, bytes.NewReader(archive.Bytes()), review); !errors.Is(err, errPostgresRestoreOccupied) ||
		replay.Outcome != postgresRestoreBeforeCreation || recoverySnapshot(t, ctx, targetDB) != before {
		t.Fatalf("an explicit retry must refuse an occupied target without modifying it: %v", err)
	}
	if recoverySnapshot(t, ctx, sourceDB) != before ||
		recoveryQuery[string](t, ctx, occupiedDB, "SELECT note FROM public.occupied WHERE id=1") != occupiedBefore {
		t.Fatal("interrupted restore changed the source or an occupied database")
	}
	t.Logf("fixture commit elapsed %s; cancellation receipt and independent reconciliation elapsed %s", committedIn.Round(time.Millisecond), time.Since(cancelled).Round(time.Millisecond))
}
