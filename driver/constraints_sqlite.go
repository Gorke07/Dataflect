package main

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"strings"
	"unicode/utf8"
)

const sqliteConstraintDDLBytes = 256 * 1024

func sqliteConstraints(ctx context.Context, tx *sql.Tx, item object) ([]constraintRow, error) {
	var shadowed bool
	if err := tx.QueryRowContext(ctx, "SELECT EXISTS (SELECT 1 FROM main.sqlite_schema WHERE type IN ('table','view') AND name COLLATE NOCASE IN ('pragma_table_xinfo','pragma_index_list','pragma_index_xinfo','pragma_foreign_key_list'))").Scan(&shadowed); err != nil {
		return nil, err
	}
	if shadowed {
		return nil, errors.New("A table or view in this SQLite file uses a name reserved for constraint metadata.")
	}
	var out []constraintRow
	primary, err := sqliteConstraintPrimary(ctx, tx, item.Name)
	if err != nil {
		return nil, err
	}
	if len(primary) > 0 {
		out = append(out, constraintRow{name: "Primary key", kind: "Primary key", definition: "PRIMARY KEY (" + strings.Join(primary, ", ") + ")"})
	}
	unique, err := sqliteConstraintUnique(ctx, tx, item.Name, constraintLimit+1-len(out))
	if err != nil {
		return nil, err
	}
	out = append(out, unique...)
	if len(out) > constraintLimit {
		return out, nil
	}
	foreign, err := sqliteConstraintForeign(ctx, tx, item.Name, constraintLimit+1-len(out))
	if err != nil {
		return nil, err
	}
	out = append(out, foreign...)
	if len(out) > constraintLimit {
		return out, nil
	}

	var ddl sql.NullString
	var oversized bool
	if err := tx.QueryRowContext(ctx, "SELECT CASE WHEN length(CAST(sql AS BLOB)) <= ? THEN sql END, COALESCE(length(CAST(sql AS BLOB)) > ?, FALSE) FROM main.sqlite_schema WHERE type = 'table' AND name = ? COLLATE BINARY", sqliteConstraintDDLBytes, sqliteConstraintDDLBytes, item.Name).Scan(&ddl, &oversized); err != nil {
		return nil, err
	}
	if oversized {
		return nil, errors.New("The SQLite table definition is too large to inspect its CHECK constraints.")
	}
	checks, err := sqliteConstraintChecks(ddl.String, constraintLimit+1-len(out))
	if err != nil {
		return nil, err
	}
	return append(out, checks...), nil
}

func sqliteConstraintPrimary(ctx context.Context, tx *sql.Tx, table string) ([]string, error) {
	rows, err := tx.QueryContext(ctx, "SELECT name FROM pragma_table_xinfo(?,'main') WHERE pk > 0 ORDER BY pk", table)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var columns []string
	for rows.Next() {
		var name string
		if err := rows.Scan(&name); err != nil {
			return nil, err
		}
		columns = append(columns, quote("sqlite", name))
	}
	return columns, rows.Err()
}

func sqliteConstraintUnique(ctx context.Context, tx *sql.Tx, table string, limit int) ([]constraintRow, error) {
	rows, err := tx.QueryContext(ctx, `
		WITH selected AS MATERIALIZED (
			SELECT name FROM pragma_index_list(?,'main') WHERE origin='u' ORDER BY name COLLATE BINARY LIMIT ?
		)
		SELECT i.name, x.name, x.coll, x."desc"
		FROM selected i JOIN pragma_index_xinfo(i.name,'main') x ON x."key"=1
		ORDER BY i.name COLLATE BINARY, x.seqno`, table, limit)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []constraintRow
	var previous string
	var columns []string
	flush := func() {
		if len(columns) != 0 {
			out = append(out, constraintRow{name: fmt.Sprintf("Unique constraint %d", len(out)+1), kind: "Unique", definition: "UNIQUE (" + strings.Join(columns, ", ") + ")"})
			columns = columns[:0]
		}
	}
	for rows.Next() {
		var index, name string
		var collation sql.NullString
		var descending bool
		if err := rows.Scan(&index, &name, &collation, &descending); err != nil {
			return nil, err
		}
		if index != previous {
			flush()
			previous = index
		}
		column := quote("sqlite", name)
		if collation.Valid && !strings.EqualFold(collation.String, "BINARY") {
			column += " COLLATE " + quote("sqlite", collation.String)
		}
		if descending {
			column += " DESC"
		}
		columns = append(columns, column)
	}
	flush()
	return out, rows.Err()
}

func sqliteConstraintForeign(ctx context.Context, tx *sql.Tx, table string, limit int) ([]constraintRow, error) {
	rows, err := tx.QueryContext(ctx, `
		WITH keys AS MATERIALIZED (SELECT id, seq, "table", "from", "to", on_update, on_delete FROM pragma_foreign_key_list(?,'main')),
		selected AS (SELECT DISTINCT id FROM keys ORDER BY id LIMIT ?)
		SELECT keys.id, keys."table", keys."from", keys."to", keys.on_update, keys.on_delete
		FROM keys JOIN selected ON selected.id=keys.id ORDER BY keys.id, keys.seq`, table, limit)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var out []constraintRow
	var from, to []string
	var target, update, deleteAction string
	previous := -1
	flush := func() {
		if len(from) == 0 {
			return
		}
		definition := "FOREIGN KEY (" + strings.Join(from, ", ") + ") REFERENCES " + quote("sqlite", target)
		if len(to) == len(from) {
			definition += " (" + strings.Join(to, ", ") + ")"
		}
		definition += " ON UPDATE " + update + " ON DELETE " + deleteAction
		out = append(out, constraintRow{name: fmt.Sprintf("Foreign key %d", len(out)+1), kind: "Foreign key", definition: definition})
		from, to = from[:0], to[:0]
	}
	for rows.Next() {
		var id int
		var name, column, onUpdate, onDelete string
		var referredColumn sql.NullString
		if err := rows.Scan(&id, &name, &column, &referredColumn, &onUpdate, &onDelete); err != nil {
			return nil, err
		}
		if id != previous {
			flush()
			previous, target, update, deleteAction = id, name, onUpdate, onDelete
		}
		from = append(from, quote("sqlite", column))
		if referredColumn.Valid {
			to = append(to, quote("sqlite", referredColumn.String))
		}
	}
	flush()
	return out, rows.Err()
}

type sqliteConstraintToken struct {
	migrationToken
	start, end int
}

func (t sqliteConstraintToken) is(keyword string) bool {
	// SQLite folds ASCII keywords. Unicode lookalikes can be valid type names.
	return len(t.text) == len(keyword) && t.migrationToken.is(keyword)
}

func sqliteConstraintChecks(ddl string, limit int) ([]constraintRow, error) {
	if ddl == "" || limit <= 0 {
		return nil, nil
	}
	tokens, err := sqliteConstraintTokens(ddl)
	if err != nil {
		return nil, err
	}
	if len(tokens) < 4 || !tokens[0].is("CREATE") || !tokens[1].is("TABLE") {
		return nil, nil
	}
	open := 3 // after CREATE TABLE and the table name
	if len(tokens) > 5 && tokens[2].is("IF") && tokens[3].is("NOT") && tokens[4].is("EXISTS") {
		open += 3
	}
	if open+2 < len(tokens) && tokens[open].is(".") {
		open += 2
	}
	if open >= len(tokens) || !tokens[open-1].identifier() || !tokens[open].is("(") {
		return nil, nil
	}
	var out []constraintRow
	depth := 1
	for index := open + 1; index < len(tokens) && depth > 0; index++ {
		token := tokens[index]
		switch {
		case token.is("("):
			depth++
		case token.is(")"):
			depth--
		case depth == 1 && token.is("CHECK") && index+1 < len(tokens) && tokens[index+1].is("("):
			end := index + 2
			for nest := 1; end < len(tokens); end++ {
				if tokens[end].is("(") {
					nest++
				} else if tokens[end].is(")") {
					nest--
					if nest == 0 {
						break
					}
				}
			}
			if end >= len(tokens) {
				return nil, errors.New("The SQLite CHECK expression is incomplete.")
			}
			name := fmt.Sprintf("Check constraint %d", len(out)+1)
			if index >= open+3 && tokens[index-2].is("CONSTRAINT") && tokens[index-1].identifier() && tokens[index-1].text != "" {
				name = tokens[index-1].text
			}
			out = append(out, constraintRow{name: name, kind: "Check", definition: ddl[token.start:tokens[end].end]})
			if len(out) == limit {
				return out, nil
			}
			index = end
		}
	}
	if depth != 0 {
		return nil, errors.New("The SQLite table definition is incomplete.")
	}
	return out, nil
}

func sqliteConstraintTokens(ddl string) ([]sqliteConstraintToken, error) {
	malformed := errors.New("The SQLite table definition contains incomplete SQL text.")
	if !utf8.ValidString(ddl) || strings.IndexByte(ddl, 0) >= 0 {
		return nil, malformed
	}
	var tokens []sqliteConstraintToken
	for index := 0; index < len(ddl); {
		rest := ddl[index:]
		char := rest[0]
		end := index + 1
		token := migrationToken{text: rest[:1]}
		switch {
		case strings.ContainsRune(" \t\n\r\f", rune(char)):
			index++
			continue
		case strings.HasPrefix(rest, "--"):
			newline := strings.IndexByte(rest, '\n')
			if newline < 0 {
				return tokens, nil
			}
			index += newline + 1
			continue
		case strings.HasPrefix(rest, "/*"):
			length := blockCommentEnd(rest, false)
			if length < 0 {
				return nil, malformed
			}
			index += length
			continue
		case char == '[':
			close := strings.IndexByte(rest, ']')
			if close < 0 {
				return nil, malformed
			}
			token = migrationToken{text: rest[1:close], quote: char}
			end = index + close + 1
		case char == '\'' || char == '"' || char == '`':
			end = quotedEnd(ddl, index, char, false)
			if end < 0 {
				return nil, malformed
			}
			delimiter := string(char)
			token = migrationToken{text: strings.ReplaceAll(ddl[index+1:end-1], delimiter+delimiter, delimiter), quote: char}
		case isKeywordChar(char):
			for end < len(ddl) && sqlIdentifierByte(ddl[end]) {
				end++
			}
			token.text = ddl[index:end]
		}
		tokens = append(tokens, sqliteConstraintToken{migrationToken: token, start: index, end: end})
		index = end
	}
	return tokens, nil
}
