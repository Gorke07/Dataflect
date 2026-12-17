package main

import (
	"context"
	"database/sql"
	"errors"
	"strconv"
	"strings"
	"unicode"
	"unicode/utf8"
)

const (
	sqlCatalogColumnLimit = 4096
	sqlCatalogByteLimit   = 256 * 1024
	sqlIdentifierLimit    = 512
)

type sqlCatalog struct {
	Tables    []sqlCatalogTable `json:"tables"`
	Truncated bool              `json:"truncated"`
}

type sqlCatalogTable struct {
	Schema             string   `json:"schema"`
	Name               string   `json:"name"`
	Columns            []string `json:"columns"`
	UnqualifiedVisible bool     `json:"unqualified_visible,omitempty"`
}

func readSQLCatalog(ctx context.Context, db *sql.DB, engine string, priority object) (*sqlCatalog, error) {
	ctx, cancel := context.WithTimeout(ctx, operationTimeout("sql-catalog"))
	defer cancel()
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return nil, err
	}
	defer tx.Rollback()
	if !validCatalogIdentifier(priority.Name) || priority.Schema != "" && !validCatalogIdentifier(priority.Schema) {
		priority = object{}
	}

	var query string
	var args []any
	// Order the selected relation's columns first, then take one physical
	// ordinal across all peers at a time before applying the shared row limit.
	switch engine {
	case "sqlite":
		query = `SELECT '', s.name, c.name, FALSE FROM main.sqlite_schema AS s
			CROSS JOIN pragma_table_xinfo(s.name, 'main') AS c
			WHERE s.type IN ('table','view') AND s.name NOT GLOB 'sqlite_*' AND c.hidden<>1
			ORDER BY (? AND s.name=?) DESC, c.cid, s.name`
		args = []any{priority.Schema == "" || priority.Schema == "main", priority.Name}
	case "postgres":
		query = `SELECT n.nspname,c.relname,a.attname,COALESCE(pg_catalog.pg_table_is_visible(c.oid), FALSE)
			FROM pg_catalog.pg_class AS c JOIN pg_catalog.pg_namespace AS n ON n.oid=c.relnamespace
			JOIN pg_catalog.pg_attribute AS a ON a.attrelid=c.oid AND a.attnum>0 AND NOT a.attisdropped
			WHERE ` + postgresVisibleSchema + ` AND has_column_privilege(c.oid, a.attnum, 'SELECT')
			ORDER BY (n.nspname=$1 AND c.relname=$2) DESC, a.attnum, n.nspname, c.relname`
		args = []any{priority.Schema, priority.Name}
	case "mysql":
		query = `SELECT c.TABLE_SCHEMA,c.TABLE_NAME,c.COLUMN_NAME,FALSE FROM INFORMATION_SCHEMA.COLUMNS AS c
			WHERE ` + mysqlCurrentSchema + `
			ORDER BY (CAST(c.TABLE_SCHEMA AS BINARY)=CAST(? AS BINARY) AND CAST(c.TABLE_NAME AS BINARY)=CAST(? AS BINARY)) DESC,
			c.ORDINAL_POSITION,CAST(c.TABLE_SCHEMA AS BINARY),CAST(c.TABLE_NAME AS BINARY)`
		args = []any{priority.Schema, priority.Name}
	default:
		return nil, errors.New("Unknown SQL catalog engine.")
	}
	query += " LIMIT " + strconv.Itoa(sqlCatalogColumnLimit+1)
	rows, err := tx.QueryContext(ctx, query, args...)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	return collectSQLCatalog(rows)
}

func collectSQLCatalog(rows *sql.Rows) (*sqlCatalog, error) {
	result := &sqlCatalog{Tables: make([]sqlCatalogTable, 0)}
	indexes := make(map[catalogKey]int)
	size, seen := 0, 0
	for rows.Next() {
		if seen == sqlCatalogColumnLimit {
			result.Truncated = true
			break
		}
		seen++
		var key catalogKey
		var column string
		var unqualifiedVisible bool
		if err := rows.Scan(&key.schema, &key.name, &column, &unqualifiedVisible); err != nil {
			return nil, err
		}
		if (key.schema != "" && !validCatalogIdentifier(key.schema)) || !validCatalogIdentifier(key.name) || !validCatalogIdentifier(column) {
			result.Truncated = true
			continue
		}
		index, exists := indexes[key]
		if !exists && len(result.Tables) == objectLimit {
			result.Truncated = true
			// Later rows may still belong to tables already in the result.
			continue
		}
		cost := len(column)
		if !exists {
			cost += len(key.schema) + len(key.name)
		}
		if size+cost > sqlCatalogByteLimit {
			result.Truncated = true
			break
		}
		if !exists {
			index = len(result.Tables)
			indexes[key] = index
			result.Tables = append(result.Tables, sqlCatalogTable{Schema: key.schema, Name: key.name, UnqualifiedVisible: unqualifiedVisible})
		}
		result.Tables[index].Columns = append(result.Tables[index].Columns, column)
		size += cost
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}
	return result, nil
}

func validCatalogIdentifier(name string) bool {
	return name != "" && len(name) <= sqlIdentifierLimit && utf8.ValidString(name) &&
		strings.IndexFunc(name, func(r rune) bool { return unicode.IsControl(r) || unicode.In(r, unicode.Cf, unicode.Zl, unicode.Zp) }) < 0
}
