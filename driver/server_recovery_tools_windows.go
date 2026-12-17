package main

import (
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"syscall"
	"unsafe"

	"golang.org/x/sys/windows"
)

const recoveryRequiresExplicitCA = true

// TrustedInstaller owns protected Windows directories on clean installations.
const recoveryTrustedInstaller = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464"

func recoveryAdministrator(sid *windows.SID) bool {
	return machinePolicyWindowsAdministrator(sid) || sid != nil && sid.String() == recoveryTrustedInstaller
}

func windowsRecoveryToolLocations(parts ...string) []string {
	var folders []string
	for _, id := range []*windows.KNOWNFOLDERID{
		windows.FOLDERID_ProgramFilesX64, windows.FOLDERID_ProgramFiles, windows.FOLDERID_ProgramFilesX86,
	} {
		path, err := windows.KnownFolderPath(id, 0)
		if err != nil || !recoveryWindowsFixedPath(path) {
			continue
		}
		candidate := filepath.Join(path, filepath.Join(parts...))
		if !slices.ContainsFunc(folders, func(folder string) bool { return strings.EqualFold(folder, candidate) }) {
			folders = append(folders, candidate)
		}
	}
	return folders
}

func recoveryToolPath(directory, tool string) string {
	return filepath.Join(directory, tool+".exe")
}

func executablePostgresTool(path string) bool {
	if !strings.EqualFold(filepath.Ext(path), ".exe") || !protectedRecoveryWindowsAncestors(filepath.Dir(path), recoveryAdministrator) {
		return false
	}
	return checkRecoveryWindowsACL(path, false, false, recoveryAdministrator)
}

func configureRecoveryUtilityPlatform(command *exec.Cmd) {
	if !filepath.IsAbs(command.Args[0]) || !strings.EqualFold(filepath.Ext(command.Args[0]), ".exe") {
		command.Err = errPostgresToolsUnavailable
		return
	}
	systemRoot, err := windows.GetSystemWindowsDirectory()
	systemDir, systemDirErr := windows.GetSystemDirectory()
	if err != nil || systemDirErr != nil || !recoveryWindowsFixedPath(systemRoot) || !recoveryWindowsFixedPath(systemDir) {
		command.Err = errPostgresToolsUnavailable
		return
	}
	// A cancelled app operation can forcibly terminate the Windows companion.
	// Join its kill-on-close job before any vendor process can start, just
	// as the SSH transport does, so a restore cannot outlive the companion.
	if err := containSSHProcessTree(); err != nil {
		command.Err = errPostgresToolsUnavailable
		return
	}
	// The search directories are trusted installations and OS directories.
	// The working directory must not be changed to a user-writable folder.
	command.Env = append(command.Env, "SystemRoot="+systemRoot, "WINDIR="+systemRoot,
		"PATH="+strings.Join([]string{command.Dir, systemDir, systemRoot}, string(filepath.ListSeparator)))
	command.SysProcAttr = &syscall.SysProcAttr{HideWindow: true, CreationFlags: windows.CREATE_NO_WINDOW}
}

func setRecoveryUtilityScratch(command *exec.Cmd, scratch string) {
	command.Env = append(command.Env, "APPDATA="+scratch, "USERPROFILE="+scratch,
		"LOCALAPPDATA="+scratch, "TEMP="+scratch, "TMP="+scratch)
}

func recoveryWindowsFixedPath(path string) bool {
	drive := strings.TrimPrefix(filepath.VolumeName(path), `\\?\`)
	if !filepath.IsAbs(path) || len(drive) != 2 || drive[1] != ':' || !machinePolicyWindowsDriveLetter(drive[0]) {
		return false
	}
	root, err := windows.UTF16PtrFromString(drive + `\`)
	return err == nil && windows.GetDriveType(root) == windows.DRIVE_FIXED
}

func protectedRecoveryWindowsAncestors(directory string, allowed func(*windows.SID) bool) bool {
	if !recoveryWindowsFixedPath(directory) {
		return false
	}
	var paths []string
	for path := directory; ; path = filepath.Dir(path) {
		paths = append(paths, path)
		if filepath.Dir(path) == path {
			break
		}
	}
	root, err := openRecoveryWindowsObject(paths[len(paths)-1], true, 0)
	if err != nil {
		return false
	}
	windows.CloseHandle(root)
	for i := len(paths) - 2; i >= 0; i-- {
		if !checkRecoveryWindowsACL(paths[i], true, i != 0, allowed) {
			return false
		}
	}
	return true
}

func checkRecoveryWindowsACL(path string, directory, parentOnly bool, allowed func(*windows.SID) bool) bool {
	handle, err := openRecoveryWindowsObject(path, directory, windows.READ_CONTROL)
	if err != nil {
		return false
	}
	defer windows.CloseHandle(handle)
	sd, err := windows.GetSecurityInfo(handle, windows.SE_FILE_OBJECT, windows.OWNER_SECURITY_INFORMATION|windows.DACL_SECURITY_INFORMATION)
	if err != nil {
		return false
	}
	forbidden := windows.ACCESS_MASK(windows.GENERIC_WRITE | windows.GENERIC_ALL |
		windows.DELETE | windows.WRITE_DAC | windows.WRITE_OWNER | 0x40) // FILE_DELETE_CHILD.
	if !parentOnly {
		forbidden |= windows.FILE_WRITE_DATA | windows.FILE_APPEND_DATA | windows.FILE_WRITE_EA | windows.FILE_WRITE_ATTRIBUTES
	}
	return checkRecoveryWindowsDescriptor(sd, allowed, forbidden, false)
}

func checkRecoveryWindowsDescriptor(sd *windows.SECURITY_DESCRIPTOR, allowed func(*windows.SID) bool, forbidden windows.ACCESS_MASK, inherited bool) bool {
	owner, _, err := sd.Owner()
	if err != nil || !allowed(owner) {
		return false
	}
	dacl, _, err := sd.DACL()
	if err != nil || dacl == nil {
		return false
	}
	for i := uint32(0); i < uint32(dacl.AceCount); i++ {
		var ace *windows.ACCESS_ALLOWED_ACE
		if err := windows.GetAce(dacl, i, &ace); err != nil || ace == nil {
			return false
		}
		if !inherited && ace.Header.AceFlags&windows.INHERIT_ONLY_ACE != 0 {
			continue
		}
		switch ace.Header.AceType {
		case windows.ACCESS_DENIED_ACE_TYPE:
		case windows.ACCESS_ALLOWED_ACE_TYPE:
			if uintptr(ace.Header.AceSize) < unsafe.Sizeof(windows.ACCESS_ALLOWED_ACE{}) ||
				ace.Mask&forbidden != 0 && !allowed((*windows.SID)(unsafe.Pointer(&ace.SidStart))) {
				return false
			}
		default:
			return false
		}
	}
	return true
}

func openRecoveryWindowsObject(path string, directory bool, access uint32) (windows.Handle, error) {
	name, err := windows.UTF16PtrFromString(path)
	if err != nil {
		return 0, err
	}
	flags := uint32(windows.FILE_FLAG_OPEN_REPARSE_POINT)
	if directory {
		flags |= windows.FILE_FLAG_BACKUP_SEMANTICS
	}
	handle, err := windows.CreateFile(name, access|windows.FILE_READ_ATTRIBUTES, windows.FILE_SHARE_READ|windows.FILE_SHARE_WRITE|windows.FILE_SHARE_DELETE,
		nil, windows.OPEN_EXISTING, flags, 0)
	if err != nil {
		return 0, err
	}
	var info windows.ByHandleFileInformation
	if err := windows.GetFileInformationByHandle(handle, &info); err != nil ||
		info.FileAttributes&windows.FILE_ATTRIBUTE_REPARSE_POINT != 0 ||
		(info.FileAttributes&windows.FILE_ATTRIBUTE_DIRECTORY != 0) != directory {
		windows.CloseHandle(handle)
		return 0, errPostgresToolsUnavailable
	}
	return handle, nil
}
