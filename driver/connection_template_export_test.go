package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"os"
	"reflect"
	"strings"
	"testing"
)

func TestConnectionTemplateExportsOnlyPortableFieldsWithoutConnecting(t *testing.T) {
	t.Chdir(t.TempDir())
	const operation = "export-connection-template"
	const path = "inventory.dataflect-connection.json"
	const portable = `{"version":1,"name":"İstanbul 🐚","engine":"postgres","host":"2001:db8::1","port":5432,"database":"Inventory 数据库","user":"read@only","environment":"production"}`
	const wire = `{"operation":"` + operation + `","connection_template":` + portable + `,"transfer":{"path":"` + path + `"}}`
	var req request
	if err := decodeRequest(strings.NewReader(wire), operation, &req); err != nil {
		t.Fatal(err)
	}
	// An unusable source would fail validation if execute attempted to connect.
	req.Source = source{Engine: "unavailable", Password: "outside-template"}
	if result := assertExecute(t, req); result.Transfer == nil || result.Transfer.Rows != 0 {
		t.Fatalf("unexpected transfer: %+v", result.Transfer)
	}
	file, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	var got, want map[string]any
	if err := json.Unmarshal([]byte(portable), &want); err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(file, &got); err != nil || !reflect.DeepEqual(got, want) {
		t.Fatalf("unexpected portable template: %s (%v)", file, err)
	}
	req.ConnectionTemplate.Name = "Do not overwrite"
	if result, err := execute(context.Background(), req); !errors.Is(err, errExportPathExists) || result.Transfer != nil {
		t.Fatalf("unexpected overwrite result: %+v (%v)", result.Transfer, err)
	}
	if after, err := os.ReadFile(path); err != nil || !bytes.Equal(after, file) {
		t.Fatalf("overwrite changed the first template: %s (%v)", after, err)
	}
	if files, err := os.ReadDir("."); err != nil || len(files) != 1 || files[0].Name() != path {
		t.Fatalf("unexpected workspace files: %v (%v)", files, err)
	}
}

func TestConnectionTemplateRejectsInvalidPayloadsAndPaths(t *testing.T) {
	t.Chdir(t.TempDir())
	valid := connectionTemplate{Version: 1, Name: "Analytics", Engine: "mysql", Host: "db.example.test", Port: 3306, Database: "application", User: "reader", Environment: "staging"}
	req := request{Operation: "export-connection-template", Transfer: transferRequest{Path: "analytics.dataflect-connection.json"}}
	reject := func() {
		t.Helper()
		if result, err := execute(context.Background(), req); err == nil || result.Transfer != nil {
			t.Fatalf("invalid template exported: %+v (%v)", result, err)
		}
	}
	reject()
	for _, change := range []func(*connectionTemplate){
		func(template *connectionTemplate) { template.Version = 0 },
		func(template *connectionTemplate) { template.Name = "\u2000" },
		func(template *connectionTemplate) { template.Name = strings.Repeat("🙂", 81) },
		func(template *connectionTemplate) { template.Engine = "sqlite" },
		func(template *connectionTemplate) { template.Host = "postgres://user:secret@server" },
		func(template *connectionTemplate) { template.Host = "server:3306" },
		func(template *connectionTemplate) { template.Port = 0 },
		func(template *connectionTemplate) { template.Port = 65536 },
		func(template *connectionTemplate) { template.Database = "bad\u0080database" },
		func(template *connectionTemplate) { template.User = "\xff" },
		func(template *connectionTemplate) { template.Environment = "testing" },
	} {
		template := valid
		change(&template)
		req.ConnectionTemplate = &template
		reject()
	}
	req.ConnectionTemplate = &valid
	for _, path := range []string{"invalid.json", "invalid.dataflect-connection.json.tmp", "../outside.dataflect-connection.json", ".private/file.dataflect-connection.json"} {
		req.Transfer.Path = path
		reject()
	}
	if files, err := os.ReadDir("."); err != nil || len(files) != 0 {
		t.Fatalf("invalid requests left workspace files: %v (%v)", files, err)
	}
}

func TestConnectionTemplateRequestRejectsUnsupportedFieldsAndLossyJSON(t *testing.T) {
	const operation = "export-connection-template"
	const valid = `{"operation":"export-connection-template","connection_template":{"version":1,"name":"\uD83D\uDE42","engine":"mysql","host":"localhost","port":3306,"database":"test","user":"reader","environment":"unclassified"},"transfer":{"path":"test.dataflect-connection.json"}}`
	var req request
	if err := decodeRequest(strings.NewReader(valid), operation, &req); err != nil || req.ConnectionTemplate == nil || req.ConnectionTemplate.Name != "🙂" {
		t.Fatalf("valid escaped template decoded incorrectly: %+v (%v)", req.ConnectionTemplate, err)
	}
	for _, field := range []string{`"id":41`, `"password":"secret"`, `"ca_certificate_pem":"secret"`, `"access":"review_writes"`, `"local_plaintext":true`} {
		bad := strings.Replace(valid, `"version":1`, `"version":1,`+field, 1)
		if err := decodeRequest(strings.NewReader(bad), operation, &req); err == nil {
			t.Errorf("accepted unsupported field %s", field)
		}
	}
	for _, bad := range [][]byte{
		[]byte(strings.Replace(valid, `\uD83D\uDE42`, `\uDE42`, 1)),
		bytes.Replace([]byte(valid), []byte(`\uD83D\uDE42`), []byte{0xff}, 1),
		[]byte(valid + `{}`),
		append([]byte(valid), bytes.Repeat([]byte{' '}, connectionTemplateRequestLimit-len(valid)+1)...),
	} {
		if err := decodeRequest(bytes.NewReader(bad), operation, &req); err == nil {
			t.Errorf("accepted invalid or oversized JSON request of %d bytes", len(bad))
		}
	}
}
