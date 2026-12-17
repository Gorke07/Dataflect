package main

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"net/url"
	"os"
	"path/filepath"
	"runtime"
)

type verificationCounts struct {
	Version       int    `json:"version"`
	Installations uint64 `json:"installations"`
	Events        uint64 `json:"events"`
	Started       uint64 `json:"started"`
	Terminal      uint64 `json:"terminal"`
}

var errLedgerVerification = errors.New("audit ledger verification failed")
var errLedgerWAL = errors.New("audit ledger has an uncheckpointed write-ahead log; stop the receiver cleanly or recover a separate copy before verification")
var errAuditExpiryProof = errors.New("compacted audit ledger requires the independently held version 3 checkpoint for its exact expiry frontiers")

// The operator stops the collector before verifying or supplies a frozen,
// checkpointed copy of the database. The immutable URI prevents SQLite from
// taking shared-memory locks or creating files even if the verifier can write.
func verifyLedger(path string) (verificationCounts, error) {
	counts, _, err := verifyLedgerFileContext(context.Background(), path, auditCheckpoint{}, false)
	return counts, err
}

func verifyLedgerFileContext(ctx context.Context, path string, expected auditCheckpoint, export bool) (verificationCounts, auditCheckpoint, error) {
	return verifyLedgerFileWithExpiry(ctx, path, expected, auditCheckpoint{}, export)
}

func verifyLedgerFileWithExpiry(ctx context.Context, path string, expected, expiry auditCheckpoint, export bool) (verificationCounts, auditCheckpoint, error) {
	invalid := verificationCounts{}
	noCheckpoint := auditCheckpoint{}
	if expected.Version != 0 && !expected.valid() {
		return invalid, noCheckpoint, errInvalidAuditCheckpoint
	}
	if !filepath.IsAbs(path) {
		return invalid, noCheckpoint, errLedgerVerification
	}
	path = filepath.Clean(path)
	dbInfo, err := os.Lstat(path)
	if err != nil || !validLedgerFile(dbInfo) {
		return invalid, noCheckpoint, errLedgerVerification
	}
	walInfo, err := ledgerWALInfo(path)
	if err != nil {
		return invalid, noCheckpoint, err
	}
	// A rollback-mode sidecar could contain information required to recover
	// the database. The collector only creates WAL-mode ledgers.
	if _, err := os.Lstat(path + "-journal"); !errors.Is(err, os.ErrNotExist) {
		return invalid, noCheckpoint, errLedgerVerification
	}
	parameters := url.Values{"mode": {"ro"}, "immutable": {"1"}, "_query_only": {"1"}}
	db, err := sql.Open("sqlite3", ledgerURI(path, parameters))
	if err != nil {
		return invalid, noCheckpoint, errLedgerVerification
	}
	defer db.Close()
	db.SetMaxOpenConns(1)
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return invalid, noCheckpoint, errLedgerVerification
	}
	defer tx.Rollback()
	counts, heads, err := verifyAuditLedgerWithProofs(ctx, tx, expected, expiry, export)
	if err != nil {
		return invalid, noCheckpoint, err
	}
	var latest auditCheckpoint
	if export {
		latest, err = captureAuditCheckpoint(ctx, tx, heads)
		if err != nil {
			return invalid, noCheckpoint, err
		}
	}
	if tx.Commit() != nil {
		return invalid, noCheckpoint, errLedgerVerification
	}
	after, err := os.Lstat(path)
	if err != nil || !sameLedgerFile(dbInfo, after) {
		return invalid, noCheckpoint, errLedgerVerification
	}
	afterWAL, err := ledgerWALInfo(path)
	if err != nil || !sameLedgerFile(walInfo, afterWAL) {
		return invalid, noCheckpoint, errLedgerVerification
	}
	if _, err := os.Lstat(path + "-journal"); !errors.Is(err, os.ErrNotExist) {
		return invalid, noCheckpoint, errLedgerVerification
	}
	return counts, latest, nil
}

func validLedgerFile(info os.FileInfo) bool {
	return info.Mode().IsRegular() && (runtime.GOOS == "windows" || info.Mode().Perm()&0o077 == 0)
}

func ledgerWALInfo(path string) (os.FileInfo, error) {
	info, err := os.Lstat(path + "-wal")
	if errors.Is(err, os.ErrNotExist) {
		return nil, nil
	}
	if err != nil || !validLedgerFile(info) {
		return nil, errLedgerVerification
	}
	if info.Size() != 0 {
		return nil, errLedgerWAL
	}
	return info, nil
}

func sameLedgerFile(before, after os.FileInfo) bool {
	if before == nil || after == nil {
		return before == nil && after == nil
	}
	return os.SameFile(before, after) && before.Size() == after.Size() && before.ModTime() == after.ModTime()
}

func verifyLedgerSnapshot(ctx context.Context, tx *sql.Tx, expected []receipt, collectHeads bool) (verificationCounts, []receipt, error) {
	return verifyAuditLedgerWithCheckpoint(ctx, tx, auditCheckpoint{Heads: expected}, collectHeads)
}

func verifyAuditLedgerWithCheckpoint(ctx context.Context, tx *sql.Tx, checkpoint auditCheckpoint, collectHeads bool) (verificationCounts, []receipt, error) {
	return verifyAuditLedgerWithProofs(ctx, tx, checkpoint, auditCheckpoint{}, collectHeads)
}

func verifyAuditLedgerWithProofs(ctx context.Context, tx *sql.Tx, checkpoint, expiry auditCheckpoint, collectHeads bool) (verificationCounts, []receipt, error) {
	counts := verificationCounts{Version: wireVersion}
	var heads []receipt
	if collectHeads {
		heads = make([]receipt, 0)
	}
	if _, err := tx.ExecContext(ctx, "PRAGMA trusted_schema=OFF"); err != nil {
		return counts, nil, errLedgerVerification
	}
	var structural string
	if err := tx.QueryRowContext(ctx, "PRAGMA main.integrity_check(1)").Scan(&structural); err != nil || structural != "ok" {
		return counts, nil, errLedgerVerification
	}
	if err := verifyLedgerSchema(ctx, tx); err != nil {
		return counts, nil, errLedgerVerification
	}
	var version int
	if err := tx.QueryRowContext(ctx, "PRAGMA main.user_version").Scan(&version); err != nil {
		return counts, nil, errLedgerVerification
	}
	var expired map[string]uint64
	if version == ledgerExpiryVersion {
		if expiry.Version == 0 {
			expiry, checkpoint = checkpoint, auditCheckpoint{}
		}
		if expiry.Version != auditOperationCheckpointVersion || !expiry.valid() {
			return counts, nil, errAuditExpiryProof
		}
		var err error
		expired, err = readAuditExpiryFrontiers(ctx, tx)
		if err != nil || len(expired) != len(expiry.Heads) {
			return counts, nil, errAuditExpiryProof
		}
		for _, head := range expiry.Heads {
			if expired[head.Installation] != head.Sequence {
				return counts, nil, errAuditExpiryProof
			}
		}
	} else if expiry.Version != 0 {
		return counts, nil, errAuditExpiryProof
	}
	var repeated bool
	if err := tx.QueryRowContext(ctx, `SELECT EXISTS (
		SELECT 1 FROM audit_events GROUP BY installation,operation_id,phase HAVING count(*) > 1
	)`).Scan(&repeated); err != nil || repeated {
		return counts, nil, errLedgerVerification
	}
	rows, err := tx.QueryContext(ctx, `SELECT
		CASE WHEN length(CAST(e.installation AS BLOB))=32 THEN e.installation END, e.sequence,
		CASE WHEN length(CAST(e.previous_digest AS BLOB))=64 THEN e.previous_digest END,
		CASE WHEN length(CAST(e.digest AS BLOB))=64 THEN e.digest END,
		CASE WHEN length(CAST(e.operation_id AS BLOB))=32 THEN e.operation_id END, e.phase,
		CASE WHEN typeof(e.event)='blob' AND length(e.event)<=? THEN e.event END,
		s.sequence, CASE WHEN typeof(s.event)='blob' AND length(s.event)<=? THEN s.event END,
		typeof(e.event)='blob' AND length(e.event)=0
		FROM audit_events e LEFT JOIN audit_events s ON e.phase=1 AND s.installation=e.installation AND s.operation_id=e.operation_id AND s.phase=0
		ORDER BY e.installation COLLATE BINARY,e.sequence`, maxEnvelopeBytes, maxEnvelopeBytes)
	if err != nil {
		return counts, nil, errLedgerVerification
	}
	defer rows.Close()
	head := receipt{}
	expected := checkpoint.Heads
	var retiredStarts uint64
	for rows.Next() {
		var message envelope
		var id string
		var phase int
		var event, start []byte
		var startSequence sql.NullInt64
		var erased bool
		err := rows.Scan(&message.Installation, &message.Sequence, &message.PreviousDigest, &message.Digest, &id, &phase, &event, &startSequence, &start, &erased)
		if err != nil || !hexString(message.Installation, installationSize) || !hexString(id, installationSize) ||
			!hexString(message.Digest, digestSize) || message.Digest == emptyDigest {
			return counts, nil, errLedgerVerification
		}
		if message.Installation != head.Installation {
			if head.Installation >= message.Installation || retiredStarts != 0 {
				return counts, nil, errLedgerVerification
			}
			if collectHeads && head.Sequence != 0 {
				heads = append(heads, head)
				if len(heads) == maxAuditCheckpointHeads {
					return counts, nil, errAuditCheckpointLimit
				}
			}
			head = receipt{Version: wireVersion, Installation: message.Installation, Digest: emptyDigest}
			counts.Installations++
		}
		message.Version = wireVersion
		frontier := expired[message.Installation]
		if message.Sequence != head.Sequence+1 || message.PreviousDigest != head.Digest || erased != (message.Sequence <= frontier) {
			return counts, nil, errLedgerVerification
		}
		if !erased {
			if decodeStrictJSON(bytes.NewReader(event), &message.Event) != nil || id != message.Event.ID {
				return counts, nil, errLedgerVerification
			}
			canonical, err := message.canonical(head.Installation)
			if err != nil || !bytes.Equal(canonical, event) {
				return counts, nil, errLedgerVerification
			}
		}
		switch {
		case phase == 0 && (erased || message.Event.Outcome == "started"):
			counts.Started++
			if erased {
				retiredStarts++
			}
		case phase == 1 && (erased || message.Event.Outcome != "started"):
			if !startSequence.Valid || startSequence.Int64 <= 0 || uint64(startSequence.Int64) >= message.Sequence ||
				(uint64(startSequence.Int64) <= frontier) != erased {
				return counts, nil, errLedgerVerification
			}
			var started auditEvent
			if erased {
				if retiredStarts == 0 {
					return counts, nil, errLedgerVerification
				}
				retiredStarts--
			} else if json.Unmarshal(start, &started) != nil || !message.Event.matchesStart(started) {
				return counts, nil, errLedgerVerification
			}
			counts.Terminal++
		default:
			return counts, nil, errLedgerVerification
		}
		counts.Events++
		head.Sequence, head.Digest = message.Sequence, message.Digest
		if len(expected) != 0 && expected[0].Installation == head.Installation && expected[0].Sequence == head.Sequence {
			if expected[0].Digest != head.Digest {
				return counts, nil, errAuditCheckpointMismatch
			}
			expected = expected[1:]
		}
	}
	if rows.Err() != nil || retiredStarts != 0 {
		return counts, nil, errLedgerVerification
	}
	if len(expected) != 0 {
		return counts, nil, errAuditCheckpointMismatch
	}
	if collectHeads && head.Sequence != 0 {
		heads = append(heads, head)
	}
	if err := checkpoint.verifyMetadata(ctx, tx); err != nil {
		return counts, nil, err
	}
	if err := expiry.verifyMetadata(ctx, tx); err != nil {
		return counts, nil, err
	}
	return counts, heads, nil
}
