package main

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestClassifiedDatabasePolicyExactRoute(t *testing.T) {
	const rules = `{"version":2,"allowed_write_environments":["development","staging"],"endpoints":[
		{"engine":"postgres","host":"Data.Example.","port":5432,"database":"Finance","ssh_bastion":"Team-Route","environment":"staging"},
		{"engine":"postgres","host":"Data.Example.","port":5432,"database":"Finance","environment":"production"},
		{"engine":"mysql","host":"::ffff:192.0.2.3","port":3306,"database":"sandbox","environment":"development"},
		{"engine":"mysql","host":"2001:0db8::001","port":3306,"database":"sandbox","environment":"unclassified"}
	]}`
	policy, err := decodeDatabasePolicy([]byte(rules))
	if err != nil {
		t.Fatal(err)
	}
	pg := source{Engine: "postgres", Host: "DATA.EXAMPLE.", Port: 5432, Database: "Finance", SSHBastion: "Team-Route"}
	mysql := source{Engine: "mysql", Host: "192.0.2.3", Port: 3306, Database: "sandbox"}
	if !policy.allows(pg, "staging") || !policy.allows(mysql, "development") {
		t.Fatal("canonical host rules did not match their endpoint")
	}
	for _, mutate := range []func(*source){
		func(c *source) { c.Host = "data.example" },
		func(c *source) { c.Engine = "mysql" },
		func(c *source) { c.Database = "finance" },
		func(c *source) { c.SSHBastion = "" },
		func(c *source) { c.SSHBastion = "team-route" },
		func(c *source) { c.Port = 5433 },
	} {
		config := pg
		mutate(&config)
		if policy.allows(config, "staging") {
			t.Fatalf("nonmatching endpoint allowed: %+v", config)
		}
	}
	if policy.allows(pg, "development") || policy.allows(mysql, "unclassified") {
		t.Fatal("local claims overrode device classification")
	}
	mysql.Host = "2001:db8::1"
	if policy.allows(mysql, "development") {
		t.Fatal("unclassified route allowed a write")
	}
}

func TestStrictClassifiedDatabasePolicy(t *testing.T) {
	const rule = `{"engine":"postgres","host":"Data.Example","port":5432,"database":"db","environment":"staging"}`
	const start = `{"version":2,"allowed_write_environments":["staging"],"endpoints":`
	valid, err := decodeDatabasePolicy([]byte(start + `[]}`))
	if err != nil || valid.allows(source{}, "staging") {
		t.Fatalf("empty V2 rules did not deny writes: %v", err)
	}
	oversizedRules := make([]string, databasePolicyMaxEndpoints+1)
	for i := range oversizedRules {
		endpoint, err := json.Marshal(map[string]any{"engine": "postgres", "host": "test.example", "port": 5000 + i, "database": "db", "environment": "staging"})
		if err != nil {
			t.Fatal(err)
		}
		oversizedRules[i] = string(endpoint)
	}
	for _, data := range []string{
		`{"version":2,"allowed_write_environments":[]}`,
		`{"version":1,"allowed_write_environments":[],"endpoints":[]}`,
		`{"version":1,"allowed_write_environments":[],"endpoints":null}`,
		start + `null}`,
		start + `[null]}`,
		start + `[` + rule + `,` + strings.Replace(rule, "Data.Example", "data.example", 1) + `]}`,
		start + `[` + strings.Replace(rule, `"host":"Data.Example"`, `"host":"a","host":"b"`, 1) + `]}`,
		start + `[` + strings.Replace(rule, `"host":"Data.Example"`, `"host":"localhost:5432"`, 1) + `]}`,
		start + `[` + strings.Replace(rule, `"host":"Data.Example"`, `"host":"[::1]"`, 1) + `]}`,
		start + `[` + strings.Replace(rule, `"host":"Data.Example"`, `"host":"fe80::1%eth0"`, 1) + `]}`,
		start + `[` + strings.Replace(rule, `"db"`, `"db\u202e"`, 1) + `]}`,
		start + `[` + strings.Replace(rule, `"db"`, `""`, 1) + `]}`,
		start + `[` + strings.Replace(rule, `5432`, `0`, 1) + `]}`,
		start + `[` + strings.Replace(rule, `5432`, `65536`, 1) + `]}`,
		start + `[` + strings.TrimSuffix(rule, "}") + `,"ssh_bastion":null}]}`,
		start + `[` + strings.TrimSuffix(rule, "}") + `,"ssh_bastion":""}]}`,
		start + `[` + strings.TrimSuffix(rule, "}") + `,"user":"admin"}]}`,
		start + `[` + strings.Join(oversizedRules, ",") + `]}`,
	} {
		if _, err := decodeDatabasePolicy([]byte(data)); !errors.Is(err, errDatabasePolicyDenied) {
			t.Fatalf("accepted invalid V2 data: %q", data[:min(len(data), 160)])
		}
	}
}

func TestV2DatabasePolicyIntersectsEveryDeviceFile(t *testing.T) {
	directory := t.TempDir()
	system := filepath.Join(directory, "system.json")
	extra := filepath.Join(directory, "supplemental.json")
	config := source{Engine: "postgres", Host: "data.example", Port: 5432, Database: "db"}
	check := func(want bool) {
		t.Helper()
		policy, err := loadDatabasePolicy(system, &extra)
		if err != nil || policy.allows(config, "staging") != want {
			t.Fatalf("effective permission got %v, %v; expected %v", policy.allows(config, "staging"), err, want)
		}
	}
	putDatabasePolicy(t, system, fixtureClassifiedDatabasePolicy(t, config, "staging"))
	putDatabasePolicy(t, extra, allowStaging)
	check(true)
	putDatabasePolicy(t, extra, allowDevelopment)
	check(false)
	putDatabasePolicy(t, extra, fixtureClassifiedDatabasePolicy(t, config, "staging"))
	check(true)
	putDatabasePolicy(t, extra, fixtureClassifiedDatabasePolicy(t, config, "production"))
	check(false)
	other := config
	other.Database = "other"
	putDatabasePolicy(t, extra, fixtureClassifiedDatabasePolicy(t, other, "staging"))
	check(false)
	if err := os.Remove(system); err != nil {
		t.Fatal(err)
	}
	putDatabasePolicy(t, extra, fixtureClassifiedDatabasePolicy(t, config, "staging"))
	check(true)
}

func fixtureClassifiedDatabasePolicy(t *testing.T, config source, environment string) string {
	t.Helper()
	endpoint := map[string]any{
		"engine": config.Engine, "host": config.Host, "port": config.Port,
		"database": config.Database, "environment": environment,
	}
	if config.SSHBastion != "" {
		endpoint["ssh_bastion"] = config.SSHBastion
	}
	wire, err := json.Marshal(map[string]any{
		"version": 2, "allowed_write_environments": []string{"development", "staging"}, "endpoints": []any{endpoint},
	})
	if err != nil {
		t.Fatal(err)
	}
	return string(wire)
}

func TestLiveClassifiedPostgresStagedWriteRejectsUserTrigger(t *testing.T) {
	config := catalogFixture(t, "postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD")
	db := catalogConnection(t, config)
	item := object{Schema: "public", Name: "dataflect_managed_trigger_test", Kind: "table"}
	table := qualified("postgres", item)
	function := `"public"."dataflect_managed_policy_passthrough"`
	catalogExec(t, db, "CREATE TABLE "+table+" (id INTEGER PRIMARY KEY, note VARCHAR(30))",
		"INSERT INTO "+table+" VALUES (1,'before')")
	t.Cleanup(func() {
		catalogExec(t, db, "DROP TABLE "+table, "DROP FUNCTION IF EXISTS "+function+"()")
	})
	path := filepath.Join(t.TempDir(), "database-policy.json")
	t.Setenv("DATAFLECT_DATABASE_POLICY", path)
	putDatabasePolicy(t, path, fixtureClassifiedDatabasePolicy(t, config, "staging"))
	environment := "staging"
	req := request{Operation: "plan", Source: config, Object: item, WriteEnvironment: &environment, Changes: []change{{
		Kind: "update", Column: "note", Original: map[string]value{"id": {Kind: "text", Text: "1"}, "note": {Kind: "text", Text: "before"}},
		Replacement: value{Kind: "text", Text: "after"},
	}}}
	review, err := execute(context.Background(), req)
	if err != nil || review.ChangeDigest == "" || review.PolicyDenied {
		t.Fatalf("review failed: %+v, %v", review, err)
	}
	catalogExec(t, db, "CREATE FUNCTION "+function+"() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END;'",
		"CREATE TRIGGER guard_test BEFORE UPDATE ON "+table+" FOR EACH ROW EXECUTE FUNCTION "+function+"()")
	req.Operation, req.ReviewedChangeDigest = "apply", review.ChangeDigest
	blocked, err := execute(context.Background(), req)
	if err != nil || !blocked.PolicyDenied || blocked.ChangeOutcomeUnknown {
		t.Fatalf("trigger target was not cleanly refused: %+v, %v", blocked, err)
	}
	catalogExec(t, db, "DROP TRIGGER guard_test ON "+table)
	allowed, err := execute(context.Background(), req)
	if err != nil || allowed.PolicyDenied {
		t.Fatalf("ordinary target failed with same review: %+v, %v", allowed, err)
	}
	read := config
	read.ReadOnly = true
	reply, err := execute(context.Background(), request{Operation: "query", Source: read, SQL: "SELECT note FROM " + table})
	if err != nil || reply.Grid == nil || len(reply.Grid.Rows) != 1 || reply.Grid.Rows[0][0].Text != "after" {
		t.Fatalf("ordinary staged edit did not commit: %v", err)
	}
}
