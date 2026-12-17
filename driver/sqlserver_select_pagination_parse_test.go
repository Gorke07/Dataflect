package main

import (
	"errors"
	"testing"
)

func TestSQLServerSelectParsesOffsetFetch(t *testing.T) {
	cases := []struct {
		sql           string
		offset, fetch any
	}{
		{"SELECT id FROM fixture.events ORDER BY id OFFSET 0 ROWS", int64(0), nil},
		{"SELECT id FROM fixture.events ORDER BY id DESC OFFSET 100000 ROW FETCH NEXT 100000 ROWS ONLY;", int64(100_000), int64(100_000)},
		{"select e.id from fixture.events as e where e.id > {{minimum}} order by e.id offset {{skip}} rows fetch first {{take}} row only", sqlServerSelectParameter("skip"), sqlServerSelectParameter("take")},
		{"SELECT [offset], COUNT(*) AS total FROM fixture.events GROUP BY [offset] ORDER BY total DESC, [offset] OFFSET 000002 ROWS FETCH FIRST 1 ROW ONLY", int64(2), int64(1)},
		{"SELECT offset FROM fixture.events ORDER BY offset OFFSET {{n}} ROW FETCH NEXT {{n}} ROWS ONLY", sqlServerSelectParameter("n"), sqlServerSelectParameter("n")},
	}
	for _, tc := range cases {
		plan, err := parseSQLServerSelect(tc.sql)
		if err != nil || plan.page == nil || plan.page.offset != tc.offset || plan.page.fetch != tc.fetch || len(plan.sorts) == 0 {
			t.Errorf("%q: expected offset=%#v fetch=%#v after sorts, got %+v (%v)", tc.sql, tc.offset, tc.fetch, plan, err)
		}
	}
	plan, err := parseSQLServerSelect("SELECT TOP 2 offSet FROM fixture.events ORDER BY offSet")
	if err != nil || plan.page != nil || plan.top == nil || *plan.top != 2 {
		t.Fatalf("ordinary TOP or identifier changed: %+v (%v)", plan, err)
	}
}

func TestSQLServerSelectRejectsUnsupportedOffsetFetch(t *testing.T) {
	const unordered = "SELECT id FROM fixture.events"
	const ordered = unordered + " ORDER BY id"
	for _, sql := range []string{
		unordered + " OFFSET 1 ROWS",
		ordered + " FETCH NEXT 1 ROW ONLY",
		"SELECT TOP (0) id FROM fixture.events ORDER BY id OFFSET 0 ROWS",
		"SELECT COUNT(*) FROM fixture.events ORDER BY count OFFSET 0 ROWS",
		"SELECT id, COUNT(*) AS total FROM fixture.events GROUP BY id OFFSET 0 ROWS",
		ordered + " OFFSET 100001 ROWS",
		ordered + " OFFSET -1 ROWS",
		ordered + " OFFSET +1 ROWS",
		ordered + " OFFSET '1' ROWS",
		ordered + " OFFSET (1) ROWS",
		ordered + " OFFSET 1+1 ROWS",
		ordered + " OFFSET 1ROW",
		ordered + " OFFSET 1 ROWS FETCH NEXT 0 ROWS ONLY",
		ordered + " OFFSET 1 ROWS FETCH NEXT 100001 ROWS ONLY",
		ordered + " OFFSET 1 ROWS FETCH NEXT NULL ROWS ONLY",
		ordered + " OFFSET 1 ROWS FETCH NEXT 1 ROWS WITH TIES",
		ordered + " OFFSET 1 ROWS FETCH NEXT 1 ROWS",
		ordered + " OFFSET 1 ROWS FETCH 1 ROWS ONLY",
		ordered + " OFFSET {{bad name}} ROWS",
		ordered + " OFFSET 1 ROWS FETCH NEXT {{x}} + 1 ROWS ONLY",
		ordered + " OFFSET 1 ROWS OFFSET 2 ROWS",
		ordered + " OFFSET 0 ROWS; SELECT id FROM fixture.events",
	} {
		if _, err := parseSQLServerSelect(sql); !errors.Is(err, errSQLServerUnsupportedSelect) {
			t.Errorf("%q: expected unsupported SELECT, got %v", sql, err)
		}
	}
}
