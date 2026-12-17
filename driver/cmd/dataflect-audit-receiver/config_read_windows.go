package main

import (
	"os"
	"strings"

	"golang.org/x/sys/windows"
)

func validReceiverConfigFile(info os.FileInfo) bool {
	return info.Mode().IsRegular() && info.Size() <= maxReceiverConfigBytes
}

// Deployment relies on the ACLs of the operator-managed configuration storage.
func trustedReceiverConfigLocation(_ os.FileInfo) bool { return true }

func openReceiverConfigLeaf(root *os.Root, name string) (*os.File, error) {
	if strings.Contains(name, ":") {
		return nil, errReceiverConfigFile
	}
	file, err := root.OpenFile(name, os.O_RDONLY|windows.O_FILE_FLAG_OPEN_REPARSE_POINT, 0)
	if err != nil {
		return nil, err
	}
	handle := windows.Handle(file.Fd())
	kind, err := windows.GetFileType(handle)
	var info windows.ByHandleFileInformation
	if err != nil || kind != windows.FILE_TYPE_DISK || windows.GetFileInformationByHandle(handle, &info) != nil ||
		info.FileAttributes&windows.FILE_ATTRIBUTE_REPARSE_POINT != 0 {
		file.Close()
		return nil, errReceiverConfigFile
	}
	return file, nil
}
