package main

import (
	"context"
	"crypto/tls"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"net"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

type mysqlReplyLossRelay struct {
	port         uint16
	acknowledged atomic.Int32
	requests     atomic.Int32
	matchQuery   func(string) bool
}

func startMySQLMigrationReplyLossRelay(t *testing.T, target source, fixtureRoot string) *mysqlReplyLossRelay {
	t.Helper()
	return startMySQLReplyLossRelay(t, target, fixtureRoot, func(query string) bool {
		return strings.HasPrefix(query, "ALTER TABLE ")
	})
}

func startMySQLReplyLossRelay(t *testing.T, target source, fixtureRoot string, matchQuery func(string) bool) *mysqlReplyLossRelay {
	t.Helper()
	trust, err := tlsSettings(target)
	if err != nil || trust == nil {
		t.Fatalf("expected verified fixture TLS: %v", err)
	}
	cert, err := tls.LoadX509KeyPair(filepath.Join(fixtureRoot, "server.pem"), filepath.Join(fixtureRoot, "server.key"))
	if err != nil {
		t.Fatal(err)
	}
	listener, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	relay := &mysqlReplyLossRelay{port: uint16(listener.Addr().(*net.TCPAddr).Port), matchQuery: matchQuery}
	finished := make(chan error, 1)
	go func() {
		var active sync.WaitGroup
		var mu sync.Mutex
		var failures []error
		for {
			frontend, err := listener.Accept()
			if err != nil {
				active.Wait()
				if !errors.Is(err, net.ErrClosed) {
					failures = append(failures, err)
				}
				finished <- errors.Join(failures...)
				return
			}
			active.Add(1)
			go func() {
				defer active.Done()
				defer frontend.Close()
				if err := relay.forward(frontend, target, trust, cert); err != nil {
					mu.Lock()
					failures = append(failures, err)
					mu.Unlock()
				}
			}()
		}
	}()
	t.Cleanup(func() {
		listener.Close()
		select {
		case err := <-finished:
			if err != nil {
				t.Errorf("fixture MySQL TLS relay: %v", err)
			}
		case <-time.After(12 * time.Second):
			t.Error("fixture MySQL TLS relay did not stop")
		}
	})
	return relay
}

func (relay *mysqlReplyLossRelay) forward(frontend net.Conn, target source, trust *tls.Config, cert tls.Certificate) error {
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	dialer := net.Dialer{}
	upstream, err := dialer.DialContext(ctx, "tcp4", net.JoinHostPort(target.Host, strconv.Itoa(int(target.Port))))
	if err != nil {
		return err
	}
	defer upstream.Close()
	deadline, _ := ctx.Deadline()
	frontend.SetDeadline(deadline)
	upstream.SetDeadline(deadline)
	if err := forwardFixtureMySQLPacket(frontend, upstream); err != nil {
		return err
	}
	header, upgrade, err := readFixtureMySQLPacket(frontend)
	if err != nil {
		return err
	}
	const clientSSL = 1 << 11
	if len(upgrade) != 32 || binary.LittleEndian.Uint32(upgrade)&clientSSL == 0 {
		return errors.New("fixture relay expects a MySQL TLS upgrade")
	}
	if err := writeFixtureMySQLBytes(upstream, header[:]); err != nil {
		return err
	}
	if err := writeFixtureMySQLBytes(upstream, upgrade); err != nil {
		return err
	}
	clientTLS := tls.Server(frontend, &tls.Config{Certificates: []tls.Certificate{cert}, MinVersion: tls.VersionTLS12})
	serverTLS := tls.Client(upstream, trust.Clone())
	if err := serverTLS.HandshakeContext(ctx); err != nil {
		return err
	}
	if err := clientTLS.HandshakeContext(ctx); err != nil {
		return err
	}
	var awaitingReply atomic.Bool
	finished := make(chan struct{})
	go func() {
		defer close(finished)
		defer upstream.Close()
		for {
			header, packet, err := readFixtureMySQLPacket(clientTLS)
			if err != nil {
				return
			}
			const commandQuery = 3
			if len(packet) > 1 && packet[0] == commandQuery && relay.matchQuery(string(packet[1:])) {
				relay.requests.Add(1)
				awaitingReply.Store(true)
			}
			if writeFixtureMySQLBytes(serverTLS, header[:]) != nil || writeFixtureMySQLBytes(serverTLS, packet) != nil {
				return
			}
		}
	}()
	defer func() {
		frontend.Close()
		<-finished
	}()
	for {
		header, packet, err := readFixtureMySQLPacket(serverTLS)
		if err != nil {
			if errors.Is(err, io.EOF) || errors.Is(err, net.ErrClosed) {
				return nil
			}
			return err
		}
		if awaitingReply.Swap(false) {
			if len(packet) == 0 || packet[0] != 0 {
				return errors.New("expected the live server to acknowledge the matched statement before dropping its reply")
			}
			relay.acknowledged.Add(1)
			return nil
		}
		if err := writeFixtureMySQLBytes(clientTLS, header[:]); err != nil {
			return err
		}
		if err := writeFixtureMySQLBytes(clientTLS, packet); err != nil {
			return err
		}
	}
}

func forwardFixtureMySQLPacket(dst io.Writer, src io.Reader) error {
	header, packet, err := readFixtureMySQLPacket(src)
	if err != nil {
		return err
	}
	if err := writeFixtureMySQLBytes(dst, header[:]); err != nil {
		return err
	}
	return writeFixtureMySQLBytes(dst, packet)
}

func readFixtureMySQLPacket(reader io.Reader) ([4]byte, []byte, error) {
	var header [4]byte
	if _, err := io.ReadFull(reader, header[:]); err != nil {
		return header, nil, err
	}
	size := int(header[0]) | int(header[1])<<8 | int(header[2])<<16
	if size > 1<<20 {
		return header, nil, fmt.Errorf("fixture MySQL packet exceeds 1 MiB: %d", size)
	}
	payload := make([]byte, size)
	_, err := io.ReadFull(reader, payload)
	return header, payload, err
}

func writeFixtureMySQLBytes(writer io.Writer, payload []byte) error {
	n, err := writer.Write(payload)
	if err == nil && n != len(payload) {
		return io.ErrShortWrite
	}
	return err
}
