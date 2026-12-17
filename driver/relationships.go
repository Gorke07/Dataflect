package main

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
)

const relationshipMappingLimit = 1000
const relationshipByteLimit = 256 * 1024
const omittedRelationship = -1

var errIncompleteRelationship = errors.New("The database returned an incomplete foreign-key mapping for the selected object.")

func readObjectRelationships(ctx context.Context, db *sql.DB, engine string, item object) (*catalogSnapshot, error) {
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
		if _, err := tx.ExecContext(ctx, "SET LOCAL search_path TO pg_catalog"); err != nil {
			return nil, err
		}
	}

	if err := requireVisibleCatalogObject(ctx, tx, engine, item); err != nil {
		return nil, err
	}

	snapshot := &catalogSnapshot{Engine: engine}
	tableIndexes := make(map[catalogKey]int)
	addTable := func(peer object) int {
		key := catalogKey{schema: peer.Schema, name: peer.Name}
		if index, exists := tableIndexes[key]; exists {
			return index
		}
		index := len(snapshot.Tables)
		tableIndexes[key] = index
		snapshot.Tables = append(snapshot.Tables, catalogTable{
			Object: peer, Columns: []catalogColumn{}, Facets: map[string]string{}, ForeignKeys: []catalogForeignKey{},
		})
		return index
	}
	addTable(item)
	if item.Kind == "view" || item.Kind == "materialized view" {
		return checkedRelationshipSnapshot(snapshot)
	}

	rows, err := relationshipRows(ctx, tx, engine, item)
	if err != nil {
		return nil, err
	}
	defer rows.Close()
	type fkID struct {
		source catalogKey
		id     string
	}
	keyIndexes := make(map[fkID]int)
	mappingCount, metadataBytes := 0, len(item.Schema)+len(item.Name)+len(item.Kind)
	for rows.Next() {
		mappingCount++
		if mappingCount > relationshipMappingLimit {
			return nil, fmt.Errorf("Relationship inspection supports up to %d foreign-key column mappings.", relationshipMappingLimit)
		}
		var source object
		var id string
		var fk catalogForeignKey
		var pair catalogColumnPair
		var onUpdate, onDelete, match sql.NullString
		var targetKind sql.NullString
		var ordinal int
		if err := rows.Scan(&source.Schema, &source.Name, &source.Kind, &id, &fk.Name, &fk.TargetSchema, &fk.TargetName,
			&pair.From, &pair.To, &onUpdate, &onDelete, &match, &targetKind, &ordinal); err != nil {
			return nil, err
		}
		fk.OnUpdate, fk.OnDelete, fk.Match = onUpdate.String, onDelete.String, match.String
		metadataBytes += len(source.Schema) + len(source.Name) + len(source.Kind) + len(id) + len(fk.Name) +
			len(fk.TargetSchema) + len(fk.TargetName) + len(pair.From) + len(fk.OnUpdate) + len(fk.OnDelete) +
			len(fk.Match) + len(targetKind.String)
		if pair.To != nil {
			metadataBytes += len(*pair.To)
		}
		if metadataBytes > relationshipByteLimit {
			return nil, relationshipSizeError()
		}
		key := fkID{source: catalogKey{schema: source.Schema, name: source.Name}, id: id}
		index, exists := keyIndexes[key]
		if !onUpdate.Valid || !onDelete.Valid || !match.Valid {
			if engine != "mysql" || exists && index != omittedRelationship {
				return nil, errIncompleteRelationship
			}
			// Some MySQL-compatible servers disclose the column row without
			// disclosing its constraint. Do not include either edge or peer.
			snapshot.RelationshipsLimited = true
			keyIndexes[key] = omittedRelationship
			continue
		}
		if exists && index == omittedRelationship {
			return nil, errIncompleteRelationship
		}
		if targetKind.Valid {
			addTable(object{Schema: fk.TargetSchema, Name: fk.TargetName, Kind: targetKind.String})
		}
		sourceIndex := addTable(source)
		table := &snapshot.Tables[sourceIndex]
		if !exists {
			index = len(table.ForeignKeys)
			keyIndexes[key] = index
			table.ForeignKeys = append(table.ForeignKeys, fk)
		}
		pairs := &table.ForeignKeys[index].Columns
		if ordinal != len(*pairs)+1 {
			return nil, errIncompleteRelationship
		}
		*pairs = append(*pairs, pair)
	}
	if err := rows.Err(); err != nil {
		return nil, err
	}
	if err := rows.Close(); err != nil {
		return nil, err
	}
	if engine == "mysql" {
		if err := verifyMySQLRelationshipMappings(ctx, tx, snapshot.Tables); err != nil {
			return nil, err
		}
	}
	return checkedRelationshipSnapshot(snapshot)
}

func checkedRelationshipSnapshot(snapshot *catalogSnapshot) (*catalogSnapshot, error) {
	encoded, err := json.Marshal(snapshot)
	if err != nil {
		return nil, err
	}
	if len(encoded) > relationshipByteLimit {
		return nil, relationshipSizeError()
	}
	return snapshot, nil
}

func relationshipSizeError() error {
	return errors.New("The selected object's relationship metadata exceeds 256 KiB.")
}

func relationshipRows(ctx context.Context, tx *sql.Tx, engine string, item object) (*sql.Rows, error) {
	limit := fmt.Sprintf(" LIMIT %d", relationshipMappingLimit+1)
	switch engine {
	case "sqlite":
		return tx.QueryContext(ctx, sqliteRelationships+limit, item.Name, item.Name)
	case "postgres":
		return tx.QueryContext(ctx, postgresRelationships+limit, item.Schema, item.Name)
	case "mysql":
		return tx.QueryContext(ctx, mysqlRelationships+limit, item.Schema, item.Name, item.Schema, item.Name)
	default:
		return nil, errors.New("Unknown relationship inspection engine.")
	}
}

const sqliteRelationships = `SELECT '',s.name,'table',CAST(f.id AS TEXT),'','',COALESCE(p.name,f.[table]),f.[from],
	COALESCE(f.[to], CASE WHEN p.name IS NOT NULL THEN (
		SELECT x.name FROM pragma_table_xinfo(p.name,'main') x WHERE x.pk=f.seq+1
	) END),f.on_update,f.on_delete,f.[match],p.type,f.seq+1
	FROM main.sqlite_schema s CROSS JOIN pragma_foreign_key_list(s.name,'main') f
	LEFT JOIN main.sqlite_schema p ON p.name=f.[table] COLLATE NOCASE AND p.type='table' AND p.name NOT GLOB 'sqlite_*'
	WHERE s.type='table' AND s.name NOT GLOB 'sqlite_*' AND (s.name=? OR f.[table]=? COLLATE NOCASE)
	ORDER BY s.name,f.id,f.seq`

const postgresRelationships = `SELECT n.nspname,c.relname,'table',f.oid::text,f.conname,pn.nspname,p.relname,ca.attname,pa.attname,
	CASE f.confupdtype WHEN 'a' THEN 'NO ACTION' WHEN 'r' THEN 'RESTRICT' WHEN 'c' THEN 'CASCADE' WHEN 'n' THEN 'SET NULL' WHEN 'd' THEN 'SET DEFAULT' END,
	CASE f.confdeltype WHEN 'a' THEN 'NO ACTION' WHEN 'r' THEN 'RESTRICT' WHEN 'c' THEN 'CASCADE' WHEN 'n' THEN 'SET NULL' WHEN 'd' THEN 'SET DEFAULT' END,
	CASE f.confmatchtype WHEN 'f' THEN 'FULL' WHEN 'p' THEN 'PARTIAL' ELSE 'SIMPLE' END,
	'table',k.pos
	FROM pg_catalog.pg_constraint f
	JOIN pg_catalog.pg_class c ON c.oid=f.conrelid
	JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
	JOIN pg_catalog.pg_class p ON p.oid=f.confrelid
	JOIN pg_catalog.pg_namespace pn ON pn.oid=p.relnamespace
	CROSS JOIN LATERAL pg_catalog.generate_subscripts(f.conkey,1) k(pos)
	JOIN pg_catalog.pg_attribute ca ON ca.attrelid=c.oid AND ca.attnum=f.conkey[k.pos]
	JOIN pg_catalog.pg_attribute pa ON pa.attrelid=p.oid AND pa.attnum=f.confkey[k.pos]
	WHERE f.contype='f' AND ` + postgresVisible + `
		AND p.relkind IN ('r','p') AND left(pn.nspname,3)<>'pg_' AND pn.nspname<>'information_schema'
		AND has_schema_privilege(pn.oid,'USAGE') AND has_table_privilege(p.oid,'SELECT')
		AND ((n.nspname=$1 AND c.relname=$2) OR (pn.nspname=$1 AND p.relname=$2))
	ORDER BY n.nspname,c.relname,f.conname,f.oid,k.pos`

const mysqlRelationships = `SELECT k.TABLE_SCHEMA,k.TABLE_NAME,'table',k.CONSTRAINT_NAME,k.CONSTRAINT_NAME,
	p.TABLE_SCHEMA,p.TABLE_NAME,
	k.COLUMN_NAME,k.REFERENCED_COLUMN_NAME,r.UPDATE_RULE,r.DELETE_RULE,r.MATCH_OPTION,
	'table',k.ORDINAL_POSITION
	FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE k
	JOIN INFORMATION_SCHEMA.TABLES s ON s.TABLE_SCHEMA=k.TABLE_SCHEMA AND s.TABLE_NAME=k.TABLE_NAME
		AND BINARY s.TABLE_SCHEMA=BINARY k.TABLE_SCHEMA AND BINARY s.TABLE_NAME=BINARY k.TABLE_NAME
	JOIN INFORMATION_SCHEMA.TABLES p ON p.TABLE_SCHEMA=k.REFERENCED_TABLE_SCHEMA AND p.TABLE_NAME=k.REFERENCED_TABLE_NAME
		AND BINARY p.TABLE_SCHEMA=BINARY k.REFERENCED_TABLE_SCHEMA AND BINARY p.TABLE_NAME=BINARY k.REFERENCED_TABLE_NAME
		AND p.TABLE_SCHEMA=DATABASE() AND BINARY p.TABLE_SCHEMA=BINARY k.TABLE_SCHEMA
		AND p.TABLE_TYPE IN ('BASE TABLE','SYSTEM VERSIONED')
	LEFT JOIN INFORMATION_SCHEMA.REFERENTIAL_CONSTRAINTS r
	ON r.CONSTRAINT_SCHEMA=k.CONSTRAINT_SCHEMA AND r.CONSTRAINT_NAME=k.CONSTRAINT_NAME AND r.TABLE_NAME=k.TABLE_NAME
		AND BINARY r.CONSTRAINT_SCHEMA=BINARY k.CONSTRAINT_SCHEMA AND BINARY r.TABLE_NAME=BINARY k.TABLE_NAME
		AND BINARY r.CONSTRAINT_NAME=BINARY k.CONSTRAINT_NAME
		AND BINARY r.UNIQUE_CONSTRAINT_SCHEMA=BINARY p.TABLE_SCHEMA AND BINARY r.REFERENCED_TABLE_NAME=BINARY p.TABLE_NAME
	WHERE k.TABLE_SCHEMA=DATABASE() AND k.REFERENCED_TABLE_NAME IS NOT NULL
		AND ((BINARY k.TABLE_SCHEMA=BINARY ? AND BINARY k.TABLE_NAME=BINARY ?)
			OR (BINARY p.TABLE_SCHEMA=BINARY ? AND BINARY p.TABLE_NAME=BINARY ?))
	ORDER BY k.TABLE_SCHEMA,k.TABLE_NAME,k.CONSTRAINT_NAME,k.ORDINAL_POSITION`
