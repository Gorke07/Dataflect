//go:build darwin && cgo

package main

import (
	"os"
	"os/exec"
	"os/user"
	"path/filepath"
	"testing"
)

func TestMachineDatabasePolicyDarwinRejectsAllowACL(t *testing.T) {
	path := filepath.Join(t.TempDir(), "policy.json")
	putDatabasePolicy(t, path, allowNeither)
	file, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	if !trustedMachinePolicyUnixACL(int(file.Fd())) {
		t.Fatal("file with no extended grants was not trusted")
	}
	owner, err := user.Current()
	if err != nil {
		t.Fatal(err)
	}
	if output, err := exec.Command("/bin/chmod", "+a", owner.Username+" allow write", path).CombinedOutput(); err != nil {
		t.Fatalf("create ACL on disposable policy: %v (%s)", err, output)
	}
	if trustedMachinePolicyUnixACL(int(file.Fd())) {
		t.Fatal("extended allow ACL was trusted")
	}
}
