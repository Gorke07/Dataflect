package main

import (
	"context"
	"reflect"
	"strings"
	"testing"
)

func TestRemoteBrowseBindsLiteralFiltersAndUsesCompositePrimaryKeyTieBreak(t *testing.T) {
	const literal = "Quote ' percent % underscore _ backslash \\"
	for _, dialect := range []string{"postgres", "mysql"} {
		t.Run(dialect, func(t *testing.T) {
			req := request{Operation: "open-object", Source: source{Engine: dialect}, Browse: &remoteBrowse{
				Filters: []remoteBrowseFilter{{Column: "title", Value: literal}, {Column: "tag", Value: "mIx"}},
				Sorts:   []remoteBrowseSort{{Column: "title"}, {Column: "tag", Descending: true}}, Page: 9,
			}}
			if err := applyRemoteBrowse(&req); err != nil || req.Page != 9 {
				t.Fatalf("normalized browse page=%d err=%v", req.Page, err)
			}
			fields := []column{{Name: "title"}, {Name: "tag"}, {Name: "id", Primary: 2}, {Name: "tenant", Primary: 1}}
			known := make(map[string]column, len(fields))
			for _, field := range fields {
				known[field.Name] = field
			}
			where, args, err := dataPredicate(dialect, known, req.Filters)
			if err != nil || !reflect.DeepEqual(args, []any{literal, "mIx"}) || strings.Contains(where, literal) || strings.Count(where, " AND ") != 1 {
				t.Fatalf("not a parameterized conjunction: %q, %v, %v", where, args, err)
			}
			order, err := dataOrdering(dialect, fields, known, req.Sorts)
			q := func(identifier string) string { return quote(dialect, identifier) }
			if expected := " ORDER BY " + q("title") + " ASC, " + q("tag") + " DESC, " + q("tenant") + ", " + q("id"); err != nil || order != expected {
				t.Fatalf("sort = %q (%v), expected %q", order, err, expected)
			}
			req.Filters[0].Column = "Title"
			if _, _, err := dataPredicate(dialect, known, req.Filters); err == nil {
				t.Fatal("filter accepted a case-mismatched column")
			}
		})
	}
}

func TestRemoteBrowseRejectsInvalidSettingsBeforeConnecting(t *testing.T) {
	fixtures := []struct {
		name, attributes string
	}{
		{"extra operation", `"operation":"query","source":{"engine":"postgres"},"browse":{}`},
		{"local", `"operation":"open-object","source":{"engine":"sqlite"},"browse":{}`},
		{"mixed plan", `"operation":"open-object","source":{"engine":"postgres"},"filters":[],"browse":{}`},
		{"mixed page", `"operation":"open-object","source":{"engine":"postgres"},"page":1,"browse":{}`},
		{"page range", `"operation":"open-object","source":{"engine":"postgres"},"browse":{"page":1000001}`},
		{"empty term", `"operation":"open-object","source":{"engine":"postgres"},"browse":{"filters":[{"column":"title","value":""}]}`},
		{"nul in search", `"operation":"open-object","source":{"engine":"postgres"},"browse":{"search":"before\u0000after"}`},
		{"duplicate sort", `"operation":"open-object","source":{"engine":"mysql"},"browse":{"sorts":[{"column":"id"},{"column":"id"}]}`},
	}
	for _, fixture := range fixtures {
		t.Run(fixture.name, func(t *testing.T) {
			var req request
			if err := decodeRequest(strings.NewReader("{"+fixture.attributes+"}"), "open-object", &req); err != nil {
				t.Fatal(err)
			}
			if _, err := execute(context.Background(), req); err == nil || strings.Contains(err.Error(), "hostname") {
				t.Fatalf("expected rejection before opening a connection, got %v", err)
			}
		})
	}
	if err := decodeRequest(strings.NewReader(`{"browse":{"sorts":[{"column":"id","direction":"desc"}]}}`), "open-object", &request{}); err == nil {
		t.Fatal("typed browse accepted an unknown sort wire property")
	}
}
