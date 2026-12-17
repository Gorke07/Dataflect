package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"net"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"
)

func TestMySQLBackupToolFlavorAndArgumentScope(t *testing.T) {
	for _, probe := range []struct{ version, flavor, want string }{
		{"mysqldump  Ver 8.4.13 for macos26.7 on arm64 (Homebrew)", "mysql", "8.4.13"},
		{"mariadb-dump from 11.8.10-MariaDB, client 10.20 for osx10.23 (arm64)", "mariadb", "11.8.10"},
		{"mariadb-dump from 11.8.10-MariaDB, client 10.20", "mysql", ""},
		{"mysqldump  Ver 8.0.44", "mysql", ""},
		{"", "mariadb", ""},
	} {
		if got := mysqlBackupVersion(probe.version, probe.flavor); got != probe.want {
			t.Fatalf("version %q for %q matched %q, want %q", probe.version, probe.flavor, got, probe.want)
		}
	}
	for _, flavor := range []string{"mysql", "mariadb"} {
		args := mysqlDumpArguments(flavor, "/private scratch/client.cnf", "--literal-database")
		if args[0] != "--defaults-file=/private scratch/client.cnf" ||
			!slices.Equal(args[len(args)-2:], []string{"--", "--literal-database"}) {
			t.Fatalf("unsafe credential or positional option boundary: %+v", args)
		}
		if slices.Contains(args, "--no-login-paths") != (flavor == "mysql") ||
			!slices.Contains(args, "--single-transaction") ||
			!slices.Contains(args, "--tz-utc") ||
			!slices.Contains(args, "--skip-lock-tables") ||
			!slices.Contains(args, "--skip-triggers") ||
			!slices.Contains(args, "--skip-routines") {
			t.Fatalf("missing flavor or backup guard: %+v", args)
		}
	}
	for _, value := range []string{"one\ntwo", "one\rtwo", "one\x00two"} {
		if _, ok := mysqlUtilityOptionValue(value); ok {
			t.Fatal("unsafe multiline/defaults credential accepted")
		}
	}
	if got, ok := mysqlUtilityOptionValue("  # ; x=\"'\\end  "); !ok || got != `"  # ; x=\"'\\end  "` {
		t.Fatal("private defaults escaping did not preserve boundary characters")
	}
}

func TestLiveVendorMySQLBackupCore(t *testing.T) {
	const prefix = "DATAFLECT_TEST_NATIVE_MYSQL_RECOVERY_"
	fields := strings.Fields(os.Getenv(prefix + "SOURCE"))
	if len(fields) == 0 {
		t.Skip("requires disposable MySQL or MariaDB recovery fixture")
	}
	if len(fields) != 2 {
		t.Fatal("invalid test source address")
	}
	user, network, found := strings.Cut(fields[0], "@")
	host, port, err := net.SplitHostPort(network)
	if !found || err != nil {
		t.Fatal("invalid test network")
	}
	ca, err := os.ReadFile(os.Getenv(prefix + "CA"))
	if err != nil {
		t.Fatal(err)
	}
	config := source{Engine: "mysql", Host: host, Port: parseTestPort(t, port), Database: fields[1], User: user,
		Password: os.Getenv(prefix + "SOURCE_PASSWORD"), CACertificatePEM: string(ca), ReadOnly: true}
	flavor, bin := os.Getenv(prefix+"FLAVOR"), os.Getenv(prefix+"BIN")
	dumper, client := "mysqldump", "mysql"
	if flavor == "mariadb" {
		dumper, client = "mariadb-dump", "mariadb"
	}
	tools := mysqlTools{dump: filepath.Join(bin, dumper), restore: filepath.Join(bin, client)}
	if deps := os.Getenv("DATAFLECT_FIXTURE_DYLD"); deps != "" {
		tools.environment = []string{"DYLD_LIBRARY_PATH=" + deps}
	}
	ctx, cancel := context.WithTimeout(context.Background(), 40*time.Second)
	defer cancel()
	resolve := func(ctx context.Context, actual string) (mysqlTools, error) {
		if actual != flavor || !tools.isCompatible(ctx, actual) {
			t.Fatalf("selected mismatched %s client pair or test tools unavailable", actual)
		}
		return tools, nil
	}
	var output bytes.Buffer
	result, err := writeMySQLBackupWithTools(ctx, config, &output, resolve)
	if err != nil || result == nil || !result.Verified || result.Bytes != int64(output.Len()) {
		t.Fatalf("live logical backup failed: %+v, %v", result, err)
	}
	raw := output.Bytes()
	magicSize := len(mysqlBackupMagic)
	if !bytes.HasPrefix(raw, []byte(mysqlBackupMagic)) || len(raw) < magicSize+4 {
		t.Fatal("unexpected logical backup envelope")
	}
	offset := magicSize + 4 + int(binary.BigEndian.Uint32(raw[magicSize:magicSize+4]))
	if offset >= len(raw) {
		t.Fatal("invalid archive metadata width")
	}
	var manifest mysqlBackupManifest
	digest := sha256.Sum256(raw[offset:])
	if err := json.Unmarshal(raw[magicSize+4:offset], &manifest); err != nil ||
		manifest.Flavor != flavor || manifest.Database != config.Database || manifest.CharacterSet != "utf8mb4" || manifest.Collation != "utf8mb4_bin" ||
		manifest.SQLBytes != int64(len(raw[offset:])) || manifest.SHA256 != hex.EncodeToString(digest[:]) {
		t.Fatalf("backup manifest does not prove the staged SQL and source defaults: %+v, %v", manifest, err)
	}

	// No tool is allowed to emit an archive after certificate failure.
	config.Host = "localhost"
	var refused bytes.Buffer
	if _, err := writeMySQLBackupWithTools(ctx, config, &refused, resolve); err == nil || refused.Len() != 0 {
		t.Fatal("wrong certificate identity produced backup bytes")
	}
	config.Host = host
	db, err := connect(config, "native-mysql-backup")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	conn, err := db.Conn(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	release, err := acquireMySQLBackupFence(ctx, conn, flavor)
	if err != nil {
		t.Fatal(err)
	}
	adminSQL := func(sql string) error {
		t.Helper()
		args := []string{"--no-defaults"}
		if flavor == "mysql" {
			args = append(args, "--no-login-paths")
		}
		args = append(args, "--protocol=SOCKET", "--socket="+os.Getenv(prefix+"SOCKET"), "--user=root", "--batch")
		commandCtx, done := context.WithTimeout(context.Background(), 5*time.Second)
		defer done()
		command := tools.command(commandCtx, tools.restore, args...)
		command.Stdin = strings.NewReader(sql + ";\n")
		return command.Run()
	}
	if err := adminSQL("SET SESSION lock_wait_timeout=1; ALTER TABLE recoverysource.events ADD COLUMN test_fence INT"); err == nil {
		release()
		t.Fatal("a competing connection altered the database while its backup fence was held")
	}
	release()
	if err := adminSQL("ALTER TABLE recoverysource.events ADD COLUMN test_fence INT"); err != nil {
		t.Fatal("backup fence did not release or administrative control failed")
	}
	if err := adminSQL("ALTER TABLE recoverysource.events DROP COLUMN test_fence; CREATE VIEW recoverysource.not_backed_up AS SELECT id FROM recoveryoccupied.sentinel"); err != nil {
		t.Fatal("could not stage unsupported object")
	}
	t.Cleanup(func() { _ = adminSQL("DROP VIEW IF EXISTS recoverysource.not_backed_up") })
	if _, err := writeMySQLBackupWithTools(ctx, config, &refused, resolve); !errors.Is(err, errMySQLBackupUnsupported) || refused.Len() != 0 {
		t.Fatalf("unsupported object unexpectedly published archive bytes: %v", err)
	}
	if err := adminSQL("DROP VIEW recoverysource.not_backed_up; CREATE PROCEDURE recoverysource.unsupported_routine() SELECT 1"); err != nil {
		t.Fatal("could not prepare a routine visibility fixture")
	}
	t.Cleanup(func() { _ = adminSQL("DROP PROCEDURE IF EXISTS recoverysource.unsupported_routine") })
	if _, err := writeMySQLBackupWithTools(ctx, config, &refused, resolve); !errors.Is(err, errMySQLBackupUnsupported) || refused.Len() != 0 {
		t.Fatalf("unsupported stored routine was hidden from the database backup inventory: %v", err)
	}
	if err := adminSQL("DROP PROCEDURE recoverysource.unsupported_routine"); err != nil {
		t.Fatal("could not remove the temporary routine")
	}
	if flavor == "mariadb" {
		if err := adminSQL("ALTER DATABASE recoverysource CHARACTER SET utf8mb4 COLLATE utf8mb4_uca1400_ai_ci"); err != nil {
			t.Fatal("could not set MariaDB's normal server collation")
		}
	}
	// Give the disposable source a password needing real option-file
	// escaping. No password enters a child command line or environment.
	config.Password = `  L1 #;="'\tail  `
	sqlLiteral := strings.NewReplacer(`\`, `\\`, "'", "''").Replace(config.Password)
	if err := adminSQL("ALTER USER 'recovery_reader'@'127.0.0.1' IDENTIFIED BY '" + sqlLiteral + "'"); err != nil {
		t.Fatal("could not set the fixture password")
	}
	var escapedBackup bytes.Buffer
	if _, err := writeMySQLBackupWithTools(ctx, config, &escapedBackup, resolve); err != nil || escapedBackup.Len() == 0 {
		t.Fatalf("vendor utility did not authenticate with exact private-file characters: %v", err)
	}
	if flavor == "mariadb" && !bytes.Contains(escapedBackup.Bytes(), []byte(`"collation":"utf8mb4_uca1400_ai_ci"`)) {
		t.Fatal("MariaDB default collation was not preserved")
	}
}
