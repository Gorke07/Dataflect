package main

import (
	"encoding/json"
	"fmt"
	"math"
	"strings"
	"testing"
)

func TestNativeDataUnsigned64KeyWire(t *testing.T) {
	revision := strings.Repeat("a", 64)
	through := `[{"unsigned":"18446744073709551615"},32767]`
	tests := []struct {
		label, component string
		valid            bool
	}{
		{"zero", `{"unsigned":"0"}`, true},
		{"above signed maximum", `{"unsigned":"9223372036854775808"}`, true},
		{"one below maximum", `{"unsigned":"18446744073709551614"}`, true},
		{"maximum", `{"unsigned":"18446744073709551615"}`, true},
		{"overflow", `{"unsigned":"18446744073709551616"}`, false},
		{"untyped overflow", `18446744073709551615`, false},
		{"raw string", `"18446744073709551615"`, false},
		{"numeric atom", `{"unsigned":18446744073709551615}`, false},
		{"leading zeros", `{"unsigned":"01"}`, false},
		{"negative", `{"unsigned":"-1"}`, false},
		{"plus", `{"unsigned":"+1"}`, false},
		{"whitespace", `{"unsigned":"1 "}`, false},
		{"exponent", `{"unsigned":"1e3"}`, false},
		{"decimal", `{"unsigned":"1.0"}`, false},
		{"unicode digits", `{"unsigned":"１２"}`, false},
		{"null", `{"unsigned":null}`, false},
		{"empty", `{"unsigned":""}`, false},
		{"duplicate unsigned", `{"unsigned":"1","unsigned":"2"}`, false},
		{"mixed member types", `{"unsigned":"1","uuid":"00000000-0000-0000-0000-000000000000"}`, false},
	}
	for _, tc := range tests {
		t.Run(tc.label, func(t *testing.T) {
			key := fmt.Sprintf(`[%s,-32768]`, tc.component)
			var parsed nativeDataKey
			if err := json.Unmarshal([]byte(key), &parsed); (err == nil) != tc.valid {
				t.Fatalf("unexpected typed unsigned result: %v", err)
			}
			if tc.valid {
				raw, err := json.Marshal(parsed)
				if err != nil || string(raw) != key || !parsed[0].isUnsigned || parsed[1].isUnsigned {
					t.Fatalf("typed key lost exact or mixed representation: %s (%v)", raw, err)
				}
			}
			var scan nativeDataScanRequest
			if err := json.Unmarshal(fmt.Appendf(nil, `{"limit":1,"after":%s,"through":%s,"shape":%q}`, key, through, revision), &scan); (err == nil) != tc.valid {
				t.Fatalf("unexpected unsigned scan decoding: %v", err)
			}
			var probe nativeDataProbeRequest
			if err := json.Unmarshal(fmt.Appendf(nil, `{"keys":[%s],"layout_revision":%q}`, key, revision), &probe); (err == nil) != tc.valid {
				t.Fatalf("unexpected unsigned probe decoding: %v", err)
			}
			var selection nativeDataTransferSelection
			if err := json.Unmarshal(fmt.Appendf(nil, `{"typed_key":%s,"source_revision":%q}`, key, revision), &selection); (err == nil) != tc.valid {
				t.Fatalf("unexpected unsigned transfer decoding: %v", err)
			}
		})
	}
	min := nativeDataKey{{unsigned: 0, isUnsigned: true}, {integer: math.MinInt64}}
	signedEdge := nativeDataKey{{unsigned: 1 << 63, isUnsigned: true}, {integer: math.MinInt64}}
	high := nativeDataKey{{unsigned: math.MaxUint64, isUnsigned: true}, {integer: math.MinInt64}}
	highTie := nativeDataKey{{unsigned: math.MaxUint64, isUnsigned: true}, {integer: math.MaxInt64}}
	if compareNativeDataKeys(min, signedEdge) >= 0 || compareNativeDataKeys(signedEdge, high) >= 0 ||
		compareNativeDataKeys(high, highTie) >= 0 || compareNativeDataKeys(high, high) != 0 {
		t.Fatal("incorrect ordering at the mixed unsigned/signed tuple boundaries")
	}
}

func TestNativeDataUnsigned64RequiresMySQLFamily(t *testing.T) {
	after := nativeDataKey{{unsigned: 1 << 63, isUnsigned: true}, {integer: -1}}
	through := nativeDataKey{{unsigned: math.MaxUint64, isUnsigned: true}, {integer: -1}}
	for _, engine := range []string{"mysql", "postgres"} {
		t.Run(engine, func(t *testing.T) {
			mutation := nativeSignedTransferTestRequest()
			mutation.Source.Engine, mutation.NativeDataTransfer.Source.Engine = engine, engine
			selection := &mutation.NativeDataTransfer.Rows[0]
			selection.SignedKey, selection.TypedKey = nil, after
			layout := mutation.NativeDataTransfer.TargetLayout
			reader := mutation.Source
			reader.ReadOnly = true
			scan := request{nativeInvocation: true, Operation: nativeDataScanOperation, Source: reader, Object: mutation.Object,
				NativeDataScan: &nativeDataScanRequest{Limit: 1, After: after, Through: through, Shape: layout}}
			probe := request{nativeInvocation: true, Operation: nativeDataProbeOperation, Source: reader, Object: mutation.Object,
				NativeDataProbe: &nativeDataProbeRequest{LayoutRevision: layout, Keys: []nativeDataKey{after}}}
			want := engine == "mysql"
			keys, _ := nativeDataProbeKeys(probe)
			if validNativeDataScan(scan) != want || (keys != nil) != want || (validateNativeDataTransfer(mutation) == "") != want {
				t.Fatalf("scan, probe or transfer did not enforce the BIGINT UNSIGNED vendor boundary for %s", engine)
			}
		})
	}
}
