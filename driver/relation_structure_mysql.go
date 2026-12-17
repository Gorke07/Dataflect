package main

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"strings"
)

const mysqlStructureColumnScope = `c.TABLE_SCHEMA=DATABASE()
  AND CAST(c.TABLE_SCHEMA AS BINARY)=CAST(? AS BINARY) AND CAST(c.TABLE_NAME AS BINARY)=CAST(? AS BINARY)`

const mysqlStructureColumns = `SELECT c.COLUMN_NAME, LEFT(c.COLUMN_TYPE,4097), c.IS_NULLABLE='YES',
    LEFT(COALESCE(NULLIF(c.GENERATION_EXPRESSION,''),c.COLUMN_DEFAULT),4097),
    COALESCE(k.SEQ_IN_INDEX,0), COALESCE(LOCATE('auto_increment',c.EXTRA)>0,FALSE),
    COALESCE(c.GENERATION_EXPRESSION<>'',FALSE)
  FROM INFORMATION_SCHEMA.COLUMNS AS c
  LEFT JOIN INFORMATION_SCHEMA.STATISTICS AS k ON k.TABLE_SCHEMA=c.TABLE_SCHEMA AND k.TABLE_NAME=c.TABLE_NAME
    AND CAST(k.TABLE_SCHEMA AS BINARY)=CAST(c.TABLE_SCHEMA AS BINARY) AND CAST(k.TABLE_NAME AS BINARY)=CAST(c.TABLE_NAME AS BINARY)
    AND CAST(k.COLUMN_NAME AS BINARY)=CAST(c.COLUMN_NAME AS BINARY) AND k.INDEX_NAME='PRIMARY'
  WHERE ` + mysqlStructureColumnScope + ` ORDER BY c.ORDINAL_POSITION` + structureLimitSQL

func readMySQLRelationStructure(ctx context.Context, db *sql.DB, item object) (*relationStructure, error) {
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true, Isolation: sql.LevelRepeatableRead})
	if err != nil {
		return nil, err
	}
	defer tx.Rollback()
	if err := requireVisibleCatalogObject(ctx, tx, "mysql", item); err != nil {
		return nil, err
	}
	// Resolve the full projection without reading values. The server retains
	// the selected relation's metadata lock through the read-only transaction.
	rows, err := tx.QueryContext(ctx, "SELECT * FROM "+qualified("mysql", item)+" LIMIT 0")
	if err != nil {
		return nil, err
	}
	if err := rows.Close(); err != nil {
		return nil, err
	}
	if err := requireVisibleCatalogObject(ctx, tx, "mysql", item); err != nil {
		return nil, err
	}
	result := &relationStructure{Relation: item, Constraints: []structureConstraint{}, Indexes: []structureIndexPart{}}
	typesClipped := false
	result.Columns, result.ColumnsTruncated, err = structureRows(ctx, tx, mysqlStructureColumns, item, func(rows *sql.Rows) (structureColumn, error) {
		var column structureColumn
		var expression sql.NullString
		var dataType string
		err := rows.Scan(&column.Name, &dataType, &column.Nullable, &expression, &column.PrimaryKey, &column.Identity, &column.Generated)
		if err == nil {
			err = checkStructureIdentifiers(column.Name, dataType)
		}
		typeText := clipStructureText(dataType, structureTextBytes)
		column.DataType = typeText.Text
		typesClipped = typesClipped || typeText.Truncated
		if expression.Valid {
			value := clipStructureText(expression.String, structureTextBytes)
			column.Default = &value
		}
		return column, err
	})
	if err != nil {
		return nil, err
	}
	result.ColumnsTruncated = result.ColumnsTruncated || typesClipped
	if err := verifyMySQLStructureColumns(ctx, tx, item, result.Columns); err != nil {
		return nil, err
	}
	if item.Kind == "view" {
		var body sql.NullString
		err := tx.QueryRowContext(ctx, `SELECT LEFT(VIEW_DEFINITION,16385) FROM INFORMATION_SCHEMA.VIEWS
		  WHERE CAST(TABLE_SCHEMA AS BINARY)=CAST(? AS BINARY) AND CAST(TABLE_NAME AS BINARY)=CAST(? AS BINARY)`, item.Schema, item.Name).Scan(&body)
		if err != nil && !errors.Is(err, sql.ErrNoRows) {
			return nil, err
		}
		if body.Valid && body.String != "" {
			definition := clipStructureText(body.String, structureViewBytes)
			result.Definition = &definition
		}
		return result, nil
	}

	constraints, constraintsLimited, err := mysqlStructureConstraints(ctx, tx, item)
	if err != nil {
		return nil, err
	}
	result.ConstraintsTruncated = constraintsLimited
	remaining := structureSectionBytes
	for _, constraint := range constraints {
		if len(result.Constraints) == structureRowLimit {
			result.ConstraintsTruncated = true
			break
		}
		if err := checkStructureIdentifiers(constraint.name); err != nil {
			return nil, err
		}
		definition := clipStructureText(constraint.definition, structureTextBytes)
		if definition.Text == "" || constraint.kind == "Foreign key" && strings.HasPrefix(definition.Text, "Reported") {
			definition.Truncated = true
		}
		entry := structureConstraint{Name: constraint.name, Kind: constraint.kind, Definition: definition}
		encoded, err := json.Marshal(entry)
		if err != nil {
			return nil, err
		}
		remaining -= len(encoded) + 1
		if remaining < 0 {
			result.ConstraintsTruncated = true
			break
		}
		result.Constraints = append(result.Constraints, entry)
	}
	fields, err := mysqlCatalogFields(ctx, tx)
	if err != nil {
		return nil, err
	}
	statement := "SELECT `Index`,`Type`,`Method`,`Position`,LEFT(`Key part`,4097),`Details` FROM (" + mysqlIndexPartsWithFallback(fields, "NULL") + structureLimitSQL +
		") AS parts ORDER BY (`Type`='Primary') DESC, CAST(`Index` AS BINARY), `Position`"
	result.Indexes, result.IndexesTruncated, err = structureRows(ctx, tx, statement, item, func(rows *sql.Rows) (structureIndexPart, error) {
		var index structureIndexPart
		var part sql.NullString
		err := rows.Scan(&index.Name, &index.Kind, &index.Method, &index.Position, &part, &index.Details)
		if err == nil {
			err = checkStructureIdentifiers(index.Name, index.Method)
		}
		if part.Valid {
			index.KeyPart = clipStructureText(part.String, structureTextBytes)
		} else {
			index.KeyPart = structureText{Text: "Unavailable", Truncated: true}
		}
		return index, err
	})
	if err != nil {
		return nil, err
	}
	return result, nil
}

func verifyMySQLStructureColumns(ctx context.Context, tx *sql.Tx, item object, columns []structureColumn) error {
	if len(columns) == 0 {
		return errors.New("The MySQL connection did not return column metadata for the selected object.")
	}
	databaseGrant, tableGrants, err := mysqlCatalogSelectGrants(ctx, tx, []string{item.Name})
	if err != nil || databaseGrant || tableGrants[item.Name] {
		return err
	}
	names, err := mysqlCompareColumnNames(ctx, tx, item)
	if err != nil {
		return err
	}
	var visibleCount int
	if err := tx.QueryRowContext(ctx, "SELECT COUNT(*) FROM INFORMATION_SCHEMA.COLUMNS AS c WHERE "+mysqlStructureColumnScope, item.Schema, item.Name).Scan(&visibleCount); err != nil {
		return err
	}
	if visibleCount == 0 || visibleCount != len(names) || len(columns) > visibleCount {
		return errors.New("The MySQL connection does not expose all columns of the selected object.")
	}
	for i, column := range columns {
		if column.Name != names[i] {
			return errors.New("The MySQL connection did not return the complete column metadata in relation order.")
		}
	}
	return nil
}
