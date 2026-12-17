package main

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
	"unsafe"

	"golang.org/x/sys/windows"
)

func windowsSystemDatabasePolicy() string {
	directory, err := windows.KnownFolderPath(windows.FOLDERID_ProgramData, 0)
	if err != nil || !filepath.IsAbs(directory) {
		return ""
	}
	return filepath.Join(directory, "Dataflect", "database-policy.json")
}

func openDatabasePolicyFile(path string) (*os.File, error) {
	name, err := windows.UTF16PtrFromString(path)
	if err != nil {
		return nil, err
	}
	handle, err := windows.CreateFile(name, windows.GENERIC_READ,
		windows.FILE_SHARE_READ|windows.FILE_SHARE_WRITE|windows.FILE_SHARE_DELETE, nil, windows.OPEN_EXISTING,
		windows.FILE_FLAG_OPEN_REPARSE_POINT, 0)
	if err != nil {
		return nil, err
	}
	var info windows.ByHandleFileInformation
	if err := windows.GetFileInformationByHandle(handle, &info); err != nil || info.FileAttributes&windows.FILE_ATTRIBUTE_REPARSE_POINT != 0 {
		_ = windows.CloseHandle(handle)
		return nil, errDatabasePolicyDenied
	}
	return os.NewFile(uintptr(handle), path), nil
}

func openMachineDatabasePolicyFile(path string) (*os.File, error) {
	drive := strings.TrimPrefix(filepath.VolumeName(path), `\\?\`)
	if len(drive) != 2 || drive[1] != ':' || !machinePolicyWindowsDriveLetter(drive[0]) {
		return nil, errDatabasePolicyDenied
	}
	root, err := windows.UTF16PtrFromString(drive + `\`)
	if err != nil || windows.GetDriveType(root) != windows.DRIVE_FIXED {
		return nil, errDatabasePolicyDenied
	}
	directory := filepath.Dir(path)
	var ancestors []string
	for parent := filepath.Dir(directory); ; parent = filepath.Dir(parent) {
		ancestors = append(ancestors, parent)
		if filepath.Dir(parent) == parent {
			break
		}
	}
	// Check from the drive root downward, retaining each directory handle
	// so an administrator cannot replace it while we open its descendants.
	for index := len(ancestors) - 1; index >= 0; index-- {
		scope := machinePolicyParent
		if index == len(ancestors)-1 {
			scope = machinePolicyDriveRoot
		}
		ancestor, err := openMachinePolicyWindowsObject(ancestors[index], scope)
		if err != nil {
			return nil, err
		}
		defer ancestor.Close()
	}
	dataflect, err := openMachinePolicyWindowsObject(directory, machinePolicyDirectory)
	if errors.Is(err, os.ErrNotExist) {
		return nil, nil
	}
	if err != nil {
		return nil, err
	}
	defer dataflect.Close()
	file, err := openMachinePolicyWindowsObject(path, machinePolicyFile)
	if errors.Is(err, os.ErrNotExist) {
		return nil, nil
	}
	return file, err
}

func machinePolicyWindowsDriveLetter(char byte) bool {
	return char >= 'a' && char <= 'z' || char >= 'A' && char <= 'Z'
}

type machinePolicyWindowsScope byte

const (
	machinePolicyDriveRoot machinePolicyWindowsScope = iota
	machinePolicyParent
	machinePolicyDirectory
	machinePolicyFile
)

func openMachinePolicyWindowsObject(path string, scope machinePolicyWindowsScope) (*os.File, error) {
	name, err := windows.UTF16PtrFromString(path)
	if err != nil {
		return nil, err
	}
	flags := uint32(windows.FILE_FLAG_OPEN_REPARSE_POINT)
	access := uint32(windows.GENERIC_READ)
	directory := scope != machinePolicyFile
	if directory {
		flags |= windows.FILE_FLAG_BACKUP_SEMANTICS
		// Listing access makes the directory handle participate in delete-sharing checks.
		access = windows.FILE_LIST_DIRECTORY | windows.FILE_READ_ATTRIBUTES | windows.READ_CONTROL
		if scope == machinePolicyDriveRoot {
			access = windows.FILE_READ_ATTRIBUTES
		}
	}
	// Hold parent handles without delete sharing while the descendant is
	// opened. The file's identity is also checked after the content read.
	handle, err := windows.CreateFile(name, access, windows.FILE_SHARE_READ|windows.FILE_SHARE_WRITE, nil, windows.OPEN_EXISTING, flags, 0)
	if err != nil {
		return nil, err
	}
	var info windows.ByHandleFileInformation
	if err := windows.GetFileInformationByHandle(handle, &info); err != nil ||
		info.FileAttributes&windows.FILE_ATTRIBUTE_REPARSE_POINT != 0 ||
		(info.FileAttributes&windows.FILE_ATTRIBUTE_DIRECTORY != 0) != directory ||
		(scope != machinePolicyDriveRoot && !trustedMachinePolicyWindowsACL(handle, scope == machinePolicyParent)) {
		_ = windows.CloseHandle(handle)
		return nil, errDatabasePolicyDenied
	}
	return os.NewFile(uintptr(handle), path), nil
}

func trustedMachinePolicyWindowsACL(handle windows.Handle, parentOnly bool) bool {
	descriptor, err := windows.GetSecurityInfo(handle, windows.SE_FILE_OBJECT, windows.OWNER_SECURITY_INFORMATION|windows.DACL_SECURITY_INFORMATION)
	return err == nil && trustedMachinePolicyWindowsDescriptor(descriptor, parentOnly)
}

func trustedMachinePolicyWindowsDescriptor(descriptor *windows.SECURITY_DESCRIPTOR, parentOnly bool) bool {
	if descriptor == nil {
		return false
	}
	owner, _, err := descriptor.Owner()
	if err != nil || !machinePolicyWindowsAdministrator(owner) {
		return false
	}
	dacl, _, err := descriptor.DACL()
	if err != nil || dacl == nil {
		return false
	}
	// Mirror the installer. ProgramData can allow unrelated child creation
	// but cannot grant users rights that remove or replace Dataflect.
	forbidden := windows.ACCESS_MASK(0x500d0040)
	if !parentOnly {
		forbidden |= 0x116
	}
	for index := uint32(0); index < uint32(dacl.AceCount); index++ {
		var ace *windows.ACCESS_ALLOWED_ACE
		if err := windows.GetAce(dacl, index, &ace); err != nil || ace == nil {
			return false
		}
		if ace.Header.AceFlags&windows.INHERIT_ONLY_ACE != 0 {
			continue
		}
		switch ace.Header.AceType {
		case windows.ACCESS_ALLOWED_ACE_TYPE:
			if uintptr(ace.Header.AceSize) < unsafe.Sizeof(windows.ACCESS_ALLOWED_ACE{}) {
				return false
			}
			// Windows stores the variable-length SID inline at SidStart.
			if ace.Mask&forbidden != 0 && !machinePolicyWindowsAdministrator((*windows.SID)(unsafe.Pointer(&ace.SidStart))) {
				return false
			}
		case windows.ACCESS_DENIED_ACE_TYPE:
		default:
			return false
		}
	}
	return true
}

func machinePolicyWindowsAdministrator(sid *windows.SID) bool {
	return sid != nil && (sid.IsWellKnown(windows.WinBuiltinAdministratorsSid) || sid.IsWellKnown(windows.WinLocalSystemSid))
}
