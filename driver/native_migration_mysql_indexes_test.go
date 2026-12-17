package main

import (
	"context"
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"os"
	"slices"
	"strings"
	"testing"
)

func TestMySQLMigrationIndexProofRequiresExactInventory(t *testing.T) {
	table := &catalogTable{
		Object:  object{Name: "t", Kind: "table"},
		Columns: []catalogColumn{{Name: "id"}, {Name: "second"}},
		Facets:  map[string]string{},
	}
	ddl := "CREATE TABLE `t` (`id` int, `second` int) ENGINE=InnoDB"
	empty, err := mysqlMigrationIndexProof(table, ddl, "8.4.13", false, true)
	if err != nil || empty == nil || len(empty.Definitions) != 0 || len(empty.Indexes) != 0 {
		t.Fatalf("empty index proof must be explicit: %+v (%v)", empty, err)
	}
	encoded, err := json.Marshal(empty)
	if err != nil || !strings.Contains(string(encoded), `"definitions":{}`) || !strings.Contains(string(encoded), `"indexes":[]`) {
		t.Fatalf("empty MySQL proof must preserve required fields: %s (%v)", encoded, err)
	}
	clause := "KEY `Lookup` (`second`,`id`)"
	indexDDL := strings.Replace(ddl, "int) ENGINE=", "int, "+clause+") ENGINE=", 1)
	for _, facets := range []map[string]string{
		{},
		{`index ["lookup",1]`: "case drift", `index ["Lookup",2]`: "ordinal proof"},
		{`index ["Lookup",2]`: "missing first ordinal"},
		{`index ["Lookup",1]`: "index proof", `index ["Lookup",3]`: "non-contiguous ordinal"},
		{`index ["Lookup",1]`: "index proof", `index ["Lookup", 1]`: "duplicate ordinal"},
	} {
		table.Facets = facets
		proof, err := mysqlMigrationIndexProof(table, indexDDL, "8.4.13", false, true)
		if err != nil || proof != nil {
			t.Errorf("inexact inventory %#v admitted: %+v (%v)", facets, proof, err)
		}
	}
	table.Facets = map[string]string{`index ["Lookup",1]`: "first", `index ["Lookup",2]`: "second"}
	proof, err := mysqlMigrationIndexProof(table, indexDDL, "8.4.13", false, true)
	digest := sha256.Sum256([]byte(clause))
	if err != nil || proof == nil || proof.Structure != empty.Structure ||
		proof.Definitions["Lookup"] != hex.EncodeToString(digest[:]) ||
		len(proof.Indexes) != 1 || !slices.Equal(proof.Indexes[0].Columns, []string{"second", "id"}) {
		t.Fatalf("exact secondary index proof failed: %+v (%v)", proof, err)
	}
	if ambiguous, err := mysqlMigrationIndexProof(table, strings.ReplaceAll(indexDDL, "Lookup", "İndex"), "8.4.13", false, true); err != nil || ambiguous != nil {
		t.Fatalf("unsafe Unicode index collision proof admitted: %+v (%v)", ambiguous, err)
	}
}

func TestLiveNativeMigrationMySQLIndexes(t *testing.T) {
	config := catalogFixture(t, "mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD")
	env := "DATAFLECT_DB_TEST_MYSQL_RELATIONSHIP_READER_"
	if os.Getenv(env+"USER") == "" {
		t.Skip("requires the restricted catalog reader fixture")
	}
	reader := config
	reader.User, reader.Password, reader.ReadOnly = os.Getenv(env+"USER"), os.Getenv(env+"PASSWORD"), true
	db := catalogConnection(t, config)
	schema := config.Database
	namespace := quote("mysql", schema)
	item := object{Schema: schema, Name: "native_indexes_" + strings.ToLower(rand.Text()), Kind: "table"}
	relation := qualified("mysql", item)
	grantee := quote("mysql", reader.User) + "@'%'"
	catalogExec(t, db, "CREATE TABLE "+relation+
		" (id bigint PRIMARY KEY, label varchar(100), other int, location point NOT NULL) ENGINE=InnoDB")
	t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+relation) })
	catalogExec(t, db, "GRANT SELECT ON "+namespace+".* TO "+grantee, "GRANT TRIGGER ON "+relation+" TO "+grantee)
	t.Cleanup(func() {
		catalogExec(t, db, "REVOKE SELECT ON "+namespace+".* FROM "+grantee, "REVOKE TRIGGER ON "+relation+" FROM "+grantee)
	})

	snapshot := func() *catalogTable {
		t.Helper()
		result, err := execute(context.Background(), request{Operation: "native-schema-snapshot", Source: reader, SchemaName: &schema})
		if err != nil || result.Snapshot == nil {
			t.Fatalf("restricted native snapshot failed: %v", err)
		}
		for i := range result.Snapshot.Tables {
			if result.Snapshot.Tables[i].Object == item {
				return &result.Snapshot.Tables[i]
			}
		}
		t.Fatal("restricted reader did not see scoped table")
		return nil
	}
	empty := snapshot()
	if empty.MigrationIndexes == nil || empty.MigrationIndexes.Indexes == nil || empty.MigrationIndexes.Definitions == nil ||
		len(empty.MigrationIndexes.Indexes) != 0 || len(empty.MigrationIndexes.Definitions) != 0 {
		t.Fatalf("primary-only table must produce explicit empty secondary index proof: %+v", empty)
	}
	quotedName := "Quoted\x60 Lookup"
	catalogExec(t, db,
		"CREATE INDEX "+quote("mysql", quotedName)+" ON "+relation+" (other, id)",
		"CREATE INDEX simple ON "+relation+" (label)",
		"CREATE UNIQUE INDEX unique_key ON "+relation+" (label)",
		"CREATE INDEX prefix_key ON "+relation+" (label(8))",
		"CREATE INDEX descending_key ON "+relation+" (id DESC)",
		"CREATE INDEX commented_key ON "+relation+" (id) COMMENT 'opaque metadata'",
		"CREATE FULLTEXT INDEX fulltext_key ON "+relation+" (label)",
		"CREATE SPATIAL INDEX spatial_key ON "+relation+" (location)")
	proof := snapshot().MigrationIndexes
	if proof == nil || proof.Structure != empty.MigrationIndexes.Structure || len(proof.Definitions) != 8 ||
		len(proof.Indexes) != 2 || proof.Indexes[0].Name != quotedName ||
		!slices.Equal(proof.Indexes[0].Columns, []string{"other", "id"}) ||
		proof.Indexes[1].Name != "simple" || !slices.Equal(proof.Indexes[1].Columns, []string{"label"}) {
		t.Fatalf("secondary index proof did not preserve structure or enforce exact eligibility: %+v", proof)
	}
	for _, name := range []string{"unique_key", "prefix_key", "descending_key", "commented_key", "fulltext_key", "spatial_key"} {
		if len(proof.Definitions[name]) != 64 {
			t.Errorf("unsupported secondary %q left no digest", name)
		}
	}
	catalogExec(t, db, "DROP INDEX commented_key ON "+relation,
		"CREATE INDEX commented_key ON "+relation+" (id) COMMENT 'changed opaque metadata'")
	changed := snapshot().MigrationIndexes
	if changed == nil || changed.Structure != proof.Structure || changed.Definitions["commented_key"] == proof.Definitions["commented_key"] ||
		changed.Definitions["simple"] != proof.Definitions["simple"] {
		t.Fatalf("raw SHOW CREATE secondary digests missed a comment-only difference: %+v", changed)
	}
	catalogExec(t, db, "CREATE INDEX "+quote("mysql", "Çağrı")+" ON "+relation+" (id)")
	if invalid := snapshot(); invalid.MigrationIndexes != nil || invalid.MigrationAppend == nil {
		t.Fatalf("unsafe identifier must remove only the optional index verification: %+v", invalid)
	}
}
