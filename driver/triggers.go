package main

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"strings"
	"unicode/utf8"
)

const triggerLimit = 100
const triggerDefinitionLimit = 16 * 1024

var errTriggerUnavailable = errors.New("The trigger is no longer visible on this object with the same name.")
var errTriggerDefinitionTooLong = errors.New("The trigger definition exceeds the 16 KiB display limit.")

const postgresTriggerSource = `FROM pg_catalog.pg_trigger AS t
  JOIN pg_catalog.pg_class AS c ON c.oid = t.tgrelid
  JOIN pg_catalog.pg_namespace AS n ON n.oid = c.relnamespace
  WHERE NOT t.tgisinternal AND n.nspname = $1 AND c.relname = $2`

// pg_trigger.tgtype stores BEFORE, INSERT, DELETE, UPDATE, TRUNCATE and
// INSTEAD OF as the bits 2, 4, 8, 16, 32 and 64, respectively.
const postgresTriggers = `SELECT t.tgname AS "Trigger",
    CASE WHEN (t.tgtype & 64) <> 0 THEN 'INSTEAD OF'
         WHEN (t.tgtype & 2) <> 0 THEN 'BEFORE' ELSE 'AFTER' END AS "Timing",
    pg_catalog.concat_ws(', ',
      CASE WHEN (t.tgtype & 4) <> 0 THEN 'INSERT' END,
      CASE WHEN (t.tgtype & 16) <> 0 THEN 'UPDATE' END,
      CASE WHEN (t.tgtype & 8) <> 0 THEN 'DELETE' END,
      CASE WHEN (t.tgtype & 32) <> 0 THEN 'TRUNCATE' END) AS "Events",
    CASE t.tgenabled WHEN 'O' THEN 'Enabled (origin/local)' WHEN 'D' THEN 'Disabled'
      WHEN 'R' THEN 'Replica only' WHEN 'A' THEN 'Always' END AS "Status"
  ` + postgresTriggerSource + ` ORDER BY t.tgname COLLATE pg_catalog."C"`

const postgresTriggerDefinition = `WITH chosen AS MATERIALIZED (
    SELECT pg_catalog.pg_get_triggerdef(t.oid) AS ddl
    ` + postgresTriggerSource + ` AND t.tgname::text COLLATE pg_catalog."C" = $3
  )
  SELECT CASE WHEN pg_catalog.octet_length(ddl) <= $4 THEN ddl END,
    COALESCE(pg_catalog.octet_length(ddl) > $4, FALSE)
  FROM chosen`

const sqliteTriggerSource = `FROM main.sqlite_schema WHERE type = 'trigger' AND tbl_name = ? COLLATE BINARY`

const sqliteTriggerDefinition = `SELECT CASE WHEN length(CAST(sql AS BLOB)) <= ? THEN sql END,
    COALESCE(length(CAST(sql AS BLOB)) > ?, FALSE)
  ` + sqliteTriggerSource + ` AND name = ? COLLATE BINARY`

const mysqlTriggerSource = `FROM INFORMATION_SCHEMA.TRIGGERS
  WHERE EVENT_OBJECT_SCHEMA = DATABASE()
    AND CAST(EVENT_OBJECT_SCHEMA AS BINARY) = CAST(? AS BINARY)
    AND CAST(EVENT_OBJECT_TABLE AS BINARY) = CAST(? AS BINARY)
    AND CAST(TRIGGER_SCHEMA AS BINARY) = CAST(EVENT_OBJECT_SCHEMA AS BINARY)`

const mysqlTriggers = "SELECT TRIGGER_NAME AS `Trigger`, ACTION_TIMING AS `Timing`, " +
	"EVENT_MANIPULATION AS `Events`, NULL AS `Status` " + mysqlTriggerSource +
	" ORDER BY CAST(TRIGGER_NAME AS BINARY), ACTION_TIMING, EVENT_MANIPULATION"

func readObjectTriggers(ctx context.Context, db *sql.DB, req request) (response, error) {
	engine, item := req.Source.Engine, req.Object
	view := item.Kind == "view" && engine != "mysql"
	foreign := item.Kind == "foreign table" && engine == "postgres"
	if item.Kind != "table" && !view && !foreign {
		return response{}, errors.New("Choose a table or supported view to inspect its triggers.")
	}
	ctx, cancel := context.WithTimeout(ctx, operationTimeout(req.Operation))
	defer cancel()
	options := &sql.TxOptions{ReadOnly: true}
	if engine == "postgres" {
		options.Isolation = sql.LevelRepeatableRead
	} else if engine == "mysql" {
		// The association check must see current metadata after the table is locked.
		options.Isolation = sql.LevelReadCommitted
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
	if req.Operation == "trigger-definition" {
		ddl, err := readTriggerDefinition(ctx, tx, req)
		return response{Definition: ddl}, err
	}
	limit := fmt.Sprintf(" LIMIT %d", triggerLimit+1)
	var rows *grid
	switch engine {
	case "sqlite":
		rows, err = readSQLiteTriggers(ctx, tx, item, limit)
	case "postgres":
		rows, err = readGrid(ctx, tx, triggerLimit, postgresTriggers+limit, item.Schema, item.Name)
	case "mysql":
		rows, err = readGrid(ctx, tx, triggerLimit, mysqlTriggers+limit, item.Schema, item.Name)
	default:
		err = errors.New("Trigger metadata is unavailable for this database engine.")
	}
	return response{Grid: rows}, err
}

func readSQLiteTriggers(ctx context.Context, tx *sql.Tx, item object, limit string) (*grid, error) {
	query := "SELECT name, substr(sql,1,1024) " + sqliteTriggerSource + " ORDER BY name COLLATE BINARY" + limit
	rows, err := tx.QueryContext(ctx, query, item.Name)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	result := &grid{Columns: []string{"Trigger", "Timing", "Events", "Status"}, Rows: make([][]value, 0, triggerLimit)}
	for rows.Next() {
		if len(result.Rows) == triggerLimit {
			result.MoreRows = true
			break
		}
		var name string
		var prefix sql.NullString
		if err := rows.Scan(&name, &prefix); err != nil {
			return nil, err
		}
		timing, event := sqliteTriggerTiming(prefix.String)
		timingCell, eventCell := value{Kind: "null"}, value{Kind: "null"}
		if timing != "" {
			timingCell = boundedText(timing)
			eventCell = boundedText(event)
		}
		result.Rows = append(result.Rows, []value{boundedText(name), timingCell, eventCell, {Kind: "null"}})
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}
	return result, nil
}

func sqliteTriggerTiming(prefix string) (timing, event string) {
	next := func() string { return strings.ToUpper(nextSQLiteTriggerToken(&prefix)) }
	if next() != "CREATE" {
		return "", ""
	}
	kind := next()
	if kind == "TEMP" || kind == "TEMPORARY" {
		kind = next()
	}
	if kind != "TRIGGER" {
		return "", ""
	}
	name := next()
	if name == "IF" {
		if next() != "NOT" || next() != "EXISTS" {
			return "", ""
		}
		name = next()
	}
	if name == "" {
		return "", ""
	}
	event = next()
	if event == "." {
		if next() == "" {
			return "", ""
		}
		event = next()
	}
	switch event {
	case "BEFORE", "AFTER":
		timing, event = event, next()
	case "INSTEAD":
		if next() != "OF" {
			return "", ""
		}
		timing, event = "INSTEAD OF", next()
	default:
		timing = "BEFORE" // SQLite's default when timing is omitted.
	}
	switch event {
	case "INSERT", "UPDATE", "DELETE":
		following := next()
		if following == "ON" || event == "UPDATE" && following == "OF" {
			return timing, event
		}
	}
	return "", ""
}

func nextSQLiteTriggerToken(input *string) string {
	text := *input
	for {
		text = strings.TrimLeft(text, " \t\r\n\v\f")
		switch {
		case strings.HasPrefix(text, "/*"):
			end := blockCommentEnd(text, false)
			if end < 0 {
				*input = ""
				return ""
			}
			text = text[end:]
		case strings.HasPrefix(text, "--"):
			end := strings.IndexByte(text, '\n')
			if end < 0 {
				*input = ""
				return ""
			}
			text = text[end+1:]
		default:
			goto token
		}
	}
token:
	if text == "" {
		*input = ""
		return ""
	}
	end := 1
	switch text[0] {
	case '"', '\'', '`':
		end = quotedEnd(text, 0, text[0], false)
	case '[':
		end = strings.IndexByte(text, ']')
		if end >= 0 {
			end++
		}
	case '.', '(', ')', ',', ';':
	default:
		end = strings.IndexAny(text, " \t\r\n\v\f.(),;\x22'\x60[/-")
		if end < 0 {
			end = len(text)
		}
	}
	if end <= 0 {
		*input = ""
		return ""
	}
	*input = text[end:]
	return text[:end]
}

func readTriggerDefinition(ctx context.Context, tx *sql.Tx, req request) (string, error) {
	if req.TriggerName == nil || strings.ContainsRune(*req.TriggerName, 0) || !utf8.ValidString(*req.TriggerName) {
		return "", errors.New("Choose an exact trigger from the trigger report.")
	}
	item, name := req.Object, *req.TriggerName
	var ddl sql.NullString
	var tooLong bool
	var err error
	switch req.Source.Engine {
	case "sqlite":
		err = tx.QueryRowContext(ctx, sqliteTriggerDefinition, triggerDefinitionLimit, triggerDefinitionLimit, item.Name, name).Scan(&ddl, &tooLong)
	case "postgres":
		err = tx.QueryRowContext(ctx, postgresTriggerDefinition, item.Schema, item.Name, name, triggerDefinitionLimit).Scan(&ddl, &tooLong)
	case "mysql":
		ddl, err = readMySQLTriggerDefinition(ctx, tx, item, name)
	default:
		return "", errors.New("Trigger definitions are unavailable for this database engine.")
	}
	if errors.Is(err, sql.ErrNoRows) {
		return "", errTriggerUnavailable
	}
	if err != nil {
		return "", err
	}
	if tooLong || len(ddl.String) > triggerDefinitionLimit {
		return "", errTriggerDefinitionTooLong
	}
	if !ddl.Valid || ddl.String == "" || !utf8.ValidString(ddl.String) || strings.ContainsRune(ddl.String, 0) {
		return "", errors.New("No displayable definition returned for the selected trigger.")
	}
	return ddl.String, nil
}

func readMySQLTriggerDefinition(ctx context.Context, tx *sql.Tx, item object, name string) (sql.NullString, error) {
	// A zero-row query holds a metadata lock on the selected table until
	// the read-only transaction ends. CREATE/DROP TRIGGER cannot move the
	// trigger to another table between the ownership check and SHOW CREATE.
	locked, err := tx.QueryContext(ctx, "SELECT 1 FROM "+qualified("mysql", item)+" LIMIT 0")
	if err != nil {
		return sql.NullString{}, err
	}
	if err := locked.Close(); err != nil {
		return sql.NullString{}, err
	}
	var bodyBytes sql.NullInt64
	err = tx.QueryRowContext(ctx, "SELECT OCTET_LENGTH(ACTION_STATEMENT) "+mysqlTriggerSource+
		" AND CAST(TRIGGER_NAME AS BINARY) = CAST(? AS BINARY)", item.Schema, item.Name, name).Scan(&bodyBytes)
	if err != nil {
		return sql.NullString{}, err
	}
	if !bodyBytes.Valid {
		return sql.NullString{}, errTriggerUnavailable
	}
	if bodyBytes.Int64 > triggerDefinitionLimit {
		return sql.NullString{}, errTriggerDefinitionTooLong
	}
	rows, err := tx.QueryContext(ctx, "SHOW CREATE TRIGGER "+quote("mysql", item.Schema)+"."+quote("mysql", name))
	if err != nil {
		return sql.NullString{}, err
	}
	defer rows.Close()
	names, err := rows.Columns()
	if err != nil {
		return sql.NullString{}, err
	}
	var returnedName, ddl sql.NullString
	scans := make([]any, len(names))
	for i, header := range names {
		switch {
		case strings.EqualFold(header, "Trigger"):
			scans[i] = &returnedName
		case strings.EqualFold(header, "SQL Original Statement"):
			scans[i] = &ddl
		default:
			scans[i] = new(sql.NullString)
		}
	}
	if !rows.Next() {
		if err := rows.Err(); err != nil {
			return sql.NullString{}, err
		}
		return sql.NullString{}, errTriggerUnavailable
	}
	if err := rows.Scan(scans...); err != nil {
		return sql.NullString{}, err
	}
	if !returnedName.Valid || returnedName.String != name {
		return sql.NullString{}, errTriggerUnavailable
	}
	return ddl, rows.Err()
}
