package main

import (
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/hex"
	"errors"
	"math"
	"slices"
	"strconv"
	"strings"
)

func validateMySQLNativeReview(req request) error {
	if req.NativeReview == nil && req.Operation != "check-row-edits" {
		return nil
	}
	if req.NativeReview == nil || req.Source.Engine != "mysql" ||
		(*req.NativeReview != "development" && *req.NativeReview != "staging") {
		return errors.New("Native MySQL edits require a Development or Staging connection.")
	}
	switch req.Operation {
	case "check-row-edits":
		if !req.Source.ReadOnly || len(req.Changes) != 0 || req.ReviewedChangeDigest != "" {
			return errors.New("Check edit eligibility with a read-only connection and no staged changes.")
		}
	case "plan":
		if req.Source.ReadOnly || req.ReviewedChangeDigest != "" {
			return errors.New("Review requires a connection that allows reviewed writes and a fresh batch.")
		}
	case "apply":
		digest := req.ReviewedChangeDigest
		if req.Source.ReadOnly || len(digest) != sha256.Size*2 || strings.ToLower(digest) != digest {
			return errors.New("Review the staged edits before applying them.")
		}
		if _, err := hex.DecodeString(digest); err != nil {
			return errors.New("Review the staged edits before applying them.")
		}
	default:
		return errors.New("Native MySQL review is available only for staged edits.")
	}
	return nil
}

func checkMySQLNativeReview(ctx context.Context, db *sql.DB, item object) (response, error) {
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return response{}, err
	}
	defer tx.Rollback()
	if _, err := mysqlNativeReviewIdentity(ctx, tx, item, false); err != nil {
		return response{}, err
	}
	fields, err := mysqlNativeReviewColumns(ctx, tx, item)
	if err != nil {
		return response{}, err
	}
	if len(fields) == 0 {
		return response{}, errors.New("The table has no available column metadata.")
	}
	hasPrimaryKey := false
	for _, field := range fields {
		hasPrimaryKey = hasPrimaryKey || field.Primary > 0
	}
	return response{Editable: true, HasPrimaryKey: &hasPrimaryKey}, nil
}

// SHOW INDEX resolves the exact table under the existing metadata lock.
// This avoids merging case variants of INFORMATION_SCHEMA identities, whose
// spelling can differ between COLUMNS and KEY_COLUMN_USAGE on MariaDB.
func mysqlNativeReviewColumns(ctx context.Context, tx *sql.Tx, item object) ([]column, error) {
	fields, err := listColumns(ctx, tx, "mysql", item)
	if err != nil {
		return nil, err
	}
	byName := make(map[string]int, len(fields))
	for i, field := range fields {
		if _, duplicate := byName[field.Name]; duplicate {
			return nil, errors.New("The table returned ambiguous column metadata.")
		}
		byName[field.Name] = i
		fields[i].Primary = 0
	}
	keys, err := mysqlReadExactPrimaryKey(ctx, tx, item)
	if err != nil {
		return nil, err
	}
	for i, name := range keys {
		index, known := byName[name]
		if !known {
			return nil, errors.New("The table returned incomplete primary key metadata.")
		}
		fields[index].Primary = i + 1
	}
	return fields, nil
}

func mysqlReadExactPrimaryKey(ctx context.Context, tx queryer, item object) ([]string, error) {
	return mysqlReadPrimaryKey(ctx, tx, item, false)
}

func mysqlReadPrimaryKey(ctx context.Context, tx queryer, item object, ordered bool) ([]string, error) {
	rows, err := tx.QueryContext(ctx, "SHOW INDEX FROM "+qualified("mysql", item)+" WHERE Key_name = 'PRIMARY'")
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	headers, err := rows.Columns()
	if err != nil {
		return nil, err
	}
	findHeader := func(name string) int {
		return slices.IndexFunc(headers, func(header string) bool { return strings.EqualFold(header, name) })
	}
	indexColumn, sequenceColumn := findHeader("Column_name"), findHeader("Seq_in_index")
	invalidKey := errors.New("The table returned incomplete primary key metadata.")
	if indexColumn < 0 || sequenceColumn < 0 {
		return nil, invalidKey
	}
	var name sql.NullString
	var sequence int
	var ignored any
	dest := make([]any, len(headers))
	for i := range dest {
		dest[i] = &ignored
	}
	dest[indexColumn], dest[sequenceColumn] = &name, &sequence
	var direction, indexType sql.NullString
	var firstDirection string
	if ordered {
		directionColumn, typeColumn := findHeader("Collation"), findHeader("Index_type")
		if directionColumn < 0 || typeColumn < 0 {
			return nil, invalidKey
		}
		dest[directionColumn], dest[typeColumn] = &direction, &indexType
	}
	ordinals := make(map[int]string)
	seen := make(map[string]bool)
	for rows.Next() {
		if err := rows.Scan(dest...); err != nil {
			return nil, err
		}
		_, duplicate := ordinals[sequence]
		if !name.Valid || !validNativeSchemaName(name.String) || duplicate ||
			sequence < 1 || sequence > compareColumnCount || seen[name.String] {
			return nil, invalidKey
		}
		if ordered {
			if indexType.String != "BTREE" || direction.String != "A" && direction.String != "D" ||
				firstDirection != "" && firstDirection != direction.String {
				return nil, invalidKey
			}
			firstDirection = direction.String
		}
		ordinals[sequence], seen[name.String] = name.String, true
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}
	keys := make([]string, len(ordinals))
	for sequence, column := range ordinals {
		if sequence > len(keys) {
			return nil, invalidKey
		}
		keys[sequence-1] = column
	}
	return keys, nil
}

// The selected table's metadata lock is held until the transaction ends.
// Apply obtains a lock suitable for writing before checking trigger metadata.
func mysqlNativeReviewIdentity(ctx context.Context, tx *sql.Tx, item object, applying bool) (string, error) {
	if item.Kind != "table" {
		return "", errors.New("Native MySQL edits require an InnoDB table.")
	}
	if err := requireVisibleCatalogObject(ctx, tx, "mysql", item); err != nil {
		return "", err
	}
	lock := "SELECT * FROM " + qualified("mysql", item) + " LIMIT 0"
	if applying {
		lock += " FOR UPDATE"
	}
	rows, err := tx.QueryContext(ctx, lock)
	if err != nil {
		return "", err
	}
	if err := rows.Close(); err != nil {
		return "", err
	}
	var engine string
	err = tx.QueryRowContext(ctx, `SELECT ENGINE FROM INFORMATION_SCHEMA.TABLES
		WHERE `+mysqlCurrentSchema+` AND TABLE_SCHEMA=? AND TABLE_NAME=?
		AND BINARY TABLE_SCHEMA=BINARY ? AND BINARY TABLE_NAME=BINARY ? AND TABLE_TYPE='BASE TABLE'`,
		item.Schema, item.Name, item.Schema, item.Name).Scan(&engine)
	if errors.Is(err, sql.ErrNoRows) || err == nil && !strings.EqualFold(engine, "InnoDB") {
		return "", errors.New("Native MySQL edits require an InnoDB table.")
	}
	if err != nil {
		return "", err
	}
	if err := proveMySQLNativeTriggerSafety(ctx, tx, item); err != nil {
		return "", err
	}
	ansiQuotes, escapeStrings, err := mysqlCatalogDDLMode(ctx, tx)
	if err != nil {
		return "", err
	}
	definition, err := mysqlCatalogCreateTable(ctx, tx, item)
	if err != nil {
		return "", err
	}
	if len(definition) == 0 || len(definition) > mysqlRelationshipDDLByteLimit {
		return "", errors.New("The table definition is unavailable or too large to review safely.")
	}
	schema, ok := mysqlSchemaWithoutAutoIncrement(definition, ansiQuotes, escapeStrings)
	if !ok {
		return "", errors.New("The table definition could not be verified for review.")
	}
	identity := sha256.Sum256([]byte(schema))
	return hex.EncodeToString(identity[:]), nil
}

func proveMySQLNativeTriggerSafety(ctx context.Context, tx *sql.Tx, item object) error {
	// TRIGGERS is privilege-filtered. An empty result proves absence only
	// when the current authenticated account can see this table's triggers.
	const grantee = `CONCAT(QUOTE(LEFT(CURRENT_USER(),CHAR_LENGTH(CURRENT_USER())-
		CHAR_LENGTH(SUBSTRING_INDEX(CURRENT_USER(),'@',-1))-1)), '@', QUOTE(SUBSTRING_INDEX(CURRENT_USER(),'@',-1)))`
	const grant = ` AND PRIVILEGE_TYPE='TRIGGER' AND BINARY GRANTEE=BINARY ` + grantee
	const schema = `CASE @@lower_case_table_names WHEN 0 THEN BINARY TABLE_SCHEMA=BINARY ?
		ELSE BINARY LOWER(CONVERT(TABLE_SCHEMA USING utf8mb4))=BINARY LOWER(CONVERT(? USING utf8mb4)) END`
	const table = `CASE @@lower_case_table_names WHEN 0 THEN BINARY TABLE_NAME=BINARY ?
		ELSE BINARY LOWER(CONVERT(TABLE_NAME USING utf8mb4))=BINARY LOWER(CONVERT(? USING utf8mb4)) END`
	var visible bool
	if err := tx.QueryRowContext(ctx, `SELECT EXISTS (SELECT 1 FROM INFORMATION_SCHEMA.TABLE_PRIVILEGES
		WHERE `+schema+` AND `+table+grant+`)
		OR EXISTS (SELECT 1 FROM INFORMATION_SCHEMA.SCHEMA_PRIVILEGES WHERE `+schema+grant+`)`,
		item.Schema, item.Schema, item.Name, item.Name, item.Schema, item.Schema).Scan(&visible); err != nil {
		return err
	}
	if !visible {
		return errors.New("Native MySQL edits require a direct TRIGGER grant for this table or database to verify trigger safety.")
	}
	var hasTrigger bool
	if err := tx.QueryRowContext(ctx, `SELECT EXISTS (SELECT 1 FROM INFORMATION_SCHEMA.TRIGGERS
		WHERE EVENT_OBJECT_SCHEMA=? AND EVENT_OBJECT_TABLE=? AND CASE @@lower_case_table_names
		WHEN 0 THEN BINARY EVENT_OBJECT_SCHEMA=BINARY ? AND BINARY EVENT_OBJECT_TABLE=BINARY ?
		ELSE BINARY LOWER(CONVERT(EVENT_OBJECT_SCHEMA USING utf8mb4))=BINARY LOWER(CONVERT(? USING utf8mb4))
			AND BINARY LOWER(CONVERT(EVENT_OBJECT_TABLE USING utf8mb4))=BINARY LOWER(CONVERT(? USING utf8mb4)) END)`,
		item.Schema, item.Name, item.Schema, item.Name, item.Schema, item.Name).Scan(&hasTrigger); err != nil {
		return err
	}
	if hasTrigger {
		return errors.New("Native MySQL edits are unavailable for tables with triggers.")
	}
	return nil
}

// SHOW CREATE TABLE includes the current AUTO_INCREMENT counter, which is
// data state rather than part of the schema. Only remove the table option.
func mysqlSchemaWithoutAutoIncrement(ddl string, ansiQuotes, escapeStrings bool) (string, bool) {
	const option = " AUTO_INCREMENT="
	depth := 0
	closedColumns := false
	start, end := 0, 0
	for i := 0; i < len(ddl); {
		switch char := ddl[i]; {
		case char == '\'' || char == '"' || char == '`':
			next := quotedEnd(ddl, i, char, escapeStrings && (char == '\'' || char == '"' && !ansiQuotes))
			if next < 0 {
				return "", false
			}
			i = next
		case strings.HasPrefix(ddl[i:], "/*"):
			next := blockCommentEnd(ddl[i:], false)
			if next < 0 {
				return "", false
			}
			i += next
		case char == '(':
			depth++
			i++
		case char == ')':
			depth--
			if depth < 0 {
				return "", false
			}
			closedColumns = closedColumns || depth == 0
			i++
		case depth == 0 && closedColumns && char == ' ' && strings.HasPrefix(ddl[i:], option):
			digits := i + len(option)
			next := digits
			for next < len(ddl) && ddl[next] >= '0' && ddl[next] <= '9' {
				next++
			}
			if end != 0 || next == digits || next < len(ddl) && !strings.ContainsRune(" \r\n\t", rune(ddl[next])) {
				return "", false
			}
			start, end, i = i, next, next
		default:
			i++
		}
	}
	if depth != 0 || !closedColumns {
		return "", false
	}
	return ddl[:start] + ddl[end:], true
}

func mysqlFloat32Column(field column) bool {
	dataType := strings.ToLower(field.Type)
	base, _, _ := strings.Cut(dataType, "(")
	base, _, _ = strings.Cut(base, " ")
	return base == "float"
}

// A FLOAT preview uses round-trip float32 text. Promote that same stored
// value for binding so comparisons do not use a differently rounded float64.
func nativeMySQLKeyParameter(field column, text string, binds *dataBindings) (string, error) {
	if !mysqlFloat32Column(field) {
		return comparisonParameter(field, text, binds)
	}
	number, err := strconv.ParseFloat(text, 32)
	if err != nil || math.IsInf(number, 0) || math.IsNaN(number) {
		return "", errors.New("A primary key contains an invalid floating-point value.")
	}
	return binds.add(number), nil
}
