package main

import (
	"bytes"
	"context"
	"errors"
	"path/filepath"
	"slices"
	"strings"
	"testing"

	"golang.org/x/sys/windows"
)

func TestWindowsRecoveryToolPathsAndEnvironment(t *testing.T) {
	t.Setenv("ProgramFiles", `C:\untrusted-fixture`)
	t.Setenv("ProgramFiles(x86)", `C:\untrusted-fixture`)
	roots := windowsRecoveryToolLocations()
	if len(roots) == 0 {
		t.Fatal("Windows did not return a local Program Files path")
	}
	for _, root := range roots {
		if !filepath.IsAbs(root) || strings.Contains(strings.ToLower(root), "untrusted-fixture") {
			t.Fatal("constructor used an untrusted Program Files path")
		}
	}
	dir := filepath.Join(roots[0], "PostgreSQL", "14", "bin")
	path := recoveryToolPath(dir, "pg_dump")
	for _, value := range []string{"PATH", "SystemRoot", "WINDIR", "APPDATA", "HOME", "PGPASSWORD", "MYSQL_PWD", "OPENSSL_CONF"} {
		t.Setenv(value, "untrusted-fixture")
	}
	command := postgresUtilityCommand(context.Background(), path, "--version")
	setRecoveryUtilityScratch(command, filepath.Join(roots[0], "test-only-scratch"))
	if command.Err != nil || command.Path != path || command.Dir != dir || filepath.Ext(path) != ".exe" {
		t.Fatal("expected direct execution from the vendor bin directory")
	}
	if command.SysProcAttr == nil || command.SysProcAttr.CreationFlags&windows.CREATE_NO_WINDOW == 0 {
		t.Fatal("vendor tools should not open an interactive console")
	}
	for _, env := range command.Environ() {
		if strings.Contains(env, "untrusted-fixture") || strings.HasPrefix(env, "PGPASSWORD=") ||
			strings.HasPrefix(env, "MYSQL_PWD=") || strings.HasPrefix(env, "OPENSSL_CONF=") {
			t.Fatal("vendor utility inherited an ambient configuration")
		}
	}
	for _, key := range []string{"APPDATA", "LOCALAPPDATA", "USERPROFILE", "TEMP", "TMP"} {
		if !slices.Contains(command.Env, key+"="+filepath.Join(roots[0], "test-only-scratch")) {
			t.Fatalf("missing private %s override", key)
		}
	}
	if command := postgresUtilityCommand(context.Background(), "pg_dump", "--version"); command.Err == nil {
		t.Fatal("relative executable accepted")
	}
	if command := postgresUtilityCommand(context.Background(), filepath.Join(dir, "pg_dump.cmd"), "--version"); command.Err == nil {
		t.Fatal("command script accepted")
	}
}

func TestWindowsRecoveryScratchAndExplicitCertificate(t *testing.T) {
	scratch, cleanup, err := newRecoveryScratchAt(filepath.Join(t.TempDir(), "recovery"))
	if err != nil {
		t.Fatal(err)
	}
	defer cleanup()
	if !privateRecoveryScratch(scratch) {
		t.Fatal("the recovery scratch directory does not carry the protected ACL")
	}
	config := source{Engine: "postgres", Host: "db.example.test", Port: 5432, Database: "fixture", User: "observation", Password: "test-only-password", ReadOnly: true}
	if receipt, err := writePostgresBackup(context.Background(), config, &bytes.Buffer{}); receipt != nil || !errors.Is(err, errPostgresBackupConnection) {
		t.Fatal("Windows PostgreSQL backup accepted missing explicit CA")
	}
	if _, err := reviewPostgresRestore(context.Background(), config, bytes.NewReader(nil), "target", "development"); !errors.Is(err, errPostgresRestoreInvalid) {
		t.Fatal("Windows PostgreSQL restore review accepted missing explicit CA")
	}
	config.CACertificatePEM = makeTLSFixtureCertificate(t, "Fixture", nil, true, nil).certificate
	env, err := postgresUtilityConnection(config, scratch)
	if err != nil {
		t.Fatal(err)
	}
	passPath := filepath.Join(scratch, "postgres.pgpass")
	caPath := filepath.Join(scratch, "postgres-ca.pem")
	for _, setting := range []string{"PGPASSFILE=" + passPath, "PGSSLROOTCERT=" + caPath, "PGSSLMODE=verify-full"} {
		if !slices.Contains(env, setting) {
			t.Fatal("libpq files or identity mode differ")
		}
	}
	for _, setting := range env {
		if strings.Contains(setting, config.Password) {
			t.Fatal("password passed in environment")
		}
	}
	for _, path := range []string{passPath, caPath} {
		handle, err := openRecoveryWindowsObject(path, false, windows.READ_CONTROL)
		if err != nil {
			t.Fatal(err)
		}
		sd, err := windows.GetSecurityInfo(handle, windows.SE_FILE_OBJECT, windows.OWNER_SECURITY_INFORMATION|windows.DACL_SECURITY_INFORMATION)
		windows.CloseHandle(handle)
		user, userErr := windows.GetCurrentProcessToken().GetTokenUser()
		if err != nil || userErr != nil || !checkRecoveryWindowsDescriptor(sd, func(sid *windows.SID) bool {
			return machinePolicyWindowsAdministrator(sid) || sid != nil && sid.Equals(user.User.Sid)
		}, ^windows.ACCESS_MASK(0), true) {
			t.Fatal("credential files did not inherit private DACL")
		}
	}
}

func TestWindowsRecoveryExecutableACL(t *testing.T) {
	for _, test := range []struct {
		sddl string
		want bool
	}{
		{"O:BAD:P(A;;FA;;;BA)(A;;FR;;;BU)", true},
		{"O:" + recoveryTrustedInstaller + "D:P(A;;FA;;;SY)(A;;FR;;;BU)", true},
		{"O:BUD:P(A;;FA;;;BA)(A;;FR;;;BU)", false},
		{"O:BAD:P(A;;FA;;;BA)(A;;GW;;;BU)", false},
		{"O:BAD:NO_ACCESS_CONTROL", false},
	} {
		descriptor, err := windows.SecurityDescriptorFromString(test.sddl)
		if err != nil {
			t.Fatal(err)
		}
		got := checkRecoveryWindowsDescriptor(descriptor, recoveryAdministrator,
			windows.GENERIC_WRITE|windows.GENERIC_ALL|windows.FILE_WRITE_DATA, false)
		if got != test.want {
			t.Fatalf("unexpected tool ACL trust result: %v", got)
		}
	}
}
