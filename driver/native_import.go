package main

import (
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"strings"
	"unicode/utf8"

	mysql "github.com/go-sql-driver/mysql"
	"github.com/jackc/pgx/v5/pgconn"
)

const (
	nativeImportInspect      = "native-import-inspect"
	nativeImportPreview      = "native-import-preview"
	nativeImportApply        = "native-import-apply"
	nativeImportMaxBytes     = 16 << 20
	nativeImportMaxRows      = 10000
	nativeImportSampleLimit  = 20
	nativeImportRequestLimit = (nativeImportMaxBytes+2)/3*4 + 512*1024
)

type nativeImportInput struct {
	Format      string                `json:"format"`
	Contents    string                `json:"contents"`
	Environment string                `json:"environment"`
	SourceTypes map[string]string     `json:"source_types,omitempty"`
	Mapping     []nativeImportMapping `json:"mapping,omitempty"`
	Digest      string                `json:"digest,omitempty"`
}

type nativeImportMapping struct {
	Source string `json:"source"`
	Target string `json:"target"`
}

type nativeImportReceipt struct {
	AlreadyMatches bool                      `json:"already_matches,omitempty"`
	Rows           int                       `json:"rows"`
	SourceFields   []string                  `json:"source_fields"`
	TargetFields   []nativeImportTargetField `json:"target_fields"`
	Preview        *grid                     `json:"preview,omitempty"`
	Digest         string                    `json:"digest,omitempty"`
}

type nativeImportTargetField struct {
	Name     string `json:"name"`
	DataType string `json:"data_type"`
	Required bool   `json:"required"`
}

type nativeImportIssue struct {
	Code  string `json:"code"`
	Row   int    `json:"row,omitempty"`
	Field int    `json:"field,omitempty"`
}

func (issue *nativeImportIssue) Error() string { return issue.Code }

func isNativeImportOperation(operation string) bool {
	switch operation {
	case nativeImportInspect, nativeImportPreview, nativeImportApply:
		return true
	}
	return false
}

func nativeImportIssueResponse(code string) response {
	return response{NativeImportIssue: &nativeImportIssue{Code: code}}
}

func validateNativeImport(req request) ([]byte, *nativeImportIssue) {
	in := req.NativeImport
	apply := req.Operation == nativeImportApply
	if in == nil || !isNativeImportOperation(req.Operation) || req.Object.Kind != "table" ||
		!validBrowseColumnName(req.Object.Schema) || !validBrowseColumnName(req.Object.Name) ||
		(req.Source.Engine != "postgres" && req.Source.Engine != "mysql") || req.Source.Path != "" ||
		req.Source.ReadOnly == apply || (in.Format != "csv" && in.Format != "jsonl" && !(in.Format == sqliteCopyFormat && req.Source.Engine == "postgres")) ||
		(in.Environment != "development" && in.Environment != "staging") ||
		req.Transfer.Path != "" || req.Transfer.ReviewedDigest != "" || len(req.Transfer.Columns) != 0 ||
		req.NativeReview != nil || req.QueryTimeoutSeconds != nil || req.SQL != "" || req.Browse != nil ||
		req.Parameters != nil || len(req.Changes) != 0 || req.SQLCursor != nil || req.SQLSpan != nil || req.SchemaName != nil ||
		req.QueryRowLimit != nil || req.Page != 0 || req.Filters != nil || req.Sorts != nil {
		return nil, &nativeImportIssue{Code: "invalid_request"}
	}
	if in.SourceTypes != nil && (in.Format != sqliteCopyFormat || len(in.SourceTypes) == 0 || len(in.SourceTypes) > transferMaxFields) {
		return nil, &nativeImportIssue{Code: "invalid_mapping"}
	}
	if req.Operation == nativeImportInspect {
		if in.Mapping != nil || in.Digest != "" {
			return nil, &nativeImportIssue{Code: "invalid_request"}
		}
	} else {
		if len(in.Mapping) == 0 || len(in.Mapping) > transferMaxFields {
			return nil, &nativeImportIssue{Code: "invalid_mapping"}
		}
		if apply {
			if len(in.Digest) != 2*sha256.Size || strings.ToLower(in.Digest) != in.Digest {
				return nil, &nativeImportIssue{Code: "review_changed"}
			}
			if _, err := hex.DecodeString(in.Digest); err != nil {
				return nil, &nativeImportIssue{Code: "review_changed"}
			}
		} else if in.Digest != "" {
			return nil, &nativeImportIssue{Code: "invalid_request"}
		}
	}
	if len(in.Contents) > base64.StdEncoding.EncodedLen(nativeImportMaxBytes) {
		return nil, &nativeImportIssue{Code: "limit"}
	}
	data, err := base64.StdEncoding.Strict().DecodeString(in.Contents)
	if err != nil || len(data) == 0 || !utf8.Valid(data) {
		return nil, &nativeImportIssue{Code: "invalid_document"}
	}
	if len(data) > nativeImportMaxBytes {
		return nil, &nativeImportIssue{Code: "limit"}
	}
	return data, nil
}

func executeNativeImport(ctx context.Context, req request) response {
	ctx, cancel := context.WithTimeout(ctx, operationTimeout(req.Operation))
	defer cancel()
	data, failure := validateNativeImport(req)
	if failure != nil {
		return response{NativeImportIssue: failure}
	}
	db, err := connect(req.Source, req.Operation)
	if err != nil {
		return nativeImportIssueResponse("target_unavailable")
	}
	defer db.Close()
	result, err := nativeImportOnDatabase(ctx, db, req, data)
	if err == nil {
		return response{NativeImport: result}
	}
	if errors.Is(err, errDatabasePolicyDenied) {
		return databasePolicyDeniedResponse()
	}
	var issue *nativeImportIssue
	if errors.As(err, &issue) {
		return response{NativeImportIssue: issue, ChangeOutcomeUnknown: issue.Code == "commit_unconfirmed"}
	}
	if ctx.Err() != nil {
		return nativeImportIssueResponse("cancelled")
	}
	return nativeImportIssueResponse("failed")
}

func nativeImportOnDatabase(ctx context.Context, db *sql.DB, req request, data []byte) (*nativeImportReceipt, error) {
	apply := req.Operation == nativeImportApply
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: !apply})
	if err != nil {
		return nil, nativeImportTargetError(ctx)
	}
	defer tx.Rollback()
	target, err := lockNativeImportTarget(ctx, tx, req)
	if err != nil {
		return nil, nativeImportTargetError(ctx)
	}
	columns := target.columns
	targetFields, err := nativeImportTargetFields(req.Source.Engine, columns)
	if err != nil {
		return nil, err
	}
	copying := req.NativeImport.Format == sqliteCopyFormat
	if copying {
		if err := checkSQLiteCopyColumns(columns); err != nil {
			return nil, err
		}
	}
	result := &nativeImportReceipt{TargetFields: targetFields}
	if req.Operation == nativeImportInspect {
		result.SourceFields, result.Rows, err = walkNativeImport(ctx, req.NativeImport.Format, data, nil, nil)
		return result, err
	}

	digest, err := nativeImportDigest(req, data, target.identity, columns)
	if err != nil {
		return nil, err
	}
	if apply && digest != req.NativeImport.Digest && !(copying && matchedSQLiteCopyDigest(digest) == req.NativeImport.Digest) {
		return nil, &nativeImportIssue{Code: "review_changed"}
	}
	var expected sqliteCopyRows
	if copying {
		expected = make(sqliteCopyRows)
	}
	var binding nativeImportBinding
	resolve := func(names []string) error {
		binding, err = resolveNativeImportMapping(req.Source.Engine, req.NativeImport.Mapping, names, columns)
		if err != nil {
			return err
		}
		if copying {
			if err := checkSQLiteCopyMapping(req.NativeImport, names, binding.fields, len(columns)); err != nil {
				return err
			}
		}
		binding.timestampZone = target.timestampZone
		if !apply {
			sampleLimit := min(nativeImportSampleLimit, len(binding.fields))
			names := make([]string, sampleLimit)
			for i := range names {
				names[i] = binding.fields[i].Name
			}
			result.Preview = &grid{Columns: names, Rows: [][]value{}, HiddenColumns: len(binding.fields) - len(names)}
		}
		return nil
	}
	validate := func(row int, fields []any) error {
		args, samples, err := binding.bind(req.NativeImport.Format, row, fields, !apply && row <= nativeImportSampleLimit)
		if err == nil && samples != nil {
			result.Preview.Rows = append(result.Preview.Rows, samples)
		}
		if err == nil && copying {
			err = expected.add(binding, args)
		}
		return err
	}
	result.SourceFields, result.Rows, err = walkNativeImport(ctx, req.NativeImport.Format, data, resolve, validate)
	if err != nil {
		return nil, err
	}
	if copying {
		matches, err := expected.matches(ctx, tx, req.Object, binding.fields)
		if err != nil {
			return nil, err
		}
		if matches {
			if apply {
				return &nativeImportReceipt{Rows: result.Rows, SourceFields: []string{}, TargetFields: []nativeImportTargetField{}}, nil
			}
			result.AlreadyMatches = true
			digest = matchedSQLiteCopyDigest(digest)
		} else if apply && digest != req.NativeImport.Digest {
			// A preview showing zero writes cannot authorize filling a newly emptied table.
			return nil, &nativeImportIssue{Code: "review_changed"}
		}
	}
	if !apply {
		result.Digest = digest
		result.Preview.MoreRows = result.Rows > len(result.Preview.Rows)
		return result, nil
	}
	if err := applyNativeImport(ctx, tx, req, data, binding, columns, expected); err != nil {
		return nil, err
	}
	return &nativeImportReceipt{Rows: result.Rows, SourceFields: []string{}, TargetFields: []nativeImportTargetField{}}, nil
}

func nativeImportTargetError(ctx context.Context) error {
	if ctx.Err() != nil {
		return &nativeImportIssue{Code: "cancelled"}
	}
	return &nativeImportIssue{Code: "target_unavailable"}
}

func nativeImportDigest(req request, data []byte, identity string, columns []column) (string, error) {
	target := req.Source.withoutCredentials()
	target.ReadOnly = false
	metadata, err := json.Marshal(struct {
		Target      source
		Object      object
		Format      string
		Environment string
		Mapping     []nativeImportMapping
		SourceTypes map[string]string `json:",omitempty"`
		Identity    string
		Columns     []column
	}{target, req.Object, req.NativeImport.Format, req.NativeImport.Environment, req.NativeImport.Mapping, req.NativeImport.SourceTypes, identity, columns})
	if err != nil {
		return "", err
	}
	digest := sha256.New()
	_, _ = digest.Write([]byte("codeyard-native-import-v1\x00"))
	_, _ = digest.Write(data)
	_, _ = digest.Write([]byte{0})
	_, _ = digest.Write(metadata)
	return hex.EncodeToString(digest.Sum(nil)), nil
}

func applyNativeImport(ctx context.Context, tx *sql.Tx, req request, data []byte, binding nativeImportBinding, columns []column, expected sqliteCopyRows) error {
	engine := req.Source.Engine
	if engine == "mysql" {
		if _, err := tx.ExecContext(ctx, "SET SESSION foreign_key_checks=1, unique_checks=1"); err != nil {
			return err
		}
		if err := enableStrictMySQLWrites(ctx, tx); err != nil {
			return err
		}
	}
	classified, err := checkDatabaseWritePolicy(req)
	if err != nil {
		return err
	}
	if classified && engine == "postgres" {
		if err := protectClassifiedPostgresTarget(ctx, tx, req.Object, columns); err != nil {
			return err
		}
	}
	insert, err := tx.PrepareContext(ctx, csvInsertSQL(engine, req.Object, binding.fields))
	if err != nil {
		if nativeImportKnownConflict(err) {
			return &nativeImportIssue{Code: "conflict"}
		}
		return nativeImportTargetError(ctx)
	}
	defer insert.Close()
	visit := func(row int, fields []any) error {
		args, _, err := binding.bind(req.NativeImport.Format, row, fields, false)
		if err != nil {
			return err
		}
		result, err := insert.ExecContext(ctx, args...)
		if err != nil {
			if ctx.Err() != nil {
				return &nativeImportIssue{Code: "cancelled"}
			}
			if nativeImportPermissionDenied(err) {
				return &nativeImportIssue{Code: "target_unavailable"}
			}
			return &nativeImportIssue{Code: "conflict", Row: row}
		}
		affected, err := result.RowsAffected()
		if err != nil || affected != 1 {
			return &nativeImportIssue{Code: "conflict", Row: row}
		}
		if engine == "mysql" {
			warned, err := mysqlWriteWarned(ctx, tx)
			if err != nil {
				return err
			}
			if warned {
				return &nativeImportIssue{Code: "invalid_value", Row: row}
			}
		}
		return nil
	}
	if _, _, err := walkNativeImport(ctx, req.NativeImport.Format, data, nil, visit); err != nil {
		return err
	}
	if err := insert.Close(); err != nil {
		return err
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	if expected != nil {
		matches, err := expected.matches(ctx, tx, req.Object, binding.fields)
		if err != nil {
			return err
		}
		if !matches {
			return &nativeImportIssue{Code: "conflict"}
		}
	}
	if err := enforceClassifiedDatabaseCommit(req, classified || engine == "mysql"); err != nil {
		return err
	}
	if err := tx.Commit(); err != nil {
		if nativeImportKnownConflict(err) {
			return &nativeImportIssue{Code: "conflict"}
		}
		if errors.Is(err, sql.ErrTxDone) && ctx.Err() != nil {
			return &nativeImportIssue{Code: "cancelled"}
		}
		return &nativeImportIssue{Code: "commit_unconfirmed"}
	}
	return nil
}

func nativeImportKnownConflict(err error) bool {
	var pg *pgconn.PgError
	if errors.As(err, &pg) {
		return nativeImportRollbackState(pg.Code)
	}
	var my *mysql.MySQLError
	if errors.As(err, &my) {
		return nativeImportRollbackState(string(my.SQLState[:]))
	}
	return false
}

func nativeImportRollbackState(code string) bool {
	switch code {
	case "40000", "40001", "40002", "40P01":
		return true
	default:
		// SQLSTATE 40003 belongs to class 40 but leaves completion unknown.
		return len(code) == 5 && strings.HasPrefix(code, "23")
	}
}

func nativeImportPermissionDenied(err error) bool {
	var pg *pgconn.PgError
	if errors.As(err, &pg) {
		return pg.Code == "42501"
	}
	var my *mysql.MySQLError
	if errors.As(err, &my) {
		switch my.Number {
		case 1044, 1045, 1142, 1143, 1227, 1370:
			return true
		}
	}
	return false
}
