package main

import (
	"context"
	"database/sql"
	"encoding/hex"
	"errors"
	"net"
	"slices"
	"strings"
)

const nativeDataTransferOperation = "native-data-transfer"
const nativeDataTransferMaxRows = 50
const nativeDataTransferMaxSQLBytes = 512 << 10

type nativeDataTransferRequest struct {
	Source       source                        `json:"source"`
	Object       object                        `json:"object"`
	Environment  string                        `json:"environment"`
	SourceLayout string                        `json:"source_layout"`
	TargetLayout string                        `json:"target_layout"`
	Rows         []nativeDataTransferSelection `json:"rows"`
	Review       bool                          `json:"review,omitempty"`
}

type nativeDataTransferSelection struct {
	Key            []string      `json:"key,omitempty"`
	SourceRevision *string       `json:"source_revision,omitempty"`
	TargetRevision *string       `json:"target_revision,omitempty"`
	SignedKey      []int64       `json:"signed_key,omitempty"`
	TypedKey       nativeDataKey `json:"typed_key,omitempty"`
}

type nativeDataTransferResult struct {
	Rows       int      `json:"rows"`
	Statements []string `json:"statements,omitempty"`
}

func nativeDataTransferIssueResponse(code string) response {
	return response{
		NativeDataTransferIssue: &nativeDataIssue{Code: code},
		ChangeOutcomeUnknown:    code == "commit_unconfirmed",
	}
}

func validateNativeDataTransfer(req request) string {
	input := req.NativeDataTransfer
	engine := req.Source.Engine
	if input == nil || (engine != "postgres" && engine != "mysql") || input.Source.Engine != engine ||
		req.Source.ReadOnly != input.Review || !input.Source.ReadOnly || req.Source.Path != "" || input.Source.Path != "" ||
		!validNativeTransferTable(req.Object) || !validNativeTransferTable(input.Object) ||
		sameNativeTransferTarget(req.Source, req.Object, input.Source, input.Object) ||
		(input.Environment != "development" && input.Environment != "staging") ||
		req.Transfer.Path != "" || req.Transfer.ReviewedDigest != "" || len(req.Transfer.Columns) != 0 ||
		req.NativeImport != nil || req.NativeReview != nil || req.SQL != "" || req.Browse != nil ||
		req.Filters != nil || req.Sorts != nil || req.Parameters != nil || len(req.Changes) != 0 ||
		req.Page != 0 || req.SQLCursor != nil || req.SQLSpan != nil || req.QueryTimeoutSeconds != nil ||
		req.QueryRowLimit != nil || req.SchemaName != nil || req.SelectColumns != nil ||
		req.ReviewedChangeDigest != "" || req.Migration != nil || req.QueryBundle != nil ||
		req.PreviewCSV != nil || req.ConnectionTemplate != nil || req.IndexName != nil ||
		req.TriggerName != nil || req.ObjectSearch != (objectSearch{}) || req.Row != nil || req.Field != "" || req.FieldKind != "" ||
		!validNativeTransferDigest(input.SourceLayout) || !validNativeTransferDigest(input.TargetLayout) ||
		len(input.Rows) == 0 {
		return "invalid_request"
	}
	if len(input.Rows) > nativeDataTransferMaxRows {
		return "limit"
	}
	seen := make(map[string]bool, len(input.Rows))
	first := input.Rows[0]
	indexed := first.SignedKey != nil || first.TypedKey != nil
	if indexed && !req.nativeInvocation {
		return "invalid_request"
	}
	for _, row := range input.Rows {
		if (row.SignedKey != nil) != (first.SignedKey != nil) || (row.TypedKey != nil) != (first.TypedKey != nil) ||
			(row.SourceRevision == nil && row.TargetRevision == nil) ||
			(row.SourceRevision != nil && !validNativeTransferDigest(*row.SourceRevision)) ||
			(row.TargetRevision != nil && !validNativeTransferDigest(*row.TargetRevision)) {
			return "invalid_request"
		}
		if indexed {
			if row.Key != nil || row.SignedKey != nil && row.TypedKey != nil || row.SourceRevision == nil {
				return "invalid_request"
			}
			if row.TypedKey != nil {
				if !row.TypedKey.hasTypedPart() || !row.TypedKey.supportsEngine(engine) ||
					len(row.TypedKey) > nativeDataScanMaxKey || !row.TypedKey.sameShape(first.TypedKey) {
					return "invalid_request"
				}
			} else if len(row.SignedKey) == 0 || len(row.SignedKey) > nativeDataScanMaxKey || len(row.SignedKey) != len(first.SignedKey) {
				return "invalid_request"
			}
		} else {
			if len(row.Key) == 0 || len(row.Key) > nativeDataMaxColumns {
				return "invalid_request"
			}
			for _, key := range row.Key {
				if !validNativeTransferDigest(key) {
					return "invalid_request"
				}
			}
		}
		key := row.identity()
		if seen[key] {
			return "invalid_request"
		}
		seen[key] = true
	}
	return ""
}

func sameNativeTransferTarget(a source, first object, b source, second object) bool {
	if first != second || a.Port != b.Port || !strings.EqualFold(a.SSHBastion, b.SSHBastion) ||
		(a.Engine == "postgres" && a.Database != b.Database) {
		return false
	}
	if strings.EqualFold(strings.TrimSuffix(a.Host, "."), strings.TrimSuffix(b.Host, ".")) {
		return true
	}
	firstIP, secondIP := net.ParseIP(a.Host), net.ParseIP(b.Host)
	return firstIP != nil && firstIP.Equal(secondIP)
}

func validNativeTransferTable(item object) bool {
	return item.Kind == "table" && validBrowseColumnName(item.Schema) && validBrowseColumnName(item.Name)
}

func validNativeTransferDigest(digest string) bool {
	if len(digest) != 64 || digest != strings.ToLower(digest) {
		return false
	}
	_, err := hex.DecodeString(digest)
	return err == nil
}

func executeNativeDataTransfer(ctx context.Context, req request) response {
	if code := validateNativeDataTransfer(req); code != "" {
		return nativeDataTransferIssueResponse(code)
	}
	ctx, cancel := context.WithTimeout(ctx, operationTimeout(req.Operation))
	defer cancel()
	result := nativeDataTransferResult{Rows: len(req.NativeDataTransfer.Rows)}
	if err := runNativeDataTransfer(ctx, req, &result); err != nil {
		if errors.Is(err, errDatabasePolicyDenied) {
			return databasePolicyDeniedResponse()
		}
		var issue *nativeDataIssue
		if errors.As(err, &issue) && issue.Code == "commit_unconfirmed" {
			return nativeDataTransferIssueResponse(issue.Code)
		}
		if ctx.Err() != nil {
			return nativeDataTransferIssueResponse("cancelled")
		}
		if errors.As(err, &issue) {
			return nativeDataTransferIssueResponse(issue.Code)
		}
		return nativeDataTransferIssueResponse("failed")
	}
	return response{NativeDataTransfer: &result}
}

type nativeDataCapture struct {
	row nativeDataRow
	raw []any
}

func runNativeDataTransfer(ctx context.Context, req request, result *nativeDataTransferResult) error {
	input := req.NativeDataTransfer
	keys := make(map[string]bool, len(input.Rows))
	for _, selection := range input.Rows {
		keys[selection.identity()] = true
	}
	sourceColumns, sourceRows, err := nativeDataTransferSource(ctx, input, keys, true)
	if err != nil {
		return err
	}
	engine := req.Source.Engine
	operation := req.Operation
	if input.Review {
		operation = nativeDataOperation
	}
	db, err := connect(req.Source, operation)
	if err != nil {
		return &nativeDataIssue{"target_unavailable"}
	}
	defer db.Close()
	isolation := sql.LevelReadCommitted // PostgreSQL takes a table-wide write lock.
	if input.Review || engine == "mysql" {
		isolation = sql.LevelRepeatableRead // Retain InnoDB's record and gap locks.
	}
	tx, err := db.BeginTx(ctx, &sql.TxOptions{Isolation: isolation, ReadOnly: input.Review})
	if err != nil {
		return &nativeDataIssue{"target_unavailable"}
	}
	defer tx.Rollback()
	if !input.Review && engine == "mysql" && slices.ContainsFunc(input.Rows, func(row nativeDataTransferSelection) bool { return row.SourceRevision == nil }) &&
		!mysqlDeleteTopologyLockSupported(ctx, tx) {
		return &nativeDataIssue{"delete_verification"}
	}
	targetRequest := request{Source: req.Source, Object: req.Object, Operation: nativeImportApply}
	if input.Review {
		targetRequest.Operation = nativeImportPreview
	}
	locked, err := lockNativeImportTarget(ctx, tx, targetRequest)
	if err != nil {
		if nativeImportPermissionDenied(err) {
			return &nativeDataIssue{"target_unavailable"}
		}
		return &nativeDataIssue{"unsupported_target"}
	}
	metadata := locked.columns
	columns, primary, err := nativeDataInventory(ctx, tx, engine, req.Object)
	if err != nil {
		return nativeTransferInventoryIssue(err, "target_unavailable")
	}
	layout, err := nativeDataLayout(ctx, tx, req.Source, req.Object, columns)
	if err != nil {
		return nativeTransferInventoryIssue(err, "target_unavailable")
	}
	if layout != input.TargetLayout {
		return &nativeDataIssue{"conflict"}
	}
	positions, err := nativeDataTransferPositions(sourceColumns, columns, metadata)
	if err != nil {
		return err
	}
	query, err := nativeDataTransferLookup(ctx, tx, engine, req.Object, columns, primary, input.Rows, !input.Review)
	if err != nil {
		return nativeTransferInventoryIssue(err, "target_unavailable")
	}
	targetRows, err := captureNativeDataRows(ctx, tx, query, columns, primary, keys, true)
	if err != nil {
		return nativeTransferInventoryIssue(err, "target_unavailable")
	}
	if input.Review {
		statements, err := previewNativeDataTransfer(ctx, tx, req, columns, metadata, positions, primary, keys, sourceRows, targetRows)
		result.Statements = statements
		return err
	}
	return finishNativeDataTransfer(ctx, tx, req, columns, metadata, positions, primary, query, keys, sourceRows, targetRows)
}

func nativeDataTransferSource(ctx context.Context, input *nativeDataTransferRequest, keys map[string]bool, retainValues bool) ([]nativeDataColumn, map[string]nativeDataCapture, error) {
	config := input.Source
	db, err := connect(config, nativeDataOperation)
	if err != nil {
		return nil, nil, &nativeDataIssue{"source_unavailable"}
	}
	defer db.Close()
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true, Isolation: sql.LevelRepeatableRead})
	if err != nil {
		return nil, nil, &nativeDataIssue{"source_unavailable"}
	}
	defer tx.Rollback()
	columns, primary, err := nativeDataInventory(ctx, tx, config.Engine, input.Object)
	if err != nil {
		return nil, nil, nativeTransferInventoryIssue(err, "source_unavailable")
	}
	layout, err := nativeDataLayout(ctx, tx, config, input.Object, columns)
	if err != nil {
		return nil, nil, nativeTransferInventoryIssue(err, "source_unavailable")
	}
	if layout != input.SourceLayout {
		return nil, nil, &nativeDataIssue{"conflict"}
	}
	query, err := nativeDataTransferLookup(ctx, tx, config.Engine, input.Object, columns, primary, input.Rows, false)
	if err != nil {
		return nil, nil, nativeTransferInventoryIssue(err, "source_unavailable")
	}
	rows, err := captureNativeDataRows(ctx, tx, query, columns, primary, keys, retainValues)
	if err != nil {
		return nil, nil, nativeTransferInventoryIssue(err, "source_unavailable")
	}
	for _, selection := range input.Rows {
		key := selection.identity()
		if !keys[key] {
			continue
		}
		row, found := rows[key]
		if (selection.SourceRevision != nil) != found || (found && row.row.Revision != *selection.SourceRevision) {
			return nil, nil, &nativeDataIssue{"conflict"}
		}
	}
	if err := tx.Rollback(); err != nil {
		return nil, nil, &nativeDataIssue{"source_unavailable"}
	}
	return columns, rows, nil
}

func nativeTransferInventoryIssue(err error, unavailable string) error {
	var issue *nativeDataIssue
	if errors.As(err, &issue) {
		switch issue.Code {
		case "limit", "conflict", "invalid_request":
			return issue
		case "unsupported_key", "unsupported_type":
			return &nativeDataIssue{"incompatible"}
		}
	}
	return &nativeDataIssue{unavailable}
}

func captureNativeDataRows(ctx context.Context, tx *sql.Tx, query nativeDataLookup, columns []nativeDataColumn, primary []int, keys map[string]bool, retainValues bool) (map[string]nativeDataCapture, error) {
	return withNativeDataRows(ctx, tx, query.statement, func(ctx context.Context, rows *sql.Rows) (map[string]nativeDataCapture, error) {
		captured := make(map[string]nativeDataCapture, len(keys))
		err := walkNativeDataFingerprints(ctx, rows, columns, primary, false, func(identity string, row nativeDataRow, raw []any) error {
			if keys[identity] {
				capture := nativeDataCapture{row: row}
				if retainValues {
					// Scan into *any already copies driver-owned byte slices.
					capture.raw = slices.Clone(raw)
				}
				captured[identity] = capture
			} else if query.args != nil {
				return &nativeDataIssue{"conflict"}
			}
			return nil
		})
		return captured, err
	}, query.args...)
}

func nativeDataTransferPositions(sourceColumns, targetColumns []nativeDataColumn, targetMetadata []column) ([]int, error) {
	if len(sourceColumns) != len(targetColumns) || len(targetMetadata) != len(targetColumns) {
		return nil, &nativeDataIssue{"incompatible"}
	}
	sourcePositions := make(map[string]int, len(sourceColumns))
	for i, field := range sourceColumns {
		sourcePositions[field.Name] = i
	}
	positions := make([]int, len(targetColumns))
	for i, field := range targetColumns {
		position, found := sourcePositions[field.Name]
		if !found || field != sourceColumns[position] || targetMetadata[i].Name != field.Name {
			return nil, &nativeDataIssue{"incompatible"}
		}
		if targetMetadata[i].Generated {
			return nil, &nativeDataIssue{"unsupported_target"}
		}
		positions[i] = position
	}
	return positions, nil
}
