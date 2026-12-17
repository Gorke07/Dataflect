package main

import (
	"context"
	"crypto/rand"
	"encoding/json"
	"reflect"
	"strings"
	"testing"
)

func TestNativeMySQLReviewRequestValidation(t *testing.T) {
	dev, production := "development", "production"
	validDigest := strings.Repeat("a1", 32)
	for _, tc := range []struct {
		name    string
		req     request
		message string
	}{
		{"native check without review", request{Operation: "check-row-edits"}, "Development or Staging"},
		{"production", request{Operation: "plan", Source: source{Engine: "mysql"}, NativeReview: &production}, "Development or Staging"},
		{"wrong engine", request{Operation: "plan", Source: source{Engine: "postgres"}, NativeReview: &dev}, "Development or Staging"},
		{"wrong operation", request{Operation: "query", Source: source{Engine: "mysql"}, NativeReview: &dev}, "only for staged edits"},
		{"writable check", request{Operation: "check-row-edits", Source: source{Engine: "mysql"}, NativeReview: &dev}, "read-only"},
		{"readonly plan", request{Operation: "plan", Source: source{Engine: "mysql", ReadOnly: true}, NativeReview: &dev}, "allows reviewed writes"},
		{"apply no digest", request{Operation: "apply", Source: source{Engine: "mysql"}, NativeReview: &dev}, "Review the staged"},
		{"apply malformed digest", request{Operation: "apply", Source: source{Engine: "mysql"}, NativeReview: &dev, ReviewedChangeDigest: strings.Repeat("z", 64)}, "Review the staged"},
		{"apply uppercase digest", request{Operation: "apply", Source: source{Engine: "mysql"}, NativeReview: &dev, ReviewedChangeDigest: strings.ToUpper(validDigest)}, "Review the staged"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			_, err := execute(context.Background(), tc.req)
			if err == nil || !strings.Contains(err.Error(), tc.message) {
				t.Fatalf("error=%v, want %q before connecting", err, tc.message)
			}
		})
	}
	valid := request{Operation: "apply", Source: source{Engine: "mysql"}, NativeReview: &dev, ReviewedChangeDigest: validDigest}
	if err := validateMySQLNativeReview(valid); err != nil {
		t.Fatal(err)
	}
}

func TestNativeMySQLSchemaFingerprintIgnoresOnlyCurrentCounter(t *testing.T) {
	const base = "CREATE TABLE `t` (\n  `id` bigint NOT NULL AUTO_INCREMENT,\n  `name` varchar(60) DEFAULT 'b AUTO_INCREMENT=92',\n  PRIMARY KEY (`id`)\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COMMENT='literal ) AUTO_INCREMENT=86'"
	for _, counter := range []string{"", " AUTO_INCREMENT=892", " AUTO_INCREMENT=18446744073709551615"} {
		ddl := strings.Replace(base, "ENGINE=InnoDB", "ENGINE=InnoDB"+counter, 1)
		got, ok := mysqlSchemaWithoutAutoIncrement(ddl, false, true)
		if !ok || got != base {
			t.Fatalf("schema=%q, valid=%v", got, ok)
		}
	}
	const changed = "CREATE TABLE `t` (`id` bigint) ENGINE=MyISAM"
	if got, ok := mysqlSchemaWithoutAutoIncrement(changed, false, true); !ok || got == base {
		t.Fatalf("changed schema=%q valid=%v", got, ok)
	}
	for _, malformed := range []string{"CREATE TABLE `t`", "CREATE TABLE `t` (`id` bigint) ENGINE=InnoDB AUTO_INCREMENT=", "CREATE TABLE `t` ((`id` bigint)"} {
		if _, ok := mysqlSchemaWithoutAutoIncrement(malformed, false, true); ok {
			t.Fatalf("accepted malformed DDL %q", malformed)
		}
	}
}

func TestNativeMySQLReviewUsesSameTypedExactKeysInStatementAndGuard(t *testing.T) {
	original := map[string]value{
		"unsigned_pk": {Kind: "text", Text: "18446744073709551615"},
		"float_pk":    {Kind: "text", Text: "0.1"},
		"number_pk":   {Kind: "text", Text: "9999999999999999.123400"},
		"label":       {Kind: "text", Text: "old"},
	}
	keys := []column{
		{Name: "unsigned_pk", Type: "bigint unsigned", Primary: 1},
		{Name: "float_pk", Type: "float", Primary: 2},
		{Name: "number_pk", Type: "decimal(24,6)", Primary: 3},
	}
	columns := map[string]column{"label": {Name: "label", Type: "text"}}
	statement, err := planUpdate("mysql", "`mydb`.`t`", keys, columns, change{
		Column: "label", Original: original, Replacement: value{Kind: "text", Text: "a ' ?"},
	}, true)
	if err != nil {
		t.Fatal(err)
	}
	want := []any{uint64(18446744073709551615), float64(float32(0.1)), "9999999999999999.123400"}
	if !reflect.DeepEqual(statement.Args[1:4], want) || !reflect.DeepEqual(statement.Guard.Args, want) {
		t.Fatalf("args=%#v guard=%#v", statement.Args, statement.Guard)
	}
	wantWhere := " WHERE `unsigned_pk` = ? AND `float_pk` = ? AND `number_pk` = CAST(? AS DECIMAL(65,4))"
	if !strings.HasSuffix(statement.SQL, wantWhere+" AND `label` <=> ?") ||
		!strings.HasSuffix(statement.Guard.SQL, wantWhere+" FOR UPDATE") {
		t.Fatalf("statement=%q guard=%q", statement.SQL, statement.Guard.SQL)
	}
	encoded, err := json.Marshal(statement.Guard.Args)
	if err != nil || !strings.HasPrefix(string(encoded), "[18446744073709551615,") {
		t.Fatalf("exact wire key args=%s error=%v", encoded, err)
	}
}

func TestLiveNativeMySQLReviewRevalidatesSchemaAndTriggers(t *testing.T) {
	ctx := context.Background()
	source := catalogFixture(t, "mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD")
	db := catalogConnection(t, source)
	item := object{Schema: source.Database, Name: "native_review_" + strings.ToLower(rand.Text()), Kind: "table"}
	table := qualified("mysql", item)
	catalogExec(t, db, "CREATE TABLE "+table+" (id BIGINT UNSIGNED AUTO_INCREMENT PRIMARY KEY, label TEXT NOT NULL) ENGINE=InnoDB")
	t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+table) })
	catalogExec(t, db, "INSERT INTO "+table+" (label) VALUES ('original')")

	environment := "development"
	req := request{Operation: "plan", Source: source, Object: item, NativeReview: &environment, Changes: []change{{
		Kind: "update", Column: "label", Original: map[string]value{
			"id": {Kind: "text", Text: "1"}, "label": {Kind: "text", Text: "original"},
		}, Replacement: value{Kind: "text", Text: "reviewed"},
	}}}
	eligibility := req
	eligibility.Operation, eligibility.Source.ReadOnly, eligibility.Changes = "check-row-edits", true, nil
	checked := assertExecute(t, eligibility)
	if !checked.Editable || checked.HasPrimaryKey == nil || !*checked.HasPrimaryKey {
		t.Fatalf("invalid eligibility result: %+v", checked)
	}

	plan := assertExecute(t, req)
	apply := req
	apply.Operation, apply.ReviewedChangeDigest = "apply", plan.ChangeDigest
	if len(plan.Updates) != 1 || !reflect.DeepEqual(plan.Updates[0].Guard.KeyColumns, []string{"id"}) {
		t.Fatalf("invalid native plan: %+v", plan.Updates)
	}
	// A mutable auto-increment counter does not change the selected schema.
	catalogExec(t, db, "INSERT INTO "+table+" (label) VALUES ('another')")
	afterInsert := assertExecute(t, req)
	if afterInsert.ChangeDigest != plan.ChangeDigest {
		t.Fatal("a concurrent insert invalidated the schema receipt")
	}
	assertExecute(t, apply)

	req.Changes[0].Original["label"] = value{Kind: "text", Text: "reviewed"}
	req.Changes[0].Replacement = value{Kind: "text", Text: "never"}
	plan = assertExecute(t, req)
	apply.ReviewedChangeDigest = plan.ChangeDigest
	catalogExec(t, db, "ALTER TABLE "+table+" ADD COLUMN different INTEGER NOT NULL DEFAULT 0")
	_, err := execute(ctx, apply)
	if err == nil || !strings.Contains(err.Error(), "plan changed") {
		t.Fatalf("changed definition must invalidate reviewed receipt: %v", err)
	}
	var current string
	if err := db.QueryRowContext(ctx, "SELECT label FROM "+table+" WHERE id=1").Scan(&current); err != nil || current != "reviewed" {
		t.Fatalf("unexpected value %q error=%v", current, err)
	}
	trigger := quote("mysql", item.Schema) + "." + quote("mysql", item.Name+"_tr")
	catalogExec(t, db, "CREATE TRIGGER "+trigger+" BEFORE UPDATE ON "+table+" FOR EACH ROW SET NEW.different = 5")
	for _, blocked := range []request{eligibility, req, apply} {
		_, err := execute(ctx, blocked)
		if err == nil || !strings.Contains(err.Error(), "tables with triggers") {
			t.Fatalf("%s accepted a table with a trigger: %v", blocked.Operation, err)
		}
	}
}
