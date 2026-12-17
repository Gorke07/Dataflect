package main

import (
	"context"
	"database/sql"
	"database/sql/driver"
	"errors"
	"fmt"
	"io"
	"reflect"
	"strings"
	"testing"
)

func TestSQLServerStructureTypeModifiers(t *testing.T) {
	for _, test := range []struct {
		name, schema, want  string
		alias               bool
		length, digits, dec int
	}{
		{name: "int", want: "int"},
		{name: "nvarchar", length: 128, want: "nvarchar(64)"},
		{name: "nvarchar", length: -1, want: "nvarchar(max)"},
		{name: "nvarchar", length: 127},
		{name: "decimal", digits: 18, dec: 4, want: "decimal(18,4)"},
		{name: "decimal", digits: 18, dec: 19},
		{name: "datetimeoffset", dec: 5, want: "datetimeoffset(5)"},
		{name: "sysname", schema: "sys", alias: true, want: "sysname"},
		{name: "Code]Type", schema: "odd.schema", alias: true, want: "[odd.schema].[Code]]Type]"},
		{name: "CodeType", alias: true},
	} {
		if got := sqlServerStructureType(test.name, test.schema, test.alias, test.length, test.digits, test.dec); got != test.want {
			t.Errorf("type %s: got %q, want %q", test.name, got, test.want)
		}
	}
}

func TestSQLServerStructureReadOnlyDispatch(t *testing.T) {
	item := object{Schema: "fixture", Name: "metadata", Kind: "table"}
	column := func(name, kind, expression string, length, pk int64, identity, generated, visible bool) []driver.Value {
		var definition any
		if expression != "" {
			definition = expression
		}
		return []driver.Value{int64(42), name, kind, "sys", false, length, int64(0), int64(0), false,
			identity, generated, pk, definition != nil, definition, visible}
	}
	base := [][]driver.Value{
		column("id", "int", "", 4, 1, true, false, true),
		column("code", "nvarchar", "(N'new')", 32, 0, false, false, true),
		column("doubled", "int", "([quantity]*(2))", 4, 0, false, true, true),
	}
	t.Run("complete local metadata with unavailable reference", func(t *testing.T) {
		call := 0
		db := sql.OpenDB(sqlServerStructureMock(func(query string, args []driver.NamedValue) (driver.Rows, error) {
			call++
			assertSQLServerStructureArgs(t, args, 42, item)
			switch call {
			case 1:
				return newSQLServerStructureRows(15, base...), nil
			case 2:
				if query != sqlServerStructureIndexQuery {
					t.Fatal("missing fixed index metadata query")
				}
				return newSQLServerStructureRows(11,
					[]driver.Value{int64(1), "PK_metadata", int64(1), true, true, false, false, nil, "id", false, false},
					[]driver.Value{int64(2), "IX_metadata_code", int64(2), false, false, false, true, "([code]<>N'')", "code", true, false},
					[]driver.Value{int64(2), "IX_metadata_code", int64(2), false, false, false, true, "([code]<>N'')", "id", false, true},
				), nil
			case 3:
				if query != sqlServerStructureConstraintQuery {
					t.Fatal("missing fixed constraint metadata query")
				}
				return newSQLServerStructureRows(3,
					[]driver.Value{"PK_metadata", "Primary key", "PRIMARY KEY ([id])"},
					[]driver.Value{"FK_unreadable", "Foreign key", nil},
				), nil
			}
			return nil, errors.New("unexpected query")
		}))
		defer db.Close()
		reply, err := dispatchSQLServerRead(context.Background(), db, &request{Operation: "relation-structure", Object: item})
		got := reply.Structure
		if err != nil || got == nil || got.Relation != item || call != 3 {
			t.Fatalf("structure dispatch: %+v, err=%v, queries=%d", got, err, call)
		}
		if len(got.Columns) != 3 || !got.Columns[0].Identity || got.Columns[0].PrimaryKey != 1 || got.Columns[1].DataType != "nvarchar(16)" ||
			got.Columns[1].Default == nil || got.Columns[1].Default.Text != "(N'new')" || !got.Columns[2].Generated || got.Columns[2].Default == nil {
			t.Fatalf("wrong column metadata: %+v", got.Columns)
		}
		if len(got.Constraints) != 1 || !got.ConstraintsTruncated || got.ColumnsTruncated || got.IndexesTruncated {
			t.Fatalf("withheld references must be marked unavailable: %+v", got)
		}
		if len(got.Indexes) != 3 || got.Indexes[1].Details != "Descending, Partial" || got.Indexes[2].Details != "Included, Partial" ||
			got.Indexes[2].Position != 2 || !reflect.DeepEqual(got.Indexes[1].Predicate, got.Indexes[2].Predicate) {
			t.Fatalf("invalid index parts: %+v", got.Indexes)
		}
	})

	t.Run("column only grants cannot expose other metadata", func(t *testing.T) {
		call := 0
		db := sql.OpenDB(sqlServerStructureMock(func(query string, args []driver.NamedValue) (driver.Rows, error) {
			call++
			assertSQLServerStructureArgs(t, args, 42, item)
			if !strings.Contains(query, "CASE WHEN NOT "+sqlServerStructureUnreadableColumns+" THEN cc.definition END") {
				t.Fatal("computed definitions must require readable local columns")
			}
			computed := column("derived", "int", "", 4, 0, false, true, true)
			computed[12] = true
			return newSQLServerStructureRows(15, base[0], computed, column("unreadable", "int", "(42)", 4, 0, false, false, false)), nil
		}))
		defer db.Close()
		got, err := sqlServerStructure(context.Background(), db, item)
		if err != nil || got == nil || call != 1 || len(got.Columns) != 2 || !got.Columns[1].Generated || got.Columns[1].Default != nil || !got.ColumnsTruncated ||
			!got.ConstraintsTruncated || !got.IndexesTruncated || len(got.Constraints) != 0 || len(got.Indexes) != 0 {
			t.Fatalf("column-scoped structure: %+v, err=%v, queries=%d", got, err, call)
		}
	})

	t.Run("view definition uses database metadata permissions", func(t *testing.T) {
		view := object{Schema: item.Schema, Name: "redacted", Kind: "view"}
		call := 0
		db := sql.OpenDB(sqlServerStructureMock(func(query string, args []driver.NamedValue) (driver.Rows, error) {
			call++
			assertSQLServerStructureArgs(t, args, 42, view)
			if call == 1 {
				return newSQLServerStructureRows(15, base[1]), nil
			}
			if !strings.Contains(query, "OBJECT_DEFINITION(o.object_id)") {
				t.Fatal("view definition must use SQL Server visibility checks")
			}
			return newSQLServerStructureRows(1, []driver.Value{nil}), nil
		}))
		defer db.Close()
		got, err := sqlServerStructure(context.Background(), db, view)
		if err != nil || got == nil || call != 2 || len(got.Columns) != 1 || got.Definition != nil || len(got.Constraints) != 0 || len(got.Indexes) != 0 {
			t.Fatalf("redacted view structure: %+v, err=%v, queries=%d", got, err, call)
		}
	})
}

// A live SQL Server 2022 with the default SQL_Latin1_General_CP1_CI_AS database
// collation rejected the constraint query with error 4191 ("Cannot resolve
// collation conflict for left operation") when the foreign-key definition
// concatenated the catalog-collated *_referential_action_desc columns with
// database-collated names. The actions must come from the numeric codes and
// read the same as the relationship view's wording.
func TestSQLServerStructureForeignKeyActionsAvoidCatalogCollation(t *testing.T) {
	if strings.Contains(sqlServerStructureConstraintQuery, "_desc") {
		t.Fatal("constraint definitions must not concatenate catalog-collated *_desc columns")
	}
	for _, test := range []struct{ clause, column, fragment string }{
		{"ON DELETE", "fk.delete_referential_action", sqlServerStructureDeleteAction},
		{"ON UPDATE", "fk.update_referential_action", sqlServerStructureUpdateAction},
	} {
		if !strings.Contains(sqlServerStructureConstraintQuery, test.clause+" ' + "+test.fragment) {
			t.Fatalf("%s must use the numeric action mapping", test.clause)
		}
		if !strings.HasPrefix(test.fragment, "CASE "+test.column+" WHEN ") || !strings.HasSuffix(test.fragment, " END") ||
			strings.Contains(test.fragment, "ELSE") {
			t.Fatalf("%s mapping must leave unknown codes NULL: %q", test.clause, test.fragment)
		}
		for code := range 4 {
			want := fmt.Sprintf("WHEN %d THEN N'%s'", code, sqlServerRelationshipAction(code))
			if !strings.Contains(test.fragment, want) {
				t.Fatalf("%s mapping is missing %q", test.clause, want)
			}
		}
	}
}

func assertSQLServerStructureArgs(t *testing.T, args []driver.NamedValue, id int64, item object) {
	t.Helper()
	kind := "U"
	if item.Kind == "view" {
		kind = "V"
	}
	if len(args) < 3 || args[0].Name != "schema" || args[0].Value != item.Schema ||
		args[1].Name != "name" || args[1].Value != item.Name || args[2].Name != "kind" || args[2].Value != kind ||
		(len(args) == 4 && (args[3].Name != "object_id" || args[3].Value != id)) {
		t.Fatalf("wrong object scoping: %+v", args)
	}
}

type sqlServerStructureMock func(string, []driver.NamedValue) (driver.Rows, error)

func (c sqlServerStructureMock) Connect(context.Context) (driver.Conn, error) { return c, nil }
func (sqlServerStructureMock) Driver() driver.Driver                          { return nil }
func (sqlServerStructureMock) Close() error                                   { return nil }
func (sqlServerStructureMock) Prepare(string) (driver.Stmt, error)            { return nil, driver.ErrSkip }
func (sqlServerStructureMock) Begin() (driver.Tx, error)                      { return nil, driver.ErrSkip }
func (c sqlServerStructureMock) QueryContext(_ context.Context, query string, args []driver.NamedValue) (driver.Rows, error) {
	return c(query, args)
}

type sqlServerStructureRows struct {
	columns []string
	rows    [][]driver.Value
}

func newSQLServerStructureRows(columns int, rows ...[]driver.Value) *sqlServerStructureRows {
	return &sqlServerStructureRows{columns: make([]string, columns), rows: rows}
}

func (r *sqlServerStructureRows) Columns() []string { return r.columns }
func (*sqlServerStructureRows) Close() error        { return nil }
func (r *sqlServerStructureRows) Next(values []driver.Value) error {
	if len(r.rows) == 0 {
		return io.EOF
	}
	copy(values, r.rows[0])
	r.rows = r.rows[1:]
	return nil
}
