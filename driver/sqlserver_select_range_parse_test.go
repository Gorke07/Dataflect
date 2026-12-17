package main

import (
	"errors"
	"reflect"
	"testing"
)

func TestSQLServerSelectParsesBetweenBoundsAndBooleanConnectors(t *testing.T) {
	const prefix = "SELECT e.id FROM fixture.events AS e WHERE "
	for _, tc := range []struct {
		predicate string
		operator  sqlServerSelectOperator
		bounds    sqlServerSelectRange
		where     []sqlServerWhereToken
		filters   int
	}{
		{"e.id BETWEEN -9223372036854775808 AND +9223372036854775807", sqlServerSelectBetween,
			sqlServerSelectRange{int64(-9223372036854775808), int64(9223372036854775807)}, nil, 1},
		{"e.day not between N'2024-02-29' and '2024-03-01'", sqlServerSelectNotBetween,
			sqlServerSelectRange{"2024-02-29", "2024-03-01"}, nil, 1},
		{"e.clock BETWEEN '2024-02-29T08:09:10.1234567' AND {{end}}", sqlServerSelectBetween,
			sqlServerSelectRange{"2024-02-29T08:09:10.1234567", sqlServerSelectParameter("end")}, nil, 1},
		{"(e.id NOT BETWEEN NULL AND {{upper}} OR e.id = 4) AND e.id > 0", sqlServerSelectNotBetween,
			sqlServerSelectRange{sqlServerSelectBoundNull{}, sqlServerSelectParameter("upper")},
			[]sqlServerWhereToken{sqlServerWhereOpen, sqlServerWherePredicate, sqlServerWhereOr, sqlServerWherePredicate,
				sqlServerWhereClose, sqlServerWhereAnd, sqlServerWherePredicate}, 3},
		{"e.id BETWEEN {{lower}} AND NULL AND e.id > 0", sqlServerSelectBetween,
			sqlServerSelectRange{sqlServerSelectParameter("lower"), sqlServerSelectBoundNull{}}, nil, 2},
	} {
		t.Run(tc.predicate, func(t *testing.T) {
			plan, err := parseSQLServerSelect(prefix + tc.predicate)
			if err != nil || len(plan.filters) != tc.filters || !reflect.DeepEqual(plan.where, tc.where) {
				t.Fatalf("unexpected predicate structure: %+v (%v)", plan, err)
			}
			filter := plan.filters[0]
			bounds, isRange := filter.value.(*sqlServerSelectRange)
			if !isRange || filter.operator != tc.operator || *bounds != tc.bounds {
				t.Fatalf("expected %s %#v, got %+v", tc.operator, tc.bounds, filter)
			}
		})
	}
}

func TestSQLServerSelectRejectsUnsupportedBetweenBounds(t *testing.T) {
	const prefix = "SELECT id FROM fixture.events WHERE id "
	for _, predicate := range []string{
		"BETWEEN 1",
		"BETWEEN 1 OR 2",
		"BETWEEN AND 2",
		"BETWEEN 1 AND",
		"BETWEEN 1 AND AND 2",
		"BETWEEN 1 AND 2.",
		"BETWEEN 1 AND 9223372036854775808",
		"BETWEEN 1 AND other_id",
		"BETWEEN 1 AND (SELECT id FROM fixture.events)",
		"BETWEEN 1+2 AND 3",
		"BETWEEN 1 AND 2 AND 3",
		"BETWEEN 1 AND {{limit}}+1",
		"BETWEEN 1 AND {{bad name}}",
		"BETWEEN {{limit}}AND 3",
		"BETWEEN 'alphabetical' AND 'comparison'",
		"BETWEEN '2023-02-29' AND '2024-02-29'",
		"BETWEEN '2024-02-29T12:00:00Z' AND '2024-02-29T13:00:00'",
		"NOTBETWEEN 1 AND 2",
		"NOT /* comment */ BETWEEN 1 AND 2",
		"NOT BETWEEN 1 AND 2; SELECT id FROM fixture.events",
	} {
		if _, err := parseSQLServerSelect(prefix + predicate); !errors.Is(err, errSQLServerUnsupportedSelect) {
			t.Errorf("%q: expected unsupported SELECT, got %v", predicate, err)
		}
	}
}
