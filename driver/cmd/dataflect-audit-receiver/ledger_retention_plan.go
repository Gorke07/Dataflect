package main

import (
	"context"
	"database/sql"
	"slices"
	"strings"
	"time"
)

type auditRetentionPlan struct {
	Version               int                      `json:"version"`
	Cutoff                time.Time                `json:"cutoff"`
	EligibleInstallations uint64                   `json:"eligible_installations"`
	EligibleEvents        uint64                   `json:"eligible_events"`
	EligibleOperations    uint64                   `json:"eligible_operations"`
	Installations         []auditRetentionFrontier `json:"installations"`
	EligibleCheckpoint    *auditCheckpoint         `json:"eligible_checkpoint,omitempty"`
	proposed              []receipt
}

type auditRetentionFrontier struct {
	Witness            receipt  `json:"witness"`
	Frontier           *receipt `json:"frontier"`
	EligibleEvents     uint64   `json:"eligible_events"`
	EligibleOperations uint64   `json:"eligible_operations"`
}

// planAuditRetentionSnapshot requires verification of the same transaction
// with these exact checkpoints. Verification establishes a contiguous chain
// and ensures each terminal event matches a distinct preceding start.
func planAuditRetentionSnapshot(ctx context.Context, tx *sql.Tx, expected []receipt, cutoff time.Time) (auditRetentionPlan, error) {
	return planAuditRetentionSnapshotWithExpiry(ctx, tx, expected, auditCheckpoint{}, cutoff)
}

// The caller must verify v4's exact expiry approval in the same transaction.
// Its authenticated frontiers already end on closed operations.
func planAuditRetentionSnapshotWithExpiry(
	ctx context.Context, tx *sql.Tx, expected []receipt, expiry auditCheckpoint, cutoff time.Time,
) (auditRetentionPlan, error) {
	if err := ctx.Err(); err != nil {
		return auditRetentionPlan{}, err
	}
	if !validAuditCheckpointHeads(expected) {
		return auditRetentionPlan{}, errInvalidAuditCheckpoint
	}
	var version int
	if err := tx.QueryRowContext(ctx, "PRAGMA main.user_version").Scan(&version); err != nil {
		return auditRetentionPlan{}, auditRetentionPlanReadError(ctx)
	}
	switch version {
	case 0, ledgerHeartbeatVersion, ledgerReceiptTimesVersion:
		if expiry.Version != 0 || expiry.Heads != nil || expiry.ReceiptTimeDigests != nil || expiry.OperationDigests != nil {
			return auditRetentionPlan{}, errInvalidAuditCheckpoint
		}
	case ledgerExpiryVersion:
		if expiry.Version != auditOperationCheckpointVersion || !expiry.valid() {
			return auditRetentionPlan{}, errInvalidAuditCheckpoint
		}
	default:
		return auditRetentionPlan{}, errLedgerVerification
	}

	proposed := make(map[string]receipt, len(expiry.Heads))
	for _, head := range expiry.Heads {
		proposed[head.Installation] = head
	}
	plan := auditRetentionPlan{Version: 1, Cutoff: cutoff.UTC(), Installations: make([]auditRetentionFrontier, 0, len(expected))}
	for _, witness := range expected {
		entry := auditRetentionFrontier{Witness: witness}
		floor := proposed[witness.Installation].Sequence
		if version >= ledgerReceiptTimesVersion && witness.Sequence > floor {
			frontier, err := retentionFrontier(ctx, tx, witness, floor, cutoff)
			if err != nil {
				return auditRetentionPlan{}, err
			}
			if frontier != nil {
				entry.Frontier = frontier
				entry.EligibleEvents = frontier.Sequence - floor
				entry.EligibleOperations = entry.EligibleEvents / 2
				proposed[witness.Installation] = *frontier
				if len(proposed) > maxAuditCheckpointHeads {
					return auditRetentionPlan{}, errAuditCheckpointLimit
				}
				plan.EligibleInstallations++
				plan.EligibleEvents += entry.EligibleEvents
				plan.EligibleOperations += entry.EligibleOperations
			}
		}
		plan.Installations = append(plan.Installations, entry)
	}
	if err := ctx.Err(); err != nil {
		return auditRetentionPlan{}, err
	}
	plan.proposed = make([]receipt, 0, len(proposed))
	for _, head := range proposed {
		plan.proposed = append(plan.proposed, head)
	}
	slices.SortFunc(plan.proposed, func(a, b receipt) int { return strings.Compare(a.Installation, b.Installation) })
	return plan, nil
}

func auditRetentionFrontiers(plan auditRetentionPlan) []receipt {
	return slices.Clone(plan.proposed)
}

func retentionFrontier(ctx context.Context, tx *sql.Tx, witness receipt, floor uint64, cutoff time.Time) (*receipt, error) {
	rows, err := tx.QueryContext(ctx, `SELECT e.sequence, e.digest, e.phase, t.received_at_ms
		FROM audit_events e LEFT JOIN audit_receipt_times t ON t.installation=e.installation AND t.sequence=e.sequence
		WHERE e.installation=? AND e.sequence>? AND e.sequence<=? ORDER BY e.sequence`, witness.Installation, floor, witness.Sequence)
	if err != nil {
		return nil, auditRetentionPlanReadError(ctx)
	}
	defer rows.Close()

	var pending uint64
	var lastClosed receipt
	for rows.Next() {
		var sequence uint64
		var digest string
		var phase int
		var received sql.NullInt64
		if rows.Scan(&sequence, &digest, &phase, &received) != nil {
			return nil, auditRetentionPlanReadError(ctx)
		}
		if !received.Valid || received.Int64 <= 0 || !time.UnixMilli(received.Int64).Before(cutoff) {
			break
		}
		switch {
		case phase == 0:
			pending++
		case phase == 1 && pending > 0:
			pending--
		default:
			return nil, errLedgerVerification
		}
		// Zero outstanding starts proves this prefix does not split any
		// operation, even when starts and terminals are interleaved.
		if pending == 0 {
			lastClosed = receipt{Version: wireVersion, Installation: witness.Installation, Sequence: sequence, Digest: digest}
		}
	}
	if rows.Err() != nil {
		return nil, auditRetentionPlanReadError(ctx)
	}
	if lastClosed.Sequence == 0 {
		return nil, nil
	}
	return &lastClosed, nil
}

func auditRetentionPlanReadError(ctx context.Context) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	return errLedgerVerification
}
