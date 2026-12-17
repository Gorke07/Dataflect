package main

import (
	"context"
	"database/sql"
	"errors"
	"net/url"
	"os"
	"path/filepath"
	"time"
)

var errAuditRetentionPlan = errors.New("could not read the audit ledger retention plan")
var errAuditRetentionBefore = errors.New("--before requires a past RFC3339 timestamp aligned to whole milliseconds")
var errAuditRetentionCheckpoint = errors.New("--retention-plan requires an independently held checkpoint outside the ledger directory tree")
var errAuditRetentionReceiptCheckpoint = errors.New("--retention-plan requires a version 2 or later checkpoint with receipt times")

func retentionCutoff(value string, now time.Time) (time.Time, error) {
	cutoff, err := time.Parse(time.RFC3339Nano, value)
	if err != nil || cutoff.UnixMilli() <= 0 || cutoff.Nanosecond()%int(time.Millisecond) != 0 || cutoff.After(now) {
		return time.Time{}, errAuditRetentionBefore
	}
	return cutoff.UTC(), nil
}

// Read and verify the live WAL in the same snapshot used by the planner.
// Concurrent appends can advance the live head without changing this plan.
func inspectAuditRetention(ctx context.Context, path, checkpointPath string, cutoff time.Time) (auditRetentionPlan, error) {
	return inspectAuditRetentionWithExpiry(ctx, path, checkpointPath, "", cutoff)
}

func inspectAuditRetentionWithExpiry(ctx context.Context, path, checkpointPath, expiryPath string, cutoff time.Time) (auditRetentionPlan, error) {
	var empty auditRetentionPlan
	path, err := fleetLedgerPath(path)
	if err != nil {
		return empty, errAuditRetentionPlan
	}
	root, name, err := checkpointDirectory(path)
	if err != nil {
		return empty, errAuditRetentionPlan
	}
	defer root.Close()
	ledgerDir, err := root.Stat(".")
	if err != nil || !privateAuditDirectory(ledgerDir) {
		return empty, errAuditRetentionPlan
	}
	before, err := root.Lstat(name)
	if err != nil || !validLedgerFile(before) || !trustedReceiverConfigLocation(before) {
		return empty, errAuditRetentionPlan
	}
	if _, err := root.Lstat(name + "-journal"); !errors.Is(err, os.ErrNotExist) {
		return empty, errAuditRetentionPlan
	}
	if !filepath.IsAbs(checkpointPath) {
		return empty, errAuditRetentionCheckpoint
	}
	ledgerDirectory, err := filepath.EvalSymlinks(filepath.Dir(path))
	if err != nil || !sameAuditVaultRoot(ledgerDir, ledgerDirectory) {
		return empty, errAuditRetentionPlan
	}
	checkpointDir, err := filepath.EvalSymlinks(filepath.Dir(checkpointPath))
	if err != nil || pathsShareAuditAncestor(ledgerDirectory, checkpointDir) || pathsShareAuditAncestor(checkpointDir, ledgerDirectory) {
		return empty, errAuditRetentionCheckpoint
	}
	physical := filepath.Join(ledgerDirectory, name)
	if actual, err := os.Lstat(physical); err != nil || !os.SameFile(before, actual) {
		return empty, errAuditRetentionPlan
	}
	checkpoint, err := loadCheckpointFile(filepath.Join(checkpointDir, filepath.Base(checkpointPath)))
	if err != nil {
		return empty, err
	}
	if checkpoint.Version < auditReceiptCheckpointVersion {
		return empty, errAuditRetentionReceiptCheckpoint
	}
	var expiry auditCheckpoint
	if expiryPath != "" {
		expiry, err = loadIndependentExpiryCheckpoint(physical, expiryPath)
		if err != nil {
			return empty, err
		}
	}

	parameters := url.Values{"mode": {"ro"}, "_query_only": {"1"}, "_busy_timeout": {"1500"}}
	db, err := sql.Open("sqlite3", ledgerURI(physical, parameters))
	if err != nil {
		return empty, errAuditRetentionPlan
	}
	defer db.Close()
	db.SetMaxOpenConns(1)
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return empty, errAuditRetentionPlan
	}
	defer tx.Rollback()
	if _, _, err := verifyAuditLedgerWithProofs(ctx, tx, checkpoint, expiry, false); err != nil {
		if ctx.Err() != nil {
			return empty, ctx.Err()
		}
		return empty, err
	}
	report, err := planAuditRetentionSnapshotWithExpiry(ctx, tx, checkpoint.Heads, expiry, cutoff)
	if err != nil {
		if ctx.Err() != nil {
			return empty, ctx.Err()
		}
		return empty, err
	}
	if report.EligibleInstallations != 0 {
		eligible, err := captureAuditCheckpoint(ctx, tx, auditRetentionFrontiers(report))
		if err != nil {
			return empty, err
		}
		report.EligibleCheckpoint = &eligible
	}
	if err := tx.Commit(); err != nil {
		return empty, errAuditRetentionPlan
	}
	after, err := os.Lstat(physical)
	if err != nil || !validLedgerFile(after) || !os.SameFile(before, after) || !sameAuditVaultRoot(ledgerDir, filepath.Dir(path)) {
		return empty, errAuditRetentionPlan
	}
	return report, nil
}
