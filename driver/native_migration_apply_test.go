package main

import (
	"context"
	"crypto/rand"
	"encoding/json"
	"strings"
	"testing"
)

func TestNativeMigrationStrictInput(t *testing.T) {
	digest := strings.Repeat("a", 64)
	input := &nativeMigrationRequest{
		Source: source{Engine: "postgres", ReadOnly: true}, SourceSchema: "desired", TargetSchema: "current", Environment: "development",
		Steps: []nativeMigrationStep{{Table: "t", Column: "new", AddType: "pg_integer", DataType: "integer", AddDefault: "-8", SourceWitness: digest, TargetWitness: digest}},
	}
	baseline := request{nativeInvocation: true, Operation: nativeMigrationReview, Source: source{Engine: "postgres", ReadOnly: true}, NativeMigration: input}
	if !validNativeMigration(baseline) {
		t.Fatal("valid schema review rejected")
	}
	for _, edit := range []func(*request){
		func(req *request) { req.nativeInvocation = false },
		func(req *request) { req.SQL = "ALTER TABLE sensitive DROP COLUMN id" },
		func(req *request) { req.Source.ReadOnly = false },
		func(req *request) { req.NativeMigration.Environment = "production" },
		func(req *request) { req.NativeMigration.Steps[0].DataType = "pg_catalog.int4" },
		func(req *request) { req.NativeMigration.Steps[0].AddDefault = "1; SELECT 2" },
		func(req *request) { req.NativeMigration.Steps[0].SourceWitness = "bad" },
		func(req *request) {
			req.NativeMigration.Steps = append(req.NativeMigration.Steps, req.NativeMigration.Steps[0])
		},
	} {
		req := baseline
		data := *input
		data.Steps = append([]nativeMigrationStep(nil), input.Steps...)
		req.NativeMigration = &data
		edit(&req)
		if validNativeMigration(req) {
			t.Errorf("unexpected accepted request: %+v", req)
		}
	}
	if err := decodeRequest(strings.NewReader(`{"operation":"native-migration-review"} {}`), nativeMigrationReview, &request{}); err == nil {
		t.Fatal("trailing request accepted")
	}
}

func TestNativeMigrationColumnTypeIsBuiltIn(t *testing.T) {
	for _, item := range []struct{ tag, columnType, sql string }{
		{"pg_numeric", "numeric(28,8)", "pg_catalog.numeric(28,8)"},
		{"pg_timestamp", "timestamp(0) without time zone", "pg_catalog.timestamp(0)"},
		{"pg_timestamptz", "timestamp(6) with time zone", "pg_catalog.timestamptz(6)"},
		{"pg_integer", "integer", "pg_catalog.int4"},
		{"pg_numeric", "numeric(1,2)", ""},
		{"pg_numeric", "numeric(01,0)", ""},
		{"pg_timestamptz", "timestamp(7) with time zone", ""},
		{"pg_integer", "integer; UPDATE account SET amount=0", ""},
	} {
		if got := nativeMigrationColumnType(item.tag, item.columnType); got != item.sql {
			t.Errorf("%s %s: SQL %q, want %q", item.tag, item.columnType, got, item.sql)
		}
	}
}

func TestLiveNativePostgresMigrationApply(t *testing.T) {
	config := catalogFixture(t, "postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD")
	db := catalogConnection(t, config)
	ctx := context.Background()
	suffix := strings.ToLower(rand.Text())
	desired, current := "mig_source_"+suffix, "mig_target_"+suffix
	a, b := quote("postgres", desired), quote("postgres", current)
	catalogExec(t, db, "CREATE SCHEMA "+a, "CREATE SCHEMA "+b)
	t.Cleanup(func() { catalogExec(t, db, "DROP SCHEMA "+a+" CASCADE", "DROP SCHEMA "+b+" CASCADE") })
	for _, schema := range []string{a, b} {
		catalogExec(t, db, "CREATE TABLE "+schema+".items (id integer PRIMARY KEY)", "CREATE TABLE "+schema+".quota (id integer PRIMARY KEY)",
			"CREATE TABLE "+schema+".manual (id integer PRIMARY KEY)")
	}
	catalogExec(t, db,
		"INSERT INTO "+b+".items VALUES (1)", "INSERT INTO "+b+".quota VALUES (1)",
		"ALTER TABLE "+a+".items ADD COLUMN amount numeric(28,8)",
		"ALTER TABLE "+a+".quota ADD COLUMN offset_value bigint NOT NULL DEFAULT -9223372036854775808",
		"ALTER TABLE "+a+".manual ADD COLUMN expression integer NOT NULL DEFAULT (2 + 5)")
	read := config
	read.ReadOnly = true
	inspect := func(name string) *catalogSnapshot {
		t.Helper()
		snapshot, err := readNativeSchemaSnapshot(ctx, db, "postgres", name)
		if err != nil {
			t.Fatal(err)
		}
		return snapshot
	}
	sourceSnapshot, targetSnapshot := inspect(desired), inspect(current)
	currentTables := nativeMigrationTableMap(targetSnapshot)
	steps := []nativeMigrationStep{}
	for _, table := range sourceSnapshot.Tables {
		if table.Object.Name == "manual" {
			continue
		}
		addition, err := nativeMigrationAdditions(table, currentTables[table.Object.Name])
		if err != nil {
			t.Fatalf("fixture proof unavailable: %v", err)
		}
		steps = append(steps, addition...)
	}
	input := nativeMigrationRequest{Source: read, SourceSchema: desired, TargetSchema: current, Environment: "development", Steps: steps}
	nativeCall := func(target source, operation string, input nativeMigrationRequest) response {
		t.Helper()
		wire, err := json.Marshal(request{Operation: operation, Source: target, NativeMigration: &input})
		if err != nil {
			t.Fatal(err)
		}
		var output strings.Builder
		if status := runDriver([]string{nativeProtocolFlag, operation}, strings.NewReader(string(wire)), &output); status != 0 {
			t.Fatalf("native invocation status %d", status)
		}
		contents, ok := strings.CutPrefix(output.String(), nativeProtocolBanner)
		var rsp response
		if !ok || json.Unmarshal([]byte(contents), &rsp) != nil {
			t.Fatal("invalid native receipt")
		}
		return rsp
	}
	review := nativeCall(read, nativeMigrationReview, input)
	if review.NativeMigration == nil || len(review.NativeMigration.Statements) != 2 || !validNativeTransferDigest(review.NativeMigration.Digest) {
		t.Fatalf("review refused: %+v (%+v)", review, review.NativeMigrationIssue)
	}
	assertUnchanged := func() {
		t.Helper()
		after := inspect(current)
		if !nativeMigrationPostimage(targetSnapshot, after, []string{"items", "quota"}) {
			t.Fatal("target changed despite rolled-back batch")
		}
	}
	assertUnchanged()
	input.Digest = review.NativeMigration.Digest
	catalogExec(t, db, "ALTER TABLE "+a+".quota ALTER COLUMN offset_value SET DEFAULT -999")
	staleSource := nativeCall(config, nativeMigrationApply, input)
	if staleSource.NativeMigrationIssue == nil || staleSource.NativeMigrationIssue.Code != "stale" {
		t.Fatalf("source drift: %+v", staleSource.NativeMigrationIssue)
	}
	assertUnchanged()
	catalogExec(t, db, "ALTER TABLE "+a+".quota ALTER COLUMN offset_value SET DEFAULT -9223372036854775808")
	catalogExec(t, db, "ALTER TABLE "+b+".quota ALTER COLUMN id SET DEFAULT -987")
	stale := nativeCall(config, nativeMigrationApply, input)
	if stale.NativeMigrationIssue == nil || stale.NativeMigrationIssue.Code != "stale" {
		t.Fatalf("stale retry: %+v", stale.NativeMigrationIssue)
	}
	var hasAmount bool
	if err := db.QueryRow("SELECT EXISTS(SELECT 1 FROM information_schema.columns WHERE table_schema=$1 AND column_name='amount')", current).Scan(&hasAmount); err != nil || hasAmount {
		t.Fatalf("stale batch incorrectly changed earlier table: %v (%v)", hasAmount, err)
	}
	catalogExec(t, db, "ALTER TABLE "+b+".quota ALTER COLUMN id DROP DEFAULT")
	assertUnchanged()
	hold, err := db.Begin()
	if err != nil {
		t.Fatal(err)
	}
	defer hold.Rollback()
	if _, err := hold.Exec("LOCK TABLE " + b + ".quota IN ACCESS EXCLUSIVE MODE"); err != nil {
		t.Fatal(err)
	}
	blocked := nativeCall(config, nativeMigrationApply, input)
	if blocked.NativeMigrationIssue == nil || blocked.NativeMigrationIssue.Code != "lock_unavailable" {
		t.Fatalf("contended migration: %+v", blocked.NativeMigrationIssue)
	}
	if err := hold.Rollback(); err != nil {
		t.Fatal(err)
	}
	assertUnchanged()
	applied := nativeCall(config, nativeMigrationApply, input)
	if applied.NativeMigration == nil || applied.NativeMigration.Applied != 2 {
		t.Fatalf("approved migration did not apply: %+v (%+v)", applied.NativeMigrationIssue, applied.NativeMigration)
	}
	if !nativeMigrationPostimage(sourceSnapshot, inspect(current), []string{"items", "quota"}) {
		t.Fatal("target did not reach desired schema")
	}
	var value int64
	if err := db.QueryRow("SELECT offset_value FROM " + b + ".quota WHERE id=1").Scan(&value); err != nil || value != -9223372036854775808 {
		t.Fatalf("incorrect existing-row backfill: %d (%v)", value, err)
	}
	var touchedManual bool
	if err := db.QueryRow("SELECT EXISTS(SELECT 1 FROM information_schema.columns WHERE table_schema=$1 AND table_name='manual' AND column_name='expression')", current).Scan(&touchedManual); err != nil || touchedManual {
		t.Fatalf("unrelated manual table incorrectly changed: %v (%v)", touchedManual, err)
	}
	replay := nativeCall(config, nativeMigrationApply, input)
	if replay.NativeMigrationIssue == nil || replay.NativeMigrationIssue.Code != "stale" {
		t.Fatalf("replay: %+v", replay)
	}
}
