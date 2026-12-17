package main

import (
	"context"
	"crypto/rand"
	"database/sql"
	"errors"
	"os"
	"strings"
	"testing"
)

func TestLiveReviewedWritesRejectLossyAssignments(t *testing.T) {
	for _, fixture := range []struct{ engine, port, password string }{
		{"postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD"},
		{"mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD"},
	} {
		t.Run(fixture.engine, func(t *testing.T) {
			ctx := context.Background()
			config := catalogFixture(t, fixture.engine, fixture.port, fixture.password)
			db := catalogConnection(t, config)
			// Keep the same deliberately permissive session through each review
			// and apply so default server modes cannot mask a missing safeguard.
			db.SetMaxOpenConns(1)
			item := object{Schema: config.Database, Name: "write_coercion_" + strings.ToLower(rand.Text()), Kind: "table"}
			ddl := " (id INTEGER PRIMARY KEY, note VARCHAR(3) NOT NULL, amount DECIMAL(5,2) NOT NULL)"
			if fixture.engine == "postgres" {
				item.Schema = "public"
			} else {
				ddl += " ENGINE=InnoDB"
			}
			table := qualified(config.Engine, item)
			catalogExec(t, db, "CREATE TABLE "+table+ddl, "INSERT INTO "+table+" VALUES (1,'old',1.25),(2,'old',2.25)")
			t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+table) })
			resetMode := func() {
				if fixture.engine == "mysql" {
					catalogExec(t, db, "SET SESSION sql_mode='', sql_notes=0")
				}
			}
			text := func(valueText string) value { return value{Kind: "text", Text: valueText} }
			edit := func(id, column, original, replacement string) change {
				return change{Kind: "update", Column: column, Original: map[string]value{"id": text(id), column: text(original)}, Replacement: text(replacement)}
			}
			requestFor := func(t *testing.T, changes ...change) (request, stagedPlan) {
				t.Helper()
				req := request{Operation: "apply", Source: config, Object: item, Changes: changes}
				plan, err := previewChanges(ctx, db, req)
				if err != nil {
					t.Fatal(err)
				}
				req.ReviewedChangeDigest = plan.digest
				return req, plan
			}
			assertRejected := func(t *testing.T, err error, contains string) {
				t.Helper()
				var commit *changeCommitError
				if err == nil || errors.As(err, &commit) || !strings.Contains(strings.ToLower(err.Error()), contains) {
					t.Fatalf("expected a known rolled-back conversion failure containing %q, got %v", contains, err)
				}
				var kept int
				err = db.QueryRowContext(ctx, "SELECT COUNT(*) FROM "+table+" WHERE note='old'").Scan(&kept)
				if err != nil || kept != 2 {
					t.Fatalf("prior writes in the transaction were not rolled back: %d (%v)", kept, err)
				}
			}

			resetMode()
			req, plan := requestFor(t, edit("1", "note", "old", "new"), edit("2", "note", "old", "too long"))
			if fixture.engine == "postgres" {
				checkChangedPostgresWritePlan(t, db, req, plan)
			}
			assertRejected(t, applyChanges(ctx, db, req), "too long")
			if fixture.engine == "mysql" {
				resetMode()
				req, _ := requestFor(t, edit("1", "note", "old", "new"), edit("2", "amount", "2.25", "2.239"))
				assertRejected(t, applyChanges(ctx, db, req), "reported a warning")
			}

			t.Chdir(t.TempDir())
			const path = "rows.csv"
			applyCSV := func(contents string) error {
				t.Helper()
				if err := os.WriteFile(path, []byte(contents), 0600); err != nil {
					t.Fatal(err)
				}
				req := request{Operation: "preview-import-csv", Source: config, Object: item, Transfer: transferRequest{Path: path}}
				preview, err := runImport(ctx, db, req)
				if err != nil {
					t.Fatal(err)
				}
				req.Operation, req.Transfer.ReviewedDigest = "import-csv", preview.Digest
				_, err = runImport(ctx, db, req)
				return err
			}
			resetMode()
			assertRejected(t, applyCSV("id,note,amount\n3,new,3.25\n4,too long,4.25\n"), "too long")
			if fixture.engine == "mysql" {
				resetMode()
				assertRejected(t, applyCSV("id,note,amount\n3,new,3.25\n4,new,4.239\n"), "reported a warning on csv data row 2")
			}
			var added int
			if err := db.QueryRowContext(ctx, "SELECT COUNT(*) FROM "+table+" WHERE id>=3").Scan(&added); err != nil || added != 0 {
				t.Fatalf("failed CSV left destination rows: %d (%v)", added, err)
			}
			resetMode()
			if err := applyCSV("id,note,amount\n3,new,3.25\n"); err != nil {
				t.Fatalf("valid CSV assignment failed: %v", err)
			}
			var note string
			if err := db.QueryRowContext(ctx, "SELECT note FROM "+table+" WHERE id=3").Scan(&note); err != nil || note != "new" {
				t.Fatalf("valid import did not persist exact text: %q (%v)", note, err)
			}
		})
	}
}

func checkChangedPostgresWritePlan(t *testing.T, db *sql.DB, req request, plan stagedPlan) {
	t.Helper()
	ctx := context.Background()
	tx, err := db.BeginTx(ctx, &sql.TxOptions{ReadOnly: true})
	if err != nil {
		t.Fatal(err)
	}
	defer tx.Rollback()
	identity, err := mutationTableIdentity(ctx, tx, req.Source.Engine, req.Object)
	if err != nil {
		t.Fatal(err)
	}
	fields, err := listColumns(ctx, tx, req.Source.Engine, req.Object)
	if err != nil {
		t.Fatal(err)
	}
	legacy := append([]update(nil), plan.updates...)
	for index := range legacy {
		stmt := legacy[index].SQL
		legacy[index].SQL = strings.ReplaceAll(stmt, " AS character varying)", " AS character varying(3))")
		if legacy[index].SQL == stmt {
			t.Fatal("expected the reviewed SQL to have a typmod-free cast")
		}
	}
	older, err := digestChanges(req, identity, fields, legacy)
	if err != nil || older == plan.digest {
		t.Fatalf("legacy cast did not affect the review digest: %v", err)
	}
	if err := tx.Rollback(); err != nil {
		t.Fatal(err)
	}
	req.ReviewedChangeDigest = older
	if err := applyChanges(ctx, db, req); err == nil || !strings.Contains(err.Error(), "Review it again") {
		t.Fatalf("apply did not reject the obsolete review plan: %v", err)
	}
}

func TestLivePostgresReviewedFixedWidthAssignments(t *testing.T) {
	config := catalogFixture(t, "postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD")
	db := catalogConnection(t, config)
	item := object{Schema: "public", Name: "write_fixed_" + strings.ToLower(rand.Text()), Kind: "table"}
	table := qualified(config.Engine, item)
	catalogExec(t, db, "CREATE TABLE "+table+" (id INTEGER PRIMARY KEY, code CHAR(3), flag BIT(3), variable BIT VARYING(3))")
	t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+table) })
	ctx := context.Background()
	values := map[string]value{
		"id": {Kind: "text", Text: "1"}, "code": {Kind: "text", Text: "abc"},
		"flag": {Kind: "text", Text: "101"}, "variable": {Kind: "text", Text: "10"},
	}
	insert := func(values map[string]value) (stagedPlan, error) {
		t.Helper()
		req := request{Operation: "apply", Source: config, Object: item, Changes: []change{{Kind: "insert", Values: values}}}
		plan, err := previewChanges(ctx, db, req)
		if err != nil {
			t.Fatal(err)
		}
		req.ReviewedChangeDigest = plan.digest
		return plan, applyChanges(ctx, db, req)
	}
	plan, err := insert(values)
	if err != nil || len(plan.updates) != 1 {
		t.Fatalf("valid types could not be inserted: %v", err)
	}
	for _, cast := range []string{" AS bpchar)", ` AS "bit")`, " AS bit varying)"} {
		if !strings.Contains(plan.updates[0].SQL, cast) {
			t.Fatalf("missing typmod-free cast %q", cast)
		}
	}
	var code, flag, variable string
	err = db.QueryRowContext(ctx, "SELECT code::text, flag::text, variable::text FROM "+table+" WHERE id=1").Scan(&code, &flag, &variable)
	if err != nil || code != "abc" || flag != "101" || variable != "10" {
		t.Fatalf("valid fixed width values changed: %q %q %q (%v)", code, flag, variable, err)
	}
	values["id"] = value{Kind: "text", Text: "2"}
	for _, field := range []string{"code", "flag", "variable"} {
		original := values[field]
		values[field] = value{Kind: "text", Text: "1111"}
		_, err := insert(values)
		var commit *changeCommitError
		if err == nil || errors.As(err, &commit) {
			t.Fatalf("overwide %s did not fail before commit: %v", field, err)
		}
		values[field] = original
	}
}
