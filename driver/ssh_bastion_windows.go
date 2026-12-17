package main

import (
	"io"
	"net"
	"os/exec"
	"os/user"
	"path/filepath"
	"sync"
	"syscall"
	"unsafe"

	"golang.org/x/sys/windows"
)

func systemOpenSSH() (string, []string) {
	system, systemErr := windows.GetSystemDirectory()
	root, rootErr := windows.GetSystemWindowsDirectory()
	profile, profileErr := user.Current()
	if systemErr != nil || rootErr != nil || profileErr != nil ||
		!filepath.IsAbs(system) || !filepath.IsAbs(root) || !filepath.IsAbs(profile.HomeDir) {
		return "", nil
	}
	env := []string{"SystemRoot=" + root, "USERPROFILE=" + profile.HomeDir}
	if data, err := windows.KnownFolderPath(windows.FOLDERID_ProgramData, 0); err == nil && filepath.IsAbs(data) {
		env = append(env, "ProgramData="+data)
	}
	return filepath.Join(system, "OpenSSH", "ssh.exe"), env
}

var containSSHProcessTree = sync.OnceValue(func() error {
	job, err := windows.CreateJobObject(nil, nil)
	if err != nil {
		return err
	}
	var info windows.JOBOBJECT_EXTENDED_LIMIT_INFORMATION
	info.BasicLimitInformation.LimitFlags = windows.JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
	_, err = windows.SetInformationJobObject(job, windows.JobObjectExtendedLimitInformation,
		uintptr(unsafe.Pointer(&info)), uint32(unsafe.Sizeof(info)))
	if err == nil {
		err = windows.AssignProcessToJobObject(job, windows.CurrentProcess())
	}
	if err != nil {
		_ = windows.CloseHandle(job)
	}
	// The successful job's sole non-inherited handle stays open for this
	// companion process. Even a forced companion exit closes it, and the
	// kernel terminates its SSH children. Join before starting any child
	// to avoid a gap between process creation and job assignment.
	return err
})

func startSSHProcess(command *exec.Cmd) error {
	if err := containSSHProcessTree(); err != nil {
		return err
	}
	command.SysProcAttr = &syscall.SysProcAttr{HideWindow: true, CreationFlags: windows.CREATE_NO_WINDOW}
	return command.Start()
}

func (connection *sshForwardConnection) configurePlatformStream() {
	// Windows anonymous pipes are blocking. A net.Pipe relay provides
	// driver deadlines without a local listening socket or dynamic port.
	client, relay := net.Pipe()
	connection.platformStream = client
	connection.platformPeer = relay
	connection.relays.Add(2)
	go func() {
		defer connection.relays.Done()
		defer relay.Close()
		_, _ = io.Copy(relay, connection.reader)
	}()
	go func() {
		defer connection.relays.Done()
		defer connection.writer.Close()
		_, _ = io.Copy(connection.writer, relay)
	}()
}
