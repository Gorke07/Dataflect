package main

import (
	"bytes"
	"context"
	"crypto/tls"
	"crypto/x509"
	"database/sql"
	"encoding/json"
	"encoding/pem"
	"errors"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"testing"
	"unicode/utf8"

	"github.com/jackc/pgx/v5/pgconn"
)

func TestSQLiteConnectionDiagnosticsUsesReadOnlyLocalProbe(t *testing.T) {
	dir := t.TempDir()
	t.Chdir(dir)
	if err := os.Mkdir("fixture", 0700); err != nil {
		t.Fatal(err)
	}
	path := filepath.Join(dir, "fixture", "diagnostics.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec("PRAGMA page_size=8192; PRAGMA journal_mode=WAL; CREATE TABLE safe (id INTEGER PRIMARY KEY); INSERT INTO safe VALUES (42)"); err != nil {
		t.Fatal(err)
	}
	req := request{Operation: "connection-diagnostics", Source: source{Engine: "sqlite", Path: path}}
	values := diagnosticValues(t, assertExecute(t, req).Grid)
	for key, expected := range map[string]string{
		"Engine": "SQLite", "Endpoint": "fixture/diagnostics.db", "Database": "diagnostics.db", "Journal mode": "WAL",
		"Page size": "8192 bytes", "Transport": "Local SQLite file", "Read-only transaction": "Verified (read-only connection)",
	} {
		if values[key] != expected {
			t.Errorf("%s = %q, want %q", key, values[key], expected)
		}
	}
	if values["TLS version"] != "" || values["TLS cipher"] != "" || values["User"] != "" || values["Server version"] == "" {
		t.Fatalf("unexpected SQLite probe: %v", values)
	}
	var count, only int
	if err := db.QueryRow("SELECT COUNT(*) FROM safe").Scan(&count); err != nil || count != 1 {
		t.Fatalf("SQLite probe altered data: rows=%d, err=%v", count, err)
	}
	if err := db.QueryRow("PRAGMA query_only").Scan(&only); err != nil || only != 0 {
		t.Fatalf("query_only leaked to another connection: %d, %v", only, err)
	}
}

func TestLiveConnectionDiagnosticsPreservesTLSVerification(t *testing.T) {
	for _, fixture := range []struct{ engine, port string }{
		{"postgres", "DATAFLECT_DB_TEST_POSTGRES_PORT"},
		{"mysql", "DATAFLECT_DB_TEST_MYSQL_PORT"},
	} {
		t.Run(fixture.engine, func(t *testing.T) {
			config := tlsFixture(t, fixture.engine, fixture.port)
			req := request{Operation: "connection-diagnostics", Source: config}
			result := assertExecute(t, req)
			values := diagnosticValues(t, result.Grid)
			if values["Transport"] != "TLS (verified)" ||
				(values["TLS version"] != "TLS 1.2" && values["TLS version"] != "TLS 1.3") ||
				!strings.HasPrefix(values["TLS cipher"], "TLS_") ||
				values["Database"] != config.Database || !strings.HasPrefix(values["User"], config.User) ||
				values["Server version"] == "" {
				t.Fatalf("unexpected verified connection: %v", values)
			}
			if values["Read-only transaction"] != "Verified" &&
				!(fixture.engine == "mysql" && values["Read-only transaction"] == "Accepted by server") {
				t.Fatalf("unexpected read-only probe: %v", values)
			}
			wire, err := json.Marshal(result)
			if err != nil || strings.Contains(string(wire), "CERTIFICATE") ||
				(config.Password != "" && strings.Contains(string(wire), config.Password)) {
				t.Fatal("diagnostic result leaked credentials or a CA")
			}
			req.Source.CACertificatePEM = ""
			rejected, err := execute(context.Background(), req)
			var verification *tls.CertificateVerificationError
			if rejected.Grid != nil || !errors.As(err, &verification) {
				t.Fatalf("diagnostics bypassed trust or returned partial output: grid=%v err=%v", rejected.Grid, err)
			}
			req.Source.CACertificatePEM, req.Source.Host = config.CACertificatePEM, "localhost"
			rejected, err = execute(context.Background(), req)
			var wrongName x509.HostnameError
			if rejected.Grid != nil || !errors.As(err, &wrongName) {
				t.Fatalf("diagnostics bypassed hostname checking: grid=%v err=%v", rejected.Grid, err)
			}
		})
	}
}

func TestProfileVerificationRejectsLocalFiles(t *testing.T) {
	reply, err := execute(context.Background(), request{Operation: "verify-profile", Source: source{Engine: "sqlite"}})
	if err == nil || reply.ProfileVerified {
		t.Fatalf("server profile verification accepted SQLite: reply=%+v err=%v", reply, err)
	}
}

func TestSQLiteFileURIKeepsEscapedWorkspaceFilename(t *testing.T) {
	workspace := t.TempDir()
	t.Chdir(workspace)
	path := filepath.Join(workspace, "sample #50%.db")
	db, err := sql.Open("sqlite3", path)
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()
	if _, err := db.Exec("CREATE TABLE sample (label TEXT); INSERT INTO sample VALUES ('exact file')"); err != nil {
		t.Fatal(err)
	}
	reply := assertExecute(t, request{Operation: "query", Source: source{Engine: "sqlite", Path: path}, SQL: "SELECT label FROM sample"})
	if reply.Grid == nil || len(reply.Grid.Rows) != 1 || reply.Grid.Rows[0][0].Text != "exact file" {
		t.Fatalf("did not read the selected SQLite file: %v", reply.Grid)
	}
}

func TestLiveProfileVerificationRejectsInvalidTLSIdentityAndLogin(t *testing.T) {
	for _, fixture := range []struct{ engine, port string }{
		{"postgres", "DATAFLECT_DB_TEST_POSTGRES_PORT"},
		{"mysql", "DATAFLECT_DB_TEST_MYSQL_PORT"},
	} {
		t.Run(fixture.engine, func(t *testing.T) {
			config := tlsFixture(t, fixture.engine, fixture.port)
			req := request{Operation: "verify-profile", Source: config}
			if reply := assertExecute(t, req); !reply.ProfileVerified || reply.Grid != nil {
				t.Fatal("valid connection did not receive an explicit verification-only response")
			}
			t.Run("different valid CA with the same common name", func(t *testing.T) {
				root, _ := pem.Decode([]byte(config.CACertificatePEM))
				if root == nil {
					t.Fatal("fixture CA is not PEM")
				}
				trusted, err := x509.ParseCertificate(root.Bytes)
				if err != nil {
					t.Fatal("could not parse the fixture CA")
				}
				replacement := makeTLSFixtureCertificate(t, trusted.Subject.CommonName, nil, true, nil)
				replaced := config
				replaced.CACertificatePEM = replacement.certificate
				reply, err := execute(context.Background(), request{Operation: "connection-diagnostics", Source: replaced})
				var unknown x509.UnknownAuthorityError
				if reply.Grid != nil || !errors.As(err, &unknown) {
					t.Fatal("diagnostics did not reject the explicitly supplied wrong trust root")
				}
				expectNativeProfileIssue(t, replaced, "tls_failed")
				if reply := assertExecute(t, req); !reply.ProfileVerified || reply.Grid != nil {
					t.Fatal("the wrong trust root affected the original connection")
				}
			})
			if fixture.engine == "postgres" {
				t.Run("server authorization requires a trusted client certificate", func(t *testing.T) {
					client := os.Getenv("DATAFLECT_DB_TEST_MTLS_DIR")
					if client == "" {
						t.Skip("requires the live PostgreSQL client-certificate fixture")
					}
					read := func(name string) string {
						t.Helper()
						data, err := os.ReadFile(filepath.Join(client, name))
						if err != nil {
							t.Fatal(err)
						}
						return string(data)
					}
					authorized := config
					authorized.User = mutualTLSFixtureUser
					authorized.Password = os.Getenv("DATAFLECT_DB_TEST_MTLS_PASSWORD")
					authorized.ClientCertificatePEM = read("client.pem")
					authorized.ClientPrivateKeyPEM = read("client.key")
					if reply := assertExecute(t, request{Operation: "verify-profile", Source: authorized}); !reply.ProfileVerified {
						t.Fatal("valid client enrollment did not verify")
					}
					authorized.ClientCertificatePEM, authorized.ClientPrivateKeyPEM = "", ""
					reply, err := execute(context.Background(), request{Operation: "verify-profile", Source: authorized})
					var rejected *pgconn.PgError
					if reply.ProfileVerified || reply.Grid != nil || !errors.As(err, &rejected) || rejected.Code != "28000" {
						t.Fatal("expected PostgreSQL to refuse the connection despite the correct password")
					}
					expectNativeProfileIssue(t, authorized, "permission_denied")
				})
			}
			if config.Password != "" {
				t.Run("wrong password", func(t *testing.T) {
					req := req
					req.Source.Password = config.Password + "-incorrect"
					reply, err := execute(context.Background(), req)
					if err == nil || reply.ProfileVerified {
						t.Fatal("profile verification accepted an incorrect password")
					}
				})
				if fixture.engine == "postgres" {
					t.Run("empty password ignores inherited credentials", func(t *testing.T) {
						t.Setenv("PGPASSWORD", config.Password)
						req := req
						req.Source.Password = ""
						reply, err := execute(context.Background(), req)
						if err == nil || reply.ProfileVerified {
							t.Fatal("profile verification used inherited credentials")
						}
					})
				}
			}
			for _, test := range []struct {
				name   string
				adjust func(*source)
			}{
				{"untrusted CA", func(s *source) { s.CACertificatePEM = "" }},
				{"wrong hostname", func(s *source) { s.Host = "localhost" }},
				{"unknown account", func(s *source) { s.User = "dataflect_missing_probe_role" }},
				{"unknown database", func(s *source) { s.Database = "dataflect_missing_probe_database" }},
			} {
				t.Run(test.name, func(t *testing.T) {
					req := req
					test.adjust(&req.Source)
					reply, err := execute(context.Background(), req)
					if err == nil || reply.ProfileVerified || reply.Grid != nil {
						t.Fatalf("invalid connection received verification: reply=%+v err=%v", reply, err)
					}
				})
			}
		})
	}
}

func expectNativeProfileIssue(t *testing.T, login source, code string) {
	t.Helper()
	login.ReadOnly = true
	encoded, err := json.Marshal(request{Operation: "verify-profile", Source: login})
	if err != nil {
		t.Fatal("could not encode the disposable native profile request")
	}
	var output bytes.Buffer
	status := runDriver([]string{nativeProtocolFlag, "verify-profile"}, bytes.NewReader(encoded), &output)
	want := nativeProtocolBanner + `{"native_read_issue":{"code":"` + code + `"}}` + "\n"
	if status != 0 || output.String() != want {
		t.Fatalf("native profile verification did not return only %q", code)
	}
}

func TestConnectionDiagnosticDisplayIsSafeAndBounded(t *testing.T) {
	report := &grid{Columns: []string{"Check", "Result"}}
	addDiagnostic(report, "User", "foo\x07\u202e\nbar")
	addDiagnostic(report, "Database", strings.Repeat("🪐", 200))
	if got := report.Rows[0][1]; got.Kind != "text" || got.Text != "foo   bar" {
		t.Fatalf("display retained controls: %+v", got)
	}
	if got := report.Rows[1][1]; len(got.Text) > 192 || !utf8.ValidString(got.Text) || !strings.HasSuffix(got.Text, "…") {
		t.Fatalf("UTF-8 display exceeds bounds: %+v", got)
	}
}

func diagnosticValues(t *testing.T, report *grid) map[string]string {
	t.Helper()
	if report == nil || !slices.Equal(report.Columns, []string{"Check", "Result"}) {
		t.Fatalf("unexpected diagnostics grid: %+v", report)
	}
	values := make(map[string]string)
	for _, row := range report.Rows {
		if len(row) != 2 || row[0].Kind != "text" || row[1].Kind != "text" {
			t.Fatalf("invalid diagnostic record: %+v", row)
		}
		values[row[0].Text] = row[1].Text
	}
	latency := values["Connect and ping"]
	ms, err := strconv.Atoi(strings.TrimSuffix(latency, " ms"))
	if err != nil || ms < 0 || !strings.HasSuffix(latency, " ms") {
		t.Fatalf("invalid ping duration: %q", latency)
	}
	return values
}
