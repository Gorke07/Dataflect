package main

import (
	"context"
	"crypto/tls"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"net"
	"sync/atomic"
	"testing"
	"time"

	mssql "github.com/microsoft/go-mssqldb"
)

func TestSQLServerNativeReadBoundary(t *testing.T) {
	config := source{Engine: "sqlserver", Host: "localhost", Port: 1433, Database: "fixture", User: "reader", Password: "fixture-only", ReadOnly: true}
	if !validSQLServerSource(config) {
		t.Fatal("direct read-only SQL login was rejected")
	}
	transport, err := tlsSettings(config)
	if err != nil || transport.ServerName != config.Host || transport.InsecureSkipVerify || transport.MinVersion != tls.VersionTLS12 || transport.RootCAs != nil {
		t.Fatal("SQL Server request did not use verified system trust and the exact configured hostname")
	}
	for _, invalid := range []func(*request){
		func(req *request) { req.nativeInvocation = false },
		func(req *request) { req.Source.ReadOnly = false },
		func(req *request) { req.Source.LocalPlaintext = true },
		func(req *request) { req.Source.SSHBastion = "fixture" },
		func(req *request) { req.Source.ClientCertificatePEM = "fixture" },
		func(req *request) { req.Source.User = "domain\\reader" },
		func(req *request) { req.Source.User = "" },
		func(req *request) { req.Source.Host = "localhost/instance" },
		func(req *request) { req.SQL = "SELECT 1" },
		func(req *request) { req.Parameters = map[string]queryParameter{"value": {Kind: "integer", Text: "1"}} },
	} {
		req := request{nativeInvocation: true, Operation: "verify-profile", Source: config}
		invalid(&req)
		if _, err := execute(context.Background(), req); !errors.Is(err, errSQLServerRequest) {
			t.Fatal("unsupported SQL Server connection or unexpected SQL bypassed ingress validation")
		}
	}
	for _, operation := range []string{nativeQueryScriptOperation, nativeSQLWriteReview, nativeSQLWriteApply, nativeDataTransferOperation, "native-schema-snapshot", "session-activity"} {
		req := request{nativeInvocation: true, Operation: operation, Source: config}
		if _, err := execute(context.Background(), req); !errors.Is(err, errSQLServerRequest) {
			t.Fatalf("unexpected SQL Server operation %s bypassed the allowlist", operation)
		}
	}
	for _, change := range []func(*request){
		func(req *request) { req.nativeInvocation = false },
		func(req *request) { req.Source.ReadOnly = false },
		func(req *request) { req.SQLCursor = new(int) },
		func(req *request) { req.QueryRowLimit = new(int) },
		func(req *request) { req.Browse = &remoteBrowse{} },
		func(req *request) { req.Object = object{Schema: "app", Name: "items", Kind: "table"} },
	} {
		req := request{nativeInvocation: true, Operation: "query", Source: config, SQL: "SELECT id FROM app.items"}
		change(&req)
		if _, err := execute(context.Background(), req); !errors.Is(err, errSQLServerRequest) {
			t.Fatal("unsupported SQL Server preview request bypassed the ingress guard")
		}
	}
	req := request{nativeInvocation: true, Operation: "query", Source: config, SQL: "SELECT GETDATE()"}
	if _, err := execute(context.Background(), req); !errors.Is(err, errSQLServerUnsupportedSelect) || nativeReadIssueCode(context.Background(), err) != "syntax_error" {
		t.Fatal("unsupported SQL Server grammar must stop before the connection")
	}
	if !sqlServerReadOperation("relation-structure") {
		t.Fatal("SQL Server should accept the fixed relation structure operation")
	}
	for _, change := range []func(*request){
		func(req *request) { req.Object = object{} },
		func(req *request) { req.Object.Kind = "foreign table" },
		func(req *request) { req.Browse = &remoteBrowse{Page: 1} },
		func(req *request) { req.SelectColumns = []string{"value"} },
		func(req *request) { req.SQL = "SELECT 1" },
	} {
		req := request{nativeInvocation: true, Operation: "relation-structure", Source: config, Object: object{Schema: "app", Name: "items", Kind: "table"}}
		change(&req)
		if _, err := execute(context.Background(), req); !errors.Is(err, errSQLServerRequest) {
			t.Fatal("unexpected SQL Server relation structure input bypassed the ingress guard")
		}
	}
	for _, route := range []struct{ network, address string }{{"udp", "localhost:1433"}, {"tcp", "localhost:1434"}, {"tcp", "other.example:1433"}} {
		dialer := sqlServerEndpointDialer{request: context.Background(), address: "localhost:1433"}
		if conn, err := dialer.DialContext(context.Background(), route.network, route.address); conn != nil || !errors.Is(err, errSQLServerRoute) {
			t.Fatal("SQL Server route escaped the configured endpoint")
		}
	}
}

func TestSQLServerRefusesLoginAfterTLSPreloginDowngrade(t *testing.T) {
	listener, err := net.ListenTCP("tcp", &net.TCPAddr{IP: net.ParseIP("127.0.0.1")})
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()
	if err := listener.SetDeadline(time.Now().Add(2 * time.Second)); err != nil {
		t.Fatal(err)
	}
	observed := make(chan error, 1)
	go func() {
		conn, err := listener.AcceptTCP()
		if err != nil {
			observed <- err
			return
		}
		defer conn.Close()
		observed <- observeSQLServerPreloginDowngrade(conn)
	}()
	ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
	defer cancel()
	config := source{Engine: "sqlserver", Host: "127.0.0.1", Port: uint16(listener.Addr().(*net.TCPAddr).Port), Database: "fixture", User: "reader", Password: "fixture-only", ReadOnly: true}
	req := request{nativeInvocation: true, Operation: "verify-profile", Source: config}
	if _, err := execute(ctx, req); err == nil || nativeReadIssueCode(ctx, err) != "tls_failed" {
		t.Fatalf("expected TLS refusal before login, got %v", err)
	}
	if err := <-observed; err != nil {
		t.Fatal(err)
	}
}

func observeSQLServerPreloginDowngrade(conn net.Conn) error {
	if err := conn.SetDeadline(time.Now().Add(2 * time.Second)); err != nil {
		return err
	}
	var header [8]byte
	if _, err := io.ReadFull(conn, header[:]); err != nil {
		return err
	}
	length := int(binary.BigEndian.Uint16(header[2:4]))
	if header[0] != 0x12 || length <= len(header) || length > 4096 {
		return errors.New("expected bounded TDS PRELOGIN")
	}
	if _, err := io.CopyN(io.Discard, conn, int64(length-len(header))); err != nil {
		return err
	}
	// TDS PRELOGIN response with an ENCRYPTION option whose value is ENCRYPT_NOT_SUP.
	if _, err := conn.Write([]byte{0x04, 0x01, 0, 15, 0, 0, 1, 0, 0x01, 0, 6, 0, 1, 0xff, 0x02}); err != nil {
		return err
	}
	if count, err := conn.Read(header[:]); count != 0 || !errors.Is(err, io.EOF) {
		return fmt.Errorf("expected immediate disconnect with zero subsequent login bytes, got count %d, error %v", count, err)
	}
	return nil
}

func TestSQLServerNativeErrorClassification(t *testing.T) {
	for number, expected := range map[int32]string{18456: "authentication_failed", 229: "permission_denied", 4060: "connection_failed", 1222: "timeout"} {
		err := fmt.Errorf("login: %w", mssql.Error{Number: number, Message: "fixture server detail"})
		if code := nativeReadIssueCode(context.Background(), err); code != expected {
			t.Fatalf("SQL Server error %d: expected %s, got %s", number, expected, code)
		}
	}
}

func TestSQLServerCancellationClosesStalledPrelogin(t *testing.T) {
	listener, err := net.ListenTCP("tcp", &net.TCPAddr{IP: net.ParseIP("127.0.0.1")})
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()
	if err := listener.SetDeadline(time.Now().Add(2 * time.Second)); err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 4*time.Second)
	defer cancel()
	config := source{Engine: "sqlserver", Host: "127.0.0.1", Port: uint16(listener.Addr().(*net.TCPAddr).Port), Database: "fixture", User: "reader", Password: "fixture-only", ReadOnly: true}
	finished := make(chan error, 1)
	go func() {
		_, err := execute(ctx, request{nativeInvocation: true, Operation: "verify-profile", Source: config})
		finished <- err
	}()
	conn, err := listener.AcceptTCP()
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	if err := conn.SetDeadline(time.Now().Add(2 * time.Second)); err != nil {
		t.Fatal(err)
	}
	var header [8]byte
	if _, err := io.ReadFull(conn, header[:]); err != nil {
		t.Fatal(err)
	}
	if header[0] != 0x12 {
		t.Fatal("expected the driver to be negotiating prelogin")
	}
	cancel()
	select {
	case err := <-finished:
		if err == nil || nativeReadIssueCode(ctx, err) != "cancelled" {
			t.Fatalf("expected prelogin to stop as cancelled, got %v", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("the request did not stop while the server stalled during prelogin")
	}
}

func TestSQLServerVerifiedReadCancellationBoundsTransportGrace(t *testing.T) {
	listener, err := net.ListenTCP("tcp", &net.TCPAddr{IP: net.ParseIP("127.0.0.1")})
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	var verified atomic.Bool
	dialer := sqlServerEndpointDialer{request: ctx, address: listener.Addr().String(), verified: &verified}
	conn, err := dialer.DialContext(ctx, "tcp", listener.Addr().String())
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	peer, err := listener.AcceptTCP()
	if err != nil {
		t.Fatal(err)
	}
	defer peer.Close()
	if err := peer.SetReadDeadline(time.Now().Add(2 * time.Second)); err != nil {
		t.Fatal(err)
	}
	verified.Store(true)
	started := time.Now()
	cancel()
	var one [1]byte
	if n, err := peer.Read(one[:]); n != 0 || !errors.Is(err, io.EOF) {
		t.Fatalf("expected forced disconnect after verified-read grace: %d bytes, %v", n, err)
	}
	if elapsed := time.Since(started); elapsed < sqlServerAttentionGrace {
		t.Fatalf("transport closed before the verified-read ATTENTION grace: %v", elapsed)
	}
}
