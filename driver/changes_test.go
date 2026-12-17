package main

import (
	"context"
	"crypto/rand"
	"database/sql"
	"encoding/hex"
	"path/filepath"
	"strings"
	"testing"
)

func TestSQLiteStagedInsertDeleteAndCaseOnlyConflict(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "staged.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec(`CREATE TABLE items (id INTEGER PRIMARY KEY, note TEXT COLLATE NOCASE NOT NULL DEFAULT 'Mixed',
		amount INTEGER, generated TEXT AS (upper(note)) STORED);`); err != nil {
		t.Fatal(err)
	}
	req := request{Source: source{Engine: "sqlite", Path: path}, Object: object{Name: "items", Kind: "table"}}
	req.Changes = []change{{Kind: "insert"}}
	plan, insert := reviewMutation(t, req)
	if update := plan.Updates[0]; !strings.Contains(update.SQL, "DEFAULT VALUES") || update.Args == nil || len(update.Args) != 0 {
		t.Fatalf("unexpected defaults-only plan: %+v", update)
	}
	unreviewed := insert
	unreviewed.ReviewedChangeDigest = ""
	if result, err := execute(context.Background(), unreviewed); err == nil || result.ChangeOutcomeUnknown || !strings.Contains(err.Error(), "Review") {
		t.Fatalf("missing review got response %+v and error %v", result, err)
	}
	assertExecute(t, insert)

	loaded := req
	loaded.Operation = "data"
	original := fullMutationRow(t, loaded)
	if original["note"].Text != "Mixed" || original["amount"].Kind != "null" || original["generated"].Text != "MIXED" {
		t.Fatalf("unexpected default row: %+v", original)
	}
	req.Changes = []change{{Kind: "insert", Values: map[string]value{"note": {Kind: "text", Text: "pending"}}}, {Kind: "delete", Original: original}}
	plan, batch := reviewMutation(t, req)
	if guard := plan.Updates[1].Guard; guard == nil || len(guard.Original) != 4 || !strings.HasPrefix(guard.SQL, "SELECT *") {
		t.Fatalf("delete plan contains no complete guard: %+v", plan)
	}
	if _, err := db.Exec("UPDATE items SET note='mIXED' WHERE id=1"); err != nil {
		t.Fatal(err)
	}
	if result, err := execute(context.Background(), batch); err == nil || result.ChangeOutcomeUnknown || !strings.Contains(err.Error(), "rolled back") {
		t.Fatalf("case-sensitive conflict got response %+v and error %v", result, err)
	}
	after := fullMutationRow(t, loaded)
	if after["note"].Text != "mIXED" {
		t.Fatalf("unexpected row after failed batch: %+v", after)
	}
	req.Changes = []change{{Kind: "delete", Original: after}}
	_, deletion := reviewMutation(t, req)
	assertExecute(t, deletion)
	if grid := assertExecute(t, loaded).Grid; len(grid.Rows) != 0 {
		t.Fatalf("reviewed delete left rows: %+v", grid.Rows)
	}

	req.Changes = []change{{Kind: "insert", Values: map[string]value{"note": {Kind: "text", Text: "reviewed"}}}}
	_, insert = reviewMutation(t, req)
	if _, err := db.Exec("ALTER TABLE items ADD COLUMN later TEXT DEFAULT 'after review'"); err != nil {
		t.Fatal(err)
	}
	if result, err := execute(context.Background(), insert); err == nil || result.ChangeOutcomeUnknown || !strings.Contains(err.Error(), "changed after review") {
		t.Fatalf("schema drift got response %+v and error %v", result, err)
	}
}

func TestSQLiteStagedMutationRequiresExactScalarSnapshots(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "snapshot.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec(`CREATE TABLE items (id TEXT PRIMARY KEY, note TEXT NOT NULL, calc TEXT AS (upper(note)));
		INSERT INTO items (id,note) VALUES (NULL,'text');`); err != nil {
		t.Fatal(err)
	}
	req := request{Source: source{Engine: "sqlite", Path: path}, Object: object{Name: "items", Kind: "table"}, Operation: "data"}
	original := fullMutationRow(t, req)
	req.Operation = "plan"
	for _, tc := range []struct {
		edit    change
		message string
	}{
		{change{Kind: "delete", Original: original}, "primary key"},
		{change{Kind: "delete", Original: map[string]value{"id": {Kind: "text", Text: "key"}}}, "every column"},
		{change{Kind: "delete", Original: map[string]value{"id": {Kind: "text", Text: "key"}, "note": {Kind: "text"}, "unexpected": {Kind: "text"}}}, "every column"},
		{change{Kind: "delete", Original: map[string]value{"id": {Kind: "text", Text: "key"}, "note": {Kind: "truncated"}, "calc": {Kind: "text"}}}, "truncated"},
		{change{Kind: "insert", Values: map[string]value{"note": {Kind: "null"}}}, "requires a value"},
		{change{Kind: "insert", Values: map[string]value{"id": {Kind: "null"}}}, "primary key"},
		{change{Kind: "insert", Values: map[string]value{"note": {Kind: "text", Text: "bad\x00value"}}}, "NUL"},
		{change{Kind: "insert", Values: map[string]value{"calc": {Kind: "text", Text: "generated"}}}, "generated"},
		{change{Kind: "insert", Values: map[string]value{"unknown": {Kind: "text"}}}, "unknown column"},
	} {
		req.Changes = []change{tc.edit}
		if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), tc.message) {
			t.Errorf("edit %+v got %v, want %q", tc.edit, err, tc.message)
		}
	}
}

func TestSQLiteBulkDeleteRejectsOverlapsAndRollsBackAStaleSecondRow(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "composite.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec(`CREATE TABLE items (
		region TEXT NOT NULL, id INTEGER NOT NULL, note TEXT NOT NULL, amount INTEGER NOT NULL,
		PRIMARY KEY (region, id)
	);
	INSERT INTO items VALUES ('north', 7, 'first', 11), ('south', 7, 'second', 12), ('north', 8, 'untouched', 13);`); err != nil {
		t.Fatal(err)
	}
	req := request{Source: source{Engine: "sqlite", Path: path}, Object: object{Name: "items", Kind: "table"}, Operation: "plan"}
	load := func(region string) map[string]value {
		t.Helper()
		return fullMutationRow(t, request{Source: req.Source, Object: req.Object, Operation: "data", Filters: []filter{
			{Column: "region", Operator: "equals", Term: region}, {Column: "id", Operator: "equals", Term: "7"},
		}})
	}
	first := load("north")
	second := load("south")
	deleteFirst := change{Kind: "delete", Original: first}
	deleteSecond := change{Kind: "delete", Original: second}
	updateFirst := change{Column: "note", Original: first, Replacement: value{Kind: "text", Text: "new note"}}
	aliasedFirst := make(map[string]value, len(first))
	for name, cell := range first {
		aliasedFirst[name] = cell
	}
	aliasedFirst["id"] = value{Kind: "text", Text: " 007 "}
	for _, batch := range [][]change{
		{deleteFirst, deleteFirst},
		{deleteFirst, {Kind: "delete", Original: aliasedFirst}},
		{deleteFirst, updateFirst},
		{updateFirst, deleteFirst},
	} {
		req.Changes = batch
		result, err := execute(context.Background(), req)
		if err == nil || !strings.Contains(err.Error(), "same primary key") || len(result.Updates) != 0 || result.ChangeDigest != "" {
			t.Fatalf("overlapping batch returned a plan: %+v (%v)", result, err)
		}
	}
	req.Changes = []change{updateFirst, {Kind: "update", Column: "amount", Original: first, Replacement: value{Kind: "text", Text: "21"}}}
	reviewMutation(t, req)
	req.Changes = []change{deleteFirst, {Kind: "insert", Values: first}}
	reviewMutation(t, req)

	req.Changes = []change{deleteFirst, deleteSecond}
	_, apply := reviewMutation(t, req)
	if _, err := db.Exec("UPDATE items SET note = 'modified' WHERE region = 'south' AND id = 7"); err != nil {
		t.Fatal(err)
	}
	if result, err := execute(context.Background(), apply); err == nil || result.ChangeOutcomeUnknown || !strings.Contains(err.Error(), "rolled back") {
		t.Fatalf("stale second delete did not roll back: %+v (%v)", result, err)
	}
	if load("north")["note"].Text != "first" || load("south")["note"].Text != "modified" {
		t.Fatal("rollback failed to restore the first row or overwrote the newer second row")
	}
	req.Changes[1].Original = load("south")
	_, apply = reviewMutation(t, req)
	assertExecute(t, apply)
	rows := assertExecute(t, request{Source: req.Source, Object: req.Object, Operation: "data"}).Grid.Rows
	if len(rows) != 1 || rows[0][0].Text != "north" || rows[0][1].Text != "8" {
		t.Fatalf("successful distinct deletes left unexpected rows: %+v", rows)
	}
}

func TestSQLiteBulkUpdateGuardsDistinctCompositeRowsAtomically(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "bulk-update.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec(`CREATE TABLE items (
		region TEXT NOT NULL, id INTEGER NOT NULL, quantity INTEGER NOT NULL, note TEXT,
		PRIMARY KEY (region, id)
	);
	INSERT INTO items VALUES ('north', 7, 10, 'first'), ('south', 7, 20, 'second'), ('north', 8, 30, NULL);
	CREATE TABLE recorded_updates (region TEXT, id INTEGER);
	CREATE TRIGGER track_quantity AFTER UPDATE OF quantity ON items WHEN NEW.quantity = 99
	BEGIN
		INSERT INTO recorded_updates VALUES (NEW.region, NEW.id);
	END;`); err != nil {
		t.Fatal(err)
	}
	req := request{Source: source{Engine: "sqlite", Path: path}, Object: object{Name: "items", Kind: "table"}, Operation: "plan"}
	load := func(region, id string) map[string]value {
		t.Helper()
		return fullMutationRow(t, request{Source: req.Source, Object: req.Object, Operation: "data", Filters: []filter{
			{Column: "region", Operator: "equals", Term: region}, {Column: "id", Operator: "equals", Term: id},
		}})
	}
	edit := func(row map[string]value) change {
		return change{Kind: "update", Column: "quantity", Original: row, Replacement: value{Kind: "text", Text: "99"}}
	}
	first, second := load("north", "7"), load("south", "7")
	aliasedFirst := load("north", "7")
	aliasedFirst["id"] = value{Kind: "text", Text: " 007 "}
	req.Changes = []change{edit(first), edit(aliasedFirst)}
	if result, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "more than once") || len(result.Updates) != 0 {
		t.Fatalf("equivalent key and column returned a plan: %+v (%v)", result, err)
	}
	req.Changes[1].Kind = ""
	if _, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "more than once") {
		t.Fatalf("legacy spelling bypassed duplicate cell detection: %v", err)
	}
	invalid := edit(first)
	invalid.Replacement = value{Kind: "null"}
	req.Changes = []change{invalid}
	if result, err := execute(context.Background(), req); err == nil || !strings.Contains(err.Error(), "requires a value") || len(result.Updates) != 0 {
		t.Fatalf("NULL into a required column returned a plan: %+v (%v)", result, err)
	}
	invalid.Column = "note"
	req.Changes = []change{edit(first), invalid}
	reviewMutation(t, req) // NULL remains valid on a nullable column, alongside an independent cell update.

	req.Changes = []change{edit(first), edit(second)}
	plan, apply := reviewMutation(t, req)
	for index, statement := range plan.Updates {
		guard := statement.Guard
		row := req.Changes[index].Original
		if guard == nil || len(guard.Original) != 3 || guard.Original["region"] != row["region"] || guard.Original["id"] != row["id"] ||
			guard.Original["quantity"] != row["quantity"] || strings.Contains(guard.SQL, "note") || len(guard.Args) != 2 ||
			guard.Args[0] != row["region"].Text || guard.Args[1] != int64(7) {
			t.Fatalf("update %d has an unexpected guard: %+v", index, guard)
		}
	}
	if _, err := db.Exec("UPDATE items SET note = 'changed elsewhere' WHERE region = 'north' AND id = 7; UPDATE items SET quantity = 21 WHERE region = 'south' AND id = 7"); err != nil {
		t.Fatal(err)
	}
	check := func(north, south string, recorded int) {
		t.Helper()
		first, second := load("north", "7"), load("south", "7")
		if first["quantity"].Text != north || second["quantity"].Text != south || first["note"].Text != "changed elsewhere" || load("north", "8")["quantity"].Text != "30" {
			t.Fatalf("unexpected values after apply: %v, %v", first, second)
		}
		var count int
		if err := db.QueryRow("SELECT COUNT(*) FROM recorded_updates").Scan(&count); err != nil || count != recorded {
			t.Fatalf("expected %d committed trigger entries, got %d (%v)", recorded, count, err)
		}
	}
	if result, err := execute(context.Background(), apply); err == nil || result.ChangeOutcomeUnknown || !strings.Contains(err.Error(), "rolled back") {
		t.Fatalf("stale second update did not roll back: %+v (%v)", result, err)
	}
	check("10", "21", 0)
	req.Changes[1] = edit(load("south", "7"))
	_, apply = reviewMutation(t, req)
	assertExecute(t, apply)
	check("99", "99", 2)
	if _, err := execute(context.Background(), apply); err == nil || !strings.Contains(err.Error(), "rolled back") {
		t.Fatalf("successful reviewed batch was replayed: %v", err)
	}
	check("99", "99", 2)
}

func TestSQLiteStagedCommitErrorMarksUnknownOutcome(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "deferred.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec(`CREATE TABLE parent (id INTEGER PRIMARY KEY);
		CREATE TABLE child(id INTEGER PRIMARY KEY, parent_id INTEGER NOT NULL,
		FOREIGN KEY(parent_id) REFERENCES parent(id) DEFERRABLE INITIALLY DEFERRED);`); err != nil {
		t.Fatal(err)
	}
	req := request{
		Source: source{Engine: "sqlite", Path: path}, Object: object{Name: "child", Kind: "table"},
		Changes: []change{{Kind: "insert", Values: map[string]value{"parent_id": {Kind: "text", Text: "10"}}}},
	}
	_, apply := reviewMutation(t, req)
	result, err := execute(context.Background(), apply)
	if err == nil || !result.ChangeOutcomeUnknown || !strings.Contains(err.Error(), "did not confirm commit") {
		t.Fatalf("deferred FK commit result %+v, error %v", result, err)
	}
	var count int
	if err := db.QueryRow("SELECT COUNT(*) FROM child").Scan(&count); err != nil || count != 0 {
		t.Fatalf("deferred constraint persisted rows: %d, %v", count, err)
	}
}

func TestServerStagedInsertDelete(t *testing.T) {
	for _, fixture := range []struct{ engine, port string }{
		{"postgres", "DATAFLECT_DB_TEST_POSTGRES_PORT"},
		{"mysql", "DATAFLECT_DB_TEST_MYSQL_PORT"},
	} {
		t.Run(fixture.engine, func(t *testing.T) {
			config := tlsFixture(t, fixture.engine, fixture.port)
			db, err := connect(config, "objects")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			item := object{Schema: config.Database, Name: "staged_" + strings.ToLower(rand.Text()), Kind: "table"}
			definition := " (id BIGINT AUTO_INCREMENT PRIMARY KEY, note VARCHAR(40) COLLATE utf8mb4_general_ci DEFAULT 'Mixed', count INT) ENGINE=InnoDB"
			if fixture.engine == "postgres" {
				item.Schema = "public"
				definition = " (id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY, note TEXT DEFAULT 'Mixed', count INT)"
			}
			table := qualified(config.Engine, item)
			if _, err := db.Exec("CREATE TABLE " + table + definition); err != nil {
				t.Fatal(err)
			}
			defer func() {
				if _, err := db.Exec("DROP TABLE " + table); err != nil {
					t.Error(err)
				}
			}()
			req := request{Source: config, Object: item, Changes: []change{{Kind: "insert"}}}
			_, insert := reviewMutation(t, req)
			assertExecute(t, insert)
			loaded := req
			loaded.Operation = "data"
			before := fullMutationRow(t, loaded)
			if before["note"].Text != "Mixed" || before["count"].Kind != "null" {
				t.Fatalf("inserted defaults differ: %+v", before)
			}
			req.Changes = []change{{Kind: "delete", Original: before}}
			plan, deletion := reviewMutation(t, req)
			if !strings.HasSuffix(plan.Updates[0].Guard.SQL, " FOR UPDATE") {
				t.Fatalf("delete did not lock the reviewed row: %+v", plan)
			}
			if _, err := db.Exec("UPDATE " + table + " SET note='mIXED'"); err != nil {
				t.Fatal(err)
			}
			if result, err := execute(context.Background(), deletion); err == nil || result.ChangeOutcomeUnknown || !strings.Contains(err.Error(), "rolled back") {
				t.Fatalf("changed row got response %+v and error %v", result, err)
			}
			req.Changes[0].Original = fullMutationRow(t, loaded)
			_, deletion = reviewMutation(t, req)
			assertExecute(t, deletion)
			if grid := assertExecute(t, loaded).Grid; len(grid.Rows) != 0 {
				t.Fatalf("delete left rows: %+v", grid)
			}
		})
	}
}

func TestStagedUpdatesCheckOnlyPrimaryKeyAndEditedCell(t *testing.T) {
	for _, fixture := range []struct{ engine, port string }{
		{"sqlite", ""},
		{"postgres", "DATAFLECT_DB_TEST_POSTGRES_PORT"},
		{"mysql", "DATAFLECT_DB_TEST_MYSQL_PORT"},
	} {
		t.Run(fixture.engine, func(t *testing.T) {
			item := object{Name: "update_guard_" + strings.ToLower(rand.Text()), Kind: "table"}
			config := source{Engine: fixture.engine}
			definition := " (id TEXT PRIMARY KEY COLLATE NOCASE, note TEXT COLLATE NOCASE, amount INTEGER, payload BLOB)"
			binary := "X'00ff'"
			if fixture.engine == "sqlite" {
				dir := t.TempDir()
				t.Chdir(dir)
				config.Path = filepath.Join(dir, "staged.db")
			} else {
				config = tlsFixture(t, fixture.engine, fixture.port)
				item.Schema = config.Database
				if fixture.engine == "postgres" {
					item.Schema = "public"
					definition = " (id TEXT PRIMARY KEY, note TEXT, amount INTEGER, payload BYTEA)"
					binary = "decode('00ff','hex')"
				} else {
					definition = " (id VARCHAR(40) COLLATE utf8mb4_general_ci PRIMARY KEY, note VARCHAR(40) COLLATE utf8mb4_general_ci, amount INTEGER, payload BLOB) ENGINE=InnoDB"
				}
			}
			db := changeFixtureDB(t, config)
			defer db.Close()
			table := qualified(fixture.engine, item)
			if _, err := db.Exec("CREATE TABLE " + table + definition); err != nil {
				t.Fatal(err)
			}
			defer db.Exec("DROP TABLE " + table)
			if _, err := db.Exec("INSERT INTO " + table + " VALUES ('Key', 'Original', 2, " + binary + ")"); err != nil {
				t.Fatal(err)
			}
			req := request{Source: config, Object: item, Operation: "data"}
			original := fullMutationRow(t, req)
			if original["payload"].Kind != "blob" {
				t.Fatalf("fixture must contain a binary cell: %+v", original)
			}
			req.Changes = []change{
				{Column: "amount", Original: original, Replacement: value{Kind: "text", Text: "3"}},
				{Kind: "update", Column: "note", Original: original, Replacement: value{Kind: "text", Text: "Mixed"}},
			}
			plan, apply := reviewMutation(t, req)
			for index, statement := range plan.Updates {
				field := req.Changes[index].Column
				guard := statement.Guard
				if guard == nil || len(guard.Original) != 2 || guard.Original["id"] != original["id"] || guard.Original[field] != original[field] ||
					strings.Contains(guard.SQL, "payload") || !strings.Contains(statement.SQL, "WHERE") ||
					(fixture.engine != "sqlite" && !strings.HasSuffix(guard.SQL, " FOR UPDATE")) {
					t.Fatalf("unexpected update guard for %s: %+v", field, statement)
				}
			}
			assertExecute(t, apply)

			original = fullMutationRow(t, req)
			if original["amount"].Text != "3" || original["note"].Text != "Mixed" {
				t.Fatalf("independent updates were not both applied: %+v", original)
			}
			req.Changes = []change{
				{Column: "amount", Original: original, Replacement: value{Kind: "text", Text: "99"}},
				{Column: "note", Original: original, Replacement: value{Kind: "text", Text: "changed"}},
			}
			_, apply = reviewMutation(t, req)
			if _, err := db.Exec("UPDATE " + table + " SET note='mIXED'"); err != nil {
				t.Fatal(err)
			}
			if result, err := execute(context.Background(), apply); err == nil || result.ChangeOutcomeUnknown || !strings.Contains(err.Error(), "rolled back") {
				t.Fatalf("case-only conflict got response %+v and error %v", result, err)
			}
			after := fullMutationRow(t, req)
			if after["amount"].Text != "3" || after["note"].Text != "mIXED" {
				t.Fatalf("conflicted batch wrote rows: %+v", after)
			}

			req.Changes = []change{{Column: "amount", Original: after, Replacement: value{Kind: "text", Text: "4"}}}
			_, apply = reviewMutation(t, req)
			if _, err := db.Exec("UPDATE " + table + " SET id='key'"); err != nil {
				t.Fatal(err)
			}
			apply.ReviewedChangeDigest = "" // Legacy update clients still receive the exact row guard.
			if _, err := execute(context.Background(), apply); err == nil || !strings.Contains(err.Error(), "rolled back") {
				t.Fatalf("changed primary key was accepted: %v", err)
			}
		})
	}
}

func changeFixtureDB(t *testing.T, config source) *sql.DB {
	t.Helper()
	var db *sql.DB
	var err error
	if config.Engine == "sqlite" {
		db, err = sql.Open("sqlite3", config.Path)
	} else {
		db, err = connect(config, "objects")
	}
	if err != nil {
		t.Fatal(err)
	}
	return db
}

func reviewMutation(t *testing.T, req request) (response, request) {
	t.Helper()
	req.Operation = "plan"
	plan := assertExecute(t, req)
	digest, err := hex.DecodeString(plan.ChangeDigest)
	if err != nil || len(digest) != 32 || len(plan.Updates) != len(req.Changes) {
		t.Fatalf("invalid plan: %+v", plan)
	}
	req.Operation = "apply"
	req.ReviewedChangeDigest = plan.ChangeDigest
	return plan, req
}

func fullMutationRow(t *testing.T, req request) map[string]value {
	t.Helper()
	grid := assertExecute(t, req).Grid
	if len(grid.Rows) != 1 || grid.HiddenColumns != 0 {
		t.Fatalf("expected one complete row: %+v", grid)
	}
	result := make(map[string]value, len(grid.Columns))
	for i, name := range grid.Columns {
		result[name] = grid.Rows[0][i]
	}
	return result
}
