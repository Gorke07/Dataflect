package main

import (
	"encoding/json"
	"math"
	"reflect"
	"strings"
	"testing"
)

func TestNativeDataScanCursorInput(t *testing.T) {
	digest := strings.Repeat("1", 64)
	tests := map[string]struct {
		payload string
		valid   bool
	}{
		"fresh maximum": {`{"limit":1024}`, true},
		"valid":         {`{"limit":1,"after":[-9223372036854775808,3],"through":[9223372036854775807,-8],"shape":"` + digest + `"}`, true},
		"partial":       {`{"limit":1,"through":[2]}`, false},
		"explicit null": {`{"limit":1,"shape":null}`, false},
		"null member":   {`{"limit":1,"after":[null],"through":[2],"shape":"` + digest + `"}`, false},
		"fraction":      {`{"limit":1,"after":[1.0],"through":[2],"shape":"` + digest + `"}`, false},
		"overflow":      {`{"limit":1,"after":[1],"through":[9223372036854775808],"shape":"` + digest + `"}`, false},
		"equal limits":  {`{"limit":1,"after":[2],"through":[2],"shape":"` + digest + `"}`, false},
		"map unknown":   {`{"limit":1,"unknown":false}`, false},
		"page too big":  {`{"limit":1025}`, false},
	}
	for name, tc := range tests {
		t.Run(name, func(t *testing.T) {
			input := &nativeDataScanRequest{}
			err := json.Unmarshal([]byte(tc.payload), input)
			req := request{nativeInvocation: true, Operation: nativeDataScanOperation,
				Source: source{Engine: "postgres", ReadOnly: true}, Object: object{Schema: "public", Name: "items", Kind: "table"},
				NativeDataScan: input}
			if got := err == nil && validNativeDataScan(req); got != tc.valid {
				t.Fatalf("decoded=%+v err=%v valid=%v want %v", input, err, got, tc.valid)
			}
		})
	}
}

func TestNativeDataScanPredicatesBindLexicographicKey(t *testing.T) {
	item := object{Schema: "main", Name: "wide", Kind: "table"}
	columns := []nativeDataColumn{{Name: "first", Kind: "integer"}, {Name: "odd name", Kind: "integer"}}
	names := []string{"odd name", "first"}
	for _, engine := range []string{"postgres", "mysql"} {
		binds := dataBindings{engine: engine}
		query := nativeDataScanStatement(&binds, item, columns, names, nativeDataKeyFromInts([]int64{-5, 6}), nativeDataKeyFromInts([]int64{8, -11}), 20)
		var where string
		var args []any
		if engine == "postgres" {
			where = ` FROM ONLY "main"."wide" WHERE ("odd name","first")>($1,$2) AND ("odd name","first")<=($3,$4) ORDER BY "odd name","first" LIMIT $5`
			args = []any{int64(-5), int64(6), int64(8), int64(-11), int64(21)}
		} else {
			where = " FROM `main`.`wide` FORCE INDEX (`PRIMARY`) WHERE ((`odd name`>?) OR (`odd name`=? AND `first`>?)) AND ((`odd name`<?) OR (`odd name`=? AND `first`<=?)) ORDER BY `odd name`,`first` LIMIT ?"
			args = []any{int64(-5), int64(-5), int64(6), int64(8), int64(8), int64(-11), int64(21)}
		}
		if !strings.HasSuffix(query, where) || !reflect.DeepEqual(binds.args, args) {
			t.Errorf("%s: query %s args %v", engine, query, binds.args)
		}
	}
}

func TestNativeDataScanOnlyAllowsExactDeclaredIntegerKeys(t *testing.T) {
	for _, tc := range []struct {
		engine, raw string
		bounds      nativeDataKeyBounds
		valid       bool
	}{
		{"postgres", "integer", nativeDataKeyBounds{min: math.MinInt32, max: math.MaxInt32}, true},
		{"postgres", "bigint", nativeDataKeyBounds{min: math.MinInt64, max: math.MaxInt64}, true},
		{"postgres", "domain", nativeDataKeyBounds{}, false},
		{"postgres", "integer unsigned", nativeDataKeyBounds{}, false},
		{"postgres", "bigint unsigned", nativeDataKeyBounds{}, false},
		{"mysql", "tinyint(4)", nativeDataKeyBounds{min: math.MinInt8, max: math.MaxInt8}, true},
		{"mysql", "mediumint", nativeDataKeyBounds{min: -1 << 23, max: 1<<23 - 1}, true},
		{"mysql", "bigint(20)", nativeDataKeyBounds{min: math.MinInt64, max: math.MaxInt64}, true},
		{"mysql", "tinyint unsigned", nativeDataKeyBounds{max: math.MaxUint8}, true},
		{"mysql", "smallint(5) unsigned", nativeDataKeyBounds{max: math.MaxUint16}, true},
		{"mysql", "mediumint(8) unsigned", nativeDataKeyBounds{max: 1<<24 - 1}, true},
		{"mysql", "int unsigned", nativeDataKeyBounds{max: math.MaxUint32}, true},
		{"mysql", "int(10) unsigned", nativeDataKeyBounds{max: math.MaxUint32}, true},
		{"mysql", "bigint unsigned", nativeDataKeyBounds{unsigned: true}, true},
		{"mysql", "bigint(20) unsigned", nativeDataKeyBounds{unsigned: true}, true},
		{"mysql", "int(11) unsigned zerofill", nativeDataKeyBounds{}, false},
		{"mysql", "int(01) unsigned", nativeDataKeyBounds{}, false},
		{"mysql", "smallint(256) unsigned", nativeDataKeyBounds{}, false},
		{"mysql", "int unsigned ", nativeDataKeyBounds{}, false},
	} {
		got, ok := nativeDataScanKeyBounds(tc.engine, nativeDataColumn{DataType: tc.raw, Kind: "integer"})
		if ok != tc.valid || ok && got != tc.bounds {
			t.Errorf("%s %s: bounds %+v valid=%v, want %+v valid=%v", tc.engine, tc.raw, got, ok, tc.bounds, tc.valid)
		}
	}
	bounds := []nativeDataKeyBounds{{min: math.MinInt8, max: math.MaxInt8}, {max: math.MaxUint32}}
	if !nativeDataScanKeyFits(nativeDataKeyFromInts([]int64{math.MinInt8, 0}), bounds) || !nativeDataScanKeyFits(nativeDataKeyFromInts([]int64{math.MaxInt8, math.MaxUint32}), bounds) ||
		nativeDataScanKeyFits(nativeDataKeyFromInts([]int64{math.MinInt8 - 1, 0}), bounds) || nativeDataScanKeyFits(nativeDataKeyFromInts([]int64{0, -1}), bounds) ||
		nativeDataScanKeyFits(nativeDataKeyFromInts([]int64{0, math.MaxUint32 + 1}), bounds) {
		t.Fatal("incorrect mixed signed/unsigned bounds")
	}
	unsigned := []nativeDataKeyBounds{{unsigned: true}}
	if !nativeDataScanKeyFits(nativeDataKey{{unsigned: math.MaxUint64, isUnsigned: true}}, unsigned) ||
		!nativeDataScanKeyFits(nativeDataKey{{isUnsigned: true}}, unsigned) ||
		nativeDataScanKeyFits(nativeDataKeyFromInts([]int64{0}), unsigned) ||
		nativeDataScanKeyFits(nativeDataKey{{unsigned: 1, isUnsigned: true}}, bounds[:1]) {
		t.Fatal("BIGINT UNSIGNED accepts the full typed unsigned domain only")
	}
}

func TestNativeDataScanFingerprintDoesNotChangeRevision(t *testing.T) {
	for _, tc := range []struct {
		kind string
		raw  any
	}{
		{"binary", []byte{0, 255}}, {"text", strings.Repeat("é", 160)}, {"integer", int64(-42)}, {"float", float32(0.1)}, {"text", nil},
	} {
		standard, size, err := nativeDataFingerprint(tc.kind, tc.raw)
		scan, scanSize, scanErr := nativeDataCellFingerprint(tc.kind, tc.raw, false)
		if err != nil || scanErr != nil || standard.Digest != scan.Digest || size != scanSize || scan.Display != (value{}) {
			t.Errorf("different scan fingerprint for %s", tc.kind)
		}
	}
}
