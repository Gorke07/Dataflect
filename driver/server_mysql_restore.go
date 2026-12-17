package main

import (
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io"
	"net"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"unicode/utf8"

	"github.com/go-sql-driver/mysql"
)

var errMySQLRestoreUnsupported = errors.New("This MySQL or MariaDB archive or server is outside the supported restore scope.")

const mysqlRestoreMode = "STRICT_ALL_TABLES,NO_AUTO_VALUE_ON_ZERO,NO_ENGINE_SUBSTITUTION"

type mysqlRestoreTarget struct {
	Flavor     string
	Version    string
	Account    string
	CaseMode   int
	Hostname   string
	ServerID   uint64
	InstanceID string
}

type preparedMySQLRestore struct {
	cleanup  func()
	path     string
	db       *sql.DB
	conn     *sql.Conn
	plan     mysqlRestorePlan
	manifest mysqlBackupManifest
	target   mysqlRestoreTarget
	review   postgresRestoreReview
}

func (p *preparedMySQLRestore) close() {
	if p.conn != nil {
		_ = p.conn.Close()
	}
	if p.db != nil {
		_ = p.db.Close()
	}
	p.cleanup()
}

func reviewMySQLRestore(ctx context.Context, maintenance source, archive io.Reader, destination, environment string) (postgresRestoreReview, error) {
	if !maintenance.ReadOnly {
		return postgresRestoreReview{}, errPostgresRestoreInvalid
	}
	ctx, cancel := context.WithTimeout(ctx, postgresBackupTimeout)
	defer cancel()
	p, err := prepareMySQLRestore(ctx, maintenance, archive, destination, environment)
	if err != nil {
		return postgresRestoreReview{}, err
	}
	defer p.close()
	return p.review, nil
}

// Restore SQL is narrowly validated before any write and replayed through a
// pinned native TLS session with multi-statements and local files disabled.
// No SQL client interprets commands from the archive.
func restoreMySQLBackup(ctx context.Context, maintenance source, archive io.Reader, review postgresRestoreReview) (postgresRestoreResult, error) {
	result := postgresRestoreResult{Outcome: postgresRestoreBeforeCreation}
	if maintenance.ReadOnly || !validNativeTransferDigest(review.Digest) {
		return result, errPostgresRestoreInvalid
	}
	ctx, cancel := context.WithTimeout(ctx, postgresBackupTimeout)
	defer cancel()
	p, err := prepareMySQLRestore(ctx, maintenance, archive, review.Destination, review.Environment)
	if err != nil {
		return result, err
	}
	defer p.close()
	if p.review != review {
		return result, errPostgresRestoreReviewChanged
	}
	if err := configureMySQLRestore(ctx, p.conn, p.target.Flavor); err != nil {
		return result, err
	}
	if err := authorizeMySQLRestore(maintenance, review.Destination, review.Environment); err != nil {
		return result, err
	}
	if err := ctx.Err(); err != nil {
		return result, err
	}
	database := quote("mysql", review.Destination)
	// Ordinary CREATE rejects an occupied destination even when catalog
	// visibility is limited or another process won a concurrent creation.
	if _, err := p.conn.ExecContext(ctx, "CREATE DATABASE "+database+
		" DEFAULT CHARACTER SET utf8mb4 COLLATE "+p.manifest.Collation); err != nil {
		var server *mysql.MySQLError
		if errors.As(err, &server) {
			switch server.Number {
			case 1007:
				return result, errPostgresRestoreOccupied
			case 1044, 1142, 1227:
				return result, errPostgresRestorePermissions
			}
		}
		result.Outcome = postgresRestoreUnknown
		return result, postgresRestoreFailure(ctx)
	}
	result.Outcome = postgresRestoreCreatedUnrestored
	if err := verifyMySQLRestoreEmpty(ctx, p.conn, review.Destination, p.manifest.Collation); err != nil {
		return result, err
	}
	for _, table := range p.plan.tables {
		if err := authorizeMySQLRestore(maintenance, review.Destination, review.Environment); err != nil {
			return result, err
		}
		statement := "CREATE TABLE " + mysqlRestoreQualified(database, table.name) + " " + table.declaration
		if err := execMySQLRestoreDDL(ctx, p.conn, statement, &result); err != nil {
			return result, err
		}
	}

	if err := applyMySQLRestoreData(ctx, p, maintenance, review, database, &result); err != nil {
		return result, err
	}

	// Install foreign keys only after all rows exist. Keep checks enabled so
	// the server validates every existing row, including cyclic relationships.
	for _, table := range p.plan.tables {
		for _, key := range table.foreignKeys {
			if err := authorizeMySQLRestore(maintenance, review.Destination, review.Environment); err != nil {
				return result, err
			}
			statement := "ALTER TABLE " + mysqlRestoreQualified(database, table.name) + " ADD " +
				key.before + mysqlRestoreQualified(database, key.parent) + key.after
			if err := execMySQLRestoreDDL(ctx, p.conn, statement, &result); err != nil {
				return result, err
			}
		}
	}
	result.Outcome = postgresRestoreUnknown
	if err := verifyMySQLRestoredTarget(ctx, p, review.Destination, database); err != nil {
		return result, err
	}
	result.Outcome = postgresRestoreRestored
	result.Objects = len(p.plan.tables)
	return result, nil
}

func validMySQLRestoreDatabase(name string) bool {
	if len(name) == 0 || len(name) > 64 || name[0] < 'a' || name[0] > 'z' {
		return false
	}
	for i := 1; i < len(name); i++ {
		c := name[i]
		if !(c >= 'a' && c <= 'z' || c >= '0' && c <= '9') {
			return false
		}
	}
	return name != "mysql" && name != "sys"
}

func authorizeMySQLRestore(maintenance source, destination, environment string) error {
	target := maintenance
	target.Database = destination
	return authorizePostgresRestore(maintenance, target, environment)
}

func prepareMySQLRestore(ctx context.Context, maintenance source, archive io.Reader, destination, environment string) (*preparedMySQLRestore, error) {
	if maintenance.Engine != "mysql" || maintenance.Path != "" || maintenance.LocalPlaintext || maintenance.SSHBastion != "" ||
		maintenance.CACertificatePEM == "" || maintenance.Port == 0 || maintenance.User == "" || archive == nil ||
		!validMySQLRestoreDatabase(maintenance.Database) || !validMySQLRestoreDatabase(destination) || maintenance.Database == destination {
		return nil, errPostgresRestoreInvalid
	}
	if _, ok := normalizedDatabasePolicyHost(maintenance.Host); !ok {
		return nil, errPostgresRestoreInvalid
	}
	if err := authorizeMySQLRestore(maintenance, destination, environment); err != nil {
		return nil, err
	}
	scratch, cleanup, err := newRecoveryScratch("dataflect-mysql-restore-")
	if err != nil {
		return nil, errPostgresRestoreFailed
	}
	p := &preparedMySQLRestore{cleanup: cleanup, path: filepath.Join(scratch, "snapshot.sql")}
	ok := false
	defer func() {
		if !ok {
			p.close()
		}
	}()
	manifest, archiveDigest, size, err := stageMySQLRestoreArchive(ctx, p.path, archive)
	if err != nil {
		return nil, err
	}
	p.db, err = connectMySQLRestore(maintenance)
	if err != nil {
		return nil, err
	}
	p.conn, err = p.db.Conn(ctx)
	if err != nil {
		return nil, postgresRestoreFailure(ctx)
	}
	p.target, err = inspectMySQLRestoreTarget(ctx, p.conn, maintenance, destination)
	if err != nil {
		return nil, err
	}
	if p.target.Flavor != manifest.Flavor {
		return nil, errMySQLRestoreUnsupported
	}
	collationAvailable, err := mysqlRecoveryCollationExists(ctx, p.conn, p.target.Flavor, manifest.CharacterSet, manifest.Collation)
	if err != nil || !collationAvailable {
		return nil, errMySQLRestoreUnsupported
	}
	p.manifest = manifest
	p.plan, err = readMySQLRestorePlan(ctx, p.path, p.target.CaseMode)
	if err != nil {
		return nil, err
	}
	p.review = postgresRestoreReview{Destination: destination, Environment: environment, Bytes: size, Objects: len(p.plan.tables)}
	p.review.Digest = mysqlRestoreDigest(maintenance, p.target, archiveDigest, p.review)
	ok = true
	return p, nil
}

func connectMySQLRestore(config source) (*sql.DB, error) {
	tls, err := tlsSettings(config)
	if err != nil || tls == nil {
		return nil, errPostgresRestoreInvalid
	}
	connection := mysql.NewConfig()
	connection.User, connection.Passwd, connection.DBName = config.User, config.Password, config.Database
	connection.Net, connection.Addr = "tcp", net.JoinHostPort(config.Host, strconv.Itoa(int(config.Port)))
	connection.TLS, connection.Logger = tls, &mysql.NopLogger{}
	connection.Timeout = operationTimeout("sql-catalog")
	connection.ReadTimeout, connection.WriteTimeout = postgresBackupTimeout, postgresBackupTimeout
	// Keep AllowAllFiles, MultiStatements and InterpolateParams disabled.
	connection.ConnectionAttributes = "program_name:" + connectionApplicationName
	connector, err := mysql.NewConnector(connection)
	if err != nil {
		return nil, errPostgresRestoreInvalid
	}
	return sql.OpenDB(connector), nil
}

func inspectMySQLRestoreTarget(ctx context.Context, conn *sql.Conn, maintenance source, destination string) (mysqlRestoreTarget, error) {
	var target mysqlRestoreTarget
	flavor, err := mysqlBackupFlavor(ctx, conn)
	if err != nil {
		return target, errMySQLRestoreUnsupported
	}
	target.Flavor = flavor
	var database string
	var role sql.NullString
	err = conn.QueryRowContext(ctx, `SELECT VERSION(),CURRENT_USER(),CURRENT_ROLE(),DATABASE(),
		@@lower_case_table_names,@@hostname,@@server_id`).Scan(&target.Version, &target.Account, &role,
		&database, &target.CaseMode, &target.Hostname, &target.ServerID)
	if err != nil {
		return target, postgresRestoreFailure(ctx)
	}
	user, _, ok := strings.Cut(target.Account, "@")
	if !ok || user != maintenance.User || database != maintenance.Database ||
		target.CaseMode < 0 || target.CaseMode > 2 || role.Valid && role.String != "NONE" {
		return target, errPostgresRestorePermissions
	}
	if flavor == "mysql" {
		var mandatoryRoles string
		var generatePK bool
		err := conn.QueryRowContext(ctx, "SELECT @@server_uuid,@@mandatory_roles,@@sql_generate_invisible_primary_key").
			Scan(&target.InstanceID, &mandatoryRoles, &generatePK)
		if err != nil || mandatoryRoles != "" || generatePK {
			return target, errPostgresRestorePermissions
		}
	}
	if err := verifyMySQLRestoreGrants(ctx, conn, target.Account, maintenance.Database, destination); err != nil {
		return target, err
	}
	var occupied bool
	err = conn.QueryRowContext(ctx, `SELECT EXISTS (SELECT 1 FROM INFORMATION_SCHEMA.SCHEMATA
		WHERE CASE @@lower_case_table_names WHEN 0 THEN BINARY SCHEMA_NAME=BINARY ?
		 ELSE BINARY LOWER(SCHEMA_NAME)=BINARY ? END)`, destination, destination).Scan(&occupied)
	if err != nil {
		return target, postgresRestoreFailure(ctx)
	}
	if occupied {
		return target, errPostgresRestoreOccupied
	}
	return target, nil
}

func verifyMySQLRestoreGrants(ctx context.Context, conn *sql.Conn, account, maintenance, destination string) error {
	rows, err := conn.QueryContext(ctx, "SHOW GRANTS")
	if err != nil {
		return postgresRestoreFailure(ctx)
	}
	defer rows.Close()
	var grants []string
	for rows.Next() {
		var grant string
		if rows.Scan(&grant) != nil || len(grant) > 4096 || len(grants) >= 4 {
			return errPostgresRestorePermissions
		}
		grants = append(grants, grant)
	}
	if rows.Err() != nil {
		return postgresRestoreFailure(ctx)
	}
	if !mysqlRestoreGrantsAllowed(grants, account, maintenance, destination) {
		return errPostgresRestorePermissions
	}
	return nil
}

func mysqlRestoreGrantsAllowed(grants []string, account, maintenance, destination string) bool {
	const global = "*.*"
	maintenance, destination = quote("mysql", maintenance)+".*", quote("mysql", destination)+".*"
	seen := make(map[string]bool)
	for _, grant := range grants {
		text, ok := strings.CutPrefix(grant, "GRANT ")
		if !ok {
			return false
		}
		permissions, scope, ok := strings.Cut(text, " ON ")
		if !ok {
			return false // Role and proxy assignments do not have this shape.
		}
		scope, recipient, ok := strings.Cut(scope, " TO ")
		if !ok || seen[scope] || !mysqlRestoreGrantRecipient(recipient, account, scope == global) {
			return false
		}
		seen[scope] = true
		switch scope {
		case global:
			if permissions != "USAGE" {
				return false
			}
		case maintenance:
			if permissions != "SELECT" {
				return false
			}
		case destination:
			expected := map[string]bool{"CREATE": true, "SELECT": true, "INSERT": true, "ALTER": true, "REFERENCES": true}
			for permission := range strings.SplitSeq(permissions, ", ") {
				if !expected[permission] {
					return false
				}
				delete(expected, permission)
			}
			if len(expected) != 0 {
				return false
			}
		default:
			return false
		}
	}
	return seen[global] && seen[maintenance] && seen[destination]
}

func mysqlRestoreGrantRecipient(text, account string, global bool) bool {
	readPart := func() (string, bool) {
		if len(text) == 0 || text[0] != '`' && text[0] != '\'' {
			return "", false
		}
		quote := text[:1]
		end := quotedEnd(text, 0, text[0], text[0] == '\'')
		if end < 0 || strings.ContainsRune(text[:end], '\\') {
			return "", false
		}
		value := strings.ReplaceAll(text[1:end-1], quote+quote, quote)
		text = text[end:]
		return value, true
	}
	user, ok := readPart()
	if !ok || !strings.HasPrefix(text, "@") {
		return false
	}
	text = text[1:]
	host, ok := readPart()
	if !ok || user+"@"+host != account {
		return false
	}
	if global {
		if remainder, ok := strings.CutPrefix(text, " IDENTIFIED BY PASSWORD "); ok {
			text = remainder
			if _, ok := readPart(); !ok {
				return false
			}
		}
		if text == " REQUIRE SSL" || text == " REQUIRE X509" {
			return true
		}
	}
	return text == ""
}

func mysqlRestoreDigest(config source, target mysqlRestoreTarget, archiveDigest [sha256.Size]byte, review postgresRestoreReview) string {
	public := config.withoutCredentials()
	public.ReadOnly = false
	trust := sha256.Sum256([]byte(config.CACertificatePEM + "\x00" + config.ClientCertificatePEM))
	data, _ := json.Marshal(struct {
		Version int
		Config  source
		Target  mysqlRestoreTarget
		Archive [sha256.Size]byte
		Trust   [sha256.Size]byte
		Review  postgresRestoreReview
	}{1, public, target, archiveDigest, trust, review})
	digest := sha256.Sum256(data)
	return hex.EncodeToString(digest[:])
}

func stageMySQLRestoreArchive(ctx context.Context, path string, input io.Reader) (mysqlBackupManifest, [sha256.Size]byte, int64, error) {
	var manifest mysqlBackupManifest
	var archiveDigest [sha256.Size]byte
	reader := backupReader{ctx: ctx, data: input}
	var header [12]byte
	if _, err := io.ReadFull(reader, header[:]); err != nil || string(header[:8]) != mysqlBackupMagic {
		return manifest, archiveDigest, 0, mysqlRestoreArchiveError(ctx)
	}
	length := binary.BigEndian.Uint32(header[8:])
	if length == 0 || length > mysqlBackupManifestMax {
		return manifest, archiveDigest, 0, errPostgresRestoreArchive
	}
	raw := make([]byte, length)
	if _, err := io.ReadFull(reader, raw); err != nil {
		return manifest, archiveDigest, 0, mysqlRestoreArchiveError(ctx)
	}
	if !utf8.Valid(raw) || !validJSONLSurrogates(raw) {
		return manifest, archiveDigest, 0, errPostgresRestoreArchive
	}
	err := decodeRestoreObject(raw, map[string]any{
		"version": &manifest.Version, "flavor": &manifest.Flavor, "database": &manifest.Database,
		"sql_bytes": &manifest.SQLBytes, "sha256": &manifest.SHA256,
		"character_set": &manifest.CharacterSet, "collation": &manifest.Collation,
	})
	if err != nil || manifest.Version != 1 || manifest.Flavor != "mysql" && manifest.Flavor != "mariadb" ||
		!validBrowseColumnName(manifest.Database) || manifest.SQLBytes <= 0 || !validNativeTransferDigest(manifest.SHA256) ||
		manifest.CharacterSet != "utf8mb4" || !validMySQLRestoreCollation(manifest.Collation) {
		return manifest, archiveDigest, 0, errPostgresRestoreArchive
	}
	headerSize := int64(len(header) + len(raw))
	if manifest.SQLBytes > mysqlBackupArchiveLimit-headerSize {
		return manifest, archiveDigest, 0, errPostgresBackupTooLarge
	}
	captured, err := os.OpenFile(path, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600)
	if err != nil {
		return manifest, archiveDigest, 0, errPostgresRestoreFailed
	}
	sqlHash, archiveHash := sha256.New(), sha256.New()
	_, _ = archiveHash.Write(header[:])
	_, _ = archiveHash.Write(raw)
	size, copyErr := io.Copy(io.MultiWriter(captured, sqlHash, archiveHash), io.LimitReader(reader, manifest.SQLBytes))
	closeErr := captured.Close()
	var tail [1]byte
	_, tailErr := io.ReadFull(reader, tail[:])
	if copyErr != nil || closeErr != nil || size != manifest.SQLBytes || tailErr != io.EOF ||
		hex.EncodeToString(sqlHash.Sum(nil)) != manifest.SHA256 {
		return manifest, archiveDigest, 0, mysqlRestoreArchiveError(ctx)
	}
	copy(archiveDigest[:], archiveHash.Sum(nil))
	return manifest, archiveDigest, headerSize + size, nil
}

func validMySQLRestoreCollation(collation string) bool {
	if len(collation) <= len("utf8mb4_") || len(collation) > 64 || !strings.HasPrefix(collation, "utf8mb4_") {
		return false
	}
	for i := range len(collation) {
		c := collation[i]
		if !(c >= 'a' && c <= 'z' || c >= '0' && c <= '9' || c == '_') {
			return false
		}
	}
	return true
}

func mysqlRestoreArchiveError(ctx context.Context) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	return errPostgresRestoreArchive
}

func readMySQLRestorePlan(ctx context.Context, path string, caseMode int) (mysqlRestorePlan, error) {
	plan := mysqlRestorePlan{byName: make(map[string]*mysqlRestoreTable)}
	file, err := os.Open(path)
	if err != nil {
		return plan, errPostgresRestoreFailed
	}
	defer file.Close()
	nameKeys := make(map[string]bool)
	rows, ddlBytes := 0, 0
	err = scanMySQLRestoreSQL(backupReader{ctx: ctx, data: file}, func(statement string) error {
		parser := mysqlRestoreSQL{text: statement}
		switch {
		case parser.word("CREATE"):
			table, ok := parseMySQLRestoreDDL(&parser)
			if !ok || len(plan.tables) >= mysqlRestoreTableLimit || len(statement) > mysqlRestoreDDLSizeLimit-ddlBytes {
				return errMySQLRestoreUnsupported
			}
			key := table.name
			if caseMode != 0 {
				// Cross-vendor filesystem folding of non-ASCII identifiers
				// is outside this archive subset.
				for _, c := range key {
					if c > 127 {
						return errMySQLRestoreUnsupported
					}
				}
				if caseMode == 1 && key != strings.ToLower(key) {
					return errMySQLRestoreUnsupported
				}
				key = strings.ToLower(key)
			}
			if nameKeys[key] {
				return errMySQLRestoreUnsupported
			}
			nameKeys[key] = true
			ddlBytes += len(statement)
			plan.tables = append(plan.tables, table)
			plan.byName[table.name] = table
		case parser.word("INSERT"):
			table, _, count, ok := parseMySQLRestoreInsert(&parser, plan)
			if !ok || count > mysqlRestoreRowLimit-rows {
				return errMySQLRestoreUnsupported
			}
			table.rows += count
			rows += count
		default:
			return errMySQLRestoreUnsupported
		}
		return nil
	})
	if ctx.Err() != nil {
		return plan, ctx.Err()
	}
	if err != nil || len(plan.tables) == 0 {
		return plan, errMySQLRestoreUnsupported
	}
	for _, table := range plan.tables {
		for _, key := range table.foreignKeys {
			if plan.byName[key.parent] == nil {
				return plan, errMySQLRestoreUnsupported
			}
		}
	}
	return plan, nil
}

func configureMySQLRestore(ctx context.Context, conn *sql.Conn, flavor string) error {
	statements := []string{
		"SET NAMES utf8mb4",
		"SET SESSION time_zone='+00:00'",
		"SET SESSION sql_mode='" + mysqlRestoreMode + "'",
		"SET SESSION foreign_key_checks=1,unique_checks=1,sql_notes=1",
		"SET SESSION lock_wait_timeout=5,innodb_lock_wait_timeout=5",
	}
	if flavor == "mariadb" {
		statements = append(statements, "SET SESSION check_constraint_checks=1")
	}
	for _, statement := range statements {
		if _, err := conn.ExecContext(ctx, statement); err != nil {
			return postgresRestoreFailure(ctx)
		}
	}
	return nil
}

func verifyMySQLRestoreEmpty(ctx context.Context, conn *sql.Conn, destination, collation string) error {
	var schema, actualCollation, charset string
	var tables int
	err := conn.QueryRowContext(ctx, `SELECT SCHEMA_NAME,DEFAULT_CHARACTER_SET_NAME,DEFAULT_COLLATION_NAME,
		(SELECT COUNT(*) FROM INFORMATION_SCHEMA.TABLES WHERE BINARY TABLE_SCHEMA=BINARY ?)
		FROM INFORMATION_SCHEMA.SCHEMATA WHERE BINARY SCHEMA_NAME=BINARY ?`, destination, destination).
		Scan(&schema, &charset, &actualCollation, &tables)
	if err != nil || schema != destination || tables != 0 || charset != "utf8mb4" || actualCollation != collation {
		return postgresRestoreFailure(ctx)
	}
	return nil
}

func mysqlRestoreQualified(quotedDatabase, name string) string {
	return quotedDatabase + "." + quote("mysql", name)
}

func execMySQLRestoreDDL(ctx context.Context, conn *sql.Conn, statement string, result *postgresRestoreResult) error {
	if err := ctx.Err(); err != nil {
		return err
	}
	if _, err := conn.ExecContext(ctx, statement); err != nil {
		var server *mysql.MySQLError
		if !errors.As(err, &server) || ctx.Err() != nil {
			result.Outcome = postgresRestoreUnknown
		}
		return postgresRestoreFailure(ctx)
	}
	return checkMySQLRestoreWarnings(ctx, conn)
}

func checkMySQLRestoreWarnings(ctx context.Context, db queryer) error {
	rows, err := db.QueryContext(ctx, "SHOW WARNINGS LIMIT 1")
	if err != nil {
		return postgresRestoreFailure(ctx)
	}
	defer rows.Close()
	if rows.Next() || rows.Err() != nil {
		return postgresRestoreFailure(ctx)
	}
	return nil
}

func applyMySQLRestoreData(ctx context.Context, p *preparedMySQLRestore, maintenance source, review postgresRestoreReview, database string, result *postgresRestoreResult) error {
	file, err := os.Open(p.path)
	if err != nil {
		return errPostgresRestoreFailed
	}
	defer file.Close()
	tx, err := p.conn.BeginTx(ctx, nil)
	if err != nil {
		return postgresRestoreFailure(ctx)
	}
	defer tx.Rollback()
	err = scanMySQLRestoreSQL(backupReader{ctx: ctx, data: file}, func(statement string) error {
		parser := mysqlRestoreSQL{text: statement}
		if parser.word("CREATE") {
			return nil // DDL was validated and created before starting this transaction.
		}
		if !parser.word("INSERT") {
			return errMySQLRestoreUnsupported
		}
		table, tail, count, ok := parseMySQLRestoreInsert(&parser, p.plan)
		if !ok {
			return errMySQLRestoreUnsupported
		}
		receipt, err := tx.ExecContext(ctx, "INSERT INTO "+mysqlRestoreQualified(database, table.name)+" "+tail)
		if err != nil {
			return postgresRestoreFailure(ctx)
		}
		affected, err := receipt.RowsAffected()
		if err != nil || affected != int64(count) {
			return errPostgresRestoreFailed
		}
		return checkMySQLRestoreWarnings(ctx, tx)
	})
	if err != nil {
		if ctx.Err() != nil {
			return ctx.Err()
		}
		return err
	}
	if err := authorizeMySQLRestore(maintenance, review.Destination, review.Environment); err != nil {
		return err
	}
	if err := tx.Commit(); err != nil {
		result.Outcome = postgresRestoreUnknown
		return postgresRestoreFailure(ctx)
	}
	return nil
}

func verifyMySQLRestoredTarget(ctx context.Context, p *preparedMySQLRestore, destination, database string) error {
	var tableCount int
	err := p.conn.QueryRowContext(ctx, `SELECT COUNT(*) FROM INFORMATION_SCHEMA.TABLES
		WHERE BINARY TABLE_SCHEMA=BINARY ?`, destination).Scan(&tableCount)
	if err != nil || tableCount != len(p.plan.tables) {
		return postgresRestoreFailure(ctx)
	}
	for _, table := range p.plan.tables {
		var engine string
		var rows int
		err := p.conn.QueryRowContext(ctx, `SELECT t.ENGINE
			FROM INFORMATION_SCHEMA.TABLES t WHERE BINARY t.TABLE_SCHEMA=BINARY ?
			AND BINARY t.TABLE_NAME=BINARY ? AND t.TABLE_TYPE='BASE TABLE'`, destination, table.name).Scan(&engine)
		if err != nil || engine != "InnoDB" {
			return postgresRestoreFailure(ctx)
		}
		if err := verifyMySQLRestoredTable(ctx, p.conn, destination, table); err != nil {
			return err
		}
		err = p.conn.QueryRowContext(ctx, "SELECT COUNT(*) FROM "+mysqlRestoreQualified(database, table.name)).Scan(&rows)
		if err != nil || table.rows != rows {
			return postgresRestoreFailure(ctx)
		}
	}
	return nil
}

func verifyMySQLRestoredTable(ctx context.Context, conn *sql.Conn, destination string, table *mysqlRestoreTable) error {
	columns, err := conn.QueryContext(ctx, `SELECT COLUMN_NAME FROM INFORMATION_SCHEMA.COLUMNS
		WHERE BINARY TABLE_SCHEMA=BINARY ? AND BINARY TABLE_NAME=BINARY ?
		ORDER BY ORDINAL_POSITION`, destination, table.name)
	if err != nil {
		return postgresRestoreFailure(ctx)
	}
	for _, field := range table.fields {
		var actual string
		if !columns.Next() || columns.Scan(&actual) != nil || actual != field {
			_ = columns.Close()
			return postgresRestoreFailure(ctx)
		}
	}
	if extra := columns.Next(); columns.Close() != nil || columns.Err() != nil || extra {
		return postgresRestoreFailure(ctx)
	}

	indexes, err := conn.QueryContext(ctx, `SELECT DISTINCT BINARY INDEX_NAME,NON_UNIQUE
		FROM INFORMATION_SCHEMA.STATISTICS WHERE BINARY TABLE_SCHEMA=BINARY ? AND BINARY TABLE_NAME=BINARY ?`,
		destination, table.name)
	if err != nil {
		return postgresRestoreFailure(ctx)
	}
	count := 0
	for indexes.Next() {
		var name string
		var nonUnique bool
		if err := indexes.Scan(&name, &nonUnique); err != nil {
			_ = indexes.Close()
			return postgresRestoreFailure(ctx)
		}
		if unique, known := table.indexes[name]; !known || unique == nonUnique {
			_ = indexes.Close()
			return postgresRestoreFailure(ctx)
		}
		count++
	}
	if indexes.Close() != nil || indexes.Err() != nil || count != len(table.indexes) {
		return postgresRestoreFailure(ctx)
	}

	constraints, err := conn.QueryContext(ctx, `SELECT CONSTRAINT_NAME,CONSTRAINT_TYPE FROM INFORMATION_SCHEMA.TABLE_CONSTRAINTS
		WHERE BINARY TABLE_SCHEMA=BINARY ? AND BINARY TABLE_NAME=BINARY ?
		  AND CONSTRAINT_TYPE IN ('CHECK','FOREIGN KEY')`, destination, table.name)
	if err != nil {
		return postgresRestoreFailure(ctx)
	}
	defer constraints.Close()
	seenChecks, seenKeys := make(map[string]bool), make(map[string]bool)
	for constraints.Next() {
		var name, kind string
		if err := constraints.Scan(&name, &kind); err != nil {
			return postgresRestoreFailure(ctx)
		}
		if kind == "CHECK" {
			seenChecks[name] = true
		} else {
			seenKeys[name] = true
		}
	}
	if constraints.Err() != nil || len(seenChecks) != table.checks || len(seenKeys) != len(table.foreignKeys) {
		return postgresRestoreFailure(ctx)
	}
	for _, name := range table.namedChecks {
		if !seenChecks[name] {
			return postgresRestoreFailure(ctx)
		}
	}
	for _, key := range table.foreignKeys {
		if !seenKeys[key.name] {
			return postgresRestoreFailure(ctx)
		}
	}
	return nil
}
