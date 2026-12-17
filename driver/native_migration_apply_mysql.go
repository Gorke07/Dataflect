package main

import (
	"context"
	"database/sql"
	"errors"
	"slices"
	"strings"

	mysql "github.com/go-sql-driver/mysql"
)

func validNativeMySQLMigration(req request) bool {
	input := req.NativeMigration
	if len(input.Steps) == 0 || len(input.Steps) > nativeMigrationStepLimit || req.Source.LocalPlaintext || input.Source.LocalPlaintext ||
		req.Source.SSHBastion != "" || input.Source.SSHBastion != "" {
		return false
	}
	first := input.Steps[0]
	if !validNativePostgresMigrationName(first.Table) || !validNativeTransferDigest(first.SourceWitness) ||
		!validNativeTransferDigest(first.TargetWitness) {
		return false
	}
	seen := make(map[string]struct{}, len(input.Steps))
	for _, step := range input.Steps {
		if step.Table != first.Table || step.SourceWitness != first.SourceWitness || step.TargetWitness != first.TargetWitness ||
			!validNativePostgresMigrationName(step.Column) || step.AddType != "int" || step.DataType != "int" || step.AddDefault != "" {
			return false
		}
		name := strings.ToLower(step.Column)
		if _, duplicate := seen[name]; duplicate {
			return false
		}
		seen[name] = struct{}{}
	}
	return true
}

type mysqlMigrationServer struct {
	Flavor, Version, ID string
	CaseMode            int
}

func nativeMySQLMigrationServer(ctx context.Context, session mysqlCatalogSession, target bool) (mysqlMigrationServer, error) {
	var server mysqlMigrationServer
	var comment string
	var readOnly, tableLocks bool
	if err := session.QueryRowContext(ctx, `SELECT VERSION(),@@version_comment,@@lower_case_table_names,
		@@global.read_only,@@session.innodb_table_locks`).
		Scan(&server.Version, &comment, &server.CaseMode, &readOnly, &tableLocks); err != nil {
		return server, err
	}
	server.Flavor = mysqlServerFlavor(server.Version, comment)
	version := mysqlBackupVersion(server.Version, server.Flavor)
	if server.CaseMode < 0 || server.CaseMode > 2 || target && (readOnly || !tableLocks) {
		return server, &nativeDataIssue{"unsupported_plan"}
	}
	switch {
	case server.Flavor == "mysql" && strings.HasPrefix(version, "8.4."):
		if err := session.QueryRowContext(ctx, "SELECT @@global.server_uuid").Scan(&server.ID); err != nil {
			return server, err
		}
	case server.Flavor == "mariadb" && strings.HasPrefix(version, "11.8."):
		var provider string
		if err := session.QueryRowContext(ctx, "SELECT @@global.server_uid,@@global.wsrep_provider").Scan(&server.ID, &provider); err != nil {
			return server, err
		}
		if provider != "none" {
			return server, &nativeDataIssue{"unsupported_plan"}
		}
	default:
		return server, &nativeDataIssue{"unsupported_plan"}
	}
	if server.ID == "" || len(server.ID) > 128 {
		return server, &nativeDataIssue{"unsupported_plan"}
	}
	return server, nil
}

func mysqlMigrationCatalogScope(ctx context.Context, session mysqlCatalogSession, item object) error {
	var kind, engine string
	err := session.QueryRowContext(ctx, `SELECT TABLE_TYPE,COALESCE(ENGINE,'')
		FROM INFORMATION_SCHEMA.TABLES WHERE TABLE_SCHEMA=? AND TABLE_NAME=?
		AND BINARY TABLE_SCHEMA=BINARY ? AND BINARY TABLE_NAME=BINARY ? AND `+mysqlCurrentSchema+
		` AND LOWER(TABLE_SCHEMA) NOT IN ('information_schema','mysql','performance_schema','sys')`,
		item.Schema, item.Name, item.Schema, item.Name).Scan(&kind, &engine)
	if errors.Is(err, sql.ErrNoRows) {
		return &nativeDataIssue{"stale"}
	}
	if err != nil {
		return err
	}
	if kind != "BASE TABLE" || engine != "InnoDB" {
		return &nativeDataIssue{"unsupported_plan"}
	}
	return nil
}

func mysqlMigrationTableProof(ctx context.Context, session mysqlCatalogSession, item object, server mysqlMigrationServer, target bool) (catalogTable, error) {
	grants, err := readMySQLNativeGrants(ctx, session, item.Schema, target)
	if err != nil {
		return catalogTable{}, err
	}
	if !grants.has(item.Name, "SELECT") || !grants.has(item.Name, "TRIGGER") ||
		target && (!grants.has(item.Name, "ALTER") || !grants.schema["LOCK TABLES"]) {
		return catalogTable{}, &nativeDataIssue{"requires_review_privileges"}
	}
	present := map[string]bool{
		"STATISTICS.IS_VISIBLE": server.Flavor == "mysql",
		"STATISTICS.EXPRESSION": server.Flavor == "mysql",
		"STATISTICS.IGNORED":    server.Flavor == "mariadb",
	}
	snapshot, err := collectSchemaSnapshot(ctx, session, "mysql", []object{item}, mysqlNativeCatalogQueries(present, true),
		func(statement string) (string, []any) { return statement, []any{item.Schema, item.Name, item.Name} })
	if err != nil {
		return catalogTable{}, err
	}
	ansiQuotes, escape, err := mysqlCatalogDDLMode(ctx, session)
	if err != nil {
		return catalogTable{}, err
	}
	dialect, err := mysqlMigrationDialect(ctx, session)
	if err != nil {
		return catalogTable{}, err
	}
	table := snapshot.Tables[0]
	limit := catalogByteLimit
	// Do not traverse outgoing FK dependencies while the destination is locked.
	if err := verifyNativeMySQLTable(ctx, session, grants, &table, nil, ansiQuotes, escape, dialect, &limit, false); err != nil {
		return catalogTable{}, err
	}
	if table.MigrationAppend == nil || len(table.ForeignKeys) != 0 {
		return catalogTable{}, &nativeDataIssue{"unsupported_plan"}
	}
	for facet := range table.Facets {
		if strings.HasPrefix(facet, "trigger ") {
			return catalogTable{}, &nativeDataIssue{"unsupported_plan"}
		}
	}
	return table, nil
}

func mysqlMigrationTableID(ctx context.Context, session mysqlCatalogSession, item object, server mysqlMigrationServer) (string, error) {
	dictionary := "INNODB_TABLES"
	if server.Flavor == "mariadb" {
		dictionary = "INNODB_SYS_TABLES"
	}
	// Dictionary names can be escaped on disk. Match only a unique server
	// spelling at the exact selected relation. An unknown encoding is refused.
	name := item.Schema + "/" + item.Name
	matching := "NAME=? AND BINARY NAME=BINARY ?"
	if server.CaseMode != 0 {
		matching = "(NAME=? OR NAME=LOWER(?)) AND BINARY LOWER(CONVERT(NAME USING utf8mb4))=BINARY ?"
	}
	args := []any{name, name}
	if server.CaseMode != 0 {
		args = []any{name, name, strings.ToLower(name)}
	}
	rows, err := session.QueryContext(ctx, "SELECT TABLE_ID FROM INFORMATION_SCHEMA."+dictionary+" WHERE "+matching+" LIMIT 2", args...)
	if err != nil {
		return "", err
	}
	defer rows.Close()
	var id string
	if rows.Next() {
		if err := rows.Scan(&id); err != nil {
			return "", err
		}
	}
	if rows.Next() || id == "" || id == "0" {
		if err := rows.Err(); err != nil {
			return "", err
		}
		return "", &nativeDataIssue{"unsupported_plan"}
	}
	return id, rows.Err()
}

func mysqlMigrationPlainDictionaryName(name string) bool {
	// A literal identifier containing an encoding escape such as @002d
	// can look like a different relation's on-disk dictionary name.
	for _, ch := range name {
		if ch != '_' && (ch < '0' || ch > '9') && (ch < 'A' || ch > 'Z') && (ch < 'a' || ch > 'z') {
			return false
		}
	}
	return name != ""
}

func enforceMySQLMigrationPolicy(req request) error {
	// Managed v2 may distinguish profile spellings that an engine resolves
	// to the same actual database. Authorize the canonical scope as well.
	if err := enforceDatabaseWritePolicy(req); err != nil {
		return err
	}
	if req.Source.Database != req.NativeMigration.TargetSchema {
		req.Source.Database = req.NativeMigration.TargetSchema
		return enforceDatabaseWritePolicy(req)
	}
	return nil
}

func mysqlMigrationFailure(err error, fallback string, submitted bool) error {
	var issue *nativeDataIssue
	if errors.As(err, &issue) {
		return issue
	}
	var db *mysql.MySQLError
	if errors.As(err, &db) {
		switch db.Number {
		case 1044, 1142, 1143, 1227:
			return &nativeDataIssue{"requires_review_privileges"}
		case 1054, 1060, 1146:
			return &nativeDataIssue{"stale"}
		case 1205, 1213:
			return &nativeDataIssue{"lock_unavailable"}
		case 1845, 1846:
			return &nativeDataIssue{"unsupported_plan"}
		}
	}
	if submitted {
		// Connection loss or a killed request can hide an implicit commit.
		// Generic server errors are also ambiguous at this boundary.
		return &nativeDataIssue{"commit_unconfirmed"}
	}
	return &nativeDataIssue{fallback}
}

func planMySQLNativeMigration(want, got catalogTable, steps []nativeMigrationStep, flavor string) (string, error) {
	a, b := want.MigrationAppend, got.MigrationAppend
	if len(steps) == 0 {
		return "", &nativeDataIssue{"unsupported_plan"}
	}
	if nativeMigrationWitness(a) != steps[0].SourceWitness || nativeMigrationWitness(b) != steps[0].TargetWitness {
		return "", &nativeDataIssue{"stale"}
	}
	n := len(got.Columns)
	if a == nil || b == nil || len(want.Columns) != n+len(steps) || len(a.Columns) != n+len(steps) || len(b.Columns) != n ||
		!nativeMigrationCompatibleObjects(want, got) || a.Structure != b.Structure ||
		!nativeMigrationSameColumns(want.Columns[:n], got.Columns) || !slices.Equal(a.Columns[:n], b.Columns) {
		return "", &nativeDataIssue{"unsupported_plan"}
	}
	dataType := "int"
	if flavor == "mariadb" {
		dataType = "int(11)"
	}
	clauses := make([]string, 0, len(steps)+1)
	for i, step := range steps {
		column, proof := want.Columns[n+i], a.Columns[n+i]
		if column.Name != step.Column || proof.Name != step.Column || column.Type != dataType ||
			!column.Nullable || column.PrimaryKey != 0 || column.Default != nil && *column.Default != "NULL" ||
			proof.AddType != "mysql_integer" || proof.AddDefault != "" || proof.AddDefaultConstraint != "" {
			return "", &nativeDataIssue{"unsupported_plan"}
		}
		clauses = append(clauses, "ADD COLUMN "+quote("mysql", step.Column)+" INT NULL DEFAULT NULL")
	}
	clauses = append(clauses, "ALGORITHM=INSTANT")
	return "ALTER TABLE " + qualified("mysql", got.Object) + " " + strings.Join(clauses, ", ") + ";", nil
}

func runNativeMySQLMigration(ctx context.Context, req request) (*nativeMigrationReceipt, error) {
	input := req.NativeMigration
	step := input.Steps[0]
	src := object{Schema: input.SourceSchema, Name: step.Table, Kind: "table"}
	dst := object{Schema: input.TargetSchema, Name: step.Table, Kind: "table"}
	if !mysqlMigrationPlainDictionaryName(dst.Schema) || !mysqlMigrationPlainDictionaryName(dst.Name) {
		return nil, &nativeDataIssue{"unsupported_plan"}
	}
	if err := enforceMySQLMigrationPolicy(req); err != nil {
		return nil, err
	}
	sourceDB, err := connect(input.Source, req.Operation)
	if err != nil {
		return nil, &nativeDataIssue{"source_unavailable"}
	}
	defer sourceDB.Close()
	sourceTx, err := sourceDB.BeginTx(ctx, &sql.TxOptions{ReadOnly: true, Isolation: sql.LevelRepeatableRead})
	if err != nil {
		return nil, &nativeDataIssue{"source_unavailable"}
	}
	defer sourceTx.Rollback()
	sourceServer, err := nativeMySQLMigrationServer(ctx, sourceTx, false)
	if err != nil {
		return nil, mysqlMigrationSourceFailure(err)
	}
	if err := mysqlMigrationCatalogScope(ctx, sourceTx, src); err != nil {
		return nil, mysqlMigrationSourceFailure(err)
	}
	// A read in this read-only transaction pins source table metadata until
	// the destination acknowledgement. Ordinary source DML remains allowed.
	if err := holdMySQLMigrationTable(ctx, sourceTx, src); err != nil {
		return nil, mysqlMigrationSourceFailure(err)
	}
	desired, err := mysqlMigrationTableProof(ctx, sourceTx, src, sourceServer, false)
	if err != nil {
		return nil, mysqlMigrationSourceFailure(err)
	}

	db, err := connect(req.Source, req.Operation)
	if err != nil {
		return nil, mysqlMigrationFailure(err, "target_unavailable", false)
	}
	defer db.Close()
	// Closing the pinned connection must dispose of the physical session,
	// including any live LOCK TABLES state after refusal or cancellation.
	db.SetMaxIdleConns(0)
	conn, err := db.Conn(ctx)
	if err != nil {
		return nil, mysqlMigrationFailure(err, "target_unavailable", false)
	}
	defer conn.Close()
	targetServer, err := nativeMySQLMigrationServer(ctx, conn, true)
	if err != nil {
		return nil, mysqlMigrationFailure(err, "target_unavailable", false)
	}
	if sourceServer.Flavor != targetServer.Flavor || (sourceServer.ID == targetServer.ID && src == dst) {
		return nil, &nativeDataIssue{"unsupported_plan"}
	}
	var session mysqlCatalogSession = conn
	apply := req.Operation == nativeMigrationApply
	if apply {
		// START TRANSACTION would release explicit table locks. Keep the
		// sole ALTER and every destination recheck on this physical session.
		if _, err := conn.ExecContext(ctx, "SET SESSION autocommit=0, lock_wait_timeout=2, innodb_lock_wait_timeout=2"); err != nil {
			return nil, mysqlMigrationFailure(err, "target_unavailable", false)
		}
		if err := mysqlMigrationCatalogScope(ctx, conn, dst); err != nil {
			return nil, mysqlMigrationFailure(err, "target_unavailable", false)
		}
		if _, err := conn.ExecContext(ctx, "LOCK TABLES "+qualified("mysql", dst)+" WRITE"); err != nil {
			return nil, mysqlMigrationFailure(err, "target_unavailable", false)
		}
	} else {
		tx, err := conn.BeginTx(ctx, &sql.TxOptions{ReadOnly: true, Isolation: sql.LevelRepeatableRead})
		if err != nil {
			return nil, mysqlMigrationFailure(err, "target_unavailable", false)
		}
		defer tx.Rollback()
		if err := mysqlMigrationCatalogScope(ctx, tx, dst); err != nil {
			return nil, mysqlMigrationFailure(err, "target_unavailable", false)
		}
		if err := holdMySQLMigrationTable(ctx, tx, dst); err != nil {
			return nil, mysqlMigrationFailure(err, "target_unavailable", false)
		}
		session = tx
	}
	if err := mysqlMigrationCatalogScope(ctx, session, dst); err != nil {
		return nil, mysqlMigrationFailure(err, "target_unavailable", false)
	}
	id, err := mysqlMigrationTableID(ctx, session, dst, targetServer)
	if err != nil {
		return nil, mysqlMigrationFailure(err, "target_unavailable", false)
	}
	current, err := mysqlMigrationTableProof(ctx, session, dst, targetServer, true)
	if err != nil {
		return nil, mysqlMigrationFailure(err, "target_unavailable", false)
	}
	statement, err := planMySQLNativeMigration(desired, current, input.Steps, targetServer.Flavor)
	if err != nil {
		return nil, err
	}

	sourceConfig, targetConfig := input.Source, req.Source
	sourceConfig.Password, targetConfig.Password = "", ""
	sourceConfig.ClientPrivateKeyPEM, targetConfig.ClientPrivateKeyPEM = "", ""
	targetConfig.ReadOnly = false
	digest, err := migrationHash(struct {
		Kind                                    string
		Source, Target                          source
		SourceSchema, TargetSchema, Environment string
		Step                                    nativeMigrationStep
		AdditionalSteps                         []nativeMigrationStep `json:",omitempty"`
		Statement                               string
		SourceServer, TargetServer              mysqlMigrationServer
		TargetTableID                           string
	}{
		"mysql-native-migration-append-instant-v1", sourceConfig, targetConfig,
		input.SourceSchema, input.TargetSchema, input.Environment, step, input.Steps[1:], statement, sourceServer, targetServer, id,
	})
	if err != nil {
		return nil, err
	}
	if !apply {
		return &nativeMigrationReceipt{Digest: digest, Statements: []string{statement}}, nil
	}
	if digest != input.Digest {
		return nil, &nativeDataIssue{"stale"}
	}
	var sourceAlive int
	if err := sourceTx.QueryRowContext(ctx, "SELECT 1").Scan(&sourceAlive); err != nil {
		return nil, mysqlMigrationSourceFailure(err)
	}
	if err := enforceMySQLMigrationPolicy(req); err != nil {
		return nil, err
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if _, err := conn.ExecContext(ctx, strings.TrimSuffix(statement, ";")); err != nil {
		return nil, mysqlMigrationFailure(err, "failed", true)
	}
	// A full OK response acknowledges the implicit commit. Never change that
	// outcome if the connection subsequently fails while releasing the lock.
	return &nativeMigrationReceipt{Applied: len(input.Steps)}, nil
}

func mysqlMigrationSourceFailure(err error) error {
	result := mysqlMigrationFailure(err, "source_unavailable", false)
	if issue, ok := result.(*nativeDataIssue); ok && issue.Code == "requires_review_privileges" {
		return &nativeDataIssue{"source_unavailable"}
	}
	return result
}

func holdMySQLMigrationTable(ctx context.Context, session mysqlCatalogSession, item object) error {
	rows, err := session.QueryContext(ctx, "SELECT 1 FROM "+qualified("mysql", item)+" LIMIT 0")
	if err != nil {
		return err
	}
	return rows.Close()
}
