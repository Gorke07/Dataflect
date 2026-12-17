package main

import (
	"bytes"
	"context"
	"encoding/binary"
	"encoding/json"
	"errors"
	"io"
	"net"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"testing"
)

func TestBackupExitPreservesClassifiedFailureStages(t *testing.T) {
	for cause, code := range map[error]int{errPostgresArchiveInvalid: backupVerificationExit, errPostgresBackupConnection: backupSetupExit, context.DeadlineExceeded: backupTimeoutExit} {
		if got := serverBackupExitCode(cause); got != code {
			t.Fatalf("backup exit code %d, want %d", got, code)
		}
	}
}

func TestPostgresRecoverySystemTrustRequiresLibpq16(t *testing.T) {
	if recoveryRequiresExplicitCA {
		t.Skip("Windows recovery always requires an explicit CA")
	}
	for _, tc := range []struct {
		version string
		want    error
	}{
		{"14.25", errPostgresToolsUnavailable},
		{"15.17 (vendor build)", errPostgresToolsUnavailable},
		{"16.0", nil},
		{"17.11 (Homebrew)", nil},
		{"invalid", errPostgresToolsUnavailable},
	} {
		t.Run(tc.version, func(t *testing.T) {
			tool := filepath.Join(t.TempDir(), "pg_dump")
			script := "#!/bin/sh\nprintf '%s\\n' 'pg_dump (PostgreSQL) " + tc.version + "'\n"
			if err := os.WriteFile(tool, []byte(script), 0o700); err != nil {
				t.Fatal(err)
			}
			if err := requirePostgresRecoveryTrust(context.Background(), source{}, tool, "pg_dump"); !errors.Is(err, tc.want) {
				t.Fatalf("system trust returned %v, want %v", err, tc.want)
			}
		})
	}
	if err := requirePostgresRecoveryTrust(context.Background(), source{CACertificatePEM: "custom CA"}, "", "pg_dump"); err != nil {
		t.Fatalf("an explicit CA should not require a newer libpq: %v", err)
	}
	if serverBackupExitCode(errPostgresToolsUnavailable) != postgresBackupNoToolsExit {
		t.Fatal("the system-trust requirement changed the backup error receipt")
	}
}

func TestPostgresUtilityCredentialsArePrivate(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("the initial tool discovery and private file model cover macOS and Linux")
	}
	scratch := filepath.Join(t.TempDir(), "private")
	if err := os.Mkdir(scratch, 0o700); err != nil {
		t.Fatal(err)
	}
	config := source{Engine: "postgres", Host: "2001:db8::4", Port: 5443, Database: "finance:staging",
		User: "db\\reader", Password: "private:*\\example"}
	t.Setenv("PGPASSWORD", "different ambient secret")
	t.Setenv("PGSERVICE", "alternate-company-server")
	t.Setenv("PGSSLROOTCERT", "untrusted.pem")
	env, err := postgresUtilityConnection(config, scratch)
	if err != nil {
		t.Fatal(err)
	}
	for _, want := range []string{"PGHOST=2001:db8::4", "PGSSLMODE=verify-full", "PGSSLROOTCERT=system", "PGGSSENCMODE=disable"} {
		if !slices.Contains(env, want) {
			t.Fatalf("missing utility setting %s", want)
		}
	}
	for _, value := range env {
		if strings.Contains(value, config.Password) || strings.HasPrefix(value, "PGPASSWORD=") || strings.HasPrefix(value, "PGSERVICE=") {
			t.Fatal("a password or ambient server override appeared in the child environment")
		}
	}
	passfile := filepath.Join(scratch, "postgres.pgpass")
	metadata, err := os.Stat(passfile)
	if err != nil || metadata.Mode().Perm() != 0o600 {
		t.Fatalf("pgpass did not have private permissions: %v", err)
	}
	bytes, err := os.ReadFile(passfile)
	if err != nil || string(bytes) != `2001\:db8\:\:4:5443:finance\:staging:db\\reader:private\:\*\\example`+"\n" {
		t.Fatal("pgpass identity or password escaping differed")
	}
	for _, config := range []source{
		{Engine: "postgres", Host: "root.example,alternate.example", Port: 5432, Database: "finance", User: "reader"},
		{Engine: "postgres", Host: "root.example", Port: 5432, Database: "finance", User: "reader", SSHBastion: "hop"},
		{Engine: "postgres", Host: "127.0.0.1", Port: 5432, Database: "finance", User: "reader", LocalPlaintext: true},
		{Engine: "postgres", Host: "root.example", Port: 5432, Database: "finance", User: "reader", Password: "one\ntwo"},
	} {
		if _, err := postgresUtilityConnection(config, scratch); !errors.Is(err, errPostgresBackupConnection) {
			t.Fatalf("configuration was not safely rejected: %v", err)
		}
	}
}

func TestPostgresArchiveBounds(t *testing.T) {
	writer := postgresBackupLimitWriter{target: io.Discard, remaining: 5}
	if size, err := writer.Write([]byte("12345")); size != 5 || err != nil {
		t.Fatalf("exact limit was not accepted: %d, %v", size, err)
	}
	if size, err := writer.Write([]byte("6")); size != 0 || !errors.Is(err, errPostgresBackupTooLarge) || !writer.exceeded {
		t.Fatalf("over-limit output was not blocked: %d, %v", size, err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if _, err := verifyPostgresArchive(ctx, postgresTools{}, "unused"); !errors.Is(err, context.Canceled) {
		t.Fatalf("verification ignored canceled context: %v", err)
	}
	archive := filepath.Join(t.TempDir(), "data.dump")
	if err := os.WriteFile(archive, []byte("not a PostgreSQL archive"), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := verifyPostgresArchive(context.Background(), postgresTools{}, archive); !errors.Is(err, errPostgresArchiveInvalid) {
		t.Fatalf("bad archive was not rejected: %v", err)
	}
}

func TestLivePostgresServerBackup(t *testing.T) {
	const prefix = "DATAFLECT_TEST_NATIVE_PG_RECOVERY_"
	address := strings.Fields(os.Getenv(prefix + "SOURCE"))
	if len(address) == 0 {
		t.Skip("requires isolated PostgreSQL TLS recovery fixture")
	}
	if len(address) != 2 {
		t.Fatal("invalid recovery fixture address")
	}
	user, network, found := strings.Cut(address[0], "@")
	host, port, err := net.SplitHostPort(network)
	if !found || err != nil {
		t.Fatal("invalid recovery fixture network")
	}
	ca, err := os.ReadFile(os.Getenv(prefix + "CA"))
	if err != nil {
		t.Fatal("fixture CA unavailable")
	}
	config := source{Engine: "postgres", Host: host, Port: parseTestPort(t, port), Database: address[1], User: user,
		Password: os.Getenv(prefix + "SOURCE_PASSWORD"), CACertificatePEM: string(ca), ReadOnly: true}
	ctx := context.Background()
	var archive bytes.Buffer
	result, err := writePostgresBackup(ctx, config, &archive)
	if err != nil || result == nil || !result.Verified || result.Bytes != int64(archive.Len()) || !bytes.HasPrefix(archive.Bytes(), []byte("PGDMP")) {
		t.Fatalf("TLS backup failed to produce a verified custom archive: %+v, %v", result, err)
	}
	path := filepath.Join(t.TempDir(), "broken.dump")
	if err := os.WriteFile(path, archive.Bytes()[:archive.Len()/2], 0o600); err != nil {
		t.Fatal(err)
	}
	tools, err := postgresBackupTools()
	if err != nil {
		t.Fatal(err)
	}
	if _, err := verifyPostgresArchive(ctx, tools, path); !errors.Is(err, errPostgresArchiveInvalid) {
		t.Fatalf("truncated archive was not rejected: %v", err)
	}
	config.Host = "localhost" // The fixture certificate only covers the numeric endpoint.
	var failed bytes.Buffer
	if _, err := writePostgresBackup(ctx, config, &failed); err == nil || failed.Len() != 0 {
		t.Fatal("backup wrote archive bytes despite certificate hostname failure")
	}
}

func TestPostgresBackupWireRejectsExtraFieldsAndWrongFooter(t *testing.T) {
	body := `{"operation":"native-postgres-backup","source":{"engine":"postgres","read_only":true}}`
	if _, err := decodeServerBackupRequest(strings.NewReader(body), nativePostgresBackup); err != nil {
		t.Fatalf("valid backup wire was refused: %v", err)
	}
	for _, invalid := range []string{
		strings.Replace(body, `"postgres"`, `"mysql"`, 1),
		strings.Replace(body, `"read_only":true`, `"read_only":false`, 1),
		strings.Replace(body, `"read_only":true`, `"read_only":true,"ssh_bastion":"hop"`, 1),
		strings.Replace(body, `"read_only":true`, `"read_only":true,"engine":"postgres"`, 1),
		strings.TrimSuffix(body, "}") + `,"transfer":{"path":"unexpected.dump"}}`,
		body + " {}",
	} {
		if _, err := decodeServerBackupRequest(strings.NewReader(invalid), nativePostgresBackup); err == nil {
			t.Fatal("invalid backup request accepted")
		}
	}
	mysql := strings.NewReplacer("native-postgres-backup", "native-mysql-backup", `"postgres"`, `"mysql"`).Replace(body)
	if _, err := decodeServerBackupRequest(strings.NewReader(mysql), nativeMySQLBackup); err != nil {
		t.Fatalf("valid MySQL backup wire refused: %v", err)
	}
	if _, err := decodeServerBackupRequest(strings.NewReader(mysql), nativePostgresBackup); err == nil {
		t.Fatal("MySQL backup wire accepted for PostgreSQL")
	}
	var output bytes.Buffer
	frame := &nativeExportFrames{ctx: context.Background(), output: &output, backup: true}
	const data = "PGDMP archive fixture"
	if _, err := io.WriteString(frame, data); err != nil {
		t.Fatal(err)
	}
	before := output.Len()
	if err := frame.finish(len(data) + 1); !errors.Is(err, errPostgresArchiveInvalid) || output.Len() != before {
		t.Fatal("wrong verified byte count yielded a success footer")
	}
	if err := frame.finish(len(data)); err != nil || !bytes.HasPrefix(output.Bytes(), []byte(nativePostgresBackupMagic)) ||
		binary.BigEndian.Uint32(output.Bytes()[output.Len()-4:]) != uint32(len(data)) {
		t.Fatalf("backup success footer invalid: %v", err)
	}
}

func TestLivePostgresBackupWire(t *testing.T) {
	const prefix = "DATAFLECT_TEST_NATIVE_PG_RECOVERY_"
	address := strings.Fields(os.Getenv(prefix + "SOURCE"))
	if len(address) == 0 {
		t.Skip("requires isolated PostgreSQL TLS recovery fixture")
	}
	if len(address) != 2 {
		t.Fatal("invalid recovery fixture address")
	}
	user, network, found := strings.Cut(address[0], "@")
	host, port, err := net.SplitHostPort(network)
	if !found || err != nil {
		t.Fatal("invalid recovery fixture network")
	}
	ca, err := os.ReadFile(os.Getenv(prefix + "CA"))
	if err != nil {
		t.Fatal("fixture CA unavailable")
	}
	config := source{Engine: "postgres", Host: host, Port: parseTestPort(t, port), Database: address[1], User: user,
		Password: os.Getenv(prefix + "SOURCE_PASSWORD"), CACertificatePEM: string(ca), ReadOnly: true}
	request, err := json.Marshal(map[string]any{"operation": nativePostgresBackup, "source": config})
	if err != nil {
		t.Fatal(err)
	}
	var output bytes.Buffer
	if err := runNativeServerBackupCLI(context.Background(), nativePostgresBackup, bytes.NewReader(request), &output); err != nil {
		t.Fatal(err)
	}
	raw := output.Bytes()
	magic := len(nativePostgresBackupMagic)
	if !bytes.HasPrefix(raw, []byte(nativePostgresBackupMagic)) {
		t.Fatal("backup stream missing expected magic")
	}
	var archive bytes.Buffer
	frames := bytes.NewReader(raw[magic:])
	for {
		var length uint32
		if err := binary.Read(frames, binary.BigEndian, &length); err != nil {
			t.Fatal(err)
		}
		if length == 0 {
			break
		}
		if length > nativeExportChunkMax {
			t.Fatal("backup exceeded frame limit")
		}
		if _, err := io.CopyN(&archive, frames, int64(length)); err != nil {
			t.Fatal(err)
		}
	}
	var length uint32
	if err := binary.Read(frames, binary.BigEndian, &length); err != nil || frames.Len() != 0 ||
		int(length) != archive.Len() || !bytes.HasPrefix(archive.Bytes(), []byte("PGDMP")) {
		t.Fatal("backup frame count or archive was invalid")
	}
}
