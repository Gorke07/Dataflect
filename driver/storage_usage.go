package main

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
)

const storageUsageLimit = 100

const postgresStorageUsage = `WITH sizes AS MATERIALIZED (
    SELECT n.nspname AS schema_name, c.relname AS table_name,
      pg_catalog.pg_table_size(c.oid) AS data_bytes,
      pg_catalog.pg_indexes_size(c.oid) AS index_bytes
    FROM pg_catalog.pg_class AS c
    JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
    WHERE ` + postgresVisible + ` AND c.relkind IN ('r','m')
  )
  SELECT schema_name AS "Schema", table_name AS "Table",
    data_bytes AS "Data (bytes)", index_bytes AS "Indexes (bytes)",
    data_bytes + index_bytes AS "Total (bytes)"
  FROM sizes ORDER BY 5 DESC NULLS LAST, schema_name COLLATE pg_catalog."C", table_name COLLATE pg_catalog."C"`

// These engines report on-disk data and index allocations in TABLES.
// Do not add DATA_FREE, which can describe shared space.
const mysqlStorageUsage = "SELECT TABLE_SCHEMA AS `Schema`, TABLE_NAME AS `Table`, " +
	"DATA_LENGTH AS `Data (bytes)`, INDEX_LENGTH AS `Indexes (bytes)`, " +
	"CAST(DATA_LENGTH AS DECIMAL(21,0)) + CAST(INDEX_LENGTH AS DECIMAL(21,0)) AS `Total (bytes)` " +
	"FROM INFORMATION_SCHEMA.TABLES " +
	"WHERE CAST(TABLE_SCHEMA AS BINARY) = CAST(DATABASE() AS BINARY) " +
	"AND TABLE_TYPE = 'BASE TABLE' AND ENGINE IN ('InnoDB','MyISAM','Aria') " +
	"ORDER BY 5 DESC, CAST(TABLE_SCHEMA AS BINARY), CAST(TABLE_NAME AS BINARY)"

// dbstat in aggregate mode returns one allocation per b-tree. WITHOUT ROWID
// tables store the primary key in the table b-tree; their separate indexes are
// still represented by real index root pages in sqlite_schema.
const sqliteStorageUsage = `WITH btrees AS MATERIALIZED (
    SELECT name, pgsize FROM dbstat('main', 1)
  ), sizes AS (
    SELECT s.name AS table_name, data.pgsize AS data_bytes,
      CASE WHEN COUNT(i.name) = COUNT(idx.pgsize) THEN COALESCE(SUM(idx.pgsize),0) END AS index_bytes
    FROM main.sqlite_schema AS s
    JOIN pragma_table_list() AS t ON t.schema = 'main' AND t.name = s.name AND t.type = 'table'
    LEFT JOIN btrees AS data ON data.name = s.name
    LEFT JOIN main.sqlite_schema AS i ON i.type = 'index' AND i.rootpage > 0 AND i.tbl_name = s.name
    LEFT JOIN btrees AS idx ON idx.name = i.name
    WHERE s.type = 'table' AND s.rootpage > 0 AND s.name NOT GLOB 'sqlite_*'
    GROUP BY s.name, data.pgsize
  )
  SELECT 'main' AS "Schema", table_name AS "Table",
    data_bytes AS "Data (bytes)", index_bytes AS "Indexes (bytes)",
    data_bytes + index_bytes AS "Total (bytes)"
  FROM sizes ORDER BY 5 DESC, table_name COLLATE BINARY`

func readStorageUsage(ctx context.Context, db *sql.DB, engine string) (*grid, error) {
	ctx, cancel := context.WithTimeout(ctx, operationTimeout("storage-usage"))
	defer cancel()
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return nil, err
	}
	defer tx.Rollback()
	var statement string
	switch engine {
	case "postgres":
		statement = postgresStorageUsage
	case "mysql":
		statement = mysqlStorageUsage
	case "sqlite":
		if err := checkSQLiteStorageMetadata(ctx, tx); err != nil {
			return nil, err
		}
		statement = sqliteStorageUsage
	default:
		return nil, errors.New("Storage usage is unavailable for this database engine.")
	}
	return readGrid(ctx, tx, storageUsageLimit, statement+fmt.Sprintf(" LIMIT %d", storageUsageLimit+1))
}

func checkSQLiteStorageMetadata(ctx context.Context, tx *sql.Tx) error {
	var hasDBStat, shadowed bool
	if err := tx.QueryRowContext(ctx, `SELECT sqlite_compileoption_used('ENABLE_DBSTAT_VTAB'),
		EXISTS (SELECT 1 FROM main.sqlite_schema WHERE type IN ('table','view')
			AND name COLLATE NOCASE IN ('dbstat','pragma_table_list'))`).Scan(&hasDBStat, &shadowed); err != nil {
		return err
	}
	if !hasDBStat {
		return errors.New("This driver build does not include SQLite storage statistics.")
	}
	if shadowed {
		return errors.New("A table or view in this SQLite file uses a name reserved for storage statistics (dbstat or pragma_table_list).")
	}
	return nil
}
