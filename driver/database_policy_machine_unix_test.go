//go:build !windows

package main

import (
	"errors"
	"os"
	"path/filepath"
	"testing"
)

func TestMachineDatabasePolicyRejectsAnUntrustedParentBeforeAbsence(t *testing.T) {
	parent := t.TempDir()
	if err := os.Chmod(parent, 0o777); err != nil {
		t.Fatal(err)
	}
	directory := filepath.Join(parent, "Dataflect")
	policy := filepath.Join(directory, "database-policy.json")
	if _, err := readMachineDatabasePolicyFile(policy); !errors.Is(err, errDatabasePolicyDenied) {
		t.Fatalf("missing machine policy under an untrusted parent was accepted: %v", err)
	}
	if err := os.Mkdir(directory, 0o700); err != nil {
		t.Fatal(err)
	}
	putDatabasePolicy(t, policy, allowStaging)
	if _, err := readMachineDatabasePolicyFile(policy); !errors.Is(err, errDatabasePolicyDenied) {
		t.Fatalf("machine policy under an untrusted parent was accepted: %v", err)
	}
	missingSystemFixture := filepath.Join(parent, "missing-system")
	if got, err := loadDatabasePolicy(missingSystemFixture, &policy); err != nil || !got.managed || got.writes != writeStaging {
		t.Fatalf("supplemental policy declined a previously supported location: %+v, %v", got, err)
	}
}
