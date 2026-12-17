package main

import (
	"errors"
	"os"

	"golang.org/x/sys/windows"
)

func auditVaultSingleLink(file *os.File) bool {
	var info windows.ByHandleFileInformation
	err := windows.GetFileInformationByHandle(windows.Handle(file.Fd()), &info)
	return err == nil && info.NumberOfLinks == 1 && info.FileAttributes&windows.FILE_ATTRIBUTE_REPARSE_POINT == 0
}

func openAuditVaultExistingLock(root *os.Root) (*os.File, error) {
	return root.OpenFile(auditVaultLock, os.O_RDWR|windows.O_FILE_FLAG_OPEN_REPARSE_POINT, 0)
}

func tryAuditVaultLock(file *os.File) error {
	var region windows.Overlapped
	err := windows.LockFileEx(windows.Handle(file.Fd()), windows.LOCKFILE_EXCLUSIVE_LOCK|windows.LOCKFILE_FAIL_IMMEDIATELY, 0, 1, 0, &region)
	if errors.Is(err, windows.ERROR_LOCK_VIOLATION) {
		return errAuditRetentionBusy
	}
	if err != nil {
		return errAuditRetentionIncomplete
	}
	return nil
}
