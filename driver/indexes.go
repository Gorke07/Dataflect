package main

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"strings"
)

const indexPartLimit = 200
const indexDefinitionLimit = 16 * 1024

const sqliteIndexParts = `SELECT i.name AS "Index",
    CASE WHEN i.origin = 'pk' THEN 'Primary' WHEN i."unique" THEN 'Unique' ELSE 'Index' END AS "Type",
    'B-tree' AS "Method", p.seqno + 1 AS "Position",
    CASE WHEN p.cid = -2 THEN 'Expression' ELSE p.name END AS "Key part",
    CASE WHEN p."desc" THEN 'Descending' ELSE 'Ascending' END ||
      CASE WHEN i.partial THEN ', Partial' ELSE '' END ||
      CASE WHEN i.origin <> 'c' THEN ', Automatic' ELSE '' END ||
      CASE WHEN p.coll IS NOT NULL AND p.coll <> 'BINARY' THEN ', Collation ' || p.coll ELSE '' END AS "Details"
  FROM pragma_index_list(?,'main') AS i
  JOIN pragma_index_xinfo(i.name,'main') AS p ON p."key" = 1
  ORDER BY (i.origin = 'pk') DESC, i.name COLLATE BINARY, p.seqno`

const sqliteIndexDefinition = `SELECT CASE WHEN length(CAST(s.sql AS BLOB)) <= ? THEN s.sql END,
    COALESCE(length(CAST(s.sql AS BLOB)) > ?, FALSE)
  FROM pragma_index_list(?,'main') AS i
  LEFT JOIN main.sqlite_schema AS s ON s.type = 'index' AND s.tbl_name = ? COLLATE BINARY AND s.name = i.name COLLATE BINARY
  WHERE i.name = ? COLLATE BINARY`

const postgresIndexSource = `FROM pg_catalog.pg_index AS i
  JOIN pg_catalog.pg_class AS c ON c.oid = i.indrelid
  JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
  JOIN pg_catalog.pg_class AS idx ON idx.oid = i.indexrelid`

const postgresIndexParts = `SELECT idx.relname AS "Index",
    CASE WHEN i.indisprimary THEN 'Primary' WHEN i.indisexclusion THEN 'Exclusion'
         WHEN i.indisunique THEN 'Unique' ELSE 'Index' END AS "Type",
    am.amname AS "Method", p.position AS "Position",
    pg_catalog.pg_get_indexdef(i.indexrelid, p.position, TRUE) AS "Key part",
    pg_catalog.concat_ws(', ',
      CASE WHEN p.position > i.indnkeyatts THEN 'Included column' END,
      CASE WHEN i.indkey[p.position - 1] = 0 THEN 'Expression' END,
      CASE WHEN pg_catalog.pg_index_column_has_property(i.indexrelid,p.position,'desc') THEN 'Descending'
           WHEN pg_catalog.pg_index_column_has_property(i.indexrelid,p.position,'asc') THEN 'Ascending' END,
      CASE WHEN pg_catalog.pg_index_column_has_property(i.indexrelid,p.position,'nulls_first') THEN 'NULLs first'
           WHEN pg_catalog.pg_index_column_has_property(i.indexrelid,p.position,'nulls_last') THEN 'NULLs last' END,
      CASE WHEN i.indpred IS NOT NULL THEN 'Partial' END,
      CASE WHEN NOT i.indisvalid THEN 'Invalid' END,
      CASE WHEN NOT i.indisready THEN 'Not ready' END) AS "Details"
  ` + postgresIndexSource + `
  JOIN pg_catalog.pg_am AS am ON am.oid = idx.relam
  CROSS JOIN LATERAL pg_catalog.generate_series(1, i.indnatts) AS p(position)
  WHERE n.nspname = $1 AND c.relname = $2
  ORDER BY i.indisprimary DESC, idx.relname COLLATE pg_catalog."C", p.position`

const postgresIndexDefinition = `WITH chosen AS MATERIALIZED (
    SELECT pg_catalog.pg_get_indexdef(i.indexrelid) AS ddl
    ` + postgresIndexSource + `
    WHERE n.nspname = $1 AND c.relname = $2 AND idx.relname::text COLLATE pg_catalog."C" = $3
  )
  SELECT CASE WHEN pg_catalog.octet_length(ddl) <= $4 THEN ddl END,
    COALESCE(pg_catalog.octet_length(ddl) > $4, FALSE)
  FROM chosen`

func readObjectIndexes(ctx context.Context, db *sql.DB, req request) (response, error) {
	engine, item := req.Source.Engine, req.Object
	if item.Kind != "table" && (engine != "postgres" || item.Kind != "materialized view") {
		return response{}, errors.New("Choose a table or a materialized view to inspect its indexes.")
	}
	ctx, cancel := context.WithTimeout(ctx, operationTimeout(req.Operation))
	defer cancel()
	options := &sql.TxOptions{ReadOnly: true}
	if engine != "sqlite" {
		options.Isolation = sql.LevelRepeatableRead
	}
	tx, err := db.BeginTx(ctx, options)
	if err != nil {
		return response{}, err
	}
	defer tx.Rollback()
	if engine == "postgres" {
		if _, err := tx.ExecContext(ctx, "SET LOCAL search_path TO pg_catalog"); err != nil {
			return response{}, err
		}
	}
	if err := requireVisibleCatalogObject(ctx, tx, engine, item); err != nil {
		return response{}, err
	}
	if engine == "sqlite" {
		var shadowed bool
		if err := tx.QueryRowContext(ctx, `SELECT EXISTS (SELECT 1 FROM main.sqlite_schema WHERE type IN ('table','view')
			AND name COLLATE NOCASE IN ('pragma_index_list','pragma_index_xinfo'))`).Scan(&shadowed); err != nil {
			return response{}, err
		}
		if shadowed {
			return response{}, errors.New("A table or view in this SQLite file uses a name reserved for index metadata.")
		}
	}
	if req.Operation == "index-definition" {
		ddl, err := readIndexDefinition(ctx, tx, req)
		return response{Definition: ddl}, err
	}

	var statement string
	var args []any
	switch engine {
	case "sqlite":
		statement, args = sqliteIndexParts, []any{item.Name}
	case "postgres":
		statement, args = postgresIndexParts, []any{item.Schema, item.Name}
	case "mysql":
		fields, err := mysqlCatalogFields(ctx, tx)
		if err != nil {
			return response{}, err
		}
		statement, args = mysqlIndexParts(fields), []any{item.Schema, item.Name}
	default:
		return response{}, errors.New("Index metadata is unavailable for this database engine.")
	}
	rows, err := readGrid(ctx, tx, indexPartLimit, statement+fmt.Sprintf(" LIMIT %d", indexPartLimit+1), args...)
	return response{Grid: rows}, err
}

func mysqlIndexParts(fields map[string]bool) string {
	return mysqlIndexPartsWithFallback(fields, "'Unavailable'")
}

func mysqlIndexPartsWithFallback(fields map[string]bool, unavailable string) string {
	keyPart := "COALESCE(s.COLUMN_NAME," + unavailable + ")"
	details := []string{
		"CASE s.COLLATION WHEN 'A' THEN 'Ascending' WHEN 'D' THEN 'Descending' END",
		"CASE WHEN s.SUB_PART IS NOT NULL THEN CONCAT('Prefix length ',s.SUB_PART) END",
	}
	if fields["STATISTICS.EXPRESSION"] {
		keyPart = "COALESCE(s.COLUMN_NAME,s.EXPRESSION," + unavailable + ")"
		details = append(details, "CASE WHEN s.EXPRESSION IS NOT NULL THEN 'Expression' END")
	}
	if fields["STATISTICS.IS_VISIBLE"] {
		details = append(details, "CASE WHEN s.IS_VISIBLE = 'NO' THEN 'Invisible' END")
	}
	if fields["STATISTICS.IGNORED"] {
		details = append(details, "CASE WHEN s.IGNORED = 'YES' THEN 'Ignored' END")
	}
	return "SELECT s.INDEX_NAME AS `Index`, CASE WHEN s.INDEX_NAME='PRIMARY' THEN 'Primary' " +
		"WHEN s.NON_UNIQUE=0 THEN 'Unique' ELSE 'Index' END AS `Type`, " +
		"s.INDEX_TYPE AS `Method`, s.SEQ_IN_INDEX AS `Position`, " + keyPart + " AS `Key part`, " +
		"CONCAT_WS(', '," + strings.Join(details, ",") + ") AS `Details` " +
		"FROM INFORMATION_SCHEMA.STATISTICS AS s WHERE s.TABLE_SCHEMA = DATABASE() " +
		"AND CAST(s.TABLE_SCHEMA AS BINARY) = CAST(? AS BINARY) " +
		"AND CAST(s.TABLE_NAME AS BINARY) = CAST(? AS BINARY) " +
		"ORDER BY (s.INDEX_NAME='PRIMARY') DESC, CAST(s.INDEX_NAME AS BINARY), s.SEQ_IN_INDEX"
}

func readIndexDefinition(ctx context.Context, tx *sql.Tx, req request) (string, error) {
	if req.IndexName == nil || strings.ContainsRune(*req.IndexName, 0) {
		return "", errors.New("Choose an exact index from the index report.")
	}
	item, index := req.Object, *req.IndexName
	var ddl sql.NullString
	var tooLong bool
	var err error
	switch req.Source.Engine {
	case "sqlite":
		err = tx.QueryRowContext(ctx, sqliteIndexDefinition, indexDefinitionLimit, indexDefinitionLimit, item.Name, item.Name, index).Scan(&ddl, &tooLong)
	case "postgres":
		err = tx.QueryRowContext(ctx, postgresIndexDefinition, item.Schema, item.Name, index, indexDefinitionLimit).Scan(&ddl, &tooLong)
	default:
		return "", errors.New("Standalone index definitions are unavailable for this database engine.")
	}
	if errors.Is(err, sql.ErrNoRows) {
		return "", errors.New("The index is no longer visible on this object with the same name.")
	}
	if err != nil {
		return "", err
	}
	if tooLong {
		return "", errors.New("The index definition exceeds the 16 KiB display limit.")
	}
	if !ddl.Valid && req.Source.Engine == "postgres" {
		return "", errors.New("No definition returned for the selected index.")
	}
	return ddl.String, nil
}
