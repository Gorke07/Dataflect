package main

import (
	"context"
	"database/sql"
	"errors"
	"net/url"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"time"
)

type fleetStatus struct {
	Version       int                       `json:"version"`
	Installations []fleetInstallationStatus `json:"installations"`
}

type fleetInstallationStatus struct {
	Installation string `json:"installation"`
	State        string `json:"state"`
	Sequence     uint64 `json:"sequence"`
	LastSeenMS   *int64 `json:"last_seen_ms,omitempty"`
}

var errFleetStatus = errors.New("could not read the audit receiver fleet status")

func readFleetStatus(config receiverConfig, now time.Time, staleAfter time.Duration) (fleetStatus, error) {
	nowMS, staleMS := now.UnixMilli(), staleAfter.Milliseconds()
	if nowMS <= 0 || staleAfter < time.Second || staleAfter > 24*time.Hour {
		return fleetStatus{}, errFleetStatus
	}
	if _, err := newCredentialSnapshot(config.Installations); err != nil {
		return fleetStatus{}, errFleetStatus
	}
	path, err := fleetLedgerPath(config.Database)
	if err != nil {
		return fleetStatus{}, err
	}

	// A read-only WAL transaction includes committed frames from a live
	// collector. An immutable URI would ignore those updates.
	parameters := url.Values{"mode": {"ro"}, "_query_only": {"1"}, "_busy_timeout": {"1000"}}
	db, err := sql.Open("sqlite3", ledgerURI(path, parameters))
	if err != nil {
		return fleetStatus{}, errFleetStatus
	}
	defer db.Close()
	db.SetMaxOpenConns(1)
	ctx, cancel := context.WithTimeout(context.Background(), 4*time.Second)
	defer cancel()
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return fleetStatus{}, errFleetStatus
	}
	defer tx.Rollback()
	if _, err := tx.ExecContext(ctx, "PRAGMA trusted_schema=OFF"); err != nil {
		return fleetStatus{}, errFleetStatus
	}
	version, err := verifyLedgerSchemaVersion(ctx, tx)
	if err != nil {
		return fleetStatus{}, errFleetStatus
	}
	if version == ledgerExpiryVersion || config.ExpiryCheckpoint != "" {
		expiry, err := loadIndependentExpiryCheckpoint(path, config.ExpiryCheckpoint)
		if err != nil {
			return fleetStatus{}, err
		}
		if _, _, err := verifyAuditLedgerWithProofs(ctx, tx, auditCheckpoint{}, expiry, false); err != nil {
			return fleetStatus{}, err
		}
	}

	ids := make([]string, 0, len(config.Installations))
	for _, installation := range config.Installations {
		ids = append(ids, installation.ID)
	}
	slices.Sort(ids)
	status := fleetStatus{Version: 1, Installations: make([]fleetInstallationStatus, 0, len(ids))}
	for _, id := range ids {
		head, err := readHead(ctx, tx, id)
		if err != nil || !hexString(head.Digest, digestSize) || (head.Sequence == 0) != (head.Digest == emptyDigest) {
			return fleetStatus{}, errFleetStatus
		}
		row := fleetInstallationStatus{Installation: id, State: "never_seen", Sequence: head.Sequence}
		if version >= ledgerHeartbeatVersion {
			var seen int64
			err := tx.QueryRowContext(ctx, "SELECT last_seen_ms FROM audit_heartbeats WHERE installation=?", id).Scan(&seen)
			switch {
			case errors.Is(err, sql.ErrNoRows):
			case err != nil || seen <= 0:
				return fleetStatus{}, errFleetStatus
			case seen > nowMS || nowMS-seen >= staleMS:
				row.State = "stale"
				row.LastSeenMS = &seen
			default:
				row.State = "online"
				row.LastSeenMS = &seen
			}
		}
		status.Installations = append(status.Installations, row)
	}
	if err := tx.Commit(); err != nil {
		return fleetStatus{}, errFleetStatus
	}
	return status, nil
}

func fleetLedgerPath(path string) (string, error) {
	if !filepath.IsAbs(path) {
		return "", errFleetStatus
	}
	path = filepath.Clean(path)
	parent, err := os.Lstat(filepath.Dir(path))
	if err != nil || !parent.IsDir() || runtime.GOOS != "windows" && parent.Mode().Perm()&0o077 != 0 {
		return "", errFleetStatus
	}
	for _, suffix := range []string{"", "-wal", "-shm", "-journal"} {
		info, err := os.Lstat(path + suffix)
		if suffix != "" && errors.Is(err, os.ErrNotExist) {
			continue
		}
		if err != nil || !validLedgerFile(info) {
			return "", errFleetStatus
		}
	}
	return path, nil
}
