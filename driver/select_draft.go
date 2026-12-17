package main

import (
	"context"
	"database/sql"
	"encoding/hex"
	"errors"
	"fmt"
	"math"
	"strconv"
	"strings"
	"unicode"
	"unicode/utf8"
)

func buildSelectDraft(ctx context.Context, db *sql.DB, req request) (string, error) {
	if len(req.Filters) > dataFilterLimit {
		return "", errDataFilterLimit
	}
	if len(req.Sorts) > dataSortLimit {
		return "", fmt.Errorf("Use up to %d sort columns.", dataSortLimit)
	}
	if req.SelectColumns != nil && (len(req.SelectColumns) == 0 || len(req.SelectColumns) > columnLimit) {
		return "", fmt.Errorf("Choose 1 to %d visible columns for the SELECT draft.", columnLimit)
	}
	engine, item := req.Source.Engine, req.Object
	switch item.Kind {
	case "table", "view", "materialized view", "foreign table":
	default:
		return "", errors.New("Choose a table or view to create a SELECT draft.")
	}
	if !safeSelectDraftFragment(item.Schema) || !safeSelectDraftFragment(item.Name) {
		return "", errors.New("The object name cannot be represented safely in a SELECT draft.")
	}
	ctx, cancel := context.WithTimeout(ctx, operationTimeout(req.Operation))
	defer cancel()
	options := &sql.TxOptions{ReadOnly: true}
	if engine != "sqlite" {
		options.Isolation = sql.LevelRepeatableRead
	}
	tx, err := db.BeginTx(ctx, options)
	if err != nil {
		return "", err
	}
	defer tx.Rollback()
	if engine == "postgres" {
		if _, err := tx.ExecContext(ctx, "SET LOCAL search_path TO pg_catalog"); err != nil {
			return "", err
		}
	}
	if err := requireVisibleCatalogObject(ctx, tx, engine, item); err != nil {
		return "", err
	}
	if engine == "mysql" {
		var client, connection string
		if err := tx.QueryRowContext(ctx, "SELECT @@character_set_client, @@character_set_connection").Scan(&client, &connection); err != nil {
			return "", err
		}
		if client != "utf8mb4" || connection != "utf8mb4" {
			return "", errors.New("A matching SELECT draft requires a UTF-8 (utf8mb4) MySQL session.")
		}
	}
	fields, known, err := dataColumns(ctx, tx, engine, item)
	if err != nil {
		return "", err
	}
	for _, field := range fields {
		if field.Primary > 0 && !safeSelectDraftFragment(field.Name) {
			return "", errors.New("A primary-key column name cannot be represented safely in a SELECT draft.")
		}
	}
	for _, filter := range req.Filters {
		if !safeSelectDraftFragment(filter.Column) {
			return "", errors.New("A filter column name cannot be represented safely in a SELECT draft.")
		}
	}
	for _, sort := range req.Sorts {
		if !safeSelectDraftFragment(sort.Column) {
			return "", errors.New("A sort column name cannot be represented safely in a SELECT draft.")
		}
	}
	binds := &dataBindings{engine: engine, literal: func(arg any) (string, error) { return selectDraftLiteral(engine, arg) }}
	predicate, err := dataPredicateSQL(known, req.Filters, binds)
	if err != nil {
		return "", err
	}
	ordering, err := dataOrdering(engine, fields, known, req.Sorts)
	if err != nil {
		return "", err
	}
	selection := "SELECT *"
	if req.SelectColumns != nil {
		if err := checkSelectDraftProjection(ctx, tx, engine, item, fields, req.SelectColumns); err != nil {
			return "", err
		}
		names := make([]string, len(req.SelectColumns))
		for i, name := range req.SelectColumns {
			names[i] = quote(engine, name)
		}
		selection = "SELECT\n    " + strings.Join(names, ",\n    ")
	}
	if engine == "sqlite" {
		item.Schema = "main"
	}
	draft := selection + "\nFROM " + qualified(engine, item)
	for _, clause := range []string{predicate, ordering} {
		if clause != "" {
			draft += "\n" + strings.TrimPrefix(clause, " ")
		}
	}
	draft += fmt.Sprintf("\nLIMIT %d;", pageSize)
	if utf8.RuneCountInString(draft) > sqlFileTextLimit {
		return "", fmt.Errorf("The SELECT draft exceeds the SQL editor limit of %d characters.", sqlFileTextLimit)
	}
	return draft, nil
}

func checkSelectDraftProjection(ctx context.Context, tx *sql.Tx, engine string, item object, fields []column, requested []string) error {
	var headers []string
	if engine == "postgres" {
		for _, field := range fields[:min(len(fields), columnLimit)] {
			headers = append(headers, field.Name)
		}
	} else {
		statement := `SELECT name FROM pragma_table_xinfo(?,'main') WHERE hidden <> 1 ORDER BY cid`
		args := []any{item.Name}
		if engine == "mysql" {
			statement = `SELECT COLUMN_NAME FROM INFORMATION_SCHEMA.COLUMNS
				WHERE TABLE_SCHEMA = DATABASE() AND CAST(TABLE_SCHEMA AS BINARY) = CAST(? AS BINARY)
				AND CAST(TABLE_NAME AS BINARY) = CAST(? AS BINARY)
				AND INSTR(UPPER(CONCAT(' ',EXTRA,' ')), ' INVISIBLE ') = 0 ORDER BY ORDINAL_POSITION`
			args = []any{item.Schema, item.Name}
		}
		rows, err := tx.QueryContext(ctx, statement+fmt.Sprintf(" LIMIT %d", columnLimit), args...)
		if err != nil {
			return err
		}
		defer rows.Close()
		for rows.Next() {
			var name string
			if err := rows.Scan(&name); err != nil {
				return err
			}
			headers = append(headers, name)
		}
		if err := rows.Err(); err != nil {
			return err
		}
	}
	available := make(map[string]int, len(headers))
	for _, name := range headers {
		available[name]++
	}
	for _, name := range requested {
		if available[name] != 1 || !safeSelectDraftFragment(name) {
			return errors.New("A requested column is repeated, unsafe, or no longer visible in the table preview.")
		}
		delete(available, name)
	}
	return nil
}

func safeSelectDraftFragment(fragment string) bool {
	return utf8.ValidString(fragment) && !strings.ContainsFunc(fragment, func(r rune) bool {
		return unicode.IsControl(r) || unicode.In(r, unicode.Cf, unicode.Zl, unicode.Zp)
	})
}

func selectDraftLiteral(engine string, arg any) (string, error) {
	switch arg := arg.(type) {
	case string:
		if !safeSelectDraftFragment(arg) {
			return "", errors.New("Use printable filter values without invisible formatting characters in a SELECT draft.")
		}
		if engine == "mysql" && strings.ContainsRune(arg, '\\') {
			// CAST AS CHAR uses the connection collation. The hex payload is
			// unchanged by NO_BACKSLASH_ESCAPES.
			return "CAST(X'" + hex.EncodeToString([]byte(arg)) + "' AS CHAR)", nil
		}
		if engine == "postgres" && strings.ContainsRune(arg, '\\') {
			replacer := strings.NewReplacer(`\`, `\\`, "'", "''")
			return "E'" + replacer.Replace(arg) + "'", nil
		}
		return "'" + strings.ReplaceAll(arg, "'", "''") + "'", nil
	case int64:
		return strconv.FormatInt(arg, 10), nil
	case uint64:
		return strconv.FormatUint(arg, 10), nil
	case float64:
		if !math.IsInf(arg, 0) && !math.IsNaN(arg) {
			return strconv.FormatFloat(arg, 'e', -1, 64), nil
		}
	case bool:
		if arg {
			return "1", nil
		}
		return "0", nil
	}
	return "", errors.New("The filter value cannot be represented safely in a SELECT draft.")
}
