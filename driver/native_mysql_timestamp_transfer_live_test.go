package main

import (
	"bytes"
	"encoding/base64"
	"encoding/csv"
	"encoding/json"
	"io"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
)

func TestLiveMySQLRecoveryNativeTimestampTransferRoundTrip(t *testing.T) {
	writer := mysqlRecoveryFixture(t, "MAINTENANCE_GO")
	if writer.User != "writer_recoverygo" || writer.Database != "recoverymaintenance" {
		t.Fatal("refusing unexpected temporal transfer fixture account")
	}
	socket := os.Getenv(mysqlRecoveryFixturePrefix + "SOCKET")
	root := filepath.Dir(socket)
	info, err := os.Lstat(socket)
	if !strings.HasPrefix(filepath.Base(root), "cydbrm.") || err != nil || info.Mode()&os.ModeSocket == 0 ||
		os.Getenv("DATAFLECT_STATE_DIR") != filepath.Join(root, "state") {
		t.Fatal("a private disposable MySQL recovery server is required to change the global time zone")
	}
	admin := mysqlRecoveryAdmin(t)
	ctx := t.Context()
	if zone := recoveryQuery[string](t, ctx, admin, "SELECT @@global.time_zone"); zone != "SYSTEM" {
		t.Fatal("expected the disposable server's original time zone")
	}
	catalogExec(t, admin, "CREATE DATABASE recoverygo CHARACTER SET utf8mb4")
	t.Cleanup(func() {
		catalogExec(t, admin, "SET GLOBAL time_zone='SYSTEM'", "DROP DATABASE recoverygo")
	})
	catalogExec(t, admin,
		"GRANT TRIGGER, UPDATE ON recoverygo.* TO 'writer_recoverygo'@'127.0.0.1'",
		"CREATE TABLE recoverygo.temporal_source (id INT PRIMARY KEY, wall_time DATETIME(6), instant TIMESTAMP(6) NULL DEFAULT NULL) ENGINE=InnoDB")
	conn, err := admin.Conn(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	if _, err := conn.ExecContext(ctx, "SET SESSION time_zone='+00:00'"); err != nil {
		t.Fatal(err)
	}
	const wall = "2024-02-29 23:59:58.123456"
	const utc = "2024-02-29T23:59:58.654321Z"
	const sourceEpoch = "1709251198.654321"
	const legacyEpoch = "1709269198.654321"
	if _, err := conn.ExecContext(ctx, "INSERT INTO recoverygo.temporal_source VALUES (1, ?, '2024-02-29 23:59:58.654321'), (2, NULL, NULL)", wall); err != nil {
		t.Fatal(err)
	}
	writer.Database = "recoverygo"
	reader := writer
	writer.ReadOnly = false
	statement := "SELECT id, wall_time, instant FROM temporal_source ORDER BY id"
	sourceTable := object{Schema: "recoverygo", Name: "temporal_source", Kind: "table"}
	browse := &remoteBrowse{Sorts: []remoteBrowseSort{{Column: "id"}}}
	catalogExec(t, admin, "SET GLOBAL time_zone='+03:00'")
	payloads := make(map[string][]byte)
	for _, operation := range []string{nativeExportCSV, nativeExportJSONL} {
		req := nativeExportRequest{Operation: operation, Source: reader, SQL: &statement}
		payload := mysqlTimestampExport(t, req)
		req.SQL, req.Object, req.Browse = nil, &sourceTable, browse
		if fromTable := mysqlTimestampExport(t, req); !bytes.Equal(payload, fromTable) {
			t.Fatalf("%s table export and query export differ", operation)
		}
		format := strings.TrimPrefix(operation, "native-export-")
		payloads[format] = payload
		if format == "csv" {
			want := [][]string{{"id", "wall_time", "instant"}, {"1", wall, utc}, {"2", csvNull, csvNull}}
			got, err := csv.NewReader(bytes.NewReader(payload)).ReadAll()
			if err != nil || !reflect.DeepEqual(got, want) {
				t.Fatalf("CSV did not preserve the UTC tag, local wall time and NULLs: %q (%v)", got, err)
			}
		} else {
			decoder := json.NewDecoder(bytes.NewReader(payload))
			for _, want := range []map[string]any{{"id": float64(1), "wall_time": wall, "instant": utc}, {"id": float64(2), "wall_time": nil, "instant": nil}} {
				var got map[string]any
				if err := decoder.Decode(&got); err != nil || !reflect.DeepEqual(got, want) {
					t.Fatalf("JSON Lines did not preserve the UTC tag, local wall time and NULLs: %v (%v)", got, err)
				}
			}
			var extra json.RawMessage
			if err := decoder.Decode(&extra); err != io.EOF {
				t.Fatalf("unexpected content after the second JSON Lines row: %v", err)
			}
		}
	}
	if got := recoveryQuery[string](t, ctx, admin, "SELECT CAST(UNIX_TIMESTAMP(instant) AS CHAR) FROM recoverygo.temporal_source WHERE id=1"); got != sourceEpoch {
		t.Fatalf("fixture source epoch = %s, want %s", got, sourceEpoch)
	}
	catalogExec(t, admin, "SET GLOBAL time_zone='-05:00'")
	const legacyCSV = "id,wall_time,instant\n1," + wall + ",2024-02-29 23:59:58.654321\n2," + csvNull + "," + csvNull + "\n"
	const legacyJSONL = `{"id":1,"wall_time":"2024-02-29 23:59:58.123456","instant":"2024-02-29 23:59:58.654321"}
{"id":2,"wall_time":null,"instant":null}
`
	for _, test := range []struct {
		name, format, epoch string
		data                []byte
	}{
		{"round_trip_csv", "csv", sourceEpoch, payloads["csv"]},
		{"round_trip_jsonl", "jsonl", sourceEpoch, payloads["jsonl"]},
		{"offset_jsonl", "jsonl", sourceEpoch, bytes.ReplaceAll(payloads["jsonl"], []byte(utc), []byte("2024-03-01T02:59:58.654321+03:00"))},
		{"legacy_csv", "csv", legacyEpoch, []byte(legacyCSV)},
		{"legacy_jsonl", "jsonl", legacyEpoch, []byte(legacyJSONL)},
	} {
		t.Run(test.name, func(t *testing.T) {
			target := object{Schema: "recoverygo", Name: test.name, Kind: "table"}
			table := qualified("mysql", target)
			catalogExec(t, admin, "CREATE TABLE "+table+" LIKE recoverygo.temporal_source")
			input := nativeImportInput{
				Format: test.format, Contents: base64.StdEncoding.EncodeToString(test.data), Environment: "staging",
				Mapping: []nativeImportMapping{{"id", "id"}, {"wall_time", "wall_time"}, {"instant", "instant"}},
			}
			review := requireMySQLTimestampImport(t, nativeImportPreview, reader, target, &input)
			if total := recoveryQuery[int](t, ctx, admin, "SELECT COUNT(*) FROM "+table); total != 0 || !validNativeTransferDigest(review.Digest) {
				t.Fatalf("review inserted rows or omitted a valid digest: count=%d", total)
			}
			input.Digest = review.Digest
			requireMySQLTimestampImport(t, nativeImportApply, writer, target, &input)
			if count := recoveryQuery[int](t, ctx, admin, "SELECT COUNT(*) FROM "+table); count != 2 {
				t.Fatalf("expected exactly two imported rows, got %d", count)
			}
			var actualWall, actualEpoch string
			if err := admin.QueryRowContext(ctx, "SELECT CAST(wall_time AS CHAR), CAST(UNIX_TIMESTAMP(instant) AS CHAR) FROM "+table+" WHERE id=1").Scan(&actualWall, &actualEpoch); err != nil {
				t.Fatal(err)
			}
			if actualWall != wall || actualEpoch != test.epoch {
				t.Fatalf("restored wall time/epoch = %s / %s, want %s / %s", actualWall, actualEpoch, wall, test.epoch)
			}
			if nulls := recoveryQuery[int](t, ctx, admin, "SELECT COUNT(*) FROM "+table+" WHERE id=2 AND wall_time IS NULL AND instant IS NULL"); nulls != 1 {
				t.Fatalf("expected one restored NULL row, got %d", nulls)
			}
		})
	}

	catalogExec(t, admin, "SET GLOBAL time_zone='SYSTEM'")
	for _, operation := range []string{nativeExportCSV, nativeExportJSONL} {
		for _, req := range []nativeExportRequest{
			{Operation: operation, Source: reader, SQL: &statement},
			{Operation: operation, Source: reader, Object: &sourceTable, Browse: browse},
		} {
			wire, status := runMySQLTimestampNative(t, operation, req)
			if _, _, err := readNativeTestFrames(wire, nil); status != nativeExportTimeZoneExit || err == nil {
				t.Fatalf("%s did not report the unproved session time zone: exit=%d, stream=%v", operation, status, err)
			}
		}
	}
	target := object{Schema: "recoverygo", Name: "unproved_zone", Kind: "table"}
	catalogExec(t, admin, "CREATE TABLE "+qualified("mysql", target)+" LIKE recoverygo.temporal_source")
	input := nativeImportInput{Format: "jsonl", Contents: base64.StdEncoding.EncodeToString(payloads["jsonl"]), Environment: "staging",
		Mapping: []nativeImportMapping{{"id", "id"}, {"wall_time", "wall_time"}, {"instant", "instant"}}}
	reply := mysqlTimestampImport(t, nativeImportPreview, reader, target, &input)
	wantIssue := nativeImportIssue{Code: "invalid_value", Row: 1, Field: 3}
	if reply.NativeImport != nil || reply.Error != "" || reply.ChangeOutcomeUnknown || reply.NativeImportIssue == nil || *reply.NativeImportIssue != wantIssue {
		t.Fatalf("tagged timestamp with an unproved target zone gave issue %+v, want %+v", reply.NativeImportIssue, wantIssue)
	}
	if count := recoveryQuery[int](t, ctx, admin, "SELECT COUNT(*) FROM "+qualified("mysql", target)); count != 0 {
		t.Fatal("rejected timestamp review wrote rows")
	}
}

func mysqlTimestampExport(t *testing.T, req nativeExportRequest) []byte {
	t.Helper()
	wire, status := runMySQLTimestampNative(t, req.Operation, req)
	payload, rows, err := readNativeTestFrames(wire, nil)
	if status != 0 || err != nil || rows != 2 {
		t.Fatalf("%s failed: exit=%d, rows=%d, err=%v", req.Operation, status, rows, err)
	}
	return payload
}

func requireMySQLTimestampImport(t *testing.T, operation string, login source, target object, input *nativeImportInput) *nativeImportReceipt {
	t.Helper()
	reply := mysqlTimestampImport(t, operation, login, target, input)
	if reply.Error != "" || reply.ChangeOutcomeUnknown || reply.NativeImportIssue != nil || reply.NativeImport == nil || reply.NativeImport.Rows != 2 {
		t.Fatalf("%s: invalid import receipt: issue=%+v", operation, reply.NativeImportIssue)
	}
	return reply.NativeImport
}

func mysqlTimestampImport(t *testing.T, operation string, login source, target object, input *nativeImportInput) response {
	t.Helper()
	payload, status := runMySQLTimestampNative(t, operation, request{Operation: operation, Source: login, Object: target, NativeImport: input})
	var reply response
	if err := json.Unmarshal(payload, &reply); status != 0 || err != nil {
		t.Fatalf("%s failed before a valid native response: exit=%d, err=%v", operation, status, err)
	}
	return reply
}

func runMySQLTimestampNative(t *testing.T, operation string, req any) ([]byte, int) {
	t.Helper()
	body, err := json.Marshal(req)
	if err != nil {
		t.Fatal(err)
	}
	var output bytes.Buffer
	status := runDriver([]string{nativeProtocolFlag, operation}, bytes.NewReader(body), &output)
	payload, greeted := bytes.CutPrefix(output.Bytes(), []byte(nativeProtocolBanner))
	if !greeted {
		t.Fatalf("%s failed native negotiation: exit %d", operation, status)
	}
	return payload, status
}
