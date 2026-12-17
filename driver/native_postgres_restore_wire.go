package main

import (
	"bytes"
	"context"
	"encoding/binary"
	"encoding/json"
	"errors"
	"io"
	"time"
	"unicode/utf8"
)

const (
	nativePostgresRestoreCLI         = "--native-postgres-restore"
	nativeMySQLRestoreCLI            = "--native-mysql-restore"
	nativePostgresRestoreReview      = "native-postgres-restore-review"
	nativePostgresRestoreApply       = "native-postgres-restore-apply"
	nativePostgresRestoreHeaderLimit = 128 << 10
)

type nativePostgresRestoreRequest struct {
	operation   string
	source      source
	destination string
	environment string
	review      *postgresRestoreReview
}

type nativePostgresRestoreIssue struct {
	Code    string                 `json:"code"`
	Outcome postgresRestoreOutcome `json:"outcome"`
}

type nativePostgresRestoreReply struct {
	Review *postgresRestoreReview      `json:"review,omitempty"`
	Result *postgresRestoreResult      `json:"result,omitempty"`
	Issue  *nativePostgresRestoreIssue `json:"issue,omitempty"`
}

func runNativeServerRestore(ctx context.Context, input io.Reader, output io.Writer, engine string) error {
	ctx, cancel := context.WithTimeout(ctx, postgresBackupTimeout)
	defer cancel()
	input, finish := cancellableRecoveryInput(ctx, input)
	defer finish()
	deadline, _ := ctx.Deadline()
	if file, ok := input.(interface{ SetReadDeadline(time.Time) error }); ok {
		_ = file.SetReadDeadline(deadline)
		stop := context.AfterFunc(ctx, func() { _ = file.SetReadDeadline(time.Now()) })
		defer stop()
	}
	if file, ok := output.(interface{ SetWriteDeadline(time.Time) error }); ok {
		// Allow time to return an outcome even if its operation was cancelled.
		_ = file.SetWriteDeadline(deadline.Add(time.Second))
	}

	reply := getNativeServerRestoreReply(ctx, input, engine)
	return json.NewEncoder(output).Encode(reply)
}

func getNativeServerRestoreReply(ctx context.Context, input io.Reader, engine string) nativePostgresRestoreReply {
	outcome := postgresRestoreBeforeCreation
	var err error
	if err = ctx.Err(); err == nil {
		var req nativePostgresRestoreRequest
		req, err = decodeNativeServerRestoreRequest(input, engine)
		if ctx.Err() != nil {
			err = ctx.Err()
		}
		if err == nil {
			reviewBackup, restoreBackup := reviewPostgresRestore, restorePostgresBackup
			if engine == "mysql" {
				reviewBackup, restoreBackup = reviewMySQLRestore, restoreMySQLBackup
			}
			if req.review == nil {
				var review postgresRestoreReview
				review, err = reviewBackup(ctx, req.source, input, req.destination, req.environment)
				if err == nil {
					return nativePostgresRestoreReply{Review: &review}
				}
			} else {
				var result postgresRestoreResult
				result, err = restoreBackup(ctx, req.source, input, *req.review)
				if err == nil {
					return nativePostgresRestoreReply{Result: &result}
				}
				outcome = result.Outcome
			}
		}
	}
	return nativePostgresRestoreReply{Issue: &nativePostgresRestoreIssue{Code: nativePostgresRestoreIssueCode(err), Outcome: outcome}}
}

func decodeNativeServerRestoreRequest(input io.Reader, engine string) (nativePostgresRestoreRequest, error) {
	var req nativePostgresRestoreRequest
	var header [4]byte
	if _, err := io.ReadFull(input, header[:]); err != nil {
		return req, errPostgresRestoreInvalid
	}
	size := binary.BigEndian.Uint32(header[:])
	if size == 0 || size > nativePostgresRestoreHeaderLimit {
		return req, errPostgresRestoreInvalid
	}
	data := make([]byte, size)
	if _, err := io.ReadFull(input, data); err != nil || !utf8.Valid(data) || !validJSONLSurrogates(data) {
		return req, errPostgresRestoreInvalid
	}

	err := parseDatabasePolicyObject(data, func(key string, decoder *json.Decoder) error {
		switch key {
		case "operation":
			return decodeRestoreValue(decoder, &req.operation)
		case "source":
			return decodeRestoreSource(decoder, &req.source)
		case "destination":
			return decodeRestoreValue(decoder, &req.destination)
		case "environment":
			return decodeRestoreValue(decoder, &req.environment)
		case "review":
			req.review = new(postgresRestoreReview)
			return decodeRestoreReview(decoder, req.review)
		default:
			return errPostgresRestoreInvalid
		}
	})
	review, apply := nativePostgresRestoreReview, nativePostgresRestoreApply
	if engine == "mysql" {
		review, apply = "native-mysql-restore-review", "native-mysql-restore-apply"
	} else if engine != "postgres" {
		return req, errPostgresRestoreInvalid
	}
	if err != nil || req.source.Engine != engine || req.destination == "" || req.environment == "" ||
		req.operation != review && req.operation != apply {
		return req, errPostgresRestoreInvalid
	}
	if req.operation == review {
		if req.review != nil || !req.source.ReadOnly {
			return req, errPostgresRestoreInvalid
		}
	} else if req.review == nil || req.source.ReadOnly ||
		req.review.Destination != req.destination || req.review.Environment != req.environment {
		return req, errPostgresRestoreInvalid
	}
	return req, nil
}

func decodeRestoreValue(decoder *json.Decoder, destination any) error {
	var raw json.RawMessage
	if err := decoder.Decode(&raw); err != nil || bytes.Equal(raw, []byte("null")) {
		return errPostgresRestoreInvalid
	}
	return json.Unmarshal(raw, destination)
}

func decodeRestoreSource(decoder *json.Decoder, config *source) error {
	var raw json.RawMessage
	if err := decoder.Decode(&raw); err != nil {
		return errPostgresRestoreInvalid
	}
	var sessionTimeZone *string
	fields := map[string]any{
		"engine": &config.Engine, "path": &config.Path, "host": &config.Host, "port": &config.Port,
		"database": &config.Database, "user": &config.User, "password": &config.Password,
		"local_plaintext": &config.LocalPlaintext, "ca_certificate_pem": &config.CACertificatePEM,
		"client_certificate_pem": &config.ClientCertificatePEM, "client_private_key_pem": &config.ClientPrivateKeyPEM,
		"mysql_session_time_zone": &sessionTimeZone,
		"read_only":               &config.ReadOnly, "ssh_bastion": &config.SSHBastion,
	}
	if err := decodeRestoreObject(raw, fields); err != nil {
		return err
	}
	if sessionTimeZone != nil {
		if config.Engine != "mysql" || !validMySQLProfileTimeZone(*sessionTimeZone) {
			return errMySQLSessionTimeZone
		}
		config.MySQLSessionTimeZone = *sessionTimeZone
	}
	return nil
}

func decodeRestoreReview(decoder *json.Decoder, review *postgresRestoreReview) error {
	var raw json.RawMessage
	if err := decoder.Decode(&raw); err != nil {
		return errPostgresRestoreInvalid
	}
	review.Objects = -1 // Distinguish a valid zero from a missing field.
	fields := map[string]any{
		"destination": &review.Destination, "environment": &review.Environment,
		"digest": &review.Digest, "bytes": &review.Bytes, "objects": &review.Objects,
	}
	if err := decodeRestoreObject(raw, fields); err != nil ||
		review.Bytes <= 5 || review.Bytes > postgresBackupArchiveLimit ||
		review.Objects < 0 || !validNativeTransferDigest(review.Digest) {
		return errPostgresRestoreInvalid
	}
	return nil
}

func decodeRestoreObject(raw []byte, fields map[string]any) error {
	return parseDatabasePolicyObject(raw, func(key string, decoder *json.Decoder) error {
		destination, known := fields[key]
		if !known {
			return errPostgresRestoreInvalid
		}
		return decodeRestoreValue(decoder, destination)
	})
}

func nativePostgresRestoreIssueCode(err error) string {
	switch {
	case errors.Is(err, errPostgresRestoreInvalid):
		return "invalid_request"
	case errors.Is(err, errPostgresRestoreArchive), errors.Is(err, errPostgresArchiveInvalid):
		return "archive_invalid"
	case errors.Is(err, errPostgresBackupTooLarge):
		return "too_large"
	case errors.Is(err, errPostgresToolsUnavailable):
		return "tools_unavailable"
	case errors.Is(err, errPostgresRestoreOccupied):
		return "occupied"
	case errors.Is(err, errPostgresRestorePermissions):
		return "permissions"
	case errors.Is(err, errPostgresRestoreReviewChanged):
		return "review_changed"
	case errors.Is(err, errMySQLRestoreUnsupported):
		return "unsupported"
	case errors.Is(err, errDatabasePolicyDenied):
		return "policy_denied"
	case errors.Is(err, context.Canceled), errors.Is(err, context.DeadlineExceeded):
		return "cancelled"
	default:
		return "failed"
	}
}
