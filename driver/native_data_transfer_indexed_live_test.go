package main

import (
	"crypto/rand"
	"encoding/json"
	"fmt"
	"math"
	"os"
	"strings"
	"testing"
)

func TestLiveNativeIndexedDataTransfer(t *testing.T) {
	for _, fixture := range []struct{ engine, port, password string }{
		{"postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD"},
		{"mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD"},
	} {
		t.Run(fixture.engine, func(t *testing.T) {
			cfg := catalogFixture(t, fixture.engine, fixture.port, fixture.password)
			db := catalogConnection(t, cfg)
			schema, binaryType, tableOptions := cfg.Database, "BLOB", " ENGINE=InnoDB"
			blob := "UNHEX('00ff80')"
			hex := func(column string) string { return "LOWER(HEX(" + column + "))" }
			if fixture.engine == "postgres" {
				schema, binaryType, tableOptions = "public", "BYTEA", ""
				blob = "decode('00ff80','hex')"
				hex = func(column string) string { return "encode(" + column + ",'hex')" }
			}
			suffix := strings.ToLower(rand.Text())
			from := object{Schema: schema, Name: "indexed_from_" + suffix, Kind: "table"}
			to := object{Schema: schema, Name: "indexed_to_" + suffix, Kind: "table"}
			fromSQL, toSQL := qualified(fixture.engine, from), qualified(fixture.engine, to)
			catalogExec(t, db, fmt.Sprintf(`CREATE TABLE %s
				(entry BIGINT NOT NULL, label TEXT, payload %s, amount DECIMAL(40,10), tenant BIGINT NOT NULL,
				PRIMARY KEY(tenant,entry))%s`, fromSQL, binaryType, tableOptions))
			t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+fromSQL) })
			catalogExec(t, db, fmt.Sprintf(`CREATE TABLE %s
				(tenant BIGINT NOT NULL, amount DECIMAL(40,10), payload %s, label TEXT, entry BIGINT NOT NULL,
				PRIMARY KEY(tenant,entry), CHECK (label <> 'rejected'))%s`, toSQL, binaryType, tableOptions))
			t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+toSQL) })

			reader, targetReader := cfg, cfg
			reader.ReadOnly, targetReader.ReadOnly = true, true
			readerPrefix := "DATAFLECT_DB_TEST_" + strings.ToUpper(fixture.engine) + "_RELATIONSHIP_READER_"
			if user := os.Getenv(readerPrefix + "USER"); user != "" {
				reader.User, reader.Password = user, os.Getenv(readerPrefix+"PASSWORD")
				account := quote(fixture.engine, user)
				if fixture.engine == "mysql" {
					account += "@'%'"
				}
				catalogExec(t, db, "GRANT SELECT ON "+fromSQL+" TO "+account)
				t.Cleanup(func() { catalogExec(t, db, "REVOKE SELECT ON "+fromSQL+" FROM "+account) })
			}

			// Both tables exceed the complete snapshot limit before any
			// selected transfer row. The last rows prove full signed key binds.
			const digits = "(SELECT 0 AS n UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 " +
				"UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9)"
			for _, table := range []string{fromSQL, toSQL} {
				catalogExec(t, db, fmt.Sprintf(`INSERT INTO %s(tenant,entry,label)
					SELECT FLOOR(n/25)-200, MOD(n,25)-12, 'filler'
					FROM (SELECT a.n*1000+b.n*100+c.n*10+d.n AS n
					FROM %s a CROSS JOIN %s b CROSS JOIN %s c CROSS JOIN %s d) numbers`, table, digits, digits, digits, digits),
					fmt.Sprintf("INSERT INTO %s(tenant,entry,label) VALUES (%d,%d,'minimum'),(%d,0,'minimum tie')", table,
						int64(math.MinInt64), int64(math.MinInt64), int64(math.MinInt64)))
			}
			updateKey := [2]int64{math.MaxInt64 - 1, math.MinInt64}
			insertKey := [2]int64{math.MaxInt64 - 1, 0}
			targetOnlyKey := [2]int64{math.MaxInt64, math.MaxInt64}
			updateExpr := fmt.Sprintf("tenant=%d AND entry=%d", updateKey[0], updateKey[1])
			insertExpr := fmt.Sprintf("tenant=%d AND entry=%d", insertKey[0], insertKey[1])
			targetOnlyExpr := fmt.Sprintf("tenant=%d AND entry=%d", targetOnlyKey[0], targetOnlyKey[1])
			catalogExec(t, db,
				fmt.Sprintf("INSERT INTO %s(tenant,entry,label,payload,amount) VALUES (%d,%d,CONCAT(REPEAT('x',300),'source tail'),%s,9007199254740993.2500000001),(%d,%d,'',NULL,NULL)",
					fromSQL, updateKey[0], updateKey[1], blob, insertKey[0], insertKey[1]),
				fmt.Sprintf("INSERT INTO %s(tenant,entry,label) VALUES (%d,%d,'old target'),(%d,%d,'target only')",
					toSQL, updateKey[0], updateKey[1], targetOnlyKey[0], targetOnlyKey[1]))
			scanSelected := func(conn source, item object) (string, map[[2]int64]string) {
				t.Helper()
				first := requireLiveDataScan(t, callLiveDataScan(t, conn, item, map[string]any{"limit": 1}))
				if !validNativeTransferDigest(first.LayoutRevision) || !first.HasMore || len(first.Rows) != 1 ||
					len(first.Rows[0].Key) != 2 || first.Rows[0].Key[0] != math.MinInt64 || first.Rows[0].Key[1] != math.MinInt64 {
					t.Fatal("indexed scan did not return a strong first-page layout and expected starting boundary")
				}
				page := requireLiveDataScan(t, callLiveDataScan(t, conn, item, map[string]any{
					"limit": 8, "after": []int64{200, 0}, "through": first.Through, "shape": first.Shape,
				}))
				if page.HasMore || len(page.Rows) != 2 || page.LayoutRevision != "" {
					t.Fatal("indexed continuation did not return the expected terminal page")
				}
				rows := make(map[[2]int64]string, len(page.Rows))
				for _, row := range page.Rows {
					if len(row.Key) != 2 || !validNativeTransferDigest(row.Revision) {
						t.Fatal("invalid terminal row revision or key")
					}
					rows[[2]int64(row.Key)] = row.Revision
				}
				return first.LayoutRevision, rows
			}
			sourceLayout, left := scanSelected(reader, from)
			targetLayout, right := scanSelected(targetReader, to)
			if left[updateKey] == "" || left[insertKey] == "" || right[updateKey] == "" ||
				right[insertKey] != "" || right[targetOnlyKey] == "" || left[targetOnlyKey] != "" {
				t.Fatal("missing expected update, insert, or target-only selection")
			}
			t.Run("ordered read-only reconciliation probe", func(t *testing.T) {
				// Intentionally invert key order and include a gap. A probe
				// must preserve request order and return only revisions or NULL.
				verifyLiveDataProbe(t, targetReader, to, targetLayout, [][2]int64{targetOnlyKey, insertKey, updateKey},
					[]string{right[targetOnlyKey], "", right[updateKey]})
				verifyLiveDataProbe(t, reader, from, sourceLayout, [][2]int64{insertKey, targetOnlyKey, updateKey},
					[]string{left[insertKey], "", left[updateKey]})
				testLiveDataProbeGuards(t, targetReader, to, targetLayout, updateKey)
				expectLiveDataProbeIssue(t, targetReader, to, map[string]any{
					"layout_revision": sourceLayout, "keys": [][2]int64{updateKey},
				}, true, "stale")
			})
			picks := []map[string]any{
				{"signed_key": updateKey, "source_revision": left[updateKey], "target_revision": right[updateKey]},
				{"signed_key": insertKey, "source_revision": left[insertKey]},
			}
			call := func(rows []map[string]any) response {
				t.Helper()
				return callLiveIndexedDataTransfer(t, cfg, to, reader, from, sourceLayout, targetLayout, rows)
			}
			expect := func(got response, code string) {
				t.Helper()
				if got.NativeDataTransfer != nil || got.NativeDataTransferIssue == nil || got.NativeDataTransferIssue.Code != code || got.ChangeOutcomeUnknown {
					t.Fatalf("indexed transfer expected %s, got %+v", code, got.NativeDataTransferIssue)
				}
			}
			assertStored := func(expectedLabel string, expectedInsert int) {
				t.Helper()
				var count, untouched, inserted int
				var label string
				err := db.QueryRow(fmt.Sprintf(`SELECT COUNT(*), COALESCE(SUM(CASE WHEN %s AND label='target only' THEN 1 ELSE 0 END),0),
					COALESCE(SUM(CASE WHEN %s THEN 1 ELSE 0 END),0)
					FROM %s`, targetOnlyExpr, insertExpr, toSQL)).Scan(&count, &untouched, &inserted)
				if err != nil || count != 10004+expectedInsert || untouched != 1 || inserted != expectedInsert {
					t.Fatalf("unexpected destination count or target-only/insert effect: %d %d %d (%v)", count, untouched, inserted, err)
				}
				if err := db.QueryRow("SELECT label FROM " + toSQL + " WHERE " + updateExpr).Scan(&label); err != nil || label != expectedLabel {
					t.Fatalf("unexpected destination update: %q (%v)", label, err)
				}
			}

			expect(call([]map[string]any{{"signed_key": targetOnlyKey, "target_revision": right[targetOnlyKey]}}), "invalid_request")
			expect(call([]map[string]any{{"signed_key": insertKey, "key": []string{left[insertKey]}, "source_revision": left[insertKey]}}), "invalid_request")
			catalogExec(t, db, "UPDATE "+fromSQL+" SET label='source drift' WHERE "+insertExpr)
			expect(call(picks), "conflict")
			assertStored("old target", 0)
			catalogExec(t, db, "UPDATE "+fromSQL+" SET label='' WHERE "+insertExpr)
			catalogExec(t, db, "UPDATE "+toSQL+" SET label='target drift' WHERE "+updateExpr)
			expect(call(picks), "conflict")
			assertStored("target drift", 0)
			catalogExec(t, db, "UPDATE "+toSQL+" SET label='old target' WHERE "+updateExpr)

			// Row one remains valid; row two fails at the target CHECK after
			// revalidation. The group must roll back the preceding update.
			catalogExec(t, db, "UPDATE "+fromSQL+" SET label='rejected' WHERE "+insertExpr)
			_, changed := scanSelected(reader, from)
			expect(call([]map[string]any{picks[0], {"signed_key": insertKey, "source_revision": changed[insertKey]}}), "conflict")
			assertStored("old target", 0)
			catalogExec(t, db, "UPDATE "+fromSQL+" SET label='' WHERE "+insertExpr)

			applied := call(picks)
			if applied.NativeDataTransfer == nil || applied.NativeDataTransfer.Rows != 2 || applied.NativeDataTransferIssue != nil || applied.ChangeOutcomeUnknown {
				t.Fatalf("valid indexed insert + update failed: %+v", applied.NativeDataTransferIssue)
			}
			assertStored(strings.Repeat("x", 300)+"source tail", 1)
			var binary, exact string
			if err := db.QueryRow("SELECT "+hex("payload")+",amount FROM "+toSQL+" WHERE "+updateExpr).Scan(&binary, &exact); err != nil ||
				binary != "00ff80" || exact != "9007199254740993.2500000001" {
				t.Fatalf("indexed transfer lost BLOB or decimal: %q %q (%v)", binary, exact, err)
			}
			var label string
			var nullValues bool
			if err := db.QueryRow("SELECT label, payload IS NULL AND amount IS NULL FROM "+toSQL+" WHERE "+insertExpr).Scan(&label, &nullValues); err != nil || label != "" || !nullValues {
				t.Fatalf("indexed insert lost empty text or SQL NULL: %q %v (%v)", label, nullValues, err)
			}
			expect(call(picks), "conflict")
			assertStored(strings.Repeat("x", 300)+"source tail", 1)

			if fixture.engine == "postgres" {
				t.Run("lost COMMIT acknowledgement", func(t *testing.T) {
					catalogExec(t, db, "UPDATE "+toSQL+" SET label='old target',payload=NULL,amount=NULL WHERE "+updateExpr,
						"DELETE FROM "+toSQL+" WHERE "+insertExpr)
					relay := startMigrationCommitLossRelay(t, cfg)
					relayed := targetReader
					relayed.Host, relayed.Port = "127.0.0.1", relay.port
					// The private client-to-relay hop uses explicit loopback
					// plaintext. The relay verifies the real server's TLS CA.
					relayed.LocalPlaintext, relayed.CACertificatePEM = true, ""
					layout, rows := scanSelected(relayed, to)
					if rows[updateKey] != right[updateKey] || rows[insertKey] != "" {
						t.Fatal("relay did not scan the same reviewed target values")
					}
					relayed.ReadOnly = false
					got := callLiveIndexedDataTransfer(t, relayed, to, reader, from, sourceLayout, layout, picks)
					if got.NativeDataTransfer != nil || got.NativeDataTransferIssue == nil ||
						got.NativeDataTransferIssue.Code != "commit_unconfirmed" || !got.ChangeOutcomeUnknown {
						t.Fatalf("lost COMMIT acknowledgement did not report unknown: %+v", got.NativeDataTransferIssue)
					}
					// Only database sessions count: pgx's post-loss CancelRequest cannot run SQL.
					if relay.commits.Load() != 1 || relay.sessions.Load() != 3 || relay.cancelRequests.Load() > 1 {
						t.Fatalf("expected two read pages and one write without retry: %d sessions, %d cancel requests, %d commits",
							relay.sessions.Load(), relay.cancelRequests.Load(), relay.commits.Load())
					}
					assertStored(strings.Repeat("x", 300)+"source tail", 1)
					// Independent direct TLS probe reconciles both selected
					// rows without opening another relay connection or retrying.
					verifyLiveDataProbe(t, targetReader, to, targetLayout, [][2]int64{insertKey, updateKey},
						[]string{left[insertKey], left[updateKey]})
				})
			}
			t.Run("schema drift invalidates the reviewed probe", func(t *testing.T) {
				catalogExec(t, db, "ALTER TABLE "+toSQL+" ADD COLUMN reconciliation_drift INT NULL")
				expectLiveDataProbeIssue(t, targetReader, to, map[string]any{
					"layout_revision": targetLayout, "keys": [][2]int64{updateKey},
				}, true, "stale")
			})
		})
	}
}

func callLiveIndexedDataTransfer(t *testing.T, target source, to object, reader source, from object, srcLayout, dstLayout string, selections []map[string]any) response {
	t.Helper()
	wire, err := json.Marshal(map[string]any{
		"operation": nativeDataTransferOperation, "source": target, "object": to,
		"native_data_transfer": map[string]any{
			"source": reader, "object": from, "environment": "staging",
			"source_layout": srcLayout, "target_layout": dstLayout, "rows": selections,
		},
	})
	if err != nil {
		t.Fatal(err)
	}
	var output strings.Builder
	if status := runDriver([]string{nativeProtocolFlag, nativeDataTransferOperation}, strings.NewReader(string(wire)), &output); status != 0 {
		t.Fatalf("indexed transfer invocation status %d", status)
	}
	reply, framed := strings.CutPrefix(output.String(), nativeProtocolBanner)
	var result response
	if err := json.Unmarshal([]byte(reply), &result); !framed || err != nil {
		t.Fatalf("invalid indexed transfer reply: %v", err)
	}
	return result
}
