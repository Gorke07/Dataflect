package main

import (
	"strings"
	"testing"
)

func TestQueryAtCursor(t *testing.T) {
	tests := []struct {
		name, engine, mode, marked, want string
	}{
		{"first token", "sqlite", "", "/* lead; */ ; ^SELECT 1;\nSELECT 2;", "SELECT 1;"},
		{"adjacent start wins", "sqlite", "", "SELECT 1;^SELECT 2;", "SELECT 2;"},
		{"final delimiter end", "sqlite", "", "SELECT 1;^ /* tail; */", "SELECT 1;"},
		{"statement without delimiter", "sqlite", "", "SELECT 1;\n SELECT '✓'^  ", "SELECT '✓'"},
		{"sqlite quote forms", "sqlite", "", "SELECT ';''^;' AS [br;acket], `b;``q`, \"d;\"\"q\";SELECT 2;", "SELECT ';'';' AS [br;acket], `b;``q`, \"d;\"\"q\";"},
		{"sqlite named suffix", "sqlite", "", "SELECT $name::arg(one;^two);SELECT 2;", "SELECT $name::arg(one;two);"},
		{"sqlite BOM", "sqlite", "", "\ufeff^SELECT 1;", "SELECT 1;"},
		{"postgres nested comments and dollar quotes", "postgres", "", "/* a; /* b; */ c; */ SELECT $é$雪;^中$é$, foo$bar$;SELECT 2;", "SELECT $é$雪;中$é$, foo$bar$;"},
		{"postgres empty dollar tag", "postgres", "", "SELECT $$;^$$;SELECT 2;", "SELECT $$;$$;"},
		{"postgres positional parameter", "postgres", "", "SELECT $1;^SELECT 2;", "SELECT 2;"},
		{"postgres escape string", "postgres", "", `SELECT E'a\';^b';SELECT 2;`, `SELECT E'a\';b';`},
		{"postgres escape continuation", "postgres", "", "SELECT E'a' -- join;\r\n '\\';^b';SELECT 2;", "SELECT E'a' -- join;\r\n '\\';b';"},
		{"postgres standard literal", "postgres", "", `SELECT 'ends in \';^SELECT 2;`, "SELECT 2;"},
		{"postgres CR comment", "postgres", "", "-- before;\r^SELECT 2;", "SELECT 2;"},
		{"mysql comment and default escapes", "mysql", "", "# ignored;\n-- ignored;\nSELECT 'a\\';^b';SELECT 2;", "SELECT 'a\\';b';"},
		{"mysql non-comment minus", "mysql", "", "SELECT 3--1;^SELECT 2;", "SELECT 2;"},
		{"mysql NO_BACKSLASH_ESCAPES", "mysql", "STRICT_TRANS_TABLES,NO_BACKSLASH_ESCAPES", `SELECT 'literal \';^SELECT 2;`, "SELECT 2;"},
		{"mysql double quoted strings escape", "mysql", "", `SELECT "a\";^b";SELECT 2;`, `SELECT "a\";b";`},
		{"mysql ANSI_QUOTES", "mysql", "ANSI_QUOTES", `SELECT "ident\";^SELECT 2;`, "SELECT 2;"},
		{"next draft can be incomplete", "postgres", "", "SELECT ^1;\nSELECT E'unclosed", "SELECT 1;"},
		{"client text in a literal", "mysql", "", "SELECT 'DELIMITER $$;/*M! x; */^';", "SELECT 'DELIMITER $$;/*M! x; */';"},
		{"semicolon in open quote inside CTE", "sqlite", "", "WITH sample AS (SELECT ';^' AS v) SELECT v FROM sample;", "WITH sample AS (SELECT ';' AS v) SELECT v FROM sample;"},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			cursor := strings.IndexByte(tt.marked, '^')
			script := strings.Replace(tt.marked, "^", "", 1)
			start := strings.Index(script, tt.want)
			want := querySpan{Start: start, End: start + len(tt.want)}
			got, err := queryAtCursor(tt.engine, tt.mode, script, cursor)
			if err != nil || got != want {
				t.Fatalf("queryAtCursor() = %+v, %v; want %+v", got, err, want)
			}
		})
	}
}

func TestQueryAtCursorRefusesAmbiguousSpans(t *testing.T) {
	tests := []struct {
		name, engine, marked, message string
	}{
		{"gap", "sqlite", "SELECT 1;^ \nSELECT 2;", "Place the cursor"},
		{"leading comment", "sqlite", "-- ^ comment\nSELECT 2;", "Place the cursor"},
		{"separators only", "sqlite", "; /* ignored */ ^;", "Place the cursor"},
		{"end in whitespace", "sqlite", "SELECT 1; \t^", "Place the cursor"},
		{"unfinished quote", "sqlite", "SELECT 'open; ^SELECT 2;", "Close the quoted SQL text"},
		{"unfinished bracket", "sqlite", "SELECT [open; ^SELECT 2;", "Close the bracketed"},
		{"unfinished comment", "postgres", "SELECT 1; /* outer /* inner */ ^SELECT 2;", "Close the SQL comment"},
		{"different dollar case", "postgres", "SELECT $a$open;$A$ ^SELECT 2;", "Close the dollar-quoted"},
		{"MySQL executable", "mysql", "/*! SELECT 1; */ ^SELECT 2;", "Executable MySQL comments"},
		{"MariaDB executable", "mysql", "/*m! SELECT 1; */ ^SELECT 2;", "Executable MySQL comments"},
		{"MySQL delimiter", "mysql", "DELIMITER $$\n SELECT ^1$$", "client scripts"},
		{"MySQL delimiter on another line", "mysql", "SELECT 1\n   DELIMITER $$\n SELECT ^2$$", "client scripts"},
		{"MySQL anonymous compound", "mysql", "BEGIN NOT ATOMIC SELECT 1; SELECT ^2; END;", "Procedural SQL"},
		{"SQLite trigger", "sqlite", "CREATE TRIGGER t AFTER UPDATE ON u BEGIN SELECT 1; SELECT ^2; END;", "Procedural SQL"},
		{"SQLite shell dot command", "sqlite", ".read x.sql\nSELECT ^2;", "SQL client commands"},
		{"PostgreSQL COPY data", "postgres", "COPY t FROM STDIN;\nSELECT ^1;\n\\.\n", "client scripts"},
		{"open expression", "postgres", "SELECT (1; SELECT ^2);", "open SQL expression"},
		{"psql command", "postgres", "\\set x 1\nSELECT ^1;", "SQL client commands"},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			cursor := strings.IndexByte(tt.marked, '^')
			script := strings.Replace(tt.marked, "^", "", 1)
			if got, err := queryAtCursor(tt.engine, "", script, cursor); err == nil || !strings.Contains(err.Error(), tt.message) || got != (querySpan{}) {
				t.Fatalf("queryAtCursor() = %+v, %v; want error containing %q", got, err, tt.message)
			}
		})
	}
}

func TestQueryAtCursorRejectsInvalidOffsetsAndSQL(t *testing.T) {
	for _, test := range []struct {
		script string
		cursor int
	}{
		{"SELECT '雪';", 9},
		{"SELECT 1;", -1},
		{"SELECT 1;", 10},
		{"SELECT \x00", 0},
		{"SELECT \xff", 0},
	} {
		if _, err := queryAtCursor("sqlite", "", test.script, test.cursor); err == nil {
			t.Errorf("queryAtCursor(%q, %d) accepted invalid input", test.script, test.cursor)
		}
	}
}
