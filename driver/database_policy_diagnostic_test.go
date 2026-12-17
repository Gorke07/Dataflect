package main

import (
	"bytes"
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestDatabaseWritePolicyDiagnosticValidatesStdin(t *testing.T) {
	for _, tc := range []struct {
		name string
		text string
		want string
		code int
	}{
		{"version 1", allowNeither, "policy_valid", 0},
		{"version 2", `{"version":2,"allowed_write_environments":["staging"],"endpoints":[]}`, "policy_valid", 0},
		{"size limit", allowNeither + strings.Repeat(" ", databasePolicyLimit-len(allowNeither)), "policy_valid", 0},
		{"duplicate", `{"version":1,"version":2,"allowed_write_environments":[]}`, "policy_invalid", 1},
		{"unknown field", `{"version":1,"allowed_write_environments":[],"password":"fixture secret"}`, "policy_invalid", 1},
		{"unpaired surrogate", `{"version":1,"allowed_write_environments":["\uD800"]}`, "policy_invalid", 1},
		{"extra document", allowNeither + "{}", "policy_invalid", 1},
		{"empty", "", "policy_invalid", 1},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var output bytes.Buffer
			code := runDriver([]string{databaseWritePolicyDiagnostic, "--validate-stdin"}, strings.NewReader(tc.text), &output)
			checkPolicyDiagnostic(t, output.String(), code, tc.want, tc.code)
		})
	}

	excess := strings.NewReader(allowNeither + strings.Repeat(" ", databasePolicyLimit-len(allowNeither)+64))
	var output bytes.Buffer
	code := runDriver([]string{databaseWritePolicyDiagnostic, "--validate-stdin"}, excess, &output)
	checkPolicyDiagnostic(t, output.String(), code, "policy_invalid", 1)
	if excess.Len() != 63 {
		t.Fatalf("oversized input read beyond the diagnostic budget, remaining bytes: %d", excess.Len())
	}
}

func TestDatabaseWritePolicyDiagnosticChecksProtectedFiles(t *testing.T) {
	system := filepath.Join(t.TempDir(), "system.json")
	extra := filepath.Join(t.TempDir(), "extra.json")
	check := func(supplemental *string, want string, expected int) {
		t.Helper()
		load := func() (databasePolicy, error) { return loadDatabasePolicy(system, supplemental) }
		var output bytes.Buffer
		code := runDatabaseWritePolicyDiagnostic([]string{databaseWritePolicyDiagnostic}, noPolicyDiagnosticInput{t}, &output, load)
		checkPolicyDiagnostic(t, output.String(), code, want, expected)
	}
	check(nil, "not_configured", 0)
	check(&extra, "policy_invalid", 1)
	putDatabasePolicy(t, extra, allowDevelopment)
	check(&extra, "managed", 0)
	putDatabasePolicy(t, system, allowStaging)
	check(&extra, "managed", 0) // A valid intersection may permit no writes.
	putDatabasePolicy(t, system, "invalid managed policy data")
	check(&extra, "policy_invalid", 1)
	if err := os.Remove(system); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(extra, system); err == nil {
		check(nil, "policy_invalid", 1)
	}
}

func TestDatabaseWritePolicyDiagnosticRejectsMalformedArgumentsWithoutIO(t *testing.T) {
	for _, args := range [][]string{
		{databaseWritePolicyDiagnostic + "=false"},
		{databaseWritePolicyDiagnostic + "-unrecognized"},
		{databaseWritePolicyDiagnostic, "--format", "json"},
		{databaseWritePolicyDiagnostic, "--unexpected"},
		{databaseWritePolicyDiagnostic, "--validate-stdin", "--validate-stdin"},
	} {
		var output bytes.Buffer
		if code := runDriver(args, noPolicyDiagnosticInput{t}, &output); code != 2 || output.Len() != 0 {
			t.Fatalf("malformed policy invocation %v accepted with status %d", args, code)
		}
	}
	t.Setenv("DATAFLECT_DATABASE_POLICY", "")
	var output bytes.Buffer
	code := runDriver([]string{databaseWritePolicyDiagnostic}, noPolicyDiagnosticInput{t}, &output)
	checkPolicyDiagnostic(t, output.String(), code, "policy_invalid", 1)
}

type noPolicyDiagnosticInput struct{ t *testing.T }

func (reader noPolicyDiagnosticInput) Read([]byte) (int, error) {
	reader.t.Helper()
	reader.t.Fatal("diagnostic unexpectedly read stdin")
	return 0, io.EOF
}

func checkPolicyDiagnostic(t *testing.T, line string, code int, want string, expected int) {
	t.Helper()
	if code != expected || line != "{\"version\":1,\"status\":\""+want+"\"}\n" {
		t.Fatalf("got %d and %q; want %d and status %q", code, line, expected, want)
	}
}
