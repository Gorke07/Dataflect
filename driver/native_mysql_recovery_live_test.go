package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"database/sql"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	mysql "github.com/go-sql-driver/mysql"
)

const mysqlRecoveryFixturePrefix = "DATAFLECT_TEST_NATIVE_MYSQL_RECOVERY_"

func mysqlRecoveryFixture(t *testing.T, role string) source {
	t.Helper()
	if os.Getenv(mysqlRecoveryFixturePrefix+"SOURCE") == "" {
		t.Skip("requires the disposable MySQL or MariaDB recovery TLS fixture")
	}
	address := strings.Fields(os.Getenv(mysqlRecoveryFixturePrefix + role))
	if len(address) != 2 {
		t.Fatalf("missing recovery fixture address for %s", role)
	}
	user, network, ok := strings.Cut(address[0], "@")
	host, port, hasPort := strings.Cut(network, ":")
	if !ok || !hasPort || host != "127.0.0.1" || user == "" || !strings.HasPrefix(address[1], "recovery") {
		t.Fatalf("refusing unexpected recovery fixture scope for %s", role)
	}
	ca, err := os.ReadFile(os.Getenv(mysqlRecoveryFixturePrefix + "CA"))
	if err != nil {
		t.Fatal(err)
	}
	password := os.Getenv(mysqlRecoveryFixturePrefix + role + "_PASSWORD")
	if password == "" {
		t.Fatalf("no password for recovery fixture role %s", role)
	}
	return source{Engine: "mysql", Host: host, Port: parseTestPort(t, port), Database: address[1], User: user,
		Password: password, CACertificatePEM: string(ca), ReadOnly: true}
}

func mysqlRecoveryToolResolver(t *testing.T) func(context.Context, string) (mysqlTools, error) {
	t.Helper()
	bin := os.Getenv(mysqlRecoveryFixturePrefix + "BIN")
	flavor := os.Getenv(mysqlRecoveryFixturePrefix + "FLAVOR")
	if !filepath.IsAbs(bin) || flavor != "mysql" && flavor != "mariadb" {
		t.Fatal("fixture requires explicit matching dump and client binaries")
	}
	dump := "mysqldump"
	if flavor == "mariadb" {
		dump = "mariadb-dump"
	}
	tools := mysqlTools{dump: filepath.Join(bin, dump), restore: filepath.Join(bin, flavor)}
	if libraries := os.Getenv("DATAFLECT_TEST_MYSQL_DYLIB_PATH"); libraries != "" {
		tools.environment = []string{"DYLD_LIBRARY_PATH=" + libraries}
	}
	return func(_ context.Context, actual string) (mysqlTools, error) {
		if actual != flavor {
			return mysqlTools{}, errMySQLBackupUnsupported
		}
		return tools, nil
	}
}

func mysqlRecoveryAdmin(t *testing.T) *sql.DB {
	t.Helper()
	socket := os.Getenv(mysqlRecoveryFixturePrefix + "SOCKET")
	if !filepath.IsAbs(socket) || filepath.Base(socket) != "mysql.sock" || filepath.Dir(socket) != filepath.Dir(os.Getenv(mysqlRecoveryFixturePrefix+"ROOT")) {
		t.Fatal("a disposable recovery fixture Unix socket is required")
	}
	config := mysql.NewConfig()
	config.Net, config.Addr, config.User = "unix", socket, "root"
	connector, err := mysql.NewConnector(config)
	if err != nil {
		t.Fatal(err)
	}
	db := sql.OpenDB(connector)
	t.Cleanup(func() { _ = db.Close() })
	return db
}

func mysqlRecoverySnapshot(t *testing.T, ctx context.Context, db *sql.DB, schema string) []string {
	t.Helper()
	state := make([]string, 0, 5)
	for _, name := range []string{"accounts", "events"} {
		var table, definition string
		if err := db.QueryRowContext(ctx, "SHOW CREATE TABLE "+qualified("mysql", object{Schema: schema, Name: name})).Scan(&table, &definition); err != nil {
			t.Fatal(err)
		}
		// Oracle displays the otherwise implicit character set if it
		// differs from the new schema default. Compare the true column
		// metadata below and normalize only this redundant display token.
		state = append(state, strings.ReplaceAll(definition, " CHARACTER SET utf8mb4 COLLATE utf8mb4_bin", " COLLATE utf8mb4_bin"))
	}
	accounts := qualified("mysql", object{Schema: schema, Name: "accounts"})
	events := qualified("mysql", object{Schema: schema, Name: "events"})
	state = append(state, recoveryQuery[string](t, ctx, db, "SELECT GROUP_CONCAT(CONCAT(tenant_id,':',account_id,':',code) ORDER BY tenant_id,account_id) FROM "+accounts))
	const data = `SELECT GROUP_CONCAT(CONCAT(tenant_id,':',event_id,':',account_id,':',HEX(label),':',COALESCE(HEX(note),'NULL'),':',
		COALESCE(HEX(payload),'NULL'),':',CAST(amount AS CHAR),':',CAST(huge AS CHAR)) ORDER BY tenant_id,event_id SEPARATOR '|') FROM `
	state = append(state, recoveryQuery[string](t, ctx, db, data+events))
	const columns = `SELECT GROUP_CONCAT(CONCAT(TABLE_NAME,':',ORDINAL_POSITION,':',COLUMN_NAME,':',COLUMN_TYPE,':',
		IS_NULLABLE,':',COALESCE(CHARACTER_SET_NAME,''),':',COALESCE(COLLATION_NAME,''))
		ORDER BY BINARY TABLE_NAME,ORDINAL_POSITION SEPARATOR '|')
		FROM information_schema.COLUMNS WHERE BINARY TABLE_SCHEMA=?`
	state = append(state, recoveryQuery[string](t, ctx, db, columns, schema))
	return state
}

func mysqlRecoveryTemporalFixture(t *testing.T, ctx context.Context, admin *sql.DB, schema string) func(string) {
	t.Helper()
	if schema != "recoverysource" || !strings.HasPrefix(filepath.Base(filepath.Dir(os.Getenv(mysqlRecoveryFixturePrefix+"SOCKET"))), "cydbrm.") {
		t.Fatal("temporal recovery requires the private shell fixture")
	}
	if zone := recoveryQuery[string](t, ctx, admin, "SELECT @@global.time_zone"); zone != "SYSTEM" {
		t.Fatalf("expected an unmodified fixture server time zone, got %q", zone)
	}
	events := qualified("mysql", object{Schema: schema, Name: "events"})
	conn, err := admin.Conn(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	for _, statement := range []string{
		"SET SESSION time_zone='+00:00'",
		"ALTER TABLE " + events + " ADD COLUMN recorded TIMESTAMP(6) NULL, ADD COLUMN wall_time DATETIME(6) NULL",
		"UPDATE " + events + " SET recorded='2024-02-29 23:59:58.654321', wall_time='2024-03-01 00:00:01.123456' WHERE tenant_id=1 AND event_id=10",
		"SET GLOBAL time_zone='+05:45'",
	} {
		if _, err := conn.ExecContext(ctx, statement); err != nil {
			t.Fatal(err)
		}
	}
	t.Cleanup(func() {
		cleanup, cancel := context.WithTimeout(context.Background(), 5*time.Second)
		defer cancel()
		for _, statement := range []string{"SET GLOBAL time_zone='SYSTEM'", "ALTER TABLE " + events + " DROP COLUMN recorded, DROP COLUMN wall_time"} {
			if _, err := admin.ExecContext(cleanup, statement); err != nil {
				t.Error(err)
			}
		}
	})
	return func(schema string) {
		t.Helper()
		const query = `SELECT GROUP_CONCAT(CONCAT(COALESCE(CAST(UNIX_TIMESTAMP(recorded) AS CHAR),'NULL'),':',
			COALESCE(CAST(wall_time AS CHAR),'NULL')) ORDER BY tenant_id,event_id SEPARATOR '|') FROM `
		const want = "1709251198.654321:2024-03-01 00:00:01.123456|NULL:NULL|NULL:NULL"
		got := recoveryQuery[string](t, ctx, admin, query+qualified("mysql", object{Schema: schema, Name: "events"}))
		if got != want {
			t.Fatalf("%s temporal values differ: got %q, want %q", schema, got, want)
		}
	}
}

func TestLiveMySQLRecoveryRestoresOnlyFreshDatabase(t *testing.T) {
	original := mysqlRecoveryFixture(t, "SOURCE")
	maintenance := mysqlRecoveryFixture(t, "MAINTENANCE_GO")
	original.MySQLSessionTimeZone, maintenance.MySQLSessionTimeZone = "+03:30", "-07:00"
	corrupt := mysqlRecoveryFixture(t, "MAINTENANCE_CORRUPT")
	occupied := mysqlRecoveryFixture(t, "MAINTENANCE_OCCUPIED")
	destination := os.Getenv(mysqlRecoveryFixturePrefix + "NEW_GO_DATABASE")
	corruptName := os.Getenv(mysqlRecoveryFixturePrefix + "NEW_CORRUPT_DATABASE")
	occupiedName := os.Getenv(mysqlRecoveryFixturePrefix + "OCCUPIED")
	neighbor := os.Getenv(mysqlRecoveryFixturePrefix + "NEIGHBOR")
	if destination != "recoverygo" || corruptName != "recoverycorrupt" || occupiedName != "recoveryoccupied" || neighbor != "recoveryneighbor" {
		t.Fatal("use the disposable MySQL recovery fixture")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()
	admin := mysqlRecoveryAdmin(t)
	isDatabase := func(name string) bool {
		return recoveryQuery[bool](t, ctx, admin, "SELECT EXISTS(SELECT 1 FROM information_schema.SCHEMATA WHERE BINARY SCHEMA_NAME=?)", name)
	}
	if isDatabase(destination) || isDatabase(corruptName) {
		t.Fatal("positive and corrupt destinations must initially be absent")
	}
	verifyTemporal := mysqlRecoveryTemporalFixture(t, ctx, admin, original.Database)
	verifyTemporal(original.Database)
	before := mysqlRecoverySnapshot(t, ctx, admin, original.Database)
	if !strings.Contains(before[3], "00FF80:1234567890123456789012345.12345678901234567890:18446744073709551615") {
		t.Fatalf("missing exact binary/decimal/unsigned fixture")
	}

	var archive bytes.Buffer
	receipt, err := writeMySQLBackupWithTools(ctx, original, &archive, mysqlRecoveryToolResolver(t))
	if err != nil || receipt == nil || !receipt.Verified || receipt.Bytes != int64(archive.Len()) || !bytes.HasPrefix(archive.Bytes(), []byte("CYMYSQL1")) {
		t.Fatalf("verified recovery artifact was not generated: %v", err)
	}

	policyFile := filepath.Join(t.TempDir(), "policy.json")
	t.Setenv("DATAFLECT_DATABASE_POLICY", policyFile)
	setPolicy := func(targetEnvironment string) {
		t.Helper()
		var rules []map[string]any
		for _, entry := range []struct{ database, environment string }{
			{maintenance.Database, "development"}, {destination, targetEnvironment}, {corruptName, "development"}, {occupiedName, "development"},
		} {
			rules = append(rules, map[string]any{
				"engine": "mysql", "host": maintenance.Host, "port": maintenance.Port, "database": entry.database, "environment": entry.environment,
			})
		}
		raw, err := json.Marshal(map[string]any{"version": 2, "allowed_write_environments": []string{"development"}, "endpoints": rules})
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(policyFile, raw, 0o600); err != nil {
			t.Fatal(err)
		}
	}
	request := func(operation string, connection source, database string, review *postgresRestoreReview, content []byte) nativePostgresRestoreReply {
		t.Helper()
		metadata, err := json.Marshal(struct {
			Operation   string                 `json:"operation"`
			Source      source                 `json:"source"`
			Destination string                 `json:"destination"`
			Environment string                 `json:"environment"`
			Review      *postgresRestoreReview `json:"review,omitempty"`
		}{operation, connection, database, "development", review})
		if err != nil {
			t.Fatal(err)
		}
		var input bytes.Buffer
		if err := binary.Write(&input, binary.BigEndian, uint32(len(metadata))); err != nil {
			t.Fatal(err)
		}
		input.Write(metadata)
		input.Write(content)
		return getNativeServerRestoreReply(ctx, &input, "mysql")
	}
	blocked := func(reply nativePostgresRestoreReply, code string) {
		t.Helper()
		if reply.Issue == nil || reply.Issue.Code != code || reply.Issue.Outcome != postgresRestoreBeforeCreation || reply.Review != nil || reply.Result != nil {
			t.Fatalf("expected %s before creation, got %+v", code, reply.Issue)
		}
	}
	setPolicy("development")
	const reviewOp, applyOp = "native-mysql-restore-review", "native-mysql-restore-apply"
	blocked(request(reviewOp, occupied, occupiedName, nil, archive.Bytes()), "occupied")
	truncated := archive.Bytes()[:archive.Len()/2]
	blocked(request(reviewOp, corrupt, corruptName, nil, truncated), "archive_invalid")
	review := request(reviewOp, maintenance, destination, nil, archive.Bytes())
	if review.Review == nil || review.Issue != nil || review.Review.Bytes != int64(archive.Len()) || review.Review.Objects < 2 {
		t.Fatalf("missing framed archive review: %+v", review.Issue)
	}
	if isDatabase(destination) || isDatabase(corruptName) {
		t.Fatal("review created a database")
	}

	maintenance.ReadOnly = false
	setPolicy("production")
	blocked(request(applyOp, maintenance, destination, review.Review, archive.Bytes()), "policy_denied")
	if isDatabase(destination) {
		t.Fatal("a revoked review created a target")
	}
	setPolicy("development")
	applied := request(applyOp, maintenance, destination, review.Review, archive.Bytes())
	if applied.Result == nil || applied.Issue != nil || applied.Result.Outcome != postgresRestoreRestored {
		t.Fatalf("reviewed restore did not complete: %+v", applied.Issue)
	}
	t.Cleanup(func() { catalogExec(t, admin, "DROP DATABASE "+quote("mysql", destination)) })
	verifyTemporal(destination)
	got := mysqlRecoverySnapshot(t, ctx, admin, destination)
	for index := range before {
		if before[index] != got[index] {
			t.Fatalf("restored rows or table definition differ at component %d:\nsource: %s\ntarget: %s", index, before[index], got[index])
		}
	}
	blocked(request(applyOp, maintenance, destination, review.Review, archive.Bytes()), "occupied")
	// Keep the archive structurally valid, but introduce an orphan so
	// the server rejects the foreign key after CREATE DATABASE.
	const manifestStart = len(mysqlBackupMagic) + 4
	headerSize := int(binary.BigEndian.Uint32(archive.Bytes()[len(mysqlBackupMagic):manifestStart]))
	sqlStart := manifestStart + headerSize
	var manifest mysqlBackupManifest
	if err := json.Unmarshal(archive.Bytes()[manifestStart:sqlStart], &manifest); err != nil {
		t.Fatal(err)
	}
	body := archive.Bytes()[sqlStart:]
	if bytes.Count(body, []byte("(1,10,1,")) != 1 {
		t.Fatal("fixture event cannot be altered deterministically")
	}
	body = bytes.Replace(body, []byte("(1,10,1,"), []byte("(1,10,999,"), 1)
	digest := sha256.Sum256(body)
	manifest.SQLBytes, manifest.SHA256 = int64(len(body)), hex.EncodeToString(digest[:])
	header, err := json.Marshal(manifest)
	if err != nil {
		t.Fatal(err)
	}
	var invalidForeignKey bytes.Buffer
	invalidForeignKey.WriteString(mysqlBackupMagic)
	if err := binary.Write(&invalidForeignKey, binary.BigEndian, uint32(len(header))); err != nil {
		t.Fatal(err)
	}
	invalidForeignKey.Write(header)
	invalidForeignKey.Write(body)
	failureReview := request(reviewOp, corrupt, corruptName, nil, invalidForeignKey.Bytes())
	if failureReview.Review == nil || failureReview.Issue != nil || isDatabase(corruptName) {
		t.Fatalf("foreign-key failure must pass artifact review without creating a database: %+v", failureReview.Issue)
	}
	corrupt.ReadOnly = false
	failed := request(applyOp, corrupt, corruptName, failureReview.Review, invalidForeignKey.Bytes())
	if failed.Issue == nil || failed.Issue.Outcome != postgresRestoreCreatedUnrestored ||
		failed.Result != nil || !isDatabase(corruptName) {
		t.Fatalf("foreign-key failure did not report the fresh partial database: %+v", failed.Issue)
	}
	if recoveryQuery[int](t, ctx, admin, "SELECT count(*) FROM information_schema.REFERENTIAL_CONSTRAINTS WHERE CONSTRAINT_SCHEMA=?", corruptName) != 0 {
		t.Fatal("the invalid foreign key was installed")
	}

	if recoveryQuery[string](t, ctx, admin, "SELECT note FROM recoveryneighbor.sentinel WHERE id=1") != "keep neighbor" ||
		recoveryQuery[string](t, ctx, admin, "SELECT note FROM recoveryoccupied.sentinel WHERE id=1") != "keep occupied" ||
		recoveryQuery[int](t, ctx, admin, "SELECT count(*) FROM information_schema.TABLES WHERE TABLE_SCHEMA IN ('recoveryneighbor','recoveryoccupied')") != 2 {
		t.Fatal("restore changed unrelated schemas")
	}
}

func TestLiveMySQLRecoveryFencesDDLandReleasesOnCancel(t *testing.T) {
	config := mysqlRecoveryFixture(t, "SOURCE")
	ctx, stop := context.WithTimeout(context.Background(), 12*time.Second)
	defer stop()
	cancelCtx, cancel := context.WithCancel(ctx)
	defer cancel()
	admin := mysqlRecoveryAdmin(t)
	pause := t.TempDir()
	ready := filepath.Join(pause, "ready")
	wrapper := filepath.Join(pause, "dump")
	if err := os.WriteFile(wrapper, []byte("#!/bin/sh\nprintf ready > \"$DATAFLECT_DUMP_TEST_READY\"\nexec /bin/sleep 30\n"), 0o700); err != nil {
		t.Fatal(err)
	}
	resolve := mysqlRecoveryToolResolver(t)
	type backupAttempt struct {
		err    error
		length int
	}
	done := make(chan backupAttempt, 1)
	go func() {
		var archive bytes.Buffer
		_, err := writeMySQLBackupWithTools(cancelCtx, config, &archive, func(ctx context.Context, flavor string) (mysqlTools, error) {
			tools, err := resolve(ctx, flavor)
			if err == nil {
				tools.dump = wrapper
				tools.environment = append(tools.environment, "DATAFLECT_DUMP_TEST_READY="+ready)
			}
			return tools, err
		})
		done <- backupAttempt{err, archive.Len()}
	}()
	poll := time.NewTicker(20 * time.Millisecond)
	defer poll.Stop()
	for {
		if _, err := os.Stat(ready); err == nil {
			break
		}
		select {
		case early := <-done:
			t.Fatalf("backup aborted before reaching dump: %v", early.err)
		case <-ctx.Done():
			t.Fatal("backup did not reach the fenced dump")
		case <-poll.C:
		}
	}

	const ddl = "ALTER TABLE recoverysource.events ADD COLUMN recovery_fence_probe INT NULL"
	altered := make(chan error, 1)
	go func() {
		_, err := admin.ExecContext(ctx, ddl)
		altered <- err
	}()
	const waiting = `SELECT EXISTS(SELECT 1 FROM information_schema.PROCESSLIST WHERE INFO=? AND LOWER(STATE) LIKE '%wait%')`
	for !recoveryQuery[bool](t, ctx, admin, waiting, ddl) {
		select {
		case err := <-altered:
			t.Fatalf("backed up schema was not fenced against DDL: %v", err)
		case <-ctx.Done():
			t.Fatal("expected server evidence of blocked DDL")
		case <-poll.C:
		}
	}
	cancel()
	select {
	case attempt := <-done:
		if !errors.Is(attempt.err, context.Canceled) || attempt.length != 0 {
			t.Fatalf("cancelled backup emitted archive bytes: %+v", attempt)
		}
	case <-ctx.Done():
		t.Fatal("backup did not stop after cancellation")
	}
	select {
	case err := <-altered:
		if err != nil {
			t.Fatalf("DDL remained blocked after cancellation: %v", err)
		}
	case <-ctx.Done():
		t.Fatal("backup fence remained after cancellation")
	}
	catalogExec(t, admin, "ALTER TABLE recoverysource.events DROP COLUMN recovery_fence_probe")
}
