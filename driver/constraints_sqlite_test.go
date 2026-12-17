package main

import (
	"context"
	"fmt"
	"strings"
	"testing"
)

func TestSQLiteConstraintMetadataIncludesDeclaredKeysAndChecks(t *testing.T) {
	_, req := newSQLiteCheckFixture(t, `
		CREATE TABLE parent (tenant TEXT, id INTEGER, PRIMARY KEY(tenant,id)) WITHOUT ROWID;
		CREATE TABLE child (
			id INTEGER PRIMARY KEY,
			"tenant id" TEXT COLLATE NOCASE,
			target INTEGER,
			note TEXT DEFAULT 'CHECK(fake)',
			CONSTRAINT "nonempty ""note""" CHECK /* literal parentheses */ (length(note) > 0 AND note <> '(()CHECK)'),
			UNIQUE ("tenant id" DESC,target),
			FOREIGN KEY ("tenant id",target) REFERENCES parent(tenant,id) ON UPDATE CASCADE ON DELETE SET NULL,
			CHECK (target >= 0)
		);
		CREATE UNIQUE INDEX standalone ON child(note);
		CREATE TABLE implicit_parent (id INTEGER PRIMARY KEY);
		CREATE TABLE implicit_child (parent INTEGER REFERENCES implicit_parent);
	`)
	req.Operation, req.Object = "constraints", object{Name: "child", Kind: "table"}
	result := assertExecute(t, req).Grid
	expected := [][3]string{
		{"Primary key", "Primary key", `PRIMARY KEY ("id")`},
		{"Unique constraint 1", "Unique", `UNIQUE ("tenant id" COLLATE "NOCASE" DESC, "target")`},
		{"Foreign key 1", "Foreign key", `FOREIGN KEY ("tenant id", "target") REFERENCES "parent" ("tenant", "id") ON UPDATE CASCADE ON DELETE SET NULL`},
		{`nonempty "note"`, "Check", `CHECK /* literal parentheses */ (length(note) > 0 AND note <> '(()CHECK)')`},
		{"Check constraint 2", "Check", "CHECK (target >= 0)"},
	}
	if result.MoreRows || len(result.Rows) != len(expected) {
		t.Fatalf("unexpected catalog members: %+v", result)
	}
	for row, fields := range expected {
		for column, want := range fields {
			if got := result.Rows[row][column].Text; got != want {
				t.Errorf("row %d column %d = %q, want %q", row, column, got, want)
			}
		}
	}
	req.Object.Name = "parent"
	result = assertExecute(t, req).Grid
	if len(result.Rows) != 1 || result.Rows[0][2].Text != `PRIMARY KEY ("tenant", "id")` {
		t.Fatalf("composite primary key unrecognized: %+v", result)
	}
	req.Object.Name = "implicit_child"
	result = assertExecute(t, req).Grid
	if len(result.Rows) != 1 || result.Rows[0][2].Text != `FOREIGN KEY ("parent") REFERENCES "implicit_parent" ON UPDATE NO ACTION ON DELETE NO ACTION` {
		t.Fatalf("implicit foreign key targets were unexpectedly manufactured: %+v", result)
	}
}

func TestSQLiteConstraintLimitsAndMetadataShadowing(t *testing.T) {
	var ddl strings.Builder
	ddl.WriteString("CREATE TABLE sample (item CHECK(12)")
	for index := 0; index <= constraintLimit; index++ {
		fmt.Fprintf(&ddl, ", CHECK (item <> %d)", index)
	}
	ddl.WriteString(");")
	db, req := newSQLiteCheckFixture(t, ddl.String())
	req.Operation, req.Object = "constraints", object{Name: "sample", Kind: "table"}
	result := assertExecute(t, req).Grid
	if !result.MoreRows || len(result.Rows) != constraintLimit || result.Rows[0][2].Text != "CHECK (item <> 0)" ||
		result.Rows[constraintLimit-1][2].Text != fmt.Sprintf("CHECK (item <> %d)", constraintLimit-1) {
		t.Fatalf("the CHECK preview did not retain 200 real checks in declaration order: %+v", result)
	}
	catalogExec(t, db, "CREATE TABLE pragma_foreign_key_list (ignored INTEGER)")
	if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "reserved for constraint metadata") {
		t.Fatalf("unexpected result with PRAGMA shadowing: %v", err)
	}
}
