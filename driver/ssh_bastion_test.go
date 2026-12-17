package main

import (
	"bytes"
	"context"
	"crypto/rand"
	"encoding/json"
	"errors"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"slices"
	"strings"
	"testing"
	"time"
)

func TestSSHBastionConfig(t *testing.T) {
	for _, alias := range []string{"prod-db_02.local", "42", strings.Repeat("a", 128)} {
		if !validSSHBastionAlias(alias) {
			t.Fatalf("valid alias rejected: %q", alias)
		}
	}
	for _, alias := range []string{"", "-o", ".name", "_name", "host:22", "user@host", "foo bar", "a/db", "a\n", "dbé", strings.Repeat("a", 129)} {
		if validSSHBastionAlias(alias) {
			t.Fatalf("invalid alias accepted: %q", alias)
		}
	}
	_, err := configuredSSHBastion(source{Engine: "postgres", SSHBastion: "db-proxy", LocalPlaintext: true}, "127.0.0.1:5432")
	var issue *sshIssue
	if !errors.As(err, &issue) || issue.Code != "tls_required" {
		t.Fatalf("plaintext transport rejected with %v", err)
	}
	config := &sshBastion{alias: "db-proxy", endpoint: "[::1]:5432", config: "/local isolated/ssh_config"}
	args := config.arguments()
	for _, option := range []string{"StrictHostKeyChecking=yes", "BatchMode=yes", "ProxyJump=none", "ProxyCommand=none",
		"ControlMaster=no", "ControlPath=none", "KnownHostsCommand=none", "VerifyHostKeyDNS=no", "UpdateHostKeys=no"} {
		if !slices.Contains(args, option) {
			t.Fatalf("mandatory option %q missing", option)
		}
	}
	if !slices.Equal(args[len(args)-6:], []string{"-F", config.config, "-W", config.endpoint, "--", config.alias}) {
		t.Fatalf("invalid argument tail: %v", args)
	}
}

func TestSSHBastionDeadlineAndClose(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("uses the test shell to hold forwarding pipes open")
	}
	script := filepath.Join(t.TempDir(), "fixture-ssh")
	if err := os.WriteFile(script, []byte("#!/bin/sh\nIFS= read -r line\n"), 0o700); err != nil {
		t.Fatal(err)
	}
	bastion := &sshBastion{executable: script, alias: "local-fixture", endpoint: "database.example:5432"}
	conn, err := bastion.dial(context.Background(), "", "")
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()
	if conn.RemoteAddr().String() != bastion.endpoint {
		t.Fatal("forwarding address lost the original database endpoint")
	}
	if err := conn.SetReadDeadline(time.Now().Add(30 * time.Millisecond)); err != nil {
		t.Fatal(err)
	}
	var response [1]byte
	_, err = conn.Read(response[:])
	var timeout net.Error
	if !errors.As(err, &timeout) || !timeout.Timeout() {
		t.Fatalf("forwarding read did not honor its deadline: %v", err)
	}
	if err := conn.Close(); err != nil {
		t.Fatal(err)
	}
	select {
	case <-conn.(*sshForwardConnection).done:
	default:
		t.Fatal("SSH process was not reaped")
	}
	ctx, cancel := context.WithCancel(context.Background())
	cancel()
	if _, err := bastion.dial(ctx, "", ""); !errors.Is(err, context.Canceled) {
		t.Fatalf("canceled forwarding started: %v", err)
	}
}

const sshFixturePrefix = "DATAFLECT_TEST_NATIVE_DB_SSH_"

func sshFixtureSource(t *testing.T) (source, string) {
	t.Helper()
	hostAlias := os.Getenv(sshFixturePrefix + "ALIAS")
	if hostAlias == "" {
		t.Skip("requires a disposable SSH server and test TLS endpoint")
	}
	// The isolated app/driver fixture exports an address and database
	// alongside its own strict known-hosts configuration.
	address := strings.Fields(os.Getenv(sshFixturePrefix + "ADDRESS"))
	if len(address) != 2 {
		t.Fatal("fixture address is invalid")
	}
	user, network, separated := strings.Cut(address[0], "@")
	host, port, err := net.SplitHostPort(network)
	if !separated || err != nil {
		t.Fatal("fixture network address is invalid")
	}
	pem, err := os.ReadFile(os.Getenv(sshFixturePrefix + "CA"))
	if err != nil {
		t.Fatal("fixture CA is unavailable")
	}
	config := source{Engine: os.Getenv(sshFixturePrefix + "ENGINE"), Host: host, Port: parseTestPort(t, port),
		User: user, Database: address[1], Password: os.Getenv(sshFixturePrefix + "PASSWORD"), CACertificatePEM: string(pem), ReadOnly: true}
	return config, hostAlias
}

func TestLiveSSHBastion(t *testing.T) {
	config, hostAlias := sshFixtureSource(t)
	ctx, cancel := context.WithTimeout(context.Background(), 25*time.Second)
	defer cancel()
	verify := func(c source) error {
		response, err := execute(ctx, request{Operation: "verify-profile", Source: c})
		if err == nil && !response.ProfileVerified {
			t.Fatal("verification returned no successful receipt")
		}
		return err
	}
	if err := verify(config); err != nil {
		t.Fatal("fixture direct TLS control failed")
	}
	config.SSHBastion = hostAlias
	if err := verify(config); err != nil {
		t.Fatalf("verified SSH+TLS fixture failed: %v", err)
	}
	diag, err := connectionDiagnostics(ctx, config)
	if err != nil {
		t.Fatal(err)
	}
	if i := slices.IndexFunc(diag.Rows, func(row []value) bool {
		return len(row) == 2 && row[0].Text == "SSH bastion" && row[1].Text == "Verified"
	}); i < 0 {
		t.Fatal("SSH diagnostic evidence missing")
	}
	for _, scenario := range []string{"UNKNOWN", "CHANGED"} {
		test := config
		test.SSHBastion = os.Getenv(sshFixturePrefix + scenario)
		if test.SSHBastion == "" {
			t.Fatal("fixture alias missing")
		}
		var issue *sshIssue
		if err := verify(test); !errors.As(err, &issue) || issue.Code != "connection_failed" {
			t.Fatalf("%s host key did not produce a forwarding rejection: %v", scenario, err)
		}
	}
	config.Host = "localhost"
	if err := verify(config); err == nil {
		t.Fatal("SSH rewrote the TLS verification identity")
	}
}

func TestLiveSSHBastionInFlightCutoff(t *testing.T) {
	control := os.Getenv(sshFixturePrefix + "CONTROL")
	if control == "" {
		t.Skip("requires a disposable SSH fixture with a forwarding cutoff control")
	}
	direct, alias := sshFixtureSource(t)
	if !filepath.IsAbs(control) || direct.Engine != "postgres" || direct.Host != "127.0.0.1" {
		t.Fatal("cutoff requires the disposable loopback PostgreSQL TLS fixture")
	}
	observer := catalogConnection(t, direct)
	config := direct
	config.SSHBastion = alias
	type queryResult struct {
		exit  int
		reply response
		err   error
	}
	query := func(statement string) queryResult {
		data, err := json.Marshal(struct {
			Operation string `json:"operation"`
			Source    source `json:"source"`
			SQL       string `json:"sql"`
		}{"query", config, statement})
		if err != nil {
			return queryResult{err: err}
		}
		var output bytes.Buffer
		exit := runDriver([]string{nativeProtocolFlag, "query"}, bytes.NewReader(data), &output)
		payload, ok := bytes.CutPrefix(output.Bytes(), []byte(nativeProtocolBanner))
		if !ok {
			return queryResult{exit: exit, err: errors.New("missing native protocol banner")}
		}
		var reply response
		err = json.Unmarshal(payload, &reply)
		return queryResult{exit: exit, reply: reply, err: err}
	}

	marker := "dataflect_ssh_in_flight_cutoff_" + rand.Text()
	blocked := make(chan queryResult, 1)
	go func() { blocked <- query("SELECT '" + marker + "' AS marker, pg_sleep(20)") }()
	ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
	defer cancel()
	ticker := time.NewTicker(30 * time.Millisecond)
	defer ticker.Stop()
	for {
		var active bool
		err := observer.QueryRowContext(ctx, `SELECT EXISTS(
			SELECT FROM pg_catalog.pg_stat_activity
			WHERE pid != pg_backend_pid() AND application_name = $1
			  AND state = 'active' AND wait_event = 'PgSleep' AND query LIKE '%' || $2 || '%')`,
			connectionApplicationName, marker).Scan(&active)
		if err != nil {
			t.Fatalf("could not observe the fixture query at PostgreSQL: %v", err)
		}
		if active {
			break
		}
		select {
		case <-blocked:
			t.Fatal("the SSH query ended before its server-side sleep was observed")
		case <-ctx.Done():
			t.Fatal("the SSH query never became active at PostgreSQL")
		case <-ticker.C:
		}
	}

	cutContext, stopCut := context.WithTimeout(context.Background(), 3*time.Second)
	defer stopCut()
	cutAt := time.Now()
	if err := exec.CommandContext(cutContext, control, "cut").Run(); err != nil {
		t.Fatalf("the disposable SSH relay did not cut its active tunnel: %v", err)
	}
	select {
	case result := <-blocked:
		if result.exit != 0 || result.err != nil || result.reply.Grid != nil || result.reply.Error != "" ||
			result.reply.NativeReadIssue == nil || result.reply.NativeReadIssue.Code != "connection_failed" {
			t.Fatalf("an established tunnel loss must return a sanitized connection failure without a grid, exit=%d issue=%+v decode=%v",
				result.exit, result.reply.NativeReadIssue, result.err)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("the failed tunnel did not release the query promptly")
	}
	t.Logf("active PostgreSQL query returned a connection failure %s after SSH cutoff", time.Since(cutAt).Round(time.Millisecond))

	fresh := query("SELECT 271 AS reconnected")
	if result := fresh.reply.Grid; fresh.exit != 0 || fresh.err != nil || fresh.reply.NativeReadIssue != nil ||
		result == nil || !slices.Equal(result.Columns, []string{"reconnected"}) || len(result.Rows) != 1 ||
		len(result.Rows[0]) != 1 || result.Rows[0][0].Text != "271" {
		t.Fatalf("a fresh query through the same strict SSH alias did not reconnect, exit=%d issue=%+v decode=%v",
			fresh.exit, fresh.reply.NativeReadIssue, fresh.err)
	}
}
