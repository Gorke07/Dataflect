package main

import (
	"context"
	"encoding/json"
	"errors"
	"io"
	"time"
)

const (
	nativePostgresBackup       = "native-postgres-backup"
	nativeMySQLBackup          = "native-mysql-backup"
	nativePostgresBackupMagic  = "CYDBBKP1"
	postgresBackupNoToolsExit  = 21
	postgresBackupTooLargeExit = 22
	backupUnsupportedExit      = 23
	backupVerificationExit     = 25
	backupSetupExit            = 26
	backupTimeoutExit          = 27
)

func decodeServerBackupRequest(input io.Reader, operation string) (source, error) {
	bounded, err := strictFileExportRequest(input, nativeExportRequestLimit)
	if err != nil {
		return source{}, err
	}
	data, err := io.ReadAll(bounded)
	if err != nil {
		return source{}, err
	}
	var requestedOperation string
	var config source
	err = parseDatabasePolicyObject(data, func(key string, decoder *json.Decoder) error {
		switch key {
		case "operation":
			return decodeRestoreValue(decoder, &requestedOperation)
		case "source":
			return decodeRestoreSource(decoder, &config)
		default:
			return errPostgresBackupConnection
		}
	})
	engine := "postgres"
	if operation == nativeMySQLBackup {
		engine = "mysql"
	} else if operation != nativePostgresBackup {
		return source{}, errPostgresBackupConnection
	}
	if err != nil || requestedOperation != operation || config.Engine != engine || !config.ReadOnly ||
		config.Path != "" || config.SSHBastion != "" || config.LocalPlaintext {
		return source{}, errPostgresBackupConnection
	}
	return config, nil
}

func runNativeServerBackupCLI(ctx context.Context, operation string, input io.Reader, output io.Writer) error {
	ctx, cancel := context.WithTimeout(ctx, postgresBackupTimeout)
	defer cancel()
	input, finish := cancellableRecoveryInput(ctx, input)
	defer finish()
	deadline, _ := ctx.Deadline()
	if reader, ok := input.(interface{ SetReadDeadline(time.Time) error }); ok {
		_ = reader.SetReadDeadline(deadline)
		stop := context.AfterFunc(ctx, func() { _ = reader.SetReadDeadline(time.Now()) })
		defer stop()
	}
	if writer, ok := output.(interface{ SetWriteDeadline(time.Time) error }); ok {
		_ = writer.SetWriteDeadline(deadline)
	}
	config, err := decodeServerBackupRequest(input, operation)
	if ctx.Err() != nil {
		return ctx.Err()
	}
	if err != nil {
		return err
	}
	stream := &nativeExportFrames{ctx: ctx, output: output, backup: true}
	backup := writePostgresBackup
	if config.Engine == "mysql" {
		backup = writeMySQLBackup
	}
	result, err := backup(ctx, config, stream)
	if err != nil {
		return err
	}
	if result == nil || !result.Verified || result.Bytes > postgresBackupArchiveLimit {
		return errPostgresArchiveInvalid
	}
	return stream.finish(int(result.Bytes))
}

func serverBackupExitCode(err error) int {
	switch {
	case errors.Is(err, context.DeadlineExceeded):
		return backupTimeoutExit
	case errors.Is(err, errPostgresArchiveInvalid):
		return backupVerificationExit
	case errors.Is(err, errPostgresBackupConnection):
		return backupSetupExit
	case errors.Is(err, errPostgresToolsUnavailable):
		return postgresBackupNoToolsExit
	case errors.Is(err, errPostgresBackupTooLarge):
		return postgresBackupTooLargeExit
	case errors.Is(err, errMySQLBackupUnsupported):
		return backupUnsupportedExit
	default:
		return 1
	}
}
