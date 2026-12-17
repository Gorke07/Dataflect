package main

import (
	"context"
	"crypto/rand"
	"crypto/tls"
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"strconv"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

func TestLiveNativePostgresMigrationCommitAcknowledgementLoss(t *testing.T) {
	cfg := catalogFixture(t, "postgres", "DATAFLECT_DB_TEST_CATALOG_POSTGRES_PORT", "DATAFLECT_DB_TEST_POSTGRES_PASSWORD")
	db := catalogConnection(t, cfg)
	suffix := strings.ToLower(rand.Text())
	sourceSchema, targetSchema := "lost_source_"+suffix, "lost_target_"+suffix
	sourceName, targetName := quote("postgres", sourceSchema), quote("postgres", targetSchema)
	catalogExec(t, db, "CREATE SCHEMA "+sourceName, "CREATE SCHEMA "+targetName)
	t.Cleanup(func() { catalogExec(t, db, "DROP SCHEMA "+sourceName+" CASCADE", "DROP SCHEMA "+targetName+" CASCADE") })
	for _, schema := range []string{sourceName, targetName} {
		catalogExec(t, db, "CREATE TABLE "+schema+".items (id integer PRIMARY KEY)", "CREATE TABLE "+schema+".quota (id integer PRIMARY KEY)")
	}
	catalogExec(t, db, "ALTER TABLE "+sourceName+".items ADD COLUMN memo integer",
		"ALTER TABLE "+sourceName+".quota ADD COLUMN stride smallint NOT NULL DEFAULT -7",
		"INSERT INTO "+targetName+".items VALUES (1)", "INSERT INTO "+targetName+".quota VALUES (1)")
	ctx, stop := context.WithTimeout(context.Background(), 30*time.Second)
	defer stop()
	desired, err := readNativeSchemaSnapshot(ctx, db, "postgres", sourceSchema)
	if err != nil {
		t.Fatal(err)
	}
	before, err := readNativeSchemaSnapshot(ctx, db, "postgres", targetSchema)
	if err != nil {
		t.Fatal(err)
	}
	tables := nativeMigrationTableMap(before)
	var steps []nativeMigrationStep
	for _, table := range desired.Tables {
		added, err := nativeMigrationAdditions(table, tables[table.Object.Name])
		if err != nil {
			t.Fatal(err)
		}
		steps = append(steps, added...)
	}

	relay := startMigrationCommitLossRelay(t, cfg)
	target := cfg
	target.Host, target.Port = "127.0.0.1", relay.port
	// Only the test client-to-relay hop is explicit numeric loopback plaintext.
	// The relay still authenticates the backend against the disposable fixture CA.
	target.LocalPlaintext, target.CACertificatePEM = true, ""
	source := cfg
	target.ReadOnly, source.ReadOnly = true, true
	input := &nativeMigrationRequest{Source: source, SourceSchema: sourceSchema, TargetSchema: targetSchema, Environment: "development", Steps: steps}
	call := func(op string) response {
		t.Helper()
		requestBytes, err := json.Marshal(request{Operation: op, Source: target, NativeMigration: input})
		if err != nil {
			t.Fatal(err)
		}
		var output strings.Builder
		if status := runDriver([]string{nativeProtocolFlag, op}, strings.NewReader(string(requestBytes)), &output); status != 0 {
			t.Fatalf("driver exited %d", status)
		}
		reply, framed := strings.CutPrefix(output.String(), nativeProtocolBanner)
		var result response
		if err := json.Unmarshal([]byte(reply), &result); !framed || err != nil {
			t.Fatalf("invalid native reply: %v", err)
		}
		return result
	}
	review := call(nativeMigrationReview)
	if review.NativeMigration == nil || !validNativeTransferDigest(review.NativeMigration.Digest) {
		t.Fatalf("review failed: %+v", review.NativeMigrationIssue)
	}
	input.Digest = review.NativeMigration.Digest
	target.ReadOnly = false
	result := call(nativeMigrationApply)
	if result.NativeMigration != nil || result.NativeMigrationIssue == nil || result.NativeMigrationIssue.Code != "commit_unconfirmed" || !result.ChangeOutcomeUnknown {
		t.Fatalf("acknowledgement loss must report an unconfirmed commit: %+v", result)
	}
	// pgx sends a CancelRequest on its own connection after a session breaks
	// mid-query. That cleanup may or may not reach the relay before this check,
	// and it can never run SQL, so only database sessions are counted here.
	if relay.commits.Load() != 1 || relay.sessions.Load() != 2 || relay.cancelRequests.Load() > 1 {
		t.Fatalf("expected just review and apply with one committed write, sessions=%d cancel requests=%d commits=%d",
			relay.sessions.Load(), relay.cancelRequests.Load(), relay.commits.Load())
	}
	after, err := readNativeSchemaSnapshot(ctx, db, "postgres", targetSchema)
	if err != nil || !nativeMigrationPostimage(desired, after, []string{"items", "quota"}) {
		t.Fatalf("independent connection did not observe committed migrations: %v", err)
	}
	var stride int
	if err := db.QueryRowContext(ctx, "SELECT stride FROM "+targetName+".quota WHERE id=1").Scan(&stride); err != nil || stride != -7 {
		t.Fatalf("independent connection did not observe committed backfill: %d (%v)", stride, err)
	}
}

type migrationCommitLossRelay struct {
	port           uint16
	sessions       atomic.Int32
	cancelRequests atomic.Int32
	commits        atomic.Int32
}

const (
	postgresProtocolV3      = 196608   // 3.0 StartupMessage
	postgresCancelRequestID = 80877102 // CancelRequest
)

func startMigrationCommitLossRelay(t *testing.T, cfg source) *migrationCommitLossRelay {
	t.Helper()
	tlsConfig, err := tlsSettings(cfg)
	if err != nil || tlsConfig == nil {
		t.Fatalf("expected fixture TLS: %v", err)
	}
	listener, err := net.Listen("tcp4", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	relay := &migrationCommitLossRelay{port: uint16(listener.Addr().(*net.TCPAddr).Port)}
	finished := make(chan error, 1)
	go func() {
		for {
			client, err := listener.Accept()
			if errors.Is(err, net.ErrClosed) {
				finished <- nil
				return
			}
			if err != nil {
				finished <- err
				return
			}
			err = relay.forward(client, cfg, tlsConfig)
			client.Close()
			if err != nil {
				finished <- err
				return
			}
		}
	}()
	t.Cleanup(func() {
		listener.Close()
		select {
		case err := <-finished:
			if err != nil {
				t.Errorf("PostgreSQL commit relay failed: %v", err)
			}
		case <-time.After(10 * time.Second):
			t.Error("PostgreSQL commit relay did not stop")
		}
	})
	return relay
}

func (relay *migrationCommitLossRelay) forward(client net.Conn, cfg source, tlsConfig *tls.Config) error {
	deadline := time.Now().Add(10 * time.Second)
	if err := client.SetDeadline(deadline); err != nil {
		return err
	}
	startup, err := readMigrationPacket(client, 0)
	if err != nil {
		return err
	}
	if len(startup) < 8 {
		return errors.New("PostgreSQL startup frame has no protocol code")
	}
	switch binary.BigEndian.Uint32(startup[4:8]) {
	case postgresCancelRequestID:
		// The session it names is already gone, so there is nothing to forward.
		relay.cancelRequests.Add(1)
		return nil
	case postgresProtocolV3:
		relay.sessions.Add(1)
	default:
		return fmt.Errorf("unexpected PostgreSQL startup code %d", binary.BigEndian.Uint32(startup[4:8]))
	}
	backend, err := net.DialTimeout("tcp", net.JoinHostPort(cfg.Host, strconv.Itoa(int(cfg.Port))), 5*time.Second)
	if err != nil {
		return err
	}
	defer backend.Close()
	if err := backend.SetDeadline(deadline); err != nil {
		return err
	}
	// Negotiate PostgreSQL SSL before beginning the verified upstream TLS session.
	if _, err := backend.Write([]byte{0, 0, 0, 8, 4, 210, 22, 47}); err != nil {
		return err
	}
	var sslReply [1]byte
	if _, err := io.ReadFull(backend, sslReply[:]); err != nil {
		return err
	}
	if sslReply[0] != 'S' {
		return errors.New("fixture did not negotiate TLS")
	}
	server := tls.Client(backend, tlsConfig)
	if err := server.Handshake(); err != nil {
		return err
	}
	if _, err := server.Write(startup); err != nil {
		return err
	}

	var awaitingCommit atomic.Bool
	sendDone := make(chan struct{})
	go func() {
		defer close(sendDone)
		for {
			packet, err := readMigrationPacket(client, 1)
			if err != nil {
				_ = backend.Close()
				return
			}
			if packet[0] == 'Q' && strings.EqualFold(string(packet[5:]), "commit\x00") {
				awaitingCommit.Store(true)
			}
			if _, err := server.Write(packet); err != nil {
				_ = backend.Close()
				return
			}
		}
	}()
	defer func() { client.Close(); backend.Close(); <-sendDone }()
	var confirmed bool
	for {
		packet, err := readMigrationPacket(server, 1)
		if err != nil {
			if !awaitingCommit.Load() && (errors.Is(err, io.EOF) || errors.Is(err, net.ErrClosed)) {
				return nil
			}
			return err
		}
		if !awaitingCommit.Load() {
			if _, err := client.Write(packet); err != nil {
				return err
			}
			continue
		}
		if packet[0] == 'C' && string(packet[5:]) == "COMMIT\x00" {
			confirmed = true
		}
		if packet[0] == 'Z' {
			if !confirmed || len(packet) != 6 || packet[5] != 'I' {
				return errors.New("the fixture never acknowledged a successful COMMIT")
			}
			// Drop the client connection only after PostgreSQL acknowledged commit.
			relay.commits.Add(1)
			return nil
		}
	}
}

// PostgreSQL startup packets have no tag; normal frontend/backend messages do.
func readMigrationPacket(reader io.Reader, tag int) ([]byte, error) {
	header := make([]byte, tag+4)
	if _, err := io.ReadFull(reader, header); err != nil {
		return nil, err
	}
	length := binary.BigEndian.Uint32(header[tag:])
	if length < 4 || length > 4<<20 {
		return nil, fmt.Errorf("invalid PostgreSQL test frame length %d", length)
	}
	packet := make([]byte, tag+int(length))
	copy(packet, header)
	if _, err := io.ReadFull(reader, packet[len(header):]); err != nil {
		return nil, err
	}
	return packet, nil
}
