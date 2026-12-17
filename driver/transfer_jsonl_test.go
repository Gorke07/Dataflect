package main

import (
	"bufio"
	"bytes"
	"context"
	"database/sql"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestSQLiteStreamJSONLKeepsTypesAndExactKeys(t *testing.T) {
	db := openJSONLSQLite(t)
	if _, err := db.Exec(`CREATE TABLE typed (enabled BOOLEAN, transient NUMERIC, moment DATETIME);
		INSERT INTO typed VALUES (1, 'literal nonnumber', '2026-01-02 03:04:05.123456Z')`); err != nil {
		t.Fatal(err)
	}
	const query = `SELECT enabled AS "enabled", transient, moment, 9223372036854775807 AS exact,
		1.25 AS real, NULL AS absent, x'00ff' AS bytes, x'' AS empty_bytes, 'example' AS "A",
		'{"duplicated":1,"duplicated":2}' AS "a", char(0) || char(10) || char(13) AS controls FROM typed`
	file := createJSONLTestFile(t)
	count, err := streamJSONL(context.Background(), file, "sqlite", func(ctx context.Context) (*sql.Rows, error) {
		return db.QueryContext(ctx, query)
	})
	if err != nil || count != 1 {
		t.Fatalf("stream count = %d, error = %v", count, err)
	}
	out, err := os.ReadFile(file.Name())
	if err != nil {
		t.Fatal(err)
	}
	want := `{"enabled":true,"transient":"literal nonnumber","moment":"2026-01-02T03:04:05.123456Z","exact":9223372036854775807,"real":1.25,"absent":null,"bytes":{"$binary":"AP8="},"empty_bytes":{"$binary":""},"A":"example","a":"{\"duplicated\":1,\"duplicated\":2}","controls":"\u0000\n\r"}` + "\n"
	if string(out) != want {
		t.Fatalf("JSON Lines %s\nexpected %s", out, want)
	}
}

func TestJSONLScalarValueEncoding(t *testing.T) {
	tests := []struct {
		name, engine, dbType, want string
		value                      any
	}{
		{"numeric", "postgres", "NUMERIC", "1234567890000000.0400000000000001", "1234567890000000.0400000000000001"},
		{"decimal", "mysql", "DECIMAL", "99999999999999999999.0000009", []byte("99999999999999999999.0000009")},
		{"prepared_unsigned", "mysql", "UNSIGNED BIGINT", "18446744073709551615", []byte("18446744073709551615")},
		{"text_unsigned", "mysql", "UNSIGNED BIGINT", "18446744073709551615", ^uint64(0)},
		{"decimal_affinity_text", "sqlite", "DECIMAL", `"legacy"`, "legacy"},
		{"float32", "mysql", "FLOAT", "1.2", float32(1.2)},
		{"bytea", "postgres", "BYTEA", `{"$binary":"AAEC/w=="}`, []byte{0, 1, 2, 255}},
		{"mysql_geometry", "mysql", "GEOMETRY", `{"$binary":"AP8="}`, []byte{0, 255}},
		{"textual_json", "postgres", "JSON", `"{ \"a\": 1, \"a\": 2 }"`, []byte(`{ "a": 1, "a": 2 }`)},
		{"local_time", "postgres", "TIMESTAMP", `"2026-01-02T03:04:05.123456789+02:00"`, time.Date(2026, 1, 2, 3, 4, 5, 123456789, time.FixedZone("X", 7200))},
	}
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			var out bytes.Buffer
			buf := bufio.NewWriter(&out)
			if err := writeJSONLValue(buf, test.engine, test.dbType, test.value); err != nil {
				t.Fatal(err)
			}
			if err := buf.Flush(); err != nil {
				t.Fatal(err)
			}
			if out.String() != test.want {
				t.Fatalf("got %q, want %q", out.String(), test.want)
			}
		})
	}
	for _, value := range []any{float32(math.Inf(-1)), math.NaN(), math.Inf(1), "NaN", "+Infinity", "00", "", "\xff"} {
		buf := bufio.NewWriter(&bytes.Buffer{})
		if err := writeJSONLValue(buf, "postgres", "NUMERIC", value); err == nil {
			t.Fatalf("accepted invalid JSON number %#v", value)
		}
	}
	longText := strings.Repeat("x", 16*1024-1) + "€\n\x00" + strings.Repeat("a", 16*1024)
	var out bytes.Buffer
	buf := bufio.NewWriter(&out)
	if err := writeJSONLValue(buf, "postgres", "TEXT", longText); err != nil {
		t.Fatal(err)
	}
	if err := buf.Flush(); err != nil {
		t.Fatal(err)
	}
	var roundTrip string
	if err := json.Unmarshal(out.Bytes(), &roundTrip); err != nil || roundTrip != longText {
		t.Fatal("chunking changed valid text")
	}
}

func TestSQLiteStreamJSONLRejectsInvalidKeysAndLimits(t *testing.T) {
	db := openJSONLSQLite(t)
	columns := make([]string, transferMaxFields+1)
	for i := range columns {
		columns[i] = fmt.Sprintf("%d AS c%d", i, i)
	}
	for _, test := range []struct {
		name, statement, want string
	}{
		{"duplicate", `SELECT 1 AS Name, 2 AS Name WHERE 0`, "Use SQL aliases"},
		{"invalid_key", "SELECT 1 AS \"\xff\"", "valid UTF-8 field names"},
		{"invalid_text", "SELECT CAST(x'ff' AS TEXT)", "valid UTF-8 text"},
		{"field_limit", "SELECT " + strings.Join(columns, ","), "1 to 512 fields"},
		{"row_limit", `WITH RECURSIVE r(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM r WHERE x<100001) SELECT x FROM r`, "100,000-row"},
	} {
		t.Run(test.name, func(t *testing.T) {
			count, err := streamJSONL(context.Background(), createJSONLTestFile(t), "sqlite", func(ctx context.Context) (*sql.Rows, error) {
				return db.QueryContext(ctx, test.statement)
			})
			if err == nil || !strings.Contains(err.Error(), test.want) || count != 0 {
				t.Fatalf("stream count = %d, error = %v, want %q", count, err, test.want)
			}
		})
	}
	empty := createJSONLTestFile(t)
	count, err := streamJSONL(context.Background(), empty, "sqlite", func(ctx context.Context) (*sql.Rows, error) {
		return db.QueryContext(ctx, "SELECT 1 AS empty WHERE 0")
	})
	info, statErr := empty.Stat()
	if err != nil || statErr != nil || count != 0 || info.Size() != 0 {
		t.Fatalf("unexpected empty output: count = %d, %v, %v", count, err, statErr)
	}
}

func TestJSONLTransferWriterHonorsSharedByteLimitAndCancellation(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	limited := &jsonlTransferWriter{
		ctx: ctx, transferWriter: transferWriter{output: createJSONLTestFile(t), format: exportJSONL, written: transferMaxBytes - 1},
	}
	if count, err := limited.Write([]byte{'}'}); err != nil || count != 1 {
		t.Fatalf("byte limit boundary count = %d, error = %v", count, err)
	}
	if count, err := limited.Write([]byte{'\n'}); err == nil || !strings.Contains(err.Error(), "128 MiB") || count != 0 {
		t.Fatalf("byte limit overflow count = %d, error = %v", count, err)
	}
	cancel()
	if _, err := limited.Write(nil); !errors.Is(err, context.Canceled) {
		t.Fatalf("canceled writer error = %v", err)
	}
}

func openJSONLSQLite(t *testing.T) *sql.DB {
	t.Helper()
	db, err := sql.Open("sqlite3", ":memory:")
	if err != nil {
		t.Fatal(err)
	}
	db.SetMaxOpenConns(1)
	t.Cleanup(func() { _ = db.Close() })
	return db
}

func createJSONLTestFile(t *testing.T) *os.File {
	t.Helper()
	file, err := os.Create(filepath.Join(t.TempDir(), "result.jsonl"))
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = file.Close() })
	return file
}
