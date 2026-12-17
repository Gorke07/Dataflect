//go:build !windows

package main

import (
	"os/exec"
	"runtime"
)

func systemOpenSSH() (string, []string) {
	switch runtime.GOOS {
	case "darwin", "linux":
		return "/usr/bin/ssh", nil
	default:
		return "", nil
	}
}

func startSSHProcess(command *exec.Cmd) error { return command.Start() }

func (connection *sshForwardConnection) configurePlatformStream() {}
