//go:build !unix

package main

import "os"

func credentialReloadSignal() os.Signal { return nil }
