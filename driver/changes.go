package main

import (
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"slices"
	"strings"
	"unicode/utf8"
)

const stagedChangeLimit = 50
const stagedValueLimit = 1024

type change struct {
	Kind        string           `json:"kind,omitempty"`
	Column      string           `json:"column"`
	Original    map[string]value `json:"original"`
	Replacement value            `json:"replacement"`
	Values      map[string]value `json:"values,omitempty"`
}

type update struct {
	SQL           string    `json:"sql"`
	Args          []any     `json:"args"`
	Guard         *rowGuard `json:"guard,omitempty"`
	InsertColumns []string  `json:"insert_columns,omitempty"`
}

type rowGuard struct {
	SQL         string           `json:"sql"`
	Args        []any            `json:"args"`
	Original    map[string]value `json:"original"`
	Float32Keys []string         `json:"float32_keys,omitempty"`
	KeyColumns  []string         `json:"key_columns,omitempty"`
}

type stagedPlan struct {
	updates []update
	digest  string
}

func previewChanges(ctx context.Context, db *sql.DB, req request) (stagedPlan, error) {
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return stagedPlan{}, err
	}
	defer tx.Rollback()
	return planChanges(ctx, tx, req)
}

func planChanges(ctx context.Context, db *sql.Tx, req request) (stagedPlan, error) {
	if req.Object.Kind != "table" || len(req.Changes) == 0 || len(req.Changes) > stagedChangeLimit {
		return stagedPlan{}, errors.New("Choose a table and stage between one and 50 edits.")
	}
	engine := req.Source.Engine
	plan := stagedPlan{updates: make([]update, 0, len(req.Changes))}
	native := req.NativeReview != nil
	var identity string
	var err error
	if native {
		identity, err = mysqlNativeReviewIdentity(ctx, db, req.Object, req.Operation == "apply")
	} else {
		identity, err = mutationTableIdentity(ctx, db, engine, req.Object)
	}
	if err != nil {
		return stagedPlan{}, err
	}
	var fields []column
	if native {
		fields, err = mysqlNativeReviewColumns(ctx, db, req.Object)
	} else {
		fields, err = listColumns(ctx, db, engine, req.Object)
	}
	if err != nil {
		return stagedPlan{}, err
	}
	if len(fields) == 0 {
		return stagedPlan{}, errors.New("The table has no available column metadata.")
	}
	byName := make(map[string]column, len(fields))
	var keys []column
	for _, field := range fields {
		byName[field.Name] = field
		if field.Primary > 0 {
			keys = append(keys, field)
		}
	}
	if native {
		slices.SortFunc(keys, func(left, right column) int { return left.Primary - right.Primary })
	}
	table := qualified(engine, req.Object)
	// Edits to distinct cells may share a row. Deletes conflict with any edit
	// to the same bound primary key.
	seenKeys := make(map[string]bool, len(req.Changes))
	type cellKey struct{ row, column string }
	seenCells := make(map[cellKey]struct{}, len(req.Changes))
	for _, change := range req.Changes {
		var statement update
		var err error
		switch change.Kind {
		case "", "update":
			statement, err = planUpdate(engine, table, keys, byName, change, native)
		case "insert":
			statement, err = planInsert(engine, table, fields, change, native)
		case "delete":
			statement, err = planDelete(engine, table, fields, keys, change, native)
		default:
			err = errors.New("Choose insert, delete or update for each staged row.")
		}
		if err != nil {
			return stagedPlan{}, err
		}
		if statement.Guard != nil {
			if native {
				for _, key := range keys {
					statement.Guard.KeyColumns = append(statement.Guard.KeyColumns, key.Name)
					if mysqlFloat32Column(key) {
						statement.Guard.Float32Keys = append(statement.Guard.Float32Keys, key.Name)
					}
				}
			}
			encodedKey, err := json.Marshal(statement.Guard.Args)
			if err != nil {
				return stagedPlan{}, err
			}
			key := string(encodedKey)
			deleting := change.Kind == "delete"
			if previousDelete, exists := seenKeys[key]; exists && (deleting || previousDelete) {
				return stagedPlan{}, errors.New("A staged delete overlaps another staged edit for the same primary key. Remove the conflicting edit and review again.")
			}
			seenKeys[key] = deleting
			if !deleting {
				cell := cellKey{row: key, column: change.Column}
				if _, exists := seenCells[cell]; exists {
					return stagedPlan{}, errors.New("A cell is updated more than once in this batch. Keep one update for that cell and review again.")
				}
				seenCells[cell] = struct{}{}
			}
		}
		plan.updates = append(plan.updates, statement)
	}
	plan.digest, err = digestChanges(req, identity, fields, plan.updates)
	if err != nil {
		return stagedPlan{}, err
	}
	return plan, nil
}

func planUpdate(engine, table string, keys []column, byName map[string]column, change change, native bool) (update, error) {
	if len(keys) == 0 {
		return update{}, errors.New("This table needs a primary key before cells can be edited.")
	}
	field, exists := byName[change.Column]
	if !exists || field.Primary > 0 || field.Generated {
		return update{}, errors.New("Select a writable non-key column.")
	}
	if change.Replacement.Kind == "null" && strings.EqualFold(field.Nullable, "no") {
		return update{}, fmt.Errorf("Column %q requires a value.", field.Name)
	}
	binds := dataBindings{engine: engine}
	replacement, err := mutationParameter(&binds, field, change.Replacement, true)
	if err != nil {
		return update{}, err
	}
	clauses := make([]string, 0, len(keys)+1)
	for _, key := range keys {
		cell := change.Original[key.Name]
		var arg string
		if native {
			if _, err = mutationValue(cell, false); err == nil {
				arg, err = nativeMySQLKeyParameter(key, cell.Text, &binds)
			}
		} else {
			arg, err = mutationParameter(&binds, key, cell, false)
		}
		if err != nil {
			return update{}, err
		}
		clauses = append(clauses, quote(engine, key.Name)+" = "+arg)
	}
	old, err := mutationParameter(&binds, field, change.Original[field.Name], true)
	if err != nil {
		return update{}, err
	}
	compare := " IS "
	if engine == "postgres" {
		compare = " IS NOT DISTINCT FROM "
	}
	if engine == "mysql" {
		compare = " <=> "
	}
	clauses = append(clauses, quote(engine, field.Name)+compare+old)
	statement := "UPDATE " + table + " SET " + quote(engine, field.Name) + " = " + replacement + " WHERE " + strings.Join(clauses, " AND ")
	where, guardArgs, err := changeKeyPredicate(engine, keys, change.Original, native)
	if err != nil {
		return update{}, err
	}
	projection := make([]string, 0, len(keys)+1)
	original := make(map[string]value, len(keys)+1)
	for _, key := range keys {
		projection = append(projection, quote(engine, key.Name))
		original[key.Name] = change.Original[key.Name]
	}
	projection = append(projection, quote(engine, field.Name))
	original[field.Name] = change.Original[field.Name]
	guard := mutationRowGuard(engine, table, strings.Join(projection, ", "), where, guardArgs, original)
	return update{SQL: statement, Args: binds.args, Guard: guard}, nil
}

func planInsert(engine, table string, fields []column, change change, native bool) (update, error) {
	binds := dataBindings{engine: engine, args: make([]any, 0, len(change.Values))}
	var insertColumns []string
	names := make([]string, 0, len(change.Values))
	parameters := make([]string, 0, len(change.Values))
	for _, field := range fields {
		cell, ok := change.Values[field.Name]
		if !ok {
			continue
		}
		if field.Generated {
			return update{}, fmt.Errorf("Omit generated column %q to use its database value.", field.Name)
		}
		if cell.Kind == "null" && field.Primary == 0 && strings.EqualFold(field.Nullable, "no") {
			return update{}, fmt.Errorf("Column %q requires a value.", field.Name)
		}
		parameter, err := mutationParameter(&binds, field, cell, field.Primary == 0)
		if err != nil {
			return update{}, fmt.Errorf("Column %q: %w", field.Name, err)
		}
		if native {
			insertColumns = append(insertColumns, field.Name)
		}
		names = append(names, quote(engine, field.Name))
		parameters = append(parameters, parameter)
	}
	if len(names) != len(change.Values) {
		return update{}, errors.New("An insert contains an unknown column.")
	}
	statement := "INSERT INTO " + table + " DEFAULT VALUES"
	if len(names) != 0 {
		statement = "INSERT INTO " + table + " (" + strings.Join(names, ", ") + ") VALUES (" + strings.Join(parameters, ", ") + ")"
	} else if engine == "mysql" {
		statement = "INSERT INTO " + table + " () VALUES ()"
	}
	return update{SQL: statement, Args: binds.args, InsertColumns: insertColumns}, nil
}

func planDelete(engine, table string, fields, keys []column, change change, native bool) (update, error) {
	if len(keys) == 0 {
		return update{}, errors.New("This table needs a primary key before a row can be deleted.")
	}
	if len(change.Original) != len(fields) {
		return update{}, errors.New("Deleting a row requires every column from the loaded row.")
	}
	for _, field := range fields {
		cell, ok := change.Original[field.Name]
		if !ok {
			return update{}, errors.New("Deleting a row requires every column from the loaded row.")
		}
		if _, err := mutationValue(cell, field.Primary == 0); err != nil {
			return update{}, fmt.Errorf("Column %q: %w", field.Name, err)
		}
	}
	where, args, err := changeKeyPredicate(engine, keys, change.Original, native)
	if err != nil {
		return update{}, err
	}
	guard := mutationRowGuard(engine, table, "*", where, args, change.Original)
	return update{SQL: "DELETE FROM " + table + where, Args: args, Guard: guard}, nil
}

func mutationKeyPredicate(engine string, keys []column, original map[string]value) (string, []any, error) {
	return changeKeyPredicate(engine, keys, original, false)
}

func changeKeyPredicate(engine string, keys []column, original map[string]value, native bool) (string, []any, error) {
	binds := dataBindings{engine: engine}
	clauses := make([]string, 0, len(keys))
	for _, key := range keys {
		parameter := comparisonParameter
		if native {
			parameter = nativeMySQLKeyParameter
		}
		arg, err := parameter(key, original[key.Name].Text, &binds)
		if err != nil {
			return "", nil, fmt.Errorf("Primary key column %q: %w", key.Name, err)
		}
		clauses = append(clauses, quote(engine, key.Name)+" = "+arg)
	}
	return " WHERE " + strings.Join(clauses, " AND "), binds.args, nil
}

func mutationRowGuard(engine, table, projection, where string, args []any, original map[string]value) *rowGuard {
	lock := ""
	if engine != "sqlite" {
		lock = " FOR UPDATE"
	}
	return &rowGuard{SQL: "SELECT " + projection + " FROM " + table + where + lock, Args: args, Original: original}
}

func mutationParameter(binds *dataBindings, field column, cell value, nullAllowed bool) (string, error) {
	arg, err := mutationValue(cell, nullAllowed)
	if err != nil {
		return "", err
	}
	placeholder := binds.add(arg)
	if binds.engine == "postgres" {
		// Let assignment enforce the destination type modifier. Casting
		// directly to varchar(n) can silently truncate the reviewed value.
		return fmt.Sprintf("CAST(%s::text AS %s)", placeholder, field.ComparisonType), nil
	}
	return placeholder, nil
}

func mutationValue(cell value, nullAllowed bool) (any, error) {
	switch cell.Kind {
	case "null":
		if !nullAllowed {
			return nil, errors.New("A primary key value is missing or NULL.")
		}
		if cell.Text != "" {
			return nil, errors.New("A NULL value cannot contain text.")
		}
		return nil, nil
	case "text":
		if len(cell.Text) > stagedValueLimit {
			return nil, errors.New("The edit value is over 1,024 bytes.")
		}
		if !utf8.ValidString(cell.Text) || strings.ContainsRune(cell.Text, 0) {
			return nil, errors.New("Use UTF-8 values without NUL bytes.")
		}
		return cell.Text, nil
	default:
		return nil, errors.New("Binary and truncated values cannot be edited.")
	}
}

func hasNewMutations(changes []change) bool {
	for _, change := range changes {
		if change.Kind == "insert" || change.Kind == "delete" {
			return true
		}
	}
	return false
}

func (target source) withoutCredentials() source {
	target.Password, target.CACertificatePEM = "", ""
	target.ClientCertificatePEM, target.ClientPrivateKeyPEM = "", ""
	return target
}

func digestChanges(req request, identity string, fields []column, updates []update) (string, error) {
	target := req.Source.withoutCredentials()
	review := struct {
		Version          int
		NativeReview     *string `json:",omitempty"`
		WriteEnvironment *string `json:",omitempty"`
		Source           source
		Object           object
		Identity         string
		Fields           []column
		Updates          []update
	}{1, req.NativeReview, req.WriteEnvironment, target, req.Object, identity, fields, updates}
	bytes, err := json.Marshal(review)
	if err != nil {
		return "", err
	}
	hash := sha256.Sum256(bytes)
	return hex.EncodeToString(hash[:]), nil
}

func verifyMutationGuard(ctx context.Context, tx *sql.Tx, engine string, guard *rowGuard) error {
	rows, err := tx.QueryContext(ctx, guard.SQL, guard.Args...)
	if err != nil {
		return err
	}
	defer rows.Close()
	names, err := rows.Columns()
	if err != nil {
		return err
	}
	types, err := rows.ColumnTypes()
	if err != nil {
		return err
	}
	if len(names) != len(guard.Original) || !rows.Next() {
		if err := rows.Err(); err != nil {
			return err
		}
		return stagedConflict()
	}
	raw, pointers := make([]any, len(names)), make([]any, len(names))
	for i := range raw {
		pointers[i] = &raw[i]
	}
	if err := rows.Scan(pointers...); err != nil {
		return err
	}
	for i, name := range names {
		if !matchesCanonicalCell(engine, types[i].DatabaseTypeName(), raw[i], guard.Original[name]) {
			return stagedConflict()
		}
	}
	if rows.Next() {
		return stagedConflict()
	}
	return rows.Err()
}

func matchesCanonicalCell(engine, dbType string, raw any, expected value) bool {
	switch cell := raw.(type) {
	case string:
		if !utf8.ValidString(cell) {
			return false
		}
	case []byte:
		if engine == "sqlite" || !utf8.Valid(cell) {
			return false
		}
	}
	return formatValue(raw, dbType) == expected
}

func stagedConflict() error {
	return errors.New("A row changed since it was loaded. The transaction was rolled back.")
}

type changeCommitError struct{ cause error }

func (e *changeCommitError) Error() string {
	return fmt.Sprintf("The database did not confirm commit: %v", e.cause)
}

func (e *changeCommitError) Unwrap() error { return e.cause }

func enableStrictMySQLWrites(ctx context.Context, tx *sql.Tx) error {
	// Keep the session's other modes and include notes, such as non-exact
	// decimal assignment, in the warning count checked before commit.
	_, err := tx.ExecContext(ctx, "SET SESSION sql_mode = CONCAT_WS(',',NULLIF(@@session.sql_mode,''),'STRICT_ALL_TABLES'), sql_notes = 1")
	return err
}

func mysqlWriteWarned(ctx context.Context, tx *sql.Tx) (bool, error) {
	var count uint64
	err := tx.QueryRowContext(ctx, "SHOW COUNT(*) WARNINGS").Scan(&count)
	return count != 0, err
}

func applyChanges(ctx context.Context, db *sql.DB, req request) error {
	tx, err := db.BeginTx(ctx, nil)
	if err != nil {
		return err
	}
	defer tx.Rollback()
	if hasNewMutations(req.Changes) && req.ReviewedChangeDigest == "" {
		return errors.New("Review the staged inserts and deletes before applying them.")
	}
	if req.NativeReview == nil && req.Object.Kind == "table" && len(req.Changes) > 0 && len(req.Changes) <= stagedChangeLimit {
		if err := lockMutationTable(ctx, tx, req); err != nil {
			return err
		}
	}
	plan, err := planChanges(ctx, tx, req)
	if err != nil {
		return err
	}
	if req.ReviewedChangeDigest != "" && req.ReviewedChangeDigest != plan.digest {
		return errors.New("The staged plan changed after review. Review it again before applying.")
	}
	mysql := req.Source.Engine == "mysql"
	if mysql {
		if req.NativeReview != nil {
			if _, err := tx.ExecContext(ctx, "SET SESSION foreign_key_checks=1, unique_checks=1"); err != nil {
				return err
			}
		}
		if err := enableStrictMySQLWrites(ctx, tx); err != nil {
			return err
		}
	}
	classified, err := checkDatabaseWritePolicy(req)
	if err != nil {
		return err
	}
	if classified {
		if err := protectClassifiedRowEdits(ctx, tx, req); err != nil {
			return err
		}
	}
	for _, update := range plan.updates {
		if update.Guard != nil {
			if err := verifyMutationGuard(ctx, tx, req.Source.Engine, update.Guard); err != nil {
				return err
			}
		}
		result, err := tx.ExecContext(ctx, update.SQL, update.Args...)
		if err != nil {
			return err
		}
		affected, err := result.RowsAffected()
		if err != nil {
			return err
		}
		if affected != 1 {
			return stagedConflict()
		}
		if mysql {
			warned, err := mysqlWriteWarned(ctx, tx)
			if err != nil {
				return err
			}
			if warned {
				return errors.New("MySQL reported a warning while applying a reviewed value. The transaction was rolled back.")
			}
		}
	}
	if classified && mysql && slices.ContainsFunc(req.Changes, func(edit change) bool { return edit.Kind == "delete" }) {
		if err := proveClassifiedMySQLDelete(ctx, tx, req.Object); err != nil {
			return err
		}
	}
	if err := enforceClassifiedDatabaseCommit(req, classified); err != nil {
		return err
	}
	if err := tx.Commit(); err != nil {
		return &changeCommitError{cause: err}
	}
	return nil
}
