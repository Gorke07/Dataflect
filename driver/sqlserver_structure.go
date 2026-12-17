package main

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
)

var errSQLServerStructureMetadata = errors.New("The SQL Server relation structure could not be verified.")

const sqlServerStructureUnreadableColumns = `EXISTS (
	SELECT 1 FROM sys.columns AS c WHERE c.object_id=o.object_id
	  AND (c.is_hidden=1 OR CASE WHEN ` + sqlServerSelectPermission + ` THEN 0 ELSE 1 END=1))`

const sqlServerStructureColumns = `SELECT TOP (201) o.object_id,c.name,t.name,ts.name,CAST(CASE WHEN c.user_type_id<>c.system_type_id THEN 1 ELSE 0 END AS bit),
	c.max_length,c.precision,c.scale,c.is_nullable,c.is_identity,
	CAST(CASE WHEN c.is_computed=1 OR c.generated_always_type<>0 THEN 1 ELSE 0 END AS bit),
	COALESCE(ic.key_ordinal,0),
	CAST(CASE WHEN c.default_object_id<>0 OR c.is_computed=1 THEN 1 ELSE 0 END AS bit),
	LEFT(CASE WHEN c.is_computed=1 THEN
		CASE WHEN NOT ` + sqlServerStructureUnreadableColumns + ` THEN cc.definition END
		ELSE COALESCE(dc.definition,OBJECT_DEFINITION(NULLIF(c.default_object_id,0)))
	END,4097),
	CAST(CASE WHEN c.is_hidden=0 AND ` + sqlServerSelectPermission + ` THEN 1 ELSE 0 END AS bit)`

const sqlServerStructureColumnJoins = ` JOIN sys.columns AS c ON c.object_id=o.object_id
	LEFT JOIN sys.computed_columns AS cc ON cc.object_id=c.object_id AND cc.column_id=c.column_id
	LEFT JOIN sys.default_constraints AS dc ON dc.object_id=c.default_object_id AND dc.parent_object_id=o.object_id
	LEFT JOIN sys.types AS t ON t.user_type_id=c.user_type_id
	LEFT JOIN sys.schemas AS ts ON ts.schema_id=t.schema_id
	LEFT JOIN sys.indexes AS ix ON ix.object_id=o.object_id AND ix.is_primary_key=1
	LEFT JOIN sys.index_columns AS ic ON ic.object_id=ix.object_id AND ic.index_id=ix.index_id
		AND ic.column_id=c.column_id AND ic.key_ordinal>0`

const sqlServerStructureOnID = sqlServerUserRelations + sqlServerExactObject + ` AND o.object_id=@object_id` + sqlServerReadableRelation

func sqlServerStructure(ctx context.Context, db queryer, item object) (*relationStructure, error) {
	if !validSQLServerIdentifier(item.Schema) || !validSQLServerIdentifier(item.Name) || item.Kind != "table" && item.Kind != "view" {
		return nil, errSQLServerObjectUnavailable
	}
	kind := "U"
	if item.Kind == "view" {
		kind = "V"
	}
	args := []any{sql.Named("schema", item.Schema), sql.Named("name", item.Name), sql.Named("kind", kind)}
	columns, objectID, err := readSQLServerStructureColumns(ctx, db, args)
	if err != nil {
		return nil, err
	}
	result := &relationStructure{
		Relation: item, Columns: columns.rows, ColumnsTruncated: columns.truncated,
		Constraints: []structureConstraint{}, Indexes: []structureIndexPart{},
	}
	args = append(args, sql.Named("object_id", objectID))
	if item.Kind == "view" {
		// SQL Server returns NULL without sufficient definition visibility or for
		// an encrypted definition. Select access alone grants neither.
		query := `SELECT LEFT(OBJECT_DEFINITION(o.object_id),16385)` + sqlServerRelationJoin + sqlServerStructureOnID
		rows, err := db.QueryContext(ctx, query, args...)
		if err != nil {
			return nil, err
		}
		defer rows.Close()
		if !rows.Next() {
			if err := rows.Err(); err != nil {
				return nil, err
			}
			return nil, errSQLServerObjectUnavailable
		}
		var definition sql.NullString
		if err := rows.Scan(&definition); err != nil {
			return nil, err
		}
		if definition.Valid && definition.String != "" {
			value := sqlServerStructureText(definition.String, structureViewBytes)
			result.Definition = &value
		}
		return result, rows.Err()
	}
	// Index predicates and constraint expressions can mention columns the
	// login cannot read, even when the catalog exposes the enclosing object.
	if columns.truncated {
		result.IndexesTruncated, result.ConstraintsTruncated = true, true
		return result, nil
	}
	indexes, err := readSQLServerStructureIndexes(ctx, db, args)
	if err != nil {
		return nil, err
	}
	constraints, err := readSQLServerStructureConstraints(ctx, db, args)
	if err != nil {
		return nil, err
	}
	result.Indexes, result.IndexesTruncated = indexes.rows, indexes.truncated
	result.Constraints, result.ConstraintsTruncated = constraints.rows, constraints.truncated
	return result, nil
}

type sqlServerStructureSection[T any] struct {
	rows      []T
	size      int
	truncated bool
}

func (s *sqlServerStructureSection[T]) append(value T) bool {
	// The section budget is based on actual JSON bytes, including escaping.
	encoded, err := json.Marshal(value)
	if err != nil || len(s.rows) == structureRowLimit || s.size+len(encoded)+1 > structureSectionBytes {
		s.truncated = true
		return false
	}
	s.size += len(encoded) + 1
	s.rows = append(s.rows, value)
	return true
}

func readSQLServerStructureColumns(ctx context.Context, db queryer, args []any) (sqlServerStructureSection[structureColumn], int, error) {
	statement := sqlServerStructureColumns + sqlServerRelationJoin + sqlServerStructureColumnJoins +
		sqlServerUserRelations + sqlServerExactObject + sqlServerReadableRelation + ` ORDER BY c.column_id`
	section := sqlServerStructureSection[structureColumn]{rows: []structureColumn{}}
	rows, err := db.QueryContext(ctx, statement, args...)
	if err != nil {
		return section, 0, err
	}
	defer rows.Close()
	var objectID int
	for rows.Next() {
		var field structureColumn
		var id, length, precision, scale int
		var alias, hasExpression, visible bool
		var typeName, typeSchema, expression sql.NullString
		if err := rows.Scan(&id, &field.Name, &typeName, &typeSchema, &alias, &length, &precision, &scale, &field.Nullable, &field.Identity,
			&field.Generated, &field.PrimaryKey, &hasExpression, &expression, &visible); err != nil {
			return section, 0, err
		}
		if id <= 0 || objectID != 0 && objectID != id {
			return section, 0, errSQLServerStructureMetadata
		}
		objectID = id
		if !visible || !validSQLServerIdentifier(field.Name) || !typeName.Valid {
			section.truncated = true
			continue
		}
		field.DataType = sqlServerStructureType(typeName.String, typeSchema.String, alias, length, precision, scale)
		if field.DataType == "" {
			section.truncated = true
			continue
		}
		if expression.Valid && expression.String != "" {
			value := sqlServerStructureText(expression.String, structureTextBytes)
			field.Default = &value
		} else if hasExpression {
			section.truncated = true
		}
		if !section.append(field) {
			break
		}
	}
	if err := rows.Err(); err != nil {
		return section, 0, err
	}
	if len(section.rows) == 0 {
		return section, 0, errSQLServerObjectUnavailable
	}
	return section, objectID, nil
}

func sqlServerStructureType(name, schema string, alias bool, length, precision, scale int) string {
	if !validSQLServerIdentifier(name) {
		return ""
	}
	if alias {
		// sysname is SQL Server's built-in Unicode identifier type.
		if schema == "sys" && name == "sysname" {
			return name
		}
		qualified := sqlServerIdentifier(schema) + "." + sqlServerIdentifier(name)
		if !validSQLServerIdentifier(schema) || len(qualified) > 512 {
			return ""
		}
		return qualified
	}
	switch name {
	case "binary", "varbinary", "char", "varchar", "nchar", "nvarchar":
		if length == -1 && (name == "varbinary" || name == "varchar" || name == "nvarchar") {
			return name + "(max)"
		}
		if name == "nchar" || name == "nvarchar" {
			if length%2 != 0 {
				return ""
			}
			length /= 2
		}
		if length < 1 || length > 8000 {
			return ""
		}
		return fmt.Sprintf("%s(%d)", name, length)
	case "decimal", "numeric":
		if precision < 1 || precision > 38 || scale < 0 || scale > precision {
			return ""
		}
		return fmt.Sprintf("%s(%d,%d)", name, precision, scale)
	case "datetime2", "datetimeoffset", "time":
		if scale < 0 || scale > 7 {
			return ""
		}
		return fmt.Sprintf("%s(%d)", name, scale)
	case "float":
		if precision < 1 || precision > 53 {
			return ""
		}
		return fmt.Sprintf("%s(%d)", name, precision)
	default:
		return name
	}
}

func sqlServerStructureText(text string, limit int) structureText {
	clean := strings.ReplaceAll(text, "\x00", "�")
	value := clipStructureText(clean, limit)
	value.Truncated = value.Truncated || clean != text
	return value
}

const sqlServerStructureAllReadable = ` AND NOT ` + sqlServerStructureUnreadableColumns

const sqlServerStructureIndexQuery = `SELECT TOP (201) ix.index_id,ix.name,ix.type,ix.is_primary_key,ix.is_unique,
	ix.is_disabled,ix.has_filter,LEFT(ix.filter_definition,4097),
	c.name,ic.is_descending_key,ic.is_included_column` + sqlServerRelationJoin + `
	JOIN sys.indexes AS ix ON ix.object_id=o.object_id AND ix.index_id>0 AND ix.is_hypothetical=0
	LEFT JOIN sys.index_columns AS ic ON ic.object_id=ix.object_id AND ic.index_id=ix.index_id
		AND ic.column_id>0 AND (ic.key_ordinal>0 OR ic.is_included_column=1)
	LEFT JOIN sys.columns AS c ON c.object_id=ic.object_id AND c.column_id=ic.column_id` +
	sqlServerStructureOnID + sqlServerStructureAllReadable + `
	ORDER BY ix.is_primary_key DESC,ix.index_id,ic.is_included_column,ic.key_ordinal,ic.index_column_id`

func readSQLServerStructureIndexes(ctx context.Context, db queryer, args []any) (sqlServerStructureSection[structureIndexPart], error) {
	section := sqlServerStructureSection[structureIndexPart]{rows: []structureIndexPart{}}
	rows, err := db.QueryContext(ctx, sqlServerStructureIndexQuery, args...)
	if err != nil {
		return section, err
	}
	defer rows.Close()
	var count, lastID, position int
	for rows.Next() {
		count++
		if count > structureRowLimit {
			section.truncated = true
			break
		}
		var id, indexType int
		var primary, unique, disabled, filtered bool
		var column, predicate sql.NullString
		var descending, included sql.NullBool
		var index structureIndexPart
		if err := rows.Scan(&id, &index.Name, &indexType, &primary, &unique, &disabled, &filtered, &predicate, &column, &descending, &included); err != nil {
			return section, err
		}
		if id != lastID {
			lastID, position = id, 0
		}
		if id < 1 || !validSQLServerIdentifier(index.Name) {
			return section, errSQLServerStructureMetadata
		}
		switch indexType {
		case 1:
			index.Method = "clustered"
		case 2:
			index.Method = "nonclustered"
		default:
			section.truncated = true
			continue
		}
		if filtered && (!predicate.Valid || predicate.String == "") {
			section.truncated = true
			continue
		}
		if !column.Valid || !validSQLServerIdentifier(column.String) || !descending.Valid || !included.Valid {
			return section, errSQLServerStructureMetadata
		}
		index.Kind = "Index"
		if primary {
			index.Kind = "Primary"
		} else if unique {
			index.Kind = "Unique"
		}
		index.KeyPart = sqlServerStructureText(sqlServerIdentifier(column.String), structureTextBytes)
		var details []string
		switch {
		case included.Bool:
			details = append(details, "Included")
		case descending.Bool:
			details = append(details, "Descending")
		default:
			details = append(details, "Ascending")
		}
		if disabled {
			details = append(details, "Disabled")
		}
		if filtered {
			details = append(details, "Partial")
			value := sqlServerStructureText(predicate.String, structureTextBytes)
			index.Predicate = &value
		}
		index.Details = strings.Join(details, ", ")
		position++
		index.Position = position
		if !section.append(index) {
			break
		}
	}
	return section, rows.Err()
}

// The *_referential_action_desc catalog columns carry the fixed catalog
// collation (Latin1_General_CI_AS_KS_WS), while object names and Unicode literals
// carry the database collation. Concatenating both leaves the definition
// without a collation and SQL Server rejects LEFT() on it (error 4191) on any
// database whose default collation differs, including the server default
// SQL_Latin1_General_CP1_CI_AS. The numeric action codes avoid that mix; an
// unknown code yields NULL and the definition is reported as withheld.
const sqlServerStructureDeleteAction = `CASE fk.delete_referential_action WHEN 0 THEN N'NO ACTION' WHEN 1 THEN N'CASCADE'
	WHEN 2 THEN N'SET NULL' WHEN 3 THEN N'SET DEFAULT' END`

const sqlServerStructureUpdateAction = `CASE fk.update_referential_action WHEN 0 THEN N'NO ACTION' WHEN 1 THEN N'CASCADE'
	WHEN 2 THEN N'SET NULL' WHEN 3 THEN N'SET DEFAULT' END`

// SQL Server exposes metadata about all constraints on a selectable table.
// A foreign-key definition additionally requires read access to every column
// it names on the referenced table, independently of that metadata visibility.
const sqlServerStructureConstraintQuery = `SELECT TOP (201) q.name,q.kind,LEFT(q.definition,4097)` + sqlServerRelationJoin + `
	CROSS APPLY (
		SELECT kc.name,CASE WHEN kc.type='PK' THEN 'Primary key' ELSE 'Unique' END AS kind,
			(CASE WHEN kc.type='PK' THEN N'PRIMARY KEY (' ELSE N'UNIQUE (' END + key_parts.names + N')') AS definition
		FROM sys.key_constraints AS kc
		JOIN sys.indexes AS ix ON ix.object_id=kc.parent_object_id AND ix.index_id=kc.unique_index_id
		CROSS APPLY (
			SELECT STRING_AGG(CONVERT(nvarchar(max),QUOTENAME(c.name)),N', ') WITHIN GROUP (ORDER BY ic.key_ordinal) AS names
			FROM sys.index_columns AS ic JOIN sys.columns AS c ON c.object_id=ic.object_id AND c.column_id=ic.column_id
			WHERE ic.object_id=ix.object_id AND ic.index_id=ix.index_id AND ic.key_ordinal>0
		) AS key_parts
		WHERE kc.parent_object_id=o.object_id AND kc.type IN ('PK','UQ')
		UNION ALL
		SELECT fk.name,'Foreign key',
			CASE WHEN parts.total>0 AND parts.total=parts.visible AND target.type='U' AND target.is_ms_shipped=0 THEN
				N'FOREIGN KEY (' + parts.local_names + N') REFERENCES ' + QUOTENAME(ns.name) + N'.' + QUOTENAME(target.name) +
				N' (' + parts.target_names + N') ON DELETE ' + ` + sqlServerStructureDeleteAction + ` +
				N' ON UPDATE ' + ` + sqlServerStructureUpdateAction + `
			END
		FROM sys.foreign_keys AS fk
		LEFT JOIN sys.objects AS target ON target.object_id=fk.referenced_object_id
		LEFT JOIN sys.schemas AS ns ON ns.schema_id=target.schema_id
		CROSS APPLY (
			SELECT COUNT(*) AS total,
				SUM(CASE WHEN rc.is_hidden=0 AND
					HAS_PERMS_BY_NAME(QUOTENAME(rns.name)+N'.'+QUOTENAME(ro.name),'OBJECT','SELECT',QUOTENAME(rc.name),'COLUMN')=1
					THEN 1 ELSE 0 END) AS visible,
				STRING_AGG(CONVERT(nvarchar(max),QUOTENAME(lc.name)),N', ') WITHIN GROUP (ORDER BY fc.constraint_column_id) AS local_names,
				STRING_AGG(CONVERT(nvarchar(max),QUOTENAME(rc.name)),N', ') WITHIN GROUP (ORDER BY fc.constraint_column_id) AS target_names
			FROM sys.foreign_key_columns AS fc
			JOIN sys.columns AS lc ON lc.object_id=fc.parent_object_id AND lc.column_id=fc.parent_column_id
			LEFT JOIN sys.columns AS rc ON rc.object_id=fc.referenced_object_id AND rc.column_id=fc.referenced_column_id
			LEFT JOIN sys.objects AS ro ON ro.object_id=fc.referenced_object_id
			LEFT JOIN sys.schemas AS rns ON rns.schema_id=ro.schema_id
			WHERE fc.constraint_object_id=fk.object_id
		) AS parts
		WHERE fk.parent_object_id=o.object_id
		UNION ALL
		SELECT ck.name,'Check',CONVERT(nvarchar(max),N'CHECK ') + ck.definition
		FROM sys.check_constraints AS ck WHERE ck.parent_object_id=o.object_id
	) AS q` + sqlServerStructureOnID + sqlServerStructureAllReadable +
	` ORDER BY CONVERT(varbinary(256),q.name)`

func readSQLServerStructureConstraints(ctx context.Context, db queryer, args []any) (sqlServerStructureSection[structureConstraint], error) {
	section := sqlServerStructureSection[structureConstraint]{rows: []structureConstraint{}}
	rows, err := db.QueryContext(ctx, sqlServerStructureConstraintQuery, args...)
	if err != nil {
		return section, err
	}
	defer rows.Close()
	var count int
	for rows.Next() {
		count++
		if count > structureRowLimit {
			section.truncated = true
			break
		}
		var constraint structureConstraint
		var definition sql.NullString
		if err := rows.Scan(&constraint.Name, &constraint.Kind, &definition); err != nil {
			return section, err
		}
		if !validSQLServerIdentifier(constraint.Name) || !definition.Valid || definition.String == "" {
			section.truncated = true
			continue
		}
		constraint.Definition = sqlServerStructureText(definition.String, structureTextBytes)
		if !section.append(constraint) {
			break
		}
	}
	return section, rows.Err()
}
