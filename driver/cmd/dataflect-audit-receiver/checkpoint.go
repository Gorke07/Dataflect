package main

import (
	"bytes"
	"context"
	"database/sql"
	"errors"
	"io"
	"math"
)

const (
	auditEventCheckpointVersion     = 1
	auditReceiptCheckpointVersion   = 2
	auditOperationCheckpointVersion = 3
	maxAuditCheckpointHeads         = 2048
	maxAuditCheckpointBytes         = 768 << 10
)

var (
	errInvalidAuditCheckpoint   = errors.New("invalid audit checkpoint")
	errAuditCheckpointMismatch  = errors.New("the audit ledger does not contain the checkpointed history")
	errAuditCheckpointLimit     = errors.New("the audit ledger has too many installations for a checkpoint")
	errAuditReceiptTimeMismatch = errors.New("the audit ledger does not contain the checkpointed receipt times")
	errAuditOperationMismatch   = errors.New("the audit ledger does not contain the checkpointed operation metadata")
)

type auditCheckpoint struct {
	Version            int       `json:"version"`
	Heads              []receipt `json:"heads"`
	ReceiptTimeDigests []string  `json:"receipt_time_digests,omitempty"`
	OperationDigests   []string  `json:"operation_digests,omitempty"`
}

func readAuditCheckpoint(reader io.Reader) (auditCheckpoint, error) {
	data, err := io.ReadAll(io.LimitReader(reader, maxAuditCheckpointBytes+1))
	if err != nil || len(data) > maxAuditCheckpointBytes {
		return auditCheckpoint{}, errInvalidAuditCheckpoint
	}
	var checkpoint auditCheckpoint
	if err := decodeStrictJSON(bytes.NewReader(data), &checkpoint); err != nil || !checkpoint.valid() {
		return auditCheckpoint{}, errInvalidAuditCheckpoint
	}
	return checkpoint, nil
}

func (checkpoint auditCheckpoint) valid() bool {
	if len(checkpoint.Heads) == 0 || !validAuditCheckpointHeads(checkpoint.Heads) {
		return false
	}
	switch checkpoint.Version {
	case auditEventCheckpointVersion:
		return checkpoint.ReceiptTimeDigests == nil && checkpoint.OperationDigests == nil
	case auditReceiptCheckpointVersion:
		return checkpoint.OperationDigests == nil && validCheckpointDigests(checkpoint.ReceiptTimeDigests, len(checkpoint.Heads))
	case auditOperationCheckpointVersion:
		return validCheckpointDigests(checkpoint.ReceiptTimeDigests, len(checkpoint.Heads)) &&
			validCheckpointDigests(checkpoint.OperationDigests, len(checkpoint.Heads))
	default:
		return false
	}
}

func validCheckpointDigests(digests []string, count int) bool {
	if len(digests) != count {
		return false
	}
	for _, digest := range digests {
		if !hexString(digest, digestSize) {
			return false
		}
	}
	return true
}

func (checkpoint auditCheckpoint) verifyMetadata(ctx context.Context, tx *sql.Tx) error {
	for i, expected := range checkpoint.ReceiptTimeDigests {
		actual, err := auditReceiptTimeDigest(ctx, tx, checkpoint.Heads[i])
		if err != nil {
			return err
		}
		if actual != expected {
			return errAuditReceiptTimeMismatch
		}
	}
	for i, expected := range checkpoint.OperationDigests {
		actual, err := auditOperationDigest(ctx, tx, checkpoint.Heads[i])
		if err != nil {
			return err
		}
		if actual != expected {
			return errAuditOperationMismatch
		}
	}
	return nil
}

func captureAuditCheckpoint(ctx context.Context, tx *sql.Tx, heads []receipt) (auditCheckpoint, error) {
	checkpoint := auditCheckpoint{
		Version: auditOperationCheckpointVersion, Heads: heads,
		ReceiptTimeDigests: make([]string, len(heads)),
		OperationDigests:   make([]string, len(heads)),
	}
	for i, head := range heads {
		digest, err := auditReceiptTimeDigest(ctx, tx, head)
		if err != nil {
			return auditCheckpoint{}, err
		}
		checkpoint.ReceiptTimeDigests[i] = digest
		operationDigest, err := auditOperationDigest(ctx, tx, head)
		if err != nil {
			return auditCheckpoint{}, err
		}
		checkpoint.OperationDigests[i] = operationDigest
	}
	return checkpoint, nil
}

func validAuditCheckpointHeads(heads []receipt) bool {
	if len(heads) > maxAuditCheckpointHeads {
		return false
	}
	last := ""
	for _, head := range heads {
		if head.Version != wireVersion || !hexString(head.Installation, installationSize) || head.Installation <= last ||
			head.Sequence == 0 || head.Sequence > math.MaxInt64 || head.Digest == emptyDigest || !hexString(head.Digest, digestSize) {
			return false
		}
		last = head.Installation
	}
	return true
}
