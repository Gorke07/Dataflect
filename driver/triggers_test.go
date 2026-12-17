package main

import (
	"context"
	"crypto/rand"
	"fmt"
	"slices"
	"strings"
	"testing"
)

var triggerHeaders = []string{"Trigger", "Timing", "Events", "Status"}

func TestSQLiteTriggersMetadataAndDefinitions(t *testing.T) {
	const quotedDDL = `CREATE TRIGGER "Changed ""memo""" AFTER UPDATE OF memo ON orders BEGIN SELECT 'full body'; END`
	db, req := newSQLiteCheckFixture(t, `CREATE TABLE orders (id INTEGER PRIMARY KEY, memo TEXT);
		CREATE TABLE unrelated (id INTEGER);
		CREATE VIEW order_view AS SELECT * FROM orders;
		CREATE TRIGGER default_before INSERT ON orders BEGIN SELECT 2; END;
		CREATE TRIGGER view_replace INSTEAD OF DELETE ON order_view BEGIN SELECT 3; END;
		CREATE TRIGGER foreign_trigger AFTER UPDATE ON unrelated BEGIN SELECT 4; END;`+quotedDDL)
	req.Operation, req.Object = "triggers", object{Name: "orders", Kind: "table"}
	report := readTriggerFixture(t, req)
	if len(report) != 2 {
		t.Fatalf("wrong SQLite trigger scope: %+v", report)
	}
	triggerRow(t, report[`Changed "memo"`], "AFTER", "UPDATE", "")
	triggerRow(t, report["default_before"], "BEFORE", "INSERT", "")
	req.Object = object{Name: "order_view", Kind: "view"}
	triggerRow(t, readTriggerFixture(t, req)["view_replace"], "INSTEAD OF", "DELETE", "")

	req.Operation, req.Object = "trigger-definition", object{Name: "orders", Kind: "table"}
	name := `Changed "memo"`
	req.TriggerName = &name
	if got := assertExecute(t, req).Definition; got != quotedDDL {
		t.Fatalf("SQLite did not return the exact stored definition: %q", got)
	}
	for _, invalid := range []string{"foreign_trigger", `changed "memo"`, "missing"} {
		name = invalid
		if got, err := execute(context.Background(), req); err == nil || got.Definition != "" {
			t.Fatalf("SQLite returned a cross-object or stale trigger: %+v (%v)", got, err)
		}
	}
	catalogExec(t, db, "CREATE TRIGGER oversized AFTER INSERT ON orders BEGIN SELECT '"+strings.Repeat("é", triggerDefinitionLimit/2)+"'; END")
	name = "oversized"
	if got, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "16 KiB") || got.Definition != "" {
		t.Fatalf("SQLite returned an oversized trigger: %+v (%v)", got, err)
	}
}

func TestSQLiteTriggersCapAndConservativePrefix(t *testing.T) {
	db, req := newSQLiteCheckFixture(t, "CREATE TABLE records (id INTEGER)")
	for n := 0; n <= triggerLimit; n++ {
		catalogExec(t, db, fmt.Sprintf("CREATE TRIGGER t%03d AFTER INSERT ON records BEGIN SELECT 1; END", n))
	}
	req.Operation, req.Object = "triggers", object{Name: "records", Kind: "table"}
	got := assertExecute(t, req).Grid
	if len(got.Rows) != triggerLimit || !got.MoreRows || got.Rows[0][0].Text != "t000" || got.Rows[99][0].Text != "t099" {
		t.Fatalf("SQLite trigger ordering or cap is wrong: %+v", got)
	}
	for _, c := range []struct{ sql, timing, event string }{
		{`CREATE /* comment */ TRIGGER IF NOT EXISTS main.[with spaces] BEFORE UPDATE OF memo`, "BEFORE", "UPDATE"},
		{`CREATE TRIGGER "AFTER" DELETE ON t`, "BEFORE", "DELETE"},
		{`CREATE TRIGGER "truncated`, "", ""},
		{`CREATE TRIGGER x INSTEAD OF`, "", ""},
		{`CREATE TRIGGER x /* truncated comment`, "", ""},
	} {
		if timing, event := sqliteTriggerTiming(c.sql); timing != c.timing || event != c.event {
			t.Errorf("%q: got %q, %q", c.sql, timing, event)
		}
	}
}

func TestLivePostgresTriggers(t *testing.T) {
	config := catalogFixture(t, "postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD")
	db := catalogConnection(t, config)
	schema := "cy_triggers_" + strings.ToLower(rand.Text())
	catalogExec(t, db, "CREATE SCHEMA "+schema)
	t.Cleanup(func() { catalogExec(t, db, "DROP SCHEMA "+schema+" CASCADE") })
	records, other, callback := schema+".records", schema+".other", schema+".noop"
	catalogExec(t, db,
		"CREATE TABLE "+records+" (id INTEGER PRIMARY KEY)",
		"CREATE TABLE "+other+" (id INTEGER REFERENCES "+records+"(id))",
		"CREATE FUNCTION "+callback+"() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$",
		`CREATE TRIGGER "Exact Trigger" BEFORE INSERT OR UPDATE OR DELETE ON `+records+" FOR EACH ROW EXECUTE FUNCTION "+callback+"()",
		`ALTER TABLE `+records+` DISABLE TRIGGER "Exact Trigger"`,
		"CREATE TRIGGER replica_trigger AFTER TRUNCATE ON "+records+" FOR EACH STATEMENT EXECUTE FUNCTION "+callback+"()",
		"ALTER TABLE "+records+" ENABLE REPLICA TRIGGER replica_trigger",
		"CREATE TRIGGER unrelated_trigger AFTER UPDATE ON "+other+" FOR EACH ROW EXECUTE FUNCTION "+callback+"()",
		"CREATE VIEW "+schema+".record_view AS SELECT * FROM "+records,
		"CREATE TRIGGER view_trigger INSTEAD OF INSERT ON "+schema+".record_view FOR EACH ROW EXECUTE FUNCTION "+callback+"()")

	req := request{Source: config, Operation: "triggers", Object: object{Schema: schema, Name: "records", Kind: "table"}}
	report := readTriggerFixture(t, req)
	if len(report) != 2 {
		t.Fatalf("included other-table or internal foreign-key trigger: %+v", report)
	}
	triggerRow(t, report["Exact Trigger"], "BEFORE", "INSERT, UPDATE, DELETE", "Disabled")
	triggerRow(t, report["replica_trigger"], "AFTER", "TRUNCATE", "Replica only")
	view := req
	view.Object.Name, view.Object.Kind = "record_view", "view"
	triggerRow(t, readTriggerFixture(t, view)["view_trigger"], "INSTEAD OF", "INSERT", "Enabled (origin/local)")

	req.Operation = "trigger-definition"
	name := "Exact Trigger"
	req.TriggerName = &name
	if ddl := assertExecute(t, req).Definition; !strings.Contains(ddl, `"Exact Trigger"`) || !strings.Contains(ddl, records) {
		t.Fatalf("missing PostgreSQL scope in definition: %q", ddl)
	}
	for _, invalid := range []string{"exact trigger", "unrelated_trigger"} {
		name = invalid
		if got, err := execute(context.Background(), req); err == nil || got.Definition != "" {
			t.Fatalf("PostgreSQL returned a cross-object or stale trigger: %+v (%v)", got, err)
		}
	}
}

func TestLiveMySQLTriggers(t *testing.T) {
	config := catalogFixture(t, "mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD")
	db := catalogConnection(t, config)
	prefix := "cy_trigs_" + strings.ToLower(rand.Text())
	item := object{Schema: config.Database, Name: prefix + "_table", Kind: "table"}
	other := object{Schema: config.Database, Name: prefix + "_other", Kind: "table"}
	identifier := func(name string) string { return quote("mysql", config.Database) + "." + quote("mysql", name) }
	target, unrelated := qualified("mysql", item), qualified("mysql", other)
	catalogExec(t, db, "CREATE TABLE "+target+" (id INTEGER)")
	t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+target) })
	catalogExec(t, db, "CREATE TABLE "+unrelated+" (id INTEGER)")
	t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+unrelated) })
	trigger, elsewhere := prefix+"_Exact`name", prefix+"_elsewhere"
	catalogExec(t, db,
		"CREATE TRIGGER "+identifier(trigger)+" BEFORE UPDATE ON "+target+" FOR EACH ROW SET NEW.id = OLD.id + 1",
		"CREATE TRIGGER "+identifier(elsewhere)+" BEFORE INSERT ON "+unrelated+" FOR EACH ROW SET NEW.id = 42")
	req := request{Source: config, Operation: "triggers", Object: item}
	report := readTriggerFixture(t, req)
	if len(report) != 1 {
		t.Fatalf("MySQL trigger scope leaked other tables: %+v", report)
	}
	triggerRow(t, report[trigger], "BEFORE", "UPDATE", "")
	req.Operation, req.TriggerName = "trigger-definition", &trigger
	if ddl := assertExecute(t, req).Definition; !strings.Contains(ddl, quote("mysql", trigger)) || !strings.Contains(ddl, "SET NEW.id = OLD.id + 1") {
		t.Fatalf("MySQL did not return the scoped original definition: %q", ddl)
	}
	for _, invalid := range []string{strings.ToLower(trigger), elsewhere} {
		req.TriggerName = &invalid
		if got, err := execute(context.Background(), req); err == nil || got.Definition != "" {
			t.Fatalf("MySQL returned a cross-object or stale trigger: %+v (%v)", got, err)
		}
	}
}

func readTriggerFixture(t *testing.T, req request) map[string][]value {
	t.Helper()
	grid := assertExecute(t, req).Grid
	if grid == nil || !slices.Equal(grid.Columns, triggerHeaders) || grid.Rows == nil || grid.MoreRows || grid.HiddenColumns != 0 {
		t.Fatalf("unexpected trigger report: %+v", grid)
	}
	result := make(map[string][]value, len(grid.Rows))
	for _, row := range grid.Rows {
		result[row[0].Text] = row
	}
	return result
}

func triggerRow(t *testing.T, row []value, timing, events, status string) {
	t.Helper()
	if len(row) != len(triggerHeaders) || row[1].Text != timing || row[2].Text != events || row[3].Text != status ||
		(status == "" && row[3].Kind != "null") {
		t.Fatalf("unexpected trigger row: %+v", row)
	}
}
