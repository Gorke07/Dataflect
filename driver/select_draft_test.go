package main

import (
	"context"
	"crypto/rand"
	"database/sql"
	"fmt"
	"reflect"
	"slices"
	"strings"
	"testing"
)

const draftFilterSuffix = `Café %_\' ; -- {{example}}`

func TestSQLiteSelectDraftMatchesThePreview(t *testing.T) {
	db, req := newSQLiteCheckFixture(t, `CREATE TABLE "Data ""2026""" (
		id INTEGER PRIMARY KEY, marker TEXT, score REAL, enabled BOOLEAN, generated TEXT AS (marker) VIRTUAL);`)
	req.Object = object{Name: `Data "2026"`, Kind: "table"}
	seedSelectDraft(t, db, req.Source.Engine, itemDraftSQL(req.Source.Engine, req.Object))
	draft := checkSelectDraftParity(t, req, "true")
	if !strings.Contains(draft, `FROM "main"."Data ""2026"""`) || !strings.Contains(draft, `"enabled" = 1`) || !strings.Contains(draft, "e-01") {
		t.Fatalf("SQLite draft lacks schema, typed boolean, or exponential real: %s", draft)
	}
}

func TestSQLiteSelectDraftRejectsUnrepresentableAndStaleInputs(t *testing.T) {
	_, req := newSQLiteCheckFixture(t, `CREATE TABLE records (id INTEGER PRIMARY KEY, text TEXT)`)
	req.Operation, req.Object = "build-select-draft", object{Name: "records", Kind: "table"}
	for name, revise := range map[string]func(*request){
		"empty projection": func(r *request) { r.SelectColumns = []string{} },
		"duplicated name":  func(r *request) { r.SelectColumns = []string{"id", "id"} },
		"missing column":   func(r *request) { r.SelectColumns = []string{"Id"} },
		"stale object kind": func(r *request) {
			r.Object.Kind = "view"
		},
		"format control": func(r *request) {
			r.Filters = []filter{{Column: "text", Operator: "contains", Term: "look\u202ealike"}}
		},
		"excessive SQL": func(r *request) {
			r.Filters = make([]filter, dataFilterLimit)
			for i := range r.Filters {
				r.Filters[i] = filter{Column: "text", Operator: "ends_with", Term: strings.Repeat("'", dataFilterTermLimit)}
			}
		},
	} {
		t.Run(name, func(t *testing.T) {
			probe := req
			revise(&probe)
			got, err := execute(context.Background(), probe)
			if err == nil || got.SelectDraft != "" || got.Grid != nil {
				t.Fatalf("invalid draft passed: %+v (%v)", got, err)
			}
		})
	}
}

func TestLivePostgresSelectDraft(t *testing.T) {
	config := catalogFixture(t, "postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD")
	db := catalogConnection(t, config)
	schema := "cy_draft_" + strings.ToLower(rand.Text())
	item := object{Schema: schema, Name: `Order "Items"`, Kind: "table"}
	catalogExec(t, db, "CREATE SCHEMA "+schema)
	t.Cleanup(func() { catalogExec(t, db, "DROP SCHEMA "+schema+" CASCADE") })
	table := qualified(config.Engine, item)
	catalogExec(t, db, "CREATE TABLE "+table+" (id BIGINT PRIMARY KEY, marker TEXT, score DOUBLE PRECISION, enabled BOOLEAN)")
	seedSelectDraft(t, db, config.Engine, table)
	draft := checkSelectDraftParity(t, request{Source: config, Object: item}, "true")
	if !strings.Contains(draft, "lower(E'") || !strings.Contains(draft, " AS double precision)") {
		t.Fatalf("PostgreSQL draft lacks escaped strings or exact comparison types: %s", draft)
	}
}

func TestLiveMySQLSelectDraft(t *testing.T) {
	config := catalogFixture(t, "mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD")
	db := catalogConnection(t, config)
	item := object{Schema: config.Database, Name: "cy_draft_" + strings.ToLower(rand.Text()) + "`x", Kind: "table"}
	table := qualified(config.Engine, item)
	catalogExec(t, db, "CREATE TABLE "+table+" (id BIGINT PRIMARY KEY, marker TEXT CHARACTER SET utf8mb4 COLLATE utf8mb4_bin, "+
		"score DOUBLE, enabled BOOLEAN, hidden INTEGER INVISIBLE)")
	t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+table) })
	seedSelectDraft(t, db, config.Engine, table)
	req := request{Source: config, Object: item}
	draft := checkSelectDraftParity(t, req, "1")
	if !strings.Contains(draft, "CAST(X'") || !strings.Contains(draft, " AS CHAR)") || !strings.Contains(draft, "e-01") {
		t.Fatalf("MySQL draft lacks mode-safe escaped strings or exponential real: %s", draft)
	}
	req.Operation, req.SelectColumns = "build-select-draft", []string{"hidden"}
	if got, err := execute(context.Background(), req); err == nil || got.SelectDraft != "" {
		t.Fatalf("included an invisible column in a visible projection: %+v (%v)", got, err)
	}
}

func itemDraftSQL(engine string, item object) string {
	if engine == "sqlite" {
		item.Schema = "main"
	}
	return qualified(engine, item)
}

func seedSelectDraft(t *testing.T, db *sql.DB, engine, table string) {
	t.Helper()
	placeholders := "?, ?, ?, ?"
	if engine == "postgres" {
		placeholders = "$1, $2, $3, $4"
	}
	insert, err := db.Prepare("INSERT INTO " + table + " (id,marker,score,enabled) VALUES (" + placeholders + ")")
	if err != nil {
		t.Fatal(err)
	}
	defer insert.Close()
	for i := 1; i <= 65; i++ {
		if _, err := insert.Exec(i, "prefix "+draftFilterSuffix, float64(i%3)/10+.3, true); err != nil {
			t.Fatal(err)
		}
	}
	for i, row := range [][]any{{"wrong suffix", 1, true}, {"prefix " + draftFilterSuffix, .1, true}, {"prefix " + draftFilterSuffix, 1, false}} {
		if _, err := insert.Exec(66+i, row[0], row[1], row[2]); err != nil {
			t.Fatal(err)
		}
	}
}

func checkSelectDraftParity(t *testing.T, req request, trueTerm string) string {
	t.Helper()
	req.Filters = []filter{{Column: "marker", Operator: "ends_with", Term: draftFilterSuffix},
		{Column: "score", Operator: "greater_than", Term: ".25"}, {Column: "enabled", Operator: "equals", Term: trueTerm}}
	req.Sorts = []dataSort{{Column: "score", Direction: "desc"}}
	req.Operation = "data"
	preview := assertExecute(t, req).Grid
	if preview == nil || len(preview.Rows) != pageSize || !preview.MoreRows {
		t.Fatalf("fixture did not produce a full filtered preview: %+v", preview)
	}
	req.Operation, req.Page, req.SelectColumns = "build-select-draft", 20, []string{"marker", "id"}
	response := assertExecute(t, req)
	if response.Grid != nil || !strings.HasSuffix(response.SelectDraft, fmt.Sprintf("\nLIMIT %d;", pageSize)) ||
		strings.Contains(response.SelectDraft, "OFFSET") {
		t.Fatalf("expected only a first-page draft: %+v", response)
	}
	replay := assertExecute(t, request{Operation: "query", Source: req.Source, SQL: response.SelectDraft}).Grid
	if !slices.Equal(replay.Columns, req.SelectColumns) || replay.MoreRows {
		t.Fatalf("wrong draft result projection or cap: %+v", replay)
	}
	selected := make([][]value, 0, len(preview.Rows))
	for _, row := range preview.Rows {
		selected = append(selected, []value{row[slices.Index(preview.Columns, "marker")], row[slices.Index(preview.Columns, "id")]})
	}
	if !reflect.DeepEqual(replay.Rows, selected) {
		t.Fatalf("draft result differs from the bound preview (draft: %s)", response.SelectDraft)
	}
	return response.SelectDraft
}
