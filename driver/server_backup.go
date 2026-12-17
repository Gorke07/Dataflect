package main

import (
	"context"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"
)

const (
	postgresBackupArchiveLimit = 512 << 20
	postgresBackupVerifyLimit  = 8 << 30
	postgresBackupTimeout      = 5 * time.Minute
)

var (
	errPostgresToolsUnavailable = errors.New("Install PostgreSQL client tools to use server backups.")
	errPostgresBackupConnection = errors.New("Choose a direct PostgreSQL connection with verified TLS and supported credentials.")
	errPostgresBackupFailed     = errors.New("PostgreSQL could not complete the backup. Check connection, access and client version.")
	errPostgresBackupTooLarge   = errors.New("The PostgreSQL backup exceeds the supported size or verification limits.")
	errPostgresArchiveInvalid   = errors.New("The PostgreSQL custom backup could not be verified.")
)

type postgresTools struct {
	dump    string
	restore string
}

func postgresBackupTools() (postgresTools, error) {
	return postgresBackupToolsWithin(context.Background())
}

func postgresBackupToolsWithin(parent context.Context) (postgresTools, error) {
	ctx, cancel := context.WithTimeout(parent, 5*time.Second)
	defer cancel()
	tools, err := findPostgresBackupTools(ctx)
	if parent.Err() != nil {
		return postgresTools{}, parent.Err()
	}
	return tools, err
}

func findPostgresBackupTools(ctx context.Context) (postgresTools, error) {
	for _, location := range postgresToolLocations() {
		if ctx.Err() != nil {
			break
		}
		dump, restore := recoveryToolPath(location, "pg_dump"), recoveryToolPath(location, "pg_restore")
		if !executablePostgresTool(dump) || !executablePostgresTool(restore) {
			continue
		}
		if runtime.GOOS == "windows" {
			version := postgresRecoveryToolVersion(ctx, dump, "pg_dump")
			if version == "" || version != postgresRecoveryToolVersion(ctx, restore, "pg_restore") {
				continue
			}
		}
		return postgresTools{dump: dump, restore: restore}, nil
	}
	return postgresTools{}, errPostgresToolsUnavailable
}

func postgresToolLocations() []string {
	var locations []string
	switch runtime.GOOS {
	case "darwin":
		// Prefer the newest distribution pair; a single Homebrew bin can
		// be linked to an older major even with a newer keg installed.
		for major := 30; major >= 14; major-- {
			locations = append(locations,
				fmt.Sprintf("/opt/homebrew/opt/postgresql@%d/bin", major),
				fmt.Sprintf("/usr/local/opt/postgresql@%d/bin", major),
				fmt.Sprintf("/Library/PostgreSQL/%d/bin", major))
		}
		locations = append(locations, "/Applications/Postgres.app/Contents/Versions/latest/bin",
			"/opt/homebrew/opt/libpq/bin", "/usr/local/opt/libpq/bin", "/opt/homebrew/bin", "/usr/local/bin")
	case "linux":
		for major := 30; major >= 14; major-- {
			locations = append(locations, fmt.Sprintf("/usr/lib/postgresql/%d/bin", major), fmt.Sprintf("/usr/pgsql-%d/bin", major))
		}
		locations = append(locations, "/usr/bin", "/usr/local/pgsql/bin", "/usr/local/bin")
	case "windows":
		programFiles := windowsRecoveryToolLocations()
		for major := 30; major >= 14; major-- {
			for _, root := range programFiles {
				locations = append(locations, filepath.Join(root, "PostgreSQL", strconv.Itoa(major), "bin"))
			}
		}
	}
	return locations
}

func requirePostgresRecoveryTrust(ctx context.Context, config source, tool, name string) error {
	if config.CACertificatePEM != "" {
		return nil
	}
	versionContext, cancel := context.WithTimeout(ctx, 5*time.Second)
	defer cancel()
	version, _, _ := strings.Cut(postgresRecoveryToolVersion(versionContext, tool, name), " ")
	if err := ctx.Err(); err != nil {
		return err
	}
	major, minor, ok := strings.Cut(version, ".")
	majorNumber, majorErr := strconv.Atoi(major)
	_, minorErr := strconv.ParseUint(minor, 10, 32)
	// libpq versions before 16 interpret "system" as a certificate file path.
	if !ok || majorErr != nil || minorErr != nil || majorNumber < 16 {
		return errPostgresToolsUnavailable
	}
	return nil
}

func postgresUtilityCommand(ctx context.Context, executable string, args ...string) *exec.Cmd {
	command := exec.CommandContext(ctx, executable, args...)
	command.Dir = filepath.Dir(executable)
	command.Env = []string{"LC_ALL=C"}
	configureRecoveryUtilityPlatform(command)
	command.WaitDelay = time.Second
	// Leave Stderr detached. PostgreSQL and the tools can include server
	// response secrets, row data, filesystem paths and relation names.
	return command
}

func postgresUtilityConnection(config source, scratch string) ([]string, error) {
	if config.Engine != "postgres" || config.Path != "" || config.SSHBastion != "" || config.LocalPlaintext ||
		config.Port == 0 || config.Database == "" || config.User == "" || !filepath.IsAbs(scratch) ||
		(recoveryRequiresExplicitCA && config.CACertificatePEM == "") {
		return nil, errPostgresBackupConnection
	}
	if _, valid := normalizedDatabasePolicyHost(config.Host); !valid {
		return nil, errPostgresBackupConnection
	}
	for _, field := range []string{config.Database, config.User, config.Password} {
		if !utf8.ValidString(field) || strings.ContainsAny(field, "\x00\r\n") {
			return nil, errPostgresBackupConnection
		}
	}
	if _, err := tlsSettings(config); err != nil {
		return nil, errPostgresBackupConnection
	}
	if !privateRecoveryScratch(scratch) {
		return nil, errPostgresBackupConnection
	}

	port := strconv.Itoa(int(config.Port))
	passfile := filepath.Join(scratch, "postgres.pgpass")
	passwordLine := postgresPasswordLine(config.Host, port, config.Database, config.User, config.Password)
	if err := writePostgresPrivateFile(passfile, passwordLine); err != nil {
		return nil, errPostgresBackupConnection
	}
	rootCert := "system"
	if config.CACertificatePEM != "" {
		rootCert = filepath.Join(scratch, "postgres-ca.pem")
		if err := writePostgresPrivateFile(rootCert, config.CACertificatePEM); err != nil {
			return nil, errPostgresBackupConnection
		}
	}

	// Explicit paths prevent the libpq client from using default user
	// service files or an unrelated ~/.postgresql certificate/key.
	certificate := filepath.Join(scratch, "postgres-client.pem")
	key := filepath.Join(scratch, "postgres-client-key.pem")
	certMode := "disable"
	if config.hasClientTLSIdentity() {
		if err := writePostgresPrivateFile(certificate, config.ClientCertificatePEM); err != nil {
			return nil, errPostgresBackupConnection
		}
		if err := writePostgresPrivateFile(key, config.ClientPrivateKeyPEM); err != nil {
			return nil, errPostgresBackupConnection
		}
		certMode = "allow"
	}
	return []string{
		"HOME=" + scratch,
		"PGHOST=" + config.Host,
		"PGPORT=" + port,
		"PGUSER=" + config.User,
		"PGDATABASE=" + config.Database,
		"PGPASSFILE=" + passfile,
		"PGSERVICEFILE=" + filepath.Join(scratch, "postgres-service.conf"),
		"PGSYSCONFDIR=" + scratch,
		"PGSSLMODE=verify-full",
		"PGSSLMINPROTOCOLVERSION=TLSv1.2",
		"PGSSLROOTCERT=" + rootCert,
		"PGSSLCERT=" + certificate,
		"PGSSLKEY=" + key,
		"PGSSLCERTMODE=" + certMode,
		"PGGSSENCMODE=disable",
		"PGCONNECT_TIMEOUT=5",
		"PGAPPNAME=" + connectionApplicationName,
	}, nil
}

func postgresPasswordLine(host, port, database, user, password string) string {
	escape := strings.NewReplacer("\\", "\\\\", ":", "\\:", "*", "\\*")
	return strings.Join([]string{escape.Replace(host), port, escape.Replace(database), escape.Replace(user), escape.Replace(password)}, ":") + "\n"
}

func writePostgresPrivateFile(path, value string) error {
	file, err := os.OpenFile(path, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600)
	if err != nil {
		return err
	}
	_, err = io.WriteString(file, value)
	return errors.Join(err, file.Close())
}

func writePostgresBackup(ctx context.Context, config source, output io.Writer) (*backupResult, error) {
	if !config.ReadOnly || (recoveryRequiresExplicitCA && config.CACertificatePEM == "") {
		return nil, errPostgresBackupConnection
	}
	ctx, cancel := context.WithTimeout(ctx, postgresBackupTimeout)
	defer cancel()
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	tools, err := postgresBackupToolsWithin(ctx)
	if err != nil {
		return nil, err
	}
	if err := requirePostgresRecoveryTrust(ctx, config, tools.dump, "pg_dump"); err != nil {
		return nil, err
	}
	scratch, cleanup, err := newRecoveryScratch("dataflect-postgres-backup-")
	if err != nil {
		return nil, errPostgresBackupFailed
	}
	defer cleanup()
	env, err := postgresUtilityConnection(config, scratch)
	if err != nil {
		return nil, err
	}
	archive := filepath.Join(scratch, "snapshot.dump")
	if err := dumpPostgresArchive(ctx, tools, scratch, archive, env); err != nil {
		return nil, err
	}
	size, err := verifyPostgresArchive(ctx, tools, archive)
	if err != nil {
		return nil, err
	}
	file, err := os.Open(archive)
	if err != nil {
		return nil, errPostgresArchiveInvalid
	}
	defer file.Close()
	copied, err := io.Copy(output, backupReader{ctx: ctx, data: file})
	if err != nil {
		return nil, err
	}
	if copied != size {
		return nil, errPostgresArchiveInvalid
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	return &backupResult{Bytes: size, Verified: true}, nil
}

func dumpPostgresArchive(ctx context.Context, tools postgresTools, scratch, archive string, env []string) error {
	file, err := os.OpenFile(archive, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600)
	if err != nil {
		return errPostgresBackupFailed
	}
	bounded := postgresBackupLimitWriter{target: file, remaining: postgresBackupArchiveLimit}
	command := postgresUtilityCommand(ctx, tools.dump, "--format=custom", "--no-password", "--lock-wait-timeout=5000")
	setRecoveryUtilityScratch(command, scratch)
	command.Env = append(command.Env, env...)
	command.Env = append(command.Env, "PGOPTIONS=-c default_transaction_read_only=on")
	command.Stdout = &bounded
	err = command.Run()
	closeErr := file.Close()
	switch {
	case ctx.Err() != nil:
		return ctx.Err()
	case bounded.exceeded:
		return errPostgresBackupTooLarge
	case err != nil || closeErr != nil:
		return errPostgresBackupFailed
	default:
		return nil
	}
}

func verifyPostgresArchive(ctx context.Context, tools postgresTools, path string) (int64, error) {
	if err := ctx.Err(); err != nil {
		return 0, err
	}
	info, err := os.Lstat(path)
	if err != nil || !info.Mode().IsRegular() || info.Size() <= 5 {
		return 0, errPostgresArchiveInvalid
	}
	if info.Size() > postgresBackupArchiveLimit {
		return 0, errPostgresBackupTooLarge
	}
	file, err := os.Open(path)
	if err != nil {
		return 0, errPostgresArchiveInvalid
	}
	var magic [5]byte
	_, err = io.ReadFull(file, magic[:])
	_ = file.Close()
	if err != nil || string(magic[:]) != "PGDMP" {
		return 0, errPostgresArchiveInvalid
	}
	// Materializing script output into a bounded sink exercises archive
	// entries and their compressed data. --list alone only parses the TOC.
	// No --dbname is supplied, so this process never connects to a server.
	command := postgresUtilityCommand(ctx, tools.restore, "--format=custom", "--exit-on-error", "--file=-", "--", path)
	bounded := postgresBackupLimitWriter{target: io.Discard, remaining: postgresBackupVerifyLimit}
	command.Stdout = &bounded
	err = command.Run()
	switch {
	case ctx.Err() != nil:
		return 0, ctx.Err()
	case bounded.exceeded:
		return 0, errPostgresBackupTooLarge
	case err != nil:
		return 0, errPostgresArchiveInvalid
	default:
		return info.Size(), nil
	}
}

type postgresBackupLimitWriter struct {
	target    io.Writer
	remaining int64
	exceeded  bool
}

func (writer *postgresBackupLimitWriter) Write(data []byte) (int, error) {
	if int64(len(data)) > writer.remaining {
		writer.exceeded = true
		return 0, errPostgresBackupTooLarge
	}
	written, err := writer.target.Write(data)
	writer.remaining -= int64(written)
	return written, err
}
