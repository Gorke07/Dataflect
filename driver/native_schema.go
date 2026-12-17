package main

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"slices"
	"strings"
	"unicode/utf8"
)

const maxNativeSchemaNameBytes = 512

func validateNativeSchemaRequest(req request) error {
	if req.Operation != "native-schema-snapshot" && req.Operation != "native-schema-names" {
		if req.SchemaName != nil {
			return errors.New("A schema name is available only for a native schema snapshot.")
		}
		return nil
	}
	if !req.Source.ReadOnly || (req.Source.Engine != "postgres" && req.Source.Engine != "mysql") {
		return errors.New("A native schema snapshot requires a read-only PostgreSQL or MySQL connection.")
	}
	if req.Operation == "native-schema-names" {
		if req.SchemaName != nil {
			return errors.New("Listing native schema names does not accept a selected namespace.")
		}
		return nil
	}
	if req.SchemaName == nil || !validNativeSchemaName(*req.SchemaName) {
		return errors.New("Choose an exact, available namespace for the native schema snapshot.")
	}
	return nil
}

func validNativeSchemaName(name string) bool {
	return len(name) != 0 && len(name) <= maxNativeSchemaNameBytes && utf8.ValidString(name) && !strings.ContainsRune(name, 0)
}

const postgresNativeSchemaVisible = `left(n.nspname,3) <> 'pg_' AND n.nspname <> 'information_schema'
	AND pg_catalog.has_schema_privilege(n.oid,'USAGE')`

const mysqlNativeDatabaseSchema = `SCHEMA_NAME=DATABASE() AND CASE @@lower_case_table_names
	WHEN 0 THEN BINARY SCHEMA_NAME=BINARY DATABASE()
	ELSE BINARY LOWER(CONVERT(SCHEMA_NAME USING utf8mb4))=BINARY LOWER(CONVERT(DATABASE() USING utf8mb4)) END`

func nativeSchemaNames(ctx context.Context, db queryer, engine string) ([]string, error) {
	statement := `SELECT n.nspname FROM pg_catalog.pg_namespace n WHERE ` + postgresNativeSchemaVisible +
		` ORDER BY n.nspname::text COLLATE pg_catalog."C"`
	if engine == "mysql" {
		statement = `SELECT SCHEMA_NAME FROM INFORMATION_SCHEMA.SCHEMATA WHERE ` + mysqlNativeDatabaseSchema +
			` AND LOWER(SCHEMA_NAME) NOT IN ('information_schema','mysql','performance_schema','sys') ORDER BY BINARY SCHEMA_NAME`
	}
	rows, err := db.QueryContext(ctx, fmt.Sprintf("%s LIMIT %d", statement, objectLimit+1))
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	names := []string{}
	for rows.Next() {
		var name string
		if err := rows.Scan(&name); err != nil {
			return nil, err
		}
		if len(names) == objectLimit || !validNativeSchemaName(name) || (len(names) > 0 && names[len(names)-1] == name) {
			return nil, errors.New("The visible namespaces exceed the native schema snapshot limits.")
		}
		names = append(names, name)
	}
	return names, rows.Err()
}

func readNativeSchemaSnapshot(ctx context.Context, db *sql.DB, engine, schema string) (*catalogSnapshot, error) {
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true, Isolation: sql.LevelRepeatableRead})
	if err != nil {
		return nil, err
	}
	defer tx.Rollback()
	return readNativeSchemaInTx(ctx, tx, engine, schema)
}

func readNativeSchemaInTx(ctx context.Context, tx *sql.Tx, engine, schema string) (*catalogSnapshot, error) {
	if engine == "postgres" {
		if _, err := tx.ExecContext(ctx, "SET LOCAL search_path TO pg_catalog"); err != nil {
			return nil, err
		}
	}
	namespaces, err := nativeSchemaNames(ctx, tx, engine)
	if err != nil {
		return nil, err
	}
	if !slices.Contains(namespaces, schema) {
		return nil, errors.New("The selected namespace is no longer available with the same name.")
	}
	binds := dataBindings{engine: engine}
	exactNamespace := objectSortKey(engine, "object_schema") + "=" + objectSortKey(engine, binds.add(schema))
	objectSource := objectListSource(engine)
	if engine == "mysql" {
		objectSource += " AND TABLE_TYPE IN ('BASE TABLE','VIEW')"
	}
	objects, more, err := readObjects(ctx, tx, "SELECT object_schema,object_name,object_kind FROM ("+objectSource+
		") AS candidate WHERE "+exactNamespace+" ORDER BY "+objectSortKey(engine, "object_name"), objectLimit, binds.args...)
	if err != nil {
		return nil, err
	}
	if more {
		return nil, fmt.Errorf("Native schema inspection supports up to %d visible tables and views.", objectLimit)
	}
	for _, item := range objects {
		if item.Schema != schema || !validNativeSchemaName(item.Name) {
			return nil, errors.New("The catalog returned ambiguous namespace or object metadata.")
		}
	}

	var snapshot *catalogSnapshot
	var complete bool
	if engine == "postgres" {
		snapshot, complete, err = readPostgresNativeSchema(ctx, tx, schema, objects)
	} else {
		snapshot, complete, err = readMySQLNativeSchema(ctx, tx, schema, objects)
	}
	if err != nil {
		return nil, err
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if err := validateNativeCatalog(snapshot); err != nil {
		return nil, err
	}
	snapshot.SchemaName, snapshot.Namespaces, snapshot.ScopeComplete = schema, namespaces, &complete
	encoded, err := json.Marshal(response{Snapshot: snapshot})
	if err != nil {
		return nil, err
	}
	if len(encoded)+1 > catalogByteLimit {
		// Prefer retaining append proof before dropping all optional proof.
		dropMigrationIndexes(snapshot)
		encoded, err = json.Marshal(response{Snapshot: snapshot})
		if err != nil {
			return nil, err
		}
	}
	if len(encoded)+1 > catalogByteLimit {
		for i := range snapshot.Tables {
			snapshot.Tables[i].MigrationAppend = nil
		}
		encoded, err = json.Marshal(response{Snapshot: snapshot})
		if err != nil {
			return nil, err
		}
		if len(encoded)+1 > catalogByteLimit {
			return nil, errors.New("The visible schema exceeds the 2 MiB snapshot limit.")
		}
	}
	return snapshot, nil
}

func readPostgresNativeSchema(ctx context.Context, tx *sql.Tx, schema string, objects []object) (*catalogSnapshot, bool, error) {
	var complete, standardIdentifiers bool
	err := tx.QueryRowContext(ctx, `SELECT NOT EXISTS (
		SELECT 1 FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
		WHERE n.nspname::text COLLATE "C"=$1 AND `+postgresVisibleSchema+
		` AND NOT pg_catalog.has_table_privilege(c.oid,'SELECT')),
		pg_catalog.current_setting('max_identifier_length')::int>=63`, schema).Scan(&complete, &standardIdentifiers)
	if err != nil {
		return nil, false, err
	}
	// Qualify builtin resolution first, but let deparsers write references
	// local to this namespace without including the endpoint's schema name.
	if _, err := tx.ExecContext(ctx, "SET LOCAL search_path TO pg_catalog, "+quote("postgres", schema)); err != nil {
		return nil, false, err
	}
	queries := postgresCatalog
	queries.facets = slices.Clone(queries.facets)
	queries.facets[2] = postgresPortableIndexFacets
	queries.columns = postgresCatalogColumns + ` AND n.nspname::text COLLATE "C"=$1 ORDER BY c.relname,a.attnum`
	queries.foreignKeys = postgresCatalogForeignKeys + ` AND n.nspname::text COLLATE "C"=$1
		AND pg_catalog.has_schema_privilege(pn.oid,'USAGE') AND pg_catalog.has_table_privilege(p.oid,'SELECT')
		AND left(pn.nspname,3)<>'pg_' AND pn.nspname<>'information_schema' ORDER BY c.relname,f.conname,k.pos`
	snapshot, err := collectSchemaSnapshot(ctx, tx, "postgres", objects, queries, func(statement string) (string, []any) {
		if statement != queries.columns && statement != queries.foreignKeys {
			statement = "SELECT scoped.* FROM (" + statement + ") AS scoped(namespace, relation) WHERE namespace::text COLLATE \"C\"=$1"
		}
		return statement, []any{schema}
	})
	if err != nil {
		return nil, false, err
	}
	byName := make(map[string]*catalogTable, len(snapshot.Tables))
	for i := range snapshot.Tables {
		table := &snapshot.Tables[i]
		byName[table.Object.Name] = table
	}
	rows, err := tx.QueryContext(ctx, `SELECT c.relname, f.conname FROM pg_catalog.pg_constraint f
		JOIN pg_catalog.pg_class c ON c.oid=f.conrelid
		JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
		JOIN pg_catalog.pg_class p ON p.oid=f.confrelid
		JOIN pg_catalog.pg_namespace pn ON pn.oid=p.relnamespace
		WHERE n.nspname::text COLLATE "C"=$1 AND f.contype='f' AND `+postgresVisible+
		` AND NOT (pg_catalog.has_schema_privilege(pn.oid,'USAGE') AND pg_catalog.has_table_privilege(p.oid,'SELECT')
			AND left(pn.nspname,3)<>'pg_' AND pn.nspname<>'information_schema')
		LIMIT 25001`, schema)
	if err != nil {
		return nil, false, err
	}
	defer rows.Close()
	records := 0
	for rows.Next() {
		records++
		if records > catalogRecordLimit {
			return nil, false, errors.New("The visible schema exceeds the metadata limit.")
		}
		var name, constraint string
		if err := rows.Scan(&name, &constraint); err != nil {
			return nil, false, err
		}
		if table := byName[name]; table != nil {
			markCatalogLimited(table, "foreign_keys")
			delete(table.Facets, "constraint "+constraint)
		}
	}
	if err := rows.Err(); err != nil {
		return nil, false, err
	}
	if err := rows.Close(); err != nil {
		return nil, false, err
	}
	if complete && standardIdentifiers {
		snapshot.MigrationRelationNames, err = postgresMigrationRelationNames(ctx, tx, schema)
		if err != nil {
			return nil, false, err
		}
	}
	if err := addPostgresMigrationProofs(ctx, tx, schema, snapshot); err != nil {
		return nil, false, err
	}
	return snapshot, complete, nil
}

// pg_get_indexdef(index_oid) unconditionally qualifies the table after ON.
// Individual index parts preserve deparsed keys, INCLUDE, sort and opclasses
// without hashing that namespace. Include the index-level metadata separately.
const postgresPortableIndexFacets = `SELECT n.nspname,c.relname,'index '||ix.relname,
	pg_catalog.jsonb_build_array(am.amname,i.indisunique,i.indisprimary,i.indisexclusion,
		i.indimmediate,i.indisclustered,i.indisvalid,i.indisready,i.indislive,i.indisreplident,
		i.indnkeyatts,pg_catalog.to_jsonb(i)->>'indnullsnotdistinct',
		ix.reloptions,ts.spcname,pg_catalog.pg_get_expr(i.indpred,i.indrelid,false),
		pg_catalog.obj_description(ix.oid,'pg_class'),
		ARRAY(SELECT pg_catalog.pg_get_indexdef(i.indexrelid,keypart,false)
			FROM pg_catalog.generate_series(1,i.indnatts::int) AS keypart ORDER BY keypart))::text
	FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
	JOIN pg_catalog.pg_index i ON i.indrelid=c.oid JOIN pg_catalog.pg_class ix ON ix.oid=i.indexrelid
	JOIN pg_catalog.pg_am am ON am.oid=ix.relam
	LEFT JOIN pg_catalog.pg_tablespace ts ON ts.oid=ix.reltablespace
	WHERE ` + postgresVisible

func markCatalogLimited(table *catalogTable, section string) {
	if !slices.Contains(table.Limitations, section) {
		table.Limitations = append(table.Limitations, section)
	}
}

func validateNativeCatalog(snapshot *catalogSnapshot) error {
	invalid := errors.New("The catalog returned ambiguous or invalid native schema metadata.")
	validText := func(text string) bool { return utf8.ValidString(text) && !strings.ContainsRune(text, 0) }
	records := 0
	seenTables := make(map[object]bool)
	for _, table := range snapshot.Tables {
		if seenTables[table.Object] {
			return invalid
		}
		seenTables[table.Object] = true
		records += len(table.Facets) + len(table.Columns)
		for name := range table.Facets {
			if name == "" || len(name) > 4096 || !validText(name) {
				return invalid
			}
		}
		fields := map[string]bool{}
		keys := map[int]bool{}
		for _, column := range table.Columns {
			if !validNativeSchemaName(column.Name) || fields[column.Name] || !validText(column.Type) || column.Type == "" ||
				!validText(column.Options) || (column.Default != nil && !validText(*column.Default)) ||
				column.PrimaryKey < 0 || (column.PrimaryKey > 0 && keys[column.PrimaryKey]) {
				return invalid
			}
			fields[column.Name] = true
			if column.PrimaryKey > 0 {
				keys[column.PrimaryKey] = true
			}
		}
		if !slices.Contains(table.Limitations, "columns") {
			for ordinal := range keys {
				if ordinal > len(keys) {
					return invalid
				}
			}
		}
		seenKeys := map[string]bool{}
		for _, key := range table.ForeignKeys {
			if !validNativeSchemaName(key.Name) || seenKeys[key.Name] || !validNativeSchemaName(key.TargetSchema) ||
				!validNativeSchemaName(key.TargetName) || len(key.Columns) == 0 {
				return invalid
			}
			seenKeys[key.Name] = true
			records += len(key.Columns)
			mapped := map[string]bool{}
			for _, pair := range key.Columns {
				if !validNativeSchemaName(pair.From) || mapped[pair.From] || pair.To == nil || !validNativeSchemaName(*pair.To) {
					return invalid
				}
				mapped[pair.From] = true
			}
		}
		if records > catalogRecordLimit {
			return errors.New("The visible schema exceeds the metadata limit.")
		}
	}
	return nil
}
