package main

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/binary"
	"encoding/csv"
	"errors"
	"fmt"
	"io"
	"reflect"
	"strings"
	"testing"
	"time"
)

func TestNativeExportRequestHasOneReadOnlySourceAndNoPath(t *testing.T) {
	const base = `{"operation":"native-export-csv","source":{"engine":"postgres","read_only":true},`
	const relationJSON = `"object":{"schema":"Inventory","name":"Order History","kind":"table"}`
	const browse = `"browse":{"page":0,"filters":[{"column":"buyer","value":"a_%" }],"sorts":[{"column":"id","descending":true}]}`
	req, err := decodeNativeExportRequest(strings.NewReader(base+relationJSON+","+browse+"}"), nativeExportCSV, false)
	if err != nil || req.Object.Schema != "Inventory" || req.Page != 0 ||
		!reflect.DeepEqual(req.Filters, []filter{{Column: "buyer", Operator: "contains", Term: "a_%"}}) ||
		!reflect.DeepEqual(req.Sorts, []dataSort{{Column: "id", Direction: "desc"}}) {
		t.Fatalf("decoded table controls: %+v error=%v", req, err)
	}
	sql := base + `"sql":"SELECT 'π';"}`
	req, err = decodeNativeExportRequest(strings.NewReader(sql), nativeExportCSV, false)
	if err != nil || req.SQL != "SELECT 'π';" || req.Object != (object{}) {
		t.Fatalf("decoded SQL: %q error=%v", req.SQL, err)
	}
	for name, payload := range map[string]string{
		"no source kind":    base + `"browse":{}}`,
		"both source kinds": base + relationJSON + `,"sql":"SELECT 1"}`,
		"sql browse":        base + `"sql":"SELECT 1",` + browse + "}",
		"page offset":       base + relationJSON + `,"browse":{"page":3}}`,
		"transfer path":     base + relationJSON + `,"transfer":{"path":"data.csv"}}`,
		"top path":          base + relationJSON + `,"path":"data.csv"}`,
		"source path":       strings.Replace(sql, `"read_only":true`, `"read_only":true,"path":"private.sqlite"`, 1),
		"writable":          strings.Replace(sql, `"read_only":true`, `"read_only":false`, 1),
		"sqlite":            strings.Replace(sql, `"postgres"`, `"sqlite"`, 1),
		"invalid utf8":      strings.Replace(sql, "π", "\xff", 1),
		"bad surrogate":     strings.Replace(sql, "π", `\uD800`, 1),
		"trailing request":  sql + "{}",
		"wrong operation":   strings.Replace(sql, nativeExportCSV, nativeExportJSONL, 1),
	} {
		t.Run(name, func(t *testing.T) {
			var output bytes.Buffer
			if err := runNativeExportCLI(t.Context(), nativeExportCSV, false, strings.NewReader(payload), &output); err == nil || output.Len() != 0 {
				t.Fatalf("invalid request started the stream: error=%v output=%d bytes", err, output.Len())
			}
		})
	}
	for _, operation := range []string{nativeExportCSV, nativeExportJSONL} {
		if operationTimeout(operation) != 90*time.Second {
			t.Errorf("%s did not receive the export time budget", operation)
		}
	}
}

func TestNativeExportFramingBoundariesAndEmptyStream(t *testing.T) {
	var output bytes.Buffer
	frames := &nativeExportFrames{ctx: context.Background(), output: &output}
	payload := bytes.Repeat([]byte{0xAB}, 2*nativeExportChunkMax+17)
	if count, err := frames.Write(payload); err != nil || count != len(payload) {
		t.Fatalf("write count=%d error=%v", count, err)
	}
	if err := frames.finish(61); err != nil {
		t.Fatal(err)
	}
	var sizes []uint32
	decoded, rows, err := readNativeTestFrames(output.Bytes(), &sizes)
	if err != nil || !bytes.Equal(decoded, payload) || rows != 61 ||
		!reflect.DeepEqual(sizes, []uint32{nativeExportChunkMax, nativeExportChunkMax, 17}) {
		t.Fatalf("payload bytes=%d sizes=%v rows=%d err=%v", len(decoded), sizes, rows, err)
	}
	output.Reset()
	frames = &nativeExportFrames{ctx: context.Background(), output: &output}
	if err := frames.finish(0); err != nil {
		t.Fatal(err)
	}
	if want := append([]byte(nativeExportMagic), make([]byte, 8)...); !bytes.Equal(output.Bytes(), want) {
		t.Fatalf("empty payload wire=%x", output.Bytes())
	}
}

func TestNativeExportFramingNeverCompletesAfterCancellationOrOverflow(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	var output bytes.Buffer
	frames := &nativeExportFrames{ctx: ctx, output: &output}
	if _, err := frames.Write([]byte("partial")); err != nil {
		t.Fatal(err)
	}
	cancel()
	if err := frames.finish(1); !errors.Is(err, context.Canceled) {
		t.Fatalf("finish after cancel: %v", err)
	}
	if _, _, err := readNativeTestFrames(output.Bytes(), nil); err == nil {
		t.Fatal("cancelled stream has a valid trailer")
	}
	output.Reset()
	frames = &nativeExportFrames{ctx: context.Background(), output: &output, bytes: transferMaxBytes - 1}
	if _, err := frames.Write([]byte("overflow")); err == nil || output.Len() != 0 {
		t.Fatal("over-limit payload was emitted")
	}
	if err := frames.finish(transferMaxRows + 1); err == nil || output.Len() != 0 {
		t.Fatal("over-limit receipt was emitted")
	}
	frames = &nativeExportFrames{ctx: context.Background(), output: nativeShortWriter{}}
	if _, err := frames.Write([]byte("body")); !errors.Is(err, io.ErrShortWrite) {
		t.Fatalf("short write accepted: %v", err)
	}
}

type nativeShortWriter struct{}

func (nativeShortWriter) Write(data []byte) (int, error) { return len(data) - 1, nil }

func readNativeTestFrames(wire []byte, sizes *[]uint32) ([]byte, uint32, error) {
	rest, success := bytes.CutPrefix(wire, []byte(nativeExportMagic))
	if !success {
		return nil, 0, errors.New("No native stream magic")
	}
	var payload []byte
	for len(rest) >= 4 {
		size := binary.BigEndian.Uint32(rest)
		rest = rest[4:]
		if size == 0 && len(rest) == 4 {
			return payload, binary.BigEndian.Uint32(rest), nil
		}
		if size == 0 || size > nativeExportChunkMax || int(size) > len(rest) {
			break
		}
		if sizes != nil {
			*sizes = append(*sizes, size)
		}
		payload = append(payload, rest[:size]...)
		rest = rest[size:]
	}
	return nil, 0, errors.New("No complete native export trailer")
}

func TestNativeCSVProtectionPreservesLegacyTransfersAndNumericValues(t *testing.T) {
	const input = `SELECT ' =1+1' AS "@header", -12 AS integer, NULL AS absent, '' AS blank, '\N' AS marker,
		'normal' AS unchanged`
	db, err := sql.Open("dataflect-sqlite", ":memory:")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	check := func(format exportFormat, header, userText string) {
		t.Helper()
		var output bytes.Buffer
		count, err := streamExportRows(context.Background(), &output, "sqlite", format, func(ctx context.Context) (*sql.Rows, error) {
			return db.QueryContext(ctx, input)
		})
		if err != nil || count != 1 {
			t.Fatalf("encoded rows=%d error=%v", count, err)
		}
		cells, err := csv.NewReader(&output).ReadAll()
		want := [][]string{{header, "integer", "absent", "blank", "marker", "unchanged"},
			{userText, "-12", csvNull, csvEmpty, `\\N`, "normal"}}
		if err != nil || !reflect.DeepEqual(cells, want) {
			t.Fatalf("encoded cells=%q want=%q error=%v", cells, want, err)
		}
	}
	check(exportCSV, "@header", " =1+1")
	check(exportSpreadsheetCSV, "'@header", "' =1+1")
	if value, err := protectExportCSVCell([]byte("-9007199254740993.250"), "DECIMAL", "-9007199254740993.250"); err != nil ||
		value != "-9007199254740993.250" {
		t.Fatalf("exact numeric changed: %q error=%v", value, err)
	}
	for _, text := range []string{"\tplain", "\rplain", "\nplain", "＋14", "\u200B＝formula", "\u202E @formula"} {
		if !csvNeedsFormulaEscape(text) {
			t.Errorf("spreadsheet header/text %q not escaped", text)
		}
	}
}

func TestNativeQueryExportStreamRejectsTooManyFieldsAndRows(t *testing.T) {
	db, err := sql.Open("dataflect-sqlite", ":memory:")
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	ctx := context.Background()
	fields := make([]string, transferMaxFields+1)
	for i := range fields {
		fields[i] = fmt.Sprintf("1 AS c%d", i)
	}
	for _, format := range []string{nativeExportCSV, nativeExportJSONL} {
		for _, tc := range []struct {
			sql, message string
		}{
			{"SELECT " + strings.Join(fields, ","), "512 fields"},
			{"WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<100001) SELECT i FROM n", "100,000-row"},
			{"SELECT 1; SELECT 2", "single SQL statement"},
			{"DELETE FROM never", "read-only"},
		} {
			req := request{Operation: format, Source: source{Engine: "sqlite", ReadOnly: true}, SQL: tc.sql}
			var output bytes.Buffer
			frames := &nativeExportFrames{ctx: ctx, output: &output}
			_, err := nativeExportRows(ctx, db, req, frames)
			if err == nil || !strings.Contains(err.Error(), tc.message) {
				t.Fatalf("expected %q under %s, got %v", tc.message, format, err)
			}
			if _, _, err := readNativeTestFrames(output.Bytes(), nil); err == nil {
				t.Fatalf("invalid %s contains a success trailer", format)
			}
		}
	}
}
