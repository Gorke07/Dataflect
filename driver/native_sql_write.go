package main

import (
	"context"
	"database/sql"
	"errors"
	"slices"
)

const (
	nativeSQLWriteReview = "native-sql-write-review"
	nativeSQLWriteApply  = "native-sql-write-apply"
	nativeSQLWriteRows   = 50
)

type nativeSQLWriteRequest struct {
	Environment string `json:"environment"`
	Digest      string `json:"digest,omitempty"`
}

type nativeSQLWriteReceipt struct {
	Action      string `json:"action"`
	Object      object `json:"object"`
	Digest      string `json:"digest,omitempty"`
	MatchedRows *int   `json:"matched_rows,omitempty"`
	Rows        *int   `json:"rows,omitempty"`
}

func isNativeSQLWrite(operation string) bool {
	return operation == nativeSQLWriteReview || operation == nativeSQLWriteApply
}

func nativeSQLWriteIssueResponse(code string) response {
	return response{NativeSQLWriteIssue: &nativeDataIssue{Code: code}, ChangeOutcomeUnknown: code == "commit_unconfirmed"}
}

func executeNativeSQLWrite(ctx context.Context, req request) response {
	input := req.NativeSQLWrite
	apply := req.Operation == nativeSQLWriteApply
	engine := req.Source.Engine
	if input == nil || (engine != "postgres" && engine != "mysql") ||
		req.Source.Path != "" || req.Source.ReadOnly == apply ||
		(input.Environment != "development" && input.Environment != "staging") ||
		(apply && !validNativeTransferDigest(input.Digest) || !apply && input.Digest != "") ||
		req.NativeImport != nil || req.NativeReview != nil || req.NativeDataTransfer != nil ||
		req.Transfer.Path != "" || req.Transfer.ReviewedDigest != "" || len(req.Transfer.Columns) != 0 ||
		req.Browse != nil || req.Filters != nil || req.Sorts != nil || len(req.Changes) != 0 ||
		req.Page != 0 || req.SQLCursor != nil || req.SQLSpan != nil || req.QueryTimeoutSeconds != nil ||
		req.QueryRowLimit != nil || req.SchemaName != nil || req.SelectColumns != nil ||
		req.ReviewedChangeDigest != "" || req.Migration != nil || req.QueryBundle != nil ||
		req.PreviewCSV != nil || req.ConnectionTemplate != nil || req.IndexName != nil ||
		req.TriggerName != nil || req.ObjectSearch != (objectSearch{}) || req.Row != nil || req.Field != "" || req.FieldKind != "" {
		return nativeSQLWriteIssueResponse("invalid_request")
	}
	if len(req.SQL) > nativeSQLWriteSQLBytes {
		return nativeSQLWriteIssueResponse("limit")
	}
	statement, err := parseNativeSQLWrite(req.SQL, engine)
	if err != nil {
		return nativeSQLWriteIssueResponse("unsupported_sql")
	}
	if req.Object != (object{}) && req.Object != statement.object {
		return nativeSQLWriteIssueResponse("invalid_request")
	}
	names := statement.parameterNames()
	if len(names) > maxQueryParameterNames {
		return nativeSQLWriteIssueResponse("invalid_parameters")
	}
	if !apply && req.Parameters == nil && len(names) != 0 {
		if ctx.Err() != nil {
			return nativeSQLWriteIssueResponse("cancelled")
		}
		return response{RequiredParameters: names}
	}
	if !statement.bindParameters(names, req.Parameters) {
		return nativeSQLWriteIssueResponse("invalid_parameters")
	}
	ctx, cancel := context.WithTimeout(ctx, operationTimeout(req.Operation))
	defer cancel()
	receipt, err := runNativeSQLWrite(ctx, req, statement)
	if err == nil {
		return response{NativeSQLWrite: receipt}
	}
	if errors.Is(err, errDatabasePolicyDenied) {
		return databasePolicyDeniedResponse()
	}
	var issue *nativeDataIssue
	if errors.As(err, &issue) && issue.Code == "commit_unconfirmed" {
		return nativeSQLWriteIssueResponse(issue.Code)
	}
	if ctx.Err() != nil {
		return nativeSQLWriteIssueResponse("cancelled")
	}
	if errors.As(err, &issue) {
		return nativeSQLWriteIssueResponse(issue.Code)
	}
	return nativeSQLWriteIssueResponse("failed")
}

func runNativeSQLWrite(ctx context.Context, req request, statement nativeSQLWriteStatement) (*nativeSQLWriteReceipt, error) {
	apply := req.Operation == nativeSQLWriteApply
	engine, item := req.Source.Engine, statement.object
	db, err := connect(req.Source, req.Operation)
	if err != nil {
		return nil, &nativeDataIssue{"target_unavailable"}
	}
	defer db.Close()
	isolation := sql.LevelRepeatableRead
	if apply && engine == "postgres" {
		isolation = sql.LevelReadCommitted // Explicitly lock table writes.
	}
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: !apply, Isolation: isolation})
	if err != nil {
		return nil, &nativeDataIssue{"target_unavailable"}
	}
	defer tx.Rollback()
	target := request{Source: req.Source, Object: item, Operation: nativeImportPreview}
	if apply {
		target.Operation = nativeImportApply
	}
	locked, err := lockNativeImportTarget(ctx, tx, target)
	if err != nil {
		if nativeImportPermissionDenied(err) || errors.Is(err, sql.ErrNoRows) && engine == "mysql" {
			return nil, &nativeDataIssue{"target_unavailable"}
		}
		return nil, &nativeDataIssue{"unsupported_target"}
	}
	identity, fields := locked.identity, locked.columns
	columns, primary, err := nativeDataInventory(ctx, tx, engine, item)
	if err != nil {
		var issue *nativeDataIssue
		if errors.As(err, &issue) && issue.Code == "limit" {
			return nil, issue
		}
		return nil, &nativeDataIssue{"unsupported_target"}
	}
	layout, err := nativeDataLayout(ctx, tx, req.Source, item, columns)
	if err != nil {
		return nil, &nativeDataIssue{"unsupported_target"}
	}
	change, err := compileNativeSQLWrite(engine, statement, fields, columns, primary)
	if err != nil {
		return nil, err
	}
	if err := guardNativeSQLWriteEffects(ctx, tx, engine, statement, columns, fields); err != nil {
		return nil, err
	}
	preimages, err := readNativeSQLWritePreimages(ctx, tx, engine, item, columns, primary, change, apply)
	if err != nil {
		return nil, err
	}
	count := len(preimages)
	if statement.action == "insert" {
		if count != 0 {
			return nil, &nativeDataIssue{"conflict"}
		}
		count = 1
	}
	// SQL text, profile endpoint, environment, DDL and exact matched row
	// fingerprints are independently covered. Ordered row fingerprints make
	// query plans free to return matching rows in any order.
	slices.Sort(preimages)
	digest, err := nativeSQLWriteDigest(req, identity, layout, preimages)
	if err != nil {
		return nil, err
	}
	receipt := &nativeSQLWriteReceipt{Action: statement.action, Object: item}
	if !apply {
		if err := tx.Rollback(); err != nil {
			return nil, err
		}
		receipt.Digest, receipt.MatchedRows = digest, &count
		return receipt, nil
	}
	if req.NativeSQLWrite.Digest != digest {
		return nil, &nativeDataIssue{"conflict"}
	}
	if err := applyNativeSQLWrite(ctx, tx, req, item, statement.action, change, count); err != nil {
		return nil, err
	}
	receipt.Rows = &count
	return receipt, nil
}
