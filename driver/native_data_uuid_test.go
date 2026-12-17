package main

import (
	"encoding/json"
	"fmt"
	"strings"
	"testing"
)

func TestNativeDataUUIDKeyWire(t *testing.T) {
	const uuid = "01234567-89ab-cdef-8000-000000000001"
	through := `[{"uuid":"01234567-89ab-cdef-8000-000000000002"},0]`
	revision := strings.Repeat("a", 64)
	tests := []struct {
		label, key string
		valid      bool
	}{
		{"canonical with signed boundary", fmt.Sprintf(`[{"uuid":%q},-9223372036854775808]`, uuid), true},
		{"uppercase", fmt.Sprintf(`[{"uuid":%q},-1]`, strings.ToUpper(uuid)), false},
		{"missing separators", fmt.Sprintf(`[{"uuid":%q},-1]`, strings.ReplaceAll(uuid, "-", "")), false},
		{"braces", fmt.Sprintf(`[{"uuid":%q},-1]`, "{"+uuid+"}"), false},
		{"wrong separator positions", `[{"uuid":"0123456-789ab-cdef-8000-000000000001"},-1]`, false},
		{"nonhex", `[{"uuid":"01234567-89ab-cdef-8000-00000000000z"},-1]`, false},
		{"string instead of part", fmt.Sprintf(`[%q,-1]`, uuid), false},
		{"null UUID", `[{"uuid":null},-1]`, false},
		{"duplicate member", fmt.Sprintf(`[{"uuid":%q,"uuid":%q},-1]`, uuid, uuid), false},
		{"extra member", fmt.Sprintf(`[{"uuid":%q,"integer":0},-1]`, uuid), false},
		{"signed value overflow", fmt.Sprintf(`[{"uuid":%q},9223372036854775808]`, uuid), false},
	}
	for _, test := range tests {
		t.Run(test.label, func(t *testing.T) {
			var parsed nativeDataKey
			if err := json.Unmarshal([]byte(test.key), &parsed); (err == nil) != test.valid {
				t.Fatalf("unexpected typed UUID key result: %v", err)
			}
			if test.valid {
				raw, err := json.Marshal(parsed)
				if err != nil || string(raw) != test.key {
					t.Fatalf("typed key lost canonical representation: %s (%v)", raw, err)
				}
			}
			var scan nativeDataScanRequest
			if err := json.Unmarshal(fmt.Appendf(nil, `{"limit":1,"after":%s,"through":%s,"shape":%q}`, test.key, through, revision), &scan); (err == nil) != test.valid {
				t.Fatalf("unexpected UUID scan decoding: %v", err)
			}
			var probe nativeDataProbeRequest
			if err := json.Unmarshal(fmt.Appendf(nil, `{"keys":[%s],"layout_revision":%q}`, test.key, revision), &probe); (err == nil) != test.valid {
				t.Fatalf("unexpected UUID probe decoding: %v", err)
			}
			var selection nativeDataTransferSelection
			if err := json.Unmarshal(fmt.Appendf(nil, `{"typed_key":%s,"source_revision":%q}`, test.key, revision), &selection); (err == nil) != test.valid {
				t.Fatalf("unexpected UUID transfer decoding: %v", err)
			}
		})
	}
}
