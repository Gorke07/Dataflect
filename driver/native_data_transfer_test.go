package main

import (
	"context"
	"crypto/rand"
	"strings"
	"testing"
)

func TestNativeDataTransferRequestGuard(t *testing.T) {
	digest := strings.Repeat("a", 64)
	from := object{Schema: "public", Name: "source_table", Kind: "table"}
	to := object{Schema: "public", Name: "target_table", Kind: "table"}
	for _, test := range []struct {
		name string
		code string
		edit func(*request)
	}{
		{"valid", "", func(_ *request) {}},
		{"identical despite logins", "invalid_request", func(req *request) {
			req.NativeDataTransfer.Object = to
			req.NativeDataTransfer.Source.Host = "Db.Example."
		}},
		{"distinct bastions can forward identical addresses", "", func(req *request) {
			req.NativeDataTransfer.Object = to
			req.Source.SSHBastion = "target-bastion"
			req.NativeDataTransfer.Source.SSHBastion = "source-bastion"
		}},
		{"production", "invalid_request", func(req *request) { req.NativeDataTransfer.Environment = "production" }},
		{"writable source", "invalid_request", func(req *request) { req.NativeDataTransfer.Source.ReadOnly = false }},
		{"read-only target", "invalid_request", func(req *request) { req.Source.ReadOnly = true }},
		{"review requires a read-only target", "invalid_request", func(req *request) { req.NativeDataTransfer.Review = true }},
		{"read-only review", "", func(req *request) {
			req.Source.ReadOnly = true
			req.NativeDataTransfer.Review = true
		}},
		{"delete reviewed destination", "", func(req *request) {
			req.NativeDataTransfer.Rows[0].SourceRevision = nil
			req.NativeDataTransfer.Rows[0].TargetRevision = &digest
		}},
		{"neither revision", "invalid_request", func(req *request) {
			req.NativeDataTransfer.Rows[0].SourceRevision = nil
		}},
		{"mysql reviewed delete", "", func(req *request) {
			req.Source.Engine, req.NativeDataTransfer.Source.Engine = "mysql", "mysql"
			req.NativeDataTransfer.Rows[0].SourceRevision = nil
			req.NativeDataTransfer.Rows[0].TargetRevision = &digest
		}},
		{"empty source is not missing", "invalid_request", func(req *request) {
			empty := ""
			req.NativeDataTransfer.Rows[0].SourceRevision = &empty
			req.NativeDataTransfer.Rows[0].TargetRevision = &digest
		}},
		{"sql path", "invalid_request", func(req *request) { req.SQL = "SELECT 1" }},
		{"duplicate key", "invalid_request", func(req *request) {
			req.NativeDataTransfer.Rows = append(req.NativeDataTransfer.Rows, req.NativeDataTransfer.Rows[0])
		}},
		{"invalid layout", "invalid_request", func(req *request) { req.NativeDataTransfer.TargetLayout = strings.Repeat("A", 64) }},
		{"selection budget", "limit", func(req *request) {
			req.NativeDataTransfer.Rows = make([]nativeDataTransferSelection, nativeDataTransferMaxRows+1)
		}},
	} {
		t.Run(test.name, func(t *testing.T) {
			selection := []nativeDataTransferSelection{{Key: []string{digest}, SourceRevision: &digest}}
			target := source{Engine: "postgres", Host: "db.example", Port: 5432, Database: "main", User: "writer"}
			src := source{Engine: "postgres", Host: "db.example", Port: 5432, Database: "main", User: "reader", ReadOnly: true}
			req := request{Operation: nativeDataTransferOperation, Source: target, Object: to,
				NativeDataTransfer: &nativeDataTransferRequest{Source: src, Object: from, Environment: "development",
					SourceLayout: digest, TargetLayout: digest, Rows: selection}}
			test.edit(&req)
			if got := validateNativeDataTransfer(req); got != test.code {
				t.Fatalf("validation returned %q, want %q", got, test.code)
			}
		})
	}
}

func TestLiveNativeDataTransfer(t *testing.T) {
	for _, fixture := range []struct{ engine, port, password string }{
		{"postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD"},
		{"mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD"},
	} {
		t.Run(fixture.engine, func(t *testing.T) {
			config := catalogFixture(t, fixture.engine, fixture.port, fixture.password)
			db := catalogConnection(t, config)
			schema, byteType, tableOptions := config.Database, "BLOB", " ENGINE=InnoDB"
			binary := "UNHEX('00ff')"
			if fixture.engine == "postgres" {
				schema, byteType, tableOptions, binary = "public", "BYTEA", "", "decode('00ff','hex')"
			}
			suffix := strings.ToLower(rand.Text())
			from := object{Schema: schema, Name: "transfer_from_" + suffix, Kind: "table"}
			to := object{Schema: schema, Name: "transfer_to_" + suffix, Kind: "table"}
			fromSQL, toSQL := qualified(fixture.engine, from), qualified(fixture.engine, to)
			catalogExec(t, db, "CREATE TABLE "+fromSQL+" (id BIGINT, team INTEGER, label TEXT, exact_num DECIMAL(50,20), contents "+byteType+", PRIMARY KEY (team,id))"+tableOptions)
			t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+fromSQL) })
			catalogExec(t, db, "CREATE TABLE "+toSQL+" (contents "+byteType+", label TEXT, team INTEGER, exact_num DECIMAL(50,20), id BIGINT, PRIMARY KEY (team,id), CHECK (label <> 'rejected'))"+tableOptions)
			t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+toSQL) })
			catalogExec(t, db, "INSERT INTO "+fromSQL+" VALUES (1,7,CONCAT(REPEAT('x',200),'source'),9007199254740993.25000000000000000000,"+binary+"),(2,7,'',NULL,NULL)",
				"INSERT INTO "+toSQL+" (id,team,label) VALUES (1,7,CONCAT(REPEAT('x',200),'target'))")
			readonly := config
			readonly.ReadOnly = true
			snapshot := func(item object) *nativeDataSnapshot {
				t.Helper()
				got := executeNativeDataSnapshot(context.Background(), request{Operation: nativeDataOperation, Source: readonly, Object: item})
				if got.NativeDataIssue != nil || got.NativeDataSnapshot == nil {
					t.Fatalf("snapshot failed: %+v", got.NativeDataIssue)
				}
				return got.NativeDataSnapshot
			}
			before, target := snapshot(from), snapshot(to)
			position := make(map[string]*string, len(target.Rows))
			for _, row := range target.Rows {
				position[strings.Join(row.Key, "")] = &row.Revision
			}
			mutations := make([]nativeDataTransferSelection, 0, len(before.Rows))
			for _, row := range before.Rows {
				mutations = append(mutations, nativeDataTransferSelection{Key: row.Key, SourceRevision: &row.Revision, TargetRevision: position[strings.Join(row.Key, "")]})
			}
			req := request{Operation: nativeDataTransferOperation, Source: config, Object: to,
				NativeDataTransfer: &nativeDataTransferRequest{Source: readonly, Object: from, Environment: "staging",
					SourceLayout: before.LayoutRevision, TargetLayout: target.LayoutRevision, Rows: mutations}}
			review := req
			reviewInput := *req.NativeDataTransfer
			reviewInput.Review = true
			review.NativeDataTransfer = &reviewInput
			review.Source.ReadOnly = true
			preview := executeNativeDataTransfer(context.Background(), review)
			if preview.NativeDataTransfer == nil || len(preview.NativeDataTransfer.Statements) != len(mutations) {
				t.Fatalf("review did not return each parameterized statement: %+v", preview.NativeDataTransferIssue)
			}
			for i, selection := range mutations {
				prefix := "INSERT INTO " + toSQL
				if selection.TargetRevision != nil {
					prefix = "UPDATE " + toSQL
					if fixture.engine == "postgres" {
						prefix = "UPDATE ONLY " + toSQL
					}
				}
				statement := preview.NativeDataTransfer.Statements[i]
				if !strings.HasPrefix(statement, prefix) || strings.Contains(statement, "rejected") {
					t.Fatalf("preview statement did not match the selected row: %s", statement)
				}
			}
			if current := snapshot(to); len(current.Rows) != 1 || current.Rows[0].Revision != target.Rows[0].Revision {
				t.Fatal("review changed the target")
			}
			assertIssue := func(code string) {
				t.Helper()
				got := executeNativeDataTransfer(context.Background(), req)
				if got.NativeDataTransferIssue == nil || got.NativeDataTransferIssue.Code != code || got.NativeDataTransfer != nil || got.ChangeOutcomeUnknown {
					t.Fatalf("native transfer issue = %+v, want %s", got.NativeDataTransferIssue, code)
				}
			}
			// An intervening target change conflicts before any selected insert.
			catalogExec(t, db, "UPDATE "+toSQL+" SET label='stale' WHERE id=1")
			assertIssue("conflict")
			if got := snapshot(to); len(got.Rows) != 1 {
				t.Fatal("stale review inserted a row")
			}
			catalogExec(t, db, "UPDATE "+toSQL+" SET label=CONCAT(REPEAT('x',200),'target') WHERE id=1")
			got := executeNativeDataTransfer(context.Background(), req)
			if got.NativeDataTransfer == nil || got.NativeDataTransfer.Rows != len(mutations) || got.NativeDataTransferIssue != nil {
				t.Fatalf("mixed transfer failed: %+v", got.NativeDataTransferIssue)
			}
			after := snapshot(to)
			if len(after.Rows) != len(mutations) {
				t.Fatalf("target rows = %d, want %d", len(after.Rows), len(mutations))
			}
			expected := make(map[string]string, len(before.Rows))
			for _, row := range before.Rows {
				expected[strings.Join(row.Key, "")] = row.Revision
			}
			for _, row := range after.Rows {
				if expected[strings.Join(row.Key, "")] != row.Revision {
					t.Fatal("target did not preserve the exact full source values")
				}
			}
			assertIssue("conflict") // The committed review cannot be replayed.

			// The first statement must roll back when a later insert fails
			// the target's CHECK constraint, even with different table orders.
			catalogExec(t, db, "UPDATE "+fromSQL+" SET label='new source' WHERE id=1",
				"INSERT INTO "+fromSQL+" (id,team,label) VALUES (3,7,'rejected')")
			fresh := snapshot(from)
			rowOneKey := strings.Join(mutations[0].Key, "")
			if mutations[0].TargetRevision == nil {
				rowOneKey = strings.Join(mutations[1].Key, "")
			}
			afterExisting := make(map[string]string, len(after.Rows))
			for _, row := range after.Rows {
				afterExisting[strings.Join(row.Key, "")] = row.Revision
			}
			var validUpdate, failingInsert nativeDataTransferSelection
			for _, row := range fresh.Rows {
				key := strings.Join(row.Key, "")
				old, exists := afterExisting[key]
				if !exists {
					failingInsert = nativeDataTransferSelection{Key: row.Key, SourceRevision: &row.Revision}
				} else if key == rowOneKey {
					validUpdate = nativeDataTransferSelection{Key: row.Key, SourceRevision: &row.Revision, TargetRevision: &old}
				}
			}
			req.NativeDataTransfer.Rows = []nativeDataTransferSelection{validUpdate, failingInsert}
			assertIssue("conflict")
			unchanged := snapshot(to)
			if len(unchanged.Rows) != len(after.Rows) {
				t.Fatal("failed batch retained its attempted insert")
			}
			for _, row := range unchanged.Rows {
				if row.Revision != afterExisting[strings.Join(row.Key, "")] {
					t.Fatal("failed batch retained its earlier update")
				}
			}
		})
	}
}
