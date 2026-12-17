package main

import (
	"bytes"
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"io"
	"net"
	"os"
	"path/filepath"
	"testing"
	"time"

	"golang.org/x/sys/windows"
)

const windowsRecoveryEventTestEnv = "DATAFLECT_DATABASE_RECOVERY_CANCEL_EVENT"
const windowsRecoveryEventTestTimeout = 10 * time.Second

func TestWindowsRecoveryCancellationRefusesInvalidAndAlreadySignalledEventsBeforeInput(t *testing.T) {
	signal := newWindowsRecoveryTestEvent(t, true)
	absent := windowsRecoveryTestEventName()
	for _, test := range []struct {
		label string
		event string
	}{
		{"empty", ""},
		{"wrong namespace", `Global\Dataflect.DatabaseRecovery.` + hex.EncodeToString(make([]byte, 16))},
		{"malformed", `Local\Dataflect.DatabaseRecovery.` + "not-an-event-token"},
		{"missing", absent},
		{"already signalled", signal.name},
	} {
		t.Run(test.label, func(t *testing.T) {
			t.Setenv(windowsRecoveryEventTestEnv, test.event)
			input := protocolReader(func([]byte) (int, error) {
				t.Error("the rejected cancellation binding tried to read the request")
				return 0, io.EOF
			})
			for _, operation := range []string{nativePostgresBackup, nativeMySQLRestoreCLI, "query", nativeExportCSV, nativeExportJSONL} {
				var stdout bytes.Buffer
				status := runDriver([]string{nativeProtocolFlag, operation}, input, &stdout)
				if status != 1 || stdout.Len() != 0 {
					t.Errorf("%s: invalid binding must refuse before the banner and input, status %d, output %q", operation, status, stdout.String())
				}
			}
		})
	}
}

func TestWindowsRecoveryCancellationInterruptsBlockedBackupAndRestoreRequests(t *testing.T) {
	for _, operation := range []string{nativePostgresBackup, nativeMySQLRestoreCLI, "query", nativeExportCSV, nativeExportJSONL} {
		t.Run(operation, func(t *testing.T) {
			event := newWindowsRecoveryTestEvent(t, false)
			t.Setenv(windowsRecoveryEventTestEnv, event.name)
			reader, writer, err := os.Pipe()
			if err != nil {
				t.Fatal(err)
			}
			defer reader.Close()
			defer writer.Close()
			capture := &windowsRecoveryBanner{seen: make(chan struct{})}
			status := make(chan int, 1)
			go func() { status <- runDriver([]string{nativeProtocolFlag, operation}, reader, capture) }()
			select {
			case <-capture.seen:
			case exit := <-status:
				t.Fatalf("driver exited before acknowledging the event with status %d", exit)
			case <-time.After(windowsRecoveryEventTestTimeout):
				t.Fatal("driver did not emit the native banner and event acknowledgement")
			}

			// The input pipe is intentionally still open with no request data.
			if err := windows.SetEvent(event.handle); err != nil {
				t.Fatal(err)
			}
			select {
			case exit := <-status:
				body := bytes.TrimPrefix(capture.output.Bytes(), windowsRecoveryExpectedHello())
				switch operation {
				case nativePostgresBackup:
					if exit != 1 || len(body) != 0 {
						t.Fatalf("cancelled backup reported success or streamed data: exit=%d, body=%q", exit, body)
					}
				case "query":
					assertWindowsSQLServerCancellation(t, exit, body)
				case nativeExportCSV, nativeExportJSONL:
					assertWindowsSQLServerExportCancellation(t, exit, body)
				default:
					var reply nativePostgresRestoreReply
					if err := json.Unmarshal(body, &reply); exit != 0 || err != nil || reply.Issue == nil ||
						reply.Issue.Code != "cancelled" || reply.Issue.Outcome != postgresRestoreBeforeCreation ||
						reply.Result != nil || reply.Review != nil {
						t.Fatalf("cancelled restore did not preserve a before-creation receipt: exit=%d, body=%q", exit, body)
					}
				}
			case <-time.After(windowsRecoveryEventTestTimeout):
				_ = writer.Close()
				select {
				case <-status:
				case <-time.After(time.Second):
				}
				t.Fatal("signalling did not interrupt the open request pipe")
			}
		})
	}
}

func TestWindowsSQLServerQueryCancellationInterruptsStalledPrelogin(t *testing.T) {
	testWindowsSQLServerCancellationDuringPrelogin(t, "query", func(peer source) any {
		return struct {
			Operation string `json:"operation"`
			SQL       string `json:"sql"`
			Source    source `json:"source"`
		}{Operation: "query", SQL: "SELECT id FROM fixture.items", Source: peer}
	})
}

func TestWindowsSQLServerExplainCancellationInterruptsStalledPrelogin(t *testing.T) {
	testWindowsSQLServerCancellationDuringPrelogin(t, "explain", func(peer source) any {
		return map[string]any{"operation": "explain", "sql": "SELECT id FROM fixture.items", "source": peer}
	})
}

func TestWindowsSQLServerExportCancellationInterruptsStalledPrelogin(t *testing.T) {
	for _, operation := range []string{nativeExportCSV, nativeExportJSONL} {
		t.Run(operation+"/bound-select", func(t *testing.T) {
			testWindowsSQLServerCancellationDuringPrelogin(t, operation, func(peer source) any {
				statement := "SELECT id FROM fixture.items WHERE id={{key}}"
				return nativeExportRequest{Operation: operation, Source: peer, SQL: &statement,
					Parameters: map[string]queryParameter{"key": {Kind: "integer", Text: "42"}}}
			})
		})
		t.Run(operation+"/table", func(t *testing.T) {
			testWindowsSQLServerCancellationDuringPrelogin(t, operation, func(peer source) any {
				return nativeExportRequest{Operation: operation, Source: peer,
					Object: &object{Schema: "fixture", Name: "items", Kind: "table"}}
			})
		})
	}
}

func TestWindowsSQLServerExportEventPreventsFooterAfterFirstFrame(t *testing.T) {
	for _, test := range []struct{ operation, payload string }{
		{nativeExportCSV, "id\r\n42\r\n"},
		{nativeExportJSONL, "{\"id\":42}\n"},
	} {
		t.Run(test.operation, func(t *testing.T) {
			event := newWindowsRecoveryTestEvent(t, false)
			t.Setenv(windowsRecoveryEventTestEnv, event.name)
			ctx, stop, err := newRecoveryCancellation(t.Context())
			if err != nil {
				t.Fatal(err)
			}
			defer stop()
			var output bytes.Buffer
			frames := &nativeExportFrames{ctx: ctx, output: &output}
			if n, err := frames.Write([]byte(test.payload)); n != len(test.payload) || err != nil ||
				!bytes.HasPrefix(output.Bytes(), []byte(nativeExportMagic)) {
				t.Fatalf("did not write the first data frame: bytes=%d error=%v", n, err)
			}
			firstFrame := bytes.Clone(output.Bytes())
			if err := windows.SetEvent(event.handle); err != nil {
				t.Fatal(err)
			}
			select {
			case <-ctx.Done():
			case <-time.After(windowsRecoveryEventTestTimeout):
				t.Fatal("the export context did not observe the event")
			}
			if err := frames.finish(1); !errors.Is(err, context.Canceled) || !bytes.Equal(firstFrame, output.Bytes()) {
				t.Fatalf("cancelled export changed its partial stream: %v", err)
			}
			if _, _, err := readNativeTestFrames(output.Bytes(), nil); err == nil {
				t.Fatal("cancelled export emitted a valid footer")
			}
		})
	}
}

func testWindowsSQLServerCancellationDuringPrelogin(t *testing.T, operation string, requestFor func(source) any) {
	t.Helper()
	listener, err := net.ListenTCP("tcp", &net.TCPAddr{IP: net.ParseIP("127.0.0.1")})
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()
	if err := listener.SetDeadline(time.Now().Add(windowsRecoveryEventTestTimeout)); err != nil {
		t.Fatal(err)
	}
	event := newWindowsRecoveryTestEvent(t, false)
	t.Setenv(windowsRecoveryEventTestEnv, event.name)
	document, err := json.Marshal(requestFor(source{
		Engine: "sqlserver", Host: "127.0.0.1", Port: uint16(listener.Addr().(*net.TCPAddr).Port), Database: "fixture",
		User: "reader", Password: "fixture-only", ReadOnly: true,
	}))
	if err != nil {
		t.Fatal(err)
	}
	capture := &windowsRecoveryBanner{seen: make(chan struct{})}
	status := make(chan int, 1)
	go func() {
		status <- runDriver([]string{nativeProtocolFlag, operation}, bytes.NewReader(document), capture)
	}()
	peer, err := listener.AcceptTCP()
	if err != nil {
		t.Fatal(err)
	}
	defer peer.Close()
	if err := peer.SetReadDeadline(time.Now().Add(windowsRecoveryEventTestTimeout)); err != nil {
		t.Fatal(err)
	}
	var packet [8]byte
	if _, err := io.ReadFull(peer, packet[:]); err != nil || packet[0] != 0x12 {
		t.Fatalf("expected a stalled SQL Server prelogin packet: %v", err)
	}
	if err := windows.SetEvent(event.handle); err != nil {
		t.Fatal(err)
	}
	select {
	case exit := <-status:
		if !bytes.HasPrefix(capture.output.Bytes(), windowsRecoveryExpectedHello()) {
			t.Fatal("driver did not acknowledge the active cancellation event")
		}
		body := bytes.TrimPrefix(capture.output.Bytes(), windowsRecoveryExpectedHello())
		if isNativeExportOperation(operation) {
			assertWindowsSQLServerExportCancellation(t, exit, body)
		} else {
			assertWindowsSQLServerCancellation(t, exit, body)
		}
	case <-time.After(windowsRecoveryEventTestTimeout):
		t.Fatal("cancellation did not stop the prelogin request")
	}
}

func assertWindowsSQLServerExportCancellation(t *testing.T, exit int, body []byte) {
	t.Helper()
	if exit != 1 || len(body) != 0 {
		t.Fatalf("cancelled export returned a stream or other payload: exit=%d body=%q", exit, body)
	}
}

func assertWindowsSQLServerCancellation(t *testing.T, exit int, body []byte) {
	t.Helper()
	if exit != 0 || string(body) != "{\"native_read_issue\":{\"code\":\"cancelled\"}}\n" {
		t.Fatalf("cancelled query returned an unexpected receipt: exit=%d body=%q", exit, body)
	}
}

func TestWindowsRecoveryCancellationReleasesActivePrivateScratch(t *testing.T) {
	event := newWindowsRecoveryTestEvent(t, false)
	t.Setenv(windowsRecoveryEventTestEnv, event.name)
	root := filepath.Join(t.TempDir(), "recovery")
	ctx, stop, err := newRecoveryCancellation(context.Background())
	if err != nil {
		t.Fatal(err)
	}
	defer stop()
	scratch, cleanup, err := newRecoveryScratchAt(root)
	if err != nil {
		t.Fatal(err)
	}
	defer cleanup()
	if err := os.WriteFile(filepath.Join(scratch, recoveryScratchTestFile), []byte(recoveryScratchTestData), 0o600); err != nil {
		t.Fatal(err)
	}
	assertRecoveryScratchFixture(t, scratch)
	cleanupInactiveRecoveryScratchAt(root)
	assertRecoveryScratchFixture(t, scratch)

	done := make(chan error, 1)
	go func() {
		<-ctx.Done()
		cleanup()
		done <- ctx.Err()
	}()
	if err := windows.SetEvent(event.handle); err != nil {
		t.Fatal(err)
	}
	select {
	case err := <-done:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("expected the kernel event to cancel the active context: %v", err)
		}
	case <-time.After(windowsRecoveryEventTestTimeout):
		t.Fatal("the active context did not cancel")
	}
	if _, err := os.Lstat(scratch); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("the cancelled operation did not release private recovery files: %v", err)
	}
}

type windowsRecoveryBanner struct {
	seen        chan struct{}
	wroteBanner bool
	output      bytes.Buffer
}

func (capture *windowsRecoveryBanner) Write(data []byte) (int, error) {
	n, err := capture.output.Write(data)
	if !capture.wroteBanner && bytes.HasPrefix(capture.output.Bytes(), windowsRecoveryExpectedHello()) {
		capture.wroteBanner = true
		close(capture.seen)
	}
	return n, err
}

func windowsRecoveryExpectedHello() []byte {
	return append([]byte(nativeProtocolBanner), []byte(recoveryCancellationAcknowledgement)...)
}

type windowsRecoveryTestEvent struct {
	name   string
	handle windows.Handle
}

func newWindowsRecoveryTestEvent(t *testing.T, set bool) windowsRecoveryTestEvent {
	t.Helper()
	name := windowsRecoveryTestEventName()
	wide, err := windows.UTF16PtrFromString(name)
	if err != nil {
		t.Fatal(err)
	}
	handle, err := windows.CreateEvent(nil, 1, 0, wide)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = windows.CloseHandle(handle) })
	if set {
		if err := windows.SetEvent(handle); err != nil {
			t.Fatal(err)
		}
	}
	return windowsRecoveryTestEvent{name: name, handle: handle}
}

func windowsRecoveryTestEventName() string {
	var token [16]byte
	rand.Read(token[:])
	return `Local\Dataflect.DatabaseRecovery.` + hex.EncodeToString(token[:])
}
