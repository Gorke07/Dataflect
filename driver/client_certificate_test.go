package main

import (
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/pem"
	"fmt"
	"math/big"
	"net"
	"strings"
	"testing"
	"time"
)

func TestTLSClientCertificateValidation(t *testing.T) {
	root := makeTLSFixtureCertificate(t, "Test CA", nil, true, nil)
	client := makeTLSFixtureCertificate(t, "Database client", root, false, []x509.ExtKeyUsage{x509.ExtKeyUsageClientAuth})
	other := makeTLSFixtureCertificate(t, "Another client", root, false, []x509.ExtKeyUsage{x509.ExtKeyUsageClientAuth})
	server := makeTLSFixtureCertificate(t, "Database server", root, false, []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth})
	validChain := client.certificate + root.certificate

	certificate, err := tlsClientCertificate(validChain, client.key)
	if err != nil || certificate.Leaf == nil || len(certificate.Certificate) != 2 || certificate.Leaf.Subject.CommonName != "Database client" {
		t.Fatalf("unexpected valid chain result: %v", err)
	}
	crlfChain := strings.ReplaceAll(validChain, "\n", "\r\n")
	if _, err := tlsClientCertificate(crlfChain, strings.ReplaceAll(client.key, "\n", "\r\n")); err != nil {
		t.Fatalf("CRLF PEM not accepted: %v", err)
	}
	for _, tc := range []struct {
		name, cert, key, want string
	}{
		{"missing_leaf", "", client.key, "together"},
		{"missing_key", validChain, "", "together"},
		{"chain_limit", strings.Repeat("X", 32*1024+1), client.key, "32 KiB"},
		{"key_limit", validChain, strings.Repeat("X", 16*1024+1), "16 KiB"},
		{"missing_cert_block", "   ", client.key, "containing a TLS client certificate"},
		{"bad_cert_block", "-----BEGIN CERTIFICATE-----\nNOPE secret\n-----END CERTIFICATE-----\n" + validChain, "secret", "only TLS client certificates"},
		{"invalid_der", pemBody("CERTIFICATE", []byte("secret")), client.key, "invalid certificate"},
		{"trailing_data", validChain + "secret", client.key, "only TLS client certificates"},
		{"reversed_chain", root.certificate + client.certificate, client.key, "Order"},
		{"extra_leaf", validChain + other.certificate, client.key, "Order"},
		{"server_use_only", server.certificate, server.key, "cannot authenticate"},
		{"invalid_key", validChain, "secret", "unencrypted PEM"},
		{"double_key", validChain, client.key + other.key, "unencrypted PEM"},
		{"encrypted_key", validChain, pemBody("ENCRYPTED PRIVATE KEY", []byte("secret")), "unencrypted PEM"},
		{"mismatched_key", validChain, other.key, "does not match"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			certificate, err := tlsClientCertificate(tc.cert, tc.key)
			if err == nil || !strings.Contains(err.Error(), tc.want) || certificate != nil {
				t.Fatalf("cert = %t, error = %v, want %q", certificate != nil, err, tc.want)
			}
			if strings.Contains(err.Error(), "secret") || strings.Contains(err.Error(), "-----BEGIN") {
				t.Fatalf("validator disclosed supplied material: %v", err)
			}
		})
	}
}

func TestTLSClientAuthenticationWithVerifiedServer(t *testing.T) {
	root := makeTLSFixtureCertificate(t, "CA", nil, true, nil)
	issuer := makeTLSFixtureCertificate(t, "Client intermediate", root, true, nil)
	client := makeTLSFixtureCertificate(t, "Database client", issuer, false, []x509.ExtKeyUsage{x509.ExtKeyUsageClientAuth})
	server := makeTLSFixtureCertificate(t, "Database server", root, false, []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth})
	serverPair, err := tls.X509KeyPair([]byte(server.certificate), []byte(server.key))
	if err != nil {
		t.Fatal(err)
	}
	pool := x509.NewCertPool()
	pool.AddCert(root.parsed)
	for _, version := range []uint16{tls.VersionTLS12, tls.VersionTLS13} {
		t.Run(tls.VersionName(version), func(t *testing.T) {
			for _, tc := range []struct {
				name, host   string
				request      bool
				expectErrors bool
			}{
				{"requested", "db.example.test", true, false},
				{"ignored", "db.example.test", false, false},
				{"wrong_host", "wrong.example.test", true, true},
			} {
				t.Run(tc.name, func(t *testing.T) {
					config, err := tlsSettings(source{Host: tc.host, CACertificatePEM: root.certificate,
						ClientCertificatePEM: client.certificate + issuer.certificate, ClientPrivateKeyPEM: client.key})
					if err != nil {
						t.Fatal(err)
					}
					config.MinVersion, config.MaxVersion = version, version
					serverConfig := &tls.Config{MinVersion: version, MaxVersion: version,
						Certificates: []tls.Certificate{serverPair}, ClientCAs: pool, SessionTicketsDisabled: true}
					if tc.request {
						serverConfig.ClientAuth = tls.RequireAndVerifyClientCert
					}
					verified := false
					config.VerifyConnection = func(tls.ConnectionState) error { verified = true; return nil }
					selected := false
					choose := config.GetClientCertificate
					config.GetClientCertificate = func(info *tls.CertificateRequestInfo) (*tls.Certificate, error) {
						selected = true
						if !verified {
							return nil, fmt.Errorf("received a certificate request before validating the server")
						}
						return choose(info)
					}
					rawServer, rawClient := net.Pipe()
					defer rawServer.Close()
					defer rawClient.Close()
					deadline := time.Now().Add(3 * time.Second)
					_ = rawServer.SetDeadline(deadline)
					_ = rawClient.SetDeadline(deadline)
					serverConn := tls.Server(rawServer, serverConfig)
					done := make(chan error, 1)
					go func() { done <- serverConn.Handshake() }()
					clientConn := tls.Client(rawClient, config)
					clientErr := clientConn.Handshake()
					if clientErr != nil {
						_ = rawClient.Close()
					}
					serverErr := <-done
					if tc.expectErrors {
						if clientErr == nil || !strings.Contains(clientErr.Error(), "wrong.example.test") || selected {
							t.Fatalf("unverified hostname received identity or unexpected error: TLS=%v, sent=%t", clientErr, selected)
						}
					} else if clientErr != nil || serverErr != nil || !verified || selected != tc.request {
						t.Fatalf("unexpected TLS results: client=%v server=%v verified=%t selected=%t", clientErr, serverErr, verified, selected)
					} else if len(serverConn.ConnectionState().PeerCertificates) > 0 != tc.request {
						t.Fatal("server did not observe requested client identity")
					}
				})
			}
		})
	}
}

func TestTLSClientCertificateIsServerOnlyAndRequiresTLS(t *testing.T) {
	for _, config := range []source{
		{Engine: "sqlite", ClientCertificatePEM: "sample"},
		{Engine: "postgres", Host: "127.0.0.1", Port: 5432, User: "test", Database: "test", LocalPlaintext: true, ClientCertificatePEM: "sample"},
		{Engine: "mysql", Host: "127.0.0.1", Port: 3306, User: "test", Database: "test", LocalPlaintext: true, ClientPrivateKeyPEM: "sample"},
	} {
		db, err := connect(config, "objects")
		if err == nil || db != nil || strings.Contains(err.Error(), "sample") {
			t.Fatalf("invalid TLS options yielded db=%t, error=%v", db != nil, err)
		}
	}
}

type tlsFixtureCertificate struct {
	certificate, key string
	parsed           *x509.Certificate
	private          *ecdsa.PrivateKey
}

func makeTLSFixtureCertificate(t *testing.T, name string, parent *tlsFixtureCertificate, ca bool, usage []x509.ExtKeyUsage) *tlsFixtureCertificate {
	t.Helper()
	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	serial, err := rand.Int(rand.Reader, new(big.Int).Lsh(big.NewInt(1), 100))
	if err != nil {
		t.Fatal(err)
	}
	now := time.Now()
	template := &x509.Certificate{SerialNumber: serial, Subject: pkix.Name{CommonName: name},
		DNSNames: []string{"db.example.test"}, NotBefore: now.Add(-time.Hour), NotAfter: now.Add(time.Hour),
		KeyUsage: x509.KeyUsageDigitalSignature, ExtKeyUsage: usage, IsCA: ca, BasicConstraintsValid: true,
	}
	if ca {
		template.KeyUsage |= x509.KeyUsageCertSign
	}
	signer, signerKey := template, key
	if parent != nil {
		signer, signerKey = parent.parsed, parent.private
	}
	der, err := x509.CreateCertificate(rand.Reader, template, signer, &key.PublicKey, signerKey)
	if err != nil {
		t.Fatal(err)
	}
	parsed, err := x509.ParseCertificate(der)
	if err != nil {
		t.Fatal(err)
	}
	keyDER, err := x509.MarshalPKCS8PrivateKey(key)
	if err != nil {
		t.Fatal(err)
	}
	return &tlsFixtureCertificate{certificate: pemBody("CERTIFICATE", der), key: pemBody("PRIVATE KEY", keyDER), parsed: parsed, private: key}
}

func pemBody(kind string, der []byte) string {
	return string(pem.EncodeToMemory(&pem.Block{Type: kind, Bytes: der}))
}
