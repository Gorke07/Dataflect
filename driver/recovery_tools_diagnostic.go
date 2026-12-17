package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"io"
	"os"
	"regexp"
	"runtime"
	"strings"
	"sync"
	"time"
)

const recoveryToolsDiagnostic = "--check-database-recovery-tools"
const recoveryToolIdentityPrefix = "--identity="
const maxRecoveryToolBytes = 512 << 20

var recoveryToolVersionNumber = regexp.MustCompile(`\A[0-9]+\.[0-9]+(?:\.[0-9]+)?\z`)

type recoveryToolsReport struct {
	Version  int  `json:"version"`
	Postgres bool `json:"postgres"`
	MySQL    bool `json:"mysql"`
	MariaDB  bool `json:"mariadb"`
}

type recoveryToolIdentity struct {
	Version       int    `json:"version"`
	Engine        string `json:"engine"`
	ToolVersion   string `json:"tool_version"`
	DumpSHA256    string `json:"dump_sha256"`
	RestoreSHA256 string `json:"restore_sha256"`
}

func runRecoveryToolsDiagnostic(args []string, output io.Writer) int {
	if len(args) == 0 || len(args) > 2 || args[0] != recoveryToolsDiagnostic {
		return 2
	}
	if len(args) == 2 {
		engine, ok := strings.CutPrefix(args[1], recoveryToolIdentityPrefix)
		if !ok || (engine != "postgres" && engine != "mysql" && engine != "mariadb") {
			return 2
		}
		ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		identity, ok := selectedRecoveryToolIdentity(ctx, engine)
		if !ok || json.NewEncoder(output).Encode(identity) != nil {
			return 1
		}
		return 0
	}
	cleanupInactiveRecoveryScratch()

	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	report := recoveryToolsReport{Version: 1}
	var checks sync.WaitGroup
	checks.Go(func() { report.Postgres = postgresRecoveryToolsAvailable(ctx) })
	checks.Go(func() {
		_, err := discoverMySQLBackupTools(ctx, "mysql")
		report.MySQL = err == nil
	})
	checks.Go(func() {
		_, err := discoverMySQLBackupTools(ctx, "mariadb")
		report.MariaDB = err == nil
	})
	checks.Wait()
	if err := json.NewEncoder(output).Encode(report); err != nil {
		return 1
	}
	return 0
}

func selectedRecoveryToolIdentity(ctx context.Context, engine string) (recoveryToolIdentity, bool) {
	if engine == "postgres" {
		tools, err := findPostgresBackupTools(ctx)
		if err != nil {
			return recoveryToolIdentity{}, false
		}
		return attestRecoveryToolIdentity(ctx, engine, tools.dump, tools.restore, func() string {
			dump := postgresRecoveryToolVersion(ctx, tools.dump, "pg_dump")
			restore := postgresRecoveryToolVersion(ctx, tools.restore, "pg_restore")
			if dump != restore {
				return ""
			}
			version, _, _ := strings.Cut(dump, " ")
			return version
		})
	}
	tools, err := discoverMySQLBackupTools(ctx, engine)
	if err != nil {
		return recoveryToolIdentity{}, false
	}
	return attestRecoveryToolIdentity(ctx, engine, tools.dump, tools.restore, func() string {
		version := func(path string) string {
			var output strings.Builder
			bounded := postgresBackupLimitWriter{target: &output, remaining: 4096}
			command := tools.command(ctx, path, "--no-defaults", "--version")
			command.Stdout = &bounded
			if err := command.Run(); err != nil || bounded.exceeded {
				return ""
			}
			return mysqlBackupVersion(output.String(), engine)
		}
		dump := version(tools.dump)
		if dump == version(tools.restore) {
			return dump
		}
		return ""
	})
}

func attestRecoveryToolIdentity(ctx context.Context, engine, dump, restore string, version func() string) (recoveryToolIdentity, bool) {
	if ctx.Err() != nil {
		return recoveryToolIdentity{}, false
	}
	dumpDigest, dumpInfo := hashRecoveryTool(dump)
	if ctx.Err() != nil || dumpInfo == nil {
		return recoveryToolIdentity{}, false
	}
	restoreDigest, restoreInfo := hashRecoveryTool(restore)
	if ctx.Err() != nil || restoreInfo == nil {
		return recoveryToolIdentity{}, false
	}
	toolVersion := version()
	if ctx.Err() != nil || !recoveryToolVersionNumber.MatchString(toolVersion) ||
		!recoveryToolFileUnchanged(dump, dumpInfo) || !recoveryToolFileUnchanged(restore, restoreInfo) {
		return recoveryToolIdentity{}, false
	}
	return recoveryToolIdentity{Version: 1, Engine: engine, ToolVersion: toolVersion, DumpSHA256: dumpDigest, RestoreSHA256: restoreDigest}, true
}

func hashRecoveryTool(path string) (string, os.FileInfo) {
	info, err := os.Stat(path)
	if err != nil || !info.Mode().IsRegular() || info.Size() < 1 || info.Size() > maxRecoveryToolBytes {
		return "", nil
	}
	file, err := os.Open(path)
	if err != nil {
		return "", nil
	}
	defer file.Close()
	opened, err := file.Stat()
	if err != nil || !os.SameFile(info, opened) || !opened.Mode().IsRegular() {
		return "", nil
	}
	hash := sha256.New()
	if size, err := io.Copy(hash, io.LimitReader(file, info.Size()+1)); err != nil || size != info.Size() {
		return "", nil
	}
	return hex.EncodeToString(hash.Sum(nil)), info
}

func recoveryToolFileUnchanged(path string, expected os.FileInfo) bool {
	actual, err := os.Stat(path)
	return err == nil && os.SameFile(actual, expected) && actual.Mode() == expected.Mode() &&
		actual.Size() == expected.Size() && actual.ModTime().Equal(expected.ModTime())
}

func postgresRecoveryToolsAvailable(ctx context.Context) bool {
	tools, err := findPostgresBackupTools(ctx)
	if err != nil {
		return false
	}
	if runtime.GOOS == "windows" {
		return true // Windows discovery has already started and verified both executables.
	}
	dump := postgresRecoveryToolVersion(ctx, tools.dump, "pg_dump")
	return dump != "" && dump == postgresRecoveryToolVersion(ctx, tools.restore, "pg_restore")
}

func postgresRecoveryToolVersion(ctx context.Context, executable string, name string) string {
	var output bytes.Buffer
	bounded := postgresBackupLimitWriter{target: &output, remaining: 512}
	command := postgresUtilityCommand(ctx, executable, "--version")
	command.Stdout = &bounded
	if err := command.Run(); err != nil || bounded.exceeded {
		return ""
	}
	line := strings.TrimSpace(output.String())
	version, ok := strings.CutPrefix(line, name+" (PostgreSQL) ")
	if !ok || version == "" || version[0] < '0' || version[0] > '9' || strings.ContainsAny(version, "\r\n") {
		return ""
	}
	return version
}
