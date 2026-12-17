package main

import (
	"context"
	"crypto/rand"
	"database/sql"
	"errors"
	"net/url"
	"os"
	"path/filepath"
	"slices"
	"time"
)

var errAuditCompact = errors.New("could not create a verified compacted audit ledger")
var errAuditCompactSource = errors.New("compaction requires a stopped version 3 or 4 audit ledger")
var errAuditCompactScope = errors.New("compaction requires an independent version 3 checkpoint at the exact eligible frontiers")
var errAuditCompactDestination = errors.New("compaction requires a new absolute path in a separate private directory")
var errAuditCompactPublished = errors.New("the compacted ledger was published but its directory could not be synchronized")

type auditCompactReport struct {
	Version       int    `json:"version"`
	Events        uint64 `json:"events"`
	ErasedEvents  uint64 `json:"erased_events"`
	Installations uint64 `json:"installations"`
}

func loadIndependentExpiryCheckpoint(ledger, path string) (auditCheckpoint, error) {
	if !filepath.IsAbs(path) || !filepath.IsAbs(ledger) {
		return auditCheckpoint{}, errAuditCompactScope
	}
	ledgerDir, err := filepath.EvalSymlinks(filepath.Dir(ledger))
	if err != nil {
		return auditCheckpoint{}, errAuditCompactScope
	}
	dir, err := filepath.EvalSymlinks(filepath.Dir(path))
	if err != nil || pathsShareAuditAncestor(dir, ledgerDir) || pathsShareAuditAncestor(ledgerDir, dir) {
		return auditCheckpoint{}, errAuditCompactScope
	}
	root, err := os.OpenRoot(dir)
	if err != nil {
		return auditCheckpoint{}, errAuditCompactScope
	}
	defer root.Close()
	info, err := root.Stat(".")
	if err != nil || !privateAuditDirectory(info) || !sameAuditVaultRoot(info, dir) {
		return auditCheckpoint{}, errAuditCompactScope
	}
	file, err := openAuditVaultFile(root, filepath.Base(path))
	if err != nil {
		return auditCheckpoint{}, errAuditCompactScope
	}
	defer file.Close()
	before, err := file.Stat()
	if err != nil || before.Size() > maxAuditCheckpointBytes {
		return auditCheckpoint{}, errAuditCompactScope
	}
	checkpoint, err := readAuditCheckpoint(file)
	if err != nil || checkpoint.Version != auditOperationCheckpointVersion {
		return auditCheckpoint{}, errAuditCompactScope
	}
	after, err := root.Lstat(filepath.Base(path))
	if err != nil || !sameLedgerFile(before, after) || !sameAuditVaultRoot(info, dir) {
		return auditCheckpoint{}, errAuditCompactScope
	}
	return checkpoint, nil
}

func compactAuditLedger(ctx context.Context, source, destination, checkpointPath string, cutoff time.Time) (auditCompactReport, error) {
	return compactAuditLedgerWithExpiry(ctx, source, destination, checkpointPath, "", cutoff)
}

func compactAuditLedgerWithExpiry(ctx context.Context, source, destination, checkpointPath, expiryPath string, cutoff time.Time) (auditCompactReport, error) {
	var empty auditCompactReport
	if err := ctx.Err(); err != nil {
		return empty, err
	}
	source, err := fleetLedgerPath(source)
	if err != nil {
		return empty, errAuditCompactSource
	}
	before, err := os.Lstat(source)
	if err != nil || !validLedgerFile(before) || !trustedReceiverConfigLocation(before) {
		return empty, errAuditCompactSource
	}
	wal, err := ledgerWALInfo(source)
	if err != nil {
		return empty, err
	}
	if _, err := os.Lstat(source + "-journal"); !errors.Is(err, os.ErrNotExist) {
		return empty, errAuditCompactSource
	}
	sourceDir, err := filepath.EvalSymlinks(filepath.Dir(source))
	if err != nil {
		return empty, errAuditCompactSource
	}
	destinationRoot, name, err := checkpointDirectory(destination)
	if err != nil {
		return empty, errAuditCompactDestination
	}
	defer destinationRoot.Close()
	destinationDir, err := filepath.EvalSymlinks(filepath.Dir(destination))
	if err != nil || pathsShareAuditAncestor(sourceDir, destinationDir) || pathsShareAuditAncestor(destinationDir, sourceDir) {
		return empty, errAuditCompactDestination
	}
	dirInfo, err := destinationRoot.Stat(".")
	if err != nil || !privateAuditDirectory(dirInfo) || !sameAuditVaultRoot(dirInfo, destinationDir) {
		return empty, errAuditCompactDestination
	}
	for _, suffix := range []string{"", "-wal", "-shm", "-journal"} {
		if _, err := destinationRoot.Lstat(name + suffix); !errors.Is(err, os.ErrNotExist) {
			return empty, errAuditCompactDestination
		}
	}
	if _, err := loadIndependentExpiryCheckpoint(destination, checkpointPath); err != nil {
		return empty, err
	}
	approval, err := loadIndependentExpiryCheckpoint(source, checkpointPath)
	if err != nil {
		return empty, err
	}
	var expiry auditCheckpoint
	if expiryPath != "" {
		expiry, err = loadIndependentExpiryCheckpoint(source, expiryPath)
		if err != nil {
			return empty, err
		}
	}

	params := url.Values{"mode": {"ro"}, "_query_only": {"1"}, "immutable": {"1"}}
	readDB, err := sql.Open("sqlite3", ledgerURI(source, params))
	if err != nil {
		return empty, errAuditCompactSource
	}
	defer readDB.Close()
	reader, err := readDB.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return empty, errAuditCompactSource
	}
	defer reader.Rollback()
	var schema int
	if err := reader.QueryRowContext(ctx, "PRAGMA main.user_version").Scan(&schema); err != nil ||
		schema != ledgerReceiptTimesVersion && schema != ledgerExpiryVersion {
		return empty, errAuditCompactSource
	}
	if (schema == ledgerExpiryVersion) != (expiry.Version != 0) {
		return empty, errAuditExpiryProof
	}
	original, _, err := verifyAuditLedgerWithProofs(ctx, reader, approval, expiry, false)
	if err != nil {
		return empty, err
	}
	plan, err := planAuditRetentionSnapshotWithExpiry(ctx, reader, approval.Heads, expiry, cutoff)
	if err != nil {
		return empty, err
	}
	frontiers := auditRetentionFrontiers(plan)
	if plan.EligibleEvents == 0 || !slices.Equal(approval.Heads, frontiers) {
		return empty, errAuditCompactScope
	}

	stage := ".audit-compact-" + rand.Text()
	if err := destinationRoot.Mkdir(stage, 0o700); err != nil {
		return empty, errAuditCompact
	}
	defer destinationRoot.RemoveAll(stage)
	pending := filepath.Join(stage, "ledger.sqlite")
	file, err := destinationRoot.OpenFile(pending, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600)
	if err != nil {
		return empty, errAuditCompact
	}
	staged, statErr := file.Stat()
	if err := errors.Join(statErr, file.Close()); err != nil {
		return empty, errAuditCompact
	}
	physical := filepath.Join(destinationDir, pending)
	if opened, err := os.Lstat(physical); err != nil || !os.SameFile(staged, opened) {
		return empty, errAuditCompact
	}
	if err := writeCompactedLedger(ctx, reader, physical, frontiers); err != nil {
		if ctx.Err() != nil {
			return empty, ctx.Err()
		}
		return empty, errAuditCompact
	}
	if err := reader.Commit(); err != nil {
		return empty, errAuditCompactSource
	}
	counts, _, err := verifyLedgerFileContext(ctx, physical, approval, false)
	if err != nil || counts != original {
		return empty, errors.Join(errAuditCompact, err)
	}
	if after, err := os.Lstat(source); err != nil || !sameLedgerFile(before, after) {
		return empty, errAuditCompactSource
	}
	if after, err := ledgerWALInfo(source); err != nil || !sameLedgerFile(wal, after) {
		return empty, errAuditCompactSource
	}
	if _, err := os.Lstat(source + "-journal"); !errors.Is(err, os.ErrNotExist) {
		return empty, errAuditCompactSource
	}
	file, err = destinationRoot.OpenFile(pending, os.O_RDWR, 0)
	if err != nil {
		return empty, errAuditCompact
	}
	opened, statErr := file.Stat()
	syncErr := errors.Join(file.Sync(), file.Close())
	if statErr != nil || syncErr != nil || !os.SameFile(staged, opened) || !sameAuditVaultRoot(dirInfo, destinationDir) {
		return empty, errAuditCompact
	}
	if err := ctx.Err(); err != nil {
		return empty, err
	}
	if err := destinationRoot.Link(pending, name); err != nil {
		return empty, errAuditCompactDestination
	}
	report := auditCompactReport{Version: 1, Events: counts.Events, ErasedEvents: plan.EligibleEvents, Installations: counts.Installations}
	if err := syncAuditVaultDirectory(destinationRoot); err != nil {
		return report, errAuditCompactPublished
	}
	return report, nil
}

func writeCompactedLedger(ctx context.Context, source *sql.Tx, path string, frontiers []receipt) error {
	params := url.Values{"mode": {"rw"}, "_journal_mode": {"DELETE"}, "_synchronous": {"FULL"}}
	db, err := sql.Open("sqlite3", ledgerURI(path, params))
	if err != nil {
		return err
	}
	defer db.Close()
	tx, err := db.BeginTx(ctx, nil)
	if err != nil {
		return err
	}
	defer tx.Rollback()
	for _, schema := range []string{ledgerSchema, ledgerHeartbeatSchema, ledgerReceiptTimesSchema, ledgerExpirySchema, "PRAGMA main.user_version=4"} {
		if _, err := tx.ExecContext(ctx, schema); err != nil {
			return err
		}
	}
	expired := make(map[string]uint64, len(frontiers))
	for _, head := range frontiers {
		if _, err := tx.ExecContext(ctx, "INSERT INTO audit_expiry_frontiers VALUES (?,?)", head.Installation, head.Sequence); err != nil {
			return err
		}
		expired[head.Installation] = head.Sequence
	}
	rows, err := source.QueryContext(ctx, "SELECT installation, sequence, digest, previous_digest, operation_id, phase, event FROM main.audit_events")
	if err != nil {
		return err
	}
	defer rows.Close()
	stmt, err := tx.PrepareContext(ctx, "INSERT INTO audit_events VALUES (?,?,?,?,?,?,?)")
	if err != nil {
		return err
	}
	defer stmt.Close()
	for rows.Next() {
		var installation, digest, previous, operation string
		var sequence uint64
		var phase int
		var event []byte
		if err := rows.Scan(&installation, &sequence, &digest, &previous, &operation, &phase, &event); err != nil {
			return err
		}
		if sequence <= expired[installation] {
			event = []byte{}
		}
		if _, err := stmt.ExecContext(ctx, installation, sequence, digest, previous, operation, phase, event); err != nil {
			return err
		}
	}
	if err := rows.Err(); err != nil {
		return err
	}
	for _, table := range []struct{ read, insert string }{
		{"SELECT installation, last_seen_ms FROM main.audit_heartbeats", "INSERT INTO audit_heartbeats VALUES (?,?)"},
		{"SELECT installation, sequence, received_at_ms FROM main.audit_receipt_times", "INSERT INTO audit_receipt_times VALUES (?,?,?)"},
	} {
		if err := copyAuditMetadata(ctx, source, tx, table.read, table.insert); err != nil {
			return err
		}
	}
	return tx.Commit()
}

func copyAuditMetadata(ctx context.Context, source, target *sql.Tx, query, insert string) error {
	rows, err := source.QueryContext(ctx, query)
	if err != nil {
		return err
	}
	defer rows.Close()
	columns, err := rows.Columns()
	if err != nil {
		return err
	}
	stmt, err := target.PrepareContext(ctx, insert)
	if err != nil {
		return err
	}
	defer stmt.Close()
	values := make([]any, len(columns))
	scan := make([]any, len(columns))
	for i := range values {
		scan[i] = &values[i]
	}
	for rows.Next() {
		if err := rows.Scan(scan...); err != nil {
			return err
		}
		if _, err := stmt.ExecContext(ctx, values...); err != nil {
			return err
		}
	}
	return rows.Err()
}
