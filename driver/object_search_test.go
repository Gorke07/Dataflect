package main

import (
	"context"
	"crypto/rand"
	"database/sql"
	"fmt"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

func TestSQLiteSearchObjectsFindsAndPagesPastLegacyLimit(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "object-search.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	tx, err := db.Begin()
	if err != nil {
		t.Fatal(err)
	}
	defer tx.Rollback()
	want := make([]string, 0, 1105)
	for i := 0; i < 1105; i++ {
		name := fmt.Sprintf("sample_%04d", i)
		if _, err := tx.Exec("CREATE TABLE " + quote("sqlite", name) + " (id INTEGER)"); err != nil {
			t.Fatal(err)
		}
		want = append(want, name)
	}
	if err := tx.Commit(); err != nil {
		t.Fatal(err)
	}
	req := request{Source: source{Engine: "sqlite", Path: path}, Operation: "objects"}
	legacy := assertExecute(t, req)
	if len(legacy.Objects) != objectLimit || !legacy.MoreObjects || legacy.Objects[objectLimit-1].Name != want[objectLimit-1] {
		t.Fatalf("unexpected legacy object listing size %d, more %t", len(legacy.Objects), legacy.MoreObjects)
	}

	req.Operation = "search-objects"
	req.ObjectSearch.Query = "SAMPLE_1104"
	found := assertExecute(t, req)
	if len(found.Objects) != 1 || found.Objects[0].Name != want[len(want)-1] || found.MoreObjects {
		t.Fatalf("could not find table beyond legacy maximum: %+v", found)
	}
	req.ObjectSearch.Query = "sample_"
	names := exhaustObjectSearch(t, req)
	if !slices.Equal(names, want) {
		t.Fatalf("paged catalog got %d names, expected %d in exact order", len(names), len(want))
	}
}

func TestSQLiteSearchObjectsUsesLiteralTermsAndExactSchema(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "object-search.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec(`CREATE TABLE "A_% literal" (id INT); CREATE TABLE "aZZ literal" (id INT);
		CREATE VIEW "Quote""té" AS SELECT 1 AS one;`); err != nil {
		t.Fatal(err)
	}
	req := request{Source: source{Engine: "sqlite", Path: path}, Operation: "search-objects"}
	for term, want := range map[string][]string{
		"a_%":         {"A_% literal"},
		"Quote\"té":   {"Quote\"té"},
		"VIEW":        {"Quote\"té"},
		"' OR 1=1 --": nil,
	} {
		req.ObjectSearch.Query = term
		if actual := exhaustObjectSearch(t, req); !slices.Equal(actual, want) {
			t.Errorf("%q got %v, expected %v", term, actual, want)
		}
	}
	empty := ""
	req.ObjectSearch = objectSearch{Schema: &empty}
	if result := assertExecute(t, req); len(result.Objects) != 3 || result.MoreObjects {
		t.Fatalf("exact SQLite empty schema mismatched: %+v", result.Objects)
	}
	main := "main"
	req.ObjectSearch.Schema = &main
	if result := assertExecute(t, req); len(result.Objects) != 0 || result.MoreObjects {
		t.Fatalf("unknown wire schema should return empty: %+v", result.Objects)
	}
	req.ObjectSearch.After = &object{Name: "previous", Schema: ""}
	if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "cursor") {
		t.Fatalf("schema mismatch did not reject cursor: %v", err)
	}
	req.ObjectSearch = objectSearch{Query: strings.Repeat("é", objectSearchQueryLimit/2+1)}
	if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "1,024 bytes") {
		t.Fatalf("unbounded UTF-8 search got %v", err)
	}
}

func TestServerSearchObjectsPagesQualifiedAndLiteralNames(t *testing.T) {
	for _, fixture := range []struct{ engine, port string }{
		{"postgres", "DATAFLECT_DB_TEST_POSTGRES_PORT"},
		{"mysql", "DATAFLECT_DB_TEST_MYSQL_PORT"},
	} {
		t.Run(fixture.engine, func(t *testing.T) {
			config := tlsFixture(t, fixture.engine, fixture.port)
			db, err := connect(config, "objects")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			prefix := "ob_" + strings.ToLower(rand.Text()) + "_"
			schema := config.Database
			if fixture.engine == "postgres" {
				schema = "scope_" + strings.ToLower(rand.Text())
				if _, err := db.Exec("CREATE SCHEMA " + quote(fixture.engine, schema)); err != nil {
					t.Fatal(err)
				}
				defer db.Exec("DROP SCHEMA " + quote(fixture.engine, schema) + " CASCADE")
			}
			var want []string
			for i := 0; i < 103; i++ {
				label := fmt.Sprintf("%s%03d", prefix, i)
				table := qualified(fixture.engine, object{Schema: schema, Name: label})
				if _, err := db.Exec("CREATE TABLE " + table + " (id INTEGER)"); err != nil {
					t.Fatal(err)
				}
				if fixture.engine == "mysql" {
					defer db.Exec("DROP TABLE " + table)
				}
				want = append(want, label)
			}
			literalName := prefix + "lit_%"
			literalView := qualified(fixture.engine, object{Schema: schema, Name: literalName})
			if _, err := db.Exec("CREATE VIEW " + literalView + " AS SELECT 1 AS one"); err != nil {
				t.Fatal(err)
			}
			if fixture.engine == "mysql" {
				defer db.Exec("DROP VIEW " + literalView)
			}
			want = append(want, literalName)
			slices.Sort(want)

			req := request{Operation: "search-objects", Source: config, ObjectSearch: objectSearch{Query: strings.ToUpper(schema) + "." + prefix, Schema: &schema}}
			if found := exhaustObjectSearch(t, req); !slices.Equal(found, want) {
				t.Fatalf("qualified cursor search got %d objects, wanted %d", len(found), len(want))
			}
			req.ObjectSearch.Query = "_%"
			if found := assertExecute(t, req); len(found.Objects) != 1 || found.Objects[0].Name != literalName || found.Objects[0].Kind != "view" {
				t.Fatalf("wildcard symbols were not literal: %+v", found.Objects)
			}
			mismatch := strings.ToUpper(schema)
			req.ObjectSearch.Schema = &mismatch
			if found := assertExecute(t, req); len(found.Objects) != 0 {
				t.Fatalf("exact schema scope used case folding: %+v", found.Objects)
			}
			if fixture.engine == "postgres" {
				duplicate := qualified(fixture.engine, object{Schema: "public", Name: want[0]})
				if _, err := db.Exec("CREATE TABLE " + duplicate + " (id INTEGER)"); err != nil {
					t.Fatal(err)
				}
				defer db.Exec("DROP TABLE " + duplicate)
				req.ObjectSearch = objectSearch{Query: prefix}
				first := assertExecute(t, req)
				if !first.MoreObjects || len(first.Objects) != objectSearchPageSize ||
					first.Objects[0].Schema != "public" || first.Objects[1].Schema != schema ||
					first.Objects[0].Name != first.Objects[1].Name {
					t.Fatalf("cursor order did not distinguish identical names in different schemas")
				}
				if found := exhaustObjectSearch(t, req); !slices.Equal(found, append([]string{want[0]}, want...)) {
					t.Fatalf("excluded or duplicated objects crossing cursor boundaries: %v", found)
				}
			}
		})
	}
}

func exhaustObjectSearch(t *testing.T, req request) []string {
	t.Helper()
	var names []string
	for attempts := 0; attempts < 20; attempts++ {
		reply := assertExecute(t, req)
		for _, item := range reply.Objects {
			names = append(names, item.Name)
		}
		if !reply.MoreObjects {
			return names
		}
		if len(reply.Objects) != objectSearchPageSize {
			t.Fatalf("nonterminal page supplied %d results", len(reply.Objects))
		}
		cursor := reply.Objects[len(reply.Objects)-1]
		req.ObjectSearch.After = &cursor
	}
	t.Fatal("catalog did not terminate")
	return nil
}
