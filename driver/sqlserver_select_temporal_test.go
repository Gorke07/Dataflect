package main

import (
	"database/sql"
	"errors"
	"reflect"
	"strings"
	"testing"
)

func TestSQLServerSelectTemporalComparisonsShareBoundPreviewAndExport(t *testing.T) {
	const statement = "SELECT x.id FROM fixture.items AS x WHERE (x.day >= {{floor}} AND x.tick < N'2000-02-29T12:00:00.0000002') OR x.tick <> {{end}} ORDER BY x.id"
	_, names, err := prepareSQLServerSelect(statement, nil)
	if err != nil || !reflect.DeepEqual(names, []string{"floor", "end"}) {
		t.Fatalf("unexpected parameter discovery: %v, %v", names, err)
	}
	plan, _, err := prepareSQLServerSelect(statement, map[string]queryParameter{
		"floor": {Kind: "text", Text: "2000-02-29"},
		"end":   {Kind: "text", Text: "2000-02-29T12:00:00.0000001"},
	})
	if err != nil {
		t.Fatal(err)
	}
	columns := []sqlServerColumn{
		{name: "id", typeID: 127, readable: true},
		{name: "day", typeID: sqlServerTypeDate, readable: true},
		{name: "tick", typeID: sqlServerTypeDateTime2, readable: true},
	}
	preview, previewArgs, _, _, err := buildSQLServerSelect(plan, columns)
	export, exportArgs, _, exportErr := buildSQLServerExport(plan, columns, nil)
	const where = " WHERE ([cy_src].[day] >= CONVERT(date,@term0,23) AND [cy_src].[tick] < CONVERT(datetime2(7),@term1,126)) OR [cy_src].[tick] <> CONVERT(datetime2(7),@term2,126) ORDER BY [cy_src].[id] ASC OPTION (EXPAND VIEWS)"
	wantArgs := []any{sql.Named("term0", "2000-02-29"), sql.Named("term1", "2000-02-29T12:00:00.0000002"),
		sql.Named("term2", "2000-02-29T12:00:00.0000001")}
	if err != nil || exportErr != nil || !strings.HasSuffix(preview, where) || !strings.HasSuffix(export, where) ||
		!reflect.DeepEqual(previewArgs, wantArgs) || !reflect.DeepEqual(exportArgs, wantArgs) ||
		strings.Contains(preview+export, "2000-02-29") {
		t.Fatalf("temporal preview/export did not use identical bound comparisons: %q, %q (%v, %v)", preview, export, err, exportErr)
	}
}

func TestSQLServerSelectTemporalComparisonRequiresExactCalendarAndColumnType(t *testing.T) {
	for _, test := range []struct {
		value string
		kind  int
	}{
		{"0001-01-01", sqlServerTypeDate},
		{"9999-12-31", sqlServerTypeDate},
		{"2000-02-29", sqlServerTypeDate},
		{"2024-02-29T00:00:00", sqlServerTypeDateTime2},
		{"2024-02-29T23:59:59.1", sqlServerTypeDateTime2},
		{"9999-12-31T23:59:59.9999999", sqlServerTypeDateTime2},
		{"0001-01-01T00:00:00", sqlServerTypeDateTime2},
		{"0000-01-01", 0},
		{"0000-01-01T00:00:00", 0},
		{"10000-01-01", 0},
		{"1900-02-29", 0},
		{"2024-04-31", 0},
		{"2024-2-29", 0},
		{"29/02/2024", 0},
		{"2024-02-29T24:00:00", 0},
		{"2024-02-29T00:60:00", 0},
		{"2024-02-29T00:00:60", 0},
		{"2024-02-29t00:00:00", 0},
		{"2024-02-29 00:00:00", 0},
		{"2024-02-29T00:00:00.", 0},
		{"2024-02-29T00:00:00.00000000", 0},
		{"2024-02-29T00:00:00.١", 0},
		{"2024-02-29T00:00:00,01", 0},
		{"2024-02-29T00:00:00Z", 0},
		{"2024-02-29T00:00:00+01:00", 0},
		{"2024-02-29T00:00:00 ", 0},
	} {
		t.Run(test.value, func(t *testing.T) {
			for _, op := range []sqlServerSelectOperator{sqlServerSelectEqual, sqlServerSelectNotEqual,
				sqlServerSelectLess, sqlServerSelectLessEqual, sqlServerSelectGreater, sqlServerSelectGreaterEqual} {
				filter := sqlServerSelectFilter{column: "instant", operator: op, value: test.value}
				for _, kind := range []int{sqlServerTypeDate, sqlServerTypeDateTime2, 41, 43, 58, 61, 127, 231} {
					want := kind == test.kind || kind == 231 && (op == sqlServerSelectEqual || op == sqlServerSelectNotEqual)
					if got := sqlServerSelectPredicateFits(sqlServerColumn{typeID: kind}, filter); got != want {
						t.Errorf("type %d with %q and %s: got %v, want %v", kind, test.value, op, got, want)
					}
				}
			}
		})
	}
	for _, statement := range []string{
		"SELECT day FROM fixture.items WHERE day < '2024-02-30'",
		"SELECT instant FROM fixture.items WHERE instant > '2024-02-29T00:00:00Z'",
	} {
		if _, err := parseSQLServerSelect(statement); !errors.Is(err, errSQLServerUnsupportedSelect) {
			t.Errorf("invalid temporal range literal reached catalog: %q (%v)", statement, err)
		}
	}
	if _, _, err := prepareSQLServerSelect("SELECT day FROM fixture.items WHERE day > {{floor}}",
		map[string]queryParameter{"floor": {Kind: "text", Text: "2024-02-30"}}); !errors.Is(err, errSQLServerUnsupportedSelect) {
		t.Fatalf("invalid temporal range parameter reached catalog: %v", err)
	}
}
