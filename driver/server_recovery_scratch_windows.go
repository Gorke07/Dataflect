package main

import (
	"crypto/rand"
	"encoding/base32"
	"errors"
	"io"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"unsafe"

	"golang.org/x/sys/windows"
)

const (
	recoveryScratchWindowsRoot    = "Dataflect-recovery-v1"
	recoveryScratchLeaseName      = "lease.v1"
	recoveryScratchSweepLimit     = 128
	recoveryScratchLeaseAccess    = windows.GENERIC_READ | windows.GENERIC_WRITE | windows.DELETE | windows.READ_CONTROL
	recoveryScratchDirectoryShare = windows.FILE_SHARE_READ | windows.FILE_SHARE_WRITE
)

var recoveryScratchFiles = map[string]bool{
	"snapshot.dump": true, "snapshot.sql": true,
	"postgres.pgpass": true, "postgres-ca.pem": true, "postgres-client.pem": true, "postgres-client-key.pem": true,
	"mysql-client.cnf": true, "mysql-ca.pem": true, "mysql-cert.pem": true, "mysql-key.pem": true,
}

func recoveryScratchWindowsPath() string {
	base, err := windows.KnownFolderPath(windows.FOLDERID_LocalAppData, 0)
	if err != nil || !recoveryWindowsFixedPath(base) {
		return ""
	}
	return filepath.Join(base, recoveryScratchWindowsRoot)
}

func newRecoveryScratch(_ string) (string, func(), error) {
	return newRecoveryScratchAt(recoveryScratchWindowsPath())
}

func cleanupInactiveRecoveryScratch() {
	cleanupInactiveRecoveryScratchAt(recoveryScratchWindowsPath())
}

func cleanupInactiveRecoveryScratchAt(root string) {
	user, err := recoveryScratchUser(root)
	if err != nil {
		return
	}
	base, err := openPrivateRecoveryScratchDirectory(root, user, false)
	if err != nil {
		return
	}
	defer base.Close()
	sweepRecoveryScratch(base, user)
}

func newRecoveryScratchAt(root string) (string, func(), error) {
	user, err := recoveryScratchUser(root)
	if err != nil {
		return "", nil, err
	}
	// Ensure the directory is private before any credentials or archive bytes
	// can be written. Its descendants inherit the same protected access.
	sd, err := windows.SecurityDescriptorFromString("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;" + user.String() + ")")
	if err != nil {
		return "", nil, errPostgresBackupFailed
	}
	attributes := windows.SecurityAttributes{Length: uint32(unsafe.Sizeof(windows.SecurityAttributes{})), SecurityDescriptor: sd}
	if err := createRecoveryScratchDirectory(root, &attributes); err != nil && !errors.Is(err, windows.ERROR_ALREADY_EXISTS) {
		return "", nil, errPostgresBackupFailed
	}
	base, err := openPrivateRecoveryScratchDirectory(root, user, false)
	if err != nil {
		return "", nil, errPostgresBackupFailed
	}
	defer base.Close()
	sweepRecoveryScratch(base, user)
	for range 5 {
		var random [16]byte
		rand.Read(random[:])
		name := "run-" + base32.StdEncoding.WithPadding(base32.NoPadding).EncodeToString(random[:])
		path := filepath.Join(root, name)
		err := createRecoveryScratchDirectory(path, &attributes)
		if errors.Is(err, windows.ERROR_ALREADY_EXISTS) {
			continue
		}
		if err != nil {
			break
		}
		run, err := openPrivateRecoveryScratchDirectory(path, user, true)
		if err != nil {
			// No secret files have been created. An unmarked run is never swept.
			break
		}
		lease, err := openRecoveryScratchLease(path, user, windows.CREATE_NEW)
		if err != nil {
			_ = markRecoveryScratchForDeletion(run)
			_ = run.Close()
			break
		}
		if !writeRecoveryScratchLease(lease, name) {
			_ = markRecoveryScratchForDeletion(lease)
			_ = lease.Close()
			_ = markRecoveryScratchForDeletion(run)
			_ = run.Close()
			break
		}
		return path, sync.OnceFunc(func() { removeRecoveryScratchRun(run, lease, user) }), nil
	}
	return "", nil, errPostgresBackupFailed
}

func recoveryScratchUser(root string) (*windows.SID, error) {
	if !recoveryWindowsFixedPath(root) {
		return nil, errPostgresBackupFailed
	}
	tokenUser, err := windows.GetCurrentProcessToken().GetTokenUser()
	if err != nil {
		return nil, errPostgresBackupFailed
	}
	user := tokenUser.User.Sid
	if !protectedRecoveryWindowsAncestors(filepath.Dir(root), func(sid *windows.SID) bool {
		return recoveryAdministrator(sid) || sid != nil && sid.Equals(user)
	}) {
		return nil, errPostgresBackupFailed
	}
	return user, nil
}

func createRecoveryScratchDirectory(path string, attributes *windows.SecurityAttributes) error {
	name, err := windows.UTF16PtrFromString(path)
	if err != nil {
		return err
	}
	return windows.CreateDirectory(name, attributes)
}

func openPrivateRecoveryScratchDirectory(path string, user *windows.SID, canDelete bool) (*os.File, error) {
	access := uint32(windows.READ_CONTROL | windows.FILE_LIST_DIRECTORY)
	if canDelete {
		access |= windows.DELETE
	}
	file, err := openWindowsScratchObject(path, true, access, recoveryScratchDirectoryShare, windows.OPEN_EXISTING)
	if err != nil {
		return nil, err
	}
	if !privateRecoveryScratchHandle(windows.Handle(file.Fd()), user, true) {
		_ = file.Close()
		return nil, errPostgresBackupFailed
	}
	return file, nil
}

func privateRecoveryScratch(path string) bool {
	tokenUser, err := windows.GetCurrentProcessToken().GetTokenUser()
	if err != nil {
		return false
	}
	// A live operation pins its directory for DELETE access. Share DELETE
	// here only to inspect that same directory's private DACL.
	handle, err := openRecoveryWindowsObject(path, true, windows.READ_CONTROL)
	if err != nil {
		return false
	}
	defer windows.CloseHandle(handle)
	return privateRecoveryScratchHandle(handle, tokenUser.User.Sid, true)
}

func privateRecoveryScratchHandle(handle windows.Handle, user *windows.SID, requireProtected bool) bool {
	sd, err := windows.GetSecurityInfo(handle, windows.SE_FILE_OBJECT, windows.OWNER_SECURITY_INFORMATION|windows.DACL_SECURITY_INFORMATION)
	if err != nil {
		return false
	}
	if requireProtected {
		control, _, err := sd.Control()
		if err != nil || control&windows.SE_DACL_PROTECTED == 0 {
			return false
		}
	}
	return checkRecoveryWindowsDescriptor(sd, func(sid *windows.SID) bool {
		return machinePolicyWindowsAdministrator(sid) || sid != nil && sid.Equals(user)
	}, ^windows.ACCESS_MASK(0), true)
}

func openRecoveryScratchLease(path string, user *windows.SID, disposition uint32) (*os.File, error) {
	// Zero sharing is the kernel-enforced lease, released on process death.
	lease, err := openWindowsScratchObject(filepath.Join(path, recoveryScratchLeaseName), false, recoveryScratchLeaseAccess, 0, disposition)
	if err != nil {
		return nil, err
	}
	if !privateRecoveryScratchHandle(windows.Handle(lease.Fd()), user, false) {
		_ = lease.Close()
		return nil, errPostgresBackupFailed
	}
	return lease, nil
}

func writeRecoveryScratchLease(file *os.File, name string) bool {
	marker := recoveryScratchMarker(name)
	n, err := file.WriteString(marker)
	return err == nil && n == len(marker) && file.Sync() == nil
}

func recoveryScratchMarker(name string) string {
	return "codeyard-recovery-scratch-v1\n" + name + "\n"
}

func validRecoveryScratchName(name string) bool {
	token, ok := strings.CutPrefix(name, "run-")
	if !ok || len(token) != 26 {
		return false
	}
	for _, b := range []byte(token) {
		if !(b >= 'A' && b <= 'Z' || b >= '2' && b <= '7') {
			return false
		}
	}
	return true
}

func sweepRecoveryScratch(base *os.File, user *windows.SID) {
	entries, err := base.ReadDir(recoveryScratchSweepLimit)
	if err != nil && !errors.Is(err, io.EOF) {
		return
	}
	for _, entry := range entries {
		name := entry.Name()
		if !validRecoveryScratchName(name) || !entry.IsDir() {
			continue
		}
		sweepRecoveryScratchRun(filepath.Join(base.Name(), name), name, user)
	}
}

func sweepRecoveryScratchRun(path, name string, user *windows.SID) {
	run, err := openPrivateRecoveryScratchDirectory(path, user, true)
	if err != nil {
		return
	}
	lease, err := openRecoveryScratchLease(path, user, windows.OPEN_EXISTING)
	if err != nil {
		_ = run.Close()
		return
	}
	expected := recoveryScratchMarker(name)
	record, err := io.ReadAll(io.LimitReader(lease, int64(len(expected)+1)))
	if err != nil || string(record) != expected {
		_ = lease.Close()
		_ = run.Close()
		return
	}
	removeRecoveryScratchRun(run, lease, user)
}

func removeRecoveryScratchRun(run, lease *os.File, user *windows.SID) {
	defer run.Close()
	defer lease.Close()
	entries, err := run.ReadDir(len(recoveryScratchFiles) + 2)
	if err != nil && !errors.Is(err, io.EOF) {
		return
	}
	var files []*os.File
	defer func() {
		for _, file := range files {
			_ = file.Close()
		}
	}()
	for _, entry := range entries {
		name := entry.Name()
		if name == recoveryScratchLeaseName {
			continue
		}
		if !recoveryScratchFiles[name] {
			return
		}
		// Never recurse or follow reparse points. Holding each verified
		// file open without sharing also protects any vendor process that
		// has not yet released it after companion termination.
		file, err := openWindowsScratchObject(filepath.Join(run.Name(), name), false, windows.DELETE|windows.READ_CONTROL, 0, windows.OPEN_EXISTING)
		if err != nil {
			return
		}
		files = append(files, file)
		if !privateRecoveryScratchHandle(windows.Handle(file.Fd()), user, false) {
			return
		}
	}
	for _, file := range files {
		if markRecoveryScratchForDeletion(file) != nil || file.Close() != nil {
			return
		}
	}
	// Remove the lease only once all owned data files have been removed.
	if markRecoveryScratchForDeletion(lease) == nil && lease.Close() == nil {
		_ = markRecoveryScratchForDeletion(run)
	}
}

func openWindowsScratchObject(path string, directory bool, access, share, disposition uint32) (*os.File, error) {
	name, err := windows.UTF16PtrFromString(path)
	if err != nil {
		return nil, err
	}
	flags := uint32(windows.FILE_FLAG_OPEN_REPARSE_POINT)
	if directory {
		flags |= windows.FILE_FLAG_BACKUP_SEMANTICS
	}
	handle, err := windows.CreateFile(name, access|windows.FILE_READ_ATTRIBUTES, share, nil, disposition, flags, 0)
	if err != nil {
		return nil, err
	}
	var info windows.ByHandleFileInformation
	if err := windows.GetFileInformationByHandle(handle, &info); err != nil ||
		info.FileAttributes&windows.FILE_ATTRIBUTE_REPARSE_POINT != 0 ||
		(info.FileAttributes&windows.FILE_ATTRIBUTE_DIRECTORY != 0) != directory ||
		(!directory && info.NumberOfLinks != 1) {
		_ = windows.CloseHandle(handle)
		return nil, errPostgresBackupFailed
	}
	return os.NewFile(uintptr(handle), path), nil
}

func markRecoveryScratchForDeletion(file *os.File) error {
	value := byte(1) // FILE_DISPOSITION_INFO.DeleteFile.
	return windows.SetFileInformationByHandle(windows.Handle(file.Fd()), windows.FileDispositionInfo, &value, 1)
}
