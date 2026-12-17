package main

import (
	"bufio"
	"bytes"
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io"
	"net"
	"os"
	"path/filepath"
	"strings"
	"unicode/utf8"

	"github.com/jackc/pgx/v5/pgconn"
	"github.com/jackc/pgx/v5/stdlib"
)

type postgresRestoreOutcome string

const (
	postgresRestoreBeforeCreation    postgresRestoreOutcome = "before_creation"
	postgresRestoreCreatedUnrestored postgresRestoreOutcome = "created_unrestored"
	postgresRestoreUnknown           postgresRestoreOutcome = "unknown"
	postgresRestoreRestored          postgresRestoreOutcome = "restored"
)

var (
	errPostgresRestoreInvalid       = errors.New("Choose a direct PostgreSQL maintenance connection and a different new database name.")
	errPostgresRestoreArchive       = errors.New("The PostgreSQL custom backup could not be verified for restore.")
	errPostgresRestoreOccupied      = errors.New("That PostgreSQL database already exists. Choose a new database name.")
	errPostgresRestorePermissions   = errors.New("Restore requires a dedicated PostgreSQL login with CREATEDB and without administrative or elevated role privileges.")
	errPostgresRestoreReviewChanged = errors.New("The PostgreSQL restore inputs changed. Review the restore again.")
	errPostgresRestoreFailed        = errors.New("PostgreSQL could not complete the restore.")
)

type postgresRestoreReview struct {
	Destination string `json:"destination"`
	Environment string `json:"environment"`
	Digest      string `json:"digest"`
	Bytes       int64  `json:"bytes"`
	Objects     int    `json:"objects"` // Archive TOC entries, including data and other auxiliary entries.
}

type postgresRestoreResult struct {
	Outcome postgresRestoreOutcome `json:"outcome"`
	Objects int                    `json:"objects"` // User relations observed in the restored database.
}

type postgresRestoreIdentity struct {
	DatabaseOID   int64
	RoleOID       int64
	ServerVersion int
	ServerAddress string
}

type postgresRestoreArchive struct {
	path    string
	digest  [sha256.Size]byte
	size    int64
	entries int
}

// reviewPostgresRestore validates an archive from a trusted Dataflect backup and
// checks that its exact destination does not exist. It issues no database writes.
func reviewPostgresRestore(ctx context.Context, maintenance source, archive io.Reader, destination, environment string) (postgresRestoreReview, error) {
	if !maintenance.ReadOnly {
		return postgresRestoreReview{}, errPostgresRestoreInvalid
	}
	ctx, cancel := context.WithTimeout(ctx, postgresBackupTimeout)
	defer cancel()
	prepared, err := preparePostgresRestore(ctx, maintenance, archive, destination, environment, func() (postgresTools, error) {
		return postgresBackupToolsWithin(ctx)
	})
	if err != nil {
		return postgresRestoreReview{}, err
	}
	defer prepared.close()
	return prepared.review, nil
}

// restorePostgresBackup only creates a new database from template0. CREATE
// DATABASE cannot share the archive transaction. A created database is never
// dropped on failure. Only use archives from trusted Dataflect-created backups.
func restorePostgresBackup(ctx context.Context, maintenance source, archive io.Reader, review postgresRestoreReview) (postgresRestoreResult, error) {
	return restorePostgresBackupWithTools(ctx, maintenance, archive, review, func() (postgresTools, error) {
		return postgresBackupToolsWithin(ctx)
	})
}

func restorePostgresBackupWithTools(ctx context.Context, maintenance source, archive io.Reader, review postgresRestoreReview, resolveTools func() (postgresTools, error)) (postgresRestoreResult, error) {
	result := postgresRestoreResult{Outcome: postgresRestoreBeforeCreation}
	if maintenance.ReadOnly || !validNativeTransferDigest(review.Digest) {
		return result, errPostgresRestoreInvalid
	}
	ctx, cancel := context.WithTimeout(ctx, postgresBackupTimeout)
	defer cancel()
	prepared, err := preparePostgresRestore(ctx, maintenance, archive, review.Destination, review.Environment, resolveTools)
	if err != nil {
		return result, err
	}
	defer prepared.close()
	if prepared.review != review {
		return result, errPostgresRestoreReviewChanged
	}

	// Prepare the private libpq authentication files before creation so local
	// errors leave no target behind.
	target := maintenance
	target.Database = review.Destination
	env, err := postgresUtilityConnection(target, prepared.scratch)
	if err != nil {
		return result, err
	}
	// Keep the TLS hostname for certificate validation but dial the peer
	// where the maintenance connection actually created the database.
	env = append(env, "PGHOSTADDR="+prepared.peer)
	if err := authorizePostgresRestore(maintenance, target, review.Environment); err != nil {
		return result, err
	}
	if err := ctx.Err(); err != nil {
		return result, err
	}

	database := quote("postgres", review.Destination)
	// Prevent connections while PUBLIC privileges are still inherited from
	// creation. Only the dedicated owner can connect once we open the target.
	if _, err := prepared.conn.ExecContext(ctx, "CREATE DATABASE "+database+" WITH TEMPLATE template0 ALLOW_CONNECTIONS false CONNECTION LIMIT 1"); err != nil {
		result.Outcome, err = classifyPostgresRestoreCreation(err)
		return result, err
	}
	result.Outcome = postgresRestoreCreatedUnrestored

	var targetOID int64
	err = prepared.conn.QueryRowContext(ctx, `SELECT d.oid::bigint
		FROM pg_catalog.pg_database d
		WHERE d.datname::text = $1 AND d.datdba::bigint = $2
		  AND NOT d.datallowconn AND d.datconnlimit = 1`, review.Destination, prepared.identity.RoleOID).Scan(&targetOID)
	if err != nil {
		return result, postgresRestoreFailure(ctx)
	}
	if err := authorizePostgresRestore(maintenance, target, review.Environment); err != nil {
		return result, err
	}
	for _, statement := range []string{
		"REVOKE ALL PRIVILEGES ON DATABASE " + database + " FROM PUBLIC",
		"ALTER DATABASE " + database + " ALLOW_CONNECTIONS true",
	} {
		if _, err = prepared.conn.ExecContext(ctx, statement); err != nil {
			return result, postgresRestoreFailure(ctx)
		}
	}
	if err := authorizePostgresRestore(maintenance, target, review.Environment); err != nil {
		return result, err
	}

	// No archive-controlled database creation, database cleanup, ACLs, or
	// owner restoration. pg_restore exits on first error inside one transaction.
	command := postgresUtilityCommand(ctx, prepared.tools.restore,
		"--format=custom", "--no-password", "--dbname=application_name=DataflectRestore",
		"--single-transaction", "--exit-on-error", "--no-owner", "--no-acl",
		"--no-tablespaces", "--no-publications", "--no-subscriptions", "--no-security-labels",
		"--", prepared.archive.path)
	setRecoveryUtilityScratch(command, prepared.scratch)
	command.Env = append(command.Env, env...)
	if err := command.Start(); err != nil {
		return result, postgresRestoreFailure(ctx)
	}
	result.Outcome = postgresRestoreUnknown
	if err := command.Wait(); err != nil {
		return result, postgresRestoreFailure(ctx)
	}

	// Successful tool exit acknowledges its transaction. Independently confirm
	// that the new database and role still match and that its catalog is readable.
	target.ReadOnly = true
	result.Objects, err = verifyPostgresRestoredTarget(ctx, target, prepared.peer, targetOID, prepared.identity.RoleOID)
	if err != nil {
		return result, err
	}
	result.Outcome = postgresRestoreRestored
	return result, nil
}

type preparedPostgresRestore struct {
	scratch  string
	cleanup  func()
	tools    postgresTools
	archive  postgresRestoreArchive
	db       *sql.DB
	conn     *sql.Conn
	peer     string
	identity postgresRestoreIdentity
	review   postgresRestoreReview
}

func (prepared *preparedPostgresRestore) close() {
	if prepared.conn != nil {
		_ = prepared.conn.Close()
	}
	if prepared.db != nil {
		_ = prepared.db.Close()
	}
	prepared.cleanup()
}

func preparePostgresRestore(ctx context.Context, maintenance source, input io.Reader, destination, environment string, resolveTools func() (postgresTools, error)) (*preparedPostgresRestore, error) {
	if maintenance.Engine != "postgres" || maintenance.Path != "" || maintenance.LocalPlaintext ||
		maintenance.SSHBastion != "" || !validPostgresRestoreDatabase(maintenance.Database) ||
		maintenance.Database == destination || !validPostgresRestoreDatabase(destination) ||
		!validPostgresRestoreDatabase(maintenance.User) || input == nil ||
		(recoveryRequiresExplicitCA && maintenance.CACertificatePEM == "") {
		return nil, errPostgresRestoreInvalid
	}
	if _, valid := normalizedDatabasePolicyHost(maintenance.Host); !valid || maintenance.Port == 0 {
		return nil, errPostgresRestoreInvalid
	}
	target := maintenance
	target.Database = destination
	if err := authorizePostgresRestore(maintenance, target, environment); err != nil {
		return nil, err
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	tools, err := resolveTools()
	if err != nil {
		return nil, err
	}
	if err := requirePostgresRecoveryTrust(ctx, maintenance, tools.restore, "pg_restore"); err != nil {
		return nil, err
	}
	scratch, cleanup, err := newRecoveryScratch("dataflect-postgres-restore-")
	if err != nil {
		return nil, errPostgresRestoreFailed
	}
	prepared := &preparedPostgresRestore{scratch: scratch, cleanup: cleanup, tools: tools}
	ok := false
	defer func() {
		if !ok {
			prepared.close()
		}
	}()
	prepared.archive, err = stagePostgresRestoreArchive(ctx, tools, scratch, input)
	if err != nil {
		return nil, err
	}
	if !utf8.ValidString(maintenance.Password) || strings.ContainsAny(maintenance.Password, "\x00\r\n") {
		return nil, errPostgresRestoreInvalid
	}
	prepared.db, err = connectWithOptions(maintenance, "postgres-restore", nil, postgresBackupTimeout)
	if err != nil {
		return nil, postgresRestoreFailure(ctx)
	}
	prepared.conn, err = prepared.db.Conn(ctx)
	if err != nil {
		return nil, postgresRestoreFailure(ctx)
	}
	prepared.peer, err = postgresRestorePeer(prepared.conn)
	if err != nil {
		return nil, err
	}
	prepared.identity, err = inspectPostgresRestoreTarget(ctx, prepared.conn, maintenance, destination)
	if err != nil {
		return nil, err
	}
	prepared.identity.ServerAddress = prepared.peer
	prepared.review = postgresRestoreReview{
		Destination: destination, Environment: environment,
		Bytes: prepared.archive.size, Objects: prepared.archive.entries,
	}
	prepared.review.Digest = postgresRestoreDigest(maintenance, prepared.identity, prepared.archive, prepared.review)
	ok = true
	return prepared, nil
}

func validPostgresRestoreDatabase(name string) bool {
	return len(name) <= 63 && strings.TrimSpace(name) != "" && utf8.ValidString(name) &&
		!strings.ContainsFunc(name, unsafeDatabasePolicyCharacter)
}

func authorizePostgresRestore(maintenance, target source, environment string) error {
	policy, err := currentDatabasePolicy()
	if databaseWriteBit(environment) == 0 || err != nil ||
		!policy.allows(maintenance, environment) || !policy.allows(target, environment) {
		return errDatabasePolicyDenied
	}
	return nil
}

func postgresRestoreDigest(maintenance source, identity postgresRestoreIdentity, archive postgresRestoreArchive, review postgresRestoreReview) string {
	public := maintenance.withoutCredentials()
	public.ReadOnly = false
	// Bind TLS trust and client identity without retaining certificates or keys
	// in the receipt. Password rotation does not change the verified role OID.
	trust := sha256.Sum256([]byte(maintenance.CACertificatePEM + "\x00" + maintenance.ClientCertificatePEM))
	data, _ := json.Marshal(struct {
		Version     int
		Maintenance source
		Identity    postgresRestoreIdentity
		Trust       [sha256.Size]byte
		Archive     [sha256.Size]byte
		Destination string
		Environment string
		Bytes       int64
		Objects     int
	}{1, public, identity, trust, archive.digest, review.Destination, review.Environment, review.Bytes, review.Objects})
	digest := sha256.Sum256(data)
	return hex.EncodeToString(digest[:])
}

func stagePostgresRestoreArchive(ctx context.Context, tools postgresTools, scratch string, input io.Reader) (postgresRestoreArchive, error) {
	var archive postgresRestoreArchive
	archive.path = filepath.Join(scratch, "snapshot.dump")
	captured, err := os.OpenFile(archive.path, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600)
	if err != nil {
		return archive, errPostgresRestoreFailed
	}
	digest := sha256.New()
	bounded := &postgresBackupLimitWriter{target: io.MultiWriter(captured, digest), remaining: postgresBackupArchiveLimit}
	size, copyErr := io.Copy(bounded, backupReader{ctx: ctx, data: input})
	closeErr := captured.Close()
	switch {
	case ctx.Err() != nil:
		return archive, ctx.Err()
	case bounded.exceeded:
		return archive, errPostgresBackupTooLarge
	case copyErr != nil || closeErr != nil:
		return archive, errPostgresRestoreArchive
	}
	verified, err := verifyPostgresArchive(ctx, tools, archive.path)
	if err != nil {
		if ctx.Err() != nil || errors.Is(err, errPostgresBackupTooLarge) {
			return archive, err
		}
		return archive, errPostgresRestoreArchive
	}
	if verified != size {
		return archive, errPostgresRestoreArchive
	}
	archive.size = size
	copy(archive.digest[:], digest.Sum(nil))
	archive.entries, err = countPostgresArchiveEntries(ctx, tools, archive.path)
	return archive, err
}

func countPostgresArchiveEntries(ctx context.Context, tools postgresTools, path string) (int, error) {
	command := postgresUtilityCommand(ctx, tools.restore, "--format=custom", "--list", "--", path)
	var toc bytes.Buffer
	limit := &postgresBackupLimitWriter{target: &toc, remaining: 16 << 20}
	command.Stdout = limit
	if err := command.Run(); err != nil {
		if ctx.Err() != nil {
			return 0, ctx.Err()
		}
		if limit.exceeded {
			return 0, errPostgresBackupTooLarge
		}
		return 0, errPostgresRestoreArchive
	}
	scanner := bufio.NewScanner(&toc)
	count := 0
	for scanner.Scan() {
		line := scanner.Bytes()
		if len(line) != 0 && line[0] >= '0' && line[0] <= '9' {
			count++
		}
	}
	if scanner.Err() != nil {
		return 0, errPostgresRestoreArchive
	}
	return count, nil
}

func inspectPostgresRestoreTarget(ctx context.Context, conn *sql.Conn, maintenance source, destination string) (postgresRestoreIdentity, error) {
	var identity postgresRestoreIdentity
	var canCreate, occupied bool
	var maxIdentifier int
	err := conn.QueryRowContext(ctx, `SELECT d.oid::bigint, r.oid::bigint,
		pg_catalog.current_setting('server_version_num')::int,
		pg_catalog.current_setting('max_identifier_length')::int,
		r.rolcreatedb AND r.rolcanlogin AND NOT EXISTS (
			SELECT 1 FROM pg_catalog.pg_roles elevated
			WHERE (elevated.rolsuper OR elevated.rolcreaterole OR elevated.rolreplication
				OR elevated.rolbypassrls OR elevated.rolname IN
					('pg_execute_server_program','pg_read_server_files','pg_write_server_files'))
			AND pg_catalog.pg_has_role(r.oid,elevated.oid,'MEMBER')
		),
		EXISTS (SELECT 1 FROM pg_catalog.pg_database target WHERE target.datname::text = $3)
		FROM pg_catalog.pg_database d CROSS JOIN pg_catalog.pg_roles r
		WHERE d.datname::text = $1 AND d.datname::text = pg_catalog.current_database()
		  AND r.rolname::text = $2 AND r.rolname = current_user AND r.rolname = session_user
		  AND pg_catalog.current_setting('server_encoding') = 'UTF8'`,
		maintenance.Database, maintenance.User, destination).Scan(
		&identity.DatabaseOID, &identity.RoleOID, &identity.ServerVersion, &maxIdentifier, &canCreate, &occupied)
	switch {
	case errors.Is(err, sql.ErrNoRows):
		return identity, errPostgresRestoreInvalid
	case err != nil:
		return identity, postgresRestoreFailure(ctx)
	case len(destination) > maxIdentifier:
		return identity, errPostgresRestoreInvalid
	case !canCreate:
		return identity, errPostgresRestorePermissions
	case occupied:
		return identity, errPostgresRestoreOccupied
	default:
		return identity, nil
	}
}

func classifyPostgresRestoreCreation(err error) (postgresRestoreOutcome, error) {
	var postgres *pgconn.PgError
	if errors.As(err, &postgres) {
		switch postgres.Code {
		case "42P04": // duplicate_database
			return postgresRestoreBeforeCreation, errPostgresRestoreOccupied
		case "42501": // insufficient_privilege
			return postgresRestoreBeforeCreation, errPostgresRestorePermissions
		case "22023", "55006": // invalid parameter or busy template
			return postgresRestoreBeforeCreation, errPostgresRestoreFailed
		}
	}
	return postgresRestoreUnknown, errPostgresRestoreFailed
}

func postgresRestorePeer(conn *sql.Conn) (string, error) {
	var peer string
	err := conn.Raw(func(raw any) error {
		driver, ok := raw.(*stdlib.Conn)
		if !ok {
			return errPostgresRestoreFailed
		}
		address, ok := driver.Conn().PgConn().Conn().RemoteAddr().(*net.TCPAddr)
		if !ok || address.IP == nil || address.Zone != "" {
			return errPostgresRestoreFailed
		}
		peer = address.IP.String()
		return nil
	})
	if err != nil {
		return "", errPostgresRestoreFailed
	}
	return peer, nil
}

func verifyPostgresRestoredTarget(ctx context.Context, target source, peer string, databaseOID, ownerOID int64) (int, error) {
	db, err := connectWithOptions(target, "postgres-restore-verification", nil, postgresBackupTimeout)
	if err != nil {
		return 0, postgresRestoreFailure(ctx)
	}
	defer db.Close()
	conn, err := db.Conn(ctx)
	if err != nil {
		return 0, postgresRestoreFailure(ctx)
	}
	defer conn.Close()
	if actual, err := postgresRestorePeer(conn); err != nil || actual != peer {
		return 0, postgresRestoreFailure(ctx)
	}

	var relations int
	err = conn.QueryRowContext(ctx, `SELECT (
		SELECT count(*) FROM pg_catalog.pg_class c
		JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
		WHERE c.relkind IN ('r','p','v','m','f','S','i','I')
		  AND n.nspname NOT IN ('pg_catalog','information_schema')
		  AND pg_catalog.left(n.nspname::text, 3) <> 'pg_'
	)
	FROM pg_catalog.pg_database d
	WHERE d.datname::text = $1 AND d.datname::text = pg_catalog.current_database()
	  AND d.oid::bigint = $2 AND d.datdba::bigint = $3`,
		target.Database, databaseOID, ownerOID).Scan(&relations)
	if err != nil {
		return 0, postgresRestoreFailure(ctx)
	}
	return relations, nil
}

func postgresRestoreFailure(ctx context.Context) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	return errPostgresRestoreFailed
}
