package main

import (
	"encoding/json"
	"fmt"
	"strings"
	"testing"
)

const liveDataProbeOperation = "native-data-probe"

type liveDataProbeReceipt struct {
	Revisions []*string `json:"revisions"`
}

func verifyLiveDataProbe(t *testing.T, cfg source, relation object, layout string, keys [][2]int64, expected []string) {
	t.Helper()
	probe, issue := runLiveDataProbe(t, cfg, relation, map[string]any{"layout_revision": layout, "keys": keys}, true)
	if probe == nil || issue != nil || len(probe.Revisions) != len(expected) {
		t.Fatalf("expected an ordered probe of %d rows, got %+v / %+v", len(expected), probe, issue)
	}
	for i, revision := range probe.Revisions {
		if expected[i] == "" {
			if revision != nil {
				t.Fatalf("probe returned a row for the absent key at position %d", i)
			}
		} else if revision == nil || *revision != expected[i] || !validNativeTransferDigest(*revision) {
			t.Fatalf("probe returned the wrong exact revision at position %d", i)
		}
	}
}

func expectLiveDataProbeIssue(t *testing.T, cfg source, relation object, payload any, negotiated bool, code string) {
	t.Helper()
	probe, issue := runLiveDataProbe(t, cfg, relation, payload, negotiated)
	if probe != nil || issue == nil || issue.Code != code {
		t.Fatalf("expected probe issue %q, got %+v / %+v", code, probe, issue)
	}
}

func testLiveDataProbeGuards(t *testing.T, cfg source, relation object, layout string, key [2]int64) {
	t.Helper()
	valid := map[string]any{"layout_revision": layout, "keys": [][2]int64{key}}
	writable := cfg
	writable.ReadOnly = false
	expectLiveDataProbeIssue(t, writable, relation, valid, true, "invalid_request")
	expectLiveDataProbeIssue(t, cfg, relation, valid, false, "invalid_request")
	expectLiveDataProbeIssue(t, cfg, relation, map[string]any{
		"layout_revision": strings.Repeat("f", 64), "keys": [][2]int64{key},
	}, true, "stale")

	for _, keys := range []string{
		"null", "[]", "[null]", "[[]]", "[[1,null]]", "[[1,2.0]]", "[[1,\"2\"]]", "[[1,9223372036854775808]]",
		"[[1,2],[1,2]]", "[[1],[1,2]]",
	} {
		payload := json.RawMessage(fmt.Sprintf(`{"layout_revision":%q,"keys":%s}`, layout, keys))
		expectLiveDataProbeIssue(t, cfg, relation, payload, true, "invalid_request")
	}
	oversize := make([][2]int64, 51)
	for i := range oversize {
		oversize[i] = [2]int64{0, int64(i)}
	}
	expectLiveDataProbeIssue(t, cfg, relation, map[string]any{
		"layout_revision": layout, "keys": oversize,
	}, true, "invalid_request")
	t.Run("duplicate JSON fields", func(t *testing.T) {
		for _, payload := range []string{
			fmt.Sprintf(`{"layout_revision":%q,"keys":[[1,2]],"keys":[[1,3]]}`, layout),
			fmt.Sprintf(`{"layout_revision":"obsolete","layout_revision":%q,"keys":[[1,2]]}`, layout),
		} {
			expectLiveDataProbeIssue(t, cfg, relation, json.RawMessage(payload), true, "invalid_request")
		}
	})
}

func runLiveDataProbe(t *testing.T, cfg source, relation object, payload any, negotiated bool) (*liveDataProbeReceipt, *nativeDataIssue) {
	t.Helper()
	wire, err := json.Marshal(map[string]any{
		"operation": liveDataProbeOperation, "source": cfg, "object": relation, "native_data_probe": payload,
	})
	if err != nil {
		t.Fatal(err)
	}
	args := []string{liveDataProbeOperation}
	if negotiated {
		args = append([]string{nativeProtocolFlag}, args...)
	}
	var output strings.Builder
	if status := runDriver(args, strings.NewReader(string(wire)), &output); status != 0 {
		t.Fatalf("native data probe invocation status %d", status)
	}
	result := output.String()
	if negotiated {
		var framed bool
		result, framed = strings.CutPrefix(result, nativeProtocolBanner)
		if !framed {
			t.Fatal("native data probe missing its protocol banner")
		}
	}
	var envelope struct {
		Probe json.RawMessage  `json:"native_data_probe"`
		Issue *nativeDataIssue `json:"native_data_issue"`
	}
	if err := json.Unmarshal([]byte(result), &envelope); err != nil {
		t.Fatalf("invalid native data probe receipt: %v", err)
	}
	var probe *liveDataProbeReceipt
	if len(envelope.Probe) != 0 {
		decoder := json.NewDecoder(strings.NewReader(string(envelope.Probe)))
		decoder.DisallowUnknownFields()
		if err := decoder.Decode(&probe); err != nil {
			t.Fatalf("unexpected contents in native data probe receipt: %v", err)
		}
	}
	return probe, envelope.Issue
}
