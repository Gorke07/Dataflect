package main

import (
	"context"
	"crypto/rand"
	"database/sql"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/mattn/go-sqlite3"
)

type backupResult struct {
	Bytes    int64 `json:"bytes"`
	Verified bool  `json:"verified,omitempty"`
}

func backupSQLite(ctx context.Context, db *sql.DB, engine, destination string, verify bool) (*backupResult, error) {
	if engine != "sqlite" {
		return nil, errors.New("Online backup is available for SQLite databases.")
	}
	if err := validateBackupPath(destination); err != nil {
		return nil, err
	}
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	root, err := os.OpenRoot(".")
	if err != nil {
		return nil, err
	}
	defer root.Close()
	if _, err := root.Lstat(destination); err == nil {
		return nil, backupPathExists()
	} else if !errors.Is(err, os.ErrNotExist) {
		return nil, err
	}
	if parent, err := root.Stat(filepath.Dir(destination)); err != nil {
		return nil, err
	} else if !parent.IsDir() {
		return nil, errors.New("The backup destination needs an existing workspace directory.")
	}

	// SQLite works on a private path because the driver needs a filename for
	// its journal. Publishing uses the confined workspace root separately.
	scratch, err := os.MkdirTemp("", "dataflect-sqlite-backup-")
	if err != nil {
		return nil, err
	}
	defer os.RemoveAll(scratch)
	snapshotPath := filepath.Join(scratch, "snapshot.sqlite")
	if err := takeSQLiteSnapshot(ctx, db, snapshotPath); err != nil {
		return nil, err
	}
	if verify {
		if err := verifySQLiteSnapshot(ctx, snapshotPath); err != nil {
			return nil, err
		}
	}
	file, err := os.Open(snapshotPath)
	if err != nil {
		return nil, err
	}
	defer file.Close()
	size, err := publishSQLiteBackup(ctx, root, destination, file)
	if err != nil {
		return nil, err
	}
	return &backupResult{Bytes: size, Verified: verify}, nil
}

func validateBackupPath(path string) error {
	switch filepath.Ext(path) {
	case ".db", ".sqlite", ".sqlite3":
	default:
		return errors.New("Use a backup filename ending in .db, .sqlite or .sqlite3.")
	}
	normalized := filepath.FromSlash(path)
	if !filepath.IsLocal(normalized) || filepath.Clean(normalized) != normalized {
		return errors.New("Enter a workspace-relative path for the backup.")
	}
	for _, part := range strings.Split(filepath.ToSlash(path), "/") {
		if strings.HasPrefix(part, ".") {
			return errors.New("Backup paths cannot use hidden directories or parent traversal.")
		}
	}
	return nil
}

func backupPathExists() error {
	return errors.New("A file already exists at the backup path. Choose another name.")
}

func takeSQLiteSnapshot(ctx context.Context, source *sql.DB, path string) (result error) {
	target, err := sql.Open("dataflect-sqlite", sqliteFileURI(path, "mode=rwc"))
	if err != nil {
		return err
	}
	defer func() { result = errors.Join(result, target.Close()) }()
	targetConn, err := target.Conn(ctx)
	if err != nil {
		return err
	}
	defer targetConn.Close()
	if err := copySQLiteSnapshot(ctx, source, targetConn, 0); err != nil {
		return err
	}
	// The published copy is a standalone file independent of WAL sidecars.
	var journal string
	if err := targetConn.QueryRowContext(ctx, "PRAGMA journal_mode=DELETE").Scan(&journal); err != nil {
		return err
	}
	if journal != "delete" {
		return errors.New("SQLite could not finalize a standalone backup.")
	}
	return nil
}

func verifySQLiteSnapshot(ctx context.Context, path string) (result error) {
	// Only the private staged copy may open in read/write mode: SQLite skips
	// loading CHECK expressions in mode=ro. query_only forbids data writes.
	db, err := sql.Open("dataflect-sqlite", sqliteFileURI(path, "mode=rw&_query_only=on"))
	if err != nil {
		return err
	}
	defer func() { result = errors.Join(result, db.Close()) }()
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return err
	}
	defer tx.Rollback()
	var queryOnly int
	if err := tx.QueryRowContext(ctx, "PRAGMA query_only").Scan(&queryOnly); err != nil {
		return err
	}
	if queryOnly != 1 {
		return errors.New("SQLite could not verify the backup on a read-only connection.")
	}
	integrity, err := readGrid(ctx, tx, 1, "PRAGMA main.integrity_check(1)")
	if err != nil {
		return err
	}
	if !slices.Equal(integrity.Columns, []string{"integrity_check"}) || integrity.HiddenColumns != 0 || integrity.MoreRows || len(integrity.Rows) != 1 {
		return errors.New("SQLite returned an unexpected backup integrity check format.")
	}
	if finding := integrity.Rows[0][0]; finding != (value{Kind: "text", Text: "ok"}) {
		if (finding.Kind == "text" || finding.Kind == "truncated") && finding.Text != "" {
			return fmt.Errorf("The staged backup did not pass SQLite integrity verification: %s", safeSQLiteCheckText(finding.Text))
		}
		return errors.New("The staged backup did not pass SQLite integrity verification.")
	}
	references, err := readGrid(ctx, tx, 1, "PRAGMA main.foreign_key_check")
	if err != nil {
		return err
	}
	if !slices.Equal(references.Columns, []string{"table", "rowid", "parent", "fkid"}) || references.HiddenColumns != 0 {
		return errors.New("SQLite returned an unexpected backup foreign key check format.")
	}
	if len(references.Rows) != 0 {
		row := references.Rows[0]
		if constraint, err := strconv.ParseUint(row[3].Text, 10, 64); err == nil && row[0].Text != "" {
			return fmt.Errorf("The staged backup contains foreign key violations in table %q (constraint %d).", safeSQLiteCheckText(row[0].Text), constraint)
		}
		return errors.New("The staged backup contains foreign key violations.")
	}
	if references.MoreRows {
		return errors.New("The staged backup contains foreign key violations.")
	}
	if err := tx.Rollback(); err != nil {
		return err
	}
	return ctx.Err()
}

// A nonzero memoryLimit bounds the page footprint and configures a fresh in-memory destination.
func copySQLiteSnapshot(ctx context.Context, source *sql.DB, targetConn *sql.Conn, memoryLimit int64) error {
	sourceConn, err := source.Conn(ctx)
	if err != nil {
		return err
	}
	defer sourceConn.Close()
	// The read transaction pins the snapshot across backup steps while WAL
	// writers can continue committing to the source.
	readTx, err := sourceConn.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		return err
	}
	defer readTx.Rollback()
	var hasObjects bool
	if err := readTx.QueryRowContext(ctx, "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema)").Scan(&hasObjects); err != nil {
		return err
	}
	var pageLimit int64
	if memoryLimit > 0 {
		var pages, pageSize int64
		if err := readTx.QueryRowContext(ctx, "PRAGMA main.page_count").Scan(&pages); err != nil {
			return err
		}
		if err := readTx.QueryRowContext(ctx, "PRAGMA main.page_size").Scan(&pageSize); err != nil {
			return err
		}
		if pages < 0 || pageSize <= 0 || pages > memoryLimit/pageSize {
			return errors.New("The SQLite database exceeds the migration validation snapshot size limit.")
		}
		pageLimit = memoryLimit / pageSize
		// The backup API cannot change an in-memory database's page size.
		if _, err := targetConn.ExecContext(ctx, "PRAGMA main.page_size="+strconv.FormatInt(pageSize, 10)); err != nil {
			return err
		}
	}
	err = sourceConn.Raw(func(sourceDriver any) error {
		src, ok := sourceDriver.(*sqlite3.SQLiteConn)
		if !ok {
			return errors.New("SQLite backup requires a native SQLite source.")
		}
		return targetConn.Raw(func(targetDriver any) error {
			dest, ok := targetDriver.(*sqlite3.SQLiteConn)
			if !ok {
				return errors.New("SQLite backup requires a native SQLite destination.")
			}
			return copySQLitePages(ctx, src, dest)
		})
	})
	if err != nil {
		return err
	}
	if err := readTx.Rollback(); err != nil {
		return err
	}
	if pageLimit > 0 {
		var applied int64
		if err := targetConn.QueryRowContext(ctx, "PRAGMA main.max_page_count="+strconv.FormatInt(pageLimit, 10)).Scan(&applied); err != nil {
			return err
		}
		if applied > pageLimit {
			return errors.New("SQLite could not bound the migration validation snapshot size.")
		}
	}
	return nil
}

func copySQLitePages(ctx context.Context, source, target *sqlite3.SQLiteConn) (result error) {
	backup, err := target.Backup("main", source, "main")
	if err != nil {
		return err
	}
	defer func() { result = errors.Join(result, backup.Finish()) }()
	remaining := -1
	for {
		if err := ctx.Err(); err != nil {
			return err
		}
		done, err := backup.Step(128)
		if err != nil || done {
			return err
		}
		pages := backup.Remaining()
		if pages == remaining {
			// The driver reports SQLITE_BUSY and SQLITE_LOCKED as incomplete.
			timer := time.NewTimer(10 * time.Millisecond)
			select {
			case <-ctx.Done():
				timer.Stop()
				return ctx.Err()
			case <-timer.C:
			}
		}
		remaining = pages
	}
}

func publishSQLiteBackup(ctx context.Context, root *os.Root, destination string, data io.Reader) (int64, error) {
	pending := filepath.Join(filepath.Dir(destination), ".dataflect-backup-"+rand.Text())
	output, err := root.OpenFile(pending, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0600)
	if err != nil {
		return 0, err
	}
	defer root.Remove(pending)
	defer output.Close()
	size, err := io.Copy(output, backupReader{ctx: ctx, data: data})
	if err != nil {
		return 0, err
	}
	if err := output.Sync(); err != nil {
		return 0, err
	}
	if err := output.Close(); err != nil {
		return 0, err
	}
	if err := ctx.Err(); err != nil {
		return 0, err
	}
	if err := root.Link(pending, destination); err != nil {
		if errors.Is(err, os.ErrExist) {
			return 0, backupPathExists()
		}
		return 0, err
	}
	return size, nil
}

type backupReader struct {
	ctx  context.Context
	data io.Reader
}

func (reader backupReader) Read(buffer []byte) (int, error) {
	if err := reader.ctx.Err(); err != nil {
		return 0, err
	}
	return reader.data.Read(buffer)
}
