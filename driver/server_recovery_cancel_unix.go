//go:build !windows

package main

import (
	"context"
	"io"
)

func newRecoveryCancellation(parent context.Context) (context.Context, func(), error) {
	return parent, func() {}, nil
}

func recoveryEventNegotiated(context.Context) bool { return false }

func cancellableRecoveryInput(_ context.Context, input io.Reader) (io.Reader, func()) {
	return input, func() {}
}
