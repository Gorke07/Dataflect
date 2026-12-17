package main

import (
	"context"
	"database/sql"
	"errors"
	"strings"

	"github.com/go-sql-driver/mysql"
)

func protectClassifiedRowEdits(ctx context.Context, tx *sql.Tx, req request) error {
	engine := req.Source.Engine
	item := req.Object
	var fields []column
	if engine == "postgres" {
		// The legacy PostgreSQL row planner only proves table identity.
		// Classified endpoints need a stronger write lock and reject custom
		// triggers, rewrites, nonordinary tables and unsafe dependencies.
		target := request{Operation: nativeImportApply, Source: req.Source, Object: item}
		locked, err := lockNativeImportTarget(ctx, tx, target)
		if err != nil {
			return errDatabasePolicyDenied
		}
		fields = locked.columns
		if err := protectClassifiedPostgresTarget(ctx, tx, item, fields); err != nil {
			return err
		}
	}
	var changed []string
	deletes := false
	for _, edit := range req.Changes {
		switch edit.Kind {
		case "", "update":
			changed = append(changed, edit.Column)
		case "delete":
			deletes = true
		}
	}
	if deletes {
		if engine == "mysql" {
			if err := proveClassifiedMySQLDelete(ctx, tx, item); err != nil {
				return err
			}
		} else if postgresHasMutatingDeleteCascades(ctx, tx, item) {
			return errDatabasePolicyDenied
		}
	}
	if len(changed) == 0 {
		return nil
	}
	if engine == "mysql" {
		var err error
		fields, err = mysqlNativeReviewColumns(ctx, tx, item)
		if err != nil {
			return errDatabasePolicyDenied
		}
	}
	projection := make([]nativeDataColumn, len(fields))
	for i, field := range fields {
		if field.Generated {
			return errDatabasePolicyDenied
		}
		projection[i].Name = field.Name
	}
	protected, err := nativeDataProtectedColumns(ctx, tx, engine, item, projection)
	if err != nil {
		return errDatabasePolicyDenied
	}
	for _, name := range changed {
		if protected[name] {
			return errDatabasePolicyDenied
		}
	}
	return nil
}

func protectClassifiedPostgresTarget(ctx context.Context, tx *sql.Tx, item object, fields []column) error {
	for _, field := range fields {
		if !nativeImportTypeSupported("postgres", field) {
			return errDatabasePolicyDenied
		}
	}
	var unsafe bool
	if err := tx.QueryRowContext(ctx, postgresNativeSQLWriteUnsafeOperators, item.Schema, item.Name).Scan(&unsafe); err != nil || unsafe {
		return errDatabasePolicyDenied
	}
	return nil
}

func postgresHasMutatingDeleteCascades(ctx context.Context, tx *sql.Tx, item object) bool {
	var unsafe bool
	err := tx.QueryRowContext(ctx, `SELECT EXISTS (
		SELECT 1 FROM pg_catalog.pg_constraint f
		JOIN pg_catalog.pg_class c ON c.oid=f.confrelid
		JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
		WHERE n.nspname=$1 AND c.relname=$2 AND f.contype='f' AND f.confdeltype NOT IN ('a','r')
	)`, item.Schema, item.Name).Scan(&unsafe)
	return err != nil || unsafe
}

func proveClassifiedMySQLDelete(ctx context.Context, tx *sql.Tx, item object) error {
	if !mysqlDeleteTopologyLockSupported(ctx, tx) {
		return errDatabasePolicyDenied
	}
	inbound, err := mysqlDeleteHasInboundForeignKey(ctx, tx, item)
	if err != nil || inbound {
		return errDatabasePolicyDenied
	}
	return nil
}

func mysqlDeleteTopologyLockSupported(ctx context.Context, tx *sql.Tx) bool {
	// Oracle MySQL fences incoming FK definitions under the target write lock.
	// MariaDB can add a cross-schema FK with foreign_key_checks=0 while that
	// transaction is active, even when the target is partitioned.
	flavor, err := mysqlBackupFlavor(ctx, tx)
	return err == nil && flavor == "mysql"
}

func mysqlDeleteHasInboundForeignKey(ctx context.Context, tx *sql.Tx, item object) (bool, error) {
	// I_S.REFERENTIAL_CONSTRAINTS and KEY_COLUMN_USAGE may hide cross-
	// database children. Only use permission-gated global InnoDB metadata.
	// Prove the dictionary can represent this table before trusting absence.
	if !portableMySQLDictionaryIdentifier(item.Schema) || !portableMySQLDictionaryIdentifier(item.Name) {
		return false, errors.New("The InnoDB dictionary cannot verify this table name.")
	}
	reader := func(tables, foreignKeys string) (bool, error) {
		name := item.Schema + "/" + item.Name
		// The dictionary can retain the exact physical spelling under
		// lower_case_table_names=2. Fold portable ASCII only on those servers
		// where names themselves are case insensitive.
		comparison := `CASE
			WHEN @@lower_case_table_names=0 THEN BINARY %s=BINARY ?
			WHEN @@lower_case_table_names IN (1,2) THEN BINARY LOWER(CONVERT(%s USING utf8mb4))=BINARY LOWER(CONVERT(? USING utf8mb4))
			ELSE FALSE END`
		tablesMatch := strings.ReplaceAll(comparison, "%s", "NAME")
		inboundMatch := strings.ReplaceAll(comparison, "%s", "REF_NAME")
		statement := "SELECT EXISTS (SELECT 1 FROM INFORMATION_SCHEMA." + tables + " WHERE " + tablesMatch +
			"), EXISTS (SELECT 1 FROM INFORMATION_SCHEMA." + foreignKeys + " WHERE " + inboundMatch + ")"
		var seen, inbound bool
		err := tx.QueryRowContext(ctx, statement, name, name, name, name).Scan(&seen, &inbound)
		if err != nil {
			return false, err
		}
		if !seen {
			return false, errors.New("The locked table is missing from the InnoDB dictionary.")
		}
		return inbound, nil
	}
	inbound, err := reader("INNODB_TABLES", "INNODB_FOREIGN")
	var serverError *mysql.MySQLError
	if errors.As(err, &serverError) && serverError.Number == 1109 {
		// MariaDB retains the INNODB_SYS_* catalog names. Permission
		// errors never fall back to less complete metadata.
		inbound, err = reader("INNODB_SYS_TABLES", "INNODB_SYS_FOREIGN")
	}
	return inbound, err
}

func portableMySQLDictionaryIdentifier(name string) bool {
	if name == "" {
		return false
	}
	for i := range len(name) {
		b := name[i]
		if !(b >= 'a' && b <= 'z' || b >= 'A' && b <= 'Z' || b >= '0' && b <= '9' || b == '_') {
			return false
		}
	}
	return true
}
