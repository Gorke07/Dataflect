package main

import (
	"context"
	"crypto/rand"
	"database/sql"
	"fmt"
	"os"
	"strings"
	"testing"
)

func TestLiveObjectRelationshipsPostgres(t *testing.T) {
	testLiveObjectRelationships(t, catalogFixture(t, "postgres",
		"DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD"))
}

func TestLiveObjectRelationshipsMySQL(t *testing.T) {
	testLiveObjectRelationships(t, catalogFixture(t, "mysql",
		"DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD"))
}

func testLiveObjectRelationships(t *testing.T, config source) {
	t.Helper()
	db := catalogConnection(t, config)
	engine := config.Engine
	prefix := "rel_" + strings.ToLower(rand.Text())
	focalSchema, peerSchema := config.Database, config.Database
	if engine == "postgres" {
		focalSchema, peerSchema = prefix+"_a", prefix+"_b"
		for _, schema := range []string{focalSchema, peerSchema} {
			schemaSQL := quote(engine, schema)
			catalogExec(t, db, "CREATE SCHEMA "+schemaSQL)
			t.Cleanup(func() { catalogExec(t, db, "DROP SCHEMA "+schemaSQL) })
		}
	}
	focal := object{Schema: focalSchema, Name: prefix + "_node", Kind: "table"}
	target := object{Schema: peerSchema, Name: prefix + "_lookup", Kind: "table"}
	child := object{Schema: peerSchema, Name: prefix + "_child", Kind: "table"}
	unrelated := object{Schema: peerSchema, Name: prefix + "_unrelated", Kind: "table"}
	view := object{Schema: focalSchema, Name: prefix + "_view", Kind: "view"}
	outboundName, selfName, inboundName := prefix+"_outbound", prefix+"_self", prefix+"_inbound"
	unrelatedName := prefix + "_unrelated_fk"
	focalSQL := qualified(engine, focal)
	targetSQL := qualified(engine, target)
	unrelatedSQL := qualified(engine, unrelated)
	create := func(item object, statement string) {
		t.Helper()
		catalogExec(t, db, statement)
		t.Cleanup(func() { catalogExec(t, db, "DROP "+strings.ToUpper(item.Kind)+" "+qualified(engine, item)) })
	}
	create(target, "CREATE TABLE "+targetSQL+" (tenant integer, code varchar(32), PRIMARY KEY (code, tenant))")
	create(unrelated, "CREATE TABLE "+unrelatedSQL+" (id integer PRIMARY KEY)")
	create(focal, fmt.Sprintf(`CREATE TABLE %s (
		tenant integer, code varchar(32), lookup_code varchar(32), lookup_tenant integer,
		self_code varchar(32), self_tenant integer, PRIMARY KEY (code, tenant),
		CONSTRAINT %s FOREIGN KEY (lookup_code, lookup_tenant) REFERENCES %s (code, tenant)
			ON UPDATE CASCADE ON DELETE CASCADE,
		CONSTRAINT %s FOREIGN KEY (self_code, self_tenant) REFERENCES %s (code, tenant))`,
		focalSQL, quote(engine, outboundName), targetSQL, quote(engine, selfName), focalSQL))
	create(child, fmt.Sprintf(`CREATE TABLE %s (
		id integer PRIMARY KEY, node_code varchar(32), node_tenant integer, unrelated_id integer,
		CONSTRAINT %s FOREIGN KEY (node_code, node_tenant) REFERENCES %s (code, tenant),
		CONSTRAINT %s FOREIGN KEY (unrelated_id) REFERENCES %s (id))`,
		qualified(engine, child), quote(engine, inboundName), focalSQL,
		quote(engine, unrelatedName), unrelatedSQL))
	create(view, "CREATE VIEW "+qualified(engine, view)+" AS SELECT code FROM "+focalSQL)
	config.ReadOnly = true
	if engine == "postgres" {
		duplicate := object{Schema: peerSchema, Name: focal.Name, Kind: "table"}
		duplicateSQL := qualified(engine, duplicate)
		create(duplicate, fmt.Sprintf(`CREATE TABLE %s (id integer PRIMARY KEY, other integer REFERENCES %s (id))`,
			duplicateSQL, unrelatedSQL))
		t.Run("same name in different schemas", func(t *testing.T) {
			tables := liveRelationshipTables(t, config, duplicate)
			if len(tables) != 2 || len(tables[duplicate].ForeignKeys) != 1 || tables[unrelated].Object != unrelated {
				t.Fatalf("relationships mixed same-named tables across schemas: %+v", tables)
			}
		})
	}

	t.Run("only incident relationships", func(t *testing.T) {
		tables := liveRelationshipTables(t, config, focal)
		if len(tables) != 3 || tables[focal].Object != focal || tables[target].Object != target ||
			tables[child].Object != child || len(tables[target].ForeignKeys) != 0 {
			t.Fatalf("expected focal table and exactly two peers: %+v", tables)
		}
		if len(tables[focal].ForeignKeys) != 2 || len(tables[child].ForeignKeys) != 1 {
			t.Fatalf("duplicate self relationship or unrelated foreign key: %+v", tables)
		}
		outbound := assertLiveCompositeRelationship(t, tables[focal], outboundName, target, "lookup_code", "lookup_tenant")
		if outbound.OnUpdate != "CASCADE" || outbound.OnDelete != "CASCADE" {
			t.Fatalf("referential actions were not preserved: %+v", outbound)
		}
		assertLiveCompositeRelationship(t, tables[focal], selfName, focal, "self_code", "self_tenant")
		assertLiveCompositeRelationship(t, tables[child], inboundName, focal, "node_code", "node_tenant")
	})

	t.Run("exact object kind and leaf view", func(t *testing.T) {
		tables := liveRelationshipTables(t, config, view)
		if len(tables) != 1 || tables[view].Object != view || len(tables[view].ForeignKeys) != 0 {
			t.Fatalf("view returned table relationships: %+v", tables)
		}
		wrongKind := object{Schema: focal.Schema, Name: focal.Name, Kind: "view"}
		result, err := execute(context.Background(), request{Source: config, Operation: "object-relationships", Object: wrongKind})
		if err == nil || result.Snapshot != nil {
			t.Fatalf("operation accepted mismatched object kind: %+v, %v", result, err)
		}
	})

	t.Run("restrict peers by grants", func(t *testing.T) {
		envPrefix := "DATAFLECT_DB_TEST_" + strings.ToUpper(engine) + "_RELATIONSHIP_READER_"
		readerUser := os.Getenv(envPrefix + "USER")
		if readerUser == "" {
			t.Skip("requires a dedicated restricted reader login")
		}
		reader := config
		reader.User, reader.Password, reader.ReadOnly = readerUser, os.Getenv(envPrefix+"PASSWORD"), true
		grantee := quote(engine, reader.User)
		if engine == "postgres" {
			catalogExec(t, db, "GRANT USAGE ON SCHEMA "+quote(engine, focalSchema)+" TO "+grantee)
		} else {
			grantee += "@'%'"
		}
		catalogExec(t, db, "GRANT SELECT ON "+focalSQL+" TO "+grantee)
		t.Cleanup(func() { catalogExec(t, db, "REVOKE SELECT ON "+focalSQL+" FROM "+grantee) })
		tables, limited := liveRelationshipResponse(t, reader, focal)
		if len(tables) != 1 || tables[focal].Object != focal {
			t.Fatalf("inaccessible relation surfaced as a peer: %+v", tables)
		}
		selfVisible, selfLimited := true, false
		if engine == "mysql" {
			visibility := mysqlTestRelationshipVisibility(t, catalogConnection(t, reader), focal, selfName)
			selfVisible = visibility.mappings > 0 && visibility.actions > 0
			selfLimited = visibility.mappings > 0 && visibility.actions == 0
		}
		if limited != selfLimited {
			t.Fatalf("restricted self relationship limited = %t, want %t", limited, selfLimited)
		}
		if selfVisible {
			if len(tables[focal].ForeignKeys) != 1 {
				t.Fatalf("expected only the visible self relationship, got %+v", tables[focal].ForeignKeys)
			}
			assertLiveCompositeRelationship(t, tables[focal], selfName, focal, "self_code", "self_tenant")
		} else if len(tables[focal].ForeignKeys) != 0 {
			t.Fatalf("returned a relationship without visible mappings and actions: %+v", tables[focal].ForeignKeys)
		}
		result, err := execute(context.Background(), request{Source: reader, Operation: "object-relationships", Object: child})
		if err == nil || result.Snapshot != nil {
			t.Fatalf("operation exposed an inaccessible focal table: %+v, %v", result, err)
		}
		if engine == "postgres" {
			childSQL := qualified(engine, child)
			catalogExec(t, db, "GRANT SELECT ON "+childSQL+" TO "+grantee)
			t.Cleanup(func() { catalogExec(t, db, "REVOKE SELECT ON "+childSQL+" FROM "+grantee) })
			if tables := liveRelationshipTables(t, reader, focal); len(tables) != 1 {
				t.Fatalf("table grant alone exposed a peer in an inaccessible schema: %+v", tables)
			}
			catalogExec(t, db, "GRANT USAGE ON SCHEMA "+quote(engine, peerSchema)+" TO "+grantee)
			tables := liveRelationshipTables(t, reader, focal)
			if len(tables) != 2 || tables[child].Object != child || len(tables[child].ForeignKeys) != 1 {
				t.Fatalf("expected only the now-accessible inbound peer: %+v", tables)
			}
			assertLiveCompositeRelationship(t, tables[child], inboundName, focal, "node_code", "node_tenant")
		} else {
			t.Run("hidden peer does not signal a metadata limit", func(t *testing.T) {
				oneWay := object{Schema: focalSchema, Name: prefix + "_one_way", Kind: "table"}
				oneWaySQL := qualified(engine, oneWay)
				catalogExec(t, db, fmt.Sprintf("CREATE TABLE %s (id int PRIMARY KEY, code varchar(32), tenant int, FOREIGN KEY (code, tenant) REFERENCES %s (code,tenant))",
					oneWaySQL, targetSQL))
				t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+oneWaySQL) })
				catalogExec(t, db, "GRANT SELECT ON "+oneWaySQL+" TO "+grantee)
				t.Cleanup(func() { catalogExec(t, db, "REVOKE SELECT ON "+oneWaySQL+" FROM "+grantee) })
				tables, limited := liveRelationshipResponse(t, reader, oneWay)
				if len(tables) != 1 || tables[oneWay].Object != oneWay || len(tables[oneWay].ForeignKeys) != 0 || limited {
					t.Fatalf("hidden peer affected the visible response: %+v, limited=%t", tables, limited)
				}
			})
			t.Run("column-only grant", func(t *testing.T) {
				childSQL := qualified(engine, child)
				catalogExec(t, db, "GRANT SELECT (node_code) ON "+childSQL+" TO "+grantee)
				t.Cleanup(func() { catalogExec(t, db, "REVOKE SELECT (node_code) ON "+childSQL+" FROM "+grantee) })
				readerDB := catalogConnection(t, reader)
				visibility := mysqlTestRelationshipVisibility(t, readerDB, child, inboundName)
				mappings := visibility.mappings * visibility.actions
				// MySQL-compatible engines can expose none, some, or all of a key under column grants.
				switch mappings {
				case 0:
					tables, limited := liveRelationshipResponse(t, reader, focal)
					wantLimited := selfLimited || (visibility.table && visibility.mappings > 0 && visibility.actions == 0)
					if len(tables) != 1 || tables[focal].Object != focal || limited != wantLimited {
						t.Fatalf("unexpected response for unavailable mapping: %+v, limited=%t, want %t", tables, limited, wantLimited)
					}
				case 1:
					result, err := execute(context.Background(), request{
						Source: reader, Operation: "object-relationships", Object: focal,
					})
					if err == nil || !strings.Contains(err.Error(), "incomplete foreign-key mapping") || result.Snapshot != nil {
						t.Fatalf("expected a rejected partial mapping without a snapshot: %+v, %v", result, err)
					}
				case 2:
					tables, limited := liveRelationshipResponse(t, reader, focal)
					if limited != selfLimited {
						t.Fatalf("complete inbound key changed limitation to %t, want %t", limited, selfLimited)
					}
					assertLiveCompositeRelationship(t, tables[child], inboundName, focal, "node_code", "node_tenant")
				default:
					t.Fatalf("unexpected mapping count from server: %d", mappings)
				}
			})
		}
	})
}

func liveRelationshipTables(t *testing.T, config source, selected object) map[object]catalogTable {
	t.Helper()
	tables, limited := liveRelationshipResponse(t, config, selected)
	if limited {
		t.Fatalf("unexpected metadata limitation for %q", selected.Name)
	}
	return tables
}

func liveRelationshipResponse(t *testing.T, config source, selected object) (map[object]catalogTable, bool) {
	t.Helper()
	result := assertExecute(t, request{Source: config, Operation: "object-relationships", Object: selected})
	if result.Snapshot == nil || result.Snapshot.Engine != config.Engine {
		t.Fatalf("missing relationship snapshot for %q: %+v", config.Engine, result)
	}
	tables := make(map[object]catalogTable, len(result.Snapshot.Tables))
	for _, table := range result.Snapshot.Tables {
		if _, duplicate := tables[table.Object]; duplicate {
			t.Fatalf("duplicate relationship table: %+v", table.Object)
		}
		if len(table.Columns) != 0 || len(table.Facets) != 0 {
			t.Fatalf("relationship response included unrelated object metadata: %+v", table)
		}
		tables[table.Object] = table
	}
	return tables, result.Snapshot.RelationshipsLimited
}

type mysqlTestKeyVisibility struct {
	table    bool
	mappings int
	actions  int
}

func mysqlTestRelationshipVisibility(t *testing.T, db *sql.DB, obj object, constraint string) mysqlTestKeyVisibility {
	t.Helper()
	var visible mysqlTestKeyVisibility
	err := db.QueryRowContext(context.Background(), `SELECT
		EXISTS(SELECT 1 FROM INFORMATION_SCHEMA.TABLES WHERE TABLE_SCHEMA=? AND TABLE_NAME=?),
		(SELECT COUNT(*) FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE
		 WHERE TABLE_SCHEMA=? AND TABLE_NAME=? AND CONSTRAINT_NAME=?),
		(SELECT COUNT(*) FROM INFORMATION_SCHEMA.REFERENTIAL_CONSTRAINTS
		 WHERE CONSTRAINT_SCHEMA=? AND TABLE_NAME=? AND CONSTRAINT_NAME=?)`,
		obj.Schema, obj.Name, obj.Schema, obj.Name, constraint, obj.Schema, obj.Name, constraint).
		Scan(&visible.table, &visible.mappings, &visible.actions)
	if err != nil {
		t.Fatal(err)
	}
	if visible.actions > 1 || visible.mappings > 2 {
		t.Fatalf("fixture returned unexpected relationship visibility: %+v", visible)
	}
	return visible
}

func assertLiveCompositeRelationship(t *testing.T, table catalogTable, name string, target object, first, second string) catalogForeignKey {
	t.Helper()
	for _, key := range table.ForeignKeys {
		if key.Name != name {
			continue
		}
		if key.TargetSchema != target.Schema || key.TargetName != target.Name || len(key.Columns) != 2 {
			t.Fatalf("wrong relationship target or column count: %+v", key)
		}
		if key.Columns[0].From != first || key.Columns[0].To == nil || *key.Columns[0].To != "code" ||
			key.Columns[1].From != second || key.Columns[1].To == nil || *key.Columns[1].To != "tenant" {
			t.Fatalf("wrong relationship column pairs or order: %+v", key.Columns)
		}
		return key
	}
	t.Fatalf("missing relationship %q on %+v", name, table)
	return catalogForeignKey{}
}
