package main

import (
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/binary"
	"encoding/hex"
	"math"
)

const operationDigestDomain = "codeyard-audit-operation-metadata-v1\x00"

// auditOperationDigest binds an installation's audited operation metadata to
// an exact event prefix in the caller's SQLite snapshot. It deliberately
// does not read any event payload. The caller verifies the ledger schema
// and uses an independent checkpoint to authenticate this commitment.
//
// The seed is SHA-256(domain || installation), where installation is its 32
// lowercase ASCII hex bytes. Each step hashes the previous raw 32 bytes,
// eight-byte big-endian sequence, 64 lowercase ASCII event digest bytes,
// 32 lowercase ASCII operation ID bytes, and one byte for phase (0 or 1).
func auditOperationDigest(ctx context.Context, tx *sql.Tx, head receipt) (string, error) {
	if err := ctx.Err(); err != nil {
		return "", err
	}
	if head.Version != wireVersion || !hexString(head.Installation, installationSize) || head.Sequence == 0 ||
		head.Sequence > math.MaxInt64 || head.Digest == emptyDigest || !hexString(head.Digest, digestSize) {
		return "", errLedgerVerification
	}
	failure := func() (string, error) {
		if err := ctx.Err(); err != nil {
			return "", err
		}
		return "", errLedgerVerification
	}

	rows, err := tx.QueryContext(ctx, `SELECT
	  CASE WHEN typeof(sequence)='integer' THEN sequence END,
	  CASE WHEN typeof(digest)='text' AND length(CAST(digest AS BLOB))=64 THEN digest END,
	  CASE WHEN typeof(operation_id)='text' AND length(CAST(operation_id AS BLOB))=32 THEN operation_id END,
	  CASE WHEN typeof(phase)='integer' THEN phase END
	  FROM main.audit_events
	  WHERE installation=? AND sequence<=?
	  ORDER BY sequence`, head.Installation, head.Sequence)
	if err != nil {
		return failure()
	}
	defer rows.Close()

	rolling := sha256.Sum256([]byte(operationDigestDomain + head.Installation))
	next := uint64(1)
	lastDigest := ""
	for rows.Next() {
		var sequence uint64
		var digest, operation string
		var phase byte
		if err := rows.Scan(&sequence, &digest, &operation, &phase); err != nil ||
			sequence != next || sequence > head.Sequence ||
			!hexString(digest, digestSize) || digest == emptyDigest ||
			!hexString(operation, installationSize) || phase > 1 {
			return failure()
		}
		rolling = extendOperationDigest(rolling, sequence, digest, operation, phase)
		next++
		lastDigest = digest
	}
	if rows.Err() != nil || next != head.Sequence+1 || lastDigest != head.Digest {
		return failure()
	}
	if err := ctx.Err(); err != nil {
		return "", err
	}
	return hex.EncodeToString(rolling[:]), nil
}

func extendOperationDigest(previous [sha256.Size]byte, sequence uint64, digest, operation string, phase byte) [sha256.Size]byte {
	var encoded [sha256.Size + 8 + digestSize + installationSize + 1]byte
	input := append(encoded[:0], previous[:]...)
	input = binary.BigEndian.AppendUint64(input, sequence)
	input = append(input, digest...)
	input = append(input, operation...)
	input = append(input, phase)
	return sha256.Sum256(input)
}
