package main

import (
	"bytes"
	"crypto/rand"
	"encoding/json"
	"strings"
	"testing"
	"unicode/utf8"
)

func TestSQLDiagnosisOnlyAcceptsItsReadOnlyEnvelope(t *testing.T) {
	const good = `{"source":{"engine":"postgres","read_only":true},"operation":"diagnose-query","sql":"SELECT 1"}`
	for _, input := range []string{good + "{}", strings.Replace(good, `"sql":`, `"parameters":{},"sql":`, 1), strings.Replace(good, `"sql":`, `"sql":"hidden","sql":`, 1)} {
		if err := decodeRequest(strings.NewReader(input), diagnoseQuery, new(request)); err == nil {
			t.Fatal("accepted extra request data")
		}
	}
	for _, tc := range []struct {
		pos  int32
		want int
	}{{0, -1}, {1, 0}, {2, 1}, {3, 3}, {4, 7}, {5, -1}} {
		got := sqlDiagnosisPosition("xé🙂", tc.pos)
		if (got == nil && tc.want != -1) || (got != nil && *got != tc.want) {
			t.Fatalf("position %d: got %v, want %d", tc.pos, got, tc.want)
		}
	}
}

func TestSQLDiagnosisRewritesOriginalPositions(t *testing.T) {
	original := "SELECT 'é🙂 {{literal}}', /* {{comment}} */ " + strings.Repeat("{{arg}}::text, ", 9) + "{{final_arg}}::text"
	rewritten, sites, err := prepareDiagnosisText(original)
	if err != nil || len(sites) != 10 {
		t.Fatalf("unexpected sites: %d, %v", len(sites), err)
	}
	marker := strings.Index(rewritten, "$10")
	named := strings.Index(original, "{{final_arg}}")
	for _, pair := range [][2]int{{marker, named}, {marker + 2, named}, {marker + 3, named + len("{{final_arg}}")}, {len(rewritten), len(original)}} {
		pos := int32(1 + utf8.RuneCountInString(rewritten[:pair[0]]))
		got := originalDiagnosisPosition(rewritten, sites, pos)
		if got == nil || *got != pair[1] {
			t.Fatalf("at %d, wanted %d, got %v", pos, pair[1], got)
		}
	}
}

func TestLivePostgresSQLDiagnosis(t *testing.T) {
	config := catalogFixture(t, "postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD")
	db := catalogConnection(t, config)
	table := "diagnosis_" + strings.ToLower(rand.Text())
	target := "public." + table
	sequence := target + "_seq"
	catalogExec(t, db, "CREATE TABLE "+target+" (id bigint)", "INSERT INTO "+target+" VALUES (42)", "CREATE SEQUENCE "+sequence)
	t.Cleanup(func() { catalogExec(t, db, "DROP SEQUENCE "+sequence, "DROP TABLE "+target) })
	config.ReadOnly = true
	check := func(statement, kind string, expectedPosition int) {
		t.Helper()
		packet, err := json.Marshal(map[string]any{"operation": diagnoseQuery, "source": config, "sql": statement})
		if err != nil {
			t.Fatal(err)
		}
		var out bytes.Buffer
		if runDriver([]string{nativeProtocolFlag, diagnoseQuery}, bytes.NewReader(packet), &out) != 0 {
			t.Fatal("companion failed")
		}
		reply, ok := strings.CutPrefix(out.String(), nativeProtocolBanner)
		if !ok || strings.Contains(reply, "sensitive_fixture") {
			t.Fatalf("unexpected diagnostic envelope: %q", reply)
		}
		var result response
		if err := json.Unmarshal([]byte(reply), &result); err != nil {
			t.Fatal(err)
		}
		d := result.SQLDiagnosis
		if d == nil || d.Kind != kind {
			t.Fatalf("expected %s, got %s", kind, reply)
		}
		if expectedPosition < 0 && d.Position != nil || expectedPosition >= 0 && (d.Position == nil || *d.Position != expectedPosition) {
			t.Fatalf("wanted offset %d, got %s", expectedPosition, reply)
		}
	}
	check("SELECT id FROM "+target, "valid", -1)
	check("WITH v AS (SELECT 1/0) SELECT * FROM v", "valid", -1)
	check("SELECT nextval('"+sequence+"')", "valid", -1)
	query := "SELECT 'é🙂', sensitive_fixture_column FROM " + target
	check(query, "unknown_column", strings.Index(query, "sensitive_fixture_column"))
	query = "SELECT 'é🙂' FROM sensitive_fixture_missing_relation"
	check(query, "unknown_table", strings.Index(query, "sensitive_fixture_missing_relation"))
	query = "SELECT 'é🙂' FROM"
	check(query, "syntax", len(query))
	check("SELECT 'unterminated", "syntax", -1)
	check("SELECT '{{literal}}'", "valid", -1)
	check("SELECT {{placeholder}}", "valid", -1)
	check("SELECT {{update}}::text, {{update}}::text", "valid", -1)
	check("SELECT 1 WHERE {{no_type}} IS NULL", "indeterminate_parameter", -1)
	query = "SELECT 'é🙂', {{same_name}}::text, {{same_name}}::text, sensitive_fixture_column FROM " + target
	check(query, "unknown_column", strings.Index(query, "sensitive_fixture_column"))
	query = "SELECT 'é🙂', {{same_name}}::text, {{same_name}}::text FROM"
	check(query, "syntax", len(query))
	query = "SELECT 1 FROM {{table}}"
	check(query, "syntax", strings.Index(query, "{{table}}"))
	check("SELECT {{id}}::bigint, $2::bigint", "unsupported", -1)
	check("SELECT nextval('"+sequence+"'), {{name}}::text", "valid", -1)
	check("DELETE FROM "+target, "unsupported", -1)
	check("WITH gone AS (DELETE FROM "+target+" RETURNING id) SELECT * FROM gone", "unsupported", -1)
	check("SELECT 1; DELETE FROM "+target, "unsupported", -1)
	var value int
	var called bool
	if err := db.QueryRow("SELECT id FROM " + target).Scan(&value); err != nil || value != 42 {
		t.Fatalf("DML changed fixture: %d, %v", value, err)
	}
	if err := db.QueryRow("SELECT is_called FROM " + sequence).Scan(&called); err != nil || called {
		t.Fatalf("diagnosis executed a function: %t, %v", called, err)
	}
}
