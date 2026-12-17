package main

import (
	"context"
	"database/sql"
	"slices"
	"strings"
)

func nativeDataLayout(ctx context.Context, tx *sql.Tx, config source, item object, columns []nativeDataColumn) (string, error) {
	var physical sql.NullString
	var definition string
	if config.Engine == "postgres" {
		// The catalog snapshot holds an ACCESS SHARE lock. The writer
		// takes its stronger lock before evaluating the same proof.
		const shape = `pg_catalog.jsonb_build_array(
			c.relpersistence,c.relrowsecurity,c.relforcerowsecurity,
			(SELECT pg_catalog.jsonb_agg(pg_catalog.jsonb_build_array(a.attnum,a.attname,a.atttypid,
				a.atttypmod,a.attcollation,a.attidentity,a.attgenerated,a.attnotnull,
				pg_catalog.pg_get_expr(d.adbin,d.adrelid)) ORDER BY a.attnum)
				FROM pg_catalog.pg_attribute a LEFT JOIN pg_catalog.pg_attrdef d
					ON d.adrelid=a.attrelid AND d.adnum=a.attnum
				WHERE a.attrelid=c.oid AND a.attnum>0 AND NOT a.attisdropped),
			(SELECT pg_catalog.jsonb_agg(pg_catalog.jsonb_build_array(f.oid,
				pg_catalog.pg_get_constraintdef(f.oid),f.condeferrable,f.condeferred,f.convalidated) ORDER BY f.oid)
				FROM pg_catalog.pg_constraint f WHERE f.conrelid=c.oid OR f.confrelid=c.oid),
			(SELECT pg_catalog.jsonb_agg(pg_catalog.jsonb_build_array(i.indexrelid,
				pg_catalog.pg_get_indexdef(i.indexrelid),i.indisvalid,i.indisready) ORDER BY i.indexrelid)
				FROM pg_catalog.pg_index i WHERE i.indrelid=c.oid),
			(SELECT pg_catalog.jsonb_agg(pg_catalog.jsonb_build_array(t.oid,t.tgenabled,
				pg_catalog.pg_get_triggerdef(t.oid)) ORDER BY t.oid)
				FROM pg_catalog.pg_trigger t WHERE t.tgrelid=c.oid AND NOT t.tgisinternal)
		)::text`
		if err := tx.QueryRowContext(ctx, `SELECT c.oid::text,pg_catalog.left(`+shape+`,1048577)
			FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
			WHERE n.nspname=$1 AND c.relname=$2`, item.Schema, item.Name).Scan(&physical, &definition); err != nil {
			return "", err
		}
	} else {
		if err := tx.QueryRowContext(ctx, `SELECT CAST(CREATE_TIME AS CHAR) FROM INFORMATION_SCHEMA.TABLES
			WHERE TABLE_SCHEMA=? AND TABLE_NAME=? AND BINARY TABLE_SCHEMA=BINARY ? AND BINARY TABLE_NAME=BINARY ?`,
			item.Schema, item.Name, item.Schema, item.Name).Scan(&physical); err != nil {
			return "", err
		}
		ansiQuotes, escape, err := mysqlCatalogDDLMode(ctx, tx)
		if err != nil {
			return "", err
		}
		ddl, err := mysqlCatalogCreateTable(ctx, tx, item)
		if err != nil {
			return "", err
		}
		if len(ddl) > mysqlRelationshipDDLByteLimit {
			return "", &nativeDataIssue{"limit"}
		}
		var ok bool
		definition, ok = mysqlSchemaWithoutAutoIncrement(ddl, ansiQuotes, escape)
		if !ok {
			return "", &nativeDataIssue{"target_unavailable"}
		}
	}
	if len(definition) > 1<<20 {
		return "", &nativeDataIssue{"limit"}
	}
	endpoint := config.withoutCredentials()
	endpoint.ReadOnly = false
	return migrationHash(struct {
		Source     source
		Object     object
		Physical   sql.NullString
		Definition string
		Columns    []nativeDataColumn
	}{endpoint, item, physical, definition, columns})
}

func nativeDataColumnOrder(columns []nativeDataColumn) []int {
	order := make([]int, len(columns))
	for i := range order {
		order[i] = i
	}
	slices.SortFunc(order, func(a, b int) int { return strings.Compare(columns[a].Name, columns[b].Name) })
	return order
}

func nativeDataRowRevision(columns []nativeDataColumn, cells []nativeDataCell, order []int) string {
	// Name and digest pairs have unambiguous boundaries. Column ordering may
	// differ on independently created copies of the same logical table.
	var payload strings.Builder
	for _, i := range order {
		payload.WriteString(columns[i].Name)
		payload.WriteByte(0)
		payload.WriteString(cells[i].Digest)
	}
	return nativeDataDigest("row", []byte(payload.String()))
}
