package main

import (
	"errors"
	"reflect"
	"strings"
	"testing"
)

func TestSQLServerSelectParsesBoundedTypedGrammar(t *testing.T) {
	plan, err := parseSQLServerSelect(" \tSeLeCt [user]]id], label, [FROM]\nFROM [catalog.schema].[literal]]table] " +
		"WHERE [user]]id] = -9223372036854775808 AND label=N'çağrı '' -- /* ; EXEC' AND [FROM] IS NULL " +
		"ORDER BY label DESC, [user]]id] ASC;\r\n")
	want := sqlServerSelect{
		item:    object{Schema: "catalog.schema", Name: "literal]table"},
		columns: []string{"user]id", "label", "FROM"},
		filters: []sqlServerSelectFilter{{"user]id", sqlServerSelectEqual, int64(-9223372036854775808)}, {"label", sqlServerSelectEqual, "çağrı ' -- /* ; EXEC"}, {"FROM", sqlServerSelectIsNull, nil}},
		sorts:   []remoteBrowseSort{{Column: "label", Descending: true}, {Column: "user]id"}},
	}
	if err != nil || !reflect.DeepEqual(plan, want) {
		t.Fatalf("parser did not preserve typed SELECT plan: %+v, %v", plan, err)
	}
	plan, err = parseSQLServerSelect("SELECT*FROM fixture.events WHERE id=+9223372036854775807 AND label='' ORDER BY id")
	want = sqlServerSelect{
		item:    object{Schema: "fixture", Name: "events"},
		star:    true,
		filters: []sqlServerSelectFilter{{"id", sqlServerSelectEqual, int64(9223372036854775807)}, {"label", sqlServerSelectEqual, ""}},
		sorts:   []remoteBrowseSort{{Column: "id"}},
	}
	if err != nil || !reflect.DeepEqual(plan, want) {
		t.Fatalf("parser did not preserve literal limits: %+v, %v", plan, err)
	}
}

func TestSQLServerSelectParsesTypedComparisonsAndNullTests(t *testing.T) {
	for _, test := range []struct {
		predicate string
		operator  sqlServerSelectOperator
		value     any
	}{
		{"<>0", sqlServerSelectNotEqual, int64(0)},
		{"!= N'çağrı'", sqlServerSelectNotEqual, "çağrı"},
		{"< -9223372036854775808", sqlServerSelectLess, int64(-9223372036854775808)},
		{"<= 0", sqlServerSelectLessEqual, int64(0)},
		{"> -42", sqlServerSelectGreater, int64(-42)},
		{">=+9223372036854775807", sqlServerSelectGreaterEqual, int64(9223372036854775807)},
		{" is\tNoT\nnull", sqlServerSelectIsNotNull, nil},
	} {
		t.Run(test.predicate, func(t *testing.T) {
			plan, err := parseSQLServerSelect("SELECT * FROM fixture.events WHERE [check]" + test.predicate + " AND id=1 ORDER BY id;")
			want := []sqlServerSelectFilter{{"check", test.operator, test.value}, {"id", sqlServerSelectEqual, int64(1)}}
			if err != nil || !reflect.DeepEqual(plan.filters, want) {
				t.Fatalf("expected typed filters: got %+v, %v", plan.filters, err)
			}
		})
	}
}

func TestSQLServerSelectParsesOnlyBoundedLikePatterns(t *testing.T) {
	statement := "SELECT [LIKE] FROM fixture.events WHERE [LIKE] LiKe N'O''Brien%[_]' AND label NoT\nLIKE {{pattern}}"
	plan, err := parseSQLServerSelect(statement)
	want := []sqlServerSelectFilter{{"LIKE", sqlServerSelectLike, "O'Brien%[_]"}, {"label", sqlServerSelectNotLike, sqlServerSelectParameter("pattern")}}
	if err != nil || !reflect.DeepEqual(plan.filters, want) {
		t.Fatalf("incorrect literal or named LIKE operand: %+v, %v", plan.filters, err)
	}
	for _, test := range []struct {
		pattern string
		valid   bool
	}{
		{"", true},
		{strings.Repeat("%", 4_000), true},
		{strings.Repeat("x", 4_001), false},
		{strings.Repeat("x", 3_998) + "𐐀", true},
		{strings.Repeat("x", 3_999) + "𐐀", false},
		{strings.Repeat("é", 2_048), true},
		{strings.Repeat("é", 2_049), false},
	} {
		_, err := parseSQLServerSelect("SELECT id FROM fixture.events WHERE label LIKE '" + test.pattern + "'")
		if (err == nil) != test.valid {
			t.Errorf("LIKE pattern of %d UTF-8 bytes: valid=%t, got %v", len(test.pattern), test.valid, err)
		}
	}
}

func TestSQLServerSelectParsesOnlyBoundedTopCounts(t *testing.T) {
	for _, test := range []struct {
		input string
		want  int
	}{
		{"TOP 0", 0}, {"TOP (1)", 1}, {"tOp(\n000002\t)", 2}, {"TOP (100000)", 100_000},
	} {
		plan, err := parseSQLServerSelect("SELECT " + test.input + " [TOP] FROM fixture.events WHERE id >= 1 ORDER BY id;")
		if err != nil || plan.top == nil || *plan.top != test.want || !reflect.DeepEqual(plan.columns, []string{"TOP"}) {
			t.Errorf("%s: expected count %d and the bracketed TOP identifier, got %+v, %v", test.input, test.want, plan, err)
		}
	}
	plan, err := parseSQLServerSelect("SELECT [TOP] FROM fixture.events")
	if err != nil || plan.top != nil || !reflect.DeepEqual(plan.columns, []string{"TOP"}) {
		t.Fatalf("bracketed projection was mistaken for TOP: %+v, %v", plan, err)
	}
}

func TestSQLServerSelectResolvesOnlyTheDeclaredAlias(t *testing.T) {
	for _, test := range []struct {
		aliased   string
		canonical string
	}{
		{
			"SELECT TOP (2) r.id, label FROM fixture.events AS [r] WHERE r.id >= {{floor}} AND [r].label NOT LIKE N'x%' ORDER BY r.id DESC;",
			"SELECT TOP (2) id, label FROM fixture.events WHERE id >= {{floor}} AND label NOT LIKE N'x%' ORDER BY id DESC;",
		},
		{
			"SELECT [order]]items].* FROM fixture.events AS [order]]items] WHERE [order]]items].label IS NOT NULL;",
			"SELECT * FROM fixture.events WHERE label IS NOT NULL;",
		},
		{
			"SELECT [AS] . [id] FROM fixture.events as [AS] ORDER BY id;",
			"SELECT id FROM fixture.events ORDER BY id;",
		},
		{
			"SELECT * FROM fixture.events AS e WHERE id=1;",
			"SELECT * FROM fixture.events WHERE id=1;",
		},
	} {
		want, err := parseSQLServerSelect(test.canonical)
		if err != nil {
			t.Fatal(err)
		}
		got, err := parseSQLServerSelect(test.aliased)
		if err != nil || !reflect.DeepEqual(got, want) {
			t.Errorf("alias changed the typed plan for %q: got %+v, %v; want %+v", test.aliased, got, err, want)
		}
	}
}

func TestSQLServerSelectFailsClosedOutsideGrammar(t *testing.T) {
	for _, test := range []string{
		"",
		"SELECT",
		"SELECT * FROM",
		"SELECTX * FROM fixture.events",
		"SELECT * FROM events",
		"SELECT * FROM fixture..events",
		"SELECT * FROM db.fixture.events",
		"SELECT * FROM [server].[db].[fixture].[events]",
		"SELECT * FROM fixture.[#session]",
		"SELECT * INTO fixture.copy FROM fixture.events",
		"SELECT * FROM fixture.events INTO fixture.copy",
		"SELECT * FROM fixture.events WITH (NOLOCK)",
		"SELECT * FROM fixture.events e",
		"SELECT * FROM fixture.events AS",
		"SELECT * FROM fixture.events AS WHERE",
		"SELECT * FROM fixture.events AS {{alias}}",
		"SELECT e.id FROM fixture.events AS E",
		"SELECT e.id FROM fixture.events AS [other]",
		"SELECT e.id FROM fixture.events AS e WHERE other.id=1",
		"SELECT e.id FROM fixture.events AS e ORDER BY other.id",
		"SELECT e.id, other.label FROM fixture.events AS e",
		"SELECT e.id, id FROM fixture.events AS e",
		"SELECT e.* FROM fixture.events",
		"SELECT e.*, id FROM fixture.events AS e",
		"SELECT id, e.* FROM fixture.events AS e",
		"SELECT * FROM fixture.events AS e WHERE e.*=1",
		"SELECT * FROM fixture.events AS e ORDER BY e.*",
		"SELECT * FROM fixture.events AS e ORDER BY e.id, id",
		"SELECT * FROM fixture.events AS e WITH (NOLOCK)",
		"SELECT * FROM fixture.events AS e JOIN fixture.detail AS d ON 1=1",
		"SELECT e.id.value FROM fixture.events AS e",
		"SELECT * FROM fixture.events AS e WHERE e.id=other.id",
		"SELECT * FROM fixture.events JOIN fixture.secret ON 1=1",
		"SELECT * FROM fixture.events; DROP TABLE fixture.events",
		"SELECT * FROM fixture.events; SELECT * FROM fixture.events",
		"SELECT * FROM fixture.events;;",
		"SELECT * FROM fixture.events UNION SELECT * FROM fixture.secret",
		"SELECT * FROM fixture.events -- text",
		"SELECT * FROM /* text */ fixture.events",
		"-- text\n SELECT * FROM fixture.events",
		"SELECT TOP (1) PERCENT * FROM fixture.events",
		"SELECT TOP (1) PERCENT FROM fixture.events",
		"SELECT TOP (1) WITH TIES * FROM fixture.events ORDER BY id",
		"SELECT TOP (-1) * FROM fixture.events",
		"SELECT TOP +1 * FROM fixture.events",
		"SELECT TOP (100001) * FROM fixture.events",
		"SELECT TOP 0000000 * FROM fixture.events",
		"SELECT TOP ١ * FROM fixture.events",
		"SELECT TOP (2+3) * FROM fixture.events",
		"SELECT TOP ((2)) * FROM fixture.events",
		"SELECT TOP (2.0) * FROM fixture.events",
		"SELECT TOP (2e1) * FROM fixture.events",
		"SELECT TOP (0x1) * FROM fixture.events",
		"SELECT TOP ( /* comment */ 1) * FROM fixture.events",
		"SELECT TOP (@limit) * FROM fixture.events",
		"SELECT TOP {{limit}} * FROM fixture.events",
		"SELECT TOP ('1') * FROM fixture.events",
		"SELECT TOP () * FROM fixture.events",
		"SELECT TOP (1 * FROM fixture.events",
		"SELECT TOP (1) TOP (2) * FROM fixture.events",
		"SELECT TOP (1) * FROM fixture.events ORDER BY id OFFSET 0 ROWS",
		"SELECT TOP (1) * FROM fixture.events; UPDATE fixture.events SET id=1",
		"SELECT label AS renamed FROM fixture.events",
		"SELECT e.label FROM fixture.events",
		"SELECT label, label FROM fixture.events",
		"SELECT label, FROM fixture.events",
		"SELECT label+'suffix' FROM fixture.events",
		"SELECT \"quoted\" FROM fixture.events",
		"SELECT * FROM fixture.events WHERE id=@id",
		"SELECT * FROM fixture.events WHERE {{column}}=1",
		"SELECT {{id}} FROM fixture.events",
		"SELECT * FROM fixture.{{table}}",
		"SELECT * FROM fixture.events ORDER BY {{id}}",
		"SELECT * FROM fixture.events WHERE id={{ id }}",
		"SELECT * FROM fixture.events WHERE id={{0id}}",
		"SELECT * FROM fixture.events WHERE id={{id}}AND id=1",
		"SELECT * FROM fixture.events WHERE id={{id}} + 2",
		"SELECT * FROM fixture.events WHERE id={{id}}; DELETE FROM fixture.events",
		"SELECT * FROM fixture.events WHERE id=(SELECT id FROM fixture.secret)",
		"SELECT * FROM fixture.events WHERE id=1 AND",
		"SELECT * FROM fixture.events WHERE id=9223372036854775808",
		"SELECT * FROM fixture.events WHERE id=-9223372036854775809",
		"SELECT * FROM fixture.events WHERE id=1.",
		"SELECT * FROM fixture.events WHERE id=0x01",
		"SELECT * FROM fixture.events WHERE id=1e2",
		"SELECT * FROM fixture.events WHERE id=1-2",
		"SELECT * FROM fixture.events WHERE id=-",
		"SELECT * FROM fixture.events WHERE id=NULL",
		"SELECT * FROM fixture.events WHERE id IS NOT TRUE",
		"SELECT * FROM fixture.events WHERE id IS NOTNULL",
		"SELECT * FROM fixture.events WHERE id IS NOT NULL=1",
		"SELECT * FROM fixture.events WHERE id IS NOT NULL; UPDATE fixture.events SET id=1",
		"SELECT * FROM fixture.events WHERE id IS /* unsafe gap */ NOT NULL",
		"SELECT * FROM fixture.events WHERE id IS NOT -- unsafe gap\nNULL",
		"SELECT * FROM fixture.events WHERE id>='not numeric'",
		"SELECT * FROM fixture.events WHERE id<=N'not numeric'",
		"SELECT * FROM fixture.events WHERE label>'alpha'",
		"SELECT * FROM fixture.events WHERE id>=9223372036854775808",
		"SELECT * FROM fixture.events WHERE id< -9223372036854775809",
		"SELECT * FROM fixture.events WHERE id!==1",
		"SELECT * FROM fixture.events WHERE id!<1",
		"SELECT * FROM fixture.events WHERE id!>1",
		"SELECT * FROM fixture.events WHERE id< >1",
		"SELECT * FROM fixture.events WHERE id> =1",
		"SELECT * FROM fixture.events WHERE id<>NULL",
		"SELECT * FROM fixture.events WHERE id>=1+1",
		"SELECT * FROM fixture.events WHERE id<=other_id",
		"SELECT * FROM fixture.events WHERE id<>/* unsafe gap */ 2",
		"SELECT * FROM fixture.events WHERE id < (SELECT id FROM fixture.secret)",
		"SELECT * FROM fixture.events WHERE label LIKE 42",
		"SELECT * FROM fixture.events WHERE label NOT LIKE NULL",
		"SELECT * FROM fixture.events WHERE label NOTLIKE 'x'",
		"SELECT * FROM fixture.events WHERE label NOT /* comment */ LIKE 'x'",
		"SELECT * FROM fixture.events WHERE label LIKE @pattern",
		"SELECT * FROM fixture.events WHERE label LIKE '{{unused}}' + '%'",
		"SELECT * FROM fixture.events WHERE label LIKE other_column",
		"SELECT * FROM fixture.events WHERE label LIKE 'a%' ESCAPE '!'",
		"SELECT * FROM fixture.events WHERE label LIKE 'a%' OR 1=1",
		"SELECT * FROM fixture.events WHERE label=N'' + N'bad'",
		"SELECT * FROM fixture.events WHERE label='first' 'second'",
		"SELECT * FROM fixture.events WHERE label='unterminated",
		"SELECT * FROM fixture.events WHERE label='bad\x00value'",
		"SELECT * FROM fixture.events WHERE label='bad\xffvalue'",
		"SELECT * FROM fixture.events ORDER BY label DESC NULLS LAST",
		"SELECT * FROM fixture.events ORDER BY label, label",
		"SELECT * FROM fixture.events ORDER BY label,",
		"SELECT * FROM fixture.events ORDER BY 1",
		"SELECT * FROM fixture.events OPTION (RECOMPILE)",
		"SELECT [unterminated FROM fixture.events",
		"SELECT * FROM fixture.[events]]; DROP TABLE fixture.events",
		"SELECT * FROM fixture.[" + strings.Repeat("𐐀", 65) + "]",
		"SELECT * FROM fixture.events WHERE label='" + strings.Repeat("ı", sqlServerSelectTextBytes/2+1) + "'",
		strings.Repeat(" ", sqlServerSelectInputBytes) + "SELECT * FROM fixture.events",
		"WITH e AS (SELECT * FROM fixture.events) SELECT * FROM e",
		"EXEC fixture.events",
	} {
		plan, err := parseSQLServerSelect(test)
		if !errors.Is(err, errSQLServerUnsupportedSelect) || !reflect.DeepEqual(plan, sqlServerSelect{}) {
			t.Errorf("input of %d bytes accepted or returned a partial plan: %.100q", len(test), test)
		}
	}
}

func TestSQLServerSelectEnforcesProjectionAndClauseCaps(t *testing.T) {
	fields := make([]string, columnLimit+1)
	for i := range fields {
		fields[i] = "field" + strings.Repeat("_", i)
	}
	source := " FROM fixture.events"
	const prompt = "SELECT * FROM fixture.events"
	if _, err := parseSQLServerSelect("SELECT " + strings.Join(fields[:columnLimit], ",") + source); err != nil {
		t.Fatalf("largest allowed projection: %v", err)
	}
	for _, text := range []string{
		"SELECT " + strings.Join(fields, ",") + source,
		prompt + " WHERE col=1" + strings.Repeat(" AND col=1", dataFilterLimit),
		prompt + " ORDER BY " + strings.Join(fields[:dataSortLimit+1], ","),
	} {
		if _, err := parseSQLServerSelect(text); !errors.Is(err, errSQLServerUnsupportedSelect) {
			t.Errorf("supported excess SELECT components: %s", text)
		}
	}
}
