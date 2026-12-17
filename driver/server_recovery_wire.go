package main

import (
	"context"
	"io"
	"os/signal"
	"syscall"
)

const recoveryCancellationAcknowledgement = "dataflect-database-recovery cancellation=event\n"

func isServerRecoveryCLI(operation string) bool {
	switch operation {
	case nativePostgresBackup, nativeMySQLBackup, nativePostgresRestoreCLI, nativeMySQLRestoreCLI:
		return true
	default:
		return false
	}
}

func runServerRecoveryCLI(operation string, native bool, input io.Reader, output io.Writer) int {
	parent, stopSignal := signal.NotifyContext(context.Background(), syscall.SIGTERM)
	defer stopSignal()
	ctx, stop, err := newRecoveryCancellation(parent)
	if err != nil {
		return 1
	}
	defer stop()
	if native {
		if writeDriverHeader(output, nativeProtocolBanner) != nil {
			return 1
		}
		if recoveryEventNegotiated(ctx) && writeDriverHeader(output, recoveryCancellationAcknowledgement) != nil {
			return 1
		}
	}
	switch operation {
	case nativePostgresBackup, nativeMySQLBackup:
		if err := runNativeServerBackupCLI(ctx, operation, input, output); err != nil {
			return serverBackupExitCode(err)
		}
	case nativePostgresRestoreCLI, nativeMySQLRestoreCLI:
		engine := "postgres"
		if operation == nativeMySQLRestoreCLI {
			engine = "mysql"
		}
		if err := runNativeServerRestore(ctx, input, output, engine); err != nil {
			return 1
		}
	default:
		return 1
	}
	return 0
}
