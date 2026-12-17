package main

import (
	"slices"
	"testing"
)

func TestMariaDBDeclaredConstraintsKeepExactQuotedBodies(t *testing.T) {
	ddl := `CREATE TABLE "inventory (test)" (
  "quantity" int DEFAULT 'expression CHECK (test, x)',
  "code" varchar(14) NOT NULL,
  PRIMARY KEY ("quantity", "code"),
  UNIQUE KEY "unique ""code" ("code"(3)),
  CONSTRAINT "parent, link" FOREIGN KEY ("quantity", "code") REFERENCES "db"."parent (test)" ("q", "c") ON UPDATE CASCADE,
  CONSTRAINT "valid" CHECK ("quantity" > 0 AND "code" <> '(x, y)')
) ENGINE=InnoDB`
	actual, complete := mysqlDeclaredConstraints(ddl, true, false)
	expected := []constraintRow{
		{"PRIMARY", "Primary key", `PRIMARY KEY ("quantity", "code")`},
		{`unique "code`, "Unique", `UNIQUE KEY "unique ""code" ("code"(3))`},
		{"parent, link", "Foreign key", `FOREIGN KEY ("quantity", "code") REFERENCES "db"."parent (test)" ("q", "c") ON UPDATE CASCADE`},
		{"valid", "Check", `CHECK ("quantity" > 0 AND "code" <> '(x, y)')`},
	}
	if !complete || !slices.Equal(actual, expected) {
		t.Fatalf("declared constraints = %+v, complete = %t", actual, complete)
	}
}

func TestMariaDBDeclaredConstraintsMarkUnidentifiedInlineCheck(t *testing.T) {
	constraints, complete := mysqlDeclaredConstraints("CREATE TABLE `items` (`id` int CHECK (`id` > 0), PRIMARY KEY (`id`))", false, true)
	if complete || len(constraints) != 1 || constraints[0].name != "PRIMARY" {
		t.Fatalf("declared constraints = %+v, complete = %t", constraints, complete)
	}
}
