package main

import (
	"context"
	"crypto/rand"
	"fmt"
	"slices"
	"strings"
	"testing"
)

var indexHeaders = []string{"Index", "Type", "Method", "Position", "Key part", "Details"}

func TestSQLiteIndexesAndExactDefinitions(t *testing.T) {
	const explicitDDL = `CREATE INDEX "Mixed Name" ON composite (lower(note) DESC, tenant COLLATE NOCASE) WHERE note IS NOT NULL`
	db, req := newSQLiteCheckFixture(t, `CREATE TABLE composite (tenant TEXT, id INTEGER, note TEXT, PRIMARY KEY(tenant,id), UNIQUE(note)) WITHOUT ROWID;
		CREATE TABLE rowid_only (id INTEGER PRIMARY KEY);
		CREATE VIEW catalog_view AS SELECT * FROM composite;`+explicitDDL)
	catalogExec(t, db, `CREATE INDEX "" ON composite (id)`)
	req.Operation, req.Object = "indexes", object{Name: "composite", Kind: "table"}
	indexes := fixtureIndexParts(t, req)
	assertIndexPart(t, indexes["sqlite_autoindex_composite_1"][0], "Primary", "1", "tenant", "Automatic")
	assertIndexPart(t, indexes["sqlite_autoindex_composite_1"][1], "Primary", "2", "id", "Automatic")
	assertIndexPart(t, indexes["sqlite_autoindex_composite_2"][0], "Unique", "1", "note", "Automatic")
	assertIndexPart(t, indexes["Mixed Name"][0], "Index", "1", "Expression", "Descending", "Partial")
	assertIndexPart(t, indexes["Mixed Name"][1], "Index", "2", "tenant", "Collation NOCASE", "Partial")
	if len(indexes["Mixed Name"]) != 2 || len(indexes["sqlite_autoindex_composite_1"]) != 2 || len(indexes["sqlite_autoindex_composite_2"]) != 1 {
		t.Fatalf("unexpected auxiliary key parts: %+v", indexes)
	}
	noIndex := req
	noIndex.Object.Name = "rowid_only"
	if got := fixtureIndexParts(t, noIndex); len(got) != 0 {
		t.Fatalf("invented rowid index: %+v", got)
	}
	stale := req
	stale.Object = object{Name: "catalog_view", Kind: "table"}
	if result, err := execute(context.Background(), stale); err == nil || result.Grid != nil {
		t.Fatalf("accepted stale kind: %+v (%v)", result, err)
	}
	req.Operation = "index-definition"
	name := "Mixed Name"
	req.IndexName = &name
	if got := assertExecute(t, req).Definition; got != explicitDDL {
		t.Fatalf("definition mismatch: %q", got)
	}
	name = ""
	if got := assertExecute(t, req).Definition; got != `CREATE INDEX "" ON composite (id)` {
		t.Fatalf("empty quoted index name was not matched exactly: %q", got)
	}
	name = "sqlite_autoindex_composite_1"
	if got := assertExecute(t, req).Definition; got != "" {
		t.Fatalf("automatically created index should have no SQL: %q", got)
	}
	name = "mixed name"
	if answer, err := execute(context.Background(), req); err == nil || answer.Definition != "" {
		t.Fatalf("case-insensitive DDL lookup: %+v (%v)", answer, err)
	}
	catalogExec(t, db, "CREATE INDEX oversized ON composite(note) WHERE note <> '"+strings.Repeat("é", indexDefinitionLimit/2)+"'")
	name = "oversized"
	if answer, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "16 KiB") || answer.Definition != "" {
		t.Fatalf("oversized definition response: %+v (%v)", answer, err)
	}
}

func TestSQLiteIndexGridCapsRowsAndRejectsMetadataShadow(t *testing.T) {
	db, req := newSQLiteCheckFixture(t, "CREATE TABLE items (a INTEGER, b INTEGER)")
	req.Operation, req.Object = "indexes", object{Name: "items", Kind: "table"}
	for n := 0; n < indexPartLimit/2+1; n++ {
		catalogExec(t, db, fmt.Sprintf("CREATE INDEX i%03d ON items (a,b)", n))
	}
	result := assertExecute(t, req).Grid
	if len(result.Rows) != indexPartLimit || !result.MoreRows || result.Rows[indexPartLimit-1][0].Text != "i099" || result.Rows[indexPartLimit-1][3].Text != "2" {
		t.Fatal("index key part cap or ordering mismatch")
	}
	catalogExec(t, db, "CREATE TABLE PRAGMA_INDEX_XINFO (name TEXT)")
	if result, err := execute(context.Background(), req); err == nil || result.Grid != nil || !strings.Contains(err.Error(), "reserved") {
		t.Fatalf("unsafe pragma shadow: %+v (%v)", result, err)
	}
}

func TestLivePostgresIndexes(t *testing.T) {
	config := catalogFixture(t, "postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD")
	db := catalogConnection(t, config)
	schema := newIndexFixtureName(t)
	catalogExec(t, db, "CREATE SCHEMA "+schema)
	t.Cleanup(func() { catalogExec(t, db, "DROP SCHEMA "+schema+" CASCADE") })
	table := schema + ".records"
	view := schema + ".summary"
	catalogExec(t, db,
		"CREATE TABLE "+table+" (tenant INTEGER, id INTEGER, note TEXT, PRIMARY KEY (tenant,id))",
		"INSERT INTO "+table+" VALUES (1,1,'duplicate'), (1,2,'duplicate')",
		`CREATE INDEX "Mixed Name" ON `+table+` ((lower(note)) DESC NULLS LAST, id) INCLUDE (tenant) WHERE note IS NOT NULL`,
		"CREATE MATERIALIZED VIEW "+view+" AS SELECT * FROM "+table,
		"CREATE UNIQUE INDEX summary_idx ON "+view+" (tenant,id)")
	if _, err := db.Exec("CREATE UNIQUE INDEX CONCURRENTLY invalid_idx ON " + table + " (note)"); err == nil {
		t.Fatal("the duplicate fixture unexpectedly produced a valid unique index")
	}
	req := request{Source: config, Operation: "indexes", Object: object{Schema: schema, Name: "records", Kind: "table"}}
	indexes := fixtureIndexParts(t, req)
	assertIndexPart(t, indexes["records_pkey"][0], "Primary", "1", "tenant")
	assertIndexPart(t, indexes["records_pkey"][1], "Primary", "2", "id")
	assertIndexPart(t, indexes["Mixed Name"][0], "Index", "1", "lower(note)", "Expression", "Descending", "NULLs last", "Partial")
	assertIndexPart(t, indexes["Mixed Name"][2], "Index", "3", "tenant", "Included column")
	assertIndexPart(t, indexes["invalid_idx"][0], "Unique", "1", "note", "Invalid")
	req.Object = object{Schema: schema, Name: "summary", Kind: "materialized view"}
	assertIndexPart(t, fixtureIndexParts(t, req)["summary_idx"][1], "Unique", "2", "id")
	req.Object = object{Schema: schema, Name: "records", Kind: "table"}
	req.Operation = "index-definition"
	name := "Mixed Name"
	req.IndexName = &name
	if got := assertExecute(t, req).Definition; !strings.Contains(got, "INCLUDE (tenant)") || !strings.Contains(got, schema+".records") {
		t.Fatalf("incomplete PostgreSQL index definition: %q", got)
	}
	name = "summary_idx"
	if answer, err := execute(context.Background(), req); err == nil || answer.Definition != "" {
		t.Fatalf("PostgreSQL returned an unrelated index: %+v (%v)", answer, err)
	}
	name = strings.Repeat("x", 63)
	catalogExec(t, db, "CREATE INDEX "+name+" ON "+table+" (id)")
	name += "y"
	if answer, err := execute(context.Background(), req); err == nil || answer.Definition != "" {
		t.Fatalf("PostgreSQL silently truncated the requested index name: %+v (%v)", answer, err)
	}
}

func TestLiveMySQLIndexes(t *testing.T) {
	config := catalogFixture(t, "mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD")
	db := catalogConnection(t, config)
	name := newIndexFixtureName(t)
	catalogExec(t, db, "CREATE TABLE "+name+" (tenant INTEGER, id INTEGER, note VARCHAR(64), PRIMARY KEY(tenant,id), INDEX prefix_idx(note(5))) ENGINE=InnoDB")
	t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+name) })
	var version string
	if err := db.QueryRow("SELECT VERSION()").Scan(&version); err != nil {
		t.Fatal(err)
	}
	maria := strings.Contains(version, "MariaDB")
	if maria {
		catalogExec(t, db, "ALTER TABLE "+name+" ALTER INDEX prefix_idx IGNORED")
	} else {
		catalogExec(t, db, "CREATE INDEX expr_idx ON "+name+" ((lower(note))) INVISIBLE")
	}
	req := request{Source: config, Operation: "indexes", Object: object{Schema: config.Database, Name: name, Kind: "table"}}
	indexes := fixtureIndexParts(t, req)
	assertIndexPart(t, indexes["PRIMARY"][0], "Primary", "1", "tenant")
	assertIndexPart(t, indexes["PRIMARY"][1], "Primary", "2", "id")
	assertIndexPart(t, indexes["prefix_idx"][0], "Index", "1", "note", "Prefix length 5")
	if maria {
		assertIndexPart(t, indexes["prefix_idx"][0], "Index", "1", "note", "Ignored")
	} else {
		row := indexes["expr_idx"][0]
		if !strings.Contains(strings.ToLower(row[4].Text), "lower(") {
			t.Fatalf("functional key metadata is missing: %+v", row)
		}
		assertIndexPart(t, row, "Index", "1", row[4].Text, "Expression", "Invisible")
	}
	req.Operation = "index-definition"
	if answer, err := execute(context.Background(), req); err == nil || answer.Definition != "" || !strings.Contains(err.Error(), "table definition") {
		t.Fatalf("unsupported standalone MySQL DDL: %+v (%v)", answer, err)
	}
}

func newIndexFixtureName(t *testing.T) string {
	t.Helper()
	var nonce [5]byte
	if _, err := rand.Read(nonce[:]); err != nil {
		t.Fatal(err)
	}
	return fmt.Sprintf("cy_indexes_%x", nonce)
}

func fixtureIndexParts(t *testing.T, req request) map[string][][]value {
	t.Helper()
	result := assertExecute(t, req).Grid
	if result == nil || !slices.Equal(result.Columns, indexHeaders) || result.Rows == nil || result.MoreRows || result.HiddenColumns != 0 {
		t.Fatalf("invalid index report: %+v", result)
	}
	parts := make(map[string][][]value)
	for _, row := range result.Rows {
		parts[row[0].Text] = append(parts[row[0].Text], row)
	}
	return parts
}

func assertIndexPart(t *testing.T, row []value, kind, position, part string, details ...string) {
	t.Helper()
	if len(row) != len(indexHeaders) || row[1].Text != kind || row[2].Text == "" || row[3].Text != position || row[4].Text != part {
		t.Fatalf("unexpected index part: %+v", row)
	}
	for _, detail := range details {
		if !strings.Contains(row[5].Text, detail) {
			t.Fatalf("missing detail %q from %+v", detail, row)
		}
	}
}
