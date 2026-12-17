package main

import (
	"context"
	"database/sql"
	"errors"
)

// SQLite stored this canonical form in v1 ledgers created with IF NOT EXISTS.
const ledgerSchema = `CREATE TABLE audit_events (
  installation TEXT NOT NULL,
  sequence INTEGER NOT NULL CHECK (sequence > 0),
  digest TEXT NOT NULL,
  previous_digest TEXT NOT NULL,
  operation_id TEXT NOT NULL,
  phase INTEGER NOT NULL CHECK (phase IN (0, 1)),
  event BLOB NOT NULL,
  PRIMARY KEY (installation, sequence),
  UNIQUE (installation, operation_id, phase)
) WITHOUT ROWID`

const ledgerHeartbeatSchema = `CREATE TABLE audit_heartbeats (
  installation TEXT NOT NULL PRIMARY KEY,
  last_seen_ms INTEGER NOT NULL CHECK (last_seen_ms > 0)
) WITHOUT ROWID`

const ledgerReceiptTimesSchema = `CREATE TABLE audit_receipt_times (
  installation TEXT NOT NULL,
  sequence INTEGER NOT NULL CHECK (sequence > 0),
  received_at_ms INTEGER NOT NULL CHECK (received_at_ms > 0),
  PRIMARY KEY (installation, sequence)
) WITHOUT ROWID`

const ledgerExpirySchema = `CREATE TABLE audit_expiry_frontiers (
  installation TEXT NOT NULL PRIMARY KEY,
  sequence INTEGER NOT NULL CHECK (sequence > 0)
) WITHOUT ROWID`

const ledgerHeartbeatVersion = 2
const ledgerReceiptTimesVersion = 3
const ledgerExpiryVersion = 4

var errLedgerSchema = errors.New("the audit ledger schema is not canonical")

type ledgerSchemaQueryer interface {
	queryRow
	QueryContext(context.Context, string, ...any) (*sql.Rows, error)
}

func verifyLedgerSchema(ctx context.Context, db ledgerSchemaQueryer) error {
	version, err := verifyLedgerSchemaVersion(ctx, db)
	if err != nil {
		return err
	}
	if version >= ledgerReceiptTimesVersion {
		if err := verifyLedgerReceiptTimes(ctx, db); err != nil {
			return err
		}
	}
	if version == ledgerExpiryVersion {
		_, err = readAuditExpiryFrontiers(ctx, db)
	}
	return err
}

func verifyLedgerSchemaVersion(ctx context.Context, db ledgerSchemaQueryer) (int, error) {
	var version int
	if err := db.QueryRowContext(ctx, "PRAGMA main.user_version").Scan(&version); err != nil || version != 0 && version != ledgerHeartbeatVersion && version != ledgerReceiptTimesVersion && version != ledgerExpiryVersion {
		return 0, errLedgerSchema
	}
	rows, err := db.QueryContext(ctx, `SELECT type,name,tbl_name,rootpage,sql
		FROM main.sqlite_schema ORDER BY type COLLATE BINARY,name COLLATE BINARY LIMIT 6`)
	if err != nil {
		return 0, errLedgerSchema
	}
	defer rows.Close()

	type schemaObject struct {
		kind, name, table string
		definition        sql.NullString
	}
	expected := []schemaObject{
		{"index", "sqlite_autoindex_audit_events_2", "audit_events", sql.NullString{}},
		{"table", "audit_events", "audit_events", sql.NullString{String: ledgerSchema, Valid: true}},
	}
	if version == ledgerExpiryVersion {
		expected = append(expected, schemaObject{"table", "audit_expiry_frontiers", "audit_expiry_frontiers", sql.NullString{String: ledgerExpirySchema, Valid: true}})
	}
	if version >= ledgerHeartbeatVersion {
		expected = append(expected, schemaObject{"table", "audit_heartbeats", "audit_heartbeats", sql.NullString{String: ledgerHeartbeatSchema, Valid: true}})
	}
	if version >= ledgerReceiptTimesVersion {
		expected = append(expected, schemaObject{"table", "audit_receipt_times", "audit_receipt_times", sql.NullString{String: ledgerReceiptTimesSchema, Valid: true}})
	}
	pages := make(map[int64]bool, len(expected))
	for _, object := range expected {
		var kind, name, table string
		var page int64
		var definition sql.NullString
		if !rows.Next() || rows.Scan(&kind, &name, &table, &page, &definition) != nil ||
			kind != object.kind || name != object.name || table != object.table ||
			page < 2 || pages[page] || definition != object.definition {
			return 0, errLedgerSchema
		}
		pages[page] = true
	}
	if rows.Next() || rows.Err() != nil {
		return 0, errLedgerSchema
	}
	return version, nil
}

// Legacy events have no receipt timestamp. Every recorded timestamp must
// belong to an accepted event and be a positive integer from the server clock.
func verifyLedgerReceiptTimes(ctx context.Context, db queryRow) error {
	var invalid bool
	err := db.QueryRowContext(ctx, `SELECT EXISTS (
	  SELECT 1 FROM main.audit_receipt_times AS receipt
	  WHERE typeof(receipt.installation) <> 'text'
	     OR length(CAST(receipt.installation AS BLOB)) <> 32
	     OR length(receipt.installation) <> 32
	     OR receipt.installation GLOB '*[^0-9a-f]*'
	     OR typeof(receipt.sequence) <> 'integer'
	     OR receipt.sequence <= 0
	     OR typeof(receipt.received_at_ms) <> 'integer'
	     OR receipt.received_at_ms <= 0
	     OR NOT EXISTS (
	       SELECT 1 FROM main.audit_events AS event
	       WHERE event.installation=receipt.installation AND event.sequence=receipt.sequence
	     )
	)`).Scan(&invalid)
	if err != nil || invalid {
		return errLedgerSchema
	}
	return nil
}

// readAuditExpiryFrontiers validates and returns the structurally recorded
// boundaries after the caller has identified the canonical v4 schema. It
// does not authenticate a boundary against independent expiry evidence.
func readAuditExpiryFrontiers(ctx context.Context, db ledgerSchemaQueryer) (map[string]uint64, error) {
	rows, err := db.QueryContext(ctx, `SELECT
		CASE WHEN typeof(installation)='text' AND length(CAST(installation AS BLOB))=32 THEN installation END,
		CASE WHEN typeof(sequence)='integer' THEN sequence END
		FROM main.audit_expiry_frontiers ORDER BY installation COLLATE BINARY LIMIT ?`, maxAuditCheckpointHeads+1)
	if err != nil {
		return nil, errLedgerSchema
	}
	defer rows.Close()

	frontiers := make(map[string]uint64)
	last := ""
	for rows.Next() {
		var installation string
		var sequence uint64
		if rows.Scan(&installation, &sequence) != nil || !hexString(installation, installationSize) ||
			installation <= last || sequence == 0 || len(frontiers) == maxAuditCheckpointHeads {
			return nil, errLedgerSchema
		}
		frontiers[installation] = sequence
		last = installation
	}
	if rows.Err() != nil || len(frontiers) == 0 || ctx.Err() != nil {
		return nil, errLedgerSchema
	}
	return frontiers, nil
}

func initializeLedger(ctx context.Context, db *sql.DB, created bool, expiry auditCheckpoint) error {
	conn, err := db.Conn(ctx)
	if err != nil {
		return err
	}
	defer conn.Close()
	if _, err := conn.ExecContext(ctx, "PRAGMA trusted_schema=OFF"); err != nil {
		return err
	}

	tx, err := conn.BeginTx(ctx, nil)
	if err != nil {
		return err
	}
	defer tx.Rollback()
	if created {
		if _, err := tx.ExecContext(ctx, ledgerSchema); err != nil {
			return err
		}
	}
	version, err := verifyLedgerSchemaVersion(ctx, tx)
	if err != nil {
		return err
	}
	// Authenticate the compacted ledger on the connection the server will use,
	// before committing any change or enabling WAL.
	if (version == ledgerExpiryVersion) != (expiry.Version != 0) {
		return errAuditExpiryProof
	}
	if version == ledgerExpiryVersion {
		if _, _, err := verifyAuditLedgerWithCheckpoint(ctx, tx, expiry, false); err != nil {
			return err
		}
	} else if !created {
		var expiredBody bool
		if err := tx.QueryRowContext(ctx, "SELECT EXISTS (SELECT 1 FROM main.audit_events WHERE length(event)=0)").Scan(&expiredBody); err != nil || expiredBody {
			return errLedgerSchema
		}
	}
	if version == 0 {
		if _, err := tx.ExecContext(ctx, ledgerHeartbeatSchema); err != nil {
			return err
		}
	}
	if version < ledgerReceiptTimesVersion {
		if _, err := tx.ExecContext(ctx, ledgerReceiptTimesSchema+"; PRAGMA main.user_version=3"); err != nil {
			return err
		}
	}
	if err := verifyLedgerSchema(ctx, tx); err != nil {
		return err
	}
	if err := tx.Commit(); err != nil {
		return err
	}
	var mode string
	if err := conn.QueryRowContext(ctx, "PRAGMA main.journal_mode=WAL").Scan(&mode); err != nil {
		return err
	}
	if mode != "wal" {
		return errors.New("the audit ledger could not enable its write-ahead log")
	}
	return nil
}
