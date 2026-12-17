package main

import (
	"bytes"
	"context"
	"crypto/rand"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"os"
	"reflect"
	"strings"
	"testing"

	"github.com/go-sql-driver/mysql"
	"github.com/jackc/pgx/v5/pgconn"
)

func TestNativeImportCommitConflictRequiresDefiniteRollback(t *testing.T) {
	for _, state := range []string{"23505", "40000", "40001", "40002", "40P01", "40003", "08007", "40XYZ"} {
		want := state == "23505" || state == "40000" || state == "40001" || state == "40002" || state == "40P01"
		for _, err := range []error{
			&pgconn.PgError{Code: state},
			&mysql.MySQLError{SQLState: [5]byte([]byte(state))},
		} {
			if got := nativeImportKnownConflict(err); got != want {
				t.Errorf("%T SQLSTATE %s: definite rollback = %t, want %t", err, state, got, want)
			}
		}
	}
}

func TestNativeImportRequestAndIssuesAreBoundedAndStructured(t *testing.T) {
	item := object{Schema: "public", Name: "Items", Kind: "table"}
	config := source{Engine: "postgres", ReadOnly: true}
	in := nativeImportInput{Format: "csv", Contents: base64.StdEncoding.EncodeToString([]byte("label\nitem\n")), Environment: "development"}
	valid := request{Operation: nativeImportInspect, Source: config, Object: item, NativeImport: &in}
	if data, err := validateNativeImport(valid); err != nil || string(data) != "label\nitem\n" {
		t.Fatalf("valid request not accepted: %v", err)
	}
	for _, test := range []struct {
		name string
		code string
		edit func(*request)
	}{
		{"unapproved environment", "invalid_request", func(req *request) { req.NativeImport.Environment = "production" }},
		{"wrong file format", "invalid_request", func(req *request) { req.NativeImport.Format = "sql" }},
		{"malformed base64", "invalid_document", func(req *request) { req.NativeImport.Contents = "bad:" }},
		{"no mapping", "invalid_mapping", func(req *request) { req.Operation = nativeImportPreview }},
		{"write for inspect", "invalid_request", func(req *request) { req.Source.ReadOnly = false }},
		{"file path", "invalid_request", func(req *request) { req.Transfer.Path = "private.csv" }},
		{"write without a receipt", "review_changed", func(req *request) {
			req.Operation, req.Source.ReadOnly = nativeImportApply, false
			req.NativeImport.Mapping = []nativeImportMapping{{"label", "name"}}
		}},
		{"too many bytes", "limit", func(req *request) {
			req.NativeImport.Contents = strings.Repeat("A", base64.StdEncoding.EncodedLen(nativeImportMaxBytes)+4)
		}},
	} {
		t.Run(test.name, func(t *testing.T) {
			req, payload := valid, in
			req.NativeImport = &payload
			test.edit(&req)
			response, err := execute(context.Background(), req)
			if err != nil || response.NativeImportIssue == nil || response.NativeImportIssue.Code != test.code ||
				response.Error != "" || response.NativeImport != nil || response.ChangeOutcomeUnknown {
				t.Fatalf("unexpected structured reply: %+v (%v)", response, err)
			}
		})
	}
	asJSON, err := json.Marshal(valid)
	if err != nil {
		t.Fatal(err)
	}
	if err := decodeRequest(bytes.NewReader(append(asJSON, []byte("{}")...)), nativeImportInspect, new(request)); err == nil {
		t.Fatal("native import accepted a trailing request")
	}
}

func TestNativeImportValidatesUnmappedSourcesAndLastRowBeforeReview(t *testing.T) {
	ctx := context.Background()
	columns := []column{{Name: "id", Type: "integer", ComparisonType: "integer", Nullable: "NO", Primary: 1}, {Name: "memo", Type: "text", Nullable: "Yes"}}
	mapping := []nativeImportMapping{{"number", "id"}}
	data := []byte("number,memo\n1,first\ninvalid,last\n")
	var binding nativeImportBinding
	_, _, err := walkNativeImport(ctx, "csv", data, func(fields []string) error {
		var err error
		binding, err = resolveNativeImportMapping("postgres", mapping, fields, columns)
		return err
	}, func(row int, cells []any) error {
		_, _, err := binding.bind("csv", row, cells, false)
		return err
	})
	if issue, ok := err.(*nativeImportIssue); !ok || *issue != (nativeImportIssue{Code: "invalid_value", Row: 2, Field: 1}) {
		t.Fatalf("invalid mapping value at row two: %v", err)
	}
	_, _, err = walkNativeImport(ctx, "jsonl", []byte("{\"number\":1,\"memo\":\"first\"}\n{\"number\":2,\"different\":\"missing\"}"), nil, nil)
	if issue, ok := err.(*nativeImportIssue); !ok || *issue != (nativeImportIssue{Code: "invalid_document", Row: 2, Field: 2}) {
		t.Fatalf("unmapped missing source field not detected: %v", err)
	}
	oversize := "value\n" + strings.Repeat("x\n", nativeImportMaxRows+1)
	_, _, err = walkNativeImport(ctx, "csv", []byte(oversize), nil, nil)
	if issue, ok := err.(*nativeImportIssue); !ok || *issue != (nativeImportIssue{Code: "limit", Row: nativeImportMaxRows + 1}) {
		t.Fatalf("row cap not enforced: %v", err)
	}
}

func TestLiveNativeServerImport(t *testing.T) {
	for _, fixture := range []struct{ engine, port, password string }{
		{"postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD"},
		{"mysql", "DATAFLECT_DB_TEST_CATALOG_MYSQL_PORT", "DATAFLECT_DB_TEST_MYSQL_PASSWORD"},
	} {
		t.Run(fixture.engine, func(t *testing.T) {
			config := catalogFixture(t, fixture.engine, fixture.port, fixture.password)
			db := catalogConnection(t, config)
			schema, binaryType, tableOptions := config.Database, "BLOB", " ENGINE=InnoDB"
			if fixture.engine == "postgres" {
				schema, binaryType, tableOptions = "public", "BYTEA", ""
			}
			item := object{Schema: schema, Name: "native_import_" + strings.ToLower(rand.Text()), Kind: "table"}
			table := qualified(fixture.engine, item)
			catalogExec(t, db, fmt.Sprintf(`CREATE TABLE %s (
				id BIGINT PRIMARY KEY, note TEXT NOT NULL, amount DECIMAL(50,20), bytes %s, label VARCHAR(64) NOT NULL DEFAULT 'fallback'
			)%s`, table, binaryType, tableOptions))
			t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+table) })
			readonly := config
			readonly.ReadOnly = true
			call := func(op, format, input, digest string, mapping []nativeImportMapping, writable bool) response {
				t.Helper()
				source := readonly
				if writable {
					source = config
				}
				reply, err := execute(context.Background(), request{Source: source, Operation: op, Object: item,
					NativeImport: &nativeImportInput{Format: format, Contents: base64.StdEncoding.EncodeToString([]byte(input)), Environment: "staging",
						Mapping: mapping, Digest: digest}})
				if err != nil || reply.Error != "" {
					t.Fatalf("native protocol emitted an unstructured result: %v", err)
				}
				return reply
			}
			accept := func(reply response) *nativeImportReceipt {
				t.Helper()
				if reply.NativeImport == nil || reply.NativeImportIssue != nil || reply.ChangeOutcomeUnknown {
					t.Fatalf("native import refused: %v", reply.NativeImportIssue)
				}
				return reply.NativeImport
			}
			reject := func(reply response, code string, row, field int) {
				t.Helper()
				want := nativeImportIssue{code, row, field}
				if reply.NativeImport != nil || reply.ChangeOutcomeUnknown || reply.NativeImportIssue == nil || *reply.NativeImportIssue != want {
					t.Fatalf("unexpected import failure: %+v, want %+v", reply.NativeImportIssue, want)
				}
			}
			total := func() int {
				t.Helper()
				var count int
				if err := db.QueryRowContext(context.Background(), "SELECT COUNT(*) FROM "+table).Scan(&count); err != nil {
					t.Fatal(err)
				}
				return count
			}

			csvFields := []nativeImportMapping{{"label", "note"}, {"key", "id"}}
			const csv = "label,key,ignored\n\\E,1,keep outside mapping\n"
			inspection := accept(call(nativeImportInspect, "csv", csv, "", nil, false))
			if !reflect.DeepEqual(inspection.SourceFields, []string{"label", "key", "ignored"}) || inspection.Rows != 1 ||
				!inspection.TargetFields[0].Required || !inspection.TargetFields[1].Required || inspection.TargetFields[4].Required {
				t.Fatalf("wrong inspection: %+v", inspection)
			}
			preview := accept(call(nativeImportPreview, "csv", csv, "", csvFields, false))
			if total() != 0 || preview.Rows != 1 || len(preview.Digest) != 64 || preview.Preview == nil ||
				!reflect.DeepEqual(preview.Preview.Columns, []string{"note", "id"}) ||
				!reflect.DeepEqual(preview.Preview.Rows, [][]value{{{Kind: "text"}, {Kind: "number", Text: "1"}}}) {
				t.Fatalf("preview wrote or displayed unexpected values: %+v", preview)
			}
			reject(call(nativeImportPreview, "csv", "label,key\n\\N,1\n", "", csvFields, false), "invalid_value", 1, 1)
			reject(call(nativeImportApply, "csv", csv+"retry,2,plan changed\n", preview.Digest, csvFields, true), "review_changed", 0, 0)
			if applied := accept(call(nativeImportApply, "csv", csv, preview.Digest, csvFields, true)); applied.Rows != 1 || total() != 1 {
				t.Fatalf("CSV did not insert exactly one row: %+v", applied)
			}
			var note, label string
			if err := db.QueryRowContext(context.Background(), "SELECT note,label FROM "+table+" WHERE id=1").Scan(&note, &label); err != nil ||
				note != "" || label != "fallback" {
				t.Fatalf("empty text or omitted default lost: note=%q label=%q err=%v", note, label, err)
			}

			const exact = "12345678901234567890123456789.12345678998765432100"
			jsonFields := []nativeImportMapping{{"key", "id"}, {"note", "note"}, {"num", "amount"}, {"blob", "bytes"}}
			line := func(id int) string {
				return fmt.Sprintf(`{"key":%d,"note":"row","num":%s,"blob":{"$binary":"AP8="}}%s`, id, exact, "\n")
			}
			duplicate := line(2) + line(1)
			full := accept(call(nativeImportPreview, "jsonl", duplicate, "", jsonFields, false))
			if full.Preview.Rows[0][2] != (value{Kind: "number", Text: exact}) || full.Preview.Rows[0][3] != (value{Kind: "blob", Text: "00ff"}) {
				t.Fatalf("JSONL preview lost decimal or binary: %+v", full.Preview)
			}
			reject(call(nativeImportApply, "jsonl", duplicate, full.Digest, jsonFields, true), "conflict", 2, 0)
			if total() != 1 {
				t.Fatal("late duplicate left a partial insert")
			}
			preview = accept(call(nativeImportPreview, "jsonl", line(2), "", jsonFields, false))
			catalogExec(t, db, "ALTER TABLE "+table+" ADD COLUMN metadata_drift INT")
			reject(call(nativeImportApply, "jsonl", line(2), preview.Digest, jsonFields, true), "review_changed", 0, 0)
			preview = accept(call(nativeImportPreview, "jsonl", line(2), "", jsonFields, false))
			accept(call(nativeImportApply, "jsonl", line(2), preview.Digest, jsonFields, true))
			var amount string
			var blob []byte
			if err := db.QueryRowContext(context.Background(), "SELECT amount,bytes FROM "+table+" WHERE id=2").Scan(&amount, &blob); err != nil ||
				amount != exact || !bytes.Equal(blob, []byte{0, 255}) {
				t.Fatalf("JSONL exact values lost: amount=%q blob=%x err=%v", amount, blob, err)
			}
		})
	}
}

func TestLiveNativePostgresTemporalTransferRoundTrip(t *testing.T) {
	const fixture = "DATAFLECT_TEST_NATIVE_PG_RECOVERY_"
	var config source
	if address := os.Getenv(fixture + "TARGET"); address != "" {
		port, ok := strings.CutPrefix(address, "recovery_writer@127.0.0.1:")
		port, matchedDatabase := strings.CutSuffix(port, " recovery_target")
		if !ok || !matchedDatabase {
			t.Fatal("expected the disposable PostgreSQL recovery fixture")
		}
		ca, err := os.ReadFile(os.Getenv(fixture + "CA"))
		if err != nil {
			t.Fatal(err)
		}
		config = source{Engine: "postgres", Host: "127.0.0.1", Port: parseTestPort(t, port),
			Database: "recovery_target", User: "recovery_writer", Password: os.Getenv(fixture + "TARGET_PASSWORD"), CACertificatePEM: string(ca)}
	} else {
		config = catalogFixture(t, "postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD")
	}
	readonly := config
	readonly.ReadOnly = true
	db := catalogConnection(t, config)
	newTable := func(t *testing.T) object {
		t.Helper()
		item := object{Schema: "public", Name: "native_temporal_" + strings.ToLower(rand.Text()), Kind: "table"}
		table := qualified("postgres", item)
		catalogExec(t, db, "CREATE TABLE "+table+" (id BIGINT PRIMARY KEY, day DATE, wall_time TIMESTAMP(6), instant TIMESTAMPTZ(6))")
		t.Cleanup(func() { catalogExec(t, db, "DROP TABLE "+table) })
		return item
	}
	from := newTable(t)
	catalogExec(t, db, "INSERT INTO "+qualified("postgres", from)+` VALUES
		(1, DATE '2024-02-29', TIMESTAMP '2024-02-29 23:59:58.123456', TIMESTAMPTZ '2024-02-29 23:59:58.654321-05:30'),
		(2, NULL, NULL, NULL)`)
	mapping := []nativeImportMapping{{"id", "id"}, {"day", "day"}, {"wall_time", "wall_time"}, {"instant", "instant"}}
	call := func(t *testing.T, operation string, req any) []byte {
		t.Helper()
		input, err := json.Marshal(req)
		if err != nil {
			t.Fatal(err)
		}
		var output bytes.Buffer
		status := runDriver([]string{nativeProtocolFlag, operation}, bytes.NewReader(input), &output)
		payload, matchedBanner := bytes.CutPrefix(output.Bytes(), []byte(nativeProtocolBanner))
		if status != 0 || !matchedBanner {
			t.Fatalf("%s failed before a valid native response: exit %d", operation, status)
		}
		return payload
	}
	for _, test := range []struct{ name, format, legacy string }{
		{name: "csv", format: "csv"},
		{name: "jsonl", format: "jsonl"},
		{name: "legacy csv", format: "csv", legacy: `id,day,wall_time,instant
1,2024-02-29T00:00:00Z,2024-02-29T23:59:58.123456Z,2024-03-01T05:29:58.654321Z
2,\N,\N,\N
`},
		{name: "legacy jsonl", format: "jsonl", legacy: `{"id":1,"day":"2024-02-29T00:00:00Z","wall_time":"2024-02-29T23:59:58.123456Z","instant":"2024-03-01T05:29:58.654321Z"}
{"id":2,"day":null,"wall_time":null,"instant":null}
`},
	} {
		t.Run(test.name, func(t *testing.T) {
			payload := []byte(test.legacy)
			if test.legacy == "" {
				operation := "native-export-" + test.format
				statement := "SELECT id, day, wall_time, instant FROM " + qualified("postgres", from) + " ORDER BY id"
				wire := call(t, operation, nativeExportRequest{Operation: operation, Source: readonly, SQL: &statement})
				data, exported, err := readNativeTestFrames(wire, nil)
				if err != nil || exported != 2 {
					t.Fatalf("invalid exported data: rows=%d, err=%v", exported, err)
				}
				payload = data
			}
			to := newTable(t)
			table := qualified("postgres", to)
			importData := nativeImportInput{Format: test.format, Contents: base64.StdEncoding.EncodeToString(payload),
				Environment: "staging", Mapping: mapping}
			importRows := func(operation string, peer source) *nativeImportReceipt {
				t.Helper()
				var reply response
				body := call(t, operation, request{Operation: operation, Source: peer, Object: to, NativeImport: &importData})
				if err := json.Unmarshal(body, &reply); err != nil || reply.Error != "" || reply.ChangeOutcomeUnknown ||
					reply.NativeImportIssue != nil || reply.NativeImport == nil || reply.NativeImport.Rows != 2 {
					t.Fatalf("%s: invalid import receipt: issue=%+v, err=%v", operation, reply.NativeImportIssue, err)
				}
				return reply.NativeImport
			}
			review := importRows(nativeImportPreview, readonly)
			var total int
			if err := db.QueryRow("SELECT count(*) FROM " + table).Scan(&total); err != nil || total != 0 || !validNativeTransferDigest(review.Digest) {
				t.Fatalf("preview changed the destination or omitted the review digest: total=%d, err=%v", total, err)
			}
			importData.Digest = review.Digest
			importRows(nativeImportApply, config)
			var matched int
			if err := db.QueryRow(`SELECT count(*), count(*) FILTER (WHERE
				(id=1 AND day=DATE '2024-02-29' AND wall_time=TIMESTAMP '2024-02-29 23:59:58.123456'
				AND instant=TIMESTAMPTZ '2024-03-01 05:29:58.654321+00') OR
				(id=2 AND day IS NULL AND wall_time IS NULL AND instant IS NULL)) FROM `+table).Scan(&total, &matched); err != nil || total != 2 || matched != 2 {
				t.Fatalf("round-trip changed PostgreSQL temporal values: total=%d, matched=%d, err=%v", total, matched, err)
			}
		})
	}
}
