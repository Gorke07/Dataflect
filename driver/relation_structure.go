package main

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"strings"
	"unicode/utf8"
)

const (
	structureRowLimit     = 200
	structureSectionBytes = 256 * 1024
	structureTextBytes    = 4096
	structureViewBytes    = 16 * 1024
	structureLimitSQL     = " LIMIT 201"
)

type relationStructure struct {
	Relation             object                `json:"relation"`
	Columns              []structureColumn     `json:"columns"`
	Constraints          []structureConstraint `json:"constraints"`
	Indexes              []structureIndexPart  `json:"indexes"`
	Definition           *structureText        `json:"definition,omitempty"`
	ColumnsTruncated     bool                  `json:"columns_truncated"`
	ConstraintsTruncated bool                  `json:"constraints_truncated"`
	IndexesTruncated     bool                  `json:"indexes_truncated"`
}

type structureText struct {
	Text      string `json:"text"`
	Truncated bool   `json:"truncated"`
}

type structureColumn struct {
	Name       string         `json:"name"`
	DataType   string         `json:"data_type"`
	Nullable   bool           `json:"nullable"`
	Default    *structureText `json:"default,omitempty"`
	PrimaryKey int            `json:"primary_key"`
	Identity   bool           `json:"identity"`
	Generated  bool           `json:"generated"`
}

type structureConstraint struct {
	Name       string        `json:"name"`
	Kind       string        `json:"kind"`
	Definition structureText `json:"definition"`
}

type structureIndexPart struct {
	Name      string         `json:"name"`
	Kind      string         `json:"kind"`
	Method    string         `json:"method"`
	Position  int            `json:"position"`
	KeyPart   structureText  `json:"key_part"`
	Details   string         `json:"details"`
	Predicate *structureText `json:"predicate,omitempty"`
}

const postgresStructureColumns = `SELECT a.attname, pg_catalog.format_type(a.atttypid,a.atttypmod), NOT a.attnotnull,
    pg_catalog.left(pg_catalog.pg_get_expr(d.adbin,d.adrelid),4097),
    COALESCE(CASE WHEN pg_catalog.array_position(i.indkey::smallint[],a.attnum)-pg_catalog.array_lower(i.indkey::smallint[],1)<i.indnkeyatts
       THEN pg_catalog.array_position(i.indkey::smallint[],a.attnum)-pg_catalog.array_lower(i.indkey::smallint[],1)+1 END,0),
    a.attidentity<>'', a.attgenerated<>''
  FROM pg_catalog.pg_attribute a
  JOIN pg_catalog.pg_class c ON a.attrelid=c.oid
  JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
  LEFT JOIN pg_catalog.pg_attrdef d ON (d.adrelid,d.adnum)=(a.attrelid,a.attnum)
  LEFT JOIN pg_catalog.pg_index i ON i.indrelid=c.oid AND i.indisprimary
  WHERE n.nspname=$1 AND c.relname=$2 AND a.attnum>0 AND NOT a.attisdropped
  ORDER BY a.attnum` + structureLimitSQL

const postgresStructureIndexes = `SELECT "Index", "Type", "Method", "Position", pg_catalog.left("Key part",4097), "Details",
    pg_catalog.left(pg_catalog.pg_get_expr(i.indpred,i.indrelid,true),4097)
  FROM (` + postgresIndexParts + structureLimitSQL + `) AS parts
  JOIN pg_catalog.pg_namespace n ON n.nspname=$1
  JOIN pg_catalog.pg_class idx ON idx.relnamespace=n.oid AND idx.relname=parts."Index"
  JOIN pg_catalog.pg_index i ON i.indexrelid=idx.oid
  ORDER BY ("Type"='Primary') DESC, "Index" COLLATE pg_catalog."C", "Position"`

func readRelationStructure(ctx context.Context, db *sql.DB, item object) (*relationStructure, error) {
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true, Isolation: sql.LevelRepeatableRead})
	if err != nil {
		return nil, err
	}
	defer tx.Rollback()
	if _, err := tx.ExecContext(ctx, "SET LOCAL search_path TO pg_catalog"); err != nil {
		return nil, err
	}
	if err := requireVisibleCatalogObject(ctx, tx, "postgres", item); err != nil {
		return nil, err
	}
	result := &relationStructure{Relation: item, Constraints: []structureConstraint{}, Indexes: []structureIndexPart{}}
	result.Columns, result.ColumnsTruncated, err = structureRows(ctx, tx, postgresStructureColumns, item, func(rows *sql.Rows) (structureColumn, error) {
		var field structureColumn
		var expression sql.NullString
		err := rows.Scan(&field.Name, &field.DataType, &field.Nullable, &expression, &field.PrimaryKey, &field.Identity, &field.Generated)
		if err == nil {
			err = checkStructureIdentifiers(field.Name, field.DataType)
		}
		if expression.Valid {
			value := clipStructureText(expression.String, structureTextBytes)
			field.Default = &value
		}
		return field, err
	})
	if err != nil {
		return nil, err
	}
	if item.Kind == "table" || item.Kind == "foreign table" {
		result.Constraints, result.ConstraintsTruncated, err = structureRows(ctx, tx, postgresConstraints+structureLimitSQL, item, func(rows *sql.Rows) (structureConstraint, error) {
			var constraint structureConstraint
			var definition string
			err := rows.Scan(&constraint.Name, &constraint.Kind, &definition)
			if err == nil {
				err = checkStructureIdentifiers(constraint.Name)
			}
			constraint.Definition = clipStructureText(definition, structureTextBytes)
			return constraint, err
		})
		if err != nil {
			return nil, err
		}
	}
	if item.Kind == "table" || item.Kind == "materialized view" {
		result.Indexes, result.IndexesTruncated, err = structureRows(ctx, tx, postgresStructureIndexes, item, func(rows *sql.Rows) (structureIndexPart, error) {
			var index structureIndexPart
			var part string
			var predicate sql.NullString
			err := rows.Scan(&index.Name, &index.Kind, &index.Method, &index.Position, &part, &index.Details, &predicate)
			if err == nil {
				err = checkStructureIdentifiers(index.Name, index.Method)
			}
			index.KeyPart = clipStructureText(part, structureTextBytes)
			if predicate.Valid {
				value := clipStructureText(predicate.String, structureTextBytes)
				index.Predicate = &value
			}
			return index, err
		})
		if err != nil {
			return nil, err
		}
	}
	if item.Kind == "view" || item.Kind == "materialized view" {
		var body string
		err := tx.QueryRowContext(ctx, `SELECT pg_catalog.left(pg_catalog.pg_get_viewdef(c.oid,true),16385)
			FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
			WHERE n.nspname=$1 AND c.relname=$2 AND c.relkind IN ('v','m')`, item.Schema, item.Name).Scan(&body)
		if err != nil {
			return nil, err
		}
		if body == "" {
			return nil, errors.New("PostgreSQL did not return the view definition.")
		}
		definition := clipStructureText(body, structureViewBytes)
		result.Definition = &definition
	}
	return result, nil
}

func checkStructureIdentifiers(names ...string) error {
	for _, name := range names {
		if name == "" || !utf8.ValidString(name) {
			return errors.New("The database returned invalid relation structure metadata.")
		}
	}
	return nil
}

func structureRows[T any](ctx context.Context, tx *sql.Tx, statement string, item object, scan func(*sql.Rows) (T, error)) ([]T, bool, error) {
	rows, err := tx.QueryContext(ctx, statement, item.Schema, item.Name)
	if err != nil {
		return nil, false, err
	}
	defer rows.Close()
	result := make([]T, 0)
	remaining := structureSectionBytes
	for rows.Next() {
		if len(result) == structureRowLimit {
			return result, true, nil
		}
		entry, err := scan(rows)
		if err != nil {
			return nil, false, err
		}
		encoded, err := json.Marshal(entry)
		if err != nil {
			return nil, false, err
		}
		remaining -= len(encoded) + 1
		if remaining < 0 {
			return result, true, nil
		}
		result = append(result, entry)
	}
	return result, false, rows.Err()
}

func clipStructureText(text string, limit int) structureText {
	if !utf8.ValidString(text) {
		clean := clipStructureText(strings.ToValidUTF8(text, "�"), limit)
		clean.Truncated = true
		return clean
	}
	if len(text) <= limit {
		return structureText{Text: text}
	}
	for !utf8.RuneStart(text[limit]) {
		limit--
	}
	return structureText{Text: text[:limit], Truncated: true}
}
