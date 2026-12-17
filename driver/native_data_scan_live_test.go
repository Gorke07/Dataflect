package main

import (
	"crypto/rand"
	"encoding/json"
	"fmt"
	"math"
	"os"
	"slices"
	"strings"
	"testing"
)

const liveDataScanOperation = "native-data-scan"

type liveDataScanReceipt struct {
	LayoutRevision string             `json:"layout_revision"`
	Columns        []nativeDataColumn `json:"columns"`
	Shape          string             `json:"shape"`
	Through        []int64            `json:"through"`
	HasMore        bool               `json:"has_more"`
	Rows           []struct {
		Key      []int64 `json:"key"`
		Revision string  `json:"revision"`
	} `json:"rows"`
}

type liveDataScanReply struct {
	Scan  *liveDataScanReceipt `json:"native_data_scan"`
	Issue *nativeDataIssue     `json:"native_data_issue"`
}

func TestLiveNativeDataScan(t *testing.T) {
	for _, fixture := range []struct{ engine, port, password string }{
		{"postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD"},
		{"mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD"},
	} {
		t.Run(fixture.engine, func(t *testing.T) {
			cfg := catalogFixture(t, fixture.engine, fixture.port, fixture.password)
			db := catalogConnection(t, cfg)
			reader := cfg
			readerPrefix := "DATAFLECT_DB_TEST_" + strings.ToUpper(fixture.engine) + "_RELATIONSHIP_READER_"
			if user := os.Getenv(readerPrefix + "USER"); user != "" {
				reader.User, reader.Password = user, os.Getenv(readerPrefix+"PASSWORD")
			}
			grantReader := func(table string) {
				t.Helper()
				if reader.User == cfg.User {
					return
				}
				account := quote(fixture.engine, reader.User)
				if fixture.engine == "mysql" {
					account += "@'%'"
				}
				catalogExec(t, db, "GRANT SELECT ON "+table+" TO "+account)
				t.Cleanup(func() { catalogExec(t, db, "REVOKE SELECT ON "+table+" FROM "+account) })
			}
			schema, blob, suffix := cfg.Database, "BLOB", " ENGINE=InnoDB"
			rawByte := func(hex string) string { return "UNHEX('" + hex + "')" }
			if fixture.engine == "postgres" {
				schema, blob, suffix = "public", "BYTEA", ""
				rawByte = func(hex string) string { return "decode('" + hex + "','hex')" }
			}
			relation := object{Schema: schema, Name: "native_scan_" + strings.ToLower(rand.Text()), Kind: "table"}
			table := qualified(fixture.engine, relation)
			catalogExec(t, db, fmt.Sprintf(`CREATE TABLE %s (
				entry BIGINT NOT NULL, label TEXT, tenant BIGINT NOT NULL,
				payload %s, exact_amount DECIMAL(40,10), note VARCHAR(40),
				PRIMARY KEY (tenant, entry)
			)%s`, table, blob, suffix))
			t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+table) })
			grantReader(table)

			// Generate exactly 10,000 rows without engine-specific sequence tables
			// or changes to the server's recursive CTE limit.
			const digits = "(SELECT 0 AS n UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 " +
				"UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9)"
			catalogExec(t, db, fmt.Sprintf(`INSERT INTO %s (tenant, entry)
				SELECT FLOOR(seq / 25) - 200, MOD(seq, 25) - 12
				FROM (SELECT a.n * 1000 + b.n * 100 + c.n * 10 + d.n AS seq
				FROM %s a CROSS JOIN %s b CROSS JOIN %s c CROSS JOIN %s d) numbers`, table, digits, digits, digits, digits),
				fmt.Sprintf(`INSERT INTO %s (tenant, entry, label, payload, exact_amount, note)
				VALUES (%d, %d, CONCAT(REPEAT('x',300),'tail-a'), %s, 9007199254740993.2500000000, NULL),
				(%d, 0, NULL, NULL, NULL, NULL), (%d, %d, NULL, NULL, NULL, NULL)`,
					table, int64(math.MinInt64), int64(math.MinInt64), rawByte("00ff80"), int64(math.MinInt64), int64(math.MaxInt64-1), int64(math.MaxInt64)))
			var actualCount int
			if err := db.QueryRow("SELECT COUNT(*) FROM " + table).Scan(&actualCount); err != nil || actualCount != 10003 {
				t.Fatalf("populated fixture count = %d: %v", actualCount, err)
			}

			const pageLimit = 1024
			initial := map[string]any{"limit": pageLimit}
			expectLiveDataScanIssue(t, callLiveDataScan(t, reader, relation, initial), "invalid_request")
			reader.ReadOnly = true
			first := requireLiveDataScan(t, callLiveDataScan(t, reader, relation, initial))
			if !first.HasMore || len(first.Rows) != pageLimit || !validNativeTransferDigest(first.Shape) || len(first.Columns) != 6 ||
				first.Columns[0].Name != "entry" || first.Columns[0].PrimaryKey != 2 ||
				first.Columns[2].Name != "tenant" || first.Columns[2].PrimaryKey != 1 {
				t.Fatalf("initial result missing preview bounds or physical/PK order: %+v", first)
			}
			upper := []int64{math.MaxInt64 - 1, math.MaxInt64}
			if !slices.Equal(first.Through, upper) {
				t.Fatalf("initial high-water key = %v, want %v", first.Through, upper)
			}
			// Independent writer commits after page one. The new row above the
			// captured high-water tuple belongs to a future scan.
			catalogExec(t, db, fmt.Sprintf("INSERT INTO %s(tenant, entry) VALUES (%d, %d)", table, int64(math.MaxInt64), int64(math.MinInt64)))

			wantKey := func(index int) []int64 {
				switch index {
				case 0:
					return []int64{math.MinInt64, math.MinInt64}
				case 1:
					return []int64{math.MinInt64, 0}
				case actualCount - 1:
					return upper
				default:
					row := int64(index - 2)
					return []int64{row/25 - 200, row%25 - 12}
				}
			}
			seen, pages := 0, 1
			page := first
			for {
				if len(page.Rows) == 0 || len(page.Rows) > pageLimit || page.Shape != first.Shape ||
					!slices.Equal(page.Columns, first.Columns) || !slices.Equal(page.Through, upper) {
					t.Fatalf("page at row %d violated bound or inventory contract", seen)
				}
				for _, row := range page.Rows {
					if seen >= actualCount || !slices.Equal(row.Key, wantKey(seen)) || !validNativeTransferDigest(row.Revision) {
						t.Fatalf("row %d has incorrect key or exact digest: %v", seen, row.Key)
					}
					seen++
				}
				if !page.HasMore {
					break
				}
				if seen >= actualCount || len(page.Rows) != pageLimit {
					t.Fatalf("inconsistent has_more after %d rows", seen)
				}
				page = requireLiveDataScan(t, callLiveDataScan(t, reader, relation, map[string]any{
					"limit": pageLimit, "after": page.Rows[len(page.Rows)-1].Key, "through": upper, "shape": first.Shape,
				}))
				pages++
			}
			if seen != actualCount {
				t.Fatalf("scan found %d rows, want %d", seen, actualCount)
			}
			if want := (actualCount + pageLimit - 1) / pageLimit; pages != want {
				t.Fatalf("scan used %d pages, want %d", pages, want)
			}
			t.Logf("Read %d rows in %d native scan pages", seen, pages)
			secondScan := requireLiveDataScan(t, callLiveDataScan(t, reader, relation, map[string]any{"limit": 1}))
			if !slices.Equal(secondScan.Through, []int64{math.MaxInt64, math.MinInt64}) ||
				secondScan.Rows[0].Revision != first.Rows[0].Revision {
				t.Fatal("fresh scan did not capture new high-water key or changed an unchanged revision")
			}

			previous := first.Rows[0].Revision
			for _, edit := range []string{
				"label=CONCAT(REPEAT('x',300),'tail-b')",
				"payload=" + rawByte("00ff81"),
				"exact_amount=9007199254740993.2500000001",
				"note=''",
			} {
				catalogExec(t, db, fmt.Sprintf("UPDATE %s SET %s WHERE tenant=%d AND entry=%d", table, edit, int64(math.MinInt64), int64(math.MinInt64)))
				changed := requireLiveDataScan(t, callLiveDataScan(t, reader, relation, map[string]any{"limit": 1}))
				if changed.Shape != first.Shape || !slices.Equal(changed.Rows[0].Key, first.Rows[0].Key) ||
					!validNativeTransferDigest(changed.Rows[0].Revision) || changed.Rows[0].Revision == previous {
					t.Fatalf("scan did not detect exact cell change for %s", edit)
				}
				previous = changed.Rows[0].Revision
			}

			for _, malformed := range []map[string]any{
				{"limit": 0},
				{"limit": pageLimit + 1},
				{"limit": 1, "after": []int64{0, 0}},
				{"limit": 1, "after": upper, "through": upper, "shape": first.Shape},
				{"limit": 1, "after": []int64{math.MaxInt64, 0}, "through": upper, "shape": first.Shape},
			} {
				expectLiveDataScanIssue(t, callLiveDataScan(t, reader, relation, malformed), "invalid_request")
			}
			catalogExec(t, db, "ALTER TABLE "+table+" ADD COLUMN new_flag INT NULL")
			expectLiveDataScanIssue(t, callLiveDataScan(t, reader, relation, map[string]any{
				"limit": 1, "after": []int64{0, 0}, "through": upper, "shape": first.Shape,
			}), "stale")

			unsupported := relation
			unsupported.Name += "_unsupported"
			unsupportedTable := qualified(fixture.engine, unsupported)
			catalogExec(t, db, "CREATE TABLE "+unsupportedTable+" (name VARCHAR(100) PRIMARY KEY)"+suffix)
			t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+unsupportedTable) })
			grantReader(unsupportedTable)
			expectLiveDataScanIssue(t, callLiveDataScan(t, reader, unsupported, initial), "unsupported_key")

			empty := relation
			empty.Name += "_empty"
			emptyTable := qualified(fixture.engine, empty)
			catalogExec(t, db, "CREATE TABLE "+emptyTable+" (entry BIGINT PRIMARY KEY)"+suffix)
			t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+emptyTable) })
			grantReader(emptyTable)
			emptyScan := requireLiveDataScan(t, callLiveDataScan(t, reader, empty, initial))
			if emptyScan.Through != nil || emptyScan.HasMore || len(emptyScan.Rows) != 0 ||
				len(emptyScan.Columns) != 1 || !validNativeTransferDigest(emptyScan.Shape) {
				t.Fatalf("empty scan has an invalid high-water key or page: %+v", emptyScan)
			}
			if fixture.engine == "mysql" {
				catalogExec(t, db, "ALTER TABLE "+emptyTable+" MODIFY entry BIGINT UNSIGNED")
				unsignedScan := requireLiveDataScan(t, callLiveDataScan(t, reader, empty, initial))
				if unsignedScan.Through != nil || unsignedScan.HasMore || len(unsignedScan.Rows) != 0 || unsignedScan.Shape == emptyScan.Shape {
					t.Fatalf("empty BIGINT UNSIGNED must scan with a distinct shape: %+v", unsignedScan)
				}
			}
		})
	}
}

func callLiveDataScan(t *testing.T, cfg source, relation object, controls map[string]any) liveDataScanReply {
	t.Helper()
	wire, err := json.Marshal(map[string]any{
		"operation": liveDataScanOperation, "object": relation, "source": cfg, "native_data_scan": controls,
	})
	if err != nil {
		t.Fatal(err)
	}
	var output strings.Builder
	if status := runDriver([]string{nativeProtocolFlag, liveDataScanOperation}, strings.NewReader(string(wire)), &output); status != 0 {
		t.Fatalf("native data scan invocation status %d", status)
	}
	contents, ok := strings.CutPrefix(output.String(), nativeProtocolBanner)
	var envelope struct {
		Scan  json.RawMessage  `json:"native_data_scan"`
		Issue *nativeDataIssue `json:"native_data_issue"`
	}
	if !ok || json.Unmarshal([]byte(contents), &envelope) != nil {
		t.Fatal("invalid native data scan receipt")
	}
	reply := liveDataScanReply{Issue: envelope.Issue}
	if len(envelope.Scan) != 0 {
		decoder := json.NewDecoder(strings.NewReader(string(envelope.Scan)))
		decoder.DisallowUnknownFields() // A scan sends digests, never cell contents or previews.
		if err := decoder.Decode(&reply.Scan); err != nil {
			t.Fatalf("invalid native data scan page: %v", err)
		}
	}
	return reply
}

func requireLiveDataScan(t *testing.T, reply liveDataScanReply) *liveDataScanReceipt {
	t.Helper()
	if reply.Scan == nil || reply.Issue != nil {
		t.Fatalf("native data scan did not return a page: %+v", reply.Issue)
	}
	return reply.Scan
}

func expectLiveDataScanIssue(t *testing.T, reply liveDataScanReply, want string) {
	t.Helper()
	if reply.Scan != nil || reply.Issue == nil || reply.Issue.Code != want {
		t.Fatalf("native data scan issue = %+v, want %s", reply.Issue, want)
	}
}
