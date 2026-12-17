package main

import (
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"strings"
)

const catalogRecordLimit = 25000
const catalogByteLimit = 2 * 1024 * 1024

type catalogSnapshot struct {
	Engine                 string         `json:"engine"`
	Tables                 []catalogTable `json:"tables"`
	SchemaName             string         `json:"schema_name,omitempty"`
	Namespaces             []string       `json:"namespaces,omitempty"`
	ScopeComplete          *bool          `json:"scope_complete,omitempty"`
	RelationshipsLimited   bool           `json:"relationships_limited,omitempty"`
	MigrationRelationNames *[]string      `json:"migration_relation_names,omitempty"`
}

type catalogTable struct {
	Object           object                 `json:"object"`
	Columns          []catalogColumn        `json:"columns"`
	Facets           map[string]string      `json:"facets"`
	ForeignKeys      []catalogForeignKey    `json:"foreign_keys"`
	MigrationAppend  *migrationAppendProof  `json:"migration_append,omitempty"`
	MigrationIndexes *migrationIndexesProof `json:"migration_indexes,omitempty"`
	Limitations      []string               `json:"limitations,omitempty"`
}

type catalogColumn struct {
	Name       string  `json:"name"`
	Type       string  `json:"type"`
	Nullable   bool    `json:"nullable"`
	Default    *string `json:"default"`
	PrimaryKey int     `json:"primary_key"`
	Options    string  `json:"options"`
}

type catalogForeignKey struct {
	Name         string              `json:"name,omitempty"`
	TargetSchema string              `json:"target_schema"`
	TargetName   string              `json:"target_name"`
	Columns      []catalogColumnPair `json:"columns"`
	OnUpdate     string              `json:"on_update"`
	OnDelete     string              `json:"on_delete"`
	Match        string              `json:"match"`
}

type catalogColumnPair struct {
	From string  `json:"from"`
	To   *string `json:"to"`
}

type catalogKey struct {
	schema string
	name   string
}

type catalogQueries struct {
	columns     string
	foreignKeys string
	facets      []string
}

func readSchemaSnapshot(ctx context.Context, db *sql.DB, engine string) (*catalogSnapshot, error) {
	queries, err := queriesForCatalog(ctx, db, engine)
	if err != nil {
		return nil, err
	}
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
		// The deparser's qualification of types and object names depends on the search path.
		if _, err := tx.ExecContext(ctx, "SET LOCAL search_path TO pg_catalog"); err != nil {
			return nil, err
		}
	}
	objects, more, err := listObjects(ctx, tx, engine)
	if err != nil {
		return nil, err
	}
	if more {
		return nil, fmt.Errorf("Schema inspection supports up to %d visible tables and views.", objectLimit)
	}
	return collectSchemaSnapshot(ctx, tx, engine, objects, queries, nil)
}

type scopeCatalogQuery func(string) (string, []any)

func collectSchemaSnapshot(ctx context.Context, tx queryer, engine string, objects []object, queries catalogQueries, scope scopeCatalogQuery) (*catalogSnapshot, error) {
	snapshot := &catalogSnapshot{Engine: engine, Tables: make([]catalogTable, len(objects))}
	tables := make(map[catalogKey]*catalogTable, len(objects))
	for i, object := range objects {
		table := &snapshot.Tables[i]
		*table = catalogTable{
			Object: object, Columns: []catalogColumn{}, Facets: map[string]string{}, ForeignKeys: []catalogForeignKey{},
		}
		tables[catalogKey{object.Schema, object.Name}] = table
	}
	if len(tables) == 0 {
		return snapshot, nil
	}

	recordCount := 0
	metadataBytes := 0
	countBytes := func(size int) error {
		metadataBytes += size
		if metadataBytes > catalogByteLimit {
			return errors.New("The visible schema exceeds the 2 MiB snapshot limit.")
		}
		return nil
	}
	read := func(statement string, scan func(*sql.Rows) error) error {
		var args []any
		if scope != nil {
			statement, args = scope(statement)
		}
		rows, err := tx.QueryContext(ctx, statement, args...)
		if err != nil {
			return err
		}
		defer rows.Close()
		for rows.Next() {
			recordCount++
			if recordCount > catalogRecordLimit {
				return errors.New("The visible schema exceeds the metadata limit.")
			}
			if err := scan(rows); err != nil {
				return err
			}
		}
		return rows.Err()
	}

	if err := read(queries.columns, func(rows *sql.Rows) error {
		var key catalogKey
		var column catalogColumn
		if err := rows.Scan(&key.schema, &key.name, &column.Name, &column.Type, &column.Nullable, &column.Default, &column.PrimaryKey, &column.Options); err != nil {
			return err
		}
		if table := tables[key]; table != nil {
			size := len(column.Name) + len(column.Type) + len(column.Options)
			if column.Default != nil {
				size += len(*column.Default)
			}
			if err := countBytes(size); err != nil {
				return err
			}
			table.Columns = append(table.Columns, column)
		}
		return nil
	}); err != nil {
		return nil, fmt.Errorf("Read schema columns: %w", err)
	}

	type foreignKeyID struct {
		source catalogKey
		id     string
	}
	fkIndexes := map[foreignKeyID]int{}
	if err := read(queries.foreignKeys, func(rows *sql.Rows) error {
		var id foreignKeyID
		var fk catalogForeignKey
		var pair catalogColumnPair
		err := rows.Scan(&id.source.schema, &id.source.name, &id.id, &fk.Name, &fk.TargetSchema, &fk.TargetName,
			&pair.From, &pair.To, &fk.OnUpdate, &fk.OnDelete, &fk.Match)
		if err != nil {
			return err
		}
		if table := tables[id.source]; table != nil {
			size := len(fk.Name) + len(fk.TargetSchema) + len(fk.TargetName) + len(fk.OnUpdate) + len(fk.OnDelete) + len(fk.Match) + len(pair.From)
			if pair.To != nil {
				size += len(*pair.To)
			}
			if err := countBytes(size); err != nil {
				return err
			}
			index, seen := fkIndexes[id]
			if !seen {
				index = len(table.ForeignKeys)
				fkIndexes[id] = index
				table.ForeignKeys = append(table.ForeignKeys, fk)
			}
			table.ForeignKeys[index].Columns = append(table.ForeignKeys[index].Columns, pair)
		}
		return nil
	}); err != nil {
		return nil, fmt.Errorf("Read schema foreign keys: %w", err)
	}
	if engine == "sqlite" {
		resolveSQLiteReferences(tables)
	}

	for _, statement := range queries.facets {
		if err := read(statement, func(rows *sql.Rows) error {
			var key catalogKey
			var name string
			var definition sql.NullString
			if err := rows.Scan(&key.schema, &key.name, &name, &definition); err != nil {
				return err
			}
			if table := tables[key]; table != nil {
				if _, duplicate := table.Facets[name]; scope != nil && duplicate {
					return errors.New("The catalog returned ambiguous schema definitions.")
				}
				if err := countBytes(len(name) + 2*sha256.Size); err != nil {
					return err
				}
				if !definition.Valid {
					table.Facets[name] = ""
					return nil
				}
				// Fingerprint definitions to keep the response bounded while retaining exact comparison.
				hash := sha256.Sum256([]byte(definition.String))
				table.Facets[name] = fmt.Sprintf("%x", hash)
			}
			return nil
		}); err != nil {
			return nil, fmt.Errorf("Read schema definitions: %w", err)
		}
	}
	encoded, err := json.Marshal(snapshot)
	if err != nil {
		return nil, err
	}
	if len(encoded) > catalogByteLimit {
		return nil, errors.New("The visible schema exceeds the 2 MiB snapshot limit.")
	}
	return snapshot, nil
}

func resolveSQLiteReferences(tables map[catalogKey]*catalogTable) {
	byName := make(map[string]*catalogTable, len(tables))
	fold := func(name string) string {
		return strings.Map(func(char rune) rune {
			if 'A' <= char && char <= 'Z' {
				return char + 'a' - 'A'
			}
			return char
		}, name)
	}
	for key, table := range tables {
		byName[fold(key.name)] = table
	}
	for _, table := range tables {
		for i := range table.ForeignKeys {
			key := &table.ForeignKeys[i]
			target := byName[fold(key.TargetName)]
			if target == nil {
				continue
			}
			key.TargetName = target.Object.Name
			for j := range key.Columns {
				if key.Columns[j].To != nil {
					continue
				}
				for _, column := range target.Columns {
					if column.PrimaryKey == j+1 {
						name := column.Name
						key.Columns[j].To = &name
						break
					}
				}
			}
		}
	}
}

func queriesForCatalog(ctx context.Context, db *sql.DB, engine string) (catalogQueries, error) {
	switch engine {
	case "sqlite":
		return sqliteCatalog, nil
	case "postgres":
		return postgresCatalog, nil
	case "mysql":
		return mysqlCatalogQueries(ctx, db)
	default:
		return catalogQueries{}, errors.New("Unknown schema inspection engine.")
	}
}

const sqliteCatalogColumns = `SELECT '', s.name, c.name, c.type,
		NOT (c.[notnull] OR c.pk > 0 AND (t.wr = 1 OR t.strict = 1 OR
			upper(c.type) = 'INTEGER' AND NOT EXISTS (
				SELECT 1 FROM pragma_index_list(s.name) WHERE origin = 'pk'
			))),
		c.dflt_value, c.pk, CASE c.hidden WHEN 1 THEN 'Hidden virtual column'
			WHEN 2 THEN 'Virtual generated column' WHEN 3 THEN 'Stored generated column' ELSE '' END
		FROM sqlite_schema s JOIN pragma_table_list t ON t.schema = 'main' AND t.name = s.name
		CROSS JOIN pragma_table_xinfo(s.name, 'main') c
		WHERE s.type IN ('table','view') AND s.name NOT GLOB 'sqlite_*'`

var sqliteCatalog = catalogQueries{
	columns: sqliteCatalogColumns + ` ORDER BY s.name,c.cid`,
	foreignKeys: `SELECT '', s.name, CAST(f.id AS TEXT), '', '', f.[table], f.[from], f.[to],
		f.on_update,f.on_delete,f.[match]
		FROM sqlite_schema s CROSS JOIN pragma_foreign_key_list(s.name, 'main') f
		WHERE s.type='table' AND s.name NOT GLOB 'sqlite_*'
		ORDER BY s.name,f.id,f.seq`,
	facets: []string{`SELECT '', tbl_name, type || ' ' || name, sql FROM sqlite_schema
		WHERE type IN ('table','view','index','trigger') AND sql IS NOT NULL AND tbl_name NOT GLOB 'sqlite_*'`},
}

const postgresVisibleSchema = `c.relkind IN ('r','p','v','m','f') AND left(n.nspname, 3) <> 'pg_'
	AND n.nspname <> 'information_schema' AND has_schema_privilege(n.oid, 'USAGE')`

const postgresVisible = postgresVisibleSchema + ` AND has_table_privilege(c.oid, 'SELECT')`

const postgresCatalogColumns = `SELECT n.nspname,c.relname,a.attname,format_type(a.atttypid,a.atttypmod),
		NOT a.attnotnull,pg_get_expr(d.adbin,d.adrelid),
		COALESCE(CASE WHEN array_position(i.indkey::smallint[],a.attnum)-array_lower(i.indkey::smallint[],1)<i.indnkeyatts
			THEN array_position(i.indkey::smallint[],a.attnum)-array_lower(i.indkey::smallint[],1)+1 END,0),
		jsonb_build_array(a.attgenerated::text,a.attidentity::text,
			CASE WHEN col.oid IS NULL THEN NULL ELSE quote_ident(cn.nspname)||'.'||quote_ident(col.collname) END)::text
		FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
		JOIN pg_attribute a ON a.attrelid=c.oid AND a.attnum>0 AND NOT a.attisdropped
		LEFT JOIN pg_attrdef d ON (d.adrelid,d.adnum)=(c.oid,a.attnum)
		LEFT JOIN pg_index i ON i.indrelid=c.oid AND i.indisprimary
		LEFT JOIN pg_collation col ON col.oid=a.attcollation
		LEFT JOIN pg_namespace cn ON cn.oid=col.collnamespace
		WHERE ` + postgresVisible

const postgresCatalogForeignKeys = `SELECT n.nspname,c.relname,f.oid::text,f.conname,pn.nspname,p.relname,ca.attname,pa.attname,
		CASE f.confupdtype WHEN 'a' THEN 'NO ACTION' WHEN 'r' THEN 'RESTRICT' WHEN 'c' THEN 'CASCADE' WHEN 'n' THEN 'SET NULL' WHEN 'd' THEN 'SET DEFAULT' END,
		CASE f.confdeltype WHEN 'a' THEN 'NO ACTION' WHEN 'r' THEN 'RESTRICT' WHEN 'c' THEN 'CASCADE' WHEN 'n' THEN 'SET NULL' WHEN 'd' THEN 'SET DEFAULT' END,
		CASE f.confmatchtype WHEN 'f' THEN 'FULL' WHEN 'p' THEN 'PARTIAL' ELSE 'SIMPLE' END
		FROM pg_constraint f
		JOIN pg_class c ON c.oid=f.conrelid
		JOIN pg_namespace n ON n.oid=c.relnamespace
		JOIN pg_class p ON p.oid=f.confrelid
		JOIN pg_namespace pn ON pn.oid=p.relnamespace
		CROSS JOIN LATERAL generate_subscripts(f.conkey,1) k(pos)
		JOIN pg_attribute ca ON ca.attrelid=c.oid AND ca.attnum=f.conkey[k.pos]
		JOIN pg_attribute pa ON pa.attrelid=p.oid AND pa.attnum=f.confkey[k.pos]
		WHERE f.contype='f' AND ` + postgresVisible

var postgresCatalog = catalogQueries{
	columns:     postgresCatalogColumns + ` ORDER BY n.nspname,c.relname,a.attnum`,
	foreignKeys: postgresCatalogForeignKeys + ` ORDER BY n.nspname,c.relname,f.conname,k.pos`,
	facets: []string{
		`SELECT n.nspname,c.relname,'object definition',
			CASE WHEN c.relkind IN ('v','m') THEN pg_get_viewdef(c.oid,false)
			ELSE jsonb_build_array(pg_get_partkeydef(c.oid),pg_get_expr(c.relpartbound,c.oid),c.relpersistence::text)::text END
			FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace WHERE ` + postgresVisible,
		`SELECT n.nspname,c.relname,'constraint '||con.conname,pg_get_constraintdef(con.oid,false)
			FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
			JOIN pg_constraint con ON con.conrelid=c.oid WHERE ` + postgresVisible,
		`SELECT n.nspname,c.relname,'index '||ix.relname,pg_get_indexdef(i.indexrelid)
			FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
			JOIN pg_index i ON i.indrelid=c.oid JOIN pg_class ix ON ix.oid=i.indexrelid WHERE ` + postgresVisible,
		`SELECT n.nspname,c.relname,'trigger '||t.tgname, concat(t.tgenabled::text, ':', pg_get_triggerdef(t.oid,false))
			FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
			JOIN pg_trigger t ON t.tgrelid=c.oid AND NOT t.tgisinternal WHERE ` + postgresVisible,
	},
}

const mysqlCatalogColumns = `SELECT c.TABLE_SCHEMA,c.TABLE_NAME,c.COLUMN_NAME,c.COLUMN_TYPE,c.IS_NULLABLE='YES',c.COLUMN_DEFAULT,
			COALESCE(k.ORDINAL_POSITION,0),JSON_ARRAY(c.EXTRA,c.GENERATION_EXPRESSION,c.COLLATION_NAME)
			FROM INFORMATION_SCHEMA.COLUMNS c LEFT JOIN INFORMATION_SCHEMA.KEY_COLUMN_USAGE k
			ON k.TABLE_SCHEMA=c.TABLE_SCHEMA AND k.TABLE_NAME=c.TABLE_NAME AND k.COLUMN_NAME=c.COLUMN_NAME AND k.CONSTRAINT_NAME='PRIMARY'
			AND CAST(k.TABLE_SCHEMA AS BINARY)=CAST(c.TABLE_SCHEMA AS BINARY)
			AND CAST(k.TABLE_NAME AS BINARY)=CAST(c.TABLE_NAME AS BINARY)
			AND CAST(k.COLUMN_NAME AS BINARY)=CAST(c.COLUMN_NAME AS BINARY)
			WHERE c.TABLE_SCHEMA=DATABASE()`

func mysqlCatalogFields(ctx context.Context, db queryer) (map[string]bool, error) {
	// MySQL uses IS_VISIBLE and EXPRESSION while MariaDB exposes IGNORED.
	fields, err := db.QueryContext(ctx, `SELECT UPPER(TABLE_NAME),UPPER(COLUMN_NAME) FROM INFORMATION_SCHEMA.COLUMNS
		WHERE UPPER(TABLE_SCHEMA)='INFORMATION_SCHEMA' AND UPPER(TABLE_NAME) IN ('STATISTICS','CHECK_CONSTRAINTS')`)
	if err != nil {
		return nil, err
	}
	defer fields.Close()
	present := map[string]bool{}
	for fields.Next() {
		var table, column string
		if err := fields.Scan(&table, &column); err != nil {
			return nil, err
		}
		present[table+"."+column] = true
	}
	return present, fields.Err()
}

func mysqlCatalogQueries(ctx context.Context, db *sql.DB) (catalogQueries, error) {
	present, err := mysqlCatalogFields(ctx, db)
	if err != nil {
		return catalogQueries{}, err
	}
	indexParts := "s.COLUMN_NAME,s.SUB_PART,s.COLLATION,s.INDEX_TYPE,s.NON_UNIQUE,s.INDEX_COMMENT"
	for _, column := range []string{"IS_VISIBLE", "EXPRESSION", "IGNORED"} {
		if present["STATISTICS."+column] {
			indexParts += ",s." + column
		}
	}
	result := catalogQueries{
		columns: mysqlCatalogColumns + ` ORDER BY c.TABLE_SCHEMA,c.TABLE_NAME,c.ORDINAL_POSITION`,
		foreignKeys: `SELECT k.TABLE_SCHEMA,k.TABLE_NAME,k.CONSTRAINT_NAME,k.CONSTRAINT_NAME,
			k.REFERENCED_TABLE_SCHEMA,k.REFERENCED_TABLE_NAME,k.COLUMN_NAME,k.REFERENCED_COLUMN_NAME,r.UPDATE_RULE,r.DELETE_RULE,r.MATCH_OPTION
			FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE k JOIN INFORMATION_SCHEMA.REFERENTIAL_CONSTRAINTS r
			ON k.CONSTRAINT_SCHEMA=r.CONSTRAINT_SCHEMA AND k.CONSTRAINT_NAME=r.CONSTRAINT_NAME AND k.TABLE_NAME=r.TABLE_NAME
			WHERE k.TABLE_SCHEMA=DATABASE() AND k.REFERENCED_TABLE_NAME IS NOT NULL
			ORDER BY k.TABLE_SCHEMA,k.TABLE_NAME,k.CONSTRAINT_NAME,k.ORDINAL_POSITION`,
		facets: []string{
			`SELECT t.TABLE_SCHEMA,t.TABLE_NAME,'object definition',
				CASE WHEN t.TABLE_TYPE='VIEW' THEN IF(v.VIEW_DEFINITION IS NULL,NULL,
					JSON_ARRAY(v.VIEW_DEFINITION,v.CHECK_OPTION,v.SECURITY_TYPE,v.DEFINER,v.CHARACTER_SET_CLIENT,v.COLLATION_CONNECTION))
				ELSE JSON_ARRAY(t.ENGINE,t.ROW_FORMAT,t.TABLE_COLLATION,t.CREATE_OPTIONS,t.TABLE_COMMENT) END
				FROM INFORMATION_SCHEMA.TABLES t LEFT JOIN INFORMATION_SCHEMA.VIEWS v
				ON t.TABLE_SCHEMA=v.TABLE_SCHEMA AND t.TABLE_NAME=v.TABLE_NAME WHERE t.TABLE_SCHEMA=DATABASE()`,
			`SELECT s.TABLE_SCHEMA,s.TABLE_NAME,CONCAT('index ',JSON_ARRAY(s.INDEX_NAME,s.SEQ_IN_INDEX)),JSON_ARRAY(` + indexParts + `)
				FROM INFORMATION_SCHEMA.STATISTICS s WHERE s.TABLE_SCHEMA=DATABASE()`,
			`SELECT EVENT_OBJECT_SCHEMA,EVENT_OBJECT_TABLE,CONCAT('trigger ',TRIGGER_NAME),
				JSON_ARRAY(ACTION_ORDER,ACTION_TIMING,EVENT_MANIPULATION,ACTION_STATEMENT,SQL_MODE,DEFINER)
				FROM INFORMATION_SCHEMA.TRIGGERS WHERE EVENT_OBJECT_SCHEMA=DATABASE()`,
		},
	}
	if present["CHECK_CONSTRAINTS.CHECK_CLAUSE"] {
		join := ""
		if present["CHECK_CONSTRAINTS.TABLE_NAME"] {
			join = " AND c.TABLE_NAME=t.TABLE_NAME"
		}
		result.facets = append(result.facets, `SELECT t.TABLE_SCHEMA,t.TABLE_NAME,CONCAT('check ',t.CONSTRAINT_NAME),c.CHECK_CLAUSE
			FROM INFORMATION_SCHEMA.TABLE_CONSTRAINTS t JOIN INFORMATION_SCHEMA.CHECK_CONSTRAINTS c
			ON c.CONSTRAINT_SCHEMA=t.CONSTRAINT_SCHEMA AND c.CONSTRAINT_NAME=t.CONSTRAINT_NAME`+join+
			` WHERE t.TABLE_SCHEMA=DATABASE() AND t.CONSTRAINT_TYPE='CHECK'`)
	}
	return result, nil
}
