package main

import (
	"context"
	"database/sql"
	"encoding/json"
	"fmt"
	"path/filepath"
	"strings"
	"testing"
)

func TestSQLiteObjectRelationshipsReachesBeyondGlobalObjectLimit(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "relations.db")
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
	for index := 0; index < objectLimit+5; index++ {
		if _, err := tx.Exec(fmt.Sprintf("CREATE TABLE ignored_%04d (id INTEGER PRIMARY KEY)", index)); err != nil {
			t.Fatal(err)
		}
	}
	if _, err := tx.Exec(`CREATE TABLE upstream (hi INTEGER, lo INTEGER, PRIMARY KEY(lo,hi));
		CREATE TABLE "Z Focal%" (
			x INTEGER, y INTEGER, parent_x INTEGER, parent_y INTEGER, upper_x INTEGER, upper_y INTEGER,
			PRIMARY KEY (x,y),
			FOREIGN KEY (parent_x,parent_y) REFERENCES "z focal%" ON DELETE CASCADE,
			FOREIGN KEY (upper_x,upper_y) REFERENCES UPSTREAM ON UPDATE RESTRICT);
		CREATE TABLE downstream (one INTEGER, two INTEGER, alternate INTEGER REFERENCES ignored_0000,
			FOREIGN KEY (one,two) REFERENCES "z focal%");
		CREATE VIEW "Z view" AS SELECT x FROM "Z Focal%";`); err != nil {
		t.Fatal(err)
	}
	if err := tx.Commit(); err != nil {
		t.Fatal(err)
	}
	req := request{Source: source{Engine: "sqlite", Path: path}, Operation: "object-relationships",
		Object: object{Name: "Z Focal%", Kind: "table"}}
	snapshot := assertExecute(t, req).Snapshot
	if snapshot == nil || snapshot.Engine != "sqlite" || len(snapshot.Tables) != 3 || snapshot.Tables[0].Object != req.Object {
		t.Fatalf("unexpected scoped snapshot: %+v", snapshot)
	}
	byName := make(map[string]catalogTable)
	for _, table := range snapshot.Tables {
		byName[table.Object.Name] = table
		if table.Columns == nil || len(table.Columns) != 0 || table.Facets == nil || len(table.Facets) != 0 || table.ForeignKeys == nil {
			t.Fatalf("unexpected table metadata: %+v", table)
		}
	}
	focal := byName[req.Object.Name]
	if len(focal.ForeignKeys) != 2 || len(byName["downstream"].ForeignKeys) != 1 || len(byName["upstream"].ForeignKeys) != 0 {
		t.Fatalf("unexpected relationship counts: %+v", byName)
	}
	assertPairs := func(key catalogForeignKey, from, to []string) {
		t.Helper()
		if len(key.Columns) != len(from) {
			t.Fatalf("got columns %+v, want %v", key.Columns, from)
		}
		for index, pair := range key.Columns {
			if pair.From != from[index] || pair.To == nil || *pair.To != to[index] {
				t.Fatalf("got mapping %+v, want %s → %s", pair, from[index], to[index])
			}
		}
	}
	for _, key := range focal.ForeignKeys {
		switch key.TargetName {
		case req.Object.Name:
			assertPairs(key, []string{"parent_x", "parent_y"}, []string{"x", "y"})
			if key.OnDelete != "CASCADE" {
				t.Fatalf("got self relationship delete action %q", key.OnDelete)
			}
		case "upstream":
			assertPairs(key, []string{"upper_x", "upper_y"}, []string{"lo", "hi"})
			if key.OnUpdate != "RESTRICT" {
				t.Fatalf("got outbound update action %q", key.OnUpdate)
			}
		default:
			t.Fatalf("unexpected target %q", key.TargetName)
		}
	}
	inbound := byName["downstream"].ForeignKeys[0]
	if inbound.TargetName != req.Object.Name {
		t.Fatalf("inbound FK lost canonical focal identity: %+v", inbound)
	}
	assertPairs(inbound, []string{"one", "two"}, []string{"x", "y"})

	req.Object = object{Name: "Z view", Kind: "view"}
	view := assertExecute(t, req).Snapshot
	encoded, err := json.Marshal(view)
	if err != nil || string(encoded) != `{"engine":"sqlite","tables":[{"object":{"schema":"","name":"Z view","kind":"view"},"columns":[],"facets":{},"foreign_keys":[]}]}` {
		t.Fatalf("unexpected view wire response %s, %v", encoded, err)
	}
	for _, bad := range []object{
		{Name: "Z view", Kind: "table"},
		{Name: "z focal%", Kind: "table"},
		{Schema: "main", Name: "Z Focal%", Kind: "table"},
		{Name: "Z Focal%' OR 1=1 --", Kind: "table"},
	} {
		req.Object = bad
		if _, err := execute(context.Background(), req); err == nil {
			t.Fatalf("accepted forged/noncanonical catalog identity %+v", bad)
		}
	}
}

func TestSQLiteObjectRelationshipsFailsWithoutTruncatingComposite(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "relation-limit.db")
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
	if _, err := tx.Exec("CREATE TABLE focal (id INT PRIMARY KEY, other INT UNIQUE, UNIQUE(id,other))"); err != nil {
		t.Fatal(err)
	}
	for index := 0; index < relationshipMappingLimit-1; index++ {
		if _, err := tx.Exec(fmt.Sprintf("CREATE TABLE child%04d (id INT REFERENCES focal(id))", index)); err != nil {
			t.Fatal(err)
		}
	}
	if _, err := tx.Exec("CREATE TABLE z_child (id INT, other INT, FOREIGN KEY(id,other) REFERENCES focal(id,other))"); err != nil {
		t.Fatal(err)
	}
	if err := tx.Commit(); err != nil {
		t.Fatal(err)
	}
	req := request{Operation: "object-relationships", Source: source{Engine: "sqlite", Path: path},
		Object: object{Name: "focal", Kind: "table"}}
	response, err := execute(context.Background(), req)
	if err == nil || !strings.Contains(err.Error(), "1000 foreign-key") || response.Snapshot != nil {
		t.Fatalf("overlimit mapping returned snapshot=%t, error=%v", response.Snapshot != nil, err)
	}
}

func TestMySQLRelationshipDefinitionReadsOnlyForeignKeySourceTuples(t *testing.T) {
	tests := []struct {
		definition, name string
		ansi, escapes    bool
	}{
		{"CREATE TABLE `table` (\n  `a` int COMMENT 'CONSTRAINT `decoy` FOREIGN KEY (`x`)',\n  " +
			"CONSTRAINT `fk``one` FOREIGN KEY (`a`,`b`\n) REFERENCES `other` (`hi`,`lo`)\n)", "fk`one", false, true},
		{"CREATE TABLE \"table\" (\n  \"a\" int CHECK ((1+1) = 2),\n  " +
			"CONSTRAINT \"fk\"\"one\" FOREIGN KEY (\"a\",\"b\") REFERENCES \"outside\" (\"hi\",\"lo\")\n)", "fk\"one", true, false},
	}
	for _, test := range tests {
		keys, columns := mysqlCreateTableFields(test.definition, test.ansi, test.escapes)
		if len(keys) != 1 || keys[test.name] != 2 || len(columns) != 1 || columns[0] != "a" {
			t.Fatalf("SHOW CREATE keys = %#v", keys)
		}
	}
}
