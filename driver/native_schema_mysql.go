package main

import (
	"context"
	"crypto/sha256"
	"database/sql"
	"errors"
	"fmt"
	"slices"
	"strings"

	mysql "github.com/go-sql-driver/mysql"
)

func mysqlNativeIndexFields(present map[string]bool) string {
	indexFields := "s.COLUMN_NAME,s.SUB_PART,s.COLLATION,s.INDEX_TYPE,s.NON_UNIQUE,s.INDEX_COMMENT"
	for _, name := range []string{"IS_VISIBLE", "EXPRESSION", "IGNORED"} {
		if present["STATISTICS."+name] {
			indexFields += ",s." + name
		}
	}
	return indexFields
}

func mysqlNativeCatalogQueries(present map[string]bool, singleTable bool) catalogQueries {
	table := func(column string) string {
		if singleTable {
			return " AND " + column + "=? AND BINARY " + column + "=BINARY ?"
		}
		return ""
	}
	return catalogQueries{
		columns: `SELECT c.TABLE_SCHEMA,c.TABLE_NAME,c.COLUMN_NAME,c.COLUMN_TYPE,c.IS_NULLABLE='YES',c.COLUMN_DEFAULT,
			COALESCE(k.SEQ_IN_INDEX,0),JSON_ARRAY(c.EXTRA,c.GENERATION_EXPRESSION,c.COLLATION_NAME)
			FROM INFORMATION_SCHEMA.COLUMNS c LEFT JOIN INFORMATION_SCHEMA.STATISTICS k
			ON k.TABLE_SCHEMA=c.TABLE_SCHEMA AND k.TABLE_NAME=c.TABLE_NAME AND k.COLUMN_NAME=c.COLUMN_NAME AND k.INDEX_NAME='PRIMARY'
			AND BINARY k.TABLE_SCHEMA=BINARY c.TABLE_SCHEMA AND BINARY k.TABLE_NAME=BINARY c.TABLE_NAME
			AND BINARY k.COLUMN_NAME=BINARY c.COLUMN_NAME
			WHERE c.TABLE_SCHEMA=DATABASE() AND BINARY c.TABLE_SCHEMA=BINARY ?` + table("c.TABLE_NAME") + `
			ORDER BY BINARY c.TABLE_NAME,c.ORDINAL_POSITION`,
		foreignKeys: `SELECT k.TABLE_SCHEMA,k.TABLE_NAME,k.CONSTRAINT_NAME,k.CONSTRAINT_NAME,
			k.REFERENCED_TABLE_SCHEMA,k.REFERENCED_TABLE_NAME,k.COLUMN_NAME,k.REFERENCED_COLUMN_NAME,
			r.UPDATE_RULE,r.DELETE_RULE,r.MATCH_OPTION
			FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE k JOIN INFORMATION_SCHEMA.REFERENTIAL_CONSTRAINTS r
			ON k.CONSTRAINT_SCHEMA=r.CONSTRAINT_SCHEMA AND k.CONSTRAINT_NAME=r.CONSTRAINT_NAME AND k.TABLE_NAME=r.TABLE_NAME
			AND BINARY k.CONSTRAINT_SCHEMA=BINARY r.CONSTRAINT_SCHEMA AND BINARY k.CONSTRAINT_NAME=BINARY r.CONSTRAINT_NAME
			AND BINARY k.TABLE_NAME=BINARY r.TABLE_NAME
			JOIN INFORMATION_SCHEMA.TABLES p ON p.TABLE_SCHEMA=k.REFERENCED_TABLE_SCHEMA AND p.TABLE_NAME=k.REFERENCED_TABLE_NAME
			AND BINARY p.TABLE_SCHEMA=BINARY k.REFERENCED_TABLE_SCHEMA AND BINARY p.TABLE_NAME=BINARY k.REFERENCED_TABLE_NAME
			WHERE k.TABLE_SCHEMA=DATABASE() AND BINARY k.TABLE_SCHEMA=BINARY ?` + table("k.TABLE_NAME") + `
			AND BINARY p.TABLE_SCHEMA=BINARY k.TABLE_SCHEMA
			ORDER BY BINARY k.TABLE_NAME,BINARY k.CONSTRAINT_NAME,k.ORDINAL_POSITION`,
		facets: []string{
			`SELECT v.TABLE_SCHEMA,v.TABLE_NAME,'object definition',
				IF(NULLIF(v.VIEW_DEFINITION,'') IS NULL,NULL,
					JSON_ARRAY(v.VIEW_DEFINITION,v.CHECK_OPTION,v.SECURITY_TYPE,v.DEFINER,v.CHARACTER_SET_CLIENT,v.COLLATION_CONNECTION))
				FROM INFORMATION_SCHEMA.VIEWS v WHERE v.TABLE_SCHEMA=DATABASE() AND BINARY v.TABLE_SCHEMA=BINARY ?` + table("v.TABLE_NAME"),
			`SELECT s.TABLE_SCHEMA,s.TABLE_NAME,CONCAT('index ',JSON_ARRAY(s.INDEX_NAME,s.SEQ_IN_INDEX)),JSON_ARRAY(` + mysqlNativeIndexFields(present) + `)
				FROM INFORMATION_SCHEMA.STATISTICS s WHERE s.TABLE_SCHEMA=DATABASE() AND BINARY s.TABLE_SCHEMA=BINARY ?` + table("s.TABLE_NAME"),
			`SELECT EVENT_OBJECT_SCHEMA,EVENT_OBJECT_TABLE,CONCAT('trigger ',TRIGGER_NAME),
				JSON_ARRAY(ACTION_ORDER,ACTION_TIMING,EVENT_MANIPULATION,ACTION_STATEMENT,SQL_MODE,DEFINER)
				FROM INFORMATION_SCHEMA.TRIGGERS WHERE EVENT_OBJECT_SCHEMA=DATABASE() AND BINARY EVENT_OBJECT_SCHEMA=BINARY ?` + table("EVENT_OBJECT_TABLE"),
		},
	}
}

type mysqlNativeGrants struct {
	schema map[string]bool
	tables map[string]map[string]bool
}

func (grants mysqlNativeGrants) has(table, privilege string) bool {
	return grants.schema[privilege] || grants.tables[table][privilege]
}

func readMySQLNativeGrants(ctx context.Context, tx queryer, schema string, migration bool) (mysqlNativeGrants, error) {
	const grantee = `CONCAT(QUOTE(LEFT(CURRENT_USER(),CHAR_LENGTH(CURRENT_USER())-
		CHAR_LENGTH(SUBSTRING_INDEX(CURRENT_USER(),'@',-1))-1)), '@', QUOTE(SUBSTRING_INDEX(CURRENT_USER(),'@',-1)))`
	const match = ` CASE @@lower_case_table_names WHEN 0 THEN BINARY TABLE_SCHEMA=BINARY ?
		ELSE BINARY LOWER(CONVERT(TABLE_SCHEMA USING utf8mb4))=BINARY LOWER(CONVERT(? USING utf8mb4)) END
		AND BINARY GRANTEE=BINARY ` + grantee
	privileges := " AND PRIVILEGE_TYPE IN ('SELECT','TRIGGER')"
	if migration {
		privileges = " AND PRIVILEGE_TYPE IN ('SELECT','TRIGGER','ALTER','LOCK TABLES')"
	}
	rows, err := tx.QueryContext(ctx, `SELECT NULL,PRIVILEGE_TYPE FROM INFORMATION_SCHEMA.SCHEMA_PRIVILEGES WHERE`+match+privileges+
		` UNION ALL SELECT TABLE_NAME,PRIVILEGE_TYPE FROM INFORMATION_SCHEMA.TABLE_PRIVILEGES WHERE`+match+privileges+
		` LIMIT 25001`, schema, schema, schema, schema)
	if err != nil {
		return mysqlNativeGrants{}, err
	}
	defer rows.Close()
	grants := mysqlNativeGrants{schema: map[string]bool{}, tables: map[string]map[string]bool{}}
	for record := 0; rows.Next(); record++ {
		if record == catalogRecordLimit {
			return mysqlNativeGrants{}, errors.New("The schema grant metadata exceeds the verification limit.")
		}
		var table sql.NullString
		var privilege string
		if err := rows.Scan(&table, &privilege); err != nil {
			return mysqlNativeGrants{}, err
		}
		if !table.Valid {
			grants.schema[privilege] = true
			continue
		}
		if grants.tables[table.String] == nil {
			grants.tables[table.String] = map[string]bool{}
		}
		grants.tables[table.String][privilege] = true
	}
	return grants, rows.Err()
}

func readMySQLNativeSchema(ctx context.Context, tx *sql.Tx, schema string, objects []object) (*catalogSnapshot, bool, error) {
	grants, err := readMySQLNativeGrants(ctx, tx, schema, false)
	if err != nil {
		return nil, false, err
	}
	present, err := mysqlCatalogFields(ctx, tx)
	if err != nil {
		return nil, false, err
	}
	snapshot, err := collectSchemaSnapshot(ctx, tx, "mysql", objects, mysqlNativeCatalogQueries(present, false), func(statement string) (string, []any) {
		return statement, []any{schema}
	})
	if err != nil {
		return nil, false, err
	}
	ansiQuotes, escape, err := mysqlCatalogDDLMode(ctx, tx)
	if err != nil {
		return nil, false, err
	}
	dialect, err := mysqlMigrationDialect(ctx, tx)
	if err != nil {
		return nil, false, err
	}
	budget := catalogByteLimit
	complete := grants.schema["SELECT"]
	indexProof := complete && (present["STATISTICS.IS_VISIBLE"] || present["STATISTICS.IGNORED"])
	visible := make(map[string]bool, len(objects))
	for _, item := range objects {
		visible[item.Name] = true
	}
	for i := range snapshot.Tables {
		table := &snapshot.Tables[i]
		if table.Object.Kind == "view" {
			if table.Facets["object definition"] == "" {
				delete(table.Facets, "object definition")
				markCatalogLimited(table, "definitions")
			}
			verifyNativeMySQLViewColumns(ctx, tx, grants, table)
			continue
		}
		if !grants.has(table.Object.Name, "TRIGGER") {
			markCatalogLimited(table, "triggers")
		}
		if err := verifyNativeMySQLTable(ctx, tx, grants, table, visible, ansiQuotes, escape, dialect, &budget, indexProof); err != nil {
			return nil, false, err
		}
	}
	if indexProof {
		if err := mysqlVerifyMigrationIndexKeys(ctx, tx, schema, snapshot, present); err != nil {
			if !mysqlNativeMetadataDenied(err) {
				return nil, false, err
			}
			dropMigrationIndexes(snapshot)
		}
	}
	return snapshot, complete, nil
}

func verifyNativeMySQLViewColumns(ctx context.Context, tx *sql.Tx, grants mysqlNativeGrants, table *catalogTable) {
	if grants.has(table.Object.Name, "SELECT") && len(table.Columns) > 0 {
		return
	}
	names, err := mysqlCompareColumnNames(ctx, tx, table.Object)
	if err != nil || len(names) == 0 || !catalogColumnsMatch(names, table.Columns) {
		markCatalogLimited(table, "columns")
	}
}

func catalogColumnsMatch(names []string, columns []catalogColumn) bool {
	return slices.EqualFunc(names, columns, func(name string, field catalogColumn) bool { return name == field.Name })
}

func verifyNativeMySQLTable(ctx context.Context, tx mysqlCatalogSession, grants mysqlNativeGrants, table *catalogTable, visible map[string]bool, ansiQuotes, escape bool, dialect string, budget *int, indexProof bool) error {
	item := table.Object
	definition, err := mysqlCatalogCreateTable(ctx, tx, item)
	if err != nil && !mysqlNativeMetadataDenied(err) {
		return err
	}
	*budget -= len(definition)
	if *budget < 0 {
		return errors.New("The table definitions exceed the native schema verification limit.")
	}
	normalized, valid := mysqlSchemaWithoutAutoIncrement(definition, ansiQuotes, escape)
	keys, names := mysqlCreateTableFields(definition, ansiQuotes, escape)
	if !valid || names == nil {
		markCatalogLimited(table, "definitions")
		markCatalogLimited(table, "foreign_keys")
		table.ForeignKeys = []catalogForeignKey{}
		if !grants.has(item.Name, "SELECT") || len(table.Columns) == 0 {
			markCatalogLimited(table, "columns")
			markCatalogLimited(table, "indexes")
		}
		return nil
	}
	hash := sha256.Sum256([]byte(normalized))
	table.Facets["object definition"] = fmt.Sprintf("%x", hash)
	if !catalogColumnsMatch(names, table.Columns) {
		markCatalogLimited(table, "columns")
		markCatalogLimited(table, "indexes")
	} else if strings.Contains(definition, "PRIMARY KEY") {
		primary, err := mysqlReadExactPrimaryKey(ctx, tx, item)
		if err != nil && !mysqlNativeMetadataDenied(err) {
			return err
		}
		if err != nil || !setNativeMySQLPrimaryOrdinals(table.Columns, primary) {
			markCatalogLimited(table, "columns")
		}
	}

	complete := len(keys) == len(table.ForeignKeys)
	table.ForeignKeys = slices.DeleteFunc(table.ForeignKeys, func(fk catalogForeignKey) bool {
		count, declared := keys[fk.Name]
		unverified := !declared || count != len(fk.Columns) || fk.TargetSchema != item.Schema || !visible[fk.TargetName]
		complete = complete && !unverified
		return unverified
	})
	if !complete {
		markCatalogLimited(table, "foreign_keys")
	}
	if dialect != "" && len(table.Limitations) == 0 {
		table.MigrationAppend, err = mysqlAppendProof(table, normalized, dialect, ansiQuotes, escape)
		if err == nil && indexProof && table.MigrationAppend != nil {
			table.MigrationIndexes, err = mysqlMigrationIndexProof(table, normalized, dialect, ansiQuotes, escape)
		}
	}
	return err
}

func mysqlNativeMetadataDenied(err error) bool {
	var denied *mysql.MySQLError
	return errors.As(err, &denied) && (denied.Number == 1142 || denied.Number == 1143)
}

func setNativeMySQLPrimaryOrdinals(columns []catalogColumn, primary []string) bool {
	ordinals := make(map[string]int, len(primary))
	for i, name := range primary {
		ordinals[name] = i + 1
	}
	for i := range columns {
		columns[i].PrimaryKey = ordinals[columns[i].Name]
		delete(ordinals, columns[i].Name)
	}
	return len(ordinals) == 0
}
