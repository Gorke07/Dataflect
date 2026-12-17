package main

import (
	"bufio"
	"encoding/binary"
	"errors"
	"flag"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"golang.org/x/sys/windows"
)

const (
	recoveryScratchTestMode = "dataflect-recovery-scratch-owner"
	recoveryScratchTestFile = "postgres.pgpass"
	recoveryScratchTestData = "synthetic recovery credential"
)

func TestWindowsRecoveryScratchReclaimsTerminatedOwner(t *testing.T) {
	root := filepath.Join(t.TempDir(), "recovery")
	active := startRecoveryScratchOwner(t, root)
	orphan := startRecoveryScratchOwner(t, root)
	orphan.kill(t)
	if _, err := os.Stat(filepath.Join(orphan.path, recoveryScratchTestFile)); err != nil {
		t.Fatalf("forced termination should leave staged files before recovery: %v", err)
	}

	cleanupInactiveRecoveryScratchAt(root)
	if _, err := os.Lstat(orphan.path); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("the real abandoned workspace was not removed: %v", err)
	}
	assertRecoveryScratchFixture(t, active.path)

	active.finish(t)
	if _, err := os.Lstat(active.path); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("ordinary cleanup should remove the active workspace after release: %v", err)
	}
}

func TestWindowsRecoveryScratchPreservesForeignAndReparseEntries(t *testing.T) {
	base := t.TempDir()
	root := filepath.Join(base, "recovery")
	foreign := startRecoveryScratchOwner(t, root)
	unmarked := startRecoveryScratchOwner(t, root)
	reparse := startRecoveryScratchOwner(t, root)
	for _, owner := range []*recoveryScratchOwner{foreign, unmarked, reparse} {
		owner.kill(t)
	}

	// A well-named directory and valid lease alone do not authorize sweeping
	// files with names outside the recovery protocol.
	const foreignFile = "user-notes.txt"
	if err := os.WriteFile(filepath.Join(foreign.path, foreignFile), []byte("do not remove"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.Remove(filepath.Join(unmarked.path, "lease.v1")); err != nil {
		t.Fatal(err)
	}

	// A reparse entry with an otherwise plausible lease and run directory name
	// must not make the scanner cross into another protected directory.
	other := filepath.Join(base, "other")
	if err := os.Mkdir(other, 0o700); err != nil {
		t.Fatal(err)
	}
	outside := filepath.Join(other, filepath.Base(reparse.path))
	if err := os.Rename(reparse.path, outside); err != nil {
		t.Fatal(err)
	}
	createRecoveryScratchJunction(t, reparse.path, outside)
	t.Cleanup(func() {
		if err := os.Remove(reparse.path); err != nil && !errors.Is(err, os.ErrNotExist) {
			t.Error(err)
		}
	})
	assertRecoveryScratchFixture(t, reparse.path)

	cleanupInactiveRecoveryScratchAt(root)
	assertRecoveryScratchFixture(t, foreign.path)
	if content, err := os.ReadFile(filepath.Join(foreign.path, foreignFile)); err != nil || string(content) != "do not remove" {
		t.Fatalf("unexpected file was changed or removed: %v", err)
	}
	assertRecoveryScratchFixture(t, unmarked.path)
	assertRecoveryScratchFixture(t, outside)
	link, err := os.Lstat(reparse.path)
	if err != nil || link.Mode()&(os.ModeSymlink|os.ModeIrregular) == 0 {
		t.Fatalf("reparse entry was not preserved: %v", err)
	}
	assertRecoveryScratchFixture(t, reparse.path)
}

// Only invoked as a child of one of the Windows fixture tests above.
func TestWindowsRecoveryScratchSubprocess(t *testing.T) {
	args := flag.Args()
	if len(args) != 2 || args[0] != recoveryScratchTestMode {
		return
	}
	path, cleanup, err := newRecoveryScratchAt(args[1])
	if err != nil {
		t.Fatal(err)
	}
	defer cleanup()
	if err := os.WriteFile(filepath.Join(path, recoveryScratchTestFile), []byte(recoveryScratchTestData), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := fmt.Fprintln(os.Stdout, path); err != nil {
		t.Fatal(err)
	}
	if _, err := io.Copy(io.Discard, os.Stdin); err != nil {
		t.Fatal(err)
	}
}

type recoveryScratchOwner struct {
	path string
	cmd  *exec.Cmd
	in   io.WriteCloser
}

func startRecoveryScratchOwner(t *testing.T, root string) *recoveryScratchOwner {
	t.Helper()
	executable, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	cmd := exec.Command(executable, "-test.run=^TestWindowsRecoveryScratchSubprocess$", "--", recoveryScratchTestMode, root)
	cmd.Stderr = os.Stderr
	in, err := cmd.StdinPipe()
	if err != nil {
		t.Fatal(err)
	}
	out, err := cmd.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	owner := &recoveryScratchOwner{cmd: cmd, in: in}
	t.Cleanup(func() {
		if owner.cmd.ProcessState == nil {
			_ = owner.cmd.Process.Kill()
			_ = owner.cmd.Wait()
		}
		_ = owner.in.Close()
	})

	result := make(chan string, 1)
	go func() {
		reader := bufio.NewReader(io.LimitReader(out, 1024))
		line, _ := reader.ReadString('\n')
		result <- strings.TrimRight(line, "\r\n")
	}()
	select {
	case owner.path = <-result:
		if filepath.Dir(owner.path) != root || !strings.HasPrefix(filepath.Base(owner.path), "run-") {
			t.Fatalf("the owner did not report a disposable recovery workspace: %q", owner.path)
		}
	case <-time.After(15 * time.Second):
		t.Fatal("timed out waiting for the subprocess to hold its recovery lease")
	}
	return owner
}

func (owner *recoveryScratchOwner) finish(t *testing.T) {
	t.Helper()
	if err := owner.in.Close(); err != nil {
		t.Fatal(err)
	}
	wait := make(chan error, 1)
	go func() { wait <- owner.cmd.Wait() }()
	select {
	case err := <-wait:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(15 * time.Second):
		_ = owner.cmd.Process.Kill()
		<-wait
		t.Fatal("timed out waiting for the recovery owner to release its lease")
	}
}

func (owner *recoveryScratchOwner) kill(t *testing.T) {
	t.Helper()
	if err := owner.cmd.Process.Kill(); err != nil {
		t.Fatal(err)
	}
	if err := owner.cmd.Wait(); err == nil || owner.cmd.ProcessState.Success() {
		t.Fatal("expected a forcibly terminated Windows owner")
	}
}

func assertRecoveryScratchFixture(t *testing.T, path string) {
	t.Helper()
	if content, err := os.ReadFile(filepath.Join(path, recoveryScratchTestFile)); err != nil || string(content) != recoveryScratchTestData {
		t.Fatalf("workspace fixture was changed or removed: %v", err)
	}
}

// Make a real directory junction without depending on Windows Developer Mode
// or a symlink privilege. The layout is the mount-point reparse record used
// by the standard library's own Windows junction fixture.
func createRecoveryScratchJunction(t *testing.T, link, target string) {
	t.Helper()
	if err := os.Mkdir(link, 0o700); err != nil {
		t.Fatal(err)
	}
	path, err := windows.UTF16PtrFromString(link)
	if err != nil {
		t.Fatal(err)
	}
	handle, err := windows.CreateFile(path, windows.GENERIC_WRITE, 0, nil, windows.OPEN_EXISTING,
		windows.FILE_FLAG_OPEN_REPARSE_POINT|windows.FILE_FLAG_BACKUP_SEMANTICS, 0)
	if err != nil {
		t.Fatal(err)
	}
	defer windows.CloseHandle(handle)
	substitute, err := windows.UTF16FromString(`\??\` + target)
	if err != nil {
		t.Fatal(err)
	}
	display, err := windows.UTF16FromString(target)
	if err != nil {
		t.Fatal(err)
	}
	record := make([]byte, 16, 16+2*(len(substitute)+len(display)))
	binary.LittleEndian.PutUint32(record[0:4], windows.IO_REPARSE_TAG_MOUNT_POINT)
	binary.LittleEndian.PutUint16(record[4:6], uint16(cap(record)-8))
	binary.LittleEndian.PutUint16(record[10:12], uint16(2*(len(substitute)-1)))
	binary.LittleEndian.PutUint16(record[12:14], uint16(2*len(substitute)))
	binary.LittleEndian.PutUint16(record[14:16], uint16(2*(len(display)-1)))
	for _, path := range [][]uint16{substitute, display} {
		for _, character := range path {
			record = binary.LittleEndian.AppendUint16(record, character)
		}
	}
	var returned uint32
	if err := windows.DeviceIoControl(handle, windows.FSCTL_SET_REPARSE_POINT, &record[0], uint32(len(record)), nil, 0, &returned, nil); err != nil {
		t.Fatal(err)
	}
}
