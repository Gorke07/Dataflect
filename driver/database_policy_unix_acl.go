//go:build !windows && !darwin

package main

func trustedMachinePolicyUnixACL(int) bool { return true }
