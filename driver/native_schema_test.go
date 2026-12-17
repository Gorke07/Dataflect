package main

import (
	"context"
	"strings"
	"testing"
)

func TestNativeSchemaValidatesReadOnlyScopeBeforeConnecting(t *testing.T) {
	schema := "Exact namespace"
	empty := ""
	invalid := "bad" + string(rune(0))
	for _, tc := range []struct {
		name string
		req  request
		want string
	}{
		{"writable", request{Operation: "native-schema-names", Source: source{Engine: "mysql"}}, "read-only"},
		{"sqlite", request{Operation: "native-schema-names", Source: source{Engine: "sqlite", ReadOnly: true}}, "read-only"},
		{"extraneous namespace", request{Operation: "native-schema-names", Source: source{Engine: "postgres", ReadOnly: true}, SchemaName: &schema}, "does not accept"},
		{"empty namespace", request{Operation: "native-schema-snapshot", Source: source{Engine: "postgres", ReadOnly: true}, SchemaName: &empty}, "exact, available"},
		{"invalid namespace", request{Operation: "native-schema-snapshot", Source: source{Engine: "mysql", ReadOnly: true}, SchemaName: &invalid}, "exact, available"},
		{"unsupported operation", request{Operation: "query", Source: source{Engine: "mysql", ReadOnly: true}, SchemaName: &schema}, "only for a native schema snapshot"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			_, err := execute(context.Background(), tc.req)
			if err == nil || !strings.Contains(err.Error(), tc.want) {
				t.Fatalf("got %v, want %q before connection", err, tc.want)
			}
		})
	}
	if err := validateNativeSchemaRequest(request{Operation: "native-schema-snapshot", Source: source{Engine: "postgres", ReadOnly: true}, SchemaName: &schema}); err != nil {
		t.Fatalf("exact namespace rejected: %v", err)
	}
}

func TestNativeSchemaMetadataValidationDoesNotTreatPartialKeysAsComplete(t *testing.T) {
	table := catalogTable{
		Object:  object{Schema: "exact", Name: "composite", Kind: "table"},
		Columns: []catalogColumn{{Name: "later_key", Type: "integer", PrimaryKey: 2}},
	}
	snapshot := &catalogSnapshot{Tables: []catalogTable{table}}
	if err := validateNativeCatalog(snapshot); err == nil {
		t.Fatal("incomplete primary-key metadata advertised as complete")
	}
	snapshot.Tables[0].Limitations = []string{"columns"}
	if err := validateNativeCatalog(snapshot); err != nil {
		t.Fatalf("explicitly partial metadata rejected: %v", err)
	}
	snapshot.Tables[0].Columns = append(snapshot.Tables[0].Columns, table.Columns[0])
	if err := validateNativeCatalog(snapshot); err == nil {
		t.Fatal("ambiguous duplicate column accepted")
	}
}
