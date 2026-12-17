package main

import (
	"context"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/json"
	"encoding/pem"
	"math/big"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

const mutualTLSFixtureUser = "dataflect_mtls"

func TestLiveMutualTLSClientAuthentication(t *testing.T) {
	fixtureDir := os.Getenv("DATAFLECT_DB_TEST_MTLS_DIR")
	if fixtureDir == "" {
		t.Skip("requires real PostgreSQL and MySQL accounts configured to verify client certificates")
	}
	read := func(name string) string {
		t.Helper()
		data, err := os.ReadFile(filepath.Join(fixtureDir, name))
		if err != nil {
			t.Fatal(err)
		}
		return string(data)
	}
	certificate, key := read("client.pem"), read("client.key")
	wrongIssuer, wrongCertificate, wrongKey := untrustedClientFixture(t)
	for _, fixture := range []struct{ engine, port string }{
		{"postgres", "DATAFLECT_DB_TEST_POSTGRES_PORT"},
		{"mysql", "DATAFLECT_DB_TEST_MYSQL_PORT"},
	} {
		t.Run(fixture.engine, func(t *testing.T) {
			config := tlsFixture(t, fixture.engine, fixture.port)
			config.User = mutualTLSFixtureUser
			config.Password = os.Getenv("DATAFLECT_DB_TEST_MTLS_PASSWORD")
			config.ClientCertificatePEM, config.ClientPrivateKeyPEM = certificate, key
			verified := assertExecute(t, request{Source: config, Operation: "verify-profile"})
			if !verified.ProfileVerified || verified.Grid != nil {
				t.Fatalf("server rejected a verified client certificate: %+v", verified)
			}
			diagnostics := assertExecute(t, request{Source: config, Operation: "connection-diagnostics"})
			report := diagnosticValues(t, diagnostics.Grid)
			if !strings.HasPrefix(report["Transport"], "TLS") || report["TLS version"] == "" || report["TLS client certificate"] != "Presented" {
				t.Fatalf("diagnostics omitted verified transport: %v", report)
			}
			wire, err := json.Marshal(diagnostics)
			if err != nil || strings.Contains(string(wire), "BEGIN CERTIFICATE") ||
				strings.Contains(string(wire), "PRIVATE KEY") ||
				(config.Password != "" && strings.Contains(string(wire), config.Password)) {
				t.Fatal("diagnostics exposed authentication material")
			}
			status := assertExecute(t, request{Source: config, Operation: "query", SQL: "SELECT CURRENT_USER AS account, 42 AS answer"})
			if status.Grid == nil || len(status.Grid.Rows) != 1 || len(status.Grid.Rows[0]) != 2 ||
				!strings.HasPrefix(status.Grid.Rows[0][0].Text, mutualTLSFixtureUser) || status.Grid.Rows[0][1].Text != "42" {
				t.Fatalf("query did not run under the client-authenticated account: %+v", status.Grid)
			}
			for _, test := range []struct {
				name   string
				adjust func(*source)
			}{
				{"no client certificate", func(s *source) { s.ClientCertificatePEM, s.ClientPrivateKeyPEM = "", "" }},
				{"certificate without key", func(s *source) { s.ClientPrivateKeyPEM = "" }},
				{"key without certificate", func(s *source) { s.ClientCertificatePEM = "" }},
				{"wrong client private key", func(s *source) { s.ClientPrivateKeyPEM = wrongKey }},
				{"untrusted client issuer", func(s *source) { s.ClientCertificatePEM, s.ClientPrivateKeyPEM = wrongCertificate, wrongKey }},
				{"wrong server CA", func(s *source) { s.CACertificatePEM = wrongIssuer }},
				{"wrong server hostname", func(s *source) { s.Host = "localhost" }},
				{"wrong database password", func(s *source) { s.Password += "-incorrect" }},
			} {
				t.Run(test.name, func(t *testing.T) {
					candidate := config
					test.adjust(&candidate)
					reply, err := execute(context.Background(), request{Source: candidate, Operation: "verify-profile"})
					if err == nil || reply.ProfileVerified || reply.Grid != nil {
						t.Fatalf("invalid client enrollment verified: reply=%+v, err=%v", reply, err)
					}
					if message := err.Error(); strings.Contains(message, "BEGIN CERTIFICATE") || strings.Contains(message, "PRIVATE KEY") {
						t.Fatal("verification error exposed authentication material")
					}
				})
			}
		})
	}
}

func untrustedClientFixture(t *testing.T) (authority, certificate, privateKey string) {
	t.Helper()
	caKey, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	now := time.Now()
	ca := &x509.Certificate{
		SerialNumber: big.NewInt(1), Subject: pkix.Name{CommonName: "Untrusted mTLS fixture CA"},
		NotBefore: now.Add(-time.Hour), NotAfter: now.Add(time.Hour), IsCA: true, BasicConstraintsValid: true,
		KeyUsage: x509.KeyUsageCertSign | x509.KeyUsageCRLSign,
	}
	caDER, err := x509.CreateCertificate(rand.Reader, ca, ca, &caKey.PublicKey, caKey)
	if err != nil {
		t.Fatal(err)
	}
	leafKey, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	leaf := &x509.Certificate{
		SerialNumber: big.NewInt(2), Subject: pkix.Name{CommonName: mutualTLSFixtureUser},
		NotBefore: ca.NotBefore, NotAfter: ca.NotAfter, KeyUsage: x509.KeyUsageDigitalSignature,
		ExtKeyUsage: []x509.ExtKeyUsage{x509.ExtKeyUsageClientAuth},
	}
	leafDER, err := x509.CreateCertificate(rand.Reader, leaf, ca, &leafKey.PublicKey, caKey)
	if err != nil {
		t.Fatal(err)
	}
	keyDER, err := x509.MarshalPKCS8PrivateKey(leafKey)
	if err != nil {
		t.Fatal(err)
	}
	encode := func(kind string, data []byte) string {
		return string(pem.EncodeToMemory(&pem.Block{Type: kind, Bytes: data}))
	}
	return encode("CERTIFICATE", caDER), encode("CERTIFICATE", leafDER), encode("PRIVATE KEY", keyDER)
}
