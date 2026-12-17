package main

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"strings"
)

const mysqlRelationshipDDLByteLimit = 2 * 1024 * 1024

// MySQL's KEY_COLUMN_USAGE can hide individual source columns. Direct schema
// and table SELECT grants cover every column (including invisible columns).
// Otherwise compare the visible mappings against the permitted CREATE TABLE
// definition so a hidden trailing column cannot shorten a composite FK.
func verifyMySQLRelationshipMappings(ctx context.Context, tx *sql.Tx, tables []catalogTable) error {
	var sources []catalogTable
	for _, table := range tables {
		if len(table.ForeignKeys) != 0 {
			sources = append(sources, table)
		}
	}
	if len(sources) == 0 {
		return nil
	}
	names := make([]string, 0, len(sources))
	for _, table := range sources {
		names = append(names, table.Object.Name)
	}
	coversDatabase, covered, err := mysqlCatalogSelectGrants(ctx, tx, names)
	if err != nil || coversDatabase {
		return err
	}

	fallbackStarted := false
	budget := mysqlRelationshipDDLByteLimit
	var ansiQuotes, escapeStrings bool
	for _, table := range sources {
		if covered[table.Object.Name] {
			continue
		}
		if !fallbackStarted {
			var err error
			ansiQuotes, escapeStrings, err = mysqlCatalogDDLMode(ctx, tx)
			if err != nil {
				return err
			}
			fallbackStarted = true
		}
		definition, err := mysqlCatalogCreateTable(ctx, tx, table.Object)
		if err != nil {
			return fmt.Errorf("The MySQL connection cannot rule out an incomplete foreign-key mapping: %w", err)
		}
		budget -= len(definition)
		if budget < 0 {
			return errors.New("The MySQL foreign-key definitions exceed the relationship verification limit.")
		}
		keys, _ := mysqlCreateTableFields(definition, ansiQuotes, escapeStrings)
		for _, key := range table.ForeignKeys {
			if keys[key.Name] != len(key.Columns) {
				return errors.New("The MySQL connection returned an incomplete foreign-key mapping that could not be verified.")
			}
		}
	}
	return nil
}

func mysqlCatalogSelectGrants(ctx context.Context, tx *sql.Tx, names []string) (bool, map[string]bool, error) {
	const grantee = `CONCAT(QUOTE(LEFT(CURRENT_USER(),CHAR_LENGTH(CURRENT_USER())-
		CHAR_LENGTH(SUBSTRING_INDEX(CURRENT_USER(),'@',-1))-1)), '@', QUOTE(SUBSTRING_INDEX(CURRENT_USER(),'@',-1)))`
	const selectGrant = `PRIVILEGE_TYPE='SELECT' AND BINARY GRANTEE=BINARY ` + grantee
	var coversDatabase bool
	// A global SELECT grant can have per-database partial revokes on MySQL.
	if err := tx.QueryRowContext(ctx, `SELECT EXISTS (SELECT 1 FROM INFORMATION_SCHEMA.SCHEMA_PRIVILEGES WHERE BINARY TABLE_SCHEMA=BINARY DATABASE() AND `+
		selectGrant+`)`).Scan(&coversDatabase); err != nil {
		return false, nil, err
	}
	if coversDatabase || len(names) == 0 {
		return coversDatabase, nil, nil
	}

	args := make([]any, 0, len(names))
	for _, name := range names {
		args = append(args, name)
	}
	placeholders := strings.TrimSuffix(strings.Repeat("?,", len(args)), ",")
	rows, err := tx.QueryContext(ctx, `SELECT TABLE_NAME FROM INFORMATION_SCHEMA.TABLE_PRIVILEGES
		WHERE BINARY TABLE_SCHEMA=BINARY DATABASE() AND `+selectGrant+" AND TABLE_NAME IN ("+placeholders+")", args...)
	if err != nil {
		return false, nil, err
	}
	defer rows.Close()
	covered := make(map[string]bool)
	for rows.Next() {
		var name string
		if err := rows.Scan(&name); err != nil {
			return false, nil, err
		}
		covered[name] = true
	}
	return false, covered, rows.Err()
}

type mysqlCatalogSession interface {
	queryer
	QueryRowContext(context.Context, string, ...any) *sql.Row
	ExecContext(context.Context, string, ...any) (sql.Result, error)
}

func mysqlCatalogDDLMode(ctx context.Context, tx mysqlCatalogSession) (ansiQuotes, escapeStrings bool, err error) {
	var mode string
	if err := tx.QueryRowContext(ctx, "SELECT @@session.sql_mode").Scan(&mode); err != nil {
		return false, false, err
	}
	if _, err := tx.ExecContext(ctx, "SET SESSION sql_quote_show_create=1"); err != nil {
		return false, false, err
	}
	mode = "," + mode + ","
	return strings.Contains(mode, ",ANSI_QUOTES,"), !strings.Contains(mode, ",NO_BACKSLASH_ESCAPES,"), nil
}

func mysqlCatalogCreateTable(ctx context.Context, tx mysqlCatalogSession, item object) (string, error) {
	var returnedName, definition string
	err := tx.QueryRowContext(ctx, "SHOW CREATE TABLE "+qualified("mysql", item)).Scan(&returnedName, &definition)
	return definition, err
}

func mysqlCreateTableFields(definition string, ansiQuotes, escapeStrings bool) (map[string]int, []string) {
	keys := make(map[string]int)
	var columns []string
	depth := 0
	fieldStart := false
	for i := 0; i < len(definition); {
		rest := definition[i:]
		switch char := rest[0]; {
		case char == ' ' || char == '\n' || char == '\r' || char == '\t':
			i++
		case char == '\'' || char == '"' || char == '`':
			end := quotedEnd(definition, i, char, escapeStrings && (char == '\'' || char == '"' && !ansiQuotes))
			if end < 0 {
				return nil, nil
			}
			if depth == 1 && fieldStart && (char == '`' || char == '"' && ansiQuotes) {
				mark := string(char)
				columns = append(columns, strings.ReplaceAll(definition[i+1:end-1], mark+mark, mark))
			}
			fieldStart = false
			i = end
		case strings.HasPrefix(rest, "/*"):
			end := blockCommentEnd(rest, false)
			if end < 0 {
				return nil, nil
			}
			i += end
		case char == '(':
			depth++
			fieldStart = depth == 1
			i++
		case char == ')':
			depth--
			if depth == 0 {
				return keys, columns
			}
			i++
		case char == ',' && depth == 1:
			fieldStart = true
			i++
		case depth == 1 && fieldStart && strings.HasPrefix(rest, "CONSTRAINT "):
			name, count := mysqlForeignKeyDeclaration(rest[len("CONSTRAINT "):], ansiQuotes)
			if count > 0 {
				keys[name] = count
			}
			fieldStart = false
			i += len("CONSTRAINT ")
		default:
			fieldStart = false
			i++
		}
	}
	return nil, nil
}

// SHOW CREATE TABLE emits named FK constraints with quoted identifiers.
// Read only the source-column tuple; the target and actions come from KCU.
func mysqlForeignKeyDeclaration(text string, ansiQuotes bool) (string, int) {
	quote := byte('`')
	if ansiQuotes {
		quote = '"'
	}
	takeIdentifier := func(text string) (string, string) {
		if text == "" || text[0] != quote {
			return "", ""
		}
		end := quotedEnd(text, 0, quote, false)
		if end < 0 {
			return "", ""
		}
		mark := string(quote)
		return strings.ReplaceAll(text[1:end-1], mark+mark, mark), strings.TrimLeft(text[end:], " \t\r\n")
	}
	name, rest := takeIdentifier(text)
	rest, ok := strings.CutPrefix(rest, "FOREIGN KEY (")
	if !ok {
		return "", 0
	}
	for count := 1; ; count++ {
		column, tail := takeIdentifier(strings.TrimLeft(rest, " \t\r\n"))
		if column == "" || tail == "" {
			return "", 0
		}
		switch tail[0] {
		case ')':
			return name, count
		case ',':
			rest = tail[1:]
		default:
			return "", 0
		}
	}
}
