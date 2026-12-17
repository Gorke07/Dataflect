package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net"
	"strings"
	"testing"

	"github.com/go-sql-driver/mysql"
	"github.com/jackc/pgx/v5/pgconn"
)

func TestNativeReadIssueOnlyUsesRecognizedErrorTypes(t *testing.T) {
	for _, tt := range []struct {
		err  error
		code string
	}{
		{&pgconn.PgError{Code: "28P01", Message: "hidden auth detail"}, "authentication_failed"},
		{&pgconn.PgError{Code: "28000", Message: "hidden connection authorization detail"}, "permission_denied"},
		{&pgconn.PgError{Code: "42501", Message: "hidden privilege detail"}, "permission_denied"},
		{&pgconn.PgError{Code: "42601", Message: "hidden SQL detail"}, "syntax_error"},
		{&mysql.MySQLError{Number: 1045, Message: "hidden auth detail"}, "authentication_failed"},
		{&mysql.MySQLError{Number: 1044, Message: "hidden privilege detail"}, "permission_denied"},
		{&mysql.MySQLError{Number: 1698, Message: "hidden auth detail"}, "authentication_failed"},
		{&mysql.MySQLError{Number: 1142, Message: "hidden privilege detail"}, "permission_denied"},
		{&mysql.MySQLError{Number: 1064, Message: "hidden SQL detail"}, "syntax_error"},
		{&mysql.MySQLError{Number: 1969}, "timeout"},
		{mysql.ErrNoTLS, "tls_failed"},
		{&sshIssue{Code: "tls_required"}, "tls_failed"},
		{&sshIssue{Code: "connection_failed"}, "connection_failed"},
		{&net.OpError{Op: "dial", Err: errors.New("address details")}, "connection_failed"},
		{errors.New("42601 password authentication failed network timeout"), "failed"},
		{context.Canceled, "cancelled"},
		{context.DeadlineExceeded, "timeout"},
	} {
		if code := nativeReadIssueCode(context.Background(), fmt.Errorf("private prefix: %w", tt.err)); code != tt.code {
			t.Errorf("%T classified as %q, expected %q", tt.err, code, tt.code)
		}
	}
}

func TestLivePostgresRecoveryNativeReadErrors(t *testing.T) {
	assertLiveNativeReadErrors(t, recoveryFixtureSource(t, "SOURCE", true),
		object{Schema: "recovery_lab", Name: "accounts", Kind: "table"}, "SELECT * FROM pg_catalog.pg_authid")
}

func TestLiveMySQLRecoveryNativeReadErrors(t *testing.T) {
	login := mysqlRecoveryFixture(t, "SOURCE")
	assertLiveNativeReadErrors(t, login,
		object{Schema: login.Database, Name: "accounts", Kind: "table"}, "SELECT * FROM mysql.user")
}

func assertLiveNativeReadErrors(t *testing.T, login source, relation object, deniedSQL string) {
	t.Helper()
	type cliRequest struct {
		Operation string      `json:"operation"`
		Source    source      `json:"source"`
		SQL       string      `json:"sql,omitempty"`
		Script    []querySpan `json:"sql_script,omitempty"`
		Object    *object     `json:"object,omitempty"`
	}
	call := func(input cliRequest, native bool) string {
		t.Helper()
		body, err := json.Marshal(input)
		if err != nil {
			t.Fatal("could not encode native read fixture")
		}
		args := []string{input.Operation}
		if native {
			args = append([]string{nativeProtocolFlag}, args...)
		}
		var output bytes.Buffer
		if runDriver(args, bytes.NewReader(body), &output) != 0 {
			t.Fatal("could not run native read fixture")
		}
		return strings.TrimSpace(strings.TrimPrefix(output.String(), nativeProtocolBanner))
	}
	checkNormal := func(operation string, source source, statement, code string, obj *object) {
		t.Helper()
		got := call(cliRequest{Operation: operation, Source: source, SQL: statement, Object: obj}, true)
		want := `{"native_read_issue":{"code":"` + code + `"}}`
		if got != want {
			t.Errorf("%s did not report only %s", operation, code)
		}
	}
	checkScript := func(source source, statement, code string, ordinal int) {
		t.Helper()
		const first = "SELECT 1;\n"
		got := call(cliRequest{
			Operation: nativeQueryScriptOperation, Source: source, SQL: first + statement,
			Script: []querySpan{{Start: 0, End: len(first) - 1}, {Start: len(first), End: len(first) + len(statement)}},
		}, true)
		want, _ := json.Marshal(response{QueryScriptIssue: &nativeQueryScriptIssue{Code: code, Statement: ordinal}})
		if got != string(want) {
			t.Errorf("script did not report only %s with ordinal %d", code, ordinal)
		}
	}

	badPassword := login
	badPassword.Password = "fixture-incorrect-password"
	wrongTrust := login
	wrongTrust.CACertificatePEM = "" // The disposable CA is never in system roots.
	for _, operation := range []string{"verify-profile", "query", "explain", "objects", "open-object", "sql-catalog"} {
		var sql string
		var obj *object
		switch operation {
		case "query", "explain":
			sql = "SELECT 1"
		case "open-object":
			obj = &relation
		}
		checkNormal(operation, badPassword, sql, "authentication_failed", obj)
		checkNormal(operation, wrongTrust, sql, "tls_failed", obj)
		var success response
		if json.Unmarshal([]byte(call(cliRequest{Operation: operation, Source: login, SQL: sql, Object: obj}, true)), &success) != nil ||
			success.Error != "" || success.NativeReadIssue != nil {
			t.Errorf("authenticated %s did not succeed", operation)
		}
	}
	checkNormal("query", login, deniedSQL, "permission_denied", nil)
	checkNormal("explain", login, deniedSQL, "permission_denied", nil)
	checkNormal("query", login, "SELECT 1 FROM", "syntax_error", nil)
	checkScript(badPassword, "SELECT 2", "authentication_failed", 0)
	checkScript(wrongTrust, "SELECT 2", "tls_failed", 0)
	checkScript(login, deniedSQL, "permission_denied", 2)
	checkScript(login, "SELECT 1 FROM", "syntax_error", 2)

	// A closed loopback port provides a real transport failure without reaching
	// any other registered endpoint or exposing its address.
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal("could not open a temporary loopback listener")
	}
	refused := login
	refused.Port = uint16(listener.Addr().(*net.TCPAddr).Port)
	if err := listener.Close(); err != nil {
		t.Fatal("could not close the temporary loopback listener")
	}
	checkNormal("verify-profile", refused, "", "connection_failed", nil)
	checkScript(refused, "SELECT 2", "connection_failed", 0)

	var legacy response
	if err := json.Unmarshal([]byte(call(cliRequest{Operation: "query", Source: login, SQL: deniedSQL}, false)), &legacy); err != nil ||
		legacy.Error == "" || legacy.NativeReadIssue != nil {
		t.Fatal("legacy query failure must keep the legacy error envelope")
	}
}
