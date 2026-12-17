package main

import (
	"context"
	"crypto/rand"
	"database/sql"
	"encoding/json"
	"fmt"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"
)

func TestSQLiteSQLCatalogGroupsColumnsAndPrioritizesCurrentTable(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "autocomplete.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec(`CREATE TABLE aaa (id INTEGER);
		CREATE TABLE "mixed Case" (id INTEGER PRIMARY KEY, "unit price" NUMERIC, "generated" TEXT AS (id));
		CREATE VIEW readable AS SELECT "unit price" FROM "mixed Case";`); err != nil {
		t.Fatal(err)
	}
	req := request{
		Source: source{Engine: "sqlite", Path: path}, Operation: "sql-catalog",
		Object: object{Name: "mixed Case", Kind: "table"},
	}
	got := assertExecute(t, req).SQLCatalog
	if got.Truncated || len(got.Tables) != 3 || got.Tables[0].Schema != "" || got.Tables[0].Name != req.Object.Name ||
		!slices.Equal(got.Tables[0].Columns, []string{"id", "unit price", "generated"}) ||
		got.Tables[2].Name != "readable" || !slices.Equal(got.Tables[2].Columns, []string{"unit price"}) {
		t.Fatalf("unexpected catalog: %+v", got)
	}
	if wire, err := json.Marshal(got); err != nil || strings.Contains(string(wire), "unqualified_visible") {
		t.Fatalf("non-PostgreSQL catalog changed its wire fields: %s (%v)", wire, err)
	}
}

func TestSQLiteSQLCatalogSharesBoundedColumnBudgetAcrossPeers(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "autocomplete-large.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	const width, tableCount = 850, 6
	columns := make([]string, width)
	names := make([]string, width)
	for i := range columns {
		names[i] = fmt.Sprintf("field_%d", i)
		columns[i] = names[i] + " INTEGER"
	}
	for table := 0; table < tableCount; table++ {
		if _, err := db.Exec(fmt.Sprintf("CREATE TABLE sample_%d (%s)", table, strings.Join(columns, ", "))); err != nil {
			t.Fatal(err)
		}
	}
	req := request{
		Source: source{Engine: "sqlite", Path: path}, Operation: "sql-catalog",
		Object: object{Name: "sample_5", Kind: "table"},
	}
	got := assertExecute(t, req).SQLCatalog
	if !got.Truncated || len(got.Tables) != tableCount || got.Tables[0].Name != req.Object.Name || !slices.Equal(got.Tables[0].Columns, names) {
		t.Fatalf("unexpected catalog bounds: truncated %v tables %d", got.Truncated, len(got.Tables))
	}
	const peers, budget = tableCount - 1, sqlCatalogColumnLimit - width
	for index, table := range got.Tables[1:] {
		wantCount := budget / peers
		if index < budget%peers {
			wantCount++
		}
		if table.Name != fmt.Sprintf("sample_%d", index) || !slices.Equal(table.Columns, names[:wantCount]) {
			t.Errorf("peer %d, %q: got %d columns, want first %d ordered columns", index, table.Name, len(table.Columns), wantCount)
		}
	}
	if operationTimeout(req.Operation) != 2*time.Second {
		t.Fatalf("SQL catalog timeout = %v", operationTimeout(req.Operation))
	}
}

func TestSQLiteSQLCatalogEnrichesAdmittedPeersAfterTableCap(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	path := filepath.Join(dir, "autocomplete-many-tables.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	tx, err := db.Begin()
	if err != nil {
		t.Fatal(err)
	}
	defer tx.Rollback()
	for i := 0; i <= objectLimit; i++ {
		if _, err := tx.Exec(fmt.Sprintf("CREATE TABLE peer_%04d (first INT, second INT)", i)); err != nil {
			t.Fatal(err)
		}
	}
	if err := tx.Commit(); err != nil {
		t.Fatal(err)
	}
	selected := fmt.Sprintf("peer_%04d", objectLimit)
	got := assertExecute(t, request{Source: source{Engine: "sqlite", Path: path}, Operation: "sql-catalog", Object: object{Name: selected, Kind: "table"}}).SQLCatalog
	if !got.Truncated || len(got.Tables) != objectLimit || got.Tables[0].Name != selected ||
		!slices.Equal(got.Tables[0].Columns, []string{"first", "second"}) {
		t.Fatalf("unexpected table limits: truncated %v tables %d", got.Truncated, len(got.Tables))
	}
	for i, table := range got.Tables[1:] {
		if table.Name != fmt.Sprintf("peer_%04d", i) || !slices.Equal(table.Columns, []string{"first", "second"}) {
			t.Fatalf("peer %d not enriched in stable order: %+v", i, table)
		}
	}
}

func TestServerSQLCatalogUsesSchemaAndExactObjectIdentity(t *testing.T) {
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
			suffix := strings.ToLower(rand.Text())
			item := object{Schema: config.Database, Name: "dataflect_sql_" + suffix, Kind: "table"}
			if fixture.engine == "postgres" {
				item.Schema = item.Name
				schema := quote(fixture.engine, item.Schema)
				if _, err := db.Exec("CREATE SCHEMA " + schema); err != nil {
					t.Fatal(err)
				}
				defer db.Exec("DROP SCHEMA " + schema + " CASCADE")
				if _, err := db.Exec("CREATE TABLE public." + quote(fixture.engine, item.Name) + " (public_field INT)"); err != nil {
					t.Fatal(err)
				}
				defer db.Exec("DROP TABLE public." + quote(fixture.engine, item.Name))
			}
			target := qualified(fixture.engine, item)
			if _, err := db.Exec("CREATE TABLE " + target + " (id INT, " + quote(fixture.engine, "unit price") + " DECIMAL(12,2))"); err != nil {
				t.Fatal(err)
			}
			defer db.Exec("DROP TABLE " + target)

			response := assertExecute(t, request{Source: config, Operation: "sql-catalog", Object: item})
			tables := response.SQLCatalog.Tables
			if len(tables) == 0 || tables[0].Schema != item.Schema || tables[0].Name != item.Name ||
				!slices.Equal(tables[0].Columns, []string{"id", "unit price"}) {
				t.Fatalf("preferred object not first: %+v", tables)
			}
			if fixture.engine == "postgres" {
				if !slices.ContainsFunc(tables, func(table sqlCatalogTable) bool {
					return table.Schema == "public" && table.Name == item.Name && slices.Equal(table.Columns, []string{"public_field"})
				}) {
					t.Fatalf("catalog did not distinguish duplicate table names: %+v", tables)
				}
			} else {
				for _, table := range tables {
					if table.Schema != config.Database || table.UnqualifiedVisible {
						t.Fatalf("unexpected MySQL catalog table: %+v", table)
					}
				}
			}
		})
	}
}

func TestPostgresSQLCatalogUsesConnectionSearchPathVisibility(t *testing.T) {
	config := tlsFixture(t, "postgres", "DATAFLECT_DB_TEST_POSTGRES_PORT")
	db, err := connect(config, "sql-catalog")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	// The test sets search_path on the same connection that runs the production catalog query.
	db.SetMaxOpenConns(1)
	suffix := strings.ToLower(rand.Text())
	const name, column = "MiXeD Orders", "Exact Column"
	first := object{Schema: "SearchPathA_" + suffix, Name: name, Kind: "table"}
	second := object{Schema: "SearchPathB_" + suffix, Name: name, Kind: "table"}
	for _, item := range []object{first, second} {
		schema := quote("postgres", item.Schema)
		if _, err := db.Exec("CREATE SCHEMA " + schema); err != nil {
			t.Fatal(err)
		}
		defer db.Exec("DROP SCHEMA " + schema + " CASCADE")
		table := qualified("postgres", item)
		if _, err := db.Exec("CREATE TABLE " + table + " (" + quote("postgres", column) + " TEXT)"); err != nil {
			t.Fatal(err)
		}
		if _, err := db.Exec("INSERT INTO "+table+" VALUES ($1)", item.Schema); err != nil {
			t.Fatal(err)
		}
	}
	for _, test := range []struct{ winner, shadowed object }{{first, second}, {second, first}} {
		path := quote("postgres", test.winner.Schema) + "," + quote("postgres", test.shadowed.Schema)
		if _, err := db.Exec("SET search_path TO pg_catalog," + path); err != nil {
			t.Fatal(err)
		}
		var resolved string
		if err := db.QueryRow("SELECT " + quote("postgres", column) + " FROM " + quote("postgres", name)).Scan(&resolved); err != nil || resolved != test.winner.Schema {
			t.Fatalf("unqualified query returned %q instead of %q (%v)", resolved, test.winner.Schema, err)
		}
		catalog, err := readSQLCatalog(context.Background(), db, config.Engine, second)
		if err != nil {
			t.Fatal(err)
		}
		if len(catalog.Tables) == 0 || catalog.Tables[0].Schema != second.Schema || catalog.Tables[0].Name != second.Name {
			t.Fatalf("search_path changed selected-table priority: %+v", catalog.Tables)
		}
		matched := 0
		for _, table := range catalog.Tables {
			if table.Schema != first.Schema && table.Schema != second.Schema {
				continue
			}
			matched++
			if table.Name != name || !slices.Equal(table.Columns, []string{column}) || table.UnqualifiedVisible != (table.Schema == test.winner.Schema) {
				t.Fatalf("unexpected relation for winner %q: %+v", test.winner.Schema, table)
			}
		}
		if matched != 2 {
			t.Fatalf("expected two exact relations for winner %q, found %d", test.winner.Schema, matched)
		}
	}
}

func TestSQLCatalogHonorsCanceledConnectionContext(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	db, err := sql.Open("sqlite3", ":memory:")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if result, err := readSQLCatalog(ctx, db, "sqlite", object{}); err != context.Canceled || result != nil {
		t.Fatalf("canceled catalog result %+v, error %v", result, err)
	}
}

func TestPostgresSQLCatalogIncludesOnlySelectableColumns(t *testing.T) {
	config := tlsFixture(t, "postgres", "DATAFLECT_DB_TEST_POSTGRES_PORT")
	db, err := connect(config, "objects")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	db.SetMaxOpenConns(1)
	item := object{Schema: "public", Name: "column_acl_" + strings.ToLower(rand.Text()), Kind: "table"}
	table := qualified(config.Engine, item)
	if _, err := db.Exec("CREATE TABLE " + table + " (visible INT, restricted INT)"); err != nil {
		t.Fatal(err)
	}
	defer db.Exec("DROP TABLE " + table)
	var superuser bool
	if err := db.QueryRow("SELECT rolsuper FROM pg_catalog.pg_roles WHERE rolname=current_user").Scan(&superuser); err != nil {
		t.Fatal(err)
	}
	role := "CURRENT_USER"
	if superuser {
		// Local superuser fixtures need an ordinary role to observe ACLs.
		role = quote("postgres", "dataflect_acl_"+strings.ToLower(rand.Text()))
		if _, err := db.Exec("CREATE ROLE " + role); err != nil {
			t.Fatal(err)
		}
		defer db.Exec("DROP ROLE " + role)
		defer db.Exec("DROP OWNED BY " + role)
		if _, err := db.Exec("GRANT USAGE ON SCHEMA public TO " + role); err != nil {
			t.Fatal(err)
		}
	} else if _, err := db.Exec("REVOKE SELECT ON TABLE " + table + " FROM CURRENT_USER"); err != nil {
		t.Fatal(err)
	}
	if _, err := db.Exec("GRANT SELECT (visible) ON TABLE " + table + " TO " + role); err != nil {
		t.Fatal(err)
	}
	if superuser {
		if _, err := db.Exec("SET ROLE " + role); err != nil {
			t.Fatal(err)
		}
		defer db.Exec("RESET ROLE")
	}
	var tableLevel bool
	if err := db.QueryRow("SELECT has_table_privilege($1,'SELECT')", table).Scan(&tableLevel); err != nil || tableLevel {
		t.Fatalf("fixture still has table-level SELECT: %v (%v)", tableLevel, err)
	}
	got, err := readSQLCatalog(context.Background(), db, config.Engine, item)
	if err != nil {
		t.Fatal(err)
	}
	if len(got.Tables) == 0 || got.Tables[0].Name != item.Name || !slices.Equal(got.Tables[0].Columns, []string{"visible"}) {
		t.Fatalf("column-granted catalog returned %+v", got)
	}
}
