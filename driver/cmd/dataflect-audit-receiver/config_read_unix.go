//go:build !windows

package main

import (
	"os"
	"syscall"

	"golang.org/x/sys/unix"
)

func validReceiverConfigFile(info os.FileInfo) bool {
	return info.Mode().IsRegular() && info.Mode().Perm()&0o022 == 0 && info.Size() <= maxReceiverConfigBytes
}

func trustedReceiverConfigLocation(info os.FileInfo) bool {
	stat, ok := info.Sys().(*syscall.Stat_t)
	return ok && (stat.Uid == 0 || int(stat.Uid) == unix.Geteuid()) && info.Mode().Perm()&0o022 == 0
}

func openReceiverConfigLeaf(root *os.Root, name string) (*os.File, error) {
	directory, err := root.Open(".")
	if err != nil {
		return nil, err
	}
	defer directory.Close()
	// The name is a single path component. A relative open on the pinned
	// directory also prevents a symlink swapped in after Lstat from being
	// followed within the root. NONBLOCK protects a concurrent FIFO swap.
	fd, err := unix.Openat(int(directory.Fd()), name, unix.O_RDONLY|unix.O_NOFOLLOW|unix.O_NONBLOCK|unix.O_CLOEXEC, 0)
	if err != nil {
		return nil, err
	}
	return os.NewFile(uintptr(fd), name), nil
}
