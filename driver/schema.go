package main

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"slices"
	"strings"
)

// Retain the indexed catalog equality and exclude names that only compare
// equal under the metadata collation. Servers with case-insensitive names
// fold both sides because DATABASE() need not preserve the catalog spelling.
const mysqlCurrentSchema = `TABLE_SCHEMA=DATABASE() AND CASE @@lower_case_table_names
	WHEN 0 THEN CAST(TABLE_SCHEMA AS BINARY)=CAST(DATABASE() AS BINARY)
	ELSE CAST(LOWER(CONVERT(TABLE_SCHEMA USING utf8mb4)) AS BINARY)=CAST(LOWER(CONVERT(DATABASE() USING utf8mb4)) AS BINARY) END`

func listObjects(ctx context.Context, db queryer, engine string) ([]object, bool, error) {
	return readObjects(ctx, db, objectListSource(engine)+" ORDER BY object_schema, object_name", objectLimit)
}

func objectListSource(engine string) string {
	switch engine {
	case "postgres":
		return `SELECT n.nspname AS object_schema, c.relname AS object_name,
			CASE c.relkind WHEN 'v' THEN 'view' WHEN 'm' THEN 'materialized view' WHEN 'f' THEN 'foreign table' ELSE 'table' END AS object_kind
			FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
			WHERE ` + postgresVisible
	case "mysql":
		return `SELECT TABLE_SCHEMA AS object_schema, TABLE_NAME AS object_name, IF(TABLE_TYPE='VIEW','view','table') AS object_kind
			FROM INFORMATION_SCHEMA.TABLES WHERE ` + mysqlCurrentSchema
	default:
		return `SELECT '' AS object_schema, name AS object_name, type AS object_kind FROM main.sqlite_schema
			WHERE type IN ('table','view') AND name NOT GLOB 'sqlite_*'`
	}
}

func readObjects(ctx context.Context, db queryer, statement string, limit int, args ...any) ([]object, bool, error) {
	rows, err := db.QueryContext(ctx, fmt.Sprintf("%s LIMIT %d", statement, limit+1), args...)
	if err != nil {
		return nil, false, err
	}
	defer rows.Close()
	objects := make([]object, 0)
	for rows.Next() {
		if len(objects) == limit {
			return objects, true, nil
		}
		var item object
		if err := rows.Scan(&item.Schema, &item.Name, &item.Kind); err != nil {
			return nil, false, err
		}
		objects = append(objects, item)
	}
	return objects, false, rows.Err()
}

func requireVisibleCatalogObject(ctx context.Context, db queryer, engine string, item object) error {
	if item.Name == "" || strings.IndexByte(item.Name, 0) >= 0 || strings.IndexByte(item.Schema, 0) >= 0 {
		return errors.New("Choose an object from the catalog.")
	}
	binds := dataBindings{engine: engine}
	statement := "SELECT object_schema, object_name, object_kind FROM (" + objectListSource(engine) + ") AS candidate WHERE " +
		objectSortKey(engine, "object_schema") + " = " + objectSortKey(engine, binds.add(item.Schema)) + " AND " +
		objectSortKey(engine, "object_name") + " = " + objectSortKey(engine, binds.add(item.Name))
	objects, more, err := readObjects(ctx, db, statement, 1, binds.args...)
	if err != nil {
		return err
	}
	if len(objects) != 1 || more || objects[0] != item {
		return errors.New("The selected object is no longer visible with the same catalog identity.")
	}
	return nil
}

type column struct {
	Name           string
	Type           string
	Nullable       string
	Default        sql.NullString
	Primary        int
	Generated      bool
	Identity       bool
	ComparisonType string
	invisible      bool
}

func listColumns(ctx context.Context, db queryer, engine string, item object) ([]column, error) {
	query := `SELECT name, type, CASE WHEN [notnull] OR pk>0 THEN 'No' ELSE 'Yes' END, dflt_value, pk, hidden<>0 FROM pragma_table_xinfo(?) ORDER BY cid`
	args := []any{item.Name}
	switch engine {
	case "postgres":
		query = `SELECT a.attname, pg_catalog.format_type(a.atttypid,a.atttypmod),
			CASE WHEN a.attnotnull THEN 'No' ELSE 'Yes' END, pg_get_expr(d.adbin,d.adrelid),
			COALESCE(CASE WHEN array_position(i.indkey::smallint[],a.attnum)-array_lower(i.indkey::smallint[],1)<i.indnkeyatts
			  THEN array_position(i.indkey::smallint[],a.attnum)-array_lower(i.indkey::smallint[],1)+1 END,0), a.attgenerated<>'' OR a.attidentity='a',
			a.attidentity<>'' OR pg_catalog.pg_get_serial_sequence(pg_catalog.format('%I.%I',n.nspname,t.relname),a.attname) IS NOT NULL,
			pg_catalog.format_type(a.atttypid,-1)
			FROM pg_catalog.pg_attribute a
			JOIN pg_catalog.pg_class t ON a.attrelid=t.oid
			JOIN pg_catalog.pg_namespace n ON t.relnamespace=n.oid
			LEFT JOIN pg_catalog.pg_attrdef d ON (d.adrelid,d.adnum)=(a.attrelid,a.attnum)
			LEFT JOIN pg_catalog.pg_index i ON i.indrelid=t.oid AND i.indisprimary
			WHERE n.nspname=$1 AND t.relname=$2 AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum`
		args = []any{item.Schema, item.Name}
	case "mysql":
		query = `SELECT c.COLUMN_NAME,c.COLUMN_TYPE,c.IS_NULLABLE,c.COLUMN_DEFAULT,COALESCE(k.ORDINAL_POSITION,0),
			COALESCE(c.GENERATION_EXPRESSION<>'', FALSE), COALESCE(c.EXTRA, '') FROM INFORMATION_SCHEMA.COLUMNS c
			LEFT JOIN INFORMATION_SCHEMA.KEY_COLUMN_USAGE k ON k.TABLE_SCHEMA=c.TABLE_SCHEMA AND k.TABLE_NAME=c.TABLE_NAME
			  AND CAST(k.TABLE_SCHEMA AS BINARY)=CAST(c.TABLE_SCHEMA AS BINARY) AND CAST(k.TABLE_NAME AS BINARY)=CAST(c.TABLE_NAME AS BINARY)
			  AND CAST(k.COLUMN_NAME AS BINARY)=CAST(c.COLUMN_NAME AS BINARY) AND k.CONSTRAINT_NAME='PRIMARY'
			WHERE c.TABLE_SCHEMA=? AND c.TABLE_NAME=?
			  AND CAST(c.TABLE_SCHEMA AS BINARY)=CAST(? AS BINARY) AND CAST(c.TABLE_NAME AS BINARY)=CAST(? AS BINARY)
			ORDER BY c.ORDINAL_POSITION`
		args = []any{item.Schema, item.Name, item.Schema, item.Name}
	}
	rows, err := db.QueryContext(ctx, query, args...)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	var fields []column
	for rows.Next() {
		var field column
		var mysqlExtra string
		dest := []any{&field.Name, &field.Type, &field.Nullable, &field.Default, &field.Primary, &field.Generated}
		switch engine {
		case "postgres":
			dest = append(dest, &field.Identity, &field.ComparisonType)
		case "mysql":
			dest = append(dest, &mysqlExtra)
		}
		if err := rows.Scan(dest...); err != nil {
			return nil, err
		}
		if engine == "mysql" {
			attributes := strings.Fields(mysqlExtra)
			field.Identity = slices.Contains(attributes, "auto_increment")
			field.invisible = slices.Contains(attributes, "INVISIBLE")
		}
		fields = append(fields, field)
	}
	return fields, rows.Err()
}

func columns(ctx context.Context, db *sql.DB, engine string, item object) (*grid, error) {
	fields, err := listColumns(ctx, db, engine, item)
	if err != nil {
		return nil, err
	}
	result := &grid{
		Columns: []string{"Column", "Type", "Nullable", "Default", "PK order", "Generated"},
		Rows:    make([][]value, 0, len(fields)),
	}
	for _, column := range fields {
		nullable, generated, primary := column.Nullable, "", ""
		if column.Generated {
			generated = "Yes"
		}
		if column.Primary > 0 {
			primary = fmt.Sprint(column.Primary)
		}
		defaultValue := value{Kind: "null"}
		if column.Default.Valid {
			defaultValue = boundedText(column.Default.String)
		}
		result.Rows = append(result.Rows, []value{boundedText(column.Name), boundedText(column.Type), boundedText(nullable), defaultValue, boundedText(primary), boundedText(generated)})
	}
	return result, nil
}

func quote(engine, name string) string {
	mark := `"`
	if engine == "mysql" {
		mark = "`"
	}
	return mark + strings.ReplaceAll(name, mark, mark+mark) + mark
}

func qualified(engine string, item object) string {
	if item.Schema == "" {
		return quote(engine, item.Name)
	}
	return quote(engine, item.Schema) + "." + quote(engine, item.Name)
}

func definition(ctx context.Context, db *sql.DB, engine string, item object) (string, error) {
	switch engine {
	case "sqlite":
		var result string
		err := db.QueryRowContext(ctx, `SELECT sql FROM sqlite_schema WHERE name=?`, item.Name).Scan(&result)
		return result, err
	case "mysql":
		kind := "TABLE"
		if item.Kind == "view" {
			kind = "VIEW"
		}
		rows, err := db.QueryContext(ctx, "SHOW CREATE "+kind+" "+qualified(engine, item))
		if err != nil {
			return "", err
		}
		defer rows.Close()
		if !rows.Next() {
			if err := rows.Err(); err != nil {
				return "", err
			}
			return "", errors.New("No definition returned.")
		}
		names, err := rows.Columns()
		if err != nil {
			return "", err
		}
		if len(names) < 2 {
			return "", errors.New("No definition column returned.")
		}
		fields := make([]sql.NullString, len(names))
		pointers := make([]any, len(names))
		for index := range fields {
			pointers[index] = &fields[index]
		}
		if err := rows.Scan(pointers...); err != nil {
			return "", err
		}
		return fields[1].String, rows.Err()
	case "postgres":
		if item.Kind == "view" || item.Kind == "materialized view" {
			var body string
			if err := db.QueryRowContext(ctx, `SELECT pg_get_viewdef(oid,true) FROM pg_class WHERE oid=to_regclass($1)`, qualified(engine, item)).Scan(&body); err != nil {
				return "", err
			}
			return "CREATE " + strings.ToUpper(item.Kind) + " " + qualified(engine, item) + " AS\n" + body, nil
		}
		fields, err := listColumns(ctx, db, engine, item)
		if err != nil {
			return "", err
		}
		lines := make([]string, 0, len(fields))
		for _, field := range fields {
			line := "    " + quote(engine, field.Name) + " " + field.Type
			if field.Generated {
				line += " GENERATED ALWAYS AS (" + field.Default.String + ") STORED"
			} else if field.Default.Valid {
				line += " DEFAULT " + field.Default.String
			}
			if field.Nullable == "No" {
				line += " NOT NULL"
			}
			lines = append(lines, line)
		}
		rows, err := db.QueryContext(ctx, `SELECT conname,pg_get_constraintdef(oid,true) FROM pg_constraint WHERE conrelid=to_regclass($1) ORDER BY conname`, qualified(engine, item))
		if err != nil {
			return "", err
		}
		defer rows.Close()
		for rows.Next() {
			var name, body string
			if err := rows.Scan(&name, &body); err != nil {
				return "", err
			}
			lines = append(lines, "    CONSTRAINT "+quote(engine, name)+" "+body)
		}
		if err := rows.Err(); err != nil {
			return "", err
		}
		return "-- Column and constraint preview\nCREATE TABLE " + qualified(engine, item) + " (\n" + strings.Join(lines, ",\n") + "\n);", nil
	default:
		return "", errors.New("Unknown database engine.")
	}
}
