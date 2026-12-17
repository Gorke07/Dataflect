package main

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"slices"
	"unicode/utf8"
)

const compareColumnCount = 2048
const compareColumnBytes = 1024 * 1024

func readCompareColumns(ctx context.Context, db *sql.DB, engine string, item object) (*catalogSnapshot, error) {
	if !utf8.ValidString(item.Schema) || !utf8.ValidString(item.Name) || !utf8.ValidString(item.Kind) {
		return nil, errors.New("The selected object contains invalid UTF-8 metadata.")
	}
	options := &sql.TxOptions{ReadOnly: true}
	if engine != "sqlite" {
		options.Isolation = sql.LevelRepeatableRead
	}
	tx, err := db.BeginTx(ctx, options)
	if err != nil {
		return nil, err
	}
	defer tx.Rollback()
	if engine == "postgres" {
		if _, err := tx.ExecContext(ctx, "SET LOCAL search_path TO pg_catalog"); err != nil {
			return nil, err
		}
	}
	if err := requireVisibleCatalogObject(ctx, tx, engine, item); err != nil {
		return nil, err
	}
	fields, err := compareColumnsForObject(ctx, tx, engine, item)
	if err != nil {
		return nil, err
	}
	if engine == "mysql" {
		if err := verifyMySQLCompareColumns(ctx, tx, item, fields); err != nil {
			return nil, err
		}
	}
	snapshot := &catalogSnapshot{Engine: engine, Tables: []catalogTable{
		{Object: item, Columns: fields, Facets: map[string]string{}, ForeignKeys: []catalogForeignKey{}},
	}}
	encoded, err := json.Marshal(response{Snapshot: snapshot})
	if err != nil {
		return nil, err
	}
	if len(encoded)+1 > compareColumnBytes {
		return nil, errors.New("Column comparison metadata exceeds 1 MiB.")
	}
	return snapshot, nil
}

func compareColumnsForObject(ctx context.Context, tx *sql.Tx, engine string, item object) ([]catalogColumn, error) {
	var statement string
	args := []any{item.Schema, item.Name}
	switch engine {
	case "sqlite":
		statement = sqliteCatalogColumns + ` AND s.name=? COLLATE BINARY ORDER BY c.cid`
		args = []any{item.Name}
	case "postgres":
		statement = postgresCatalogColumns + ` AND n.nspname=$1 AND c.relname=$2 ORDER BY a.attnum`
	case "mysql":
		statement = mysqlCatalogColumns + ` AND c.TABLE_NAME=? AND CAST(c.TABLE_SCHEMA AS BINARY)=CAST(? AS BINARY)
			AND CAST(c.TABLE_NAME AS BINARY)=CAST(? AS BINARY) ORDER BY c.ORDINAL_POSITION`
		args = []any{item.Name, item.Schema, item.Name}
	default:
		return nil, errors.New("Unknown column comparison engine.")
	}
	rows, err := tx.QueryContext(ctx, fmt.Sprintf("%s LIMIT %d", statement, compareColumnCount+1), args...)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	fields := make([]catalogColumn, 0)
	names := make(map[string]bool)
	metadataBytes := 0
	for rows.Next() {
		if len(fields) == compareColumnCount {
			return nil, fmt.Errorf("Column comparison supports up to %d columns per object.", compareColumnCount)
		}
		var schema, name string
		var field catalogColumn
		if err := rows.Scan(&schema, &name, &field.Name, &field.Type, &field.Nullable, &field.Default, &field.PrimaryKey, &field.Options); err != nil {
			return nil, err
		}
		if schema != item.Schema || name != item.Name || names[field.Name] {
			return nil, errors.New("The catalog returned ambiguous column metadata for the selected object.")
		}
		names[field.Name] = true
		text := []string{field.Name, field.Type, field.Options}
		if field.Default != nil {
			text = append(text, *field.Default)
		}
		for _, value := range text {
			if !utf8.ValidString(value) {
				return nil, errors.New("The catalog returned invalid UTF-8 column metadata.")
			}
			metadataBytes += len(value)
		}
		if metadataBytes > compareColumnBytes {
			return nil, errors.New("Column comparison metadata exceeds 1 MiB.")
		}
		fields = append(fields, field)
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}
	if len(fields) == 0 && engine != "postgres" {
		return nil, errors.New("The catalog did not return any columns for the selected object.")
	}
	return fields, nil
}

func verifyMySQLCompareColumns(ctx context.Context, tx *sql.Tx, item object, fields []catalogColumn) error {
	fullDatabase, fullTables, err := mysqlCatalogSelectGrants(ctx, tx, []string{item.Name})
	if err != nil || fullDatabase || fullTables[item.Name] {
		return err
	}
	names, err := mysqlCompareColumnNames(ctx, tx, item)
	if err != nil {
		return fmt.Errorf("MySQL could not verify the complete column metadata: %w", err)
	}
	if !slices.EqualFunc(names, fields, func(name string, field catalogColumn) bool { return name == field.Name }) {
		return errors.New("The MySQL connection does not expose all columns of the selected object.")
	}
	return nil
}

func mysqlCompareColumnNames(ctx context.Context, tx *sql.Tx, item object) ([]string, error) {
	if item.Kind == "view" {
		// MySQL views have no invisible output columns. LIMIT 0 asks the server
		// to resolve the full projection without returning any values.
		rows, err := tx.QueryContext(ctx, "SELECT * FROM "+qualified("mysql", item)+" LIMIT 0")
		if err != nil {
			return nil, err
		}
		defer rows.Close()
		return rows.Columns()
	}
	ansiQuotes, escapeStrings, err := mysqlCatalogDDLMode(ctx, tx)
	if err != nil {
		return nil, err
	}
	definition, err := mysqlCatalogCreateTable(ctx, tx, item)
	if err != nil {
		return nil, err
	}
	if len(definition) > mysqlRelationshipDDLByteLimit {
		return nil, errors.New("The MySQL table definition exceeds the 2 MiB verification limit.")
	}
	_, names := mysqlCreateTableFields(definition, ansiQuotes, escapeStrings)
	return names, nil
}
