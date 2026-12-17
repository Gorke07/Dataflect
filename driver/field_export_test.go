package main

import (
	"bytes"
	"context"
	"crypto/rand"
	"database/sql"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestSQLiteFieldExportPersistsCompleteTextAndRawBinary(t *testing.T) {
	db, req := sqliteFieldExport(t, "UTF-8")
	defer db.Close()
	long := strings.Repeat("İstanbul\r\n", 500) + "\x00tail"
	binary := bytes.Repeat([]byte{0, 0xff, 'a'}, 50)
	_, err := db.Exec(`INSERT INTO items VALUES ('Exact', ?, ?, CAST(X'ff' AS TEXT), NULL, '')`, long, binary)
	if err != nil {
		t.Fatal(err)
	}
	req.Field, req.FieldKind, req.Transfer.Path = "body", "text", "body.txt"
	assertFieldExport(t, req, []byte(long))
	req.Field, req.FieldKind, req.Transfer.Path = "payload", "blob", "raw.bin"
	assertFieldExport(t, req, binary)
	req.Field, req.FieldKind, req.Transfer.Path = "empty", "text", "empty.txt"
	assertFieldExport(t, req, nil)

	for _, input := range []struct {
		field, kind, path, message string
	}{
		{"invalid", "text", "lossy.txt", "losslessly"},
		{"missing", "text", "null.txt", "NULL"},
		{"body", "blob", "wrong.bin", "changed kind"},
		{"payload", "text", "wrong.txt", "changed kind"},
		{"body", "text", "wrong-ext.bin", ".txt"},
		{"payload", "blob", "wrong-ext.txt", ".bin"},
		{"not_found", "text", "missing.txt", "no longer exists"},
		{"body", "text", ".hidden/out.txt", "hidden"},
	} {
		req.Field, req.FieldKind, req.Transfer.Path = input.field, input.kind, input.path
		if result, err := execute(context.Background(), req); err == nil || result.FieldExport != nil || !strings.Contains(err.Error(), input.message) {
			t.Errorf("%+v => result %+v and error %v", input, result.FieldExport, err)
		}
		expectNoFieldFile(t, input.path)
	}
	req.Field, req.FieldKind, req.Transfer.Path = "payload", "blob", "raw.bin"
	if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "already exists") {
		t.Fatalf("existing destination accepted: %v", err)
	}
	if existing, err := os.ReadFile(req.Transfer.Path); err != nil || !bytes.Equal(existing, binary) {
		t.Fatalf("rejected replacement changed original bytes: %v", err)
	}
	req.Transfer.Path = "stale.bin"
	req.Row["id"] = value{Kind: "text", Text: "exact"}
	if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "exactly one row") {
		t.Fatalf("collation-equivalent key accepted: %v", err)
	}
	expectNoFieldFile(t, req.Transfer.Path)
}

func TestSQLiteFieldExportWritesUTF16AsCompleteUTF8(t *testing.T) {
	for _, encoding := range []string{"UTF-16le", "UTF-16be"} {
		t.Run(encoding, func(t *testing.T) {
			db, req := sqliteFieldExport(t, encoding)
			defer db.Close()
			long := strings.Repeat("şehir 🌜", 1000) + "\x00"
			if _, err := db.Exec("INSERT INTO items(id,body) VALUES ('Exact', ?)", long); err != nil {
				t.Fatal(err)
			}
			req.Field, req.FieldKind, req.Transfer.Path = "body", "text", "unicode.txt"
			assertFieldExport(t, req, []byte(long))
		})
	}
}

func TestSQLiteFieldExportRejectsSizesAndEscapedDestinations(t *testing.T) {
	db, req := sqliteFieldExport(t, "UTF-8")
	defer db.Close()
	if _, err := db.Exec("INSERT INTO items (id, payload) VALUES ('Exact', zeroblob(?))", fieldExportLimit+1); err != nil {
		t.Fatal(err)
	}
	req.Field, req.FieldKind, req.Transfer.Path = "payload", "blob", "overflow.bin"
	if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "32 MiB") {
		t.Fatalf("oversize blob accepted: %v", err)
	}
	expectNoFieldFile(t, req.Transfer.Path)

	t.Run("workspace escape through symlink", func(t *testing.T) {
		outside := t.TempDir()
		if err := os.Symlink(outside, "external"); err != nil {
			t.Skipf("cannot create a symlink on this host: %v", err)
		}
		req.Transfer.Path = "external/out.bin"
		if _, err := execute(context.Background(), req); err == nil {
			t.Fatal("export accepted a workspace escape")
		}
		if files, err := os.ReadDir(outside); err != nil || len(files) != 0 {
			t.Fatalf("export touched the external directory: %v, %v", files, err)
		}
	})
}

func TestServerFieldExportUsesNativeTextAndBinary(t *testing.T) {
	for _, fixture := range []struct{ engine, port string }{
		{"postgres", "DATAFLECT_DB_TEST_POSTGRES_PORT"},
		{"mysql", "DATAFLECT_DB_TEST_MYSQL_PORT"},
	} {
		t.Run(fixture.engine, func(t *testing.T) {
			config := tlsFixture(t, fixture.engine, fixture.port)
			t.Chdir(t.TempDir())
			db, err := connect(config, "objects")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			suffix := strings.ToLower(rand.Text())
			item := object{Name: "field_export_" + suffix, Schema: config.Database, Kind: "table"}
			binaryType, binaryValue := "BLOB", "UNHEX(REPEAT('00ffab',50))"
			textType, textValue := "TEXT CHARACTER SET latin1", "REPEAT(CONVERT(X'E9' USING latin1),5000)"
			expected := strings.Repeat("é", 5000)
			if fixture.engine == "postgres" {
				item.Schema = "public"
				domain := "public." + quote("postgres", "field_export_binary_"+suffix)
				if _, err := db.Exec("CREATE DOMAIN " + domain + " AS bytea"); err != nil {
					t.Fatal(err)
				}
				defer db.Exec("DROP DOMAIN " + domain)
				binaryType, binaryValue = domain, "decode(repeat('00ffab',50),'hex')"
				textType, textValue = "TEXT", "repeat('İstanbul🌜',500)"
				expected = strings.Repeat("İstanbul🌜", 500)
			}
			table := qualified(config.Engine, item)
			if _, err := db.Exec(fmt.Sprintf("CREATE TABLE %s (id INT PRIMARY KEY, body %s, payload %s)", table, textType, binaryType)); err != nil {
				t.Fatal(err)
			}
			defer db.Exec("DROP TABLE " + table)
			if _, err := db.Exec("INSERT INTO " + table + " VALUES (1," + textValue + "," + binaryValue + ")"); err != nil {
				t.Fatal(err)
			}
			req := request{Source: config, Object: item, Operation: "export-field", Row: map[string]value{"id": {Kind: "text", Text: "1"}}}
			req.Field, req.FieldKind, req.Transfer.Path = "body", "text", "body.txt"
			assertFieldExport(t, req, []byte(expected))
			req.Field, req.FieldKind, req.Transfer.Path = "payload", "blob", "payload.bin"
			assertFieldExport(t, req, bytes.Repeat([]byte{0, 255, 171}, 50))
		})
	}
}

func sqliteFieldExport(t *testing.T, encoding string) (*sql.DB, request) {
	t.Helper()
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "export.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := db.Exec("PRAGMA encoding='" + encoding + "'; CREATE TABLE items (id TEXT PRIMARY KEY COLLATE NOCASE, body TEXT, payload TEXT, invalid TEXT, missing TEXT, empty TEXT)"); err != nil {
		db.Close()
		t.Fatal(err)
	}
	return db, request{
		Source: source{Engine: "sqlite", Path: path, ReadOnly: true}, Object: object{Name: "items", Kind: "table"},
		Operation: "export-field", Row: map[string]value{"id": {Kind: "text", Text: "Exact"}},
	}
}

func assertFieldExport(t *testing.T, req request, want []byte) {
	t.Helper()
	exported := assertExecute(t, req).FieldExport
	data, err := os.ReadFile(req.Transfer.Path)
	if err != nil || exported == nil || exported.Bytes != int64(len(want)) || !bytes.Equal(data, want) {
		t.Fatalf("export %q: byte count %+v, actual %d, wanted %d, error %v", req.Field, exported, len(data), len(want), err)
	}
}

func expectNoFieldFile(t *testing.T, destination string) {
	t.Helper()
	if _, err := os.Stat(destination); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("failed export left a destination: %v", err)
	}
	if files, err := filepath.Glob(".dataflect-export-*"); err != nil || len(files) != 0 {
		t.Fatalf("failed export left pending files: %v, %v", files, err)
	}
}
