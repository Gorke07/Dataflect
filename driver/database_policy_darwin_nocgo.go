//go:build darwin && !cgo

package main

// Unsupported builds must not treat an unchecked machine path as unmanaged.
func trustedMachinePolicyUnixACL(int) bool { return false }
