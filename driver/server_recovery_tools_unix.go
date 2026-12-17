//go:build !windows

package main

import (
	"os"
	"os/exec"
	"path/filepath"
)

const recoveryRequiresExplicitCA = false

func windowsRecoveryToolLocations(...string) []string { return nil }

func recoveryToolPath(directory, tool string) string {
	return filepath.Join(directory, tool)
}

func executablePostgresTool(path string) bool {
	info, err := os.Stat(path)
	return err == nil && info.Mode().IsRegular() && info.Mode().Perm()&0o111 != 0
}

func configureRecoveryUtilityPlatform(*exec.Cmd) {}

func setRecoveryUtilityScratch(command *exec.Cmd, scratch string) {
	command.Dir = scratch
}

func newRecoveryScratch(prefix string) (string, func(), error) {
	path, err := os.MkdirTemp("", prefix)
	if err != nil {
		return "", nil, err
	}
	return path, func() { _ = os.RemoveAll(path) }, nil
}

func cleanupInactiveRecoveryScratch() {}

func privateRecoveryScratch(path string) bool {
	info, err := os.Stat(path)
	return err == nil && info.IsDir() && info.Mode().Perm()&0o077 == 0
}
