package main

import (
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/hex"
	"encoding/json"
	"errors"
	"maps"
	"strconv"
	"strings"
)

type migrationAppendProof struct {
	Structure string                  `json:"structure"`
	Columns   []migrationAppendColumn `json:"columns"`
}

type migrationAppendColumn struct {
	Name                 string `json:"name"`
	Declaration          string `json:"declaration"`
	AddType              string `json:"add_type,omitempty"`
	AddDefault           string `json:"add_default,omitempty"`
	AddDefaultConstraint string `json:"add_default_constraint,omitempty"`
}

func migrationSignedInteger(value, addType string) bool {
	var bits int
	switch addType {
	case "mysql_tinyint":
		bits = 8
	case "pg_smallint", "mysql_smallint":
		bits = 16
	case "mysql_mediumint":
		bits = 24
	case "pg_integer", "mysql_integer":
		bits = 32
	case "pg_bigint", "mysql_bigint":
		bits = 64
	default:
		return false
	}
	n, err := strconv.ParseInt(value, 10, bits)
	return err == nil && value == strconv.FormatInt(n, 10)
}

// pg_get_expr renders canonical negative literals as quoted casts. A bigint
// literal that does not fit in int4 also retains its cast for positive values.
func postgresAppendSignedDefault(expression, addType string) string {
	value := expression
	if strings.HasPrefix(expression, "'") {
		literal, cast, ok := strings.Cut(expression[1:], "'::")
		if !ok || !migrationSignedInteger(literal, addType) {
			return ""
		}
		_, int4 := strconv.ParseInt(literal, 10, 32)
		switch {
		case int4 == nil && cast == "integer" && strings.HasPrefix(literal, "-"):
			value = literal
		case int4 != nil && cast == "bigint" && addType == "pg_bigint":
			value = literal
		default:
			return ""
		}
	} else if n, err := strconv.ParseInt(value, 10, 32); err != nil || n < 0 {
		return ""
	}
	if !migrationSignedInteger(value, addType) {
		return ""
	}
	return value
}

func migrationHash(value any) (string, error) {
	encoded, err := json.Marshal(value)
	if err != nil {
		return "", err
	}
	digest := sha256.Sum256(encoded)
	return hex.EncodeToString(digest[:]), nil
}

// pg_attver is an internally maintained attribute version, not a DDL option.
// NUMERIC typmods encode precision above the low scale bits after subtracting
// VARHDRSZ (4). Inspecting all low bits also excludes negative scales.
const postgresAppendProofs = `SELECT c.relname,
	pg_catalog.jsonb_build_array(c.reloptions,ts.spcname,pg_catalog.obj_description(c.oid,'pg_class'))::text,
	a.attname,
	pg_catalog.jsonb_build_array(a.attstorage::text,pg_catalog.to_jsonb(a)->>'attcompression',
		COALESCE(a.attstattarget,-1),column_options.settings,a.attfdwoptions,a.attacl,a.attislocal,a.attinhcount,
		pg_catalog.col_description(c.oid,a.attnum::int))::text,
	CASE WHEN a.attndims=0 AND a.attidentity='' AND a.attgenerated='' AND a.attcollation=0
		AND a.attstorage=t.typstorage AND COALESCE(pg_catalog.to_jsonb(a)->>'attcompression','')=''
		AND COALESCE(a.attstattarget,-1)=-1 AND pg_catalog.cardinality(column_options.settings)=0 AND a.attfdwoptions IS NULL
		AND a.attacl IS NULL AND a.attislocal AND a.attinhcount=0
		AND pg_catalog.col_description(c.oid,a.attnum::int) IS NULL
		AND tn.nspname='pg_catalog' AND t.typtype='b'
		THEN CASE WHEN a.attnotnull AND a.atthasdef AND a.atttypmod=-1
			AND (not_null.count=1 AND not_null.name IS NOT NULL OR
				not_null.count=0 AND pg_catalog.current_setting('server_version_num')::int<180000)
			THEN CASE a.atttypid WHEN 21 THEN 'pg_smallint' WHEN 23 THEN 'pg_integer' WHEN 20 THEN 'pg_bigint' END
		WHEN NOT a.attnotnull AND NOT a.atthasdef AND NOT a.atthasmissing THEN CASE
			WHEN t.typname='numeric' AND a.atttypmod>=4
				AND ((a.atttypmod-4)>>16) BETWEEN 1 AND 1000
				AND ((a.atttypmod-4)&65535)<=((a.atttypmod-4)>>16) THEN 'pg_numeric'
			WHEN t.typname='timestamp' AND (a.atttypmod=-1 OR a.atttypmod BETWEEN 0 AND 6) THEN 'pg_timestamp'
			WHEN t.typname='timestamptz' AND (a.atttypmod=-1 OR a.atttypmod BETWEEN 0 AND 6) THEN 'pg_timestamptz'
			WHEN a.atttypmod=-1 THEN CASE t.typname WHEN 'bool' THEN 'pg_boolean' WHEN 'int2' THEN 'pg_smallint'
				WHEN 'int4' THEN 'pg_integer' WHEN 'int8' THEN 'pg_bigint' WHEN 'float4' THEN 'pg_real'
				WHEN 'float8' THEN 'pg_double_precision' WHEN 'bytea' THEN 'pg_bytea'
				WHEN 'date' THEN 'pg_date' WHEN 'uuid' THEN 'pg_uuid' WHEN 'json' THEN 'pg_json'
				WHEN 'jsonb' THEN 'pg_jsonb' END END END END,
	pg_catalog.pg_get_expr(d.adbin,d.adrelid),not_null.name
	FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
	JOIN pg_catalog.pg_am am ON am.oid=c.relam
	LEFT JOIN pg_catalog.pg_tablespace ts ON ts.oid=c.reltablespace
	LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid=c.oid AND a.attnum>0 AND NOT a.attisdropped
	LEFT JOIN pg_catalog.pg_type t ON t.oid=a.atttypid
	LEFT JOIN pg_catalog.pg_namespace tn ON tn.oid=t.typnamespace
	LEFT JOIN pg_catalog.pg_attrdef d ON (d.adrelid,d.adnum)=(c.oid,a.attnum) AND a.attnotnull
	LEFT JOIN LATERAL (
		SELECT count(*) AS count, max(nn.conname::text) FILTER (
			WHERE nn.conname::text COLLATE pg_catalog."C"=c.relname||'_'||a.attname||'_not_null'
			AND nn.conislocal AND nn.coninhcount=0 AND nn.conparentid=0
			AND NOT nn.connoinherit AND NOT nn.condeferrable AND NOT nn.condeferred AND nn.convalidated
			AND COALESCE(pg_catalog.to_jsonb(nn)->>'conenforced','true')='true'
			AND pg_catalog.obj_description(nn.oid,'pg_constraint') IS NULL
		) AS name
		FROM pg_catalog.pg_constraint nn
		WHERE d.oid IS NOT NULL AND nn.conrelid=c.oid AND nn.contype='n' AND nn.conkey=ARRAY[a.attnum]
	) AS not_null ON true
	CROSS JOIN LATERAL (SELECT ARRAY(
		SELECT setting FROM pg_catalog.unnest(a.attoptions) AS setting
		WHERE pg_catalog.split_part(setting,'=',1)<>'pg_attver' ORDER BY setting
	) AS settings) AS column_options
	WHERE n.nspname::text COLLATE "C"=$1 AND ` + postgresVisible + `
		AND c.relkind='r' AND c.relpersistence='p' AND am.amname='heap'
		AND c.reloftype=0 AND NOT c.relispartition AND NOT c.relrowsecurity AND NOT c.relforcerowsecurity
		AND c.relreplident='d'
		AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_inherits i WHERE i.inhrelid=c.oid OR i.inhparent=c.oid)
		AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_rewrite r WHERE r.ev_class=c.oid)
		AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_policy p WHERE p.polrelid=c.oid)
		AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_trigger t WHERE t.tgrelid=c.oid AND NOT t.tgisinternal)
	ORDER BY c.relname,a.attnum LIMIT 25001`

func addPostgresMigrationProofs(ctx context.Context, tx *sql.Tx, schema string, snapshot *catalogSnapshot) error {
	tables := make(map[string]*catalogTable, len(snapshot.Tables))
	for i := range snapshot.Tables {
		table := &snapshot.Tables[i]
		if table.Object.Kind == "table" && len(table.Limitations) == 0 {
			tables[table.Object.Name] = table
		}
	}
	if len(tables) == 0 {
		return nil
	}
	rows, err := tx.QueryContext(ctx, postgresAppendProofs, schema)
	if err != nil {
		return err
	}
	defer rows.Close()
	tableProperties := make(map[string]string, len(tables))
	for count := 0; rows.Next(); count++ {
		if count == catalogRecordLimit {
			return errors.New("The schema migration metadata exceeds the snapshot limit.")
		}
		var tableName, properties, declaration string
		var fieldName, addType, defaultExpression, notNullConstraint sql.NullString
		if err := rows.Scan(&tableName, &properties, &fieldName, &declaration, &addType, &defaultExpression, &notNullConstraint); err != nil {
			return err
		}
		table := tables[tableName]
		if table == nil {
			continue
		}
		if table.MigrationAppend == nil {
			tableProperties[tableName] = properties
			table.MigrationAppend = &migrationAppendProof{Columns: []migrationAppendColumn{}}
			if snapshot.MigrationRelationNames != nil {
				nonIndexes := make(map[string]string, len(table.Facets))
				for name, digest := range table.Facets {
					if !strings.HasPrefix(name, "index ") {
						nonIndexes[name] = digest
					}
				}
				structure, err := postgresMigrationStructure(properties, nonIndexes)
				if err != nil {
					return err
				}
				table.MigrationIndexes = &migrationIndexesProof{Structure: structure, Indexes: []migrationIndex{}}
			}
		}
		if !fieldName.Valid {
			continue
		}
		columns := &table.MigrationAppend.Columns
		position := len(*columns)
		if position >= len(table.Columns) || table.Columns[position].Name != fieldName.String {
			return errors.New("The schema migration column order does not match the native catalog.")
		}
		column := table.Columns[position]
		digest, err := migrationHash(struct {
			Column      catalogColumn
			Declaration string
		}{column, declaration})
		if err != nil {
			return err
		}
		proof := migrationAppendColumn{Name: fieldName.String, Declaration: digest, AddType: addType.String}
		if !column.Nullable {
			proof.AddType = ""
			if column.PrimaryKey == 0 && column.Default != nil && *column.Default == defaultExpression.String && defaultExpression.Valid {
				if value := postgresAppendSignedDefault(defaultExpression.String, addType.String); value != "" {
					_, hasFacet := table.Facets["constraint "+notNullConstraint.String]
					if !notNullConstraint.Valid || hasFacet {
						proof.AddType, proof.AddDefault, proof.AddDefaultConstraint = addType.String, value, notNullConstraint.String
					}
				}
			}
		}
		*columns = append(*columns, proof)
	}
	if err := rows.Err(); err != nil {
		return err
	}
	if err := rows.Close(); err != nil {
		return err
	}
	for name, table := range tables {
		proof := table.MigrationAppend
		if proof == nil {
			continue
		}
		if len(proof.Columns) != len(table.Columns) {
			return errors.New("The schema migration proof does not cover the native catalog columns.")
		}
		var facets map[string]string
		for _, column := range proof.Columns {
			if column.AddDefaultConstraint != "" {
				if facets == nil {
					facets = maps.Clone(table.Facets)
				}
				delete(facets, "constraint "+column.AddDefaultConstraint)
			}
		}
		if facets == nil {
			facets = table.Facets
		}
		proof.Structure, err = postgresMigrationStructure(tableProperties[name], facets)
		if err != nil {
			return err
		}
	}
	if snapshot.MigrationRelationNames != nil {
		return addPostgresMigrationIndexes(ctx, tx, schema, snapshot, tables)
	}
	return nil
}

func postgresMigrationStructure(properties string, facets map[string]string) (string, error) {
	return migrationHash(struct {
		Properties string
		Facets     map[string]string
	}{properties, facets})
}
