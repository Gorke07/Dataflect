package main

import (
	"context"
	"database/sql"
	"encoding/hex"
	"errors"
	"strconv"
	"strings"
)

type compiledNativeSQLWrite struct {
	statement     string
	args          []any
	where         string
	predicateArgs []any
}

func compileNativeSQLWrite(engine string, statement nativeSQLWriteStatement, fields []column, columns []nativeDataColumn, primary []int) (compiledNativeSQLWrite, error) {
	targetFields := make(map[string]column, len(fields))
	for _, field := range fields {
		targetFields[field.Name] = field
	}
	if len(fields) != len(columns) || len(targetFields) != len(columns) {
		return compiledNativeSQLWrite{}, &nativeDataIssue{"unsupported_target"}
	}
	assigned := make(map[string]nativeSQLWriteField, len(statement.assignments))
	writeNames, writeParams := make([]string, 0, len(statement.assignments)), make([]string, 0, len(statement.assignments))
	var compiled compiledNativeSQLWrite
	for _, assignment := range statement.assignments {
		field, found := targetFields[assignment.name]
		if !found || field.Generated || !nativeImportTypeSupported(engine, field) ||
			(statement.action == "update" && (field.Primary != 0 || field.Identity)) {
			return compiledNativeSQLWrite{}, &nativeDataIssue{"unsupported_target"}
		}
		arg, err := nativeSQLWriteArg(engine, field, assignment.raw)
		if err != nil {
			return compiledNativeSQLWrite{}, err
		}
		compiled.args = append(compiled.args, arg)
		writeNames = append(writeNames, quote(engine, field.Name))
		writeParams = append(writeParams, nativeSQLWritePlaceholder(engine, field, len(compiled.args)))
		assigned[field.Name] = assignment
	}
	predicates := statement.predicates
	if statement.action == "insert" {
		// Without an explicit full PK, a successful INSERT receipt could be
		// replayed against another generated identity.
		for _, index := range primary {
			entry, exists := assigned[columns[index].Name]
			if !exists || entry.raw == nil {
				return compiledNativeSQLWrite{}, &nativeDataIssue{"unsupported_target"}
			}
			entry.op = "="
			predicates = append(predicates, entry)
		}
		for _, field := range fields {
			if _, exists := assigned[field.Name]; !exists && nativeImportRequired(field) {
				return compiledNativeSQLWrite{}, &nativeDataIssue{"unsupported_target"}
			}
		}
	}
	when, predicateArgs, err := compileNativeSQLWriteWhere(engine, predicates, targetFields, 0)
	if err != nil {
		return compiledNativeSQLWrite{}, err
	}
	compiled.where, compiled.predicateArgs = when, predicateArgs
	target := qualified(engine, statement.object)
	switch statement.action {
	case "insert":
		compiled.statement = "INSERT INTO " + target + " (" + strings.Join(writeNames, ",") + ") VALUES (" + strings.Join(writeParams, ",") + ")"
	case "update":
		for i := range writeNames {
			writeNames[i] += "=" + writeParams[i]
		}
		if engine == "postgres" {
			target = "ONLY " + target
		}
		mutationWhere, args, err := compileNativeSQLWriteWhere(engine, predicates, targetFields, len(compiled.args))
		if err != nil {
			return compiledNativeSQLWrite{}, err
		}
		compiled.statement = "UPDATE " + target + " SET " + strings.Join(writeNames, ",") + mutationWhere
		compiled.args = append(compiled.args, args...)
	case "delete":
		if engine == "postgres" {
			target = "ONLY " + target
		}
		compiled.statement = "DELETE FROM " + target + when
		compiled.args = predicateArgs
	}
	return compiled, nil
}

func compileNativeSQLWriteWhere(engine string, predicates []nativeSQLWriteField, fields map[string]column, offset int) (string, []any, error) {
	if len(predicates) == 0 {
		return "", nil, &nativeDataIssue{"unsupported_sql"}
	}
	expressions := make([]string, 0, len(predicates))
	args := make([]any, 0, len(predicates))
	for _, predicate := range predicates {
		field, found := fields[predicate.name]
		if !found || (predicate.op == "=" && !nativeImportTypeSupported(engine, field)) {
			return "", nil, &nativeDataIssue{"unsupported_target"}
		}
		name := quote(engine, field.Name)
		if predicate.op != "=" {
			expressions = append(expressions, name+" "+predicate.op)
			continue
		}
		arg, err := nativeSQLWriteArg(engine, field, predicate.raw)
		if err != nil {
			return "", nil, err
		}
		args = append(args, arg)
		expressions = append(expressions, name+"="+nativeSQLWritePlaceholder(engine, field, offset+len(args)))
	}
	return " WHERE " + strings.Join(expressions, " AND "), args, nil
}

func nativeSQLWritePlaceholder(engine string, field column, index int) string {
	if engine == "postgres" {
		return "CAST($" + strconv.Itoa(index) + "::text AS " + field.ComparisonType + ")"
	}
	return "?"
}

func nativeSQLWriteArg(engine string, field column, raw any) (any, error) {
	issueCode := "unsupported_sql"
	if parameter, ok := raw.(nativeSQLWriteBoundScalar); ok {
		raw = parameter.value
		issueCode = "invalid_parameters"
	}
	if text, ok := raw.(string); ok && engine == "postgres" && jsonlSQLType(engine, field) == "BYTEA" {
		input, ok := strings.CutPrefix(text, "\\x")
		binary, err := hex.DecodeString(input)
		if !ok || err != nil {
			return nil, &nativeDataIssue{issueCode}
		}
		raw = binary
	}
	if strings.EqualFold(field.Nullable, "No") {
		field.Nullable = "No"
	}
	if err := validateNativeImportScalar(engine, field, raw); err != nil {
		return nil, &nativeDataIssue{issueCode}
	}
	arg, err := bindJSONLImportValue(engine, field, raw)
	if err != nil {
		return nil, &nativeDataIssue{issueCode}
	}
	return arg, nil
}

func guardNativeSQLWriteEffects(ctx context.Context, tx *sql.Tx, engine string, statement nativeSQLWriteStatement, columns []nativeDataColumn, fields []column) error {
	if engine == "postgres" {
		var unsafe bool
		if err := tx.QueryRowContext(ctx, postgresNativeSQLWriteUnsafeOperators, statement.object.Schema, statement.object.Name).Scan(&unsafe); err != nil || unsafe {
			return &nativeDataIssue{"unsupported_target"}
		}
	}
	switch statement.action {
	case "update":
		for _, field := range fields {
			if field.Generated {
				// Generated/indexed fields can change without a SET item.
				return &nativeDataIssue{"unsupported_target"}
			}
		}
		protected, err := nativeDataProtectedColumns(ctx, tx, engine, statement.object, columns)
		if err != nil {
			return &nativeDataIssue{"unsupported_target"}
		}
		for _, assignment := range statement.assignments {
			if protected[assignment.name] {
				return &nativeDataIssue{"unsupported_target"}
			}
		}
	case "delete":
		if engine == "postgres" && postgresHasMutatingDeleteCascades(ctx, tx, statement.object) {
			return &nativeDataIssue{"unsupported_target"}
		}
		// Classified MySQL writes prove the absence of inbound FK actions
		// under the write transaction before issuing DELETE.
	}
	return nil
}

func readNativeSQLWritePreimages(ctx context.Context, tx *sql.Tx, engine string, item object, columns []nativeDataColumn, primary []int, change compiledNativeSQLWrite, apply bool) ([]string, error) {
	query := nativeDataSelect(engine, item, columns) + change.where + " LIMIT " + strconv.Itoa(nativeSQLWriteRows+1)
	if apply && engine == "mysql" {
		query += " FOR UPDATE"
	}
	prepared, err := tx.PrepareContext(ctx, query)
	if err != nil {
		return nil, &nativeDataIssue{"target_unavailable"}
	}
	defer prepared.Close()
	readCtx, cancel := context.WithCancel(ctx)
	rows, err := prepared.QueryContext(readCtx, change.predicateArgs...)
	if err != nil {
		cancel()
		return nil, &nativeDataIssue{"target_unavailable"}
	}
	defer rows.Close()
	defer cancel()
	preimages := make([]string, 0)
	err = walkNativeDataRows(readCtx, rows, columns, primary, func(_ string, row nativeDataRow, _ []any) error {
		if len(preimages) == nativeSQLWriteRows {
			return &nativeDataIssue{"limit"}
		}
		preimages = append(preimages, row.Revision)
		return nil
	})
	if err != nil {
		var issue *nativeDataIssue
		if errors.As(err, &issue) && issue.Code == "limit" {
			return nil, issue
		}
		return nil, &nativeDataIssue{"target_unavailable"}
	}
	return preimages, nil
}

func applyNativeSQLWrite(ctx context.Context, tx *sql.Tx, req request, item object, action string, change compiledNativeSQLWrite, rows int) error {
	engine := req.Source.Engine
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
	if classified && engine == "mysql" && action == "delete" {
		if err := proveClassifiedMySQLDelete(ctx, tx, item); err != nil {
			return err
		}
	}
	prepared, err := tx.PrepareContext(ctx, change.statement)
	if err != nil {
		return &nativeDataIssue{"target_unavailable"}
	}
	defer prepared.Close()
	result, err := prepared.ExecContext(ctx, change.args...)
	if err != nil {
		if nativeImportPermissionDenied(err) {
			return &nativeDataIssue{"target_unavailable"}
		}
		return &nativeDataIssue{"conflict"}
	}
	affected, err := result.RowsAffected()
	if err != nil || affected != int64(rows) {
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
	if err := prepared.Close(); err != nil {
		return err
	}
	if err := ctx.Err(); err != nil {
		return err
	}
	if classified && engine == "mysql" && action == "delete" {
		if err := proveClassifiedMySQLDelete(ctx, tx, item); err != nil {
			return err
		}
	}
	if err := enforceClassifiedDatabaseCommit(req, classified || engine == "postgres" || action != "delete"); err != nil {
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

// The ordinary-table guard excludes custom functions with direct catalog
// dependencies. Check indirect operator and index support functions too.
const postgresNativeSQLWriteUnsafeOperators = `WITH target AS (
	SELECT c.oid FROM pg_catalog.pg_class c
	JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
	WHERE n.nspname=$1 AND c.relname=$2
)
SELECT EXISTS (
	SELECT 1 FROM target t
	JOIN pg_catalog.pg_index i ON i.indrelid=t.oid
	CROSS JOIN LATERAL pg_catalog.unnest(i.indclass) k(opclass)
	JOIN pg_catalog.pg_opclass cl ON cl.oid=k.opclass
	JOIN pg_catalog.pg_namespace n ON n.oid=cl.opcnamespace
	WHERE n.nspname<>'pg_catalog'
) OR EXISTS (
	SELECT 1 FROM target t
	JOIN pg_catalog.pg_constraint cn ON cn.conrelid=t.oid OR cn.confrelid=t.oid
	CROSS JOIN LATERAL pg_catalog.unnest(cn.conpfeqop || cn.conppeqop || cn.conffeqop || cn.conexclop) o(operator)
	JOIN pg_catalog.pg_operator op ON op.oid=o.operator
	JOIN pg_catalog.pg_namespace n ON n.oid=op.oprnamespace
	WHERE n.nspname<>'pg_catalog'
) OR EXISTS (
	SELECT 1 FROM pg_catalog.pg_depend d
	JOIN pg_catalog.pg_operator op ON d.refclassid='pg_catalog.pg_operator'::regclass AND op.oid=d.refobjid
	JOIN pg_catalog.pg_namespace n ON n.oid=op.oprnamespace
	WHERE n.nspname<>'pg_catalog' AND (
		d.classid='pg_catalog.pg_class'::regclass AND EXISTS (
			SELECT 1 FROM target t JOIN pg_catalog.pg_index i ON i.indrelid=t.oid WHERE i.indexrelid=d.objid)
		OR d.classid='pg_catalog.pg_constraint'::regclass AND EXISTS (
			SELECT 1 FROM target t JOIN pg_catalog.pg_constraint cn ON cn.conrelid=t.oid WHERE cn.oid=d.objid)
		OR d.classid='pg_catalog.pg_attrdef'::regclass AND EXISTS (
			SELECT 1 FROM target t JOIN pg_catalog.pg_attrdef a ON a.adrelid=t.oid WHERE a.oid=d.objid)
	)
)`
