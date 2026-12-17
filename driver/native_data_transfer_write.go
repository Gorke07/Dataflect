package main

import (
	"context"
	"database/sql"
	"encoding/hex"
	"errors"
	"strconv"
	"strings"
)

type nativeDataMutation struct {
	original *nativeDataCapture
	source   *nativeDataCapture
	columns  []int
}

func finishNativeDataTransfer(ctx context.Context, tx *sql.Tx, req request, columns []nativeDataColumn, metadata []column, positions, primary []int, query nativeDataLookup, keys map[string]bool, sourceRows, targetRows map[string]nativeDataCapture) error {
	engine := req.Source.Engine
	mutations, hasUpdates, deletes, err := nativeDataTransferMutations(req, columns, metadata, positions, keys, sourceRows, targetRows)
	if err != nil {
		return err
	}
	if hasUpdates {
		if err := checkNativeDataProtectedColumns(ctx, tx, req, columns, mutations); err != nil {
			return err
		}
	}
	if engine == "mysql" {
		if _, err := tx.ExecContext(ctx, "SET SESSION foreign_key_checks=1, unique_checks=1"); err != nil {
			return err
		}
		if err := enableStrictMySQLWrites(ctx, tx); err != nil {
			return err
		}
		if _, err := tx.ExecContext(ctx, "SET SESSION sql_mode=CONCAT_WS(',',NULLIF(@@session.sql_mode,''),'NO_AUTO_VALUE_ON_ZERO')"); err != nil {
			return err
		}
	}
	classified, err := checkDatabaseWritePolicy(req)
	if err != nil {
		return err
	}
	if classified && engine == "postgres" {
		if err := protectClassifiedPostgresTarget(ctx, tx, req.Object, metadata); err != nil {
			return err
		}
	}
	if len(deletes) != 0 {
		if err := verifyNativeTransferDelete(ctx, tx, engine, req.Object); err != nil {
			return err
		}
	}
	for _, change := range mutations {
		if err := execNativeDataMutation(ctx, tx, engine, req.Object, metadata, positions, primary, change); err != nil {
			return err
		}
	}
	// Verify all selected postimages before commit, including fields the
	// database may have implicitly converted or modified.
	rows, err := captureNativeDataRows(ctx, tx, query, columns, primary, keys, false)
	if err != nil {
		return nativeTransferInventoryIssue(err, "target_unavailable")
	}
	for key := range keys {
		from, expected := sourceRows[key]
		row, found := rows[key]
		if found != expected || (found && row.row.Revision != from.row.Revision) {
			return &nativeDataIssue{"conflict"}
		}
	}
	if len(deletes) != 0 {
		// Before commit, confirm the trusted InnoDB dependency inventory
		// still allows the deletion under this transaction's target locks.
		if engine == "mysql" {
			if err := verifyNativeTransferDelete(ctx, tx, engine, req.Object); err != nil {
				return err
			}
		}
		// Recheck absence and layout in a fresh source snapshot as late as
		// possible. The independent endpoint can still change after this check.
		if _, _, err := nativeDataTransferSource(ctx, req.NativeDataTransfer, deletes, false); err != nil {
			return err
		}
	} else if first := req.NativeDataTransfer.Rows[0]; first.SignedKey != nil || first.TypedKey != nil {
		// The independent source can still change after this fresh read.
		if _, _, err := nativeDataTransferSource(ctx, req.NativeDataTransfer, keys, false); err != nil {
			return err
		}
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	if err := enforceClassifiedDatabaseCommit(req, classified || engine == "mysql"); err != nil {
		return err
	}
	if err := tx.Commit(); err != nil {
		switch {
		case nativeImportKnownConflict(err):
			return &nativeDataIssue{"conflict"}
		case errors.Is(err, sql.ErrTxDone) && ctx.Err() != nil:
			return &nativeDataIssue{"cancelled"}
		default:
			return &nativeDataIssue{"commit_unconfirmed"}
		}
	}
	return nil
}

func previewNativeDataTransfer(ctx context.Context, tx *sql.Tx, req request, columns []nativeDataColumn, metadata []column, positions, primary []int, keys map[string]bool, sourceRows, targetRows map[string]nativeDataCapture) ([]string, error) {
	mutations, hasUpdates, _, err := nativeDataTransferMutations(req, columns, metadata, positions, keys, sourceRows, targetRows)
	if err != nil {
		return nil, err
	}
	if hasUpdates {
		if err := checkNativeDataProtectedColumns(ctx, tx, req, columns, mutations); err != nil {
			return nil, err
		}
	}
	statements := make([]string, 0, len(mutations))
	remaining := nativeDataTransferMaxSQLBytes
	for _, mutation := range mutations {
		statement, _, err := nativeDataMutationSQL(req.Source.Engine, req.Object, metadata, positions, primary, mutation)
		if err != nil {
			return nil, err
		}
		remaining -= len(statement)
		if remaining < 0 {
			return nil, &nativeDataIssue{"limit"}
		}
		statements = append(statements, statement)
	}
	return statements, nil
}

func nativeDataTransferMutations(req request, columns []nativeDataColumn, metadata []column, positions []int, keys map[string]bool, sourceRows, targetRows map[string]nativeDataCapture) ([]nativeDataMutation, bool, map[string]bool, error) {
	mutations := make([]nativeDataMutation, 0, len(keys))
	deletes := make(map[string]bool)
	hasUpdates := false
	for _, selection := range req.NativeDataTransfer.Rows {
		key := selection.identity()
		from, sourceFound := sourceRows[key]
		to, targetFound := targetRows[key]
		if (selection.TargetRevision != nil) != targetFound ||
			(targetFound && (*selection.TargetRevision != to.row.Revision || (sourceFound && to.row.Revision == from.row.Revision))) {
			return nil, false, nil, &nativeDataIssue{"conflict"}
		}
		if !sourceFound {
			deletes[key] = true
			mutations = append(mutations, nativeDataMutation{original: &to})
			continue
		}
		change := nativeDataMutation{source: &from}
		if targetFound {
			hasUpdates = true
			change.original = &to
		}
		for i := range metadata {
			if !targetFound || from.row.Cells[positions[i]].Digest != to.row.Cells[i].Digest {
				if targetFound && (metadata[i].Identity || columns[i].PrimaryKey != 0) {
					return nil, false, nil, &nativeDataIssue{"unsupported_target"}
				}
				change.columns = append(change.columns, i)
			}
		}
		mutations = append(mutations, change)
	}
	return mutations, hasUpdates, deletes, nil
}

func checkNativeDataProtectedColumns(ctx context.Context, tx *sql.Tx, req request, columns []nativeDataColumn, mutations []nativeDataMutation) error {
	engine := req.Source.Engine
	protected, err := nativeDataProtectedColumns(ctx, tx, engine, req.Object, columns)
	if err != nil {
		return &nativeDataIssue{"unsupported_target"}
	}
	for _, change := range mutations {
		if change.original != nil {
			for _, i := range change.columns {
				if protected[columns[i].Name] {
					return &nativeDataIssue{"unsupported_target"}
				}
			}
		}
	}

	return nil
}

func verifyNativeTransferDelete(ctx context.Context, tx *sql.Tx, engine string, item object) error {
	if engine == "postgres" {
		if postgresHasMutatingDeleteCascades(ctx, tx, item) {
			return &nativeDataIssue{"delete_dependencies"}
		}
		return nil
	}
	// User-visible foreign key metadata might omit foreign keys in schemas
	// the target login cannot read. Require the global dictionary instead.
	inbound, err := mysqlDeleteHasInboundForeignKey(ctx, tx, item)
	if err != nil {
		return &nativeDataIssue{"delete_verification"}
	}
	if inbound {
		return &nativeDataIssue{"delete_dependencies"}
	}
	return nil
}

func nativeDataProtectedColumns(ctx context.Context, tx *sql.Tx, engine string, item object, columns []nativeDataColumn) (map[string]bool, error) {
	protected := make(map[string]bool)
	var rows *sql.Rows
	var err error
	if engine == "postgres" {
		// A changed referenced field can invoke cascades or default changes
		// on another table. Restrict and no-action do not write to children.
		rows, err = tx.QueryContext(ctx, `SELECT DISTINCT a.attname
			FROM pg_catalog.pg_constraint f
			JOIN pg_catalog.pg_class c ON c.oid=f.confrelid
			JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
			JOIN pg_catalog.pg_attribute a ON a.attrelid=c.oid AND a.attnum=ANY(f.confkey)
			WHERE n.nspname=$1 AND c.relname=$2 AND f.contype='f' AND f.confupdtype NOT IN ('a','r')`,
			item.Schema, item.Name)
	} else {
		if err := verifyNativeDataMySQLColumns(ctx, tx, item, columns); err != nil {
			return nil, err
		}
		// Inbound FK metadata can be privilege-filtered. Saving every
		// indexed field avoids indirect mutations even when its FK is hidden.
		rows, err = tx.QueryContext(ctx, "SHOW INDEX FROM "+qualified(engine, item))
	}
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	headers, err := rows.Columns()
	if err != nil {
		return nil, err
	}
	field := 0
	if engine == "mysql" {
		field = nativeDataHeader(headers, "Column_name")
		if field < 0 {
			return nil, errors.New("missing index metadata")
		}
	}
	var name sql.NullString
	var ignored sql.RawBytes
	destination := make([]any, len(headers))
	for i := range destination {
		destination[i] = &ignored
	}
	destination[field] = &name
	for range 8192 {
		if !rows.Next() {
			return protected, rows.Err()
		}
		if err := rows.Scan(destination...); err != nil {
			return nil, err
		}
		if name.Valid {
			protected[name.String] = true
		}
	}
	return nil, errors.New("index metadata limit")
}

func verifyNativeDataMySQLColumns(ctx context.Context, tx *sql.Tx, item object, columns []nativeDataColumn) error {
	// Ordinary ON UPDATE columns can change without appearing in the SET
	// list. Reject those targets before writing, even if not indexed.
	rows, err := tx.QueryContext(ctx, "SHOW FULL COLUMNS FROM "+qualified("mysql", item))
	if err != nil {
		return err
	}
	defer rows.Close()
	headers, err := rows.Columns()
	if err != nil {
		return err
	}
	field, extras := nativeDataHeader(headers, "Field"), nativeDataHeader(headers, "Extra")
	if field < 0 || extras < 0 {
		return errors.New("missing column metadata")
	}
	var name, extra string
	var ignored sql.RawBytes
	destination := make([]any, len(headers))
	for i := range destination {
		destination[i] = &ignored
	}
	destination[field], destination[extras] = &name, &extra
	for _, column := range columns {
		if !rows.Next() {
			return errors.New("incomplete column metadata")
		}
		if err := rows.Scan(destination...); err != nil {
			return err
		}
		if name != column.Name || strings.Contains(strings.ToLower(extra), "on update") {
			return errors.New("unsupported column metadata")
		}
	}
	if rows.Next() {
		return errors.New("unexpected column metadata")
	}
	return rows.Err()
}

func nativeDataHeader(headers []string, want string) int {
	for i, name := range headers {
		if strings.EqualFold(name, want) {
			return i
		}
	}
	return -1
}

func nativeDataMutationSQL(engine string, item object, fields []column, positions, primary []int, change nativeDataMutation) (string, []any, error) {
	target := qualified(engine, item)
	args := make([]any, 0, len(change.columns)+len(primary))
	bind := func(field column, raw any) (string, error) {
		if engine == "mysql" {
			// MySQL BIT is returned as bytes by the binary protocol, but is
			// assigned via the unsigned integer value it represents.
			if bits, ok := raw.([]byte); ok && jsonlSQLType(engine, field) == "BIT" {
				if len(bits) > 8 {
					return "", &nativeDataIssue{"incompatible"}
				}
				var number uint64
				for _, part := range bits {
					number = number<<8 | uint64(part)
				}
				raw = number
			}
			// The binary result decoder returns BIGINT UNSIGNED values above
			// MaxInt64 as decimal bytes. Bind them numerically even for legacy
			// digest-key transfers so adjacent high keys remain distinguishable.
			if raw != nil {
				dataType := strings.TrimSuffix(field.Type, " zerofill")
				if bound, ok := nativeDataScanKeyBounds("mysql", nativeDataColumn{DataType: dataType, Kind: "integer"}); ok && bound.unsigned {
					number, valid := nativeDataUnsignedValue(raw)
					if !valid {
						return "", &nativeDataIssue{"incompatible"}
					}
					raw = number
				}
			}
			args = append(args, raw)
			return "?", nil
		}
		// ComparisonType is typmod-free, comes from pg_catalog, and the
		// inventory has already restricted every column to supported types.
		value, err := nativeTransferPostgresValue(field, raw)
		if err != nil {
			return "", err
		}
		args = append(args, value)
		return "CAST($" + strconv.Itoa(len(args)) + "::text AS " + field.ComparisonType + ")", nil
	}
	names, parameters := make([]string, 0, len(change.columns)), make([]string, 0, len(change.columns))
	for _, i := range change.columns {
		bound, err := bind(fields[i], change.source.raw[positions[i]])
		if err != nil {
			return "", nil, err
		}
		names = append(names, quote(engine, fields[i].Name))
		parameters = append(parameters, bound)
	}
	var statement string
	if change.original == nil {
		statement = "INSERT INTO " + target + " (" + strings.Join(names, ",") + ") VALUES (" + strings.Join(parameters, ",") + ")"
	} else {
		for i := range names {
			names[i] += "=" + parameters[i]
		}
		predicates := make([]string, 0, len(primary))
		for _, i := range primary {
			bound, err := bind(fields[i], change.original.raw[i])
			if err != nil {
				return "", nil, err
			}
			predicates = append(predicates, quote(engine, fields[i].Name)+"="+bound)
		}
		if engine == "postgres" {
			target = "ONLY " + target
		}
		if change.source == nil {
			statement = "DELETE FROM " + target + " WHERE " + strings.Join(predicates, " AND ")
		} else {
			statement = "UPDATE " + target + " SET " + strings.Join(names, ",") + " WHERE " + strings.Join(predicates, " AND ")
		}
	}
	return statement, args, nil
}

func execNativeDataMutation(ctx context.Context, tx *sql.Tx, engine string, item object, fields []column, positions, primary []int, change nativeDataMutation) error {
	statement, args, err := nativeDataMutationSQL(engine, item, fields, positions, primary, change)
	if err != nil {
		return err
	}
	result, err := tx.ExecContext(ctx, statement, args...)
	if err != nil {
		if nativeImportPermissionDenied(err) {
			return &nativeDataIssue{"target_unavailable"}
		}
		return &nativeDataIssue{"conflict"}
	}
	affected, err := result.RowsAffected()
	if err != nil || affected != 1 {
		return &nativeDataIssue{"conflict"}
	}
	if engine == "mysql" {
		warned, err := mysqlWriteWarned(ctx, tx)
		if err != nil {
			return err
		}
		if warned {
			return &nativeDataIssue{"conflict"}
		}
	}
	return nil
}

func nativeTransferPostgresValue(field column, raw any) (any, error) {
	switch v := raw.(type) {
	case nil:
		return nil, nil
	case int64:
		return strconv.FormatInt(v, 10), nil
	case float64:
		return strconv.FormatFloat(v, 'g', -1, 64), nil
	case float32:
		return strconv.FormatFloat(float64(v), 'g', -1, 32), nil
	case bool:
		return strconv.FormatBool(v), nil
	case string:
		return v, nil
	case []byte:
		if nativeDataKind("postgres", field) == "binary" {
			return "\\x" + hex.EncodeToString(v), nil
		}
		return string(v), nil
	default:
		return nil, &nativeDataIssue{"incompatible"}
	}
}
