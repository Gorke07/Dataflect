package main

import (
	"context"
	"database/sql"
	"errors"
)

func mutationTableIdentity(ctx context.Context, db *sql.Tx, engine string, table object) (string, error) {
	var identity string
	var err error
	switch engine {
	case "sqlite":
		if table.Schema != "" && table.Schema != "main" {
			return "", errors.New("Staged changes require a table in the main SQLite database.")
		}
		err = db.QueryRowContext(ctx, `SELECT sql FROM main.sqlite_schema
			WHERE name=? AND type='table' AND EXISTS (
				SELECT 1 FROM pragma_table_list WHERE "schema"='main' AND name=sqlite_schema.name AND type='table'
			)`, table.Name).Scan(&identity)
	case "postgres":
		err = db.QueryRowContext(ctx, `SELECT c.oid::text FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
			WHERE n.nspname=$1 AND c.relname=$2 AND c.relkind IN ('r','p')`, table.Schema, table.Name).Scan(&identity)
	case "mysql":
		err = db.QueryRowContext(ctx, `SELECT ENGINE FROM INFORMATION_SCHEMA.TABLES
			WHERE TABLE_SCHEMA=? AND TABLE_NAME=? AND TABLE_TYPE='BASE TABLE'`, table.Schema, table.Name).Scan(&identity)
		if err == nil && identity != "InnoDB" {
			return "", errors.New("Staged changes require an InnoDB table.")
		}
	}
	if errors.Is(err, sql.ErrNoRows) {
		return "", errors.New("Choose a writable database table for staged changes.")
	}
	return identity, err
}

func lockMutationTable(ctx context.Context, tx *sql.Tx, req request) error {
	table := qualified(req.Source.Engine, req.Object)
	switch req.Source.Engine {
	case "postgres":
		_, err := tx.ExecContext(ctx, "LOCK TABLE "+table+" IN ROW EXCLUSIVE MODE")
		return err
	case "mysql":
		// InnoDB transactions retain this table's metadata lock until completion.
		rows, err := tx.QueryContext(ctx, "SELECT * FROM "+table+" LIMIT 0")
		if err != nil {
			return err
		}
		return rows.Close()
	default:
		// SQLite pins the schema when the transaction first reads table metadata.
		return nil
	}
}
