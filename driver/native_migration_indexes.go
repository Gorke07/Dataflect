package main

import (
	"context"
	"database/sql"
	"encoding/json"
)

type migrationIndexesProof struct {
	Structure   string            `json:"structure"`
	Indexes     []migrationIndex  `json:"indexes"`
	Definitions map[string]string `json:"definitions,omitzero"`
}

type migrationIndex struct {
	Name    string   `json:"name"`
	Columns []string `json:"columns"`
}

// All kinds of pg_class relations occupy the same namespace as index names.
// Include sequences and other non-browser objects in the collision inventory.
func postgresMigrationRelationNames(ctx context.Context, tx *sql.Tx, schema string) (*[]string, error) {
	rows, err := tx.QueryContext(ctx, `SELECT c.relname FROM pg_catalog.pg_class c
		JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
		WHERE n.nspname::text COLLATE pg_catalog."C"=$1
		ORDER BY c.relname::text COLLATE pg_catalog."C" LIMIT 25001`, schema)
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
		if len(names) == catalogRecordLimit || !validNativeSchemaName(name) ||
			(len(names) > 0 && names[len(names)-1] >= name) {
			return nil, rows.Err()
		}
		names = append(names, name)
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}
	return &names, nil
}

// indoption zero is the btree default (ASC, NULLS LAST). ordinality is
// one-based, but the pg_index oidvector and int2vector subscripts start at 0.
const postgresMigrationIndexes = `SELECT c.relname,ix.relname,keys.columns
	FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
	JOIN pg_catalog.pg_index i ON i.indrelid=c.oid
	JOIN pg_catalog.pg_class ix ON ix.oid=i.indexrelid AND ix.relnamespace=c.relnamespace
	JOIN pg_catalog.pg_am am ON am.oid=ix.relam AND am.amname='btree'
	JOIN LATERAL (
		SELECT count(*) AS matched,count(DISTINCT a.attnum) AS distinct_keys,
			pg_catalog.json_agg(a.attname ORDER BY k.pos)::text AS columns
		FROM pg_catalog.unnest(i.indkey) WITH ORDINALITY AS k(attnum,pos)
		JOIN pg_catalog.pg_attribute a ON a.attrelid=c.oid AND a.attnum=k.attnum
		JOIN pg_catalog.pg_attribute ia ON ia.attrelid=ix.oid AND ia.attnum=k.pos
		JOIN pg_catalog.pg_opclass op ON op.oid=i.indclass[(k.pos-1)::int]
		JOIN pg_catalog.pg_namespace opn ON opn.oid=op.opcnamespace
		WHERE a.attnum>0 AND NOT a.attisdropped AND a.attislocal
			AND op.opcmethod=ix.relam AND op.opcdefault AND op.opcintype=a.atttypid
			AND opn.nspname='pg_catalog' AND op.oid<16384
			AND i.indoption[(k.pos-1)::int]=0 AND i.indcollation[(k.pos-1)::int]=a.attcollation
			AND COALESCE(ia.attstattarget,-1)=-1
			AND NOT EXISTS (SELECT 1 FROM pg_catalog.unnest(ia.attoptions) AS setting
				WHERE pg_catalog.split_part(setting,'=',1)<>'pg_attver')
			AND pg_catalog.col_description(ix.oid,ia.attnum::int) IS NULL
	) AS keys ON keys.matched=i.indnkeyatts AND keys.distinct_keys=i.indnkeyatts
	WHERE n.nspname::text COLLATE pg_catalog."C"=$1 AND ` + postgresVisible + `
		AND c.relkind='r' AND ix.relkind='i' AND ix.relpersistence='p' AND NOT ix.relispartition
		AND NOT i.indisunique AND NOT i.indisprimary AND NOT i.indisexclusion AND i.indimmediate
		AND i.indisvalid AND i.indisready AND i.indislive
		AND NOT i.indisclustered AND NOT i.indisreplident
		AND i.indnkeyatts>0 AND i.indnkeyatts=i.indnatts
		AND i.indexprs IS NULL AND i.indpred IS NULL
		AND ix.reltablespace=0 AND ix.reloptions IS NULL
		AND pg_catalog.obj_description(ix.oid,'pg_class') IS NULL
		AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_constraint co WHERE co.conindid=ix.oid)
	ORDER BY c.relname::text COLLATE pg_catalog."C",ix.relname::text COLLATE pg_catalog."C" LIMIT 25001`

func addPostgresMigrationIndexes(
	ctx context.Context, tx *sql.Tx, schema string, snapshot *catalogSnapshot, tables map[string]*catalogTable,
) error {
	rows, err := tx.QueryContext(ctx, postgresMigrationIndexes, schema)
	if err != nil {
		return err
	}
	defer rows.Close()
	records := len(*snapshot.MigrationRelationNames)
	for count := 0; rows.Next(); count++ {
		if count == catalogRecordLimit {
			dropMigrationIndexes(snapshot)
			return rows.Err()
		}
		var tableName, name, columnsJSON string
		if err := rows.Scan(&tableName, &name, &columnsJSON); err != nil {
			return err
		}
		table := tables[tableName]
		if table == nil || table.MigrationIndexes == nil {
			continue
		}
		var columns []string
		if err := json.Unmarshal([]byte(columnsJSON), &columns); err != nil {
			return err
		}
		records += 1 + len(columns)
		if records > catalogRecordLimit {
			dropMigrationIndexes(snapshot)
			return rows.Err()
		}
		table.MigrationIndexes.Indexes = append(table.MigrationIndexes.Indexes, migrationIndex{Name: name, Columns: columns})
	}
	return rows.Err()
}

func dropMigrationIndexes(snapshot *catalogSnapshot) {
	snapshot.MigrationRelationNames = nil
	for i := range snapshot.Tables {
		snapshot.Tables[i].MigrationIndexes = nil
	}
}
