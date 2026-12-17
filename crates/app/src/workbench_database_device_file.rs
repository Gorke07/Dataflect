//! Read bounded device documents from administrator-owned paths.

use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::path::Path;
use std::time::SystemTime;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Unavailable;

/// Verify the machine directory even when the policy file is absent.
pub(super) fn read(path: &Path, max_bytes: u64) -> Result<Option<Vec<u8>>, Unavailable> {
    read_stable(max_bytes, || open_machine(path, max_bytes))
}

/// Supplemental policy may live in a user directory, with a stable regular file at its leaf.
pub(super) fn read_supplemental(path: &Path, max_bytes: u64) -> Result<Option<Vec<u8>>, Unavailable> {
    read_stable(max_bytes, || open_supplemental(path, max_bytes))
}

struct Opened {
    file: File,
    _parents: Vec<File>,
}

fn read_stable(max_bytes: u64, mut open: impl FnMut() -> Result<Option<Opened>, Unavailable>) -> Result<Option<Vec<u8>>, Unavailable> {
    let Some(opened) = open()? else {
        // A new policy appearing during the lookup cannot authorize an unmanaged operation.
        return if open()?.is_none() { Ok(None) } else { Err(Unavailable) };
    };
    let initial = stamp(&opened.file, max_bytes)?;
    let mut content = Vec::with_capacity(initial.len as usize);
    (&opened.file).take(max_bytes.saturating_add(1)).read_to_end(&mut content).map_err(|_| Unavailable)?;
    if content.len() as u64 != initial.len || stamp(&opened.file, max_bytes)? != initial {
        return Err(Unavailable);
    }
    // Atomic publication leaves old handles readable after a replacement.
    // Verify that the live name still refers to the document we read.
    let current = open()?.ok_or(Unavailable)?;
    if stamp(&current.file, max_bytes)? != initial {
        return Err(Unavailable);
    }
    Ok(Some(content))
}

fn optional<T>(result: io::Result<T>) -> Result<Option<T>, Unavailable> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(Unavailable),
    }
}

fn open_supplemental(path: &Path, max_bytes: u64) -> Result<Option<Opened>, Unavailable> {
    let Some(metadata) = optional(path.symlink_metadata())? else { return Ok(None) };
    check_file(&metadata, max_bytes)?;
    let file = open_protected(path, false).map_err(|_| Unavailable)?;
    Ok(Some(Opened { file, _parents: Vec::new() }))
}

fn machine_file(file: File, parents: Vec<File>, max_bytes: u64) -> Result<Option<Opened>, Unavailable> {
    let metadata = file.metadata().map_err(|_| Unavailable)?;
    check_file(&metadata, max_bytes)?;
    check_permissions(&file, &metadata, false)?;
    Ok(Some(Opened { file, _parents: parents }))
}

#[derive(Debug, Eq, PartialEq)]
struct Stamp {
    len: u64,
    modified: SystemTime,
    identity: FileIdentity,
}

fn stamp(file: &File, max_bytes: u64) -> Result<Stamp, Unavailable> {
    let metadata = file.metadata().map_err(|_| Unavailable)?;
    check_file(&metadata, max_bytes)?;
    Ok(Stamp { len: metadata.len(), modified: metadata.modified().map_err(|_| Unavailable)?, identity: file_identity(file, &metadata)? })
}

#[cfg(unix)]
#[derive(Debug, Eq, PartialEq)]
struct FileIdentity {
    device: u64,
    inode: u64,
    changed: (i64, i64),
}

#[cfg(unix)]
fn file_identity(_: &File, metadata: &Metadata) -> Result<FileIdentity, Unavailable> {
    use std::os::unix::fs::MetadataExt as _;
    Ok(FileIdentity { device: metadata.dev(), inode: metadata.ino(), changed: (metadata.ctime(), metadata.ctime_nsec()) })
}

#[cfg(windows)]
#[derive(Debug, Eq, PartialEq)]
struct FileIdentity {
    volume: u64,
    id: [u8; 16],
    changed: i64,
}

#[cfg(windows)]
fn file_identity(file: &File, _: &Metadata) -> Result<FileIdentity, Unavailable> {
    use std::os::windows::io::AsRawHandle as _;
    use std::{mem::size_of, ptr};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{FILE_BASIC_INFO, FILE_ID_INFO, FileBasicInfo, FileIdInfo, GetFileInformationByHandleEx};

    let handle = HANDLE(file.as_raw_handle());
    let mut identity = FILE_ID_INFO::default();
    let mut basic = FILE_BASIC_INFO::default();
    // SAFETY: file owns the live handle and each information class matches its writable buffer.
    unsafe {
        GetFileInformationByHandleEx(handle, FileIdInfo, ptr::from_mut(&mut identity).cast(), size_of::<FILE_ID_INFO>() as u32)
            .and_then(|()| GetFileInformationByHandleEx(handle, FileBasicInfo, ptr::from_mut(&mut basic).cast(), size_of::<FILE_BASIC_INFO>() as u32))
    }
    .map_err(|_| Unavailable)?;
    Ok(FileIdentity { volume: identity.VolumeSerialNumber, id: identity.FileId.Identifier, changed: basic.ChangeTime })
}

fn check_file(meta: &Metadata, max_bytes: u64) -> Result<(), Unavailable> {
    if !meta.is_file() || meta.len() > max_bytes || is_reparse_point(meta) {
        return Err(Unavailable);
    }
    Ok(())
}

#[cfg(unix)]
fn open_machine(path: &Path, max_bytes: u64) -> Result<Option<Opened>, Unavailable> {
    use std::path::Component;

    let directory = path.parent().ok_or(Unavailable)?;
    let mut ancestors = directory.parent().ok_or(Unavailable)?.components();
    if ancestors.next() != Some(Component::RootDir) {
        return Err(Unavailable);
    }
    let root = open_protected(Path::new("/"), true).map_err(|_| Unavailable)?;
    let mut parents = vec![check_directory(root, false)?];
    for component in ancestors {
        let Component::Normal(name) = component else { return Err(Unavailable) };
        let file = open_at(parents.last().ok_or(Unavailable)?, name, true).map_err(|_| Unavailable)?;
        parents.push(check_directory(file, false)?);
    }
    let Some(product) = optional(open_at(parents.last().ok_or(Unavailable)?, directory.file_name().ok_or(Unavailable)?, true))? else {
        return Ok(None);
    };
    parents.push(check_directory(product, false)?);
    let Some(file) = optional(open_at(parents.last().ok_or(Unavailable)?, path.file_name().ok_or(Unavailable)?, false))? else { return Ok(None) };
    machine_file(file, parents, max_bytes)
}

#[cfg(unix)]
fn open_at(parent: &File, name: &std::ffi::OsStr, directory: bool) -> io::Result<File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    use std::os::unix::ffi::OsStrExt as _;

    let name = CString::new(name.as_bytes())?;
    let flags = libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK | if directory { libc::O_DIRECTORY } else { 0 };
    // SAFETY: parent is a live descriptor and name is a terminated path component.
    let fd = unsafe { libc::openat(parent.as_raw_fd(), name.as_ptr(), flags) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful openat returns a newly owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(windows)]
fn open_machine(path: &Path, max_bytes: u64) -> Result<Option<Opened>, Unavailable> {
    use std::os::windows::ffi::OsStrExt as _;
    use std::path::{Component, Prefix};
    use windows::Win32::Storage::FileSystem::GetDriveTypeW;
    use windows::core::PCWSTR;

    let directory = path.parent().ok_or(Unavailable)?;
    let parent = directory.parent().ok_or(Unavailable)?;
    if !parent.is_absolute()
        || !matches!(parent.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        || path.components().any(|component| component == Component::ParentDir)
    {
        return Err(Unavailable);
    }
    let ancestors = parent.ancestors().collect::<Vec<_>>();
    let (root, directories) = ancestors.split_last().ok_or(Unavailable)?;
    let drive: Vec<u16> = root.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    const DRIVE_FIXED: u32 = 3;
    // SAFETY: drive contains the absolute root and its terminating NUL.
    if unsafe { GetDriveTypeW(PCWSTR(drive.as_ptr())) } != DRIVE_FIXED {
        return Err(Unavailable);
    }
    let mut parents = vec![directory_metadata(open_protected(root, true).map_err(|_| Unavailable)?)?.0];
    // ProgramData can allow unrelated child creation. It and each intermediate
    // directory must prevent users from replacing the protected next directory.
    for directory in directories.iter().rev() {
        parents.push(check_directory(open_protected(directory, true).map_err(|_| Unavailable)?, true)?);
    }
    let Some(product) = optional(open_protected(directory, true))? else { return Ok(None) };
    parents.push(check_directory(product, false)?);
    let Some(file) = optional(open_protected(path, false))? else { return Ok(None) };
    machine_file(file, parents, max_bytes)
}

fn directory_metadata(directory: File) -> Result<(File, Metadata), Unavailable> {
    let meta = directory.metadata().map_err(|_| Unavailable)?;
    if !meta.is_dir() || is_reparse_point(&meta) {
        return Err(Unavailable);
    }
    Ok((directory, meta))
}

fn check_directory(directory: File, parent_only: bool) -> Result<File, Unavailable> {
    let (directory, meta) = directory_metadata(directory)?;
    check_permissions(&directory, &meta, parent_only)?;
    Ok(directory)
}

fn open_protected(path: &Path, directory: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | if directory { libc::O_DIRECTORY } else { 0 });
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        const OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const BACKUP_SEMANTICS: u32 = 0x0200_0000;
        options.custom_flags(OPEN_REPARSE_POINT | if directory { BACKUP_SEMANTICS } else { 0 });
        if directory {
            // Keep the checked directories at their names while the leaf is open.
            const FILE_SHARE_READ_WRITE: u32 = 3;
            options.share_mode(FILE_SHARE_READ_WRITE);
        }
    }
    options.open(path)
}

fn is_reparse_point(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    meta.file_type().is_symlink()
}

#[cfg(unix)]
fn check_permissions(_file: &File, meta: &Metadata, _: bool) -> Result<(), Unavailable> {
    use std::os::unix::fs::MetadataExt as _;
    if meta.uid() != 0 || meta.mode() & 0o022 != 0 {
        return Err(Unavailable);
    }
    #[cfg(target_os = "macos")]
    mac_acl::deny_extended_grants(_file)?;
    Ok(())
}

#[cfg(target_os = "macos")]
mod mac_acl {
    use std::ffi::c_void;
    use std::os::fd::AsRawFd as _;
    use std::ptr::{self, NonNull};

    use super::{File, Unavailable, io};

    unsafe extern "C" {
        fn acl_get_fd_np(fd: libc::c_int, kind: libc::c_uint) -> *mut c_void;
        fn acl_get_entry(acl: *mut c_void, entry_id: libc::c_int, entry: *mut *mut c_void) -> libc::c_int;
        fn acl_get_tag_type(entry: *mut c_void, tag: *mut libc::c_uint) -> libc::c_int;
        fn acl_free(acl: *mut c_void) -> libc::c_int;
    }

    struct Acl(NonNull<c_void>);

    impl Drop for Acl {
        fn drop(&mut self) {
            // SAFETY: acl_get_fd_np returned this owned ACL.
            unsafe { acl_free(self.0.as_ptr()) };
        }
    }

    pub(super) fn deny_extended_grants(file: &File) -> Result<(), Unavailable> {
        const ACL_TYPE_EXTENDED: libc::c_uint = 0x100;
        const ACL_EXTENDED_DENY: libc::c_uint = 2;
        const ACL_FIRST_ENTRY: libc::c_int = 0;
        const ACL_NEXT_ENTRY: libc::c_int = -1;
        // SAFETY: file owns the valid descriptor for the duration of the call.
        let Some(acl) = NonNull::new(unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) }).map(Acl) else {
            return match io::Error::last_os_error().raw_os_error() {
                Some(libc::ENOENT) => Ok(()),
                _ => Err(Unavailable),
            };
        };
        let mut index = ACL_FIRST_ENTRY;
        loop {
            let mut entry = ptr::null_mut();
            // SAFETY: acl is live and entry points to writable storage.
            if unsafe { acl_get_entry(acl.0.as_ptr(), index, &mut entry) } != 0 {
                return match io::Error::last_os_error().raw_os_error() {
                    Some(libc::EINVAL) => Ok(()), // No entry remains in the valid system ACL.
                    _ => Err(Unavailable),
                };
            }
            let mut tag = 0;
            // SAFETY: acl_get_entry returned a borrowed entry owned by the live ACL.
            if entry.is_null() || unsafe { acl_get_tag_type(entry, &mut tag) } != 0 || tag != ACL_EXTENDED_DENY {
                return Err(Unavailable);
            }
            index = ACL_NEXT_ENTRY;
        }
    }
}

#[cfg(windows)]
fn check_permissions(file: &File, _: &Metadata, parent_only: bool) -> Result<(), Unavailable> {
    use std::os::windows::io::AsRawHandle as _;
    use std::ptr;
    use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE, HLOCAL, LocalFree};
    use windows::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
    use windows::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, GetAce, INHERIT_ONLY_ACE, IsWellKnownSid, OWNER_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, PSID, WinBuiltinAdministratorsSid, WinLocalSystemSid,
    };

    fn administrator(sid: PSID) -> bool {
        // SAFETY: the callers provide SIDs in a live Windows security descriptor.
        !sid.0.is_null() && unsafe { IsWellKnownSid(sid, WinBuiltinAdministratorsSid).as_bool() || IsWellKnownSid(sid, WinLocalSystemSid).as_bool() }
    }

    let mut owner = PSID::default();
    let mut dacl: *mut ACL = ptr::null_mut();
    let mut descriptor = PSECURITY_DESCRIPTOR::default();
    // SAFETY: the handle is owned by file and the result pointers remain valid
    // until descriptor is freed below.
    let status = unsafe {
        GetSecurityInfo(
            HANDLE(file.as_raw_handle()),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            Some(&mut owner),
            None,
            Some(&mut dacl),
            None,
            Some(&mut descriptor),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(Unavailable);
    }
    let result = (|| {
        if dacl.is_null() || !administrator(owner) {
            return Err(Unavailable);
        }
        // Include generic write/all, owner/security changes, delete-child,
        // and the applicable object data write flags.
        const REPLACE_MASK: u32 = 0x500d_0040;
        const WRITE_DATA_MASK: u32 = 0x0000_0116;
        let forbidden = if parent_only { REPLACE_MASK } else { REPLACE_MASK | WRITE_DATA_MASK };
        // SAFETY: GetSecurityInfo returned a non-null ACL in the live descriptor.
        for index in 0..u32::from(unsafe { (*dacl).AceCount }) {
            let mut ace = ptr::null_mut();
            // SAFETY: index is in range and GetAce writes a pointer into dacl.
            unsafe { GetAce(dacl, index, &mut ace) }.map_err(|_| Unavailable)?;
            if ace.is_null() {
                return Err(Unavailable);
            }
            // SAFETY: every ACE has an ACE_HEADER prefix.
            let header = unsafe { &*ace.cast::<ACE_HEADER>() };
            if u32::from(header.AceFlags) & INHERIT_ONLY_ACE.0 != 0 {
                continue;
            }
            match header.AceType {
                0 => {
                    if usize::from(header.AceSize) < std::mem::size_of::<ACCESS_ALLOWED_ACE>() {
                        return Err(Unavailable);
                    }
                    // SAFETY: type 0 specifies ACCESS_ALLOWED_ACE, with the SID
                    // at SidStart and owned by the live security descriptor.
                    let allowed = unsafe { &*ace.cast::<ACCESS_ALLOWED_ACE>() };
                    if allowed.Mask & forbidden != 0 && !administrator(PSID(ptr::from_ref(&allowed.SidStart).cast_mut().cast())) {
                        return Err(Unavailable);
                    }
                }
                1 => {} // Access denied ACEs cannot grant write access.
                _ => return Err(Unavailable),
            }
        }
        Ok(())
    })();
    // SAFETY: Windows allocated descriptor for GetSecurityInfo.
    unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
    result
}

#[cfg(test)]
mod stability_tests {
    use super::*;
    use std::fs::{self, FileTimes};
    use std::time::Duration;

    #[test]
    fn managed_document_rejects_replacement_even_with_identical_bytes_and_mtime() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("current.json");
        let replacement = scratch.path().join("next.json");
        let retired = scratch.path().join("retired.json");
        let timestamp = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        for candidate in [&path, &replacement] {
            fs::write(candidate, b"{}").unwrap();
            OpenOptions::new().write(true).open(candidate).unwrap().set_times(FileTimes::new().set_modified(timestamp)).unwrap();
        }
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), fs::metadata(&replacement).unwrap().modified().unwrap());

        let mut opened = false;
        let result = read_stable(1024, || {
            if opened {
                fs::rename(&path, &retired).unwrap();
                fs::rename(&replacement, &path).unwrap();
            }
            opened = true;
            open_supplemental(&path, 1024)
        });
        assert_eq!(result, Err(Unavailable));
        assert_eq!(read_supplemental(&path, 1024), Ok(Some(b"{}".to_vec())));
    }

    #[test]
    fn managed_document_rejects_disappearance_before_final_validation() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("current.json");
        fs::write(&path, b"{}").unwrap();
        let mut opened = false;
        let result = read_stable(1024, || {
            if opened {
                fs::remove_file(&path).unwrap();
            }
            opened = true;
            open_supplemental(&path, 1024)
        });
        assert_eq!(result, Err(Unavailable));
        assert_eq!(read_supplemental(&path, 1024), Ok(None));
    }

    #[test]
    fn managed_document_rejects_publication_during_absence_check() {
        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("current.json");
        let mut checked = false;
        let result = read_stable(1024, || {
            if checked {
                fs::write(&path, b"{}").unwrap();
            }
            checked = true;
            open_supplemental(&path, 1024)
        });
        assert_eq!(result, Err(Unavailable));
        assert_eq!(read_supplemental(&path, 1024), Ok(Some(b"{}".to_vec())));
    }

    #[cfg(windows)]
    #[test]
    fn managed_document_pins_windows_parent_directory_until_close() {
        let scratch = tempfile::tempdir().unwrap();
        let directory = scratch.path().join("parent");
        let moved = scratch.path().join("moved");
        fs::create_dir(&directory).unwrap();
        let parent = open_protected(&directory, true).unwrap();
        assert!(fs::rename(&directory, &moved).is_err());
        drop(parent);
        fs::rename(&directory, &moved).unwrap();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn managed_policy_refuses_paths_under_an_untrusted_parent() {
        let scratch = tempfile::tempdir().unwrap();
        fs::set_permissions(scratch.path(), fs::Permissions::from_mode(0o777)).unwrap();
        let product = scratch.path().join("Dataflect");
        let policy = product.join("database-policy.json");
        assert_eq!(read(&policy, 1024), Err(Unavailable));

        fs::create_dir(&product).unwrap();
        assert_eq!(read(&policy, 1024), Err(Unavailable));
        fs::write(&policy, b"{}").unwrap();
        assert_eq!(read(&policy, 1024), Err(Unavailable));

        let alias = scratch.path().join("alias");
        symlink(&product, &alias).unwrap();
        assert_eq!(read(&alias.join("database-policy.json"), 1024), Err(Unavailable));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_device_file_rejects_extended_write_grants() {
        use std::os::unix::fs::MetadataExt as _;
        use std::process::Command;

        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join("database-policy.json");
        fs::write(&path, b"{}").unwrap();
        let file = open_protected(&path, false).unwrap();
        let original_mode = file.metadata().unwrap().mode();
        assert_eq!(mac_acl::deny_extended_grants(&file), Ok(()));
        let set_acl = |rule| {
            assert!(Command::new("/bin/chmod").args(["+a", rule]).arg(&path).status().unwrap().success(), "set ACL on disposable test file");
        };
        set_acl("everyone deny delete");
        assert_eq!(mac_acl::deny_extended_grants(&file), Ok(()));
        set_acl("everyone allow write");
        assert_eq!(file.metadata().unwrap().mode(), original_mode, "the extended grant must not be inferred from Unix mode");
        assert_eq!(mac_acl::deny_extended_grants(&file), Err(Unavailable));
    }
}
