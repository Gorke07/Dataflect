package main

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"
)

func TestSQLiteBackupIncludesCommittedWALAndStandsAlone(t *testing.T) {
	workspace := t.TempDir()
	t.Chdir(workspace)
	path := filepath.Join(workspace, "main.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	// Keep this same source connection alive and leave committed changes in WAL.
	db.SetMaxOpenConns(1)
	if _, err := db.Exec(`PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
		CREATE TABLE orders (id INTEGER PRIMARY KEY, note TEXT);
		INSERT INTO orders VALUES (1, 'checkpointed'); PRAGMA wal_checkpoint(TRUNCATE);
		UPDATE orders SET note='committed in WAL' WHERE id=1;
		CREATE INDEX orders_note ON orders(note);
		CREATE TABLE payload (bytes BLOB);
		INSERT INTO payload VALUES (zeroblob(1048576));`); err != nil {
		t.Fatal(err)
	}
	wal, err := os.Stat(path + "-wal")
	if err != nil || wal.Size() == 0 {
		t.Fatalf("fixture has no nonempty WAL: %v", err)
	}
	writer, err := db.Begin()
	if err != nil {
		t.Fatal(err)
	}
	defer writer.Rollback()
	if _, err := writer.Exec("UPDATE orders SET note='still uncommitted' WHERE id=1"); err != nil {
		t.Fatal(err)
	}
	source, err := connect(source{Engine: "sqlite", Path: path, ReadOnly: true}, "backup-sqlite")
	if err != nil {
		t.Fatal(err)
	}
	defer source.Close()
	if err := os.Mkdir("backups", 0700); err != nil {
		t.Fatal(err)
	}
	destination := filepath.Join("backups", "archive.sqlite3")
	result, err := backupSQLite(context.Background(), source, "sqlite", destination, false)
	if err != nil {
		t.Fatal(err)
	}
	info, err := os.Stat(destination)
	if err != nil || info.Size() != result.Bytes || result.Bytes == 0 {
		t.Fatalf("backup size does not match file: %+v, %v", result, err)
	}
	if runtime.GOOS != "windows" && info.Mode().Perm()&0077 != 0 {
		t.Fatalf("backup file is accessible outside its owner: %s", info.Mode())
	}
	restored, err := sql.Open("sqlite3", sqliteFileURI(filepath.Join(workspace, destination), "mode=ro&immutable=1"))
	if err != nil {
		t.Fatal(err)
	}
	defer restored.Close()
	var note, integrity string
	if err := restored.QueryRow("SELECT note FROM orders WHERE id=1").Scan(&note); err != nil || note != "committed in WAL" {
		t.Fatalf("unexpected note in snapshot: %q, %v", note, err)
	}
	if err := restored.QueryRow("PRAGMA integrity_check").Scan(&integrity); err != nil || integrity != "ok" {
		t.Fatalf("unexpected integrity check: %q, %v", integrity, err)
	}
	var index string
	if err := restored.QueryRow("SELECT name FROM sqlite_schema WHERE type='index' AND name='orders_note'").Scan(&index); err != nil {
		t.Fatalf("index was not carried over from WAL: %v", err)
	}
	var size int
	if err := restored.QueryRow("SELECT length(bytes) FROM payload").Scan(&size); err != nil || size != 1048576 {
		t.Fatalf("multi-step backup truncated the payload: %d, %v", size, err)
	}
	assertOnlyBackupFile(t, "backups", "archive.sqlite3")
}

func TestVerifiedSQLiteBackupChecksPrivateWALSnapshot(t *testing.T) {
	_, req := newSQLiteCheckFixture(t, `PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
		CREATE TABLE inventories(id INTEGER PRIMARY KEY, stock INTEGER CHECK(stock > 0));
		CREATE TABLE scans(id INTEGER PRIMARY KEY, item INTEGER REFERENCES inventories(id));
		INSERT INTO inventories VALUES(1, 10); PRAGMA wal_checkpoint(TRUNCATE);
		UPDATE inventories SET stock=11 WHERE id=1; INSERT INTO scans VALUES(7,1);`)
	original, err := os.ReadFile(req.Source.Path)
	if err != nil {
		t.Fatal(err)
	}
	wal, err := os.ReadFile(req.Source.Path + "-wal")
	if err != nil || len(wal) == 0 {
		t.Fatalf("fixture must have committed WAL bytes (%v)", err)
	}
	if err := os.Mkdir("backups", 0700); err != nil {
		t.Fatal(err)
	}
	req.Operation = "backup-sqlite-verified"
	if operationTimeout(req.Operation) != 90*time.Second {
		t.Fatal("verified backup must use the bounded maintenance timeout")
	}
	req.Transfer.Path = "backups/verified.sqlite3"
	result := assertExecute(t, req).Backup
	info, err := os.Stat(req.Transfer.Path)
	if err != nil || result == nil || !result.Verified || result.Bytes <= 0 || result.Bytes != info.Size() {
		t.Fatalf("unexpected verified backup receipt: %+v (%v)", result, err)
	}
	restored, err := sql.Open("sqlite3", sqliteFileURI(filepath.Join(filepath.Dir(req.Source.Path), req.Transfer.Path), "mode=ro&immutable=1"))
	if err != nil {
		t.Fatal(err)
	}
	defer restored.Close()
	var stock int
	if err := restored.QueryRow("SELECT stock FROM inventories JOIN scans ON scans.item=inventories.id WHERE scans.id=7").Scan(&stock); err != nil || stock != 11 {
		t.Fatalf("snapshot does not contain the committed WAL changes: %d (%v)", stock, err)
	}
	assertOnlyBackupFile(t, "backups", "verified.sqlite3")
	backup, err := os.ReadFile(req.Transfer.Path)
	if err != nil {
		t.Fatal(err)
	}
	if response, err := execute(context.Background(), req); err == nil || response.Backup != nil || !strings.Contains(err.Error(), "already exists") {
		t.Fatalf("verified backup accepted an existing destination: %+v (%v)", response.Backup, err)
	}
	for path, expected := range map[string][]byte{req.Source.Path: original, req.Source.Path + "-wal": wal, req.Transfer.Path: backup} {
		if actual, err := os.ReadFile(path); err != nil || !bytes.Equal(actual, expected) {
			t.Fatalf("verification altered %q (%v)", path, err)
		}
	}
}

func TestVerifiedSQLiteBackupRefusesIssuesWithoutPublishingButPlainBackupRemainsAvailable(t *testing.T) {
	for _, tc := range []struct {
		name   string
		schema string
		reason string
	}{
		{"check", `CREATE TABLE scores(score INTEGER CHECK(score > 0));
			PRAGMA ignore_check_constraints=ON;
			INSERT INTO scores VALUES(-1);`, "integrity verification: CHECK constraint failed in scores"},
		{"foreign-key", `PRAGMA foreign_keys=OFF;
			CREATE TABLE parent(id INTEGER PRIMARY KEY);
			CREATE TABLE child(id INTEGER PRIMARY KEY, parent_id INTEGER REFERENCES parent(id));
			INSERT INTO child VALUES(1,99);`, `foreign key violations in table "child" (constraint 0)`},
	} {
		t.Run(tc.name, func(t *testing.T) {
			_, req := newSQLiteCheckFixture(t, tc.schema)
			original, err := os.ReadFile(req.Source.Path)
			if err != nil {
				t.Fatal(err)
			}
			if err := os.Mkdir("backups", 0700); err != nil {
				t.Fatal(err)
			}
			req.Operation = "backup-sqlite-verified"
			req.Transfer.Path = "backups/archive.db"
			if response, err := execute(context.Background(), req); err == nil || response.Backup != nil || !strings.Contains(err.Error(), tc.reason) {
				t.Fatalf("verified backup accepted damaged source: %+v (%v)", response.Backup, err)
			}
			assertOnlyBackupFile(t, "backups", "")
			req.Operation = "backup-sqlite"
			result := assertExecute(t, req)
			wire, err := json.Marshal(result)
			if err != nil || result.Backup == nil || result.Backup.Verified || bytes.Contains(wire, []byte("verified")) {
				t.Fatalf("unexpected plain backup receipt %s (%v)", wire, err)
			}
			assertOnlyBackupFile(t, "backups", "archive.db")
			if actual, err := os.ReadFile(req.Source.Path); err != nil || !bytes.Equal(actual, original) {
				t.Fatalf("backup changed the source database (%v)", err)
			}
		})
	}
}

func TestVerifiedSQLiteBackupRefusesCancellationAndNonSQLite(t *testing.T) {
	_, req := newSQLiteCheckFixture(t, "CREATE TABLE items(id INTEGER PRIMARY KEY)")
	if err := os.Mkdir("backups", 0700); err != nil {
		t.Fatal(err)
	}
	req.Operation = "backup-sqlite-verified"
	req.Transfer.Path = "backups/never.db"
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if response, err := execute(ctx, req); !errors.Is(err, context.Canceled) || response.Backup != nil {
		t.Fatalf("cancelled verified backup: %+v (%v)", response.Backup, err)
	}
	if err := verifySQLiteSnapshot(ctx, filepath.Join(t.TempDir(), "private.sqlite")); !errors.Is(err, context.Canceled) {
		t.Fatalf("verification did not honor cancellation: %v", err)
	}
	req.Source = source{Engine: "postgres"}
	if response, err := execute(context.Background(), req); err == nil || response.Backup != nil || !strings.Contains(err.Error(), "requires a workspace SQLite file") {
		t.Fatalf("unsupported source was not rejected before connecting: %+v (%v)", response.Backup, err)
	}
	assertOnlyBackupFile(t, "backups", "")
}

func TestSQLiteBackupRejectsUnscopedAndExistingDestinations(t *testing.T) {
	workspace, outside := t.TempDir(), t.TempDir()
	t.Chdir(workspace)
	if err := os.WriteFile("existing.db", []byte("original"), 0600); err != nil {
		t.Fatal(err)
	}
	for _, path := range []string{"../outside.db", ".hidden/report.db", "a/../report.db", "report.csv", filepath.Join(outside, "absolute.db")} {
		if _, err := backupSQLite(context.Background(), nil, "sqlite", path, false); err == nil {
			t.Errorf("accepted invalid backup path %q", path)
		}
	}
	if _, err := backupSQLite(context.Background(), nil, "postgres", "archive.db", false); err == nil {
		t.Error("accepted unsupported engine")
	}
	if _, err := backupSQLite(context.Background(), nil, "sqlite", "existing.db", false); err == nil || !strings.Contains(err.Error(), "already exists") {
		t.Errorf("expected existing destination error, got %v", err)
	}
	if data, err := os.ReadFile("existing.db"); err != nil || string(data) != "original" {
		t.Fatalf("existing file changed: %q, %v", data, err)
	}
	if err := os.Symlink(outside, "outside"); err == nil {
		if _, err := backupSQLite(context.Background(), nil, "sqlite", filepath.Join("outside", "escape.db"), false); err == nil {
			t.Error("accepted a destination outside the workspace through a symlink")
		}
		if _, err := os.Stat(filepath.Join(outside, "escape.db")); !errors.Is(err, os.ErrNotExist) {
			t.Fatalf("unexpected outside destination: %v", err)
		}
	}
}

func TestSQLiteBackupDoesNotPublishWhenCancelled(t *testing.T) {
	workspace := t.TempDir()
	t.Chdir(workspace)
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	root, err := os.OpenRoot(workspace)
	if err != nil {
		t.Fatal(err)
	}
	defer root.Close()
	data := bytes.NewReader(bytes.Repeat([]byte("snapshot"), 1<<14))
	reader := backupReadFunc(func(buffer []byte) (int, error) {
		count, err := data.Read(buffer)
		cancel()
		return count, err
	})
	if _, err := publishSQLiteBackup(ctx, root, "cancelled.db", reader); !errors.Is(err, context.Canceled) {
		t.Fatalf("expected cancellation, got %v", err)
	}
	assertOnlyBackupFile(t, workspace, "")
}

func TestSQLiteBackupPublishRespectsConcurrentFileCreation(t *testing.T) {
	workspace := t.TempDir()
	root, err := os.OpenRoot(workspace)
	if err != nil {
		t.Fatal(err)
	}
	defer root.Close()
	data := bytes.NewBufferString("snapshot")
	reader := backupReadFunc(func(buffer []byte) (int, error) {
		if data.Len() > 0 {
			if err := root.WriteFile("raced.sqlite", []byte("concurrent file"), 0600); err != nil {
				return 0, err
			}
		}
		return data.Read(buffer)
	})
	if _, err := publishSQLiteBackup(context.Background(), root, "raced.sqlite", reader); err == nil || !strings.Contains(err.Error(), "already exists") {
		t.Fatalf("expected no-overwrite publication, got %v", err)
	}
	result, err := root.ReadFile("raced.sqlite")
	if err != nil || string(result) != "concurrent file" {
		t.Fatalf("concurrent file changed: %q, %v", result, err)
	}
	assertOnlyBackupFile(t, workspace, "raced.sqlite")
}

type backupReadFunc func([]byte) (int, error)

func (fn backupReadFunc) Read(buffer []byte) (int, error) { return fn(buffer) }

func assertOnlyBackupFile(t *testing.T, directory, expected string) {
	t.Helper()
	entries, err := os.ReadDir(directory)
	if err != nil {
		t.Fatal(err)
	}
	if expected == "" {
		if len(entries) != 0 {
			t.Fatalf("unexpected files: %v", entries)
		}
	} else if len(entries) != 1 || entries[0].Name() != expected {
		t.Fatalf("expected only %q, found %v", expected, entries)
	}
}
