//go:build !windows

package main

import (
	"errors"
	"os"
	"path/filepath"
	"strings"

	"golang.org/x/sys/unix"
)

func windowsSystemDatabasePolicy() string { return "" }

func openDatabasePolicyFile(path string) (*os.File, error) {
	fd, err := unix.Open(path, unix.O_RDONLY|unix.O_NOFOLLOW|unix.O_NONBLOCK|unix.O_CLOEXEC, 0)
	if err != nil {
		return nil, err
	}
	return os.NewFile(uintptr(fd), path), nil
}

func openMachineDatabasePolicyFile(path string) (*os.File, error) {
	parts := strings.Split(strings.TrimPrefix(path, string(filepath.Separator)), string(filepath.Separator))
	// The last two parts are the optional Dataflect directory and file.
	if len(parts) < 3 {
		return nil, errDatabasePolicyDenied
	}
	const openFlags = unix.O_RDONLY | unix.O_NOFOLLOW | unix.O_NONBLOCK | unix.O_CLOEXEC
	parent, err := unix.Open("/", openFlags|unix.O_DIRECTORY, 0)
	if err != nil {
		return nil, err
	}
	defer func() { _ = unix.Close(parent) }()
	if !trustedMachinePolicyUnixDescriptor(parent) {
		return nil, errDatabasePolicyDenied
	}
	for index, name := range parts {
		flags := openFlags
		last := index == len(parts)-1
		if !last {
			flags |= unix.O_DIRECTORY
		}
		child, err := unix.Openat(parent, name, flags, 0)
		if index >= len(parts)-2 && errors.Is(err, os.ErrNotExist) {
			return nil, nil
		}
		if err != nil {
			return nil, err
		}
		if !trustedMachinePolicyUnixDescriptor(child) {
			_ = unix.Close(child)
			return nil, errDatabasePolicyDenied
		}
		if last {
			return os.NewFile(uintptr(child), path), nil
		}
		_ = unix.Close(parent)
		parent = child
	}
	return nil, errDatabasePolicyDenied
}

func trustedMachinePolicyUnixDescriptor(fd int) bool {
	var info unix.Stat_t
	return unix.Fstat(fd, &info) == nil && info.Uid == 0 && info.Mode&0o022 == 0 && trustedMachinePolicyUnixACL(fd)
}
