package main

import (
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"runtime"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"
)

const (
	mysqlBackupMagic        = "CYMYSQL1"
	mysqlBackupManifestMax  = 4096
	mysqlBackupMaxTables    = 256
	mysqlBackupArchiveLimit = postgresBackupArchiveLimit
)

// A controlled test build can link in a fixture-specific absolute client
// directory. Release builds use only the fixed installation paths below.
var mysqlToolBuildRoot string

var errMySQLBackupUnsupported = errors.New("This database or connection is outside the supported MySQL or MariaDB backup scope.")

type mysqlBackupManifest struct {
	Version      int    `json:"version"`
	Flavor       string `json:"flavor"`
	Database     string `json:"database"`
	CharacterSet string `json:"character_set"`
	Collation    string `json:"collation"`
	SQLBytes     int64  `json:"sql_bytes"`
	SHA256       string `json:"sha256"`
}

type mysqlTools struct {
	dump, restore string
	environment   []string // Set only by disposable test fixtures.
}

func mysqlBackupTools(flavor string) (mysqlTools, error) {
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	return discoverMySQLBackupTools(ctx, flavor)
}

func discoverMySQLBackupTools(ctx context.Context, flavor string) (mysqlTools, error) {
	dump, restore := "mysqldump", "mysql"
	if flavor == "mariadb" {
		dump, restore = "mariadb-dump", "mariadb"
	} else if flavor != "mysql" {
		return mysqlTools{}, errMySQLBackupUnsupported
	}
	var directories []string
	if filepath.IsAbs(mysqlToolBuildRoot) {
		directories = append(directories, filepath.Join(mysqlToolBuildRoot, flavor))
	}
	switch runtime.GOOS {
	case "darwin":
		formula := flavor + "@8.4"
		if flavor == "mariadb" {
			formula = "mariadb@11.8"
		}
		for _, base := range []string{"/opt/homebrew", "/usr/local"} {
			directories = append(directories, filepath.Join(base, "opt", formula, "bin"),
				filepath.Join(base, "opt", flavor, "bin"), filepath.Join(base, "bin"))
		}
		if flavor == "mysql" {
			directories = append(directories, "/usr/local/mysql/bin")
		}
	case "linux":
		directories = append(directories, "/usr/bin", "/usr/local/mysql/bin", "/usr/local/bin")
	case "windows":
		if flavor == "mysql" {
			directories = append(directories, windowsRecoveryToolLocations("MySQL", "MySQL Server 8.4", "bin")...)
		} else {
			directories = append(directories, windowsRecoveryToolLocations("MariaDB 11.8", "bin")...)
		}
	}
	for _, dir := range directories {
		pair := mysqlTools{dump: recoveryToolPath(dir, dump), restore: recoveryToolPath(dir, restore)}
		if executablePostgresTool(pair.dump) && executablePostgresTool(pair.restore) && pair.isCompatible(ctx, flavor) {
			return pair, nil
		}
	}
	return mysqlTools{}, errPostgresToolsUnavailable
}

var mysqlBackupVersionPattern = regexp.MustCompile(`(?i)([0-9]+)\.([0-9]+)\.([0-9]+)`)

func mysqlBackupVersion(text, flavor string) string {
	version := mysqlBackupVersionPattern.FindStringSubmatch(text)
	if len(version) != 4 || strings.Contains(strings.ToLower(text), "mariadb") != (flavor == "mariadb") {
		return ""
	}
	major, _ := strconv.Atoi(version[1])
	minor, _ := strconv.Atoi(version[2])
	if flavor == "mysql" && major == 8 && minor >= 4 || flavor == "mariadb" && major == 11 && minor >= 8 {
		return version[0]
	}
	return ""
}

func (tools mysqlTools) isCompatible(ctx context.Context, flavor string) bool {
	version := func(path string) string {
		var output strings.Builder
		command := tools.command(ctx, path, "--no-defaults", "--version")
		command.Stdout = &postgresBackupLimitWriter{target: &output, remaining: 4096}
		if err := command.Run(); err != nil {
			return ""
		}
		return mysqlBackupVersion(output.String(), flavor)
	}
	dumpVersion := version(tools.dump)
	return dumpVersion != "" && dumpVersion == version(tools.restore)
}

func mysqlUtilityCommand(ctx context.Context, executable string, args ...string) *exec.Cmd {
	return postgresUtilityCommand(ctx, executable, args...)
}

func (tools mysqlTools) command(ctx context.Context, executable string, args ...string) *exec.Cmd {
	command := mysqlUtilityCommand(ctx, executable, args...)
	command.Env = append(command.Env, tools.environment...)
	return command
}

func mysqlUtilityOptions(config source, flavor, scratch string) (string, error) {
	if config.Engine != "mysql" || config.Path != "" || config.SSHBastion != "" || config.LocalPlaintext || config.CACertificatePEM == "" ||
		config.Port == 0 || !validBrowseColumnName(config.Database) || config.User == "" || !filepath.IsAbs(scratch) {
		return "", errMySQLBackupUnsupported
	}
	if _, ok := normalizedDatabasePolicyHost(config.Host); !ok {
		return "", errMySQLBackupUnsupported
	}
	if _, err := tlsSettings(config); err != nil {
		return "", errMySQLBackupUnsupported
	}
	if !privateRecoveryScratch(scratch) {
		return "", errMySQLBackupUnsupported
	}
	ca := filepath.Join(scratch, "mysql-ca.pem")
	if err := writePostgresPrivateFile(ca, config.CACertificatePEM); err != nil {
		return "", errPostgresBackupFailed
	}
	var options strings.Builder
	options.WriteString("[client]\nprotocol=TCP\ntls-version=TLSv1.2,TLSv1.3\n")
	switch flavor {
	case "mysql":
		options.WriteString("ssl-mode=VERIFY_IDENTITY\n")
	case "mariadb":
		options.WriteString("ssl\nssl-verify-server-cert\n")
	default:
		return "", errMySQLBackupUnsupported
	}
	fields := [][2]string{{"host", config.Host}, {"port", strconv.Itoa(int(config.Port))}, {"user", config.User}, {"password", config.Password}, {"ssl-ca", ca}}
	if config.hasClientTLSIdentity() {
		cert, key := filepath.Join(scratch, "mysql-cert.pem"), filepath.Join(scratch, "mysql-key.pem")
		if err := writePostgresPrivateFile(cert, config.ClientCertificatePEM); err != nil {
			return "", errPostgresBackupFailed
		}
		if err := writePostgresPrivateFile(key, config.ClientPrivateKeyPEM); err != nil {
			return "", errPostgresBackupFailed
		}
		fields = append(fields, [2]string{"ssl-cert", cert}, [2]string{"ssl-key", key})
	}
	for _, field := range fields {
		quoted, ok := mysqlUtilityOptionValue(field[1])
		if !ok {
			return "", errMySQLBackupUnsupported
		}
		fmt.Fprintf(&options, "%s=%s\n", field[0], quoted)
	}
	path := filepath.Join(scratch, "mysql-client.cnf")
	if err := writePostgresPrivateFile(path, options.String()); err != nil {
		return "", errPostgresBackupFailed
	}
	return path, nil
}

func mysqlUtilityOptionValue(value string) (string, bool) {
	if !utf8.ValidString(value) || strings.ContainsAny(value, "\x00\r\n") {
		return "", false
	}
	escaped := strings.NewReplacer(`\`, `\\`, `"`, `\"`).Replace(value)
	return `"` + escaped + `"`, true
}

func mysqlBackupFlavor(ctx context.Context, db interface {
	QueryRowContext(context.Context, string, ...any) *sql.Row
}) (string, error) {
	var version, comment string
	if err := db.QueryRowContext(ctx, "SELECT VERSION(),@@version_comment").Scan(&version, &comment); err != nil {
		return "", errPostgresBackupFailed
	}
	if flavor := mysqlServerFlavor(version, comment); flavor != "" {
		return flavor, nil
	}
	return "", errMySQLBackupUnsupported
}

func mysqlServerFlavor(version, comment string) string {
	if strings.Contains(strings.ToLower(version), "mariadb") {
		if mysqlBackupVersion(version, "mariadb") != "" {
			return "mariadb"
		}
	} else if mysqlBackupVersion(version, "mysql") != "" {
		comment = strings.ToLower(comment)
		if strings.Contains(comment, "mysql community server") || strings.Contains(comment, "mysql enterprise server") || comment == "homebrew" {
			return "mysql"
		}
	}
	return ""
}

func writeMySQLBackup(ctx context.Context, config source, output io.Writer) (*backupResult, error) {
	return writeMySQLBackupWithTools(ctx, config, output, discoverMySQLBackupTools)
}

func writeMySQLBackupWithTools(ctx context.Context, config source, output io.Writer, resolve func(context.Context, string) (mysqlTools, error)) (*backupResult, error) {
	if !config.ReadOnly || config.Engine != "mysql" || config.LocalPlaintext || config.SSHBastion != "" || config.CACertificatePEM == "" || config.Path != "" {
		return nil, errMySQLBackupUnsupported
	}
	ctx, cancel := context.WithTimeout(ctx, postgresBackupTimeout)
	defer cancel()
	scratch, cleanup, err := newRecoveryScratch("dataflect-mysql-backup-")
	if err != nil {
		return nil, errPostgresBackupFailed
	}
	defer cleanup()
	stagedPath := filepath.Join(scratch, "snapshot.sql")
	manifest, err := stageMySQLBackup(ctx, config, scratch, stagedPath, resolve)
	if err != nil {
		return nil, err
	}
	data, err := json.Marshal(manifest)
	if err != nil || len(data) > mysqlBackupManifestMax {
		return nil, errPostgresArchiveInvalid
	}
	size := int64(len(mysqlBackupMagic)+4+len(data)) + manifest.SQLBytes
	if size > mysqlBackupArchiveLimit {
		return nil, errPostgresBackupTooLarge
	}
	file, err := os.Open(stagedPath)
	if err != nil {
		return nil, errPostgresArchiveInvalid
	}
	defer file.Close()
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	var length [4]byte
	binary.BigEndian.PutUint32(length[:], uint32(len(data)))
	for _, header := range [][]byte{[]byte(mysqlBackupMagic), length[:], data} {
		if err := writeExportBytes(output, header); err != nil {
			return nil, err
		}
	}
	copied, err := io.Copy(output, backupReader{ctx: ctx, data: file})
	if err != nil {
		return nil, err
	}
	if copied != manifest.SQLBytes {
		return nil, errPostgresArchiveInvalid
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	return &backupResult{Bytes: size, Verified: true}, nil
}

func stageMySQLBackup(ctx context.Context, config source, scratch, archive string, resolve func(context.Context, string) (mysqlTools, error)) (mysqlBackupManifest, error) {
	if err := ctx.Err(); err != nil {
		return mysqlBackupManifest{}, err
	}
	db, err := connect(config, "native-mysql-backup")
	if err != nil {
		return mysqlBackupManifest{}, errPostgresBackupFailed
	}
	defer db.Close()
	catalog, err := db.Conn(ctx)
	if err != nil {
		return mysqlBackupManifest{}, errPostgresBackupFailed
	}
	defer catalog.Close()
	flavor, err := mysqlBackupFlavor(ctx, catalog)
	if err != nil {
		return mysqlBackupManifest{}, fmt.Errorf("determine backup server flavor: %w", err)
	}
	toolContext, stop := context.WithTimeout(ctx, 5*time.Second)
	tools, err := resolve(toolContext, flavor)
	stop()
	if err != nil {
		return mysqlBackupManifest{}, err
	}
	options, err := mysqlUtilityOptions(config, flavor, scratch)
	if err != nil {
		return mysqlBackupManifest{}, fmt.Errorf("prepare backup client options: %w", err)
	}
	// Keep the same connection holding the engine's DDL fence across the
	// inventory, logical snapshot and final inventory check. These sessions
	// target one directly addressed server, without a database traffic proxy.
	release, err := acquireMySQLBackupFence(ctx, catalog, flavor)
	if err != nil {
		return mysqlBackupManifest{}, fmt.Errorf("acquire backup DDL fence: %w", err)
	}
	defer release()
	characterSet, collation, err := mysqlBackupDatabaseDefaults(ctx, catalog, flavor)
	if err != nil {
		return mysqlBackupManifest{}, fmt.Errorf("validate backup database defaults: %w", err)
	}
	tables, err := inspectMySQLBackupScope(ctx, catalog, config.Database)
	if err != nil {
		return mysqlBackupManifest{}, fmt.Errorf("validate backup inventory: %w", err)
	}
	var caseMode int
	if err := catalog.QueryRowContext(ctx, "SELECT @@lower_case_table_names").Scan(&caseMode); err != nil || caseMode < 0 || caseMode > 2 {
		return mysqlBackupManifest{}, errMySQLBackupUnsupported
	}
	manifest, err := dumpMySQLBackup(ctx, tools, flavor, config.Database, scratch, options, archive, tables, caseMode)
	if err != nil {
		return mysqlBackupManifest{}, fmt.Errorf("create recovery archive: %w", err)
	}
	after, err := inspectMySQLBackupScope(ctx, catalog, config.Database)
	if err != nil || !sameMySQLBackupInventory(tables, after) {
		return mysqlBackupManifest{}, errMySQLBackupUnsupported
	}
	setAfter, collationAfter, err := mysqlBackupDatabaseDefaults(ctx, catalog, flavor)
	if err != nil || setAfter != characterSet || collationAfter != collation {
		return mysqlBackupManifest{}, errMySQLBackupUnsupported
	}
	manifest.CharacterSet, manifest.Collation = characterSet, collation
	return manifest, nil
}

func mysqlBackupDatabaseDefaults(ctx context.Context, conn *sql.Conn, flavor string) (string, string, error) {
	var charset, collation string
	err := conn.QueryRowContext(ctx, `SELECT DEFAULT_CHARACTER_SET_NAME,DEFAULT_COLLATION_NAME
		FROM INFORMATION_SCHEMA.SCHEMATA WHERE BINARY SCHEMA_NAME=BINARY DATABASE()`).Scan(&charset, &collation)
	if err != nil || charset != "utf8mb4" || !strings.HasPrefix(collation, "utf8mb4_") || len(collation) > 64 {
		return "", "", errMySQLBackupUnsupported
	}
	for _, char := range []byte(collation) {
		if !(char >= 'a' && char <= 'z' || char >= '0' && char <= '9' || char == '_') {
			return "", "", errMySQLBackupUnsupported
		}
	}
	exists, err := mysqlRecoveryCollationExists(ctx, conn, flavor, charset, collation)
	if err != nil || !exists {
		return "", "", errMySQLBackupUnsupported
	}
	return charset, collation, nil
}

func mysqlRecoveryCollationExists(ctx context.Context, conn *sql.Conn, flavor, charset, collation string) (bool, error) {
	catalog, name := "COLLATIONS", "COLLATION_NAME"
	if flavor == "mariadb" {
		// A shared MariaDB UCA collation can have NULL charset in COLLATIONS.
		catalog, name = "COLLATION_CHARACTER_SET_APPLICABILITY", "FULL_COLLATION_NAME"
	}
	var exists bool
	err := conn.QueryRowContext(ctx, "SELECT EXISTS (SELECT 1 FROM INFORMATION_SCHEMA."+catalog+
		" WHERE BINARY CHARACTER_SET_NAME=BINARY ? AND BINARY "+name+"=BINARY ?)",
		charset, collation).Scan(&exists)
	return exists, err
}

func acquireMySQLBackupFence(ctx context.Context, conn *sql.Conn, flavor string) (func(), error) {
	lockContext, cancel := context.WithTimeout(ctx, 6*time.Second)
	defer cancel()
	if _, err := conn.ExecContext(lockContext, "SET SESSION lock_wait_timeout=5"); err != nil {
		return nil, errMySQLBackupUnsupported
	}
	var acquire []string
	var unlock string
	if flavor == "mysql" {
		acquire, unlock = []string{"LOCK INSTANCE FOR BACKUP"}, "UNLOCK INSTANCE"
	} else {
		acquire, unlock = []string{"BACKUP STAGE START", "BACKUP STAGE BLOCK_DDL"}, "BACKUP STAGE END"
	}
	release := func() {
		cleanup, done := context.WithTimeout(context.Background(), time.Second)
		defer done()
		_, _ = conn.ExecContext(cleanup, unlock)
	}
	for i, statement := range acquire {
		if _, err := conn.ExecContext(lockContext, statement); err != nil {
			if i > 0 {
				release()
			}
			if ctx.Err() != nil {
				return nil, ctx.Err()
			}
			return nil, errMySQLBackupUnsupported
		}
	}
	return release, nil
}

type mysqlBackupInventory map[string]string

func inspectMySQLBackupScope(ctx context.Context, conn *sql.Conn, database string) (mysqlBackupInventory, error) {
	var actual, mode string
	if err := conn.QueryRowContext(ctx, "SELECT DATABASE(),@@session.sql_mode").Scan(&actual, &mode); err != nil || actual != database {
		return nil, errMySQLBackupUnsupported
	}
	switch strings.ToLower(database) {
	case "mysql", "sys", "information_schema", "performance_schema", "ndbinfo":
		return nil, errMySQLBackupUnsupported
	}
	for _, flag := range strings.Split(mode, ",") {
		switch flag {
		case "ANSI_QUOTES", "NO_TABLE_OPTIONS", "NO_FIELD_OPTIONS", "NO_KEY_OPTIONS", "ORACLE":
			return nil, errMySQLBackupUnsupported
		}
	}
	// Privilege-filtered metadata alone cannot prove objects are absent.
	// Demand direct schema grants which expose the inventory even if the
	// author has no relationship to the underlying definers.
	const grantee = `CONCAT(QUOTE(LEFT(CURRENT_USER(),CHAR_LENGTH(CURRENT_USER())-
		CHAR_LENGTH(SUBSTRING_INDEX(CURRENT_USER(),'@',-1))-1)), '@', QUOTE(SUBSTRING_INDEX(CURRENT_USER(),'@',-1)))`
	var grants int
	if err := conn.QueryRowContext(ctx, `SELECT COUNT(DISTINCT PRIVILEGE_TYPE) FROM INFORMATION_SCHEMA.SCHEMA_PRIVILEGES
		WHERE BINARY TABLE_SCHEMA=BINARY DATABASE() AND BINARY GRANTEE=BINARY `+grantee+`
		AND PRIVILEGE_TYPE IN ('SELECT','TRIGGER','EVENT','EXECUTE')`).Scan(&grants); err != nil || grants != 4 {
		return nil, errMySQLBackupUnsupported
	}
	var unsupported bool
	if err := conn.QueryRowContext(ctx, `SELECT EXISTS (
		SELECT 1 FROM INFORMATION_SCHEMA.TRIGGERS WHERE BINARY TRIGGER_SCHEMA=BINARY DATABASE()
	) OR EXISTS (
		SELECT 1 FROM INFORMATION_SCHEMA.ROUTINES WHERE BINARY ROUTINE_SCHEMA=BINARY DATABASE()
	) OR EXISTS (
		SELECT 1 FROM INFORMATION_SCHEMA.EVENTS WHERE BINARY EVENT_SCHEMA=BINARY DATABASE()
	)`).Scan(&unsupported); err != nil || unsupported {
		return nil, errMySQLBackupUnsupported
	}
	rows, err := conn.QueryContext(ctx, `SELECT TABLE_NAME,TABLE_TYPE,COALESCE(ENGINE,''),COALESCE(CREATE_OPTIONS,'')
		FROM INFORMATION_SCHEMA.TABLES WHERE `+mysqlCurrentSchema+` ORDER BY BINARY TABLE_NAME LIMIT 257`)
	if err != nil {
		return nil, errMySQLBackupUnsupported
	}
	var names []string
	for rows.Next() {
		var name, kind, engine, options string
		if err := rows.Scan(&name, &kind, &engine, &options); err != nil || kind != "BASE TABLE" || engine != "InnoDB" ||
			!validBrowseColumnName(name) || strings.ContainsAny(name, "\r\n") ||
			strings.Contains(strings.ToLower(options), "partitioned") || len(names) == mysqlBackupMaxTables {
			rows.Close()
			return nil, errMySQLBackupUnsupported
		}
		names = append(names, name)
	}
	if err := errors.Join(rows.Err(), rows.Close()); err != nil || len(names) == 0 {
		return nil, errMySQLBackupUnsupported
	}
	tableNames := make(map[string]bool, len(names))
	for _, name := range names {
		tableNames[name] = true
	}
	inventory := make(mysqlBackupInventory, len(names))
	definitionBytes := 0
	for _, name := range names {
		definition, err := inspectMySQLBackupTable(ctx, conn, database, name, mode, tableNames)
		if err != nil {
			return nil, err
		}
		definitionBytes += len(definition)
		if definitionBytes > mysqlRestoreDDLSizeLimit {
			return nil, errMySQLBackupUnsupported
		}
		inventory[name] = definition
	}
	return inventory, nil
}

func inspectMySQLBackupTable(ctx context.Context, conn *sql.Conn, database, name, mode string, tables map[string]bool) (string, error) {
	item := object{Schema: database, Name: name, Kind: "table"}
	var returned, definition string
	if err := conn.QueryRowContext(ctx, "SHOW CREATE TABLE "+qualified("mysql", item)).Scan(&returned, &definition); err != nil ||
		returned != name || len(definition) > mysqlRelationshipDDLByteLimit {
		return "", errMySQLBackupUnsupported
	}
	escape := !strings.Contains(","+mode+",", ",NO_BACKSLASH_ESCAPES,")
	clauses, suffix, ok := mysqlAppendClauses(definition, name, false, escape)
	if !ok || len(clauses) == 0 {
		return "", errMySQLBackupUnsupported
	}
	upperSuffix := strings.ToUpper(suffix)
	for _, option := range []string{"TABLESPACE", "DATA DIRECTORY", "INDEX DIRECTORY", "PARTITION BY", "CONNECTION=", "SECONDARY_ENGINE", "SYSTEM VERSIONING"} {
		if strings.Contains(upperSuffix, option) {
			return "", errMySQLBackupUnsupported
		}
	}
	declared, _ := mysqlCreateTableFields(definition, false, escape)
	// Compare declarations against all native metadata rows. A referenced
	// table that is invisible or lies outside the source is never copied.
	if err := verifyMySQLBackupForeignKeys(ctx, conn, database, name, declared, tables); err != nil {
		return "", err
	}
	normalized, ok := mysqlSchemaWithoutAutoIncrement(definition, false, escape)
	if !ok {
		return "", errMySQLBackupUnsupported
	}
	return normalized, nil
}

func verifyMySQLBackupForeignKeys(ctx context.Context, conn *sql.Conn, database, name string, declared map[string]int, tables map[string]bool) error {
	rows, err := conn.QueryContext(ctx, `SELECT CONSTRAINT_NAME,REFERENCED_TABLE_SCHEMA,REFERENCED_TABLE_NAME
		FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE WHERE
		TABLE_SCHEMA=? AND TABLE_NAME=? AND BINARY TABLE_SCHEMA=BINARY ? AND BINARY TABLE_NAME=BINARY ?
		AND REFERENCED_TABLE_NAME IS NOT NULL LIMIT 8193`, database, name, database, name)
	if err != nil {
		return errMySQLBackupUnsupported
	}
	defer rows.Close()
	found := make(map[string]int)
	for rows.Next() {
		var key, schema, table string
		if err := rows.Scan(&key, &schema, &table); err != nil || schema != database || !tables[table] || declared[key] == 0 {
			return errMySQLBackupUnsupported
		}
		found[key]++
		if found[key] > declared[key] {
			return errMySQLBackupUnsupported
		}
	}
	if err := rows.Err(); err != nil || len(found) != len(declared) {
		return errMySQLBackupUnsupported
	}
	for key, size := range declared {
		if found[key] != size {
			return errMySQLBackupUnsupported
		}
	}
	return nil
}

func sameMySQLBackupInventory(before, after mysqlBackupInventory) bool {
	if len(before) != len(after) {
		return false
	}
	for table, definition := range before {
		if after[table] != definition {
			return false
		}
	}
	return true
}

func mysqlDumpArguments(flavor, options, database string) []string {
	args := []string{"--defaults-file=" + options}
	if flavor == "mysql" {
		args = append(args, "--no-login-paths", "--set-gtid-purged=OFF", "--skip-column-statistics")
	}
	return append(args, "--single-transaction", "--quick", "--hex-blob", "--tz-utc", "--default-character-set=utf8mb4",
		"--no-tablespaces", "--skip-triggers", "--skip-routines", "--skip-events", "--skip-add-drop-table",
		"--skip-add-locks", "--skip-disable-keys", "--skip-lock-tables", "--skip-comments", "--", database)
}

func dumpMySQLBackup(ctx context.Context, tools mysqlTools, flavor, database, scratch, options, archive string, tables mysqlBackupInventory, caseMode int) (mysqlBackupManifest, error) {
	file, err := os.OpenFile(archive, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600)
	if err != nil {
		return mysqlBackupManifest{}, errPostgresBackupFailed
	}
	hash := sha256.New()
	bounded := postgresBackupLimitWriter{target: io.MultiWriter(file, hash), remaining: mysqlBackupArchiveLimit}
	command := tools.command(ctx, tools.dump, mysqlDumpArguments(flavor, options, database)...)
	setRecoveryUtilityScratch(command, scratch)
	command.Env = append(command.Env, "HOME="+scratch)
	command.Stdout = &bounded
	var warning mysqlDumpWarning
	command.Stderr = &warning
	err = command.Run()
	closeErr := file.Close()
	switch {
	case ctx.Err() != nil:
		return mysqlBackupManifest{}, ctx.Err()
	case bounded.exceeded:
		return mysqlBackupManifest{}, errPostgresBackupTooLarge
	case err != nil || closeErr != nil || warning.present:
		return mysqlBackupManifest{}, errPostgresBackupFailed
	}
	size := int64(mysqlBackupArchiveLimit) - bounded.remaining
	if size <= 0 {
		return mysqlBackupManifest{}, errPostgresArchiveInvalid
	}
	if err := verifyMySQLBackupOutput(ctx, archive, tables, caseMode); err != nil {
		return mysqlBackupManifest{}, err
	}
	return mysqlBackupManifest{Version: 1, Flavor: flavor, Database: database, SQLBytes: size, SHA256: hex.EncodeToString(hash.Sum(nil))}, nil
}

type mysqlDumpWarning struct {
	present bool
}

func (warning *mysqlDumpWarning) Write(data []byte) (int, error) {
	warning.present = warning.present || len(data) != 0
	return len(data), nil
}

func verifyMySQLBackupOutput(ctx context.Context, archive string, tables mysqlBackupInventory, caseMode int) error {
	plan, err := readMySQLRestorePlan(ctx, archive, caseMode)
	if err != nil {
		if ctx.Err() != nil {
			return ctx.Err()
		}
		return errMySQLBackupUnsupported
	}
	if len(plan.tables) != len(tables) {
		return errPostgresArchiveInvalid
	}
	for _, table := range plan.tables {
		if tables[table.name] == "" {
			return errPostgresArchiveInvalid
		}
	}
	return nil
}
