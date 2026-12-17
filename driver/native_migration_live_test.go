package main

import (
	"context"
	"crypto/rand"
	"os"
	"slices"
	"strconv"
	"strings"
	"testing"
)

func TestLiveNativeMigrationAppendPostgres(t *testing.T) {
	testLiveNativeMigrationAppend(t, catalogFixture(t, "postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD"))
}

func TestLiveNativeMigrationAppendMySQL(t *testing.T) {
	testLiveNativeMigrationAppend(t, catalogFixture(t, "mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD"))
}

func TestLiveNativeMigrationPostgresIndexes(t *testing.T) {
	config := catalogFixture(t, "postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD")
	env := "DATAFLECT_DB_TEST_POSTGRES_RELATIONSHIP_READER_"
	if os.Getenv(env+"USER") == "" {
		t.Skip("requires the restricted catalog reader fixture")
	}
	reader := config
	reader.User, reader.Password, reader.ReadOnly = os.Getenv(env+"USER"), os.Getenv(env+"PASSWORD"), true
	db := catalogConnection(t, config)
	schema := "native_indexes_" + strings.ToLower(rand.Text())
	namespace := quote("postgres", schema)
	relation := namespace + ".items"
	grantee := quote("postgres", reader.User)
	catalogExec(t, db, "CREATE SCHEMA "+namespace)
	t.Cleanup(func() { catalogExec(t, db, "DROP SCHEMA "+namespace+" CASCADE") })
	catalogExec(t, db,
		"GRANT USAGE ON SCHEMA "+namespace+" TO "+grantee,
		"CREATE TABLE "+relation+` (id bigint PRIMARY KEY, label text COLLATE "C", varying varchar(16), other int)`,
		"CREATE SEQUENCE "+namespace+`."Collision Sequence"`,
		"GRANT SELECT ON "+relation+" TO "+grantee)
	snapshot := func() *catalogSnapshot {
		t.Helper()
		result, err := execute(context.Background(), request{Operation: "native-schema-snapshot", Source: reader, SchemaName: &schema})
		if err != nil || result.Snapshot == nil || len(result.Snapshot.Tables) != 1 {
			t.Fatalf("restricted index snapshot failed: %v", err)
		}
		return result.Snapshot
	}
	previous := snapshot()
	first := previous.Tables[0].MigrationIndexes
	if first == nil || first.Indexes == nil || len(first.Indexes) != 0 {
		t.Fatalf("no explicit empty index proof for standalone table: %+v", first)
	}
	for _, definition := range []string{
		`"Quoted Index" ON ` + relation + " (other, id)",
		"simple ON " + relation + " (label)",
		"descending ON " + relation + " (id DESC)",
		"nulls_first ON " + relation + " (label NULLS FIRST)",
		"expression ON " + relation + " (lower(label))",
		"partial ON " + relation + " (id) WHERE other IS NOT NULL",
		"including ON " + relation + " (id) INCLUDE (other)",
		"duplicate_key ON " + relation + " (id, id)",
		"nondefault_opclass ON " + relation + " (label text_pattern_ops)",
		"binary_compatible_opclass ON " + relation + " (varying)",
		`different_collation ON ` + relation + ` (label COLLATE "POSIX")`,
		"other_method ON " + relation + " USING hash (id)",
		"custom_options ON " + relation + " (id) WITH (fillfactor=85)",
		"commented ON " + relation + " (id)",
		"clustered ON " + relation + " (id)",
	} {
		catalogExec(t, db, "CREATE INDEX "+definition)
	}
	catalogExec(t, db, "CREATE UNIQUE INDEX unique_index ON "+relation+" (label)",
		"COMMENT ON INDEX "+namespace+".commented IS 'retained metadata'",
		"ALTER TABLE "+relation+" CLUSTER ON clustered")
	current := snapshot()
	proof := current.Tables[0].MigrationIndexes
	if proof == nil || proof.Structure != first.Structure || len(proof.Indexes) != 2 ||
		proof.Indexes[0].Name != "Quoted Index" || !slices.Equal(proof.Indexes[0].Columns, []string{"other", "id"}) ||
		proof.Indexes[1].Name != "simple" || !slices.Equal(proof.Indexes[1].Columns, []string{"label"}) {
		t.Fatalf("index eligibility or stable non-index structure failed: %+v", proof)
	}
	if current.MigrationRelationNames == nil || !slices.IsSorted(*current.MigrationRelationNames) {
		t.Fatal("complete scope did not provide exact sorted PG namespace collision inventory")
	}
	for _, name := range []string{"Collision Sequence", "Quoted Index", "items", "items_pkey", "nondefault_opclass"} {
		if !slices.Contains(*current.MigrationRelationNames, name) {
			t.Errorf("collision inventory omitted relation name %q", name)
		}
	}
	catalogExec(t, db, "COMMENT ON INDEX "+namespace+".commented IS 'different comment, same definition'")
	commentChanged := snapshot()
	currentFacets, changedFacets := current.Tables[0].Facets, commentChanged.Tables[0].Facets
	if currentFacets["index commented"] == "" || changedFacets["index commented"] == "" ||
		currentFacets["index commented"] == changedFacets["index commented"] || currentFacets["index simple"] != changedFacets["index simple"] {
		t.Fatal("an index comment-only change must alter exactly the corresponding native index facet")
	}
	if changedProof := commentChanged.Tables[0].MigrationIndexes; changedProof == nil ||
		changedProof.Structure != proof.Structure || len(changedProof.Indexes) != len(proof.Indexes) {
		t.Fatal("an index comment change must preserve the non-index structure and keep the commented index out of the proof")
	}
	catalogExec(t, db, "CREATE TABLE "+namespace+".not_visible (id integer)")
	incomplete := snapshot()
	if incomplete.ScopeComplete == nil || *incomplete.ScopeComplete ||
		incomplete.MigrationRelationNames != nil || incomplete.Tables[0].MigrationIndexes != nil {
		t.Fatal("incomplete namespace advertised a reliable collision or per-table index proof")
	}
}

func testLiveNativeMigrationAppend(t *testing.T, config source) {
	t.Helper()
	engine := config.Engine
	env := "DATAFLECT_DB_TEST_" + strings.ToUpper(engine) + "_RELATIONSHIP_READER_"
	if os.Getenv(env+"USER") == "" {
		t.Skip("requires the restricted catalog reader fixture")
	}
	reader := config
	reader.User, reader.Password, reader.ReadOnly = os.Getenv(env+"USER"), os.Getenv(env+"PASSWORD"), true
	db := catalogConnection(t, config)
	schema, name := config.Database, "native_append_"+strings.ToLower(rand.Text())
	grantee := quote(engine, reader.User)
	typeID, options := "pg_integer", ""
	if engine == "postgres" {
		schema = name
		quotedSchema := quote(engine, schema)
		catalogExec(t, db, "CREATE SCHEMA "+quotedSchema, "GRANT USAGE ON SCHEMA "+quotedSchema+" TO "+grantee)
		t.Cleanup(func() { catalogExec(t, db, "DROP SCHEMA "+quotedSchema) })
	} else {
		grantee += "@'%'"
		typeID, options = "mysql_integer", " ENGINE=InnoDB"
	}
	item := object{Schema: schema, Name: name, Kind: "table"}
	tableSQL := qualified(engine, item)
	catalogExec(t, db, "CREATE TABLE "+tableSQL+" (id integer PRIMARY KEY)"+options)
	t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+tableSQL) })
	privileges := "SELECT"
	if engine == "mysql" {
		// TRIGGER privilege lets the reader verify a table has no triggers.
		privileges += ", TRIGGER"
	}
	catalogExec(t, db, "GRANT "+privileges+" ON "+tableSQL+" TO "+grantee)
	t.Cleanup(func() { catalogExec(t, db, "REVOKE "+privileges+" ON "+tableSQL+" FROM "+grantee) })
	snapshot := func() *migrationAppendProof {
		t.Helper()
		result, err := execute(context.Background(), request{Operation: "native-schema-snapshot", Source: reader, SchemaName: &schema})
		if err != nil || result.Snapshot == nil {
			t.Fatalf("restricted native snapshot failed: %v", err)
		}
		for _, table := range result.Snapshot.Tables {
			if table.Object == item && table.MigrationAppend != nil {
				return table.MigrationAppend
			}
		}
		t.Fatal("restricted reader did not receive the expected append proof")
		return nil
	}
	before := snapshot()
	if len(before.Columns) != 1 || before.Columns[0].Name != "id" {
		t.Fatalf("unexpected initial column proof: %+v", before)
	}
	odd := "tag \" and ` mark"
	catalogExec(t, db, "ALTER TABLE "+tableSQL+" ADD COLUMN "+quote(engine, odd)+" integer NULL")
	appended := snapshot()
	if before.Structure != appended.Structure || len(appended.Columns) != 2 || before.Columns[0] != appended.Columns[0] ||
		appended.Columns[1].Name != odd || appended.Columns[1].AddType != typeID {
		t.Fatalf("supported nullable append did not preserve the table and column prefix: %+v → %+v", before, appended)
	}
	catalogExec(t, db, "ALTER TABLE "+tableSQL+" ADD COLUMN with_default integer DEFAULT 7")
	withDefault := snapshot()
	if len(withDefault.Columns) != 3 || withDefault.Columns[2].Name != "with_default" || withDefault.Columns[2].AddType != "" {
		t.Fatalf("column with a default advertised as a supported append: %+v", withDefault)
	}

	type declarationCase struct{ declaration, addType string }
	var typed []declarationCase
	var version int
	if engine == "postgres" {
		typed = []declarationCase{
			{"numeric(12,4)", "pg_numeric"},
			{"numeric(1000,1000)", "pg_numeric"},
			{"numeric", ""},
			{"timestamp without time zone", "pg_timestamp"},
			{"timestamp(0) without time zone", "pg_timestamp"},
			{"timestamp(6) with time zone", "pg_timestamptz"},
			{"timestamp with time zone", "pg_timestamptz"},
			{"timestamp[]", ""},
			{"numeric(12,4) DEFAULT 0", ""},
		}
		if err := db.QueryRow("SELECT current_setting('server_version_num')::integer").Scan(&version); err != nil {
			t.Fatal(err)
		}
		if version >= 150000 {
			typed = append(typed, declarationCase{"numeric(3,-1)", ""}, declarationCase{"numeric(3,4)", ""})
		}
	} else {
		typed = []declarationCase{
			{"decimal(12,4) DEFAULT NULL", "mysql_decimal"},
			{"decimal(65,30) DEFAULT NULL", "mysql_decimal"},
			{"datetime DEFAULT NULL", "mysql_datetime"},
			{"datetime(6) DEFAULT NULL", "mysql_datetime"},
			{"timestamp NULL DEFAULT NULL", "mysql_timestamp"},
			{"timestamp(3) NULL DEFAULT NULL", "mysql_timestamp"},
			{"timestamp(3) NULL DEFAULT NULL ON UPDATE CURRENT_TIMESTAMP(3)", ""},
			{"decimal(12,4) DEFAULT 0", ""},
			{"decimal(12,4) DEFAULT NULL COMMENT 'added metadata'", ""},
		}
	}
	ctx := context.Background()
	conn, err := db.Conn(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	if engine == "mysql" {
		// Replay the same explicit definition with legacy TIMESTAMP defaults
		// active. The existing row and a new omitted timestamp must stay NULL.
		if _, err := conn.ExecContext(ctx, "SET SESSION explicit_defaults_for_timestamp=OFF"); err != nil {
			t.Fatal(err)
		}
		defer conn.ExecContext(ctx, "SET SESSION explicit_defaults_for_timestamp=DEFAULT")
		if _, err := conn.ExecContext(ctx, "INSERT INTO "+tableSQL+" (id) VALUES (1)"); err != nil {
			t.Fatal(err)
		}
	}
	for i, fixture := range typed {
		if _, err := conn.ExecContext(ctx, "ALTER TABLE "+tableSQL+" ADD COLUMN "+quote(engine, "typed_"+strconv.Itoa(i))+" "+fixture.declaration); err != nil {
			t.Fatalf("%s: %v", fixture.declaration, err)
		}
	}
	if engine == "mysql" {
		if _, err := conn.ExecContext(ctx, "INSERT INTO "+tableSQL+" (id) VALUES (2)"); err != nil {
			t.Fatal(err)
		}
		var nulls int
		if err := conn.QueryRowContext(ctx, "SELECT COUNT(*) FROM "+tableSQL+" WHERE typed_4 IS NULL AND typed_5 IS NULL").Scan(&nulls); err != nil || nulls != 2 {
			t.Fatalf("Explicit nullable timestamp must preserve both existing and inserted rows as NULL: %d (%v)", nulls, err)
		}
	}
	typedProof := snapshot()
	if len(typedProof.Columns) != len(withDefault.Columns)+len(typed) || typedProof.Structure != withDefault.Structure ||
		!slices.Equal(typedProof.Columns[:len(withDefault.Columns)], withDefault.Columns) {
		t.Fatalf("typed declarations did not preserve the existing prefix: %+v", typedProof)
	}
	for i, fixture := range typed {
		if column := typedProof.Columns[len(withDefault.Columns)+i]; column.AddType != fixture.addType {
			t.Errorf("%s proof=%q, want %q", fixture.declaration, column.AddType, fixture.addType)
		}
	}

	type defaultCase struct{ name, declaration, value, addType string }
	defaults := []defaultCase{
		{"stride", "smallint NOT NULL DEFAULT -32768", "-32768", "smallint"},
		{"units", "integer NOT NULL DEFAULT 0", "0", "integer"},
		{"negative", "integer NOT NULL DEFAULT -2147483648", "-2147483648", "integer"},
		{"credit", "bigint NOT NULL DEFAULT 9223372036854775807", "9223372036854775807", "bigint"},
		{"debit", "bigint NOT NULL DEFAULT -9223372036854775808", "-9223372036854775808", "bigint"},
	}
	if engine == "mysql" {
		defaults = append(defaults,
			defaultCase{"tiny", "tinyint NOT NULL DEFAULT -128", "-128", "tinyint"},
			defaultCase{"medium", "mediumint NOT NULL DEFAULT 8388607", "8388607", "mediumint"})
	} else if _, err := conn.ExecContext(ctx, "INSERT INTO "+tableSQL+" (id) VALUES (1)"); err != nil {
		t.Fatal(err)
	}
	for _, fixture := range defaults {
		if _, err := conn.ExecContext(ctx, "ALTER TABLE "+tableSQL+" ADD COLUMN "+quote(engine, fixture.name)+" "+fixture.declaration); err != nil {
			t.Fatalf("%s: %v", fixture.declaration, err)
		}
	}
	proved := snapshot()
	if proved.Structure != typedProof.Structure || !slices.Equal(proved.Columns[:len(typedProof.Columns)], typedProof.Columns) {
		t.Fatalf("signed default append changed the existing structural proof: %+v", proved)
	}
	if _, err := conn.ExecContext(ctx, "INSERT INTO "+tableSQL+" (id) VALUES (3)"); err != nil {
		t.Fatal(err)
	}
	tagPrefix := "pg_"
	if engine == "mysql" {
		tagPrefix = "mysql_"
	}
	for i, fixture := range defaults {
		column := proved.Columns[len(typedProof.Columns)+i]
		constraint := ""
		if version >= 180000 {
			constraint = name + "_" + fixture.name + "_not_null"
		}
		if column.AddType != tagPrefix+fixture.addType || column.AddDefault != fixture.value || column.AddDefaultConstraint != constraint {
			t.Errorf("%s proof=%+v", fixture.declaration, column)
		}
		for _, id := range []string{"1", "3"} {
			var stored string
			if err := conn.QueryRowContext(ctx, "SELECT "+quote(engine, fixture.name)+" FROM "+tableSQL+" WHERE id="+id).Scan(&stored); err != nil || stored != fixture.value {
				t.Errorf("%s row %s stored=%q, want %q (%v)", fixture.declaration, id, stored, fixture.value, err)
			}
		}
	}

	unsupported := []string{"integer NOT NULL DEFAULT (2 + 5)", "decimal(12,4) NOT NULL DEFAULT 7"}
	if engine == "postgres" {
		if version >= 180000 {
			unsupported = append(unsupported, "integer DEFAULT 7 CONSTRAINT custom_null_name NOT NULL")
		}
	} else {
		unsupported = append(unsupported, "integer unsigned NOT NULL DEFAULT 7", "integer NOT NULL DEFAULT 7 COMMENT 'extra metadata'")
	}
	for i, declaration := range unsupported {
		if _, err := conn.ExecContext(ctx, "ALTER TABLE "+tableSQL+" ADD COLUMN "+quote(engine, "manual_"+strconv.Itoa(i))+" "+declaration); err != nil {
			t.Fatalf("%s: %v", declaration, err)
		}
	}
	negative := snapshot()
	for i, declaration := range unsupported {
		if proof := negative.Columns[len(proved.Columns)+i]; proof.AddType != "" || proof.AddDefault != "" || proof.AddDefaultConstraint != "" {
			t.Errorf("unsupported %s proof=%+v", declaration, proof)
		}
	}
}
