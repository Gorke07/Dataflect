package main

import (
	"database/sql"
	"database/sql/driver"
	"errors"
	"reflect"
	"regexp"
	"strings"
	"testing"
)

func TestSQLServerBrowseColumnsKeepsDecimalPrecisionAndScale(t *testing.T) {
	item := object{Schema: "report", Name: "orders", Kind: "table"}
	db := sql.OpenDB(sqlServerStructureMock(func(statement string, args []driver.NamedValue) (driver.Rows, error) {
		assertSQLServerStructureArgs(t, args, 0, item)
		if !strings.Contains(statement, "c.system_type_id,c.precision,c.scale") ||
			!strings.Contains(statement, sqlServerReadableStoredColumn) {
			t.Fatal("decimal metadata must use the same column permission witness")
		}
		return newSQLServerStructureRows(6,
			[]driver.Value{"id", int64(56), int64(10), int64(0), int64(1), true},
			[]driver.Value{"total", int64(106), int64(38), int64(8), int64(0), true},
			[]driver.Value{"fee", int64(108), int64(9), int64(2), int64(0), false}), nil
	}))
	defer db.Close()
	got, err := sqlServerBrowseColumns(t.Context(), db, item)
	want := []sqlServerColumn{
		{name: "id", typeID: 56, precision: 10, key: 1, readable: true},
		{name: "total", typeID: 106, precision: 38, scale: 8, readable: true},
		{name: "fee", typeID: 108, precision: 9, scale: 2},
	}
	if err != nil || !reflect.DeepEqual(got, want) {
		t.Fatalf("catalog columns = %+v (%v), want %+v", got, err, want)
	}
}

func TestSQLServerBrowseBuildsFixedBoundedPage(t *testing.T) {
	item := object{Schema: "report]s", Name: "orders.2026", Kind: "table"}
	columns := []sqlServerColumn{
		{name: "tenant", typeID: 56, key: 1, readable: true},
		{name: "id", typeID: 127, key: 2, readable: true},
		{name: "name]", typeID: 231, readable: true},
		{name: "payload", typeID: 165, readable: true},
		{name: "unsupported", typeID: 241, readable: true},
		{name: "ungranted", typeID: 231},
	}
	term := "literal [%_]; '東京'"
	settings := remoteBrowse{
		Page:    2,
		Search:  term,
		Filters: []remoteBrowseFilter{{Column: "name]", Value: term}},
		Sorts:   []remoteBrowseSort{{Column: "name]", Descending: true}, {Column: "tenant"}},
	}
	query, args, hidden, keyed, err := sqlServerPageQuery(item, columns, settings)
	if err != nil || !keyed || hidden != 1 {
		t.Fatalf("unexpected page result: keyed %v, hidden %v, err %v", keyed, hidden, err)
	}
	want := "SELECT [tenant],[id],SUBSTRING([name]]],1,193) AS [name]]],CONVERT(varbinary(65),SUBSTRING([payload],1,65)) AS [payload]" +
		" FROM [report]]s].[orders.2026] AS [cy_src] WHERE CHARINDEX(@term0,CONVERT(nvarchar(max),[name]]]) COLLATE Latin1_General_100_CI_AS_SC)>0" +
		" AND (CHARINDEX(@row_search,CONVERT(nvarchar(max),[cy_src].[tenant]) COLLATE Latin1_General_100_CI_AS_SC)>0" +
		" OR CHARINDEX(@row_search,CONVERT(nvarchar(max),[cy_src].[id]) COLLATE Latin1_General_100_CI_AS_SC)>0" +
		" OR CHARINDEX(@row_search,CONVERT(nvarchar(max),[cy_src].[name]]]) COLLATE Latin1_General_100_CI_AS_SC)>0)" +
		" ORDER BY [cy_src].[name]]] DESC,[cy_src].[tenant] ASC,[cy_src].[id] ASC OFFSET @row_offset ROWS FETCH NEXT 51 ROWS ONLY"
	if query != want {
		t.Fatalf("unexpected SQL: %q", query)
	}
	if !reflect.DeepEqual(args, []any{sql.Named("term0", term), sql.Named("row_search", term), sql.Named("row_offset", 100)}) {
		t.Fatalf("unexpected typed arguments: %+v", args)
	}
}

func TestSQLServerBrowseRequiresACompleteReadableKeyForLaterPages(t *testing.T) {
	item := object{Schema: "report", Name: "orders", Kind: "table"}
	columns := []sqlServerColumn{
		{name: "secret", typeID: 127, key: 1},
		{name: "id", typeID: 127, key: 2, readable: true},
	}
	if _, _, _, _, err := sqlServerPageQuery(item, columns, remoteBrowse{Page: 1}); !errors.Is(err, errSQLServerUnorderedPage) {
		t.Fatalf("partial key permitted paging: %v", err)
	}
	query, _, _, keyed, err := sqlServerPageQuery(item, columns, remoteBrowse{})
	if err != nil || keyed || query != "SELECT TOP (51) [id] FROM [report].[orders] AS [cy_src]" {
		t.Fatalf("unexpected bounded keyless query: %q %v %v", query, keyed, err)
	}
	for _, invalid := range []remoteBrowse{
		{Filters: []remoteBrowseFilter{{Column: "secret", Value: "value"}}},
		{Filters: []remoteBrowseFilter{{Column: "ID", Value: "value"}}},
		{Sorts: []remoteBrowseSort{{Column: "id"}, {Column: "id"}}},
		{Filters: []remoteBrowseFilter{{Column: "id", Value: "bad\x00value"}}},
		{Search: "bad\x00value"},
	} {
		if _, _, _, _, err := sqlServerPageQuery(item, columns, invalid); err == nil {
			t.Fatalf("invalid browse settings accepted: %#v", invalid)
		}
	}
}

func TestSQLServerBrowseOrdersByTheFullPrimaryKeyInsteadOfItsPreview(t *testing.T) {
	item := object{Schema: "report", Name: "orders", Kind: "table"}
	columns := []sqlServerColumn{{name: "external_id", typeID: 231, key: 1, readable: true}}
	query, _, _, keyed, err := sqlServerPageQuery(item, columns, remoteBrowse{Page: 1})
	const want = "SELECT SUBSTRING([external_id],1,193) AS [external_id] FROM [report].[orders] AS [cy_src]" +
		" ORDER BY [cy_src].[external_id] ASC OFFSET @row_offset ROWS FETCH NEXT 51 ROWS ONLY"
	if err != nil || !keyed || query != want {
		t.Fatalf("unexpected browse query for a long text key: %q, keyed %v, err %v", query, keyed, err)
	}
}

func TestSQLServerIdentifierUsesCodeUnitLimitAndSafeBrackets(t *testing.T) {
	if !validSQLServerIdentifier(strings.Repeat("😀", 64)) || validSQLServerIdentifier(strings.Repeat("😀", 65)) ||
		validSQLServerIdentifier("control\u202e") || validSQLServerIdentifier("nul\x00") {
		t.Fatal("SQL Server sysname validation did not enforce exact UTF-16 bounds")
	}
	if got := sqlServerIdentifier("a].[b"); got != "[a]].[b]" {
		t.Fatalf("identifier quoting crossed a component boundary: %q", got)
	}
}

// HAS_PERMS_BY_NAME parses its sub-securable as an identifier. An unquoted
// column such as "row]id" or "qty] --" yields NULL, which silently hid the
// column from previews, completion, relationships, structure and edits.
func TestSQLServerColumnPermissionChecksQuoteTheColumnName(t *testing.T) {
	call := regexp.MustCompile(`HAS_PERMS_BY_NAME\((?:[^()]|\([^()]*\))*,'COLUMN'\)`)
	quoted := regexp.MustCompile(`^HAS_PERMS_BY_NAME\(QUOTENAME\([a-z]+\.name\)\+N'\.'\+QUOTENAME\([a-z]+\.name\),'OBJECT','(SELECT|UPDATE)',QUOTENAME\([a-z]+\.name\),'COLUMN'\)$`)
	for name, statement := range map[string]string{
		"select permission":  sqlServerSelectPermission,
		"relationships":      sqlServerRelationshipQuery,
		"structure":          sqlServerStructureConstraintQuery,
		"edit column proof":  sqlServerEditColumnProofBase,
		"browse and catalog": sqlServerReadableRelation + sqlServerReadableStoredColumn,
	} {
		calls := call.FindAllString(statement, -1)
		if len(calls) == 0 {
			t.Fatalf("%s has no column permission check", name)
		}
		for _, check := range calls {
			if !quoted.MatchString(check) {
				t.Errorf("%s passes an unquoted column to HAS_PERMS_BY_NAME: %s", name, check)
			}
		}
	}
}
