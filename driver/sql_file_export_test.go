package main

import (
	"bytes"
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestSQLFileExportWritesExactlyWithoutConnectingOrReplacing(t *testing.T) {
	t.Chdir(t.TempDir())
	if err := os.Mkdir("queries", 0700); err != nil {
		t.Fatal(err)
	}
	const statement = "\t-- query plan 🐚\r\nSELECT 'İstanbul', '{{literal}}', {{value}};\n\t"
	req := request{
		Operation: "export-sql-file",
		SQL:       statement,
		Source:    source{Engine: "unavailable"},
		Transfer:  transferRequest{Path: "queries/saved.sql"},
	}
	reply := assertExecute(t, req)
	if reply.Transfer == nil || reply.Transfer.Rows != 0 {
		t.Fatalf("missing file confirmation: %+v", reply.Transfer)
	}
	if got, err := os.ReadFile(req.Transfer.Path); err != nil || string(got) != statement {
		t.Fatalf("saved bytes differ: %q (%v)", got, err)
	}
	req.SQL = "SELECT 2"
	if result, err := execute(context.Background(), req); !errors.Is(err, errExportPathExists) || result.Transfer != nil {
		t.Fatalf("unexpected overwrite result: %+v (%v)", result.Transfer, err)
	}
	if got, err := os.ReadFile(req.Transfer.Path); err != nil || string(got) != statement {
		t.Fatalf("overwrite changed the original: %q (%v)", got, err)
	}
	files, err := os.ReadDir("queries")
	if err != nil || len(files) != 1 || files[0].Name() != "saved.sql" {
		t.Fatalf("unexpected output or pending file: %v (%v)", files, err)
	}
}

func TestSQLFileExportRejectsInvalidTextPathsAndCancellation(t *testing.T) {
	t.Chdir(t.TempDir())
	ctx := context.Background()
	req := request{Operation: "export-sql-file", Transfer: transferRequest{Path: "draft.sql"}}
	for _, sql := range []string{"", "\t\r\n ", "SELECT\x00 1", "SELECT\x7f 1", "SELECT\u008a 1", "SELECT\v 1", "SELECT '\xff'", strings.Repeat("🙂", sqlFileTextLimit+1)} {
		req.SQL = sql
		if result, err := execute(ctx, req); err == nil || result.Transfer != nil {
			t.Fatalf("invalid text was exported: %q", sql[:min(32, len(sql))])
		}
	}
	if _, err := os.Stat(req.Transfer.Path); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("invalid input left the target: %v", err)
	}
	req.SQL = strings.Repeat("🙂", sqlFileTextLimit)
	if reply := assertExecute(t, req); reply.Transfer == nil {
		t.Fatal("Unicode input at the character limit was rejected")
	}
	if got, err := os.ReadFile(req.Transfer.Path); err != nil || string(got) != req.SQL {
		t.Fatalf("Unicode character limit changed bytes: length %d (%v)", len(got), err)
	}
	req.SQL = "SELECT 1"
	outside := t.TempDir()
	for _, path := range []string{"../outside.sql", "inner/../outside.sql", ".hidden/draft.sql", "draft.txt", filepath.Join(outside, "outside.sql")} {
		req.Transfer.Path = path
		if result, err := execute(ctx, req); err == nil || result.Transfer != nil {
			t.Fatalf("invalid path accepted: %q", path)
		}
	}
	t.Run("outside symlink", func(t *testing.T) {
		if err := os.Symlink(outside, "linked"); err != nil {
			t.Skipf("symlinks unavailable: %v", err)
		}
		req := req
		req.Transfer.Path = "linked/outside.sql"
		if _, err := execute(ctx, req); err == nil {
			t.Fatal("the symlink escaped the workspace")
		}
		if _, err := os.Stat(filepath.Join(outside, "outside.sql")); !errors.Is(err, os.ErrNotExist) {
			t.Fatalf("an outside file was created: %v", err)
		}
	})
	req.Transfer.Path = "cancelled.sql"
	cancelled, cancel := context.WithCancel(ctx)
	cancel()
	if result, err := execute(cancelled, req); !errors.Is(err, context.Canceled) || result.Transfer != nil {
		t.Fatalf("cancelled export returned %+v (%v)", result.Transfer, err)
	}
	if _, err := os.Stat(req.Transfer.Path); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("cancelled export left a target: %v", err)
	}
}

func TestSQLFileExportRequestRejectsLossyJSONDecoding(t *testing.T) {
	const operation = "export-sql-file"
	var req request
	valid := `{"operation":"export-sql-file","sql":"SELECT '\uD83D\uDE42', '{{value}}'","transfer":{"path":"saved.sql"}}`
	if err := decodeRequest(strings.NewReader(valid), operation, &req); err != nil || req.SQL != "SELECT '🙂', '{{value}}'" {
		t.Fatalf("valid escapes did not decode exactly: %q (%v)", req.SQL, err)
	}
	for _, bad := range [][]byte{
		[]byte(strings.ReplaceAll(valid, `\uD83D\uDE42`, `\uD83D`)),
		bytes.ReplaceAll([]byte(valid), []byte(`\uD83D\uDE42`), []byte{0xff}),
		[]byte(valid + ` {"operation":"query"}`),
	} {
		if err := decodeRequest(bytes.NewReader(bad), operation, &req); err == nil {
			t.Errorf("accepted lossy or ambiguous JSON: %q", bad)
		}
	}
}
