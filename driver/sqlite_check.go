package main

import (
	"context"
	"database/sql"
	"errors"
	"strings"
	"unicode"
)

const sqliteCheckIssueLimit = 100

func checkSQLiteFile(ctx context.Context, req request) (*grid, error) {
	if req.Source.Engine != "sqlite" {
		return nil, errors.New("Database file checks require a workspace SQLite file.")
	}
	var statement string
	columns := []string{"Issue"}
	switch req.Operation {
	case "sqlite-quick-check":
		statement = "PRAGMA main.quick_check(101)"
	case "sqlite-full-check":
		statement = "PRAGMA main.integrity_check(101)"
	case "sqlite-foreign-key-check":
		statement = "PRAGMA main.foreign_key_check"
		columns = []string{"Table", "Row ID", "Parent table", "Constraint"}
	default:
		return nil, errors.New("Unknown SQLite database file check.")
	}
	ctx, cancel := context.WithTimeout(ctx, operationTimeout(req.Operation))
	defer cancel()
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	db, err := connect(req.Source, req.Operation)
	if err != nil {
		return nil, err
	}
	defer db.Close()
	conn, err := db.Conn(ctx)
	if err != nil {
		return nil, err
	}
	defer conn.Close()
	// The SQLite DSN opens the file in mode=ro; query_only also guards the
	// dedicated connection against statements writing inside the transaction.
	if _, err := conn.ExecContext(ctx, "PRAGMA query_only=ON"); err != nil {
		return nil, err
	}
	tx, err := conn.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return nil, err
	}
	defer tx.Rollback()
	result, err := readGrid(ctx, tx, sqliteCheckIssueLimit, statement)
	if err != nil {
		return nil, err
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if len(result.Columns) != len(columns) || result.HiddenColumns != 0 {
		return nil, errors.New("SQLite returned an unexpected database check format.")
	}
	result.Columns = columns
	if req.Operation != "sqlite-foreign-key-check" {
		if len(result.Rows) == 0 {
			return nil, errors.New("SQLite returned no integrity check result.")
		}
		if len(result.Rows) == 1 && !result.MoreRows && result.Rows[0][0] == (value{Kind: "text", Text: "ok"}) {
			result.Rows = result.Rows[:0]
		}
	}
	// SQLite's messages may include user-controlled schema identifiers.
	// Suppress control and display-formatting characters in the bounded cells.
	for _, row := range result.Rows {
		for index := range row {
			row[index].Text = safeSQLiteCheckText(row[index].Text)
		}
	}
	return result, nil
}

func safeSQLiteCheckText(text string) string {
	return strings.Map(func(r rune) rune {
		if unicode.IsControl(r) || unicode.In(r, unicode.Cf, unicode.Zl, unicode.Zp) {
			return '�'
		}
		return r
	}, text)
}
