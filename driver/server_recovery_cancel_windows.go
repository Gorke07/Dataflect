package main

import (
	"context"
	"errors"
	"io"
	"os"
	"strings"
	"sync"

	"golang.org/x/sys/windows"
)

const (
	recoveryCancelEventEnv    = "DATAFLECT_DATABASE_RECOVERY_CANCEL_EVENT"
	recoveryCancelEventPrefix = `Local\Dataflect.DatabaseRecovery.`
)

var errRecoveryCancelEvent = errors.New("the recovery cancellation event is unavailable")

type recoveryEventContextKey struct{}

func newRecoveryCancellation(parent context.Context) (context.Context, func(), error) {
	name, present := os.LookupEnv(recoveryCancelEventEnv)
	if !present {
		return parent, func() {}, nil
	}
	token, canonical := strings.CutPrefix(name, recoveryCancelEventPrefix)
	if !canonical || len(token) != 32 || strings.ContainsFunc(token, func(c rune) bool {
		return (c < '0' || c > '9') && (c < 'a' || c > 'f')
	}) {
		return nil, nil, errRecoveryCancelEvent
	}
	wideName, err := windows.UTF16PtrFromString(name)
	if err != nil {
		return nil, nil, errRecoveryCancelEvent
	}
	event, err := windows.OpenEvent(windows.SYNCHRONIZE, false, wideName)
	if err != nil {
		return nil, nil, errRecoveryCancelEvent
	}
	if state, err := windows.WaitForSingleObject(event, 0); err != nil || state != uint32(windows.WAIT_TIMEOUT) {
		_ = windows.CloseHandle(event)
		return nil, nil, errRecoveryCancelEvent
	}
	stopEvent, err := windows.CreateEvent(nil, 1, 0, nil)
	if err != nil {
		_ = windows.CloseHandle(event)
		return nil, nil, errRecoveryCancelEvent
	}
	ctx, cancel := context.WithCancel(context.WithValue(parent, recoveryEventContextKey{}, true))
	done := make(chan struct{})
	go func() {
		defer close(done)
		state, err := windows.WaitForMultipleObjects([]windows.Handle{event, stopEvent}, false, windows.INFINITE)
		// An unexpected wait failure must also stop the recovery.
		if err != nil || state != windows.WAIT_OBJECT_0+1 {
			cancel()
		}
	}()
	return ctx, sync.OnceFunc(func() {
		cancel()
		_ = windows.SetEvent(stopEvent)
		// Closing a handle under a Win32 wait has undefined behavior.
		<-done
		_ = windows.CloseHandle(stopEvent)
		_ = windows.CloseHandle(event)
	}), nil
}

func recoveryEventNegotiated(ctx context.Context) bool {
	return ctx.Value(recoveryEventContextKey{}) != nil
}

func cancellableRecoveryInput(ctx context.Context, input io.Reader) (io.Reader, func()) {
	if !recoveryEventNegotiated(ctx) {
		return input, func() {}
	}
	// The inherited Windows stdin may be a synchronous pipe with no
	// deadline support. Bridge it through a bounded copy so staging returns
	// on cancellation even if the parent is still holding stdin open.
	reader, writer := io.Pipe()
	if err := ctx.Err(); err != nil {
		_ = writer.CloseWithError(err)
		return reader, func() { _ = reader.Close() }
	}
	stop := context.AfterFunc(ctx, func() {
		_ = writer.CloseWithError(ctx.Err())
		if file, ok := input.(*os.File); ok {
			_ = file.Close()
		}
	})
	go func() {
		_, err := io.Copy(writer, input)
		_ = writer.CloseWithError(err)
	}()
	return reader, func() {
		stop()
		_ = reader.Close()
	}
}
