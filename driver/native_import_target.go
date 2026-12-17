package main

import (
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"slices"
	"strings"
	"time"
)

type nativeImportTarget struct {
	identity      string
	columns       []column
	timestampZone *time.Location
}

func lockNativeImportTarget(ctx context.Context, tx *sql.Tx, req request) (nativeImportTarget, error) {
	apply := req.Operation == nativeImportApply
	item := req.Object
	if req.Source.Engine == "mysql" {
		return mysqlNativeImportTarget(ctx, tx, item, apply)
	}
	if err := requireVisibleCatalogObject(ctx, tx, "postgres", item); err != nil {
		return nativeImportTarget{}, err
	}
	lock := "ACCESS SHARE"
	if apply {
		// DDL and concurrent writers cannot change the reviewed structure
		// while inserting. ONLY avoids taking locks on inherited tables.
		lock = "SHARE ROW EXCLUSIVE"
	}
	if _, err := tx.ExecContext(ctx, "LOCK TABLE ONLY "+qualified("postgres", item)+" IN "+lock+" MODE"); err != nil {
		return nativeImportTarget{}, err
	}
	if err := requireVisibleCatalogObject(ctx, tx, "postgres", item); err != nil {
		return nativeImportTarget{}, err
	}
	if _, err := tx.ExecContext(ctx, "SET LOCAL search_path TO pg_catalog, "+quote("postgres", item.Schema)); err != nil {
		return nativeImportTarget{}, err
	}
	var identity string
	if err := tx.QueryRowContext(ctx, postgresNativeImportIdentity, item.Schema, item.Name).Scan(&identity); err != nil {
		return nativeImportTarget{}, err
	}
	if len(identity) > catalogByteLimit {
		return nativeImportTarget{}, errors.New("The destination definition exceeds the metadata limit.")
	}
	fields, err := listColumns(ctx, tx, "postgres", item)
	return nativeImportTarget{identity: identity, columns: fields}, err
}

func mysqlNativeImportTarget(ctx context.Context, tx *sql.Tx, item object, apply bool) (nativeImportTarget, error) {
	identity, err := mysqlNativeReviewIdentity(ctx, tx, item, apply)
	if err != nil {
		return nativeImportTarget{}, err
	}
	fields, err := mysqlNativeReviewColumns(ctx, tx, item)
	if err != nil {
		return nativeImportTarget{}, err
	}
	for i := range fields {
		switch strings.ToUpper(fields[i].Nullable) {
		case "YES":
			fields[i].Nullable = "Yes"
		case "NO":
			fields[i].Nullable = "No"
		default:
			return nativeImportTarget{}, errors.New("The destination returned invalid nullability metadata.")
		}
	}
	ansiQuotes, escape, err := mysqlCatalogDDLMode(ctx, tx)
	if err != nil {
		return nativeImportTarget{}, err
	}
	definition, err := mysqlCatalogCreateTable(ctx, tx, item)
	if err != nil || len(definition) > mysqlRelationshipDDLByteLimit {
		return nativeImportTarget{}, errors.New("The destination definition is unavailable.")
	}
	_, names := mysqlCreateTableFields(definition, ansiQuotes, escape)
	if len(names) == 0 || !slices.EqualFunc(names, fields, func(name string, field column) bool { return name == field.Name }) {
		return nativeImportTarget{}, errors.New("The destination column metadata is incomplete.")
	}
	var mode, zone, systemZone, charset string
	if err := tx.QueryRowContext(ctx, "SELECT @@session.sql_mode, @@session.time_zone, @@system_time_zone, @@session.character_set_connection").Scan(&mode, &zone, &systemZone, &charset); err != nil {
		return nativeImportTarget{}, err
	}
	for _, option := range strings.Split(mode, ",") {
		if option == "NO_FIELD_OPTIONS" || option == "NO_KEY_OPTIONS" || option == "NO_TABLE_OPTIONS" {
			return nativeImportTarget{}, errors.New("The destination metadata is incomplete in this SQL mode.")
		}
	}
	var created sql.NullString
	if err := tx.QueryRowContext(ctx, `SELECT CAST(CREATE_TIME AS CHAR) FROM INFORMATION_SCHEMA.TABLES
		WHERE TABLE_SCHEMA=? AND TABLE_NAME=? AND BINARY TABLE_SCHEMA=BINARY ? AND BINARY TABLE_NAME=BINARY ?`,
		item.Schema, item.Name, item.Schema, item.Name).Scan(&created); err != nil {
		return nativeImportTarget{}, err
	}
	details, err := json.Marshal([]string{identity, created.String, mode, zone, systemZone, charset})
	return nativeImportTarget{identity: string(details), columns: fields, timestampZone: mysqlFixedTransferZone(zone)}, err
}

const postgresNativeImportIdentity = `SELECT pg_catalog.jsonb_build_array(
	c.oid, pg_catalog.current_database(), c.reltype, c.relpersistence, c.reloptions, c.reltablespace, c.relreplident,
	pg_catalog.current_setting('TimeZone'), pg_catalog.current_setting('DateStyle'),
	pg_catalog.current_setting('server_encoding'),
	(SELECT pg_catalog.jsonb_agg(pg_catalog.jsonb_build_array(a.attnum,a.attname,a.atttypid,
		a.atttypmod,a.attcollation,a.attidentity,a.attgenerated,a.attnotnull,a.attstorage,
		pg_catalog.to_jsonb(a)->>'attcompression',a.attacl) ORDER BY a.attnum)
		FROM pg_catalog.pg_attribute a WHERE a.attrelid=c.oid AND a.attnum>0 AND NOT a.attisdropped),
	(SELECT pg_catalog.jsonb_agg(pg_catalog.jsonb_build_array(cn.conname,
		pg_catalog.pg_get_constraintdef(cn.oid,false),cn.condeferrable,cn.condeferred,cn.convalidated) ORDER BY cn.conname)
		FROM pg_catalog.pg_constraint cn WHERE cn.conrelid=c.oid),
	(SELECT pg_catalog.jsonb_agg(pg_catalog.jsonb_build_array(i.indexrelid,
		pg_catalog.pg_get_indexdef(i.indexrelid),i.indisvalid,i.indisready) ORDER BY i.indexrelid)
		FROM pg_catalog.pg_index i WHERE i.indrelid=c.oid)
	)::text
	FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
	JOIN pg_catalog.pg_am am ON am.oid=c.relam
	WHERE n.nspname::text COLLATE "C"=$1 AND c.relname::text COLLATE "C"=$2
		AND c.relkind='r' AND c.relpersistence='p' AND am.amname='heap' AND NOT c.relispartition AND c.reloftype=0
		AND NOT c.relrowsecurity AND NOT c.relforcerowsecurity
		AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_inherits i WHERE i.inhrelid=c.oid OR i.inhparent=c.oid)
		AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_trigger t WHERE t.tgrelid=c.oid AND NOT t.tgisinternal)
		AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_rewrite r WHERE r.ev_class=c.oid)
		AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_policy p WHERE p.polrelid=c.oid)
		AND NOT EXISTS (
			SELECT 1 FROM pg_catalog.pg_depend dep
			JOIN pg_catalog.pg_proc proc ON dep.refclassid='pg_catalog.pg_proc'::regclass AND proc.oid=dep.refobjid
			WHERE (
				dep.classid='pg_catalog.pg_attrdef'::regclass AND dep.objid IN (
					SELECT d.oid FROM pg_catalog.pg_attrdef d WHERE d.adrelid=c.oid)
				OR dep.classid='pg_catalog.pg_constraint'::regclass AND dep.objid IN (
					SELECT cn.oid FROM pg_catalog.pg_constraint cn WHERE cn.conrelid=c.oid)
				OR dep.classid='pg_catalog.pg_class'::regclass AND dep.objid IN (
					SELECT i.indexrelid FROM pg_catalog.pg_index i WHERE i.indrelid=c.oid)
			)
		)`
