package main

import (
	"database/sql"
	"database/sql/driver"
	"fmt"
	"reflect"
	"strconv"
	"strings"
	"testing"
)

func TestSQLServerCompletionCatalogFiltersUnusableSuggestions(t *testing.T) {
	item := object{Schema: "Active", Name: "Orders", Kind: "table"}
	for _, test := range []struct {
		name string
		item object
		args []driver.NamedValue
	}{
		{"prioritized table", item, []driver.NamedValue{{Ordinal: 1, Name: "schema", Value: "Active"}, {Ordinal: 2, Name: "name", Value: "Orders"}}},
		{"invalid priority", object{Schema: "Active", Name: "invalid\x00", Kind: "table"}, []driver.NamedValue{{Ordinal: 1, Name: "schema", Value: ""}, {Ordinal: 2, Name: "name", Value: ""}}},
	} {
		t.Run(test.name, func(t *testing.T) {
			db := sql.OpenDB(sqlServerStructureMock(func(query string, args []driver.NamedValue) (driver.Rows, error) {
				if !reflect.DeepEqual(args, test.args) {
					t.Fatalf("completion priority args = %v, want %v", args, test.args)
				}
				for _, required := range []string{
					fmt.Sprintf("SELECT TOP (%d)", sqlCatalogColumnLimit+1),
					"FROM sys.tables AS o JOIN sys.schemas AS s ON s.schema_id=o.schema_id",
					"o.is_ms_shipped=0", "s.name NOT IN (N'sys',N'INFORMATION_SCHEMA')",
					"DB_ID()>4", "o.is_external=0", "o.is_filetable=0", "o.is_memory_optimized=0", "o.temporal_type=0",
					"FROM sys.security_predicates", "p.target_object_id=o.object_id", "p.predicate_type=0 AND pol.is_enabled=1",
					"c.is_hidden=0 AND c.is_computed=0", "HAS_PERMS_BY_NAME(QUOTENAME(s.name)+N'.'+QUOTENAME(o.name),'OBJECT','SELECT',QUOTENAME(c.name),'COLUMN')=1",
					"ORDER BY CASE WHEN CONVERT(varbinary(256),s.name)=CONVERT(varbinary(256),@schema)",
					"CONVERT(varbinary(256),o.name)=CONVERT(varbinary(256),@name) THEN 0 ELSE 1 END,",
					"c.column_id,CONVERT(varbinary(256),s.name),CONVERT(varbinary(256),o.name),o.object_id",
				} {
					if !strings.Contains(query, required) {
						t.Fatalf("completion query is missing %q", required)
					}
				}
				if strings.Contains(query, "FROM sys.objects AS o") {
					t.Fatal("completion query browses views")
				}
				_, filter, found := strings.Cut(query, " AND c.system_type_id IN (")
				ids, _, closed := strings.Cut(filter, ")")
				if !found || !closed {
					t.Fatal("completion requires a projected type filter")
				}
				allowed := make(map[int]bool)
				for _, field := range strings.Split(ids, ",") {
					id, err := strconv.Atoi(field)
					if err != nil || allowed[id] {
						t.Fatalf("invalid completion type ID %q", field)
					}
					allowed[id] = true
				}
				for id := range 256 {
					if projected := sqlServerProjection(sqlServerColumn{name: "value", typeID: id}) != ""; projected != allowed[id] {
						t.Fatalf("type %d: suggested=%t, projected=%t", id, allowed[id], projected)
					}
				}
				if !allowed[56] || !allowed[231] || allowed[98] || allowed[241] {
					t.Fatal("completion must admit ints and text but omit variants and XML")
				}
				return newSQLServerStructureRows(4, []driver.Value{"Active", "Orders", "id", false}, []driver.Value{"Active", "Orders", "label", false}), nil
			}))
			defer db.Close()
			reply, err := dispatchSQLServerRead(t.Context(), db, &request{Operation: "sql-catalog", Object: test.item})
			want := &sqlCatalog{Tables: []sqlCatalogTable{{Schema: "Active", Name: "Orders", Columns: []string{"id", "label"}}}}
			if err != nil || !reflect.DeepEqual(reply.SQLCatalog, want) {
				t.Fatalf("completion catalog = %+v (%v), want %+v", reply.SQLCatalog, err, want)
			}
		})
	}
}
