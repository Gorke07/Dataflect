package main

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"strconv"
	"strings"

	"github.com/mattn/go-sqlite3"
)

const (
	migrationStepLimit = 250
	migrationSQLLimit  = 60 * 1024
	migrationCopyLimit = 128 * 1024 * 1024
)

type migrationStep struct {
	Kind  string `json:"kind"`
	Table string `json:"table"`
	SQL   string `json:"sql"`
}

func validateSQLiteMigration(ctx context.Context, db *sql.DB, engine string, steps []migrationStep) (*grid, error) {
	if engine != "sqlite" {
		return nil, errors.New("Migration validation is available for SQLite databases.")
	}
	if len(steps) == 0 || len(steps) > migrationStepLimit {
		return nil, fmt.Errorf("Migration validation requires 1 to %d preview statements.", migrationStepLimit)
	}
	sqlBytes := 0
	for _, step := range steps {
		sqlBytes += len(step.SQL)
	}
	if sqlBytes > migrationSQLLimit {
		return nil, errors.New("Migration validation supports up to 60 KiB of SQL.")
	}
	for index, step := range steps {
		if err := checkMigrationStep(step); err != nil {
			return nil, fmt.Errorf("Migration statement %d: %w", index+1, err)
		}
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}

	clone, err := sql.Open("dataflect-sqlite", "file::memory:?mode=memory&cache=private&_foreign_keys=on")
	if err != nil {
		return nil, err
	}
	defer clone.Close()
	conn, err := clone.Conn(ctx)
	if err != nil {
		return nil, err
	}
	defer conn.Close()
	if _, err := conn.ExecContext(ctx, "PRAGMA temp_store=MEMORY"); err != nil {
		return nil, err
	}
	if err := copySQLiteSnapshot(ctx, db, conn, migrationCopyLimit); err != nil {
		return nil, err
	}
	if err := replaySQLiteMigration(ctx, conn, steps); err != nil {
		return nil, err
	}
	return &grid{
		Columns: []string{"Validated statements", "Result"},
		Rows:    [][]value{{{Kind: "text", Text: strconv.Itoa(len(steps))}, {Kind: "text", Text: "Passed on an isolated SQLite copy"}}},
	}, nil
}

func replaySQLiteMigration(ctx context.Context, conn *sql.Conn, steps []migrationStep) error {
	tx, err := conn.BeginTx(ctx, nil)
	if err != nil {
		return err
	}
	defer tx.Rollback()
	var current migrationStep
	var authorizedDDL bool
	err = conn.Raw(func(driver any) error {
		native, ok := driver.(*sqlite3.SQLiteConn)
		if !ok {
			return errors.New("Migration validation requires a native SQLite connection.")
		}
		native.SetLimit(sqlite3.SQLITE_LIMIT_ATTACHED, 0)
		native.RegisterAuthorizer(func(action int, first, second, database string) int {
			decision := migrationAuthorizer(current, action, first, second, database)
			if decision == sqlite3.SQLITE_OK && (action == sqlite3.SQLITE_ALTER_TABLE || action == sqlite3.SQLITE_CREATE_TABLE && first == current.Table) {
				authorizedDDL = true
			}
			return decision
		})
		return nil
	})
	if err != nil {
		return err
	}
	defer conn.Raw(func(driver any) error {
		driver.(*sqlite3.SQLiteConn).RegisterAuthorizer(nil)
		return nil
	})

	for index, step := range steps {
		current = step
		authorizedDDL = false
		if err := executeMigrationStep(ctx, tx, step.SQL, &authorizedDDL); err != nil {
			return fmt.Errorf("Migration statement %d: %w", index+1, err)
		}
	}
	return ctx.Err()
}

func executeMigrationStep(ctx context.Context, tx *sql.Tx, statement string, authorizedDDL *bool) error {
	// Preparing a single statement prevents the SQLite driver's ExecContext path
	// from traversing the SQL tail.
	prepared, err := tx.PrepareContext(ctx, statement)
	if err != nil {
		return err
	}
	defer prepared.Close()
	if !*authorizedDDL {
		return errors.New("SQLite did not authorize the expected table operation.")
	}
	_, err = prepared.ExecContext(ctx)
	return err
}

func migrationAuthorizer(step migrationStep, action int, first, second, database string) int {
	main := database == "main"
	schema := first == "sqlite_master" || first == "sqlite_schema"
	create := step.Kind == "create-table"
	alter := step.Kind == "add-column"
	allowed := false
	switch action {
	case sqlite3.SQLITE_CREATE_TABLE:
		allowed = create && main && (first == step.Table || first == "sqlite_sequence")
	case sqlite3.SQLITE_CREATE_INDEX:
		// These index objects are generated internally for UNIQUE and PRIMARY KEY.
		allowed = create && main && second == step.Table && strings.HasPrefix(first, "sqlite_autoindex_"+step.Table+"_")
	case sqlite3.SQLITE_ALTER_TABLE:
		allowed = alter && first == "main" && second == step.Table && database == ""
	case sqlite3.SQLITE_INSERT, sqlite3.SQLITE_UPDATE:
		allowed = main && schema
	case sqlite3.SQLITE_READ:
		allowed = main && (schema || first == step.Table || alter && first == "pragma_quick_check")
	case sqlite3.SQLITE_SELECT:
		// SQLite checks existing rows when extending STRICT tables.
		allowed = alter
	case sqlite3.SQLITE_PRAGMA:
		allowed = alter && main && first == "quick_check" && second == step.Table
	case sqlite3.SQLITE_FUNCTION:
		// These functions are used by SQLite's schema rewrite and constraint check.
		switch second {
		case "printf", "substr", "length", "glob", "sqlite_rename_quotefix", "sqlite_rename_test":
			allowed = alter
		}
	}
	if allowed {
		return sqlite3.SQLITE_OK
	}
	return sqlite3.SQLITE_DENY
}

type migrationToken struct {
	text  string
	quote byte
}

func (t migrationToken) is(text string) bool {
	return t.quote == 0 && strings.EqualFold(t.text, text)
}

func (t migrationToken) identifier() bool {
	return t.quote != 0 || len(t.text) != 0 && isKeywordChar(t.text[0])
}

func checkMigrationStep(step migrationStep) error {
	invalid := errors.New("Expected one additive SQLite statement for the named table in main.")
	if step.Table == "" || strings.HasPrefix(strings.ToLower(step.Table), "sqlite_") {
		return invalid
	}
	tokens, err := sqliteMigrationTokens(step.SQL)
	if err != nil {
		return err
	}
	if len(tokens) < 4 || !tokens[1].is("TABLE") {
		return invalid
	}
	nameAt := 2
	if len(tokens) >= 5 && tokens[2].identifier() && strings.EqualFold(tokens[2].text, "main") && tokens[3].is(".") {
		nameAt = 4
	}
	if !tokens[nameAt].identifier() || tokens[nameAt].text != step.Table {
		return invalid
	}
	body := tokens[nameAt+1:]
	switch step.Kind {
	case "create-table":
		if tokens[0].is("CREATE") && len(body) > 1 && body[0].is("(") {
			for _, token := range body[1:] {
				if token.is("SELECT") {
					return invalid
				}
			}
			return nil
		}
	case "add-column":
		if tokens[0].is("ALTER") && len(body) >= 4 && body[0].is("ADD") && body[1].is("COLUMN") &&
			body[2].identifier() && safeMigrationColumnType(body[3:]) {
			return nil
		}
	}
	return invalid
}

func safeMigrationColumnType(tokens []migrationToken) bool {
	if len(tokens) > 2 && tokens[len(tokens)-2].is("DEFAULT") && tokens[len(tokens)-1].is("NULL") {
		tokens = tokens[:len(tokens)-2]
	}
	depth := 0
	for _, token := range tokens {
		switch {
		case token.is("(") && depth == 0:
			depth++
		case token.is(")") && depth == 1:
			depth--
		case token.is(",") && depth == 1:
		case token.quote != 0 || !token.identifier():
			return false
		default:
			switch strings.ToUpper(token.text) {
			case "AS", "CHECK", "COLLATE", "CONSTRAINT", "DEFAULT", "GENERATED", "NOT", "NULL", "PRIMARY", "REFERENCES", "UNIQUE":
				return false
			}
		}
	}
	return depth == 0
}

func sqliteMigrationTokens(statement string) ([]migrationToken, error) {
	if strings.IndexByte(statement, 0) >= 0 {
		return nil, errors.New("Remove NUL bytes from the migration statement.")
	}
	var tokens []migrationToken
	ended := false
	for len(statement) != 0 {
		statement = strings.TrimLeft(statement, " \t\n\r\f\v")
		if len(statement) == 0 {
			break
		}
		char := statement[0]
		switch {
		case strings.HasPrefix(statement, "--"):
			end := strings.IndexByte(statement, '\n')
			if end < 0 {
				return tokens, nil
			}
			statement = statement[end+1:]
		case strings.HasPrefix(statement, "/*"):
			end := blockCommentEnd(statement, false)
			if end < 0 {
				return nil, errors.New("Close the migration statement's comment.")
			}
			statement = statement[end:]
		case ended:
			return nil, errors.New("Each migration entry must contain one statement.")
		case char == ';':
			ended = true
			statement = statement[1:]
		case char == '[':
			end := strings.IndexByte(statement, ']')
			if end < 0 {
				return nil, errors.New("Close the migration statement's bracketed name.")
			}
			tokens = append(tokens, migrationToken{text: statement[1:end], quote: char})
			statement = statement[end+1:]
		case char == '\'' || char == '"' || char == '`':
			end := quotedEnd(statement, 0, char, false)
			if end < 0 {
				return nil, errors.New("Close the migration statement's quoted text.")
			}
			delimiter := string(char)
			tokens = append(tokens, migrationToken{text: strings.ReplaceAll(statement[1:end-1], delimiter+delimiter, delimiter), quote: char})
			statement = statement[end:]
		default:
			end := 1
			if isKeywordChar(char) {
				for end < len(statement) && (isKeywordChar(statement[end]) || statement[end] == '$') {
					end++
				}
			}
			tokens = append(tokens, migrationToken{text: statement[:end]})
			statement = statement[end:]
		}
	}
	return tokens, nil
}
