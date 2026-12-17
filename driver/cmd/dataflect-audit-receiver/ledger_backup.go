package main

import (
	"context"
	"crypto/rand"
	"database/sql"
	"errors"
	"net/url"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"time"

	sqlite "github.com/mattn/go-sqlite3"
)

const auditBackupTimeout = 30 * time.Minute

var errAuditBackup = errors.New("could not capture a verified audit ledger backup")
var errAuditBackupDestination = errors.New("the audit ledger backup requires a new absolute path in a private directory")
var errAuditBackupPublished = errors.New("the audit ledger backup was published but its directory could not be synchronized")

// The source is opened read-only with normal WAL locking. The only durable
// writes are made to a private staged copy in the destination directory.
func backupLedger(ctx context.Context, sourcePath, destination, checkpointPath string) (verificationCounts, error) {
	return backupAuditLedger(ctx, sourcePath, destination, checkpointPath, "")
}

func backupAuditLedger(ctx context.Context, sourcePath, destination, checkpointPath, expiryPath string) (verificationCounts, error) {
	var counts verificationCounts
	if err := ctx.Err(); err != nil {
		return counts, err
	}
	sourcePath, err := fleetLedgerPath(sourcePath)
	if err != nil {
		return counts, errAuditBackup
	}
	sourceRoot, sourceName, err := checkpointDirectory(sourcePath)
	if err != nil {
		return counts, errAuditBackup
	}
	defer sourceRoot.Close()
	sourceParent, err := sourceRoot.Stat(".")
	if err != nil || !trustedReceiverConfigLocation(sourceParent) {
		return counts, errAuditBackup
	}
	before, err := sourceRoot.Lstat(sourceName)
	if err != nil || !validLedgerFile(before) || !trustedReceiverConfigLocation(before) {
		return counts, errAuditBackup
	}
	if _, err := sourceRoot.Lstat(sourceName + "-journal"); !errors.Is(err, os.ErrNotExist) {
		return counts, errAuditBackup
	}
	destinationRoot, name, err := checkpointDirectory(destination)
	if err != nil {
		return counts, errAuditBackupDestination
	}
	defer destinationRoot.Close()
	destinationParent, err := destinationRoot.Stat(".")
	if err != nil || !trustedReceiverConfigLocation(destinationParent) {
		return counts, errAuditBackupDestination
	}
	if os.SameFile(sourceParent, destinationParent) {
		// Protect even the absent WAL/SHM files of a stopped collector.
		for _, suffix := range []string{"", "-wal", "-shm", "-journal"} {
			if strings.EqualFold(name, sourceName+suffix) {
				return counts, errAuditBackupDestination
			}
		}
	}
	if _, err := destinationRoot.Lstat(name); !errors.Is(err, os.ErrNotExist) {
		return counts, errAuditBackupDestination
	}
	var expected auditCheckpoint
	if checkpointPath != "" {
		checkpoint, err := loadCheckpointFile(checkpointPath)
		if err != nil {
			return counts, err
		}
		expected = checkpoint
	}
	var expiry auditCheckpoint
	if expiryPath != "" {
		expiry, err = loadIndependentExpiryCheckpoint(sourcePath, expiryPath)
		if err != nil {
			return counts, err
		}
	}

	staging := ".audit-ledger-backup-" + rand.Text()
	if err := destinationRoot.Mkdir(staging, 0o700); err != nil {
		return counts, errAuditBackup
	}
	defer destinationRoot.RemoveAll(staging)
	pending := filepath.Join(staging, "ledger.sqlite")
	file, err := destinationRoot.OpenFile(pending, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600)
	if err != nil {
		return counts, errAuditBackup
	}
	staged, err := file.Stat()
	if err = errors.Join(err, file.Close()); err != nil {
		return counts, errAuditBackup
	}

	// SQLite needs a filename for its journals. It is inside the new
	// private directory. Publication uses the rooted path independently.
	physical := filepath.Join(destinationRoot.Name(), pending)
	if info, err := os.Lstat(physical); err != nil || !os.SameFile(staged, info) {
		return counts, errAuditBackup
	}
	if err := captureLedgerPages(ctx, sourcePath, physical); err != nil {
		if ctx.Err() != nil {
			return counts, ctx.Err()
		}
		return counts, errAuditBackup
	}
	current, err := os.Lstat(sourcePath)
	if err != nil || !os.SameFile(before, current) {
		return counts, errAuditBackup
	}
	counts, _, err = verifyLedgerFileWithExpiry(ctx, physical, expected, expiry, false)
	if err != nil {
		if ctx.Err() != nil {
			return verificationCounts{}, ctx.Err()
		}
		return verificationCounts{}, err
	}

	file, err = destinationRoot.OpenFile(pending, os.O_WRONLY, 0)
	if err != nil {
		return verificationCounts{}, errAuditBackup
	}
	opened, err := file.Stat()
	verified, pathErr := os.Lstat(physical)
	if err != nil || pathErr != nil || !os.SameFile(staged, opened) || !sameLedgerFile(verified, opened) {
		file.Close()
		return verificationCounts{}, errAuditBackup
	}
	err = errors.Join(file.Sync(), file.Close())
	if err != nil {
		return verificationCounts{}, errAuditBackup
	}
	if err := ctx.Err(); err != nil {
		return verificationCounts{}, err
	}
	if err := destinationRoot.Link(pending, name); err != nil {
		if errors.Is(err, os.ErrExist) {
			return verificationCounts{}, errAuditBackupDestination
		}
		return verificationCounts{}, errAuditBackup
	}
	if runtime.GOOS != "windows" {
		directory, err := destinationRoot.Open(".")
		if err == nil {
			err = errors.Join(directory.Sync(), directory.Close())
		}
		if err != nil {
			return verificationCounts{}, errAuditBackupPublished
		}
	}
	return counts, nil
}

func captureLedgerPages(ctx context.Context, sourcePath, targetPath string) error {
	sourceParams := url.Values{"mode": {"ro"}, "_query_only": {"1"}, "_busy_timeout": {"1500"}}
	source, err := sql.Open("sqlite3", ledgerURI(sourcePath, sourceParams))
	if err != nil {
		return err
	}
	defer source.Close()
	targetParams := url.Values{"mode": {"rw"}, "_synchronous": {"FULL"}}
	target, err := sql.Open("sqlite3", ledgerURI(targetPath, targetParams))
	if err != nil {
		return err
	}
	defer target.Close()

	sourceConnection, err := source.Conn(ctx)
	if err != nil {
		return err
	}
	defer sourceConnection.Close()
	targetConnection, err := target.Conn(ctx)
	if err != nil {
		return err
	}
	defer targetConnection.Close()
	read, err := sourceConnection.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return err
	}
	defer read.Rollback()
	if _, err := read.ExecContext(ctx, "PRAGMA trusted_schema=OFF"); err != nil {
		return err
	}
	// Reading the schema pins the snapshot before a concurrent WAL commit.
	if err := verifyLedgerSchema(ctx, read); err != nil {
		return err
	}
	err = sourceConnection.Raw(func(sourceDriver any) error {
		return targetConnection.Raw(func(targetDriver any) error {
			return backupLedgerPages(ctx, sourceDriver.(*sqlite.SQLiteConn), targetDriver.(*sqlite.SQLiteConn))
		})
	})
	if err != nil {
		return err
	}
	if err := read.Rollback(); err != nil {
		return err
	}
	// A frozen backup must open without any of its own WAL/journal sidecars.
	var mode string
	if err := targetConnection.QueryRowContext(ctx, "PRAGMA main.journal_mode=DELETE").Scan(&mode); err != nil {
		return err
	}
	if mode != "delete" {
		return errAuditBackup
	}
	return nil
}

func backupLedgerPages(ctx context.Context, source, target *sqlite.SQLiteConn) (err error) {
	backup, err := target.Backup("main", source, "main")
	if err != nil {
		return err
	}
	defer func() { err = errors.Join(err, backup.Finish()) }()
	remaining := -1
	for {
		if err := ctx.Err(); err != nil {
			return err
		}
		done, err := backup.Step(128)
		if err != nil || done {
			return err
		}
		pages := backup.Remaining()
		if pages == remaining {
			// The driver reports SQLITE_BUSY as an incomplete step.
			timer := time.NewTimer(10 * time.Millisecond)
			select {
			case <-ctx.Done():
				timer.Stop()
				return ctx.Err()
			case <-timer.C:
			}
		}
		remaining = pages
	}
}
