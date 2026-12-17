package main

import (
	"context"
	"database/sql"
	"errors"
	"reflect"
	"slices"
	"strings"
	"unicode"

	"github.com/jackc/pgx/v5/pgconn"
)

const (
	nativeMigrationReview    = "native-migration-review"
	nativeMigrationApply     = "native-migration-apply"
	nativeMigrationStepLimit = 50
)

type nativeMigrationRequest struct {
	Source       source                `json:"source"`
	SourceSchema string                `json:"source_schema"`
	TargetSchema string                `json:"target_schema"`
	Environment  string                `json:"environment"`
	Steps        []nativeMigrationStep `json:"steps"`
	Digest       string                `json:"digest,omitempty"`
}

type nativeMigrationStep struct {
	Table         string `json:"table"`
	Column        string `json:"column"`
	AddType       string `json:"add_type"`
	DataType      string `json:"data_type"`
	AddDefault    string `json:"add_default,omitempty"`
	SourceWitness string `json:"source_witness"`
	TargetWitness string `json:"target_witness"`
}

type nativeMigrationReceipt struct {
	Digest     string   `json:"digest,omitempty"`
	Statements []string `json:"statements,omitempty"`
	Applied    int      `json:"applied,omitempty"`
}

func isNativeMigration(operation string) bool {
	return operation == nativeMigrationReview || operation == nativeMigrationApply
}

func nativeMigrationIssueResponse(code string) response {
	return response{NativeMigrationIssue: &nativeDataIssue{Code: code}, ChangeOutcomeUnknown: code == "commit_unconfirmed"}
}

func validNativePostgresMigrationName(name string) bool {
	return validNativeSchemaName(name) && len(name) <= 63 && !strings.ContainsFunc(name, unicode.IsControl)
}

func validNativeMigration(req request) bool {
	input := req.NativeMigration
	apply := req.Operation == nativeMigrationApply
	if input == nil || !req.nativeInvocation ||
		!reflect.DeepEqual(req, request{nativeInvocation: true, Source: req.Source, Operation: req.Operation, NativeMigration: input}) ||
		req.Source.Path != "" || req.Source.ReadOnly == apply ||
		input.Source.Engine != req.Source.Engine || input.Source.Path != "" || !input.Source.ReadOnly ||
		!validNativePostgresMigrationName(input.SourceSchema) || !validNativePostgresMigrationName(input.TargetSchema) ||
		(input.Environment != "development" && input.Environment != "staging") ||
		(apply && !validNativeTransferDigest(input.Digest) || !apply && input.Digest != "") ||
		len(input.Steps) == 0 || len(input.Steps) > nativeMigrationStepLimit {
		return false
	}
	sourceObject := object{Schema: input.SourceSchema, Name: "migration", Kind: "table"}
	targetObject := object{Schema: input.TargetSchema, Name: "migration", Kind: "table"}
	if sameNativeTransferTarget(input.Source, sourceObject, req.Source, targetObject) {
		return false
	}
	if req.Source.Engine == "mysql" {
		return validNativeMySQLMigration(req)
	}
	if req.Source.Engine != "postgres" {
		return false
	}
	seen := make(map[[2]string]bool, len(input.Steps))
	for _, step := range input.Steps {
		key := [2]string{step.Table, step.Column}
		if !validNativePostgresMigrationName(step.Table) || !validNativePostgresMigrationName(step.Column) ||
			!validNativeTransferDigest(step.SourceWitness) || !validNativeTransferDigest(step.TargetWitness) ||
			nativeMigrationColumnType(step.AddType, step.DataType) == "" ||
			step.AddDefault != "" && !migrationSignedInteger(step.AddDefault, step.AddType) || seen[key] {
			return false
		}
		seen[key] = true
	}
	return true
}

func executeNativeMigration(ctx context.Context, req request) response {
	if !validNativeMigration(req) {
		return nativeMigrationIssueResponse("invalid_request")
	}
	if err := enforceDatabaseWritePolicy(req); err != nil {
		return databasePolicyDeniedResponse()
	}
	ctx, cancel := context.WithTimeout(ctx, operationTimeout(req.Operation))
	defer cancel()
	receipt, err := runNativeMigration(ctx, req)
	if err == nil {
		return response{NativeMigration: receipt}
	}
	if errors.Is(err, errDatabasePolicyDenied) {
		return databasePolicyDeniedResponse()
	}
	var issue *nativeDataIssue
	if errors.As(err, &issue) && issue.Code == "commit_unconfirmed" {
		return nativeMigrationIssueResponse(issue.Code)
	}
	if ctx.Err() != nil {
		return nativeMigrationIssueResponse("cancelled")
	}
	if errors.As(err, &issue) {
		return nativeMigrationIssueResponse(issue.Code)
	}
	return nativeMigrationIssueResponse("failed")
}

type nativeMigrationTarget struct {
	Database, Namespace, Relation string
}

func nativeMigrationIdentity(ctx context.Context, tx *sql.Tx, schema, table string) (nativeMigrationTarget, error) {
	var identity nativeMigrationTarget
	err := tx.QueryRowContext(ctx, `SELECT d.oid::text,n.oid::text,c.oid::text
  FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
  JOIN pg_catalog.pg_database d ON d.datname=pg_catalog.current_database()
  WHERE c.relkind='r' AND pg_catalog.pg_has_role(c.relowner,'USAGE')
   AND n.nspname::text COLLATE pg_catalog."C"=$1 AND c.relname::text COLLATE pg_catalog."C"=$2`, schema, table).
		Scan(&identity.Database, &identity.Namespace, &identity.Relation)
	return identity, err
}

func nativeMigrationNoEventTriggers(ctx context.Context, tx *sql.Tx) error {
	var clear bool
	if err := tx.QueryRowContext(ctx, `SELECT NOT EXISTS (SELECT 1 FROM pg_catalog.pg_event_trigger WHERE evtenabled<>'D')`).Scan(&clear); err != nil || !clear {
		return &nativeDataIssue{"event_triggers"}
	}
	return nil
}

func runNativeMigration(ctx context.Context, req request) (*nativeMigrationReceipt, error) {
	if req.Source.Engine == "mysql" {
		return runNativeMySQLMigration(ctx, req)
	}
	input := req.NativeMigration
	apply := req.Operation == nativeMigrationApply
	db, err := connect(req.Source, req.Operation)
	if err != nil {
		return nil, &nativeDataIssue{"target_unavailable"}
	}
	defer db.Close()
	opts := sql.TxOptions{ReadOnly: !apply, Isolation: sql.LevelRepeatableRead}
	if apply {
		opts.Isolation = sql.LevelReadCommitted
	}
	tx, err := db.BeginTx(ctx, &opts)
	if err != nil {
		return nil, &nativeDataIssue{"target_unavailable"}
	}
	defer tx.Rollback()
	if _, err := tx.ExecContext(ctx, "SET LOCAL search_path TO pg_catalog"); err != nil {
		return nil, &nativeDataIssue{"target_unavailable"}
	}
	if err := nativeMigrationNoEventTriggers(ctx, tx); err != nil {
		return nil, err
	}
	if apply {
		if _, err := tx.ExecContext(ctx, "SET LOCAL lock_timeout = '2s'"); err != nil {
			return nil, err
		}
	}
	tables := make([]string, 0, len(input.Steps))
	for _, step := range input.Steps {
		tables = append(tables, step.Table)
	}
	slices.Sort(tables)
	tables = slices.Compact(tables)
	identities := make(map[string]nativeMigrationTarget, len(tables))
	for _, table := range tables {
		identity, err := nativeMigrationIdentity(ctx, tx, input.TargetSchema, table)
		if err != nil {
			if apply && errors.Is(err, sql.ErrNoRows) {
				return nil, &nativeDataIssue{"stale"}
			}
			return nil, &nativeDataIssue{"target_unavailable"}
		}
		if apply {
			relation := qualified("postgres", object{Schema: input.TargetSchema, Name: table})
			if _, err := tx.ExecContext(ctx, "LOCK TABLE ONLY "+relation+" IN ACCESS EXCLUSIVE MODE"); err != nil {
				return nil, nativeMigrationLockError(err)
			}
			fresh, err := nativeMigrationIdentity(ctx, tx, input.TargetSchema, table)
			if err != nil || fresh != identity {
				return nil, &nativeDataIssue{"stale"}
			}
		}
		identities[table] = identity
	}
	sourceDB, err := connect(input.Source, req.Operation)
	if err != nil {
		return nil, &nativeDataIssue{"source_unavailable"}
	}
	defer sourceDB.Close()
	desired, err := readNativeSchemaSnapshot(ctx, sourceDB, "postgres", input.SourceSchema)
	if err != nil {
		return nil, &nativeDataIssue{"source_unavailable"}
	}
	current, err := readNativeSchemaInTx(ctx, tx, "postgres", input.TargetSchema)
	if err != nil {
		return nil, &nativeDataIssue{"target_unavailable"}
	}
	statements, err := planNativeMigration(desired, current, input.Steps, tables)
	if err != nil {
		if apply {
			return nil, &nativeDataIssue{"stale"}
		}
		return nil, err
	}
	// Bind the reviewed batch to actual table objects and connection routes.
	src, dst := input.Source, req.Source
	src.Password, dst.Password = "", ""
	dst.ReadOnly = false
	digest, err := migrationHash(struct {
		Version                                 int
		Source, Target                          source
		SourceSchema, TargetSchema, Environment string
		Steps                                   []nativeMigrationStep
		Statements                              []string
		Targets                                 map[string]nativeMigrationTarget
	}{1, src, dst, input.SourceSchema, input.TargetSchema, input.Environment, input.Steps, statements, identities})
	if err != nil {
		return nil, err
	}
	if !apply {
		return &nativeMigrationReceipt{Digest: digest, Statements: statements}, nil
	}
	if digest != input.Digest {
		return nil, &nativeDataIssue{"stale"}
	}
	if err := enforceDatabaseWritePolicy(req); err != nil {
		return nil, err
	}
	if _, err := tx.ExecContext(ctx, "SET LOCAL search_path TO pg_catalog"); err != nil {
		return nil, err
	}
	for _, statement := range statements {
		// Never disable administrator-installed DDL hooks.
		if err := nativeMigrationNoEventTriggers(ctx, tx); err != nil {
			return nil, err
		}
		if _, err := tx.ExecContext(ctx, statement); err != nil {
			return nil, nativeMigrationLockError(err)
		}
	}
	// The expected postimage and original table identities protect against
	// a namespace being renamed or recreated during the operation.
	after, err := readNativeSchemaInTx(ctx, tx, "postgres", input.TargetSchema)
	if err != nil || !nativeMigrationPostimage(desired, after, tables) {
		return nil, &nativeDataIssue{"stale"}
	}
	for _, table := range tables {
		fresh, err := nativeMigrationIdentity(ctx, tx, input.TargetSchema, table)
		if err != nil || fresh != identities[table] {
			return nil, &nativeDataIssue{"stale"}
		}
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	if err := enforceDatabaseWritePolicy(req); err != nil {
		return nil, err
	}
	if err := tx.Commit(); err != nil {
		if nativeImportKnownConflict(err) {
			return nil, &nativeDataIssue{"stale"}
		}
		if errors.Is(err, sql.ErrTxDone) && ctx.Err() != nil {
			return nil, &nativeDataIssue{"cancelled"}
		}
		return nil, &nativeDataIssue{"commit_unconfirmed"}
	}
	return &nativeMigrationReceipt{Applied: len(statements)}, nil
}

func nativeMigrationLockError(err error) error {
	var pg *pgconn.PgError
	if errors.As(err, &pg) {
		switch pg.Code {
		case "55P03", "40P01":
			return &nativeDataIssue{"lock_unavailable"}
		case "42501":
			return &nativeDataIssue{"target_unavailable"}
		case "42P01", "3F000", "42701":
			return &nativeDataIssue{"stale"}
		}
	}
	return err
}
