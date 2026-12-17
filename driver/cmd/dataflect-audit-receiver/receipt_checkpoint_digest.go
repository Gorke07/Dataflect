package main

import (
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/binary"
	"encoding/hex"
	"math"
)

const receiptTimeDigestDomain = "codeyard-audit-receipt-times-v1\x00"

// auditReceiptTimeDigest commits to one verified event prefix and its
// collector timestamps in the caller's SQLite snapshot. The rolling seed
// is SHA-256(domain || installation), with the installation's 32 lowercase
// ASCII hex bytes. Each next digest hashes the previous raw 32 bytes, an
// eight-byte big-endian sequence, the 64 lowercase ASCII hex bytes of the
// stored event digest, then a one-byte timestamp tag. Tag 0 ends the step.
// Tag 1 is followed by an eight-byte big-endian positive int64 epoch millis.
// No timestamp row, including ones absent in legacy ledgers, encodes tag 0.
func auditReceiptTimeDigest(ctx context.Context, tx *sql.Tx, head receipt) (string, error) {
	if err := ctx.Err(); err != nil {
		return "", err
	}
	if head.Version != wireVersion || !hexString(head.Installation, installationSize) || head.Sequence == 0 ||
		head.Sequence > math.MaxInt64 || head.Digest == emptyDigest || !hexString(head.Digest, digestSize) {
		return "", errLedgerVerification
	}

	version, err := verifyLedgerSchemaVersion(ctx, tx)
	if err != nil {
		return receiptTimeDigestFailure(ctx)
	}
	const columns = `SELECT CASE WHEN typeof(event.sequence)='integer' THEN event.sequence END,
		CASE WHEN typeof(event.digest)='text' AND length(CAST(event.digest AS BLOB))=64 THEN event.digest END`
	const bounds = ` WHERE event.installation=? AND event.sequence<=? ORDER BY event.sequence`
	query := columns + `, FALSE, NULL FROM main.audit_events AS event` + bounds
	if version >= ledgerReceiptTimesVersion {
		query = columns + `, times.sequence IS NOT NULL,
			CASE WHEN typeof(times.received_at_ms)='integer' THEN times.received_at_ms END
			FROM main.audit_events AS event
			LEFT JOIN main.audit_receipt_times AS times
			  ON times.installation=event.installation AND times.sequence=event.sequence` + bounds
	}
	rows, err := tx.QueryContext(ctx, query, head.Installation, head.Sequence)
	if err != nil {
		return receiptTimeDigestFailure(ctx)
	}
	defer rows.Close()

	rolling := sha256.Sum256([]byte(receiptTimeDigestDomain + head.Installation))
	next := uint64(1)
	lastDigest := ""
	for rows.Next() {
		var sequence uint64
		var eventDigest string
		var recorded bool
		var timestamp sql.NullInt64
		if err := rows.Scan(&sequence, &eventDigest, &recorded, &timestamp); err != nil ||
			sequence != next || sequence > head.Sequence ||
			!hexString(eventDigest, digestSize) || eventDigest == emptyDigest ||
			recorded != timestamp.Valid || recorded && timestamp.Int64 <= 0 {
			return receiptTimeDigestFailure(ctx)
		}
		rolling = extendReceiptTimeDigest(rolling, sequence, eventDigest, timestamp)
		next++
		lastDigest = eventDigest
	}
	if rows.Err() != nil || next != head.Sequence+1 || lastDigest != head.Digest {
		return receiptTimeDigestFailure(ctx)
	}
	if err := ctx.Err(); err != nil {
		return "", err
	}
	return hex.EncodeToString(rolling[:]), nil
}

func extendReceiptTimeDigest(previous [sha256.Size]byte, sequence uint64, digest string, timestamp sql.NullInt64) [sha256.Size]byte {
	var encoded [sha256.Size + 8 + digestSize + 1 + 8]byte
	input := append(encoded[:0], previous[:]...)
	input = binary.BigEndian.AppendUint64(input, sequence)
	input = append(input, digest...)
	if timestamp.Valid {
		input = append(input, 1)
		input = binary.BigEndian.AppendUint64(input, uint64(timestamp.Int64))
	} else {
		input = append(input, 0)
	}
	return sha256.Sum256(input)
}

func receiptTimeDigestFailure(ctx context.Context) (string, error) {
	if err := ctx.Err(); err != nil {
		return "", err
	}
	return "", errLedgerVerification
}
