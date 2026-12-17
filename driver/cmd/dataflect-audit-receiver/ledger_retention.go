package main

import (
	"context"
	"crypto/rand"
	"crypto/sha256"
	"database/sql"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io"
	"net/url"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"time"
)

const (
	minRetainedAuditBackups = 2
	maxRetainedAuditBackups = 32
	maxAuditVaultSnapshots  = 64
	auditVaultLock          = ".audit-retention.lock"
	auditSnapshotLedger     = "ledger.sqlite"
	auditSnapshotReceipt    = "receipt.json"
	auditSnapshotClock      = "20060102T150405.000000000Z"
)

var (
	errAuditRetentionVault         = errors.New("audit retention requires a private vault separate from the ledger and checkpoint directories")
	errAuditRetentionBusy          = errors.New("another audit backup rotation is active")
	errAuditRetentionCandidate     = errors.New("audit backup rotation found an unrecognized, modified or divergent vault entry")
	errAuditRetentionLimits        = errors.New("audit backup rotation exceeds its supported snapshot count")
	errAuditRetentionIncomplete    = errors.New("audit backup rotation could not finish; inspect the vault before retrying")
	errAuditRotationCompacted      = errors.New("automatic vault rotation of a compacted ledger requires the configured expiry checkpoint")
	errAuditRotationExpiryRollback = errors.New("audit backup rotation would restore data already expired in the vault")
)

type auditRetentionReport struct {
	Version  int      `json:"version"`
	Backup   string   `json:"backup"`
	Kept     []string `json:"kept"`
	Previous []string `json:"previous,omitempty"`
	Removed  []string `json:"removed"`
}

type auditSnapshotReceiptV1 struct {
	Version int    `json:"version"`
	Name    string `json:"name"`
	SHA256  string `json:"sha256"`
}

func rotateAuditLedgerBackups(ctx context.Context, source, vault, checkpoints string, keep int, now time.Time) (auditRetentionReport, error) {
	return rotateAuditLedgerBackupsWithExpiry(ctx, source, vault, checkpoints, "", keep, now)
}

func rotateAuditLedgerBackupsWithExpiry(ctx context.Context, source, vault, checkpoints, expiryPath string, keep int, now time.Time) (auditRetentionReport, error) {
	report := auditRetentionReport{Version: 1, Kept: []string{}, Removed: []string{}}
	if keep < minRetainedAuditBackups || keep > maxRetainedAuditBackups {
		return report, errAuditRetentionLimits
	}
	if err := ctx.Err(); err != nil {
		return report, err
	}
	vaultRoot, err := openAuditRetentionVault(source, vault, checkpoints, expiryPath)
	if err != nil {
		return report, err
	}
	defer vaultRoot.Close()
	var expiry auditCheckpoint
	if expiryPath != "" {
		expiry, err = loadIndependentExpiryCheckpoint(source, expiryPath)
		if err != nil {
			return report, err
		}
	}
	lock, err := openAuditVaultLock(vaultRoot)
	if err != nil {
		return report, err
	}
	defer lock.Close()

	names, err := auditVaultInventory(vaultRoot)
	if err != nil {
		return report, err
	}
	if err := verifyAuditVaultExpiryFloor(ctx, vaultRoot, names, expiry); err != nil {
		return report, err
	}
	randBytes := make([]byte, 12)
	if _, err := rand.Read(randBytes); err != nil {
		return report, errAuditRetentionIncomplete
	}
	name := "audit-" + now.UTC().Format(auditSnapshotClock) + "-" + hex.EncodeToString(randBytes)
	if !validAuditSnapshotName(name) {
		return report, errAuditRetentionIncomplete
	}
	scope := auditVaultBackupScope{checkpoints: checkpoints, expiryPath: expiryPath, expiry: expiry}
	if err := buildAuditVaultSnapshot(ctx, vaultRoot, source, name, scope); err != nil {
		return report, err
	}
	report.Backup = name
	report.Kept = append(report.Kept, name)
	if err := syncAuditVaultDirectory(vaultRoot); err != nil {
		return report, err
	}

	freshPath := filepath.Join(vaultRoot.Name(), name, auditSnapshotLedger)
	fresh, err := openAuditVaultLedger(freshPath)
	if err != nil {
		return report, err
	}
	defer fresh.Close()
	freshTx, err := fresh.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return report, auditVaultReadError(ctx)
	}
	defer freshTx.Rollback()
	verified := make([]auditVaultIdentity, 0, len(names))
	for _, candidate := range names {
		identity, err := verifyAuditVaultPrefix(ctx, vaultRoot, candidate, freshTx, expiry)
		if err != nil {
			return report, err
		}
		verified = append(verified, identity)
		if identity.compatible {
			report.Kept = append(report.Kept, candidate)
		} else {
			report.Previous = append(report.Previous, candidate)
		}
	}
	// Earlier epochs require their own exact proof to restore. Preserve them
	// until there are enough verified backups under the current approval.
	if len(report.Kept) < keep {
		return report, nil
	}
	for i := len(names) - 1; i >= 0; i-- {
		identity := verified[i]
		if identity.compatible && len(report.Kept) <= keep {
			continue
		}
		if err := ctx.Err(); err != nil {
			return report, err
		}
		candidate := names[i]
		if err := removeAuditVaultSnapshot(vaultRoot, candidate, identity); err != nil {
			return report, err
		}
		if identity.compatible {
			report.Kept = report.Kept[:len(report.Kept)-1]
		} else {
			report.Previous = report.Previous[:len(report.Previous)-1]
		}
		report.Removed = append(report.Removed, candidate)
		if err := syncAuditVaultDirectory(vaultRoot); err != nil {
			return report, err
		}
	}
	return report, nil
}

func openAuditRetentionVault(source, vault, checkpoints string, expiryPaths ...string) (*os.Root, error) {
	if !filepath.IsAbs(source) || !filepath.IsAbs(vault) || !filepath.IsAbs(checkpoints) {
		return nil, errAuditRetentionVault
	}
	root, err := os.OpenRoot(vault)
	if err != nil {
		return nil, errAuditRetentionVault
	}
	keepRoot := false
	defer func() {
		if !keepRoot {
			root.Close()
		}
	}()
	info, err := root.Stat(".")
	if err != nil || !privateAuditDirectory(info) {
		return nil, errAuditRetentionVault
	}
	path, err := filepath.EvalSymlinks(vault)
	if err != nil || !sameAuditVaultRoot(info, path) {
		return nil, errAuditRetentionVault
	}
	protectedPaths := []string{source, checkpoints}
	for _, expiryPath := range expiryPaths {
		if expiryPath != "" {
			if !filepath.IsAbs(expiryPath) {
				return nil, errAuditRetentionVault
			}
			protectedPaths = append(protectedPaths, expiryPath)
		}
	}
	for _, protected := range protectedPaths {
		resolved, err := filepath.EvalSymlinks(filepath.Dir(protected))
		if err != nil || pathsShareAuditAncestor(path, resolved) || pathsShareAuditAncestor(resolved, path) {
			return nil, errAuditRetentionVault
		}
	}
	checkRoot, checkName, err := checkpointDirectory(checkpoints)
	if err != nil {
		return nil, errAuditRetentionVault
	}
	defer checkRoot.Close()
	checkInfo, err := checkRoot.Stat(".")
	if err != nil || !privateAuditDirectory(checkInfo) {
		return nil, errAuditRetentionVault
	}
	checkFile, err := openAuditVaultFile(checkRoot, checkName)
	if err != nil {
		return nil, errAuditRetentionVault
	}
	if err := checkFile.Close(); err != nil {
		return nil, errAuditRetentionVault
	}
	keepRoot = true
	return root, nil
}

func privateAuditDirectory(info os.FileInfo) bool {
	return info.IsDir() && trustedReceiverConfigLocation(info) && (runtime.GOOS == "windows" || info.Mode().Perm()&0o077 == 0)
}

func pathsShareAuditAncestor(path, possibleAncestor string) bool {
	ancestor, err := os.Stat(possibleAncestor)
	if err != nil {
		return true
	}
	for {
		info, err := os.Stat(path)
		if err != nil || os.SameFile(ancestor, info) {
			return true
		}
		parent := filepath.Dir(path)
		if parent == path {
			return false
		}
		path = parent
	}
}

func sameAuditVaultRoot(expected os.FileInfo, path string) bool {
	actual, err := os.Stat(path)
	return err == nil && os.SameFile(expected, actual)
}

func openAuditVaultLock(root *os.Root) (*os.File, error) {
	file, err := root.OpenFile(auditVaultLock, os.O_CREATE|os.O_EXCL|os.O_RDWR, 0o600)
	if errors.Is(err, os.ErrExist) {
		before, err := root.Lstat(auditVaultLock)
		if err != nil || !validLedgerFile(before) || !trustedReceiverConfigLocation(before) || before.Size() != 0 {
			return nil, errAuditRetentionCandidate
		}
		file, err = openAuditVaultExistingLock(root)
		if err != nil {
			return nil, errAuditRetentionCandidate
		}
		info, err := file.Stat()
		if err != nil || !sameLedgerFile(before, info) {
			file.Close()
			return nil, errAuditRetentionCandidate
		}
	} else if err != nil {
		return nil, errAuditRetentionIncomplete
	}
	if !auditVaultSingleLink(file) {
		file.Close()
		return nil, errAuditRetentionCandidate
	}
	if err := tryAuditVaultLock(file); err != nil {
		file.Close()
		return nil, err
	}
	current, err := root.Lstat(auditVaultLock)
	locked, statErr := file.Stat()
	if err != nil || statErr != nil || !sameLedgerFile(current, locked) {
		file.Close()
		return nil, errAuditRetentionCandidate
	}
	return file, nil
}

func auditVaultInventory(root *os.Root) ([]string, error) {
	dir, err := root.Open(".")
	if err != nil {
		return nil, errAuditRetentionCandidate
	}
	defer dir.Close()
	entries, err := dir.ReadDir(maxAuditVaultSnapshots + 2)
	if err != nil && !errors.Is(err, io.EOF) {
		return nil, errAuditRetentionCandidate
	}
	names := make([]string, 0, len(entries))
	for _, entry := range entries {
		name := entry.Name()
		if name == auditVaultLock {
			continue
		}
		if !validAuditSnapshotName(name) || !entry.IsDir() {
			return nil, errAuditRetentionCandidate
		}
		names = append(names, name)
	}
	// Reserve the final slot for the new backup even when rotation fails.
	if len(names) >= maxAuditVaultSnapshots {
		return nil, errAuditRetentionLimits
	}
	slices.Sort(names)
	slices.Reverse(names)
	return names, nil
}

func validAuditSnapshotName(name string) bool {
	const prefix = "audit-"
	if len(name) != len(prefix)+len(auditSnapshotClock)+1+24 || !strings.HasPrefix(name, prefix) {
		return false
	}
	i := len(prefix) + len(auditSnapshotClock)
	stamp := name[len(prefix):i]
	parsed, err := time.Parse(auditSnapshotClock, stamp)
	return err == nil && parsed.Format(auditSnapshotClock) == stamp && name[i] == '-' && hexString(name[i+1:], 24)
}

func openAuditVaultFile(root *os.Root, name string) (*os.File, error) {
	before, err := root.Lstat(name)
	if err != nil || !validLedgerFile(before) || !trustedReceiverConfigLocation(before) {
		return nil, errAuditRetentionCandidate
	}
	file, err := openReceiverConfigLeaf(root, name)
	if err != nil {
		return nil, errAuditRetentionCandidate
	}
	after, err := file.Stat()
	if err != nil || !sameLedgerFile(before, after) || !auditVaultSingleLink(file) {
		file.Close()
		return nil, errAuditRetentionCandidate
	}
	return file, nil
}

type auditVaultBackupScope struct {
	checkpoints string
	expiryPath  string
	expiry      auditCheckpoint
}

func buildAuditVaultSnapshot(ctx context.Context, root *os.Root, source, name string, scope auditVaultBackupScope) error {
	staging := ".audit-retention-stage-" + rand.Text()
	if err := root.Mkdir(staging, 0o700); err != nil {
		return errAuditRetentionIncomplete
	}
	defer root.RemoveAll(staging)
	stage, err := root.OpenRoot(staging)
	if err != nil {
		return errAuditRetentionIncomplete
	}
	defer stage.Close()

	path := filepath.Join(stage.Name(), auditSnapshotLedger)
	if _, err := backupAuditLedger(ctx, source, path, scope.checkpoints, scope.expiryPath); err != nil {
		return err
	}
	db, err := openAuditVaultLedger(path)
	if err != nil {
		return err
	}
	var version int
	err = db.QueryRowContext(ctx, "PRAGMA main.user_version").Scan(&version)
	if err := errors.Join(err, db.Close()); err != nil {
		return errAuditRetentionCandidate
	}
	if version == ledgerExpiryVersion && scope.expiry.Version == 0 {
		return errAuditRotationCompacted
	}
	if scope.expiry.Version != 0 {
		// Confirm the staged copy against the same proof that will govern
		// ancestry, even if the configured proof path changed during capture.
		if _, _, err := verifyLedgerFileWithExpiry(ctx, path, auditCheckpoint{}, scope.expiry, false); err != nil {
			return err
		}
	}
	file, err := openAuditVaultFile(stage, auditSnapshotLedger)
	if err != nil {
		return err
	}
	digest, err := auditVaultDigest(ctx, file)
	file.Close()
	if err != nil {
		return err
	}
	attestation := auditSnapshotReceiptV1{Version: 1, Name: name, SHA256: digest}
	file, err = stage.OpenFile(auditSnapshotReceipt, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600)
	if err != nil {
		return errAuditRetentionIncomplete
	}
	err = errors.Join(json.NewEncoder(file).Encode(attestation), file.Sync(), file.Close())
	if err != nil {
		return errAuditRetentionIncomplete
	}
	if err := syncAuditVaultDirectory(stage); err != nil {
		return err
	}
	if err := stage.Close(); err != nil {
		return errAuditRetentionIncomplete
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	if _, err := root.Lstat(name); !errors.Is(err, os.ErrNotExist) {
		return errAuditRetentionIncomplete
	}
	if err := root.Rename(staging, name); err != nil {
		return errAuditRetentionIncomplete
	}
	return nil
}

func auditVaultDigest(ctx context.Context, file *os.File) (string, error) {
	hash := sha256.New()
	buffer := make([]byte, 64*1024)
	for {
		if err := ctx.Err(); err != nil {
			return "", err
		}
		n, err := file.Read(buffer)
		if n != 0 {
			hash.Write(buffer[:n])
		}
		if errors.Is(err, io.EOF) {
			return hex.EncodeToString(hash.Sum(nil)), nil
		}
		if err != nil {
			return "", errAuditRetentionCandidate
		}
	}
}

type auditVaultIdentity struct {
	directory  os.FileInfo
	ledger     os.FileInfo
	receipt    os.FileInfo
	compatible bool
}

func verifyAuditVaultPrefix(ctx context.Context, root *os.Root, name string, fresh *sql.Tx, expiry auditCheckpoint) (auditVaultIdentity, error) {
	var identity auditVaultIdentity
	if err := ctx.Err(); err != nil {
		return identity, err
	}
	before, err := root.Lstat(name)
	if err != nil || !privateAuditDirectory(before) {
		return identity, errAuditRetentionCandidate
	}
	candidate, err := root.OpenRoot(name)
	if err != nil {
		return identity, errAuditRetentionCandidate
	}
	defer candidate.Close()
	directory, err := candidate.Open(".")
	if err != nil {
		return identity, errAuditRetentionCandidate
	}
	info, statErr := directory.Stat()
	entries, readErr := directory.ReadDir(3)
	directory.Close()
	if statErr != nil || !os.SameFile(before, info) || readErr != nil && !errors.Is(readErr, io.EOF) || len(entries) != 2 {
		return identity, errAuditRetentionCandidate
	}
	ledger, err := openAuditVaultFile(candidate, auditSnapshotLedger)
	if err != nil {
		return identity, err
	}
	defer ledger.Close()
	attestation, err := openAuditVaultFile(candidate, auditSnapshotReceipt)
	if err != nil {
		return identity, err
	}
	defer attestation.Close()
	record, err := io.ReadAll(io.LimitReader(attestation, 1025))
	var expected auditSnapshotReceiptV1
	if err != nil || len(record) > 1024 || decodeStrictJSON(strings.NewReader(string(record)), &expected) != nil ||
		expected.Version != 1 || expected.Name != name || !hexString(expected.SHA256, 64) {
		return identity, errAuditRetentionCandidate
	}
	digest, err := auditVaultDigest(ctx, ledger)
	if err != nil {
		return identity, err
	}
	if digest != expected.SHA256 {
		return identity, errAuditRetentionCandidate
	}
	ledgerInfo, ledgerErr := ledger.Stat()
	receiptInfo, receiptErr := attestation.Stat()
	physical := filepath.Join(candidate.Name(), auditSnapshotLedger)
	if ledgerErr != nil || receiptErr != nil || !sameAuditVaultRoot(ledgerInfo, physical) {
		return identity, errAuditRetentionCandidate
	}
	candidateExpiry, err := auditVaultCandidateExpiry(ctx, physical, fresh, expiry)
	if err != nil {
		return identity, err
	}
	_, checkpoint, err := verifyLedgerFileWithExpiry(ctx, physical, auditCheckpoint{}, candidateExpiry, true)
	if err != nil {
		if ctx.Err() != nil {
			return identity, ctx.Err()
		}
		return identity, errAuditRetentionCandidate
	}
	if err := freshAuditBackupContains(ctx, fresh, checkpoint); err != nil {
		return identity, err
	}
	return auditVaultIdentity{
		directory: info, ledger: ledgerInfo, receipt: receiptInfo, compatible: slices.Equal(candidateExpiry.Heads, expiry.Heads),
	}, nil
}

func openAuditVaultLedger(path string) (*sql.DB, error) {
	params := url.Values{"mode": {"ro"}, "_query_only": {"1"}, "immutable": {"1"}}
	db, err := sql.Open("sqlite3", ledgerURI(path, params))
	if err != nil {
		return nil, errAuditRetentionCandidate
	}
	db.SetMaxOpenConns(1)
	return db, nil
}

func readAuditVaultExpiryFloor(ctx context.Context, path string) (map[string]uint64, error) {
	db, err := openAuditVaultLedger(path)
	if err != nil {
		return nil, err
	}
	defer db.Close()
	version, err := verifyLedgerSchemaVersion(ctx, db)
	if err != nil {
		return nil, auditVaultReadError(ctx)
	}
	if version != ledgerExpiryVersion {
		return nil, nil
	}
	frontiers, err := readAuditExpiryFrontiers(ctx, db)
	if err != nil {
		return nil, auditVaultReadError(ctx)
	}
	return frontiers, nil
}

// Check the highest previously published expiry before creating a backup.
// Histories can match even when an old source still has newly expired bodies.
func verifyAuditVaultExpiryFloor(ctx context.Context, root *os.Root, names []string, expiry auditCheckpoint) error {
	approved := make(map[string]uint64, len(expiry.Heads))
	for _, head := range expiry.Heads {
		approved[head.Installation] = head.Sequence
	}
	for _, name := range names {
		if err := ctx.Err(); err != nil {
			return err
		}
		relative := filepath.Join(name, auditSnapshotLedger)
		info, err := root.Lstat(relative)
		if err != nil || !validLedgerFile(info) || !trustedReceiverConfigLocation(info) {
			return errAuditRetentionCandidate
		}
		physical := filepath.Join(root.Name(), relative)
		if !sameAuditVaultRoot(info, physical) {
			return errAuditRetentionCandidate
		}
		frontiers, err := readAuditVaultExpiryFloor(ctx, physical)
		if err != nil {
			return err
		}
		after, err := root.Lstat(relative)
		if err != nil || !sameLedgerFile(info, after) {
			return errAuditRetentionCandidate
		}
		for installation, floor := range frontiers {
			if approved[installation] < floor {
				return errAuditRotationExpiryRollback
			}
		}
	}
	return nil
}

func auditVaultCandidateExpiry(ctx context.Context, path string, fresh *sql.Tx, current auditCheckpoint) (auditCheckpoint, error) {
	frontiers, err := readAuditVaultExpiryFloor(ctx, path)
	if err != nil || len(frontiers) == 0 {
		return auditCheckpoint{}, err
	}
	heads := make([]receipt, 0, len(frontiers))
	for _, approved := range current.Heads {
		sequence, ok := frontiers[approved.Installation]
		if !ok {
			continue
		}
		switch {
		case sequence == approved.Sequence:
			heads = append(heads, approved)
		case sequence < approved.Sequence:
			prior := receipt{Version: wireVersion, Installation: approved.Installation, Sequence: sequence}
			err := fresh.QueryRowContext(ctx, "SELECT digest FROM audit_events WHERE installation=? AND sequence=?", prior.Installation, prior.Sequence).Scan(&prior.Digest)
			if err != nil {
				return auditCheckpoint{}, auditVaultReadError(ctx)
			}
			heads = append(heads, prior)
		default:
			return auditCheckpoint{}, errAuditRetentionCandidate
		}
	}
	if len(heads) != len(frontiers) {
		return auditCheckpoint{}, errAuditRetentionCandidate
	}
	if slices.Equal(heads, current.Heads) {
		return current, nil
	}
	checkpoint, err := captureAuditCheckpoint(ctx, fresh, heads)
	if err != nil {
		return auditCheckpoint{}, auditVaultReadError(ctx)
	}
	return checkpoint, nil
}

func auditVaultReadError(ctx context.Context) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	return errAuditRetentionCandidate
}

func freshAuditBackupContains(ctx context.Context, tx *sql.Tx, checkpoint auditCheckpoint) error {
	for _, prior := range checkpoint.Heads {
		var digest string
		err := tx.QueryRowContext(ctx, "SELECT digest FROM audit_events WHERE installation=? AND sequence=?", prior.Installation, prior.Sequence).Scan(&digest)
		if ctx.Err() != nil {
			return ctx.Err()
		}
		if err != nil || digest != prior.Digest {
			return errAuditRetentionCandidate
		}
	}
	if err := checkpoint.verifyMetadata(ctx, tx); err != nil {
		if ctx.Err() != nil {
			return ctx.Err()
		}
		return errAuditRetentionCandidate
	}
	return ctx.Err()
}

func removeAuditVaultSnapshot(root *os.Root, name string, identity auditVaultIdentity) error {
	before, err := root.Lstat(name)
	if err != nil || !privateAuditDirectory(before) || !os.SameFile(identity.directory, before) {
		return errAuditRetentionCandidate
	}
	snapshot, err := root.OpenRoot(name)
	if err != nil {
		return errAuditRetentionCandidate
	}
	defer snapshot.Close()
	// Verify that a restore did not start using this snapshot after the
	// initial scan. Such a restore would have created SQLite sidecars.
	children, err := snapshot.Open(".")
	if err != nil {
		return errAuditRetentionCandidate
	}
	entries, err := children.ReadDir(3)
	children.Close()
	if err != nil && !errors.Is(err, io.EOF) || len(entries) != 2 {
		return errAuditRetentionCandidate
	}
	// Recheck the two exact regular files against the initial verification.
	for _, item := range []struct {
		name string
		info os.FileInfo
	}{{auditSnapshotLedger, identity.ledger}, {auditSnapshotReceipt, identity.receipt}} {
		file, err := openAuditVaultFile(snapshot, item.name)
		if err != nil {
			return err
		}
		info, statErr := file.Stat()
		file.Close()
		if statErr != nil || !sameLedgerFile(item.info, info) {
			return errAuditRetentionCandidate
		}
	}
	for _, file := range []string{auditSnapshotLedger, auditSnapshotReceipt} {
		if err := snapshot.Remove(file); err != nil {
			return errAuditRetentionIncomplete
		}
	}
	if err := snapshot.Close(); err != nil || root.Remove(name) != nil {
		return errAuditRetentionIncomplete
	}
	return nil
}

func syncAuditVaultDirectory(root *os.Root) error {
	if runtime.GOOS == "windows" {
		return nil
	}
	directory, err := root.Open(".")
	if err != nil {
		return errAuditRetentionIncomplete
	}
	if err := errors.Join(directory.Sync(), directory.Close()); err != nil {
		return errAuditRetentionIncomplete
	}
	return nil
}
