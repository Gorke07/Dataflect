package main

import (
	"context"
	"crypto/rand"
	"database/sql"
	"fmt"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"testing"
)

var storageUsageHeaders = []string{"Schema", "Table", "Data (bytes)", "Indexes (bytes)", "Total (bytes)"}

func storageSQLiteFixture(t *testing.T) (source, *sql.DB) {
	t.Helper()
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "storage.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { db.Close() })
	return source{Engine: "sqlite", Path: path}, db
}

func TestSQLiteStorageUsageCountsRealBTreesAndCapsRows(t *testing.T) {
	config, db := storageSQLiteFixture(t)
	var enabled bool
	if err := db.QueryRow("SELECT sqlite_compileoption_used('ENABLE_DBSTAT_VTAB')").Scan(&enabled); err != nil {
		t.Fatal(err)
	}
	if !enabled {
		t.Skip("requires the sqlite_dbstat build tag")
	}
	catalogExec(t, db, `PRAGMA journal_mode=WAL;
		CREATE TABLE "Large data" (id INTEGER PRIMARY KEY, marker TEXT UNIQUE, payload BLOB);
		INSERT INTO "Large data" VALUES (1,'first',zeroblob(90000));
		CREATE INDEX large_secondary ON "Large data" (payload);
		CREATE TABLE no_rowid (part INTEGER, id INTEGER, tag TEXT, PRIMARY KEY(part,id)) WITHOUT ROWID;
		CREATE INDEX no_rowid_idx ON no_rowid (tag);
		INSERT INTO no_rowid VALUES (1,1,'a');
		CREATE VIEW inspect_view AS SELECT * FROM "Large data";
		CREATE VIRTUAL TABLE geo_index USING rtree(id,minX,maxX);`)
	for n := 0; n < 105; n++ {
		catalogExec(t, db, fmt.Sprintf("CREATE TABLE filler_%03d (id INTEGER PRIMARY KEY)", n))
	}
	dataSize := func(name string) string {
		t.Helper()
		var size string
		if err := db.QueryRow("SELECT SUM(pgsize) FROM dbstat WHERE name = ?", name).Scan(&size); err != nil {
			t.Fatal(err)
		}
		return size
	}
	want := map[string][]string{
		"Large data": {dataSize("Large data"), storageSum(t, dataSize("sqlite_autoindex_Large data_1"), dataSize("large_secondary"))},
		"no_rowid":   {dataSize("no_rowid"), dataSize("no_rowid_idx")},
	}
	got := assertExecute(t, request{Operation: "storage-usage", Source: config}).Grid
	if got == nil || !slices.Equal(got.Columns, storageUsageHeaders) || len(got.Rows) != storageUsageLimit || !got.MoreRows || got.HiddenColumns != 0 {
		t.Fatalf("invalid storage grid %+v", got)
	}
	for index, row := range got.Rows {
		if row[0].Text != "main" {
			t.Fatalf("wrong SQLite schema: %q", row[0].Text)
		}
		name := row[1].Text
		if sizes, exists := want[name]; exists {
			if index > 1 || row[2].Text != sizes[0] || row[3].Text != sizes[1] || row[4].Text != storageSum(t, sizes...) {
				t.Fatalf("wrong allocated b-tree bytes for %q: %+v", name, row)
			}
			delete(want, name)
			continue
		}
		if name != fmt.Sprintf("filler_%03d", index-2) || row[3].Text != "0" || row[4].Text != row[2].Text {
			t.Fatalf("unindexed table or stable tie order mismatch: %+v", row)
		}
	}
	if len(want) != 0 {
		t.Fatalf("missing fixture tables: %+v", want)
	}
}

func TestSQLiteStorageUsageRejectsShadowedMetadata(t *testing.T) {
	config, db := storageSQLiteFixture(t)
	var enabled bool
	if err := db.QueryRow("SELECT sqlite_compileoption_used('ENABLE_DBSTAT_VTAB')").Scan(&enabled); err != nil {
		t.Fatal(err)
	}
	req := request{Operation: "storage-usage", Source: config}
	for _, name := range []string{"DBSTAT", "pragma_table_list"} {
		catalogExec(t, db, "CREATE TABLE "+name+" (name TEXT, pgsize INTEGER)")
		result, err := execute(context.Background(), req)
		message := "does not include SQLite storage statistics"
		if enabled {
			message = "reserved for storage statistics"
		}
		if err == nil || !strings.Contains(err.Error(), message) || result.Grid != nil {
			t.Fatalf("unsafe metadata source %q: %+v (%v)", name, result, err)
		}
		catalogExec(t, db, "DROP TABLE "+name)
	}
}

func TestLivePostgresStorageUsage(t *testing.T) {
	config := catalogFixture(t, "postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD")
	db := catalogConnection(t, config)
	schema := storageFixtureName(t)
	qualified := func(name string) string { return schema + "." + name }
	catalogExec(t, db, "CREATE SCHEMA "+schema)
	t.Cleanup(func() { catalogExec(t, db, "DROP SCHEMA "+schema+" CASCADE") })
	catalogExec(t, db,
		"CREATE TABLE "+qualified("event_parent")+" (id int, value text) PARTITION BY RANGE(id)",
		"CREATE TABLE "+qualified("event_leaf")+" PARTITION OF "+qualified("event_parent")+" FOR VALUES FROM (0) TO (100)",
		"CREATE INDEX ON "+qualified("event_leaf")+" (id)",
		"INSERT INTO "+qualified("event_parent")+" VALUES (1,'leaf only')",
		"CREATE MATERIALIZED VIEW "+qualified("event_materialized")+" AS SELECT * FROM "+qualified("event_leaf"),
		"CREATE VIEW "+qualified("event_view")+" AS SELECT * FROM "+qualified("event_leaf"))

	got := storageFixtureRows(t, config, func(row []value) bool { return row[0].Text == schema })
	if len(got) != 2 || got["event_leaf"] == nil || got["event_materialized"] == nil {
		t.Fatalf("expected only physical leaf/materialized view: %+v", got)
	}
	for name, row := range got {
		var data, indexes, total string
		if err := db.QueryRow(`SELECT pg_table_size($1::regclass), pg_indexes_size($1::regclass), pg_total_relation_size($1::regclass)`,
			qualified(name)).Scan(&data, &indexes, &total); err != nil {
			t.Fatal(err)
		}
		if row[2].Text != data || row[3].Text != indexes || row[4].Text != total {
			t.Fatalf("reported sizes for %s: %+v, want %s/%s/%s", name, row, data, indexes, total)
		}
	}
}

func TestLiveMySQLStorageUsage(t *testing.T) {
	config := catalogFixture(t, "mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD")
	db := catalogConnection(t, config)
	name := storageFixtureName(t)
	var version string
	if err := db.QueryRow("SELECT VERSION()").Scan(&version); err != nil {
		t.Fatal(err)
	}
	fileEngine := "MyISAM"
	if strings.Contains(version, "MariaDB") {
		fileEngine = "Aria"
	}
	catalogExec(t, db, "CREATE TABLE "+name+"_innodb (id int PRIMARY KEY, value VARCHAR(20), INDEX (value)) ENGINE=InnoDB")
	t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+name+"_innodb") })
	catalogExec(t, db, "CREATE TABLE "+name+"_disk (id int PRIMARY KEY) ENGINE="+fileEngine)
	t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+name+"_disk") })
	catalogExec(t, db, "CREATE TABLE "+name+"_memory (id int PRIMARY KEY) ENGINE=MEMORY")
	t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+name+"_memory") })
	catalogExec(t, db, "CREATE VIEW "+name+"_view AS SELECT * FROM "+name+"_innodb")
	t.Cleanup(func() { catalogExec(t, db, "DROP VIEW "+name+"_view") })

	got := storageFixtureRows(t, config, func(row []value) bool {
		return row[0].Text == config.Database && strings.HasPrefix(row[1].Text, name)
	})
	if len(got) != 2 || got[name+"_innodb"] == nil || got[name+"_disk"] == nil {
		t.Fatalf("expected only fixture's disk-engine base tables: %+v", got)
	}
	for name, row := range got {
		var data, indexes sql.NullString
		if err := db.QueryRow(`SELECT DATA_LENGTH, INDEX_LENGTH FROM INFORMATION_SCHEMA.TABLES
			WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME = ?`, name).Scan(&data, &indexes); err != nil {
			t.Fatal(err)
		}
		for index, want := range []sql.NullString{data, indexes} {
			cell := row[2+index]
			if (want.Valid && (cell.Kind != "text" || cell.Text != want.String)) || (!want.Valid && cell.Kind != "null") {
				t.Fatalf("size mismatch for %s: %+v, want %+v", name, cell, want)
			}
		}
		if data.Valid && indexes.Valid {
			if row[4].Text != storageSum(t, data.String, indexes.String) {
				t.Fatalf("wrong size total for %s: %+v", name, row)
			}
		} else if row[4].Kind != "null" {
			t.Fatalf("reported total despite unavailable component for %s: %+v", name, row)
		}
	}
}

func storageFixtureName(t *testing.T) string {
	t.Helper()
	var entropy [5]byte
	if _, err := rand.Read(entropy[:]); err != nil {
		t.Fatal(err)
	}
	return fmt.Sprintf("cy_storage_%x", entropy)
}

func storageFixtureRows(t *testing.T, config source, keep func([]value) bool) map[string][]value {
	t.Helper()
	config.ReadOnly = true
	grid := assertExecute(t, request{Operation: "storage-usage", Source: config}).Grid
	if grid == nil || !slices.Equal(grid.Columns, storageUsageHeaders) || grid.HiddenColumns != 0 {
		t.Fatalf("unexpected storage columns: %+v", grid)
	}
	selected := make(map[string][]value)
	for _, row := range grid.Rows {
		if keep(row) {
			selected[row[1].Text] = row
		}
	}
	return selected
}

func storageSum(t *testing.T, values ...string) string {
	t.Helper()
	var sum uint64
	for _, input := range values {
		value, err := strconv.ParseUint(input, 10, 64)
		if err != nil {
			t.Fatal(err)
		}
		sum += value
	}
	return strconv.FormatUint(sum, 10)
}
