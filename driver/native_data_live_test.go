package main

import (
	"context"
	"crypto/rand"
	"fmt"
	"os"
	"strings"
	"testing"
)

func TestLiveNativeDataSnapshot(t *testing.T) {
	for _, fixture := range []struct{ engine, port, password string }{
		{"postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD"},
		{"mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD"},
	} {
		t.Run(fixture.engine, func(t *testing.T) {
			config := catalogFixture(t, fixture.engine, fixture.port, fixture.password)
			db := catalogConnection(t, config)
			schema, textType, binaryType, tableOptions := config.Database, "LONGTEXT", "BLOB", " ENGINE=InnoDB"
			binary := func(last string) string { return "UNHEX(CONCAT(REPEAT('00',64),'" + last + "'))" }
			if fixture.engine == "postgres" {
				schema, textType, binaryType, tableOptions = "public", "TEXT", "BYTEA", ""
				binary = func(last string) string { return "decode(CONCAT(REPEAT('00',64),'" + last + "'),'hex')" }
			}
			item := object{Schema: schema, Name: "native_data_" + strings.ToLower(rand.Text()), Kind: "table"}
			table := qualified(fixture.engine, item)
			catalogExec(t, db, fmt.Sprintf(`CREATE TABLE %s (
				item_id BIGINT, label %s, tenant INTEGER, contents %s, exact_num DECIMAL(50,20), nullable_note VARCHAR(64),
				PRIMARY KEY (tenant,item_id)
			)%s`, table, textType, binaryType, tableOptions))
			t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+table) })
			catalogExec(t, db, fmt.Sprintf(`INSERT INTO %s VALUES
				(1,CONCAT(REPEAT('x',193),'tail-a'),7,%s,9007199254740993.25000000000000000000,NULL),
				(2,CONCAT(REPEAT('x',193),'tail-b'),7,%s,9007199254740993.25010000000000000000,'')`, table, binary("01"), binary("02")))

			req := request{Operation: nativeDataOperation, Object: item, Source: config}
			bad := executeNativeDataSnapshot(context.Background(), req)
			if bad.NativeDataIssue == nil || bad.NativeDataIssue.Code != "invalid_request" || bad.NativeDataSnapshot != nil {
				t.Fatalf("writable snapshot accepted: %+v", bad)
			}
			req.Source.ReadOnly = true
			result := executeNativeDataSnapshot(context.Background(), req)
			snapshot := result.NativeDataSnapshot
			if snapshot == nil || result.NativeDataIssue != nil || len(snapshot.Rows) != 2 || len(snapshot.Columns) != 6 {
				t.Fatalf("invalid native snapshot: issue=%v", result.NativeDataIssue)
			}
			if snapshot.Columns[0].PrimaryKey != 2 || snapshot.Columns[2].PrimaryKey != 1 {
				t.Fatalf("declared PK order missing: %+v", snapshot.Columns)
			}
			for _, row := range snapshot.Rows {
				if len(row.Key) != 2 || row.Key[0] != row.Cells[2].Digest || row.Key[1] != row.Cells[0].Digest {
					t.Fatalf("row key did not match exact tagged cells: %+v", row.Key)
				}
			}
			left, right := snapshot.Rows[0], snapshot.Rows[1]
			for _, field := range []int{1, 3} {
				if left.Cells[field].Display != right.Cells[field].Display || left.Cells[field].Digest == right.Cells[field].Digest {
					t.Fatalf("truncated fields matched by display: %+v %+v", left.Cells[field], right.Cells[field])
				}
			}
			if left.Cells[4].Digest == right.Cells[4].Digest || left.Cells[5].Digest == right.Cells[5].Digest {
				t.Fatal("exact decimal or NULL versus empty distinction lost")
			}

			ctx, cancel := context.WithCancel(context.Background())
			cancel()
			cancelled := executeNativeDataSnapshot(ctx, req)
			if cancelled.NativeDataIssue == nil || cancelled.NativeDataIssue.Code != "cancelled" || cancelled.NativeDataSnapshot != nil {
				t.Fatal("cancelled snapshot returned a partial result")
			}

			t.Run("server refuses overlong values without returning partial rows", func(t *testing.T) {
				catalogExec(t, db, fmt.Sprintf("UPDATE %s SET label=REPEAT('x',%d) WHERE item_id=2", table, nativeDataMaxCellBytes+1))
				result := executeNativeDataSnapshot(context.Background(), req)
				if result.NativeDataIssue == nil || result.NativeDataIssue.Code != "limit" || result.NativeDataSnapshot != nil {
					t.Fatalf("overlong live row did not fail the whole snapshot: issue=%v", result.NativeDataIssue)
				}
				catalogExec(t, db, "UPDATE "+table+" SET label='restored' WHERE item_id=2")
			})

			if fixture.engine == "postgres" {
				t.Run("row security cannot produce a complete-looking snapshot", func(t *testing.T) {
					const readerPrefix = "DATAFLECT_DB_TEST_POSTGRES_RELATIONSHIP_READER_"
					reader := os.Getenv(readerPrefix + "USER")
					if reader == "" {
						t.Skip("requires restricted reader from scripts/test-live.sh")
					}
					catalogExec(t, db, "GRANT SELECT ON "+table+" TO "+quote("postgres", reader),
						"ALTER TABLE "+table+" ENABLE ROW LEVEL SECURITY")
					t.Cleanup(func() { catalogExec(t, db, "REVOKE SELECT ON "+table+" FROM "+quote("postgres", reader)) })
					req.Source.User, req.Source.Password = reader, os.Getenv(readerPrefix+"PASSWORD")
					result := executeNativeDataSnapshot(context.Background(), req)
					if result.NativeDataIssue == nil || result.NativeDataIssue.Code != "target_unavailable" || result.NativeDataSnapshot != nil {
						t.Fatalf("restricted role returned partial data: issue=%v", result.NativeDataIssue)
					}
				})
			}
		})
	}
}
