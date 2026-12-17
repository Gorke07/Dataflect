package main

import (
	"context"
	"database/sql"
	"slices"
	"strings"
	"unicode/utf8"
)

func mysqlStructureConstraints(ctx context.Context, tx *sql.Tx, item object) ([]constraintRow, bool, error) {
	catalog, err := readMySQLConstraints(ctx, tx, item)
	if err != nil {
		return nil, false, err
	}
	var version string
	if err := tx.QueryRowContext(ctx, "SELECT VERSION()").Scan(&version); err != nil {
		return nil, false, err
	}
	if !strings.Contains(strings.ToLower(version), "mariadb") {
		return catalog, false, nil
	}
	// MariaDB can hide TABLE_CONSTRAINTS, CHECK_CONSTRAINTS and
	// REFERENTIAL_CONSTRAINTS from a user who can still SHOW CREATE TABLE.
	ansiQuotes, escapeStrings, err := mysqlCatalogDDLMode(ctx, tx)
	if err != nil {
		return catalog, true, nil
	}
	ddl, err := mysqlCatalogCreateTable(ctx, tx, item)
	if err != nil || len(ddl) > mysqlRelationshipDDLByteLimit || !utf8.ValidString(ddl) {
		return catalog, true, nil
	}
	declared, complete := mysqlDeclaredConstraints(ddl, ansiQuotes, escapeStrings)
	keys := make(map[mysqlConstraintKey]int, len(catalog))
	for index, row := range catalog {
		keys[mysqlConstraintKey{row.name, row.kind}] = index
	}
	for _, row := range declared {
		key := mysqlConstraintKey{row.name, row.kind}
		if index, exists := keys[key]; exists {
			catalog[index] = row
		} else {
			keys[key] = len(catalog)
			catalog = append(catalog, row)
		}
	}
	slices.SortFunc(catalog, func(left, right constraintRow) int {
		if order := strings.Compare(left.name, right.name); order != 0 {
			return order
		}
		return strings.Compare(left.kind, right.kind)
	})
	return catalog, !complete, nil
}

// Split the table's server-deparsed parenthesized column/constraint list.
// Index expressions, strings, and identifiers can contain delimiters.
func mysqlDeclaredConstraints(ddl string, ansiQuotes, escapeStrings bool) ([]constraintRow, bool) {
	var constraints []constraintRow
	depth, start := 0, 0
	complete := true
	add := func(end int) {
		row, recognized := mysqlDeclaredConstraint(strings.TrimSpace(ddl[start:end]), ansiQuotes)
		complete = complete && recognized
		if row != (constraintRow{}) && len(constraints) <= structureRowLimit {
			constraints = append(constraints, row)
		} else if row != (constraintRow{}) {
			complete = false
		}
	}
	for pos := 0; pos < len(ddl); {
		switch next := ddl[pos]; {
		case next == '`' || next == '"' || next == '\'':
			end := quotedEnd(ddl, pos, next, escapeStrings && (next == '\'' || next == '"' && !ansiQuotes))
			if end < 0 {
				return nil, false
			}
			pos = end
			continue
		case strings.HasPrefix(ddl[pos:], "/*"):
			complete = complete && !(depth == 1 && (strings.HasPrefix(ddl[pos:], "/*!") || strings.HasPrefix(ddl[pos:], "/*M!")))
			end := blockCommentEnd(ddl[pos:], false)
			if end < 0 {
				return nil, false
			}
			pos += end
			continue
		case next == '(':
			depth++
			if depth == 1 {
				start = pos + 1
			}
		case next == ',' && depth == 1:
			add(pos)
			start = pos + 1
		case depth == 1 && pos > start && (ddl[pos-1] == ' ' || ddl[pos-1] == '\t') &&
			(strings.HasPrefix(ddl[pos:], "CHECK ") || strings.HasPrefix(ddl[pos:], "CHECK(")):
			head := strings.TrimSpace(ddl[start:pos])
			if strings.HasPrefix(head, "`") || ansiQuotes && strings.HasPrefix(head, `"`) {
				// Inline checks do not always have an independently visible name.
				complete = false
			}
		case next == ')':
			if depth == 1 {
				add(pos)
				return constraints, complete
			}
			depth--
		}
		pos++
	}
	return nil, false
}

func mysqlDeclaredConstraint(clause string, ansiQuotes bool) (constraintRow, bool) {
	if strings.HasPrefix(clause, "PRIMARY KEY ") {
		return constraintRow{"PRIMARY", "Primary key", clause}, true
	}
	if rest, ok := strings.CutPrefix(clause, "UNIQUE KEY "); ok {
		name, _, ok := mysqlDDLIdentifier(rest, ansiQuotes)
		if !ok {
			return constraintRow{}, false
		}
		return constraintRow{name, "Unique", clause}, true
	}
	if rest, ok := strings.CutPrefix(clause, "CONSTRAINT "); ok {
		name, body, ok := mysqlDDLIdentifier(rest, ansiQuotes)
		if ok {
			switch {
			case strings.HasPrefix(body, "FOREIGN KEY "):
				return constraintRow{name, "Foreign key", body}, true
			case strings.HasPrefix(body, "CHECK ") || strings.HasPrefix(body, "CHECK("):
				return constraintRow{name, "Check", body}, true
			}
		}
		return constraintRow{}, false
	}
	if strings.HasPrefix(clause, "CHECK ") || strings.HasPrefix(clause, "CHECK(") {
		// Inline or unnamed checks do not have an independently verified name.
		return constraintRow{}, false
	}
	return constraintRow{}, true
}

func mysqlDDLIdentifier(text string, ansiQuotes bool) (string, string, bool) {
	if len(text) < 2 || !(text[0] == '`' || ansiQuotes && text[0] == '"') {
		return "", "", false
	}
	mark := string(text[0])
	end := quotedEnd(text, 0, text[0], false)
	if end <= 2 {
		return "", "", false
	}
	return strings.ReplaceAll(text[1:end-1], mark+mark, mark), strings.TrimSpace(text[end:]), true
}
