package main

import (
	"context"
	"crypto/rand"
	"fmt"
	"strings"
	"testing"
)

func TestNativeSQLWriteParser(t *testing.T) {
	for _, test := range []struct {
		engine, input, action, schema, table string
	}{
		{"postgres", `UPDATE "Wider Scope".Orders SET note='O''Brien; SELECT', amount=-1.250 WHERE id=+42 AND archived IS NOT NULL;`, "update", "Wider Scope", "orders"},
		{"postgres", `INSERT INTO public.orders (id,note) VALUES (7,'abc')`, "insert", "public", "orders"},
		{"mysql", "DELETE FROM `Test DB`.`a``b` WHERE note IS NULL", "delete", "Test DB", "a`b"},
		{"mysql", "INSERT INTO sample.orders (id, contents) VALUES (7, X'00ff')", "insert", "sample", "orders"},
	} {
		got, err := parseNativeSQLWrite(test.input, test.engine)
		if err != nil || got.action != test.action || got.object != (object{test.schema, test.table, "table"}) {
			t.Fatalf("%s accepted err=%v, target=%+v", test.action, err, got.object)
		}
		if test.action == "update" && (got.assignments[0].raw != "O'Brien; SELECT" || got.predicates[1].op != "IS NOT NULL") {
			t.Fatalf("scalar or predicate was changed: %+v", got)
		}
	}

	for _, input := range []string{
		"UPDATE orders SET amount=3 WHERE id=7",
		"UPDATE main.orders SET amount=3",
		"UPDATE main.orders SET amount=3 WHERE id=id",
		"UPDATE main.orders SET amount=3 WHERE id=NULL",
		"UPDATE main.orders SET amount=3,amount=4 WHERE id=7",
		"UPDATE main.orders SET amount=3 WHERE id=7AND id=8",
		"UPDATE main.orders SET amount=abs(3) WHERE id=7",
		"UPDATE main.orders SET amount=(SELECT 1) WHERE id=7",
		"INSERT UPDATE main.orders SET amount=3 WHERE id=7",
		"DELETE FROM main.orders WHERE id=7; INSERT INTO main.orders (id) VALUES (8)",
		"DELETE FROM main.orders WHERE id=7 OR id=8",
		"DELETE FROM main.orders WHERE id=7 RETURNING id",
		"DELETE FROM main.orders /* executable or ordinary comment */ WHERE id=7",
		"DELETE FROM main.orders WHERE id=7 /*!50000 OR id=8 */",
		"INSERT INTO main.orders (id,note) VALUES (7,'safe'),(8,'other')",
		"INSERT INTO main.orders (id,note) VALUES (7,DEFAULT)",
		"INSERT INTO main.orders (id,contents) VALUES (7,X '00ff')",
		"INSERT INTO main.orders (id,note) VALUES (7,'a\\b')",
		"WITH input AS (SELECT 7) DELETE FROM main.orders WHERE id=7",
		"ALTER TABLE main.orders ADD COLUMN x INT",
	} {
		if _, err := parseNativeSQLWrite(input, "mysql"); err == nil {
			t.Fatalf("unsupported statement accepted: %q", input)
		}
	}
}

func TestLiveNativeSQLWrite(t *testing.T) {
	for _, fixture := range []struct{ engine, port, password string }{
		{"postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD"},
		{"mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD"},
	} {
		t.Run(fixture.engine, func(t *testing.T) {
			config := catalogFixture(t, fixture.engine, fixture.port, fixture.password)
			db := catalogConnection(t, config)
			engine := fixture.engine
			schema, options, byteType, binary := config.Database, " ENGINE=InnoDB", "BLOB", "X'00ff'"
			if engine == "postgres" {
				schema, options, byteType, binary = "public", "", "BYTEA", `'\x00ff'`
			}
			item := object{Schema: schema, Name: "native_sql_write_" + strings.ToLower(rand.Text()), Kind: "table"}
			table := qualified(engine, item)
			catalogExec(t, db, "CREATE TABLE "+table+" (account INTEGER, id BIGINT, note TEXT, amount DECIMAL(50,20), contents "+byteType+
				", PRIMARY KEY (account,id), CHECK (id <> 2 OR amount < 10))"+options)
			t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+table) })
			catalogExec(t, db, "INSERT INTO "+table+" (account,id,note,amount) VALUES (7,1,'old',2),(7,2,'old',3)")
			in := &nativeSQLWriteRequest{Environment: "staging"}
			readonly := config
			readonly.ReadOnly = true
			review := func(statement string, count int) string {
				t.Helper()
				result := executeNativeSQLWrite(context.Background(), request{Operation: nativeSQLWriteReview, Source: readonly, SQL: statement, NativeSQLWrite: in})
				if result.NativeSQLWriteIssue != nil || result.NativeSQLWrite == nil || result.NativeSQLWrite.MatchedRows == nil ||
					*result.NativeSQLWrite.MatchedRows != count || !validNativeTransferDigest(result.NativeSQLWrite.Digest) || result.NativeSQLWrite.Object != item {
					t.Fatalf("review receipt = %+v, issue = %+v", result.NativeSQLWrite, result.NativeSQLWriteIssue)
				}
				return result.NativeSQLWrite.Digest
			}
			apply := func(statement, digest, issue string, count int) {
				t.Helper()
				result := executeNativeSQLWrite(context.Background(), request{Operation: nativeSQLWriteApply, Source: config, SQL: statement,
					NativeSQLWrite: &nativeSQLWriteRequest{Environment: in.Environment, Digest: digest}})
				if issue != "" {
					if result.NativeSQLWriteIssue == nil || result.NativeSQLWriteIssue.Code != issue || result.ChangeOutcomeUnknown || result.NativeSQLWrite != nil {
						t.Fatalf("apply issue = %+v, expected %s", result.NativeSQLWriteIssue, issue)
					}
					return
				}
				if result.NativeSQLWriteIssue != nil || result.NativeSQLWrite == nil || result.NativeSQLWrite.Rows == nil ||
					*result.NativeSQLWrite.Rows != count || result.NativeSQLWrite.Object != item {
					t.Fatalf("apply receipt = %+v, issue = %+v", result.NativeSQLWrite, result.NativeSQLWriteIssue)
				}
			}
			readNote := func(id int) string {
				t.Helper()
				var note string
				if err := db.QueryRowContext(context.Background(), fmt.Sprintf("SELECT note FROM %s WHERE id=%d", table, id)).Scan(&note); err != nil {
					t.Fatal(err)
				}
				return note
			}
			update := "UPDATE " + table + " SET note='O''Brien' WHERE account=7 AND id=1"
			digest := review(update, 1)
			if got := readNote(1); got != "old" {
				t.Fatal("review changed the table")
			}
			apply(update+";", digest, "conflict", 0) // Exact text, not merely equivalent SQL.
			catalogExec(t, db, "UPDATE "+table+" SET note='changed' WHERE id=1")
			apply(update, digest, "conflict", 0) // Same count, changed preimage.
			apply(update, review(update, 1), "", 1)
			if got := readNote(1); got != "O'Brien" {
				t.Fatalf("bound quote round trip = %q", got)
			}
			check := "UPDATE " + table + " SET note='never committed', amount=20 WHERE account=7"
			apply(check, review(check, 2), "conflict", 0)
			if readNote(1) != "O'Brien" || readNote(2) != "old" {
				t.Fatal("UPDATE retained partial rows after failed constraint")
			}
			insert := "INSERT INTO " + table + " (account,id,note,amount,contents) VALUES (7,3,NULL,9007199254740993.25," + binary + ")"
			digest = review(insert, 1)
			apply(insert, digest, "", 1)
			apply(insert, digest, "conflict", 0)
			var captured []byte
			var decimal string
			if err := db.QueryRowContext(context.Background(), "SELECT contents,amount FROM "+table+" WHERE id=3").Scan(&captured, &decimal); err != nil ||
				len(captured) != 2 || captured[0] != 0 || captured[1] != 255 || !strings.HasPrefix(decimal, "9007199254740993.25") {
				t.Fatalf("exact binary and decimal were not retained: %v", err)
			}
			deleteSQL := "DELETE FROM " + table + " WHERE account=7 AND id=3"
			apply(deleteSQL, review(deleteSQL, 1), "", 1)
			digest = review(deleteSQL, 0)
			apply(deleteSQL, digest, "", 0)
			apply(insert, review(insert, 1), "", 1)
			apply(deleteSQL, digest, "conflict", 0) // Empty review cannot delete a later matching row.
		})
	}
}
