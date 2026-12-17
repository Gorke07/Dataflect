package main

import (
	"database/sql"
	"errors"
	"fmt"
	"reflect"
	"strings"
	"testing"
)

func TestSQLServerSelectMembershipBindsEachItemAndPreservesNull(t *testing.T) {
	const input = "SELECT x.id FROM fixture.items AS x WHERE (x.id NOT IN (7, NULL, {{missing}}, {{key}}) OR x.id IN ({{key}})) AND x.tick IN ('2024-02-29T00:00:00.0000001',{{instant}}) ORDER BY x.id"
	_, names, err := prepareSQLServerSelect(input, nil)
	if err != nil || !reflect.DeepEqual(names, []string{"missing", "key", "instant"}) {
		t.Fatalf("unexpected membership parameter discovery: %v (%v)", names, err)
	}
	values := map[string]queryParameter{
		"missing": {Kind: "null"},
		"key":     {Kind: "integer", Text: "-42"},
		"instant": {Kind: "text", Text: "2024-02-29T00:00:00.0000002"},
	}
	plan, _, err := prepareSQLServerSelect(input, values)
	if err != nil {
		t.Fatal(err)
	}
	columns := []sqlServerColumn{{name: "id", typeID: 127, readable: true}, {name: "tick", typeID: sqlServerTypeDateTime2, readable: true}}
	preview, previewArgs, _, _, err := buildSQLServerSelect(plan, columns)
	exported, exportArgs, _, exportErr := buildSQLServerExport(plan, columns, nil)
	const where = " WHERE ([cy_src].[id] NOT IN (@term0_0,NULL,NULL,@term0_3) OR [cy_src].[id] IN (@term1_0))" +
		" AND [cy_src].[tick] IN (CONVERT(datetime2(7),@term2_0,126),CONVERT(datetime2(7),@term2_1,126))" +
		" ORDER BY [cy_src].[id] ASC OPTION (EXPAND VIEWS)"
	wantArgs := []any{sql.Named("term0_0", int64(7)), sql.Named("term0_3", int64(-42)), sql.Named("term1_0", int64(-42)),
		sql.Named("term2_0", "2024-02-29T00:00:00.0000001"), sql.Named("term2_1", values["instant"].Text)}
	if err != nil || exportErr != nil || !strings.HasSuffix(preview, where) || !strings.HasSuffix(exported, where) ||
		!reflect.DeepEqual(previewArgs, wantArgs) || !reflect.DeepEqual(exportArgs, wantArgs) ||
		strings.Contains(preview+exported, "2024-02-29") {
		t.Fatalf("preview/export did not preserve native membership and named bindings: %q, %q (%v, %v)", preview, exported, err, exportErr)
	}
}

func TestSQLServerSelectMembershipRejectsBadSyntaxAndExcessNamesBeforeConnection(t *testing.T) {
	const prefix = "SELECT id FROM fixture.items WHERE "
	names := make([]string, maxQueryParameterNames+1)
	for index := range names {
		names[index] = fmt.Sprintf("{{p%d}}", index)
	}
	statementWithNames := func(count int) string {
		return prefix + "id IN (" + strings.Join(names[:16], ",") + ") OR id NOT IN (" + strings.Join(names[16:count], ",") + ")"
	}
	_, found, err := prepareSQLServerSelect(statementWithNames(maxQueryParameterNames), nil)
	if err != nil || len(found) != maxQueryParameterNames || found[0] != "p0" || found[len(found)-1] != "p23" {
		t.Fatalf("exact parameter limit was not accepted in order: %v (%v)", found, err)
	}
	repeated := "id IN (" + strings.Repeat("{{key}},", sqlServerSelectListLimit-1) + "{{key}})"
	_, found, err = prepareSQLServerSelect(prefix+repeated+strings.Repeat(" OR "+repeated, dataFilterLimit-1), nil)
	if err != nil || !reflect.DeepEqual(found, []string{"key"}) {
		t.Fatalf("repeated list operands did not share one parameter name: %v (%v)", found, err)
	}
	for _, statement := range []string{
		prefix + "id IN " + "{{x}}",
		prefix + "id IN ()",
		prefix + "id NOT IN (1,)",
		prefix + "id IN (,NULL)",
		prefix + "id IN (1,,2)",
		prefix + "id IN (1" + strings.Repeat(",1", sqlServerSelectListLimit) + ")",
		prefix + "id IN ((1))",
		prefix + "id IN (1 + 2)",
		prefix + "id IN (label)",
		prefix + "id IN (SELECT id FROM fixture.items)",
		prefix + "id NOT IN (1, NULL",
		prefix + "id NOT IN (NULLx)",
		prefix + repeated + strings.Repeat(" OR "+repeated, dataFilterLimit),
		statementWithNames(maxQueryParameterNames + 1),
	} {
		if _, names, err := prepareSQLServerSelect(statement, nil); !errors.Is(err, errSQLServerUnsupportedSelect) || len(names) != 0 {
			t.Errorf("unsupported membership reached parameter discovery or connection: %q (%v, %v)", statement, names, err)
		}
	}
}

func TestSQLServerSelectMembershipChecksEveryEntryAgainstCatalog(t *testing.T) {
	for _, test := range []struct {
		typeID int
		value  any
		want   bool
	}{
		{127, int64(1), true}, {127, "1", false}, {127, true, false},
		{104, true, true}, {59, float64(0.25), true},
		{231, "NULL", true}, {231, int64(1), false},
		{sqlServerTypeDate, "0001-01-01", true}, {sqlServerTypeDate, "1900-02-29", false},
		{sqlServerTypeDate, "2024-02-29T00:00:00", false},
		{sqlServerTypeDateTime2, "2024-02-29", false}, {sqlServerTypeDateTime2, "2024-02-29T00:00:00.1", true},
		{61, "2024-02-29T00:00:00", false},
	} {
		for _, operator := range []sqlServerSelectOperator{sqlServerSelectIn, sqlServerSelectNotIn} {
			filter := sqlServerSelectFilter{column: "candidate", operator: operator, value: sqlServerSelectList{sqlServerSelectBoundNull{}, test.value}}
			if got := sqlServerSelectPredicateFits(sqlServerColumn{typeID: test.typeID}, filter); got != test.want {
				t.Errorf("type %d %s value %#v: got %v want %v", test.typeID, operator, test.value, got, test.want)
			}
		}
	}
}

func TestSQLServerSelectMembershipTypesAllNullTemporalLists(t *testing.T) {
	const input = "SELECT id FROM fixture.items WHERE day NOT IN (NULL,{{empty}}) OR tick IN ({{empty}}, NULL)"
	plan, _, err := prepareSQLServerSelect(input, map[string]queryParameter{"empty": {Kind: "null"}})
	if err != nil {
		t.Fatal(err)
	}
	columns := []sqlServerColumn{{name: "id", typeID: 127, readable: true}, {name: "day", typeID: sqlServerTypeDate, readable: true},
		{name: "tick", typeID: sqlServerTypeDateTime2, readable: true}}
	preview, previewArgs, _, _, err := buildSQLServerSelect(plan, columns)
	exported, exportArgs, _, exportErr := buildSQLServerExport(plan, columns, nil)
	const where = " WHERE [cy_src].[day] NOT IN (CONVERT(date,NULL,23),CONVERT(date,NULL,23))" +
		" OR [cy_src].[tick] IN (CONVERT(datetime2(7),NULL,126),CONVERT(datetime2(7),NULL,126)) OPTION (EXPAND VIEWS)"
	if err != nil || exportErr != nil || !strings.HasSuffix(preview, where) || !strings.HasSuffix(exported, where) ||
		len(previewArgs) != 0 || len(exportArgs) != 0 {
		t.Fatalf("temporal membership did not preserve typed NULL operands: %q, %q (%v, %v)", preview, exported, err, exportErr)
	}
}
