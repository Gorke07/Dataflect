package main

import (
	"context"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/tls"
	"crypto/x509"
	"encoding/pem"
	"errors"
	"fmt"
	"io"
	"math/big"
	"net"
	"testing"
	"time"

	"github.com/jackc/pgx/v5/pgproto3"
)

func TestClientIdentityRequiredOnEachPhysicalConnection(t *testing.T) {
	certificate, ca := clientIdentityServerCertificate(t)
	_, clientCertificate, clientKey := untrustedClientFixture(t)
	for _, fixture := range []struct {
		engine  string
		version uint16
	}{
		{"postgres", tls.VersionTLS12}, {"postgres", tls.VersionTLS13},
		{"mysql", tls.VersionTLS12}, {"mysql", tls.VersionTLS13},
	} {
		engine := fixture.engine
		t.Run(engine+"/"+tls.VersionName(fixture.version), func(t *testing.T) {
			listener, err := net.Listen("tcp4", "127.0.0.1:0")
			if err != nil {
				t.Fatal(err)
			}
			defer listener.Close()
			serverResults := make(chan error, 1)
			exchanges := make(chan tls.ClientAuthType, 2)
			exchanges <- tls.RequestClientCert
			exchanges <- tls.NoClientCert
			close(exchanges)
			go func() {
				for clientAuth := range exchanges {
					peer, err := listener.Accept()
					if err != nil {
						serverResults <- err
						return
					}
					go func() {
						defer peer.Close()
						_ = peer.SetDeadline(time.Now().Add(4 * time.Second))
						serverResults <- serveClientIdentityTest(peer, engine, certificate, clientAuth, fixture.version)
					}()
				}
			}()
			ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
			defer cancel()
			db, err := connect(source{Engine: engine, Host: "127.0.0.1", Port: uint16(listener.Addr().(*net.TCPAddr).Port),
				Database: "fixture", User: "fixture", Password: "fixture", ReadOnly: true, CACertificatePEM: ca,
				ClientCertificatePEM: clientCertificate, ClientPrivateKeyPEM: clientKey}, "query")
			if err != nil {
				t.Fatal(err)
			}
			defer db.Close()
			first, err := db.Conn(ctx)
			if err != nil {
				t.Fatalf("peer requesting the TLS identity did not connect: %v", err)
			}
			defer first.Close() // Hold the connection so the next request must dial again.
			if err := <-serverResults; err != nil {
				t.Fatal(err)
			}
			second, err := db.Conn(ctx)
			if second != nil {
				second.Close()
			}
			if !errors.Is(err, errMissingClientIdentityExchange) || nativeReadIssueCode(ctx, err) != "tls_failed" {
				t.Fatalf("physical connection without the requested client exchange returned %v", err)
			}
			if err := <-serverResults; err != nil {
				t.Fatal(err)
			}
		})
	}
}

func serveClientIdentityTest(peer net.Conn, engine string, certificate tls.Certificate, clientAuth tls.ClientAuthType, version uint16) error {
	if engine == "postgres" {
		var request [8]byte
		if _, err := io.ReadFull(peer, request[:]); err != nil {
			return err
		}
		if request != [8]byte{0, 0, 0, 8, 4, 210, 22, 47} {
			return errors.New("expected PostgreSQL SSLRequest")
		}
		if _, err := peer.Write([]byte{'S'}); err != nil {
			return err
		}
	} else {
		// Protocol-v10 greeting with TLS, a 20-byte challenge and native authentication.
		greeting := []byte("\x0a8.4-fixture\x00\x01\x00\x00\x00fixture!\x00\x01\x8a" +
			"\x21\x02\x00\x08\x00\x15\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00" +
			"123456789abc\x00mysql_native_password\x00")
		if err := writeFixtureMySQLBytes(peer, append([]byte{byte(len(greeting)), 0, 0, 0}, greeting...)); err != nil {
			return err
		}
		if _, packet, err := readFixtureMySQLPacket(peer); err != nil || len(packet) != 32 {
			return errors.New("expected MySQL SSLRequest")
		}
	}
	secure := tls.Server(peer, &tls.Config{Certificates: []tls.Certificate{certificate}, MinVersion: version, MaxVersion: version, ClientAuth: clientAuth})
	if err := secure.Handshake(); err != nil {
		return err
	}
	if (len(secure.ConnectionState().PeerCertificates) > 0) != (clientAuth == tls.RequestClientCert) {
		return errors.New("unexpected client certificate exchange")
	}
	if engine == "postgres" {
		if clientAuth == tls.NoClientCert {
			var data [1]byte
			if n, err := secure.Read(data[:]); n != 0 || (!errors.Is(err, io.EOF) && !errors.Is(err, io.ErrUnexpectedEOF)) {
				return fmt.Errorf("PostgreSQL proceeded to the startup packet without client identity: %d, %v", n, err)
			}
			return nil
		}
		backend := pgproto3.NewBackend(secure, secure)
		if _, err := backend.ReceiveStartupMessage(); err != nil {
			return err
		}
		backend.Send(&pgproto3.AuthenticationOk{})
		backend.Send(&pgproto3.ReadyForQuery{TxStatus: 'I'})
		return backend.Flush()
	}
	if _, _, err := readFixtureMySQLPacket(secure); err != nil {
		return err
	}
	// This server accepts authentication even without requesting the configured identity.
	return writeFixtureMySQLBytes(secure, []byte{7, 0, 0, 3, 0, 0, 0, 2, 0, 0, 0})
}

func clientIdentityServerCertificate(t *testing.T) (tls.Certificate, string) {
	t.Helper()
	key, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	now := time.Now()
	template := &x509.Certificate{SerialNumber: big.NewInt(1), NotBefore: now.Add(-time.Hour), NotAfter: now.Add(time.Hour),
		BasicConstraintsValid: true, IsCA: true, KeyUsage: x509.KeyUsageCertSign | x509.KeyUsageDigitalSignature,
		ExtKeyUsage: []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth}, IPAddresses: []net.IP{net.IPv4(127, 0, 0, 1)}}
	der, err := x509.CreateCertificate(rand.Reader, template, template, &key.PublicKey, key)
	if err != nil {
		t.Fatal(err)
	}
	return tls.Certificate{Certificate: [][]byte{der}, PrivateKey: key}, string(pem.EncodeToMemory(&pem.Block{Type: "CERTIFICATE", Bytes: der}))
}
