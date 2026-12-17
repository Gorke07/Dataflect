package main

import (
	"encoding/json"
	"math"
	"reflect"
	"strings"
	"testing"
)

func TestNativeDataProbeWire(t *testing.T) {
	digest := strings.Repeat("a", 64)
	tests := map[string]struct {
		keys  string
		valid bool
	}{
		"exact extremes":   {`[[-9223372036854775808,9],[9223372036854775807,0]]`, true},
		"empty":            {`[]`, false},
		"null":             {`null`, false},
		"null key":         {`[[1],null]`, false},
		"null component":   {`[[1,null]]`, false},
		"string":           {`[["1"]]`, false},
		"fraction":         {`[[1.0]]`, false},
		"overflow":         {`[[9223372036854775808]]`, false},
		"repeated":         {`[[123,-99],[123,-99]]`, false},
		"different widths": {`[[1,2],[3]]`, false},
		"too many":         {`[` + strings.Repeat(`[1],`, 50) + `[2]]`, false},
		"too wide":         {`[[` + strings.Repeat(`0,`, 16) + `0]]`, false},
	}
	for name, tc := range tests {
		t.Run(name, func(t *testing.T) {
			req := request{
				nativeInvocation: true,
				Operation:        nativeDataProbeOperation,
				Source:           source{Engine: "postgres", ReadOnly: true},
				Object:           object{Schema: "public", Name: "items", Kind: "table"},
				NativeDataProbe:  &nativeDataProbeRequest{},
			}
			err := json.Unmarshal([]byte(`{"layout_revision":"`+digest+`","keys":`+tc.keys+`}`), req.NativeDataProbe)
			keys, order := nativeDataProbeKeys(req)
			if valid := err == nil && keys != nil; valid != tc.valid {
				t.Fatalf("valid=%t err=%v, want valid=%t", valid, err, tc.valid)
			}
			if tc.valid {
				want := []string{nativeDataSignedIdentity([]int64{math.MinInt64, 9}), nativeDataSignedIdentity([]int64{math.MaxInt64, 0})}
				if !reflect.DeepEqual(order, want) {
					t.Fatalf("order=%v want %v", order, want)
				}
				req.Source.ReadOnly = false
				if keys, _ := nativeDataProbeKeys(req); keys != nil {
					t.Fatal("write-capable probe accepted")
				}
				req.Source.ReadOnly = true
				req.nativeInvocation = false
				if keys, _ := nativeDataProbeKeys(req); keys != nil {
					t.Fatal("legacy invocation accepted")
				}
			}
		})
	}

	for _, fields := range []string{
		`"keys":[[1]],"unknown":true`,
		`"keys":[[1]],"keys":[[2]]`,
		`"keys":[[1]],"layout_revision":"` + digest + `"`,
	} {
		var input nativeDataProbeRequest
		if err := json.Unmarshal([]byte(`{"layout_revision":"`+digest+`",`+fields+`}`), &input); err == nil {
			t.Fatalf("invalid probe fields accepted: %s", fields)
		}
	}
}

func TestNativeDataProbePreservesNullPositions(t *testing.T) {
	digest := strings.Repeat("a", 64)
	wire, err := json.Marshal(response{NativeDataProbe: &nativeDataProbe{Revisions: []*string{nil, &digest, nil}}})
	if err != nil || string(wire) != `{"native_data_probe":{"revisions":[null,"`+digest+`",null]}}` {
		t.Fatalf("wire=%s err=%v", wire, err)
	}
}
