package main

import (
	"bytes"
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"testing"
)

func TestRecoveryToolIdentityDiagnosticRejectsMalformedOptions(t *testing.T) {
	for _, args := range [][]string{
		{recoveryToolsDiagnostic, "--identity"},
		{recoveryToolsDiagnostic, "--identity="},
		{recoveryToolsDiagnostic, "--identity=MySQL"},
		{recoveryToolsDiagnostic, "--identity=sqlite"},
		{recoveryToolsDiagnostic, "--identity=mysql", "--identity=mariadb"},
		{recoveryToolsDiagnostic + "-other", "--identity=mysql"},
	} {
		var output bytes.Buffer
		if status := runDriver(args, nil, &output); status != 2 || output.Len() != 0 {
			t.Fatalf("invalid identity arguments %q produced status %d, output %q", args, status, &output)
		}
	}
}

func TestRecoveryToolIdentityBindsVersionAndExecutableContents(t *testing.T) {
	directory := t.TempDir()
	dump := filepath.Join(directory, "fixture-dump")
	restore := filepath.Join(directory, "fixture-restore")
	write := func(path, contents string) {
		t.Helper()
		if err := os.WriteFile(path, []byte(contents), 0o700); err != nil {
			t.Fatal(err)
		}
	}
	write(dump, "hello")
	write(restore, "world")
	version := func() string { return "8.4.13" }
	ctx := t.Context()
	identity, ok := attestRecoveryToolIdentity(ctx, "mysql", dump, restore, version)
	if !ok {
		t.Fatal("expected matching executable identity")
	}
	var output bytes.Buffer
	if err := json.NewEncoder(&output).Encode(identity); err != nil {
		t.Fatal(err)
	}
	const expected = `{"version":1,"engine":"mysql","tool_version":"8.4.13","dump_sha256":"2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824","restore_sha256":"486ea46224d1bb4fb680f34f7c9ad96a8f24ec88be73ea8e5a6c65260e9cb8a7"}` + "\n"
	if output.String() != expected {
		t.Fatalf("unexpected identity %q", &output)
	}
	for _, invalid := range []string{"", "8.4.13 fixture", "8.4.13\n11.8.10"} {
		if _, ok := attestRecoveryToolIdentity(ctx, "mysql", dump, restore, func() string { return invalid }); ok {
			t.Fatalf("accepted invalid matched tool version %q", invalid)
		}
	}
	if _, ok := attestRecoveryToolIdentity(ctx, "mysql", dump, directory, version); ok {
		t.Fatal("accepted a directory as a tool")
	}
	cancelled, cancel := context.WithCancel(ctx)
	cancel()
	if _, ok := attestRecoveryToolIdentity(cancelled, "mysql", dump, restore, version); ok {
		t.Fatal("accepted a cancelled identity request")
	}
	if _, ok := attestRecoveryToolIdentity(ctx, "mysql", dump, restore, func() string {
		replacement := filepath.Join(directory, "replacement")
		write(replacement, "other")
		if err := os.Remove(restore); err != nil {
			t.Fatal(err)
		}
		if err := os.Rename(replacement, restore); err != nil {
			t.Fatal(err)
		}
		return version()
	}); ok {
		t.Fatal("accepted a replaced executable")
	}
}
