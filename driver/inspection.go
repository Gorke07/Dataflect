package main

import (
	"context"
	"database/sql"
	"encoding/binary"
	"encoding/hex"
	"errors"
	"fmt"
	"strconv"
	"strings"
	"unicode/utf16"
	"unicode/utf8"
)

const (
	inspectColumnLimit = 64
	inspectTextLimit   = 4 * 1024
	inspectBlobLimit   = 64
	inspectTotalLimit  = 64 * 1024
	inspectHeaderLimit = 16 * 1024
)

type rowInspection struct {
	Columns       []inspectedCell `json:"columns"`
	HiddenColumns int             `json:"hidden_columns"`
}

type inspectedCell struct {
	Name           string `json:"name"`
	Type           string `json:"type"`
	Kind           string `json:"kind"`
	Text           string `json:"text"`
	Bytes          int64  `json:"bytes"`
	Truncated      bool   `json:"truncated"`
	Identity       bool   `json:"identity,omitempty"`
	DuplicateLossy bool   `json:"duplicate_lossy,omitempty"`
}

func inspectRow(ctx context.Context, db *sql.DB, req request) (*rowInspection, error) {
	if req.Object.Kind != "table" {
		return nil, errors.New("Choose a table row with a primary key.")
	}
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return nil, err
	}
	defer tx.Rollback()
	lookup, err := prepareInspectionLookup(ctx, tx, req)
	if err != nil {
		return nil, err
	}
	result := &rowInspection{HiddenColumns: max(0, len(lookup.fields)-inspectColumnLimit)}
	fields := lookup.fields[:min(len(lookup.fields), inspectColumnLimit)]
	result.Columns = make([]inspectedCell, len(fields))
	sqlite := lookup.engine == "sqlite"
	projectionWidth := 3
	if sqlite {
		projectionWidth++
	}
	projection := make([]string, 0, len(fields)*projectionWidth)
	headerBytes := 0
	for i, field := range fields {
		headerBytes += len(field.Name) + len(field.Type)
		if headerBytes > inspectHeaderLimit {
			return nil, errors.New("The row's column metadata is too large to inspect.")
		}
		result.Columns[i] = inspectedCell{Name: field.Name, Type: field.Type, Identity: field.Identity}
		projection = append(projection, inspectionProjection(lookup.engine, field, lookup.postgresBinary[field.Name])...)
		if sqlite {
			projection = append(projection, sqliteDuplicateLossy(field))
		}
	}
	sizes := make([]sql.NullInt64, len(fields))
	prefixes := make([][]byte, len(fields))
	destinations := make([]any, 0, len(fields)*projectionWidth)
	for i := range fields {
		destinations = append(destinations, &result.Columns[i].Kind, &sizes[i], &prefixes[i])
		if sqlite {
			destinations = append(destinations, &result.Columns[i].DuplicateLossy)
		}
	}
	if err := lookup.read(ctx, tx, projection, destinations); err != nil {
		return nil, err
	}
	budget := inspectTotalLimit
	for i := range result.Columns {
		result.Columns[i].Bytes = sizes[i].Int64
		setInspectionPreview(&result.Columns[i], prefixes[i], &budget, lookup.encoding)
	}
	return result, nil
}

func sqliteDuplicateLossy(field column) string {
	name := quote("sqlite", field.Name)
	storage := "typeof(" + name + ")"
	declared := strings.ToUpper(strings.TrimSpace(field.Type))
	// INT and text affinity take precedence over BLOB in SQLite's type rules.
	if declared == "ANY" || declared == "" ||
		(strings.Contains(declared, "BLOB") && !strings.Contains(declared, "INT") && !strings.Contains(declared, "CHAR") &&
			!strings.Contains(declared, "CLOB") && !strings.Contains(declared, "TEXT")) {
		return storage + " IN ('integer','real')"
	}
	return "CASE WHEN " + storage + "='real' THEN CAST(CAST(" + name + " AS TEXT) AS REAL)<>" + name + " ELSE 0 END"
}

type inspectionLookup struct {
	engine         string
	from           string
	args           []any
	fields         []column
	keys           []column
	keyColumns     []string
	expected       map[string]value
	postgresBinary map[string]bool
	encoding       binary.ByteOrder
}

func prepareInspectionLookup(ctx context.Context, tx *sql.Tx, req request) (inspectionLookup, error) {
	lookup := inspectionLookup{engine: req.Source.Engine, expected: req.Row}
	if lookup.engine == "sqlite" {
		var encoding string
		if err := tx.QueryRowContext(ctx, "PRAGMA encoding").Scan(&encoding); err != nil {
			return inspectionLookup{}, err
		}
		switch strings.ToLower(encoding) {
		case "utf-16le":
			lookup.encoding = binary.LittleEndian
		case "utf-16be":
			lookup.encoding = binary.BigEndian
		}
	}
	fields, err := listColumns(ctx, tx, lookup.engine, req.Object)
	if err != nil {
		return inspectionLookup{}, err
	}
	lookup.fields = fields
	var keyBounds []string
	keyNameBytes := 0
	for _, field := range fields {
		if field.Primary == 0 {
			continue
		}
		keyNameBytes += len(field.Name)
		cell, ok := req.Row[field.Name]
		if !ok || cell.Kind != "text" {
			return inspectionLookup{}, errors.New("Reload the grid and select a row with all primary-key values visible and complete.")
		}
		if _, err := mutationValue(cell, false); err != nil {
			return inspectionLookup{}, fmt.Errorf("Primary key %q: %w", field.Name, err)
		}
		name := quote(lookup.engine, field.Name)
		lookup.keys = append(lookup.keys, field)
		lookup.keyColumns = append(lookup.keyColumns, name)
		keyBounds = append(keyBounds, inspectionKeyBound(lookup.engine, name))
	}
	if len(lookup.keys) == 0 {
		return inspectionLookup{}, errors.New("This table needs a primary key before its rows can be inspected.")
	}
	if keyNameBytes > inspectHeaderLimit || len(lookup.keys) > inspectColumnLimit {
		return inspectionLookup{}, errors.New("This primary key is too wide to inspect.")
	}
	where, args, err := mutationKeyPredicate(lookup.engine, lookup.keys, req.Row)
	if err != nil {
		return inspectionLookup{}, err
	}
	lookup.args = args
	lookup.from = " FROM " + qualified(lookup.engine, req.Object) + where + " AND " + strings.Join(keyBounds, " AND ") + " LIMIT 2"
	if lookup.engine == "postgres" {
		lookup.postgresBinary, err = postgresInspectionBinary(ctx, tx, req.Object)
		if err != nil {
			return inspectionLookup{}, err
		}
	}
	return lookup, nil
}

func inspectionKeyBound(engine, name string) string {
	// Normal grid keys are small. Limit the raw key fetch even if a database
	// collation considers a much wider value equal to the supplied key.
	var length string
	switch engine {
	case "sqlite":
		length = "length(CAST(" + name + " AS BLOB))"
	case "postgres":
		length = "octet_length(CAST(" + name + " AS text))"
	default:
		length = "octet_length(CAST(" + name + " AS BINARY))"
	}
	return length + "<=" + strconv.Itoa(inspectTextLimit)
}

func postgresInspectionBinary(ctx context.Context, tx *sql.Tx, object object) (map[string]bool, error) {
	// Domains keep their display type while the recursive lookup finds bytea storage.
	rows, err := tx.QueryContext(ctx, `WITH RECURSIVE column_types(name,type_oid) AS (
		SELECT a.attname, a.atttypid FROM pg_catalog.pg_attribute a
		JOIN pg_catalog.pg_class c ON a.attrelid=c.oid JOIN pg_catalog.pg_namespace n ON c.relnamespace=n.oid
		WHERE n.nspname=$1 AND c.relname=$2 AND a.attnum>0 AND NOT a.attisdropped
		UNION ALL SELECT cols.name, t.typbasetype FROM column_types cols
		JOIN pg_catalog.pg_type t ON cols.type_oid=t.oid WHERE t.typbasetype<>0
	) SELECT name FROM column_types WHERE type_oid='pg_catalog.bytea'::regtype`, object.Schema, object.Name)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	fields := make(map[string]bool)
	for rows.Next() {
		var name string
		if err := rows.Scan(&name); err != nil {
			return nil, err
		}
		fields[name] = true
	}
	return fields, rows.Err()
}

type inspectionFieldSQL struct {
	kind   string
	bytes  string
	length string
}

func inspectionColumnSQL(engine string, field column, postgresBinary bool) inspectionFieldSQL {
	name := quote(engine, field.Name)
	if engine == "sqlite" {
		bytes := "CAST(" + name + " AS BLOB)"
		kind := "CASE typeof(" + name + ") WHEN 'null' THEN 'null' WHEN 'blob' THEN 'blob' ELSE 'text' END"
		return inspectionFieldSQL{kind, bytes, "length(" + bytes + ")"}
	}

	kind := "text"
	bytes := ""
	if engine == "postgres" {
		bytes = "pg_catalog.convert_to(CAST(" + name + " AS text),'UTF8')"
		if postgresBinary {
			kind = "blob"
			bytes = "CAST(" + name + " AS bytea)"
		}
	} else {
		bytes = "CAST(CAST(" + name + " AS CHAR CHARACTER SET utf8mb4) AS BINARY)"
		base, _, _ := strings.Cut(strings.ToLower(field.Type), "(")
		switch base {
		case "binary", "varbinary", "blob", "tinyblob", "mediumblob", "longblob", "bit", "geometry", "point",
			"linestring", "polygon", "multipoint", "multilinestring", "multipolygon", "geometrycollection", "vector":
			kind = "blob"
			bytes = "CAST(" + name + " AS BINARY)"
		}
	}
	return inspectionFieldSQL{"CASE WHEN " + name + " IS NULL THEN 'null' ELSE '" + kind + "' END", bytes, "octet_length(" + bytes + ")"}
}

func inspectionProjection(engine string, field column, postgresBinary bool) []string {
	parts := inspectionColumnSQL(engine, field, postgresBinary)
	budget := "CASE WHEN (" + parts.kind + ")='blob' THEN " + strconv.Itoa(inspectBlobLimit) + " ELSE " + strconv.Itoa(inspectTextLimit) + " END"
	prefix := "LEFT(" + parts.bytes + "," + budget + ")"
	switch engine {
	case "sqlite":
		prefix = "substr(" + parts.bytes + ",1," + budget + ")"
	case "postgres":
		prefix = "substring(" + parts.bytes + " FROM 1 FOR " + budget + ")"
	}
	return []string{parts.kind, parts.length, prefix}
}

func (lookup inspectionLookup) read(ctx context.Context, tx *sql.Tx, columns []string, destinations []any) error {
	query := "SELECT " + strings.Join(lookup.keyColumns, ", ") + ", " + strings.Join(columns, ", ") + lookup.from
	rows, err := tx.QueryContext(ctx, query, lookup.args...)
	if err != nil {
		return err
	}
	defer rows.Close()

	notFound := errors.New("The selected primary key no longer identifies exactly one row. Reload the data grid.")
	if !rows.Next() {
		if err := rows.Err(); err != nil {
			return err
		}
		return notFound
	}
	types, err := rows.ColumnTypes()
	if err != nil {
		return err
	}
	rawKeys := make([]any, len(lookup.keys))
	targets := make([]any, 0, len(rawKeys)+len(destinations))
	for i := range rawKeys {
		targets = append(targets, &rawKeys[i])
	}
	targets = append(targets, destinations...)
	if err := rows.Scan(targets...); err != nil {
		return err
	}
	for i, key := range lookup.keys {
		if !matchesCanonicalCell(lookup.engine, types[i].DatabaseTypeName(), rawKeys[i], lookup.expected[key.Name]) {
			return notFound
		}
	}
	if rows.Next() {
		return notFound
	}
	return rows.Err()
}

func setInspectionPreview(cell *inspectedCell, prefix []byte, budget *int, encoding binary.ByteOrder) {
	if cell.Kind == "null" {
		return
	}
	if cell.Kind == "blob" {
		prefix = prefix[:min(len(prefix), inspectBlobLimit, *budget/2)]
		cell.Text = hex.EncodeToString(prefix)
		cell.Truncated = int64(len(prefix)) < cell.Bytes
	} else {
		short := int64(len(prefix)) < cell.Bytes
		text, invalid := inspectionText(prefix, short, encoding)
		end := min(len(text), inspectTextLimit, *budget)
		for end < len(text) && !utf8.RuneStart(text[end]) {
			end--
		}
		cell.Text = text[:end]
		cell.Truncated = short || invalid || end < len(text)
	}
	*budget -= len(cell.Text)
}

func inspectionText(prefix []byte, short bool, encoding binary.ByteOrder) (string, bool) {
	if encoding == nil {
		if short && len(prefix) != 0 {
			start := len(prefix) - 1
			for start > 0 && len(prefix)-start < utf8.UTFMax && !utf8.RuneStart(prefix[start]) {
				start--
			}
			if !utf8.FullRune(prefix[start:]) {
				prefix = prefix[:start]
			}
		}
		original := string(prefix)
		text := strings.ToValidUTF8(original, "�")
		return text, text != original
	}
	text, invalid, overflow := decodeInspectionUTF16(prefix, short, encoding, inspectTextLimit)
	return text, invalid || overflow
}

func decodeInspectionUTF16(prefix []byte, short bool, encoding binary.ByteOrder, limit int) (string, bool, bool) {
	var out strings.Builder
	invalid := len(prefix)%2 != 0 && !short
	for len(prefix) >= 2 {
		current := rune(encoding.Uint16(prefix))
		prefix = prefix[2:]
		if utf16.IsSurrogate(current) {
			if len(prefix) >= 2 {
				current = utf16.DecodeRune(current, rune(encoding.Uint16(prefix)))
				if current != utf8.RuneError {
					prefix = prefix[2:]
				}
			} else if short && current <= 0xdbff {
				break
			} else {
				current = utf8.RuneError
			}
			invalid = invalid || current == utf8.RuneError
		}
		if utf8.RuneLen(current) > limit-out.Len() {
			return out.String(), invalid, true
		}
		out.WriteRune(current)
	}
	return out.String(), invalid, false
}
