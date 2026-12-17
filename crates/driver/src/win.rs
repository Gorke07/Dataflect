//! Windows support shared by the machine policy, recovery and the SSH transport (`database_policy_windows.go`,
//! `server_recovery_tools_windows.go`, `server_recovery_scratch_windows.go`, `ssh_bastion_windows.go`).
//!
//! Compiled for Windows and checked by compilation only: this code has not run on Windows. Every check that
//! cannot be made fails closed.

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Component, Path, PathBuf, Prefix};

use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, HLOCAL, LocalFree};
use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
use windows::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetSecurityDescriptorControl, GetTokenInformation, INHERIT_ONLY_ACE,
    IsWellKnownSid, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED, TOKEN_QUERY, TOKEN_USER, TokenUser, WinBuiltinAdministratorsSid,
    WinLocalSystemSid,
};
use windows::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_CREATION_DISPOSITION, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_FLAGS_AND_ATTRIBUTES, FILE_SHARE_MODE, GetDriveTypeW, GetFileInformationByHandle,
};
use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows::core::{GUID, PCWSTR};

/// `FILE_READ_ATTRIBUTES`.
pub(crate) const FILE_READ_ATTRIBUTES: u32 = 0x0080;
/// `FILE_LIST_DIRECTORY`.
pub(crate) const FILE_LIST_DIRECTORY: u32 = 0x0001;
/// `READ_CONTROL`.
pub(crate) const READ_CONTROL: u32 = 0x0002_0000;
/// `DELETE`.
pub(crate) const DELETE: u32 = 0x0001_0000;
/// `GENERIC_READ`.
pub(crate) const GENERIC_READ: u32 = 0x8000_0000;
/// `GENERIC_WRITE`.
pub(crate) const GENERIC_WRITE: u32 = 0x4000_0000;
pub(crate) const SHARE_READ: u32 = 0x1;
pub(crate) const SHARE_WRITE: u32 = 0x2;
pub(crate) const SHARE_DELETE: u32 = 0x4;
pub(crate) const OPEN_EXISTING: u32 = 3;
pub(crate) const CREATE_NEW: u32 = 1;
const DRIVE_FIXED: u32 = 3;
/// `S-1-5-80-…`: TrustedInstaller owns protected Windows directories on clean installations.
const TRUSTED_INSTALLER: &str = "S-1-5-80-956008885-3418522649-1831038044-1853292631-2271478464";

/// A path as a NUL-terminated wide string, or `None` when it holds a NUL.
pub(crate) fn wide(text: &OsStr) -> Option<Vec<u16>> {
    let mut units: Vec<u16> = text.encode_wide().collect();
    if units.contains(&0) {
        return None;
    }
    units.push(0);
    Some(units)
}

/// `windows.KnownFolderPath`.
pub(crate) fn known_folder(id: &GUID) -> Option<PathBuf> {
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{KF_FLAG_DEFAULT, SHGetKnownFolderPath};
    // SAFETY: the returned string is CoTaskMemAlloc'd, copied, then freed once.
    unsafe {
        let path = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
        let text = path.to_string();
        CoTaskMemFree(Some(path.0.cast()));
        text.ok().map(PathBuf::from)
    }
}

/// The drive letter of an absolute `X:\` path, also in its `\\?\X:\` form.
fn drive_letter(path: &Path) -> Option<u8> {
    match path.components().next()? {
        Component::Prefix(prefix) => match prefix.kind() {
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) if letter.is_ascii_alphabetic() => Some(letter),
            _ => None,
        },
        _ => None,
    }
}

/// Whether the drive of `letter` is a fixed disk.
fn fixed_drive(letter: u8) -> bool {
    let Some(root) = wide(OsStr::new(&format!("{}:\\", letter as char))) else { return false };
    // SAFETY: a NUL-terminated wide string.
    unsafe { GetDriveTypeW(PCWSTR(root.as_ptr())) == DRIVE_FIXED }
}

/// `recoveryWindowsFixedPath`: an absolute path on a fixed drive.
pub(crate) fn fixed_path(path: &Path) -> bool {
    path.is_absolute() && drive_letter(path).is_some_and(fixed_drive)
}

/// `openMachineDatabasePolicyFile`'s drive check: a drive letter of a fixed disk.
pub(crate) fn fixed_drive_of(path: &Path) -> bool {
    drive_letter(path).is_some_and(fixed_drive)
}

/// An open handle, closed when dropped.
pub(crate) struct Handle(pub(crate) HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: a handle this program opened and owns.
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

impl Handle {
    pub(crate) fn into_file(self) -> File {
        let handle = self.0;
        std::mem::forget(self);
        // SAFETY: an owned file handle, handed over to the file.
        unsafe { File::from_raw_handle(handle.0) }
    }
}

/// `CreateFile` without following reparse points.
pub(crate) fn create(path: &Path, access: u32, share: u32, disposition: u32, directory: bool) -> io::Result<Handle> {
    let name = wide(path.as_os_str()).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut flags = FILE_FLAG_OPEN_REPARSE_POINT.0;
    if directory {
        flags |= FILE_FLAG_BACKUP_SEMANTICS.0;
    }
    // SAFETY: a NUL-terminated wide path; the handle is owned by the result.
    let handle = unsafe {
        CreateFileW(PCWSTR(name.as_ptr()), access, FILE_SHARE_MODE(share), None, FILE_CREATION_DISPOSITION(disposition), FILE_FLAGS_AND_ATTRIBUTES(flags), None)
    }
    .map_err(|error| io::Error::from_raw_os_error(error.code().0 & 0xFFFF))?;
    Ok(Handle(handle))
}

/// `GetFileInformationByHandle`.
pub(crate) fn information(handle: HANDLE) -> Option<BY_HANDLE_FILE_INFORMATION> {
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: a live handle and a writable structure.
    unsafe { GetFileInformationByHandle(handle, &mut info) }.ok()?;
    Some(info)
}

/// Whether an opened object is no reparse point, is a directory exactly when `directory`, and, when `single`, a
/// file with one link.
pub(crate) fn plain(info: &BY_HANDLE_FILE_INFORMATION, directory: bool, single: bool) -> bool {
    info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0
        && (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0 != 0) == directory
        && (!single || directory || info.nNumberOfLinks == 1)
}

/// `openRecoveryWindowsObject` and `openWindowsScratchObject`: a plain object of the expected kind.
pub(crate) fn open(path: &Path, directory: bool, access: u32, share: u32, disposition: u32, single: bool) -> io::Result<Handle> {
    let handle = create(path, access | FILE_READ_ATTRIBUTES, share, disposition, directory)?;
    match information(handle.0) {
        Some(info) if plain(&info, directory, single) => Ok(handle),
        _ => Err(io::Error::from(io::ErrorKind::PermissionDenied)),
    }
}

/// A file's identity: its volume and index, as `os.SameFile` compares them.
pub(crate) fn identity(file: &File) -> Option<(u32, u32, u32)> {
    let info = information(HANDLE(file.as_raw_handle()))?;
    Some((info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow))
}

/// `machinePolicyWindowsAdministrator`: the Administrators group or LocalSystem.
pub(crate) fn administrator(sid: PSID) -> bool {
    // SAFETY: the callers pass SIDs of a live security descriptor or token.
    !sid.0.is_null() && unsafe { IsWellKnownSid(sid, WinBuiltinAdministratorsSid).as_bool() || IsWellKnownSid(sid, WinLocalSystemSid).as_bool() }
}

/// The `S-1-…` text of a SID.
pub(crate) fn sid_text(sid: PSID) -> Option<String> {
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::core::PWSTR;
    if sid.0.is_null() {
        return None;
    }
    let mut text = PWSTR::null();
    // SAFETY: a live SID; the string is LocalAlloc'd, copied and freed once.
    unsafe {
        ConvertSidToStringSidW(sid, &mut text).ok()?;
        let out = text.to_string().ok();
        LocalFree(Some(HLOCAL(text.0.cast())));
        out
    }
}

/// `recoveryAdministrator`: an administrator or TrustedInstaller.
pub(crate) fn recovery_administrator(sid: PSID) -> bool {
    administrator(sid) || sid_text(sid).is_some_and(|text| text == TRUSTED_INSTALLER)
}

/// The user this process runs as.
pub(crate) struct User {
    buffer: Vec<u64>,
}

impl User {
    /// `GetCurrentProcessToken().GetTokenUser()`.
    pub(crate) fn current() -> Option<Self> {
        let mut token = HANDLE::default();
        // SAFETY: the process pseudo-handle needs no closing; the token is closed by its `Handle`.
        unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) }.ok()?;
        let token = Handle(token);
        let mut length = 0u32;
        // SAFETY: asks for the size only.
        let _ = unsafe { GetTokenInformation(token.0, TokenUser, None, 0, &mut length) };
        let mut buffer = vec![0u64; (length as usize).div_ceil(8).max(1)];
        // SAFETY: a writable, aligned buffer of at least `length` bytes.
        unsafe { GetTokenInformation(token.0, TokenUser, Some(buffer.as_mut_ptr().cast()), length, &mut length) }.ok()?;
        Some(Self { buffer })
    }

    pub(crate) fn sid(&self) -> PSID {
        // SAFETY: the buffer holds a TOKEN_USER whose SID points into it.
        unsafe { (*self.buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    }

    /// Whether `sid` is this user.
    pub(crate) fn is(&self, sid: PSID) -> bool {
        // SAFETY: both SIDs are live.
        !sid.0.is_null() && unsafe { EqualSid(self.sid(), sid) }.is_ok()
    }

    pub(crate) fn text(&self) -> Option<String> {
        sid_text(self.sid())
    }
}

/// An object's owner and DACL (`GetSecurityInfo`), freed when dropped.
pub(crate) struct Descriptor {
    descriptor: PSECURITY_DESCRIPTOR,
    owner: PSID,
    dacl: *mut ACL,
}

impl Drop for Descriptor {
    fn drop(&mut self) {
        // SAFETY: allocated by GetSecurityInfo, freed once.
        unsafe {
            LocalFree(Some(HLOCAL(self.descriptor.0)));
        }
    }
}

impl Descriptor {
    pub(crate) fn of(handle: HANDLE) -> Option<Self> {
        let mut owner = PSID::default();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: a live handle; the result pointers stay valid until the descriptor is freed.
        let status = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                Some(&mut owner),
                None,
                Some(&mut dacl),
                None,
                Some(&mut descriptor),
            )
        };
        (status == ERROR_SUCCESS).then_some(Self { descriptor, owner, dacl })
    }

    /// Whether the DACL is protected from inheritance.
    pub(crate) fn protected(&self) -> bool {
        let mut control = 0u16;
        let mut revision = 0u32;
        // SAFETY: a live descriptor.
        unsafe { GetSecurityDescriptorControl(self.descriptor, &mut control, &mut revision) }.is_ok() && control & SE_DACL_PROTECTED.0 != 0
    }

    /// `checkRecoveryWindowsDescriptor` and `trustedMachinePolicyWindowsDescriptor`: an `allowed` owner, and no
    /// allowing ACE that grants a `forbidden` right to another SID. Inherit-only ACEs count only with `inherited`.
    pub(crate) fn trusted(&self, allowed: &dyn Fn(PSID) -> bool, forbidden: u32, inherited: bool) -> bool {
        if !allowed(self.owner) || self.dacl.is_null() {
            return false;
        }
        // SAFETY: a non-null ACL of the live descriptor.
        let count = unsafe { (*self.dacl).AceCount };
        for index in 0..u32::from(count) {
            let mut ace = std::ptr::null_mut();
            // SAFETY: the index is in range; GetAce points into the ACL.
            if unsafe { GetAce(self.dacl, index, &mut ace) }.is_err() || ace.is_null() {
                return false;
            }
            // SAFETY: every ACE starts with an ACE_HEADER.
            let header = unsafe { &*ace.cast::<ACE_HEADER>() };
            if !inherited && u32::from(header.AceFlags) & INHERIT_ONLY_ACE.0 != 0 {
                continue;
            }
            match header.AceType {
                // ACCESS_ALLOWED_ACE_TYPE.
                0 => {
                    if usize::from(header.AceSize) < std::mem::size_of::<ACCESS_ALLOWED_ACE>() {
                        return false;
                    }
                    // SAFETY: an allowing ACE, its SID inline at SidStart.
                    let entry = unsafe { &*ace.cast::<ACCESS_ALLOWED_ACE>() };
                    if entry.Mask & forbidden != 0 && !allowed(PSID(std::ptr::from_ref(&entry.SidStart).cast_mut().cast())) {
                        return false;
                    }
                }
                // ACCESS_DENIED_ACE_TYPE: denying grants nothing.
                1 => {}
                _ => return false,
            }
        }
        true
    }
}

/// The parent of a path, or itself at the root, as `filepath.Dir` walks.
pub(crate) fn parent(path: &Path) -> PathBuf {
    path.parent().map_or_else(|| path.to_path_buf(), Path::to_path_buf)
}

/// `CREATE_NO_WINDOW`.
pub(crate) const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn buffer_path(fill: impl Fn(&mut [u16]) -> u32) -> Option<PathBuf> {
    let mut buffer = vec![0u16; 1024];
    let length = fill(&mut buffer) as usize;
    if length == 0 || length >= buffer.len() {
        return None;
    }
    let path = PathBuf::from(String::from_utf16(&buffer[..length]).ok()?);
    path.is_absolute().then_some(path)
}

/// `windows.GetSystemDirectory`.
pub(crate) fn system_directory() -> Option<PathBuf> {
    // SAFETY: the buffer is writable for its length.
    buffer_path(|buffer| unsafe { windows::Win32::System::SystemInformation::GetSystemDirectoryW(Some(buffer)) })
}

/// `windows.GetSystemWindowsDirectory`.
pub(crate) fn windows_directory() -> Option<PathBuf> {
    // SAFETY: the buffer is writable for its length.
    buffer_path(|buffer| unsafe { windows::Win32::System::SystemInformation::GetSystemWindowsDirectoryW(Some(buffer)) })
}

/// `containSSHProcessTree`: this process joins a kill-on-close job once, so even a forced exit ends every child it
/// started (SSH and the recovery tools). The job's handle stays open for the life of the process.
pub(crate) fn contain_process_tree() -> Result<(), ()> {
    use std::sync::OnceLock;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    static JOINED: OnceLock<bool> = OnceLock::new();
    let joined = *JOINED.get_or_init(|| {
        // SAFETY: an unnamed job; on failure its handle is closed, on success it is kept open on purpose.
        unsafe {
            let Ok(job) = CreateJobObjectW(None, PCWSTR::null()) else { return false };
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let joined = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
            .and_then(|()| AssignProcessToJobObject(job, GetCurrentProcess()))
            .is_ok();
            if !joined {
                let _ = CloseHandle(job);
            }
            joined
        }
    });
    if joined { Ok(()) } else { Err(()) }
}

/// `FILE_WRITE_DATA`, `FILE_APPEND_DATA`, `FILE_WRITE_EA` and `FILE_WRITE_ATTRIBUTES`.
const OBJECT_WRITE: u32 = 0x0002 | 0x0004 | 0x0010 | 0x0100;
/// `GENERIC_WRITE`, `GENERIC_ALL`, `DELETE`, `WRITE_DAC`, `WRITE_OWNER` and `FILE_DELETE_CHILD`.
const REPLACE: u32 = GENERIC_WRITE | 0x1000_0000 | DELETE | 0x0004_0000 | 0x0008_0000 | 0x40;

/// `checkRecoveryWindowsACL`: owned by an `allowed` SID, and no one else may replace it, nor, unless
/// `parent_only`, write it.
pub(crate) fn recovery_acl(path: &Path, directory: bool, parent_only: bool, allowed: &dyn Fn(PSID) -> bool) -> bool {
    let Ok(handle) = open(path, directory, READ_CONTROL, SHARE_READ | SHARE_WRITE | SHARE_DELETE, OPEN_EXISTING, false) else { return false };
    let forbidden = if parent_only { REPLACE } else { REPLACE | OBJECT_WRITE };
    Descriptor::of(handle.0).is_some_and(|descriptor| descriptor.trusted(allowed, forbidden, false))
}

/// `protectedRecoveryWindowsAncestors`: every directory from the drive root down to `directory` is protected by
/// `allowed` SIDs; only `directory` itself is checked for writes.
pub(crate) fn protected_ancestors(directory: &Path, allowed: &dyn Fn(PSID) -> bool) -> bool {
    if !fixed_path(directory) {
        return false;
    }
    let mut paths = vec![directory.to_path_buf()];
    loop {
        let last = paths.last().cloned().unwrap_or_default();
        let next = parent(&last);
        if next == last {
            break;
        }
        paths.push(next);
    }
    let Some(root) = paths.last() else { return false };
    if open(root, true, 0, SHARE_READ | SHARE_WRITE | SHARE_DELETE, OPEN_EXISTING, false).is_err() {
        return false;
    }
    (0..paths.len() - 1).rev().all(|index| recovery_acl(&paths[index], true, index != 0, allowed))
}

/// `windows.CreateDirectory` with the security descriptor of `sddl`.
pub(crate) fn create_directory(path: &Path, sddl: &str) -> io::Result<()> {
    use windows::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
    use windows::Win32::Security::SECURITY_ATTRIBUTES;
    use windows::Win32::Storage::FileSystem::CreateDirectoryW;
    let name = wide(path.as_os_str()).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let text = wide(OsStr::new(sddl)).ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: NUL-terminated wide strings; the descriptor is LocalAlloc'd and freed once below.
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(text.as_ptr()), SDDL_REVISION_1, &mut descriptor, None)
            .map_err(|error| io::Error::from_raw_os_error(error.code().0 & 0xFFFF))?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: false.into(),
        };
        let made = CreateDirectoryW(PCWSTR(name.as_ptr()), Some(&attributes));
        LocalFree(Some(HLOCAL(descriptor.0)));
        made.map_err(|error| io::Error::from_raw_os_error(error.code().0 & 0xFFFF))
    }
}

/// `ERROR_ALREADY_EXISTS`.
pub(crate) const ALREADY_EXISTS: i32 = 183;

/// `markRecoveryScratchForDeletion`: the object goes once its last handle closes.
pub(crate) fn mark_for_deletion(handle: HANDLE) -> bool {
    use windows::Win32::Storage::FileSystem::{FileDispositionInfo, SetFileInformationByHandle};
    // FILE_DISPOSITION_INFO.DeleteFile.
    let value = 1u8;
    // SAFETY: a live handle opened with DELETE access, and a one-byte FILE_DISPOSITION_INFO.
    unsafe { SetFileInformationByHandle(handle, FileDispositionInfo, std::ptr::from_ref(&value).cast(), 1) }.is_ok()
}

/// Random bytes from the system's generator.
pub(crate) fn random(buffer: &mut [u8]) -> bool {
    use windows::Win32::Security::Cryptography::{BCRYPT_USE_SYSTEM_PREFERRED_RNG, BCryptGenRandom};
    // SAFETY: a writable buffer; no algorithm handle with the system-preferred flag.
    unsafe { BCryptGenRandom(None, buffer, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }.is_ok()
}

/// `windowsRecoveryToolLocations`: `parts` under each Program Files folder on a fixed drive, without repeats.
pub(crate) fn program_files(parts: &[&str]) -> Vec<PathBuf> {
    use windows::Win32::UI::Shell::{FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX64, FOLDERID_ProgramFilesX86};
    let mut folders: Vec<PathBuf> = Vec::new();
    for id in [&FOLDERID_ProgramFilesX64, &FOLDERID_ProgramFiles, &FOLDERID_ProgramFilesX86] {
        let Some(path) = known_folder(id).filter(|path| fixed_path(path)) else { continue };
        let candidate = parts.iter().fold(path, |path, part| path.join(part));
        let text = candidate.to_string_lossy().to_lowercase();
        if !folders.iter().any(|folder| folder.to_string_lossy().to_lowercase() == text) {
            folders.push(candidate);
        }
    }
    folders
}

/// Whether a path ends in `.exe`, in any case.
pub(crate) fn exe(path: &Path) -> bool {
    path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("exe"))
}

/// `executablePostgresTool` on Windows: an `.exe` in directories, and itself, that only administrators and
/// TrustedInstaller may change.
pub(crate) fn trusted_tool(path: &Path) -> bool {
    exe(path) && protected_ancestors(&parent(path), &recovery_administrator) && recovery_acl(path, false, false, &recovery_administrator)
}
