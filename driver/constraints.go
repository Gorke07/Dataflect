package main

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"strings"
	"unicode/utf8"
)

const constraintLimit = 200
const constraintDefinitionLimit = 4096

type constraintRow struct {
	name, kind, definition string
}

const postgresConstraints = `SELECT k.conname,
    CASE k.contype WHEN 'p' THEN 'Primary key' WHEN 'u' THEN 'Unique'
      WHEN 'f' THEN 'Foreign key' WHEN 'c' THEN 'Check'
      WHEN 'x' THEN 'Exclusion' WHEN 'n' THEN 'Not null' END,
    pg_catalog.left(pg_catalog.pg_get_constraintdef(k.oid),4097)
  FROM pg_catalog.pg_constraint AS k
  JOIN pg_catalog.pg_class AS c ON c.oid=k.conrelid
  JOIN pg_catalog.pg_namespace AS n ON n.oid=c.relnamespace
  WHERE k.contype IN ('p','u','f','c','x','n') AND n.nspname=$1 AND c.relname=$2
  ORDER BY k.conname COLLATE pg_catalog."C", k.contype, k.oid`

const mysqlConstraints = `SELECT t.CONSTRAINT_NAME,
    CASE t.CONSTRAINT_TYPE WHEN 'PRIMARY KEY' THEN 'Primary key' WHEN 'UNIQUE' THEN 'Unique'
      WHEN 'FOREIGN KEY' THEN 'Foreign key' WHEN 'CHECK' THEN 'Check' END,
    %s
  FROM INFORMATION_SCHEMA.TABLE_CONSTRAINTS AS t
  WHERE t.TABLE_SCHEMA=DATABASE()
    AND CAST(t.TABLE_SCHEMA AS BINARY)=CAST(? AS BINARY)
    AND CAST(t.TABLE_NAME AS BINARY)=CAST(? AS BINARY)
    AND t.CONSTRAINT_TYPE IN ('PRIMARY KEY','UNIQUE','FOREIGN KEY','CHECK')
  ORDER BY CAST(t.CONSTRAINT_NAME AS BINARY), t.CONSTRAINT_TYPE`

const mysqlConstraintParts = `SELECT k.CONSTRAINT_NAME,k.ORDINAL_POSITION,k.COLUMN_NAME,
    k.REFERENCED_TABLE_SCHEMA,k.REFERENCED_TABLE_NAME,k.REFERENCED_COLUMN_NAME,
    r.UPDATE_RULE,r.DELETE_RULE,r.MATCH_OPTION
  FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE AS k
  LEFT JOIN INFORMATION_SCHEMA.REFERENTIAL_CONSTRAINTS AS r
    ON k.REFERENCED_TABLE_NAME IS NOT NULL AND r.CONSTRAINT_SCHEMA=k.CONSTRAINT_SCHEMA
    AND CAST(r.CONSTRAINT_SCHEMA AS BINARY)=CAST(k.CONSTRAINT_SCHEMA AS BINARY)
    AND CAST(r.CONSTRAINT_NAME AS BINARY)=CAST(k.CONSTRAINT_NAME AS BINARY)
    AND CAST(r.TABLE_NAME AS BINARY)=CAST(k.TABLE_NAME AS BINARY)
    AND CAST(r.UNIQUE_CONSTRAINT_SCHEMA AS BINARY)=CAST(k.REFERENCED_TABLE_SCHEMA AS BINARY)
    AND CAST(r.REFERENCED_TABLE_NAME AS BINARY)=CAST(k.REFERENCED_TABLE_NAME AS BINARY)
  WHERE k.TABLE_SCHEMA=DATABASE()
    AND CAST(k.TABLE_SCHEMA AS BINARY)=CAST(? AS BINARY)
    AND CAST(k.TABLE_NAME AS BINARY)=CAST(? AS BINARY)
  ORDER BY CAST(k.CONSTRAINT_NAME AS BINARY),k.ORDINAL_POSITION`

func readObjectConstraints(ctx context.Context, db *sql.DB, req request) (*grid, error) {
	engine, item := req.Source.Engine, req.Object
	if item.Kind != "table" && (engine != "postgres" || item.Kind != "foreign table") {
		return nil, errors.New("Choose a table to inspect its constraints.")
	}
	ctx, cancel := context.WithTimeout(ctx, operationTimeout(req.Operation))
	defer cancel()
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
	var rows []constraintRow
	switch engine {
	case "sqlite":
		rows, err = sqliteConstraints(ctx, tx, item)
	case "postgres":
		rows, err = queryConstraintRows(ctx, tx, postgresConstraints, item)
	case "mysql":
		rows, err = readMySQLConstraints(ctx, tx, item)
	default:
		err = errors.New("Constraint metadata is unavailable for this database engine.")
	}
	if err != nil {
		return nil, err
	}
	result := &grid{
		Columns:  []string{"Constraint", "Type", "Definition"},
		Rows:     make([][]value, 0, min(len(rows), constraintLimit)),
		MoreRows: len(rows) > constraintLimit,
	}
	for _, row := range rows[:min(len(rows), constraintLimit)] {
		result.Rows = append(result.Rows, []value{boundedText(row.name), boundedText(row.kind), constraintDefinitionCell(row.definition)})
	}
	return result, nil
}

func queryConstraintRows(ctx context.Context, tx *sql.Tx, statement string, item object) ([]constraintRow, error) {
	rows, err := tx.QueryContext(ctx, statement+fmt.Sprintf(" LIMIT %d", constraintLimit+1), item.Schema, item.Name)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var found []constraintRow
	for rows.Next() {
		var row constraintRow
		var definition sql.NullString
		if err := rows.Scan(&row.name, &row.kind, &definition); err != nil {
			return nil, err
		}
		row.definition = definition.String
		found = append(found, row)
	}
	return found, rows.Err()
}

func constraintDefinitionCell(text string) value {
	if text == "" {
		return value{Kind: "null"}
	}
	text = strings.ToValidUTF8(text, "�")
	if len(text) <= constraintDefinitionLimit {
		return value{Kind: "text", Text: text}
	}
	end := constraintDefinitionLimit - len("…")
	for !utf8.RuneStart(text[end]) {
		end--
	}
	return value{Kind: "truncated", Text: text[:end] + "…"}
}

type mysqlConstraintKey struct{ name, kind string }

type mysqlConstraintDetails struct {
	local, remote       []string
	target              object
	update, drop, match string
	partial             bool
}

func readMySQLConstraints(ctx context.Context, tx *sql.Tx, item object) ([]constraintRow, error) {
	fields, err := mysqlCatalogFields(ctx, tx)
	if err != nil {
		return nil, err
	}
	check := "NULL"
	if fields["CHECK_CONSTRAINTS.CHECK_CLAUSE"] {
		// MariaDB can reuse check names on different tables. Its catalog
		// exposes TABLE_NAME; Oracle MySQL uses schema-wide CHECK names.
		scope := ""
		if fields["CHECK_CONSTRAINTS.TABLE_NAME"] {
			scope = " AND CAST(c.TABLE_NAME AS BINARY)=CAST(t.TABLE_NAME AS BINARY)"
		}
		check = `CASE WHEN t.CONSTRAINT_TYPE='CHECK' THEN (
			SELECT CONCAT('CHECK (',MAX(LEFT(c.CHECK_CLAUSE,4097)),')')
			FROM INFORMATION_SCHEMA.CHECK_CONSTRAINTS AS c
			WHERE c.CONSTRAINT_SCHEMA=t.CONSTRAINT_SCHEMA
			  AND CAST(c.CONSTRAINT_SCHEMA AS BINARY)=CAST(t.CONSTRAINT_SCHEMA AS BINARY)
			  AND CAST(c.CONSTRAINT_NAME AS BINARY)=CAST(t.CONSTRAINT_NAME AS BINARY)` + scope + `
			HAVING COUNT(*)=1) END`
	}
	report, err := queryConstraintRows(ctx, tx, fmt.Sprintf(mysqlConstraints, check), item)
	if err != nil {
		return nil, err
	}
	keys := make(map[mysqlConstraintKey]*mysqlConstraintDetails)
	for _, row := range report[:min(len(report), constraintLimit)] {
		if row.kind != "Check" {
			keys[mysqlConstraintKey{row.name, row.kind}] = &mysqlConstraintDetails{}
		}
	}
	if len(keys) == 0 {
		return report, nil
	}
	if err := readMySQLConstraintParts(ctx, tx, item, keys); err != nil {
		return nil, err
	}
	fullSchema, fullTables, err := mysqlCatalogSelectGrants(ctx, tx, []string{item.Name})
	if err != nil {
		return nil, err
	}
	for i := range report {
		row := &report[i]
		if details := keys[mysqlConstraintKey{row.name, row.kind}]; details != nil {
			row.definition = details.definition(row.kind, fullSchema || fullTables[item.Name])
		}
	}
	return report, nil
}

func readMySQLConstraintParts(ctx context.Context, tx *sql.Tx, item object, keys map[mysqlConstraintKey]*mysqlConstraintDetails) error {
	// The engines bound index arity. Also cap rows independently to protect
	// the report against incomplete or unusually dense server catalogs.
	const partLimit = (constraintLimit + 1) * 32
	rows, err := tx.QueryContext(ctx, mysqlConstraintParts+fmt.Sprintf(" LIMIT %d", partLimit+1), item.Schema, item.Name)
	if err != nil {
		return err
	}
	defer rows.Close()
	count := 0
	for rows.Next() {
		count++
		if count > partLimit {
			for _, detail := range keys {
				detail.partial = true
			}
			break
		}
		var name string
		var ordinal int
		var local, schema, table, remote, update, drop, match sql.NullString
		if err := rows.Scan(&name, &ordinal, &local, &schema, &table, &remote, &update, &drop, &match); err != nil {
			return err
		}
		kind := "Unique"
		if table.Valid {
			kind = "Foreign key"
		} else if name == "PRIMARY" {
			kind = "Primary key"
		}
		part := keys[mysqlConstraintKey{name, kind}]
		if part == nil {
			continue
		}
		if ordinal != len(part.local)+1 {
			part.partial = true
		}
		if !local.Valid || !safeSelectDraftFragment(local.String) {
			part.partial = true
			continue
		}
		part.local = append(part.local, quote("mysql", local.String))
		if kind != "Foreign key" {
			continue
		}
		target := object{Schema: schema.String, Name: table.String}
		if !schema.Valid || !remote.Valid || !safeSelectDraftFragment(schema.String) || !safeSelectDraftFragment(table.String) ||
			!safeSelectDraftFragment(remote.String) || part.target != (object{}) && part.target != target {
			part.partial = true
			continue
		}
		part.target = target
		part.remote = append(part.remote, quote("mysql", remote.String))
		part.update, part.drop, part.match = update.String, drop.String, match.String
	}
	return rows.Err()
}

func (part *mysqlConstraintDetails) definition(kind string, complete bool) string {
	if len(part.local) == 0 {
		return ""
	}
	local := "(" + strings.Join(part.local, ", ") + ")"
	text := strings.ToUpper(kind) + " " + local
	if kind == "Foreign key" {
		if len(part.local) != len(part.remote) || part.target.Name == "" {
			return "Reported columns: " + local
		}
		text += " REFERENCES " + qualified("mysql", part.target) + " (" + strings.Join(part.remote, ", ") + ")"
		switch part.match {
		case "FULL", "PARTIAL", "SIMPLE":
			text += " MATCH " + part.match
		}
		for _, action := range []struct{ name, rule string }{{"DELETE", part.drop}, {"UPDATE", part.update}} {
			switch action.rule {
			case "CASCADE", "SET NULL", "SET DEFAULT", "RESTRICT", "NO ACTION":
				text += " ON " + action.name + " " + action.rule
			}
		}
	}
	// KEY_COLUMN_USAGE does not include index prefixes or functional key
	// parts, so a primary/unique clause is only the reported column list.
	if kind != "Foreign key" || !complete || part.partial || part.update == "" || part.drop == "" {
		return "Reported: " + text
	}
	return text
}
