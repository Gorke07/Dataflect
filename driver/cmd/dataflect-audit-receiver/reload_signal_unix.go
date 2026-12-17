//go:build unix

package main

import (
	"os"
	"syscall"
)

func credentialReloadSignal() os.Signal { return syscall.SIGHUP }
