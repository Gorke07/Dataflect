package main

import (
	"database/sql/driver"
	"errors"
	"fmt"
	"strings"
	"testing"

	mysql "github.com/go-sql-driver/mysql"
)

func TestMySQLNativeMigrationRequest(t *testing.T) {
	witness := strings.Repeat("a", 64)
	base := request{
		nativeInvocation: true, Operation: nativeMigrationReview,
		Source: source{Engine: "mysql", Host: "target", Port: 3306, Database: "target", ReadOnly: true},
		NativeMigration: &nativeMigrationRequest{
			Source:       source{Engine: "mysql", Host: "source", Port: 3306, Database: "source", ReadOnly: true},
			SourceSchema: "source", TargetSchema: "target", Environment: "staging",
			Steps: []nativeMigrationStep{{Table: "items", Column: "tag", AddType: "int", DataType: "int", SourceWitness: witness, TargetWitness: witness}},
		},
	}
	if !validNativeMigration(base) {
		t.Fatal("valid one-column request was rejected")
	}
	nextColumn := func(r *request) nativeMigrationStep {
		step := r.NativeMigration.Steps[0]
		step.Column = "rank_hint"
		return step
	}
	batch := base
	batchInput := *base.NativeMigration
	batch.NativeMigration = &batchInput
	for i := 1; i < 50; i++ {
		step := nextColumn(&base)
		step.Column = fmt.Sprintf("column_%d", i)
		batchInput.Steps = append(batchInput.Steps, step)
	}
	if !validNativeMigration(batch) {
		t.Fatal("valid 50-column same-table request was rejected")
	}
	batchInput.Steps = append(batchInput.Steps, nextColumn(&base))
	if validNativeMigration(batch) {
		t.Fatal("accepted a batch beyond the 50-column cap")
	}
	cases := map[string]func(*request){
		"legacy":   func(r *request) { r.nativeInvocation = false },
		"plain":    func(r *request) { r.Source.LocalPlaintext = true },
		"ssh":      func(r *request) { r.NativeMigration.Source.SSHBastion = "office" },
		"width":    func(r *request) { r.NativeMigration.Steps[0].DataType = "int(11)" },
		"unsigned": func(r *request) { r.NativeMigration.Steps[0].DataType = "int unsigned" },
		"default":  func(r *request) { r.NativeMigration.Steps[0].AddDefault = "1" },
		"duplicate column": func(r *request) {
			r.NativeMigration.Steps = append(r.NativeMigration.Steps, r.NativeMigration.Steps[0])
		},
		"another table": func(r *request) {
			step := nextColumn(r)
			step.Table = "other"
			r.NativeMigration.Steps = append(r.NativeMigration.Steps, step)
		},
		"second source witness mismatch": func(r *request) {
			step := nextColumn(r)
			step.SourceWitness = strings.Repeat("b", 64)
			r.NativeMigration.Steps = append(r.NativeMigration.Steps, step)
		},
		"second target witness mismatch": func(r *request) {
			step := nextColumn(r)
			step.TargetWitness = strings.Repeat("b", 64)
			r.NativeMigration.Steps = append(r.NativeMigration.Steps, step)
		},
		"second unsupported type": func(r *request) {
			step := nextColumn(r)
			step.AddType, step.DataType = "bigint", "bigint"
			r.NativeMigration.Steps = append(r.NativeMigration.Steps, step)
		},
		"source RO": func(r *request) { r.NativeMigration.Source.ReadOnly = false },
		"engine":    func(r *request) { r.NativeMigration.Source.Engine = "postgres" },
	}
	for name, mutate := range cases {
		t.Run(name, func(t *testing.T) {
			candidate := base
			input := *base.NativeMigration
			input.Steps = append([]nativeMigrationStep(nil), input.Steps...)
			candidate.NativeMigration = &input
			mutate(&candidate)
			if validNativeMigration(candidate) {
				t.Fatal("invalid request accepted")
			}
		})
	}
}

func TestPlanMySQLNativeMigrationUsesCanonicalMetadata(t *testing.T) {
	for flavor, dataType := range map[string]string{"mysql": "int", "mariadb": "int(11)"} {
		t.Run(flavor, func(t *testing.T) {
			table := func(schema string, appended bool) catalogTable {
				result := catalogTable{
					Object:          object{Schema: schema, Name: "Items", Kind: "table"},
					Columns:         []catalogColumn{{Name: "id", Type: dataType, PrimaryKey: 1}},
					MigrationAppend: &migrationAppendProof{Structure: "structure", Columns: []migrationAppendColumn{{Name: "id", Declaration: "id"}}},
				}
				if appended {
					result.Columns = append(result.Columns, catalogColumn{Name: "a`b", Type: dataType, Nullable: true})
					result.MigrationAppend.Columns = append(result.MigrationAppend.Columns, migrationAppendColumn{Name: "a`b", Declaration: "tag", AddType: "mysql_integer"})
				}
				return result
			}
			source, target := table("source", true), table("target", false)
			step := nativeMigrationStep{"Items", "a`b", "int", "int", "", nativeMigrationWitness(source.MigrationAppend), nativeMigrationWitness(target.MigrationAppend)}
			statement, err := planMySQLNativeMigration(source, target, []nativeMigrationStep{step}, flavor)
			if err != nil || statement != "ALTER TABLE `target`.`Items` ADD COLUMN `a``b` INT NULL DEFAULT NULL, ALGORITHM=INSTANT;" {
				t.Fatalf("statement=%q err=%v", statement, err)
			}
			source.Columns[1].Nullable = false
			if _, err := planMySQLNativeMigration(source, target, []nativeMigrationStep{step}, flavor); err == nil {
				t.Fatal("non-null metadata accepted")
			}
			step.TargetWitness = "stale"
			var issue *nativeDataIssue
			if _, err := planMySQLNativeMigration(source, target, []nativeMigrationStep{step}, flavor); !errors.As(err, &issue) || issue.Code != "stale" {
				t.Fatalf("expected stale, got %v", err)
			}

			source = table("source", true)
			source.Columns = append(source.Columns, catalogColumn{Name: "rank_hint", Type: dataType, Nullable: true})
			source.MigrationAppend.Columns = append(source.MigrationAppend.Columns,
				migrationAppendColumn{Name: "rank_hint", Declaration: "rank", AddType: "mysql_integer"})
			step.SourceWitness = nativeMigrationWitness(source.MigrationAppend)
			step.TargetWitness = nativeMigrationWitness(target.MigrationAppend)
			second := step
			second.Column = "rank_hint"
			statement, err = planMySQLNativeMigration(source, target, []nativeMigrationStep{step, second}, flavor)
			if err != nil || statement != "ALTER TABLE `target`.`Items` ADD COLUMN `a``b` INT NULL DEFAULT NULL, ADD COLUMN `rank_hint` INT NULL DEFAULT NULL, ALGORITHM=INSTANT;" {
				t.Fatalf("combined statement=%q err=%v", statement, err)
			}
			for _, steps := range [][]nativeMigrationStep{{step}, {second, step}} {
				if _, err := planMySQLNativeMigration(source, target, steps, flavor); !errors.As(err, &issue) || issue.Code != "unsupported_plan" {
					t.Fatalf("expected unsupported ordered suffix, got %v", err)
				}
			}
			source.Columns[2].Nullable = false
			if _, err := planMySQLNativeMigration(source, target, []nativeMigrationStep{step, second}, flavor); !errors.As(err, &issue) || issue.Code != "unsupported_plan" {
				t.Fatalf("expected unsupported second column, got %v", err)
			}
		})
	}
}

func TestMySQLMigrationDictionaryAndSubmissionClassification(t *testing.T) {
	for _, name := range []string{"@002d", "", "odd-name", "#mysql50#alias", "one/two", "café"} {
		if mysqlMigrationPlainDictionaryName(name) {
			t.Errorf("ambiguous dictionary name %q accepted", name)
		}
	}
	if !mysqlMigrationPlainDictionaryName("Items_2") {
		t.Fatal("plain name rejected")
	}
	cases := []struct {
		failure error
		code    string
	}{
		{driver.ErrBadConn, "commit_unconfirmed"},
		{&mysql.MySQLError{Number: 1317}, "commit_unconfirmed"},
		{&mysql.MySQLError{Number: 1142}, "requires_review_privileges"},
		{&mysql.MySQLError{Number: 1205}, "lock_unavailable"},
		{&mysql.MySQLError{Number: 1846}, "unsupported_plan"},
	}
	for _, tc := range cases {
		var issue *nativeDataIssue
		if got := mysqlMigrationFailure(tc.failure, "failed", true); !errors.As(got, &issue) || issue.Code != tc.code {
			t.Errorf("failure %v = %v, want %s", tc.failure, got, tc.code)
		}
	}
}
