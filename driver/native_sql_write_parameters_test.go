package main

import (
	"bytes"
	"context"
	"encoding/json"
	"io"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

func TestNativeSQLWriteParameterDiscoveryAndGrammar(t *testing.T) {
	review := request{
		Operation: nativeSQLWriteReview, Source: source{Engine: "postgres", ReadOnly: true},
		NativeSQLWrite: &nativeSQLWriteRequest{Environment: "staging"},
		SQL:            "UPDATE public.items SET note='{{literal}}', cost={{cost}}, last_cost={{cost}} WHERE id={{id}} AND note={{old}};",
	}
	discovered := executeNativeSQLWrite(context.Background(), review)
	assertNativeSQLWriteDiscovery(t, discovered, "cost", "id", "old")
	review.SQL = "INSERT INTO public.items (id,note) VALUES ({{ID}}, {{label}})"
	assertNativeSQLWriteDiscovery(t, executeNativeSQLWrite(context.Background(), review), "ID", "label")
	review.SQL = "DELETE FROM public.items WHERE id={{id}}"
	assertNativeSQLWriteDiscovery(t, executeNativeSQLWrite(context.Background(), review), "id")

	for _, sql := range []string{
		"UPDATE {{schema}}.items SET cost=2 WHERE id=4",
		"UPDATE public.{{table}} SET cost=2 WHERE id=4",
		"UPDATE public.items SET {{column}}=2 WHERE id=4",
		"UPDATE public.items SET cost={{value}} + 2 WHERE id=4",
		"UPDATE public.items SET cost={{value}}suffix WHERE id=4",
		"UPDATE public.items SET cost={{9bad}} WHERE id=4",
		"UPDATE public.items SET cost=$1 WHERE id={{id}}",
		"UPDATE public.items SET cost=? WHERE id={{id}}",
		"UPDATE public.items SET cost=abs({{value}}) WHERE id=4",
		"UPDATE public.items SET cost={{value}} WHERE id IS {{null}}",
		"UPDATE public.items SET cost={{value}} WHERE {{condition}}",
		"UPDATE public.items SET cost={{value}} WHERE id={{id}}; SELECT 1",
		"INSERT INTO public.items (id,note) SELECT {{id}}, {{value}}",
		"INSERT INTO public.items ({{column}},note) VALUES (2,{{value}})",
		"WITH c AS (SELECT {{value}}) DELETE FROM public.items WHERE id=4",
	} {
		review.SQL = sql
		assertNativeSQLWriteParameterIssue(t, executeNativeSQLWrite(context.Background(), review), "unsupported_sql")
	}
	review.SQL = "DELETE FROM public.items WHERE id={{id}}"
	review.Parameters = map[string]queryParameter{"id": {Kind: "null"}}
	assertNativeSQLWriteParameterIssue(t, executeNativeSQLWrite(context.Background(), review), "invalid_parameters")
	review.Operation = nativeSQLWriteApply
	review.Source.ReadOnly = false
	review.NativeSQLWrite.Digest = strings.Repeat("a", 64)
	review.Parameters = nil
	assertNativeSQLWriteParameterIssue(t, executeNativeSQLWrite(context.Background(), review), "invalid_parameters")
}

func TestNativeSQLWriteStrictParameterWire(t *testing.T) {
	const query = `{"operation":"native-sql-write-review","source":{"engine":"postgres","read_only":true},` +
		`"sql":"UPDATE public.items SET label={{label}} WHERE id={{id}}","native_sql_write":{"environment":"staging"}`
	run := func(suffix string) (response, []byte) {
		t.Helper()
		return nativeSQLWriteWireReply(t, nativeSQLWriteReview, strings.NewReader(query+suffix+"}"))
	}
	discovered, raw := run("")
	assertNativeSQLWriteDiscovery(t, discovered, "label", "id")
	if string(raw) != "{\"required_parameters\":[\"label\",\"id\"]}\n" {
		t.Fatalf("unexpected discovery envelope: %s", raw)
	}
	for _, raw := range []string{
		`null`, `[]`, `{}`, `{"label":null}`,
		`{"label":{"kind":"text","text":null}}`, `{"label":{"kind":"text","another":"field"}}`,
		`{"label":{"kind":"text","kind":"null"}}`,
		`{"label":{"kind":"text"},"label":{"kind":"text"}}`,
		`{"label":{"kind":"text"}},"parameters":{"id":{"kind":"integer","text":"42"}}`,
		`{"label":{"kind":"text"},"other":{"kind":"integer","text":"42"}}`,
		`{"label":{"kind":"unknown"},"id":{"kind":"integer","text":"42"}}`,
	} {
		failed, _ := run(`,"parameters":` + raw)
		assertNativeSQLWriteParameterIssue(t, failed, "invalid_parameters")
	}
}

func TestNativeSQLWriteParameterPrecisionAndDigest(t *testing.T) {
	statement, err := parseNativeSQLWrite("UPDATE public.items SET amount={{amount}}, flag={{flag}}, note={{label}} WHERE id={{id}}", "postgres")
	if err != nil {
		t.Fatal(err)
	}
	amount := queryParameter{Kind: "real", Text: "+09007199254740993.25"}
	values := map[string]queryParameter{
		"amount": amount, "flag": {Kind: "boolean", Text: "true"}, "label": {Kind: "null"}, "id": {Kind: "integer", Text: "-9223372036854775808"},
	}
	if !statement.bindParameters(statement.parameterNames(), values) {
		t.Fatal("could not bind valid typed assignment and predicate parameters")
	}
	for i, cell := range []struct {
		field    column
		expected any
	}{
		{column{Type: "numeric(32,2)", ComparisonType: "numeric"}, "9007199254740993.25"},
		{column{Type: "boolean", ComparisonType: "boolean"}, "true"},
		{column{Type: "text", ComparisonType: "text", Nullable: "Yes"}, nil},
	} {
		arg, err := nativeSQLWriteArg("postgres", cell.field, statement.assignments[i].raw)
		if err != nil || arg != cell.expected {
			t.Fatalf("parameter %d was changed by its target binder, got %v (%v)", i, arg, err)
		}
	}
	key, err := nativeSQLWriteArg("postgres", column{Type: "bigint", ComparisonType: "bigint"}, statement.predicates[0].raw)
	if err != nil || key != "-9223372036854775808" {
		t.Fatalf("exact int64 predicate was changed: %v (%v)", key, err)
	}

	req := request{SQL: "UPDATE public.items SET amount=3 WHERE id=42", NativeSQLWrite: &nativeSQLWriteRequest{Environment: "staging"}}
	expectedV1, _ := migrationHash(struct {
		Version                            int
		SQL, Environment, Identity, Layout string
		Preimages                          []string
	}{1, req.SQL, "staging", "relation", "layout", []string{"row"}})
	unbound, _ := nativeSQLWriteDigest(req, "relation", "layout", []string{"row"})
	if unbound != expectedV1 || unbound == "" {
		t.Fatalf("unbound digest changed: %s", unbound)
	}
	req.SQL = "UPDATE public.items SET amount={{amount}} WHERE id={{id}}"
	req.Parameters = map[string]queryParameter{"amount": {Kind: "integer", Text: "4"}, "id": {Kind: "integer", Text: "42"}}
	first, _ := nativeSQLWriteDigest(req, "relation", "layout", []string{"row"})
	reordered := map[string]queryParameter{"id": req.Parameters["id"], "amount": req.Parameters["amount"]}
	req.Parameters = reordered
	same, _ := nativeSQLWriteDigest(req, "relation", "layout", []string{"row"})
	req.Parameters["amount"] = queryParameter{Kind: "real", Text: "4"}
	changedKind, _ := nativeSQLWriteDigest(req, "relation", "layout", []string{"row"})
	req.Parameters["amount"] = queryParameter{Kind: "integer", Text: "5"}
	changedValue, _ := nativeSQLWriteDigest(req, "relation", "layout", []string{"row"})
	if !validNativeTransferDigest(first) || first != same || first == changedKind || first == changedValue {
		t.Fatal("digest did not bind the exact parameter types and values")
	}
}

func nativeSQLWriteWireReply(t *testing.T, operation string, input io.Reader) (response, []byte) {
	t.Helper()
	var out bytes.Buffer
	if runDriver([]string{nativeProtocolFlag, operation}, input, &out) != 0 || !bytes.HasPrefix(out.Bytes(), []byte(nativeProtocolBanner)) {
		t.Fatal("reviewed write did not complete the native handshake")
	}
	raw := bytes.TrimPrefix(out.Bytes(), []byte(nativeProtocolBanner))
	var result response
	if err := json.Unmarshal(raw, &result); err != nil {
		t.Fatal("malformed reviewed write reply")
	}
	return result, raw
}

func assertNativeSQLWriteDiscovery(t *testing.T, response response, names ...string) {
	t.Helper()
	if !slices.Equal(response.RequiredParameters, names) || response.NativeSQLWrite != nil || response.NativeSQLWriteIssue != nil || response.Error != "" {
		t.Fatalf("expected discovery of %v, got %v / %v", names, response.RequiredParameters, response.NativeSQLWriteIssue)
	}
}

func assertNativeSQLWriteParameterIssue(t *testing.T, result response, issue string) {
	t.Helper()
	if result.NativeSQLWriteIssue == nil || result.NativeSQLWriteIssue.Code != issue || result.NativeSQLWrite != nil || len(result.RequiredParameters) != 0 {
		t.Fatalf("expected only %s, got %v (discovery %v)", issue, result.NativeSQLWriteIssue, result.RequiredParameters)
	}
}

func TestLiveNativeTypedSQLWrite(t *testing.T) {
	if vendor := os.Getenv("DATAFLECT_DB_TEST_TYPED_WRITE_VENDOR"); vendor != "" {
		if vendor != "mysql" && vendor != "mariadb" {
			t.Fatal("invalid MySQL-family typed write fixture selection")
		}
		for _, engine := range []struct{ name, wire, port, schema string }{
			{"postgres", "postgres", "DATAFLECT_DB_TEST_POSTGRES_PORT", "reviewed"},
			{vendor, "mysql", "DATAFLECT_DB_TEST_MYSQL_PORT", "dataflect_typed_write"},
		} {
			t.Run(engine.name, func(t *testing.T) {
				ca, err := os.ReadFile(os.Getenv("DATAFLECT_DB_TEST_CA_PATH"))
				if err != nil {
					t.Fatal("read the disposable typed write fixture CA")
				}
				target := source{Engine: engine.wire, Host: "127.0.0.1", Port: parseTestPort(t, os.Getenv(engine.port)),
					Database: "dataflect_typed_write", User: "typed_write_writer", Password: os.Getenv("DATAFLECT_DB_TEST_TYPED_WRITE_WRITER_PASSWORD"),
					CACertificatePEM: string(ca)}
				reference := target
				reference.User, reference.Password, reference.ReadOnly = "typed_write_reference", os.Getenv("DATAFLECT_DB_TEST_TYPED_WRITE_REFERENCE_PASSWORD"), true
				if target.Password == "" || reference.Password == "" || target.Password == reference.Password {
					t.Fatal("typed write fixture needs independent writer and reference credentials")
				}
				if target.Engine == "mysql" {
					flavor, err := mysqlBackupFlavor(context.Background(), catalogConnection(t, reference))
					if err != nil || flavor != engine.name {
						t.Fatalf("unexpected fixture flavor: %q (%v)", flavor, err)
					}
				}
				item := object{Schema: engine.schema, Name: "sql_write_rows", Kind: "table"}
				verifyLiveTypedSQLWrite(t, target, reference, item, true)
			})
		}
		return
	}
	const prefix = "DATAFLECT_TEST_NATIVE_SQL_WRITE_"
	parts := strings.Fields(os.Getenv(prefix + "ADDRESS"))
	if len(parts) == 0 {
		t.Skip("requires a disposable TLS SQL write fixture")
	}
	if len(parts) != 2 {
		t.Fatal("invalid SQL write fixture address")
	}
	engine := os.Getenv(prefix + "ENGINE")
	user, network, found := strings.Cut(parts[0], "@")
	host, port, hasPort := strings.Cut(network, ":")
	expectedDB, expectedUser, schema := "recoveryui", "writer_recoveryui", "recoveryui"
	if engine == "postgres" {
		expectedDB, expectedUser, schema = "recovery_target", "recovery_writer", "cmp_target"
	}
	if !found || !hasPort || host != "127.0.0.1" || (engine != "mysql" && engine != "postgres") ||
		parts[1] != expectedDB || user != expectedUser ||
		os.Getenv(prefix+"RELATION") != schema+".sql_write_rows" {
		t.Fatal("refusing non-disposable SQL write test scope")
	}
	ca, err := os.ReadFile(os.Getenv(prefix + "CA"))
	if err != nil {
		t.Fatal(err)
	}
	login := source{Engine: engine, Host: host, Port: parseTestPort(t, port), Database: expectedDB, User: user,
		Password: os.Getenv(prefix + "PASSWORD"), CACertificatePEM: string(ca)}
	verifyLiveTypedSQLWrite(t, login, login, object{Schema: schema, Name: "sql_write_rows", Kind: "table"}, false)
}

func verifyLiveTypedSQLWrite(t *testing.T, target, reference source, item object, policyFixture bool) {
	t.Helper()
	table := qualified(target.Engine, item)
	sql := "UPDATE " + table + " SET label={{label}}, amount={{id}} WHERE id={{id}}"
	send := func(t *testing.T, operation, digest string, parameters map[string]queryParameter) response {
		t.Helper()
		session := target
		session.ReadOnly = operation == nativeSQLWriteReview
		wire := map[string]any{"operation": operation, "source": session, "sql": sql,
			"native_sql_write": nativeSQLWriteRequest{Environment: "staging", Digest: digest}}
		if parameters != nil {
			wire["parameters"] = parameters
		}
		input, err := json.Marshal(wire)
		if err != nil {
			t.Fatal(err)
		}
		result, raw := nativeSQLWriteWireReply(t, operation, bytes.NewReader(input))
		if bytes.Contains(raw, []byte("🐚")) {
			t.Fatal("a raw write binding was included in the receipt")
		}
		return result
	}
	db := catalogConnection(t, reference)
	keyParameter := "?"
	if target.Engine == "postgres" {
		keyParameter = "$1"
	}
	read := func(t *testing.T, id int64) (string, string) {
		t.Helper()
		var label, amount string
		if err := db.QueryRowContext(context.Background(), "SELECT label,COALESCE(amount, -1) FROM "+table+" WHERE id="+keyParameter, id).Scan(&label, &amount); err != nil {
			t.Fatal(err)
		}
		return label, amount
	}

	const value = "Nişantaşı 🐚; O'Brien {{literal}}"
	if !t.Run("target", func(t *testing.T) {
		if policyFixture {
			t.Setenv("DATAFLECT_DATABASE_POLICY", typedWriteFixturePolicy(t, target, "staging"))
		}
		assertNativeSQLWriteDiscovery(t, send(t, nativeSQLWriteReview, "", nil), "label", "id")
		values := map[string]queryParameter{"label": {Kind: "text", Text: value}, "id": {Kind: "integer", Text: "1"}}
		reviewed := send(t, nativeSQLWriteReview, "", values)
		if reviewed.NativeSQLWrite == nil || reviewed.NativeSQLWrite.MatchedRows == nil ||
			*reviewed.NativeSQLWrite.MatchedRows != 1 || len(reviewed.RequiredParameters) != 0 {
			t.Fatalf("could not review exact typed UPDATE: %v", reviewed.NativeSQLWriteIssue)
		}
		digest := reviewed.NativeSQLWrite.Digest
		assertNativeSQLWriteParameterIssue(t, send(t, nativeSQLWriteApply, digest, nil), "invalid_parameters")
		changed := map[string]queryParameter{"label": {Kind: "text", Text: "substitute"}, "id": values["id"]}
		assertNativeSQLWriteParameterIssue(t, send(t, nativeSQLWriteApply, digest, changed), "conflict")
		changed = map[string]queryParameter{"label": values["label"], "id": {Kind: "real", Text: "+01."}}
		assertNativeSQLWriteParameterIssue(t, send(t, nativeSQLWriteApply, digest, changed), "conflict")
		changed["id"] = queryParameter{Kind: "text", Text: "1"}
		assertNativeSQLWriteParameterIssue(t, send(t, nativeSQLWriteReview, "", changed), "invalid_parameters")
		if policyFixture {
			allowed := os.Getenv("DATAFLECT_DATABASE_POLICY")
			t.Setenv("DATAFLECT_DATABASE_POLICY", typedWriteFixturePolicy(t, target, "production"))
			if denied := send(t, nativeSQLWriteApply, digest, values); !denied.PolicyDenied || denied.NativeSQLWrite != nil {
				t.Fatal("reclassification did not stop the pending reviewed write")
			}
			t.Setenv("DATAFLECT_DATABASE_POLICY", allowed)
		}
		if label, amount := read(t, 1); label != "first" || amount != "-1" {
			t.Fatal("discovery, review or rejected apply modified the target")
		}
		applied := send(t, nativeSQLWriteApply, digest, values)
		if applied.NativeSQLWrite == nil || applied.NativeSQLWrite.Rows == nil || *applied.NativeSQLWrite.Rows != 1 {
			t.Fatalf("typed UPDATE did not commit: %v", applied.NativeSQLWriteIssue)
		}
	}) {
		return
	}
	t.Run("reference", func(t *testing.T) {
		if label, amount := read(t, 1); label != value || amount != "1" {
			t.Fatal("typed write did not round-trip exact text and integer")
		}
		if policyFixture {
			if label, amount := read(t, 2); label != "unchanged" || amount != "42" {
				t.Fatal("the independent reader observed a changed adjacent row")
			}
		}
	})
}

func typedWriteFixturePolicy(t *testing.T, target source, environment string) string {
	t.Helper()
	data, err := json.Marshal(map[string]any{"version": 2, "allowed_write_environments": []string{"staging"},
		"endpoints": []map[string]any{{"engine": target.Engine, "host": target.Host, "port": target.Port, "database": target.Database, "environment": environment}}})
	if err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(t.TempDir(), "policy.json")
	if err := os.WriteFile(path, data, 0o600); err != nil {
		t.Fatal(err)
	}
	return path
}
