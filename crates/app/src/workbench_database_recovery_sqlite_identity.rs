//! Persistent filesystem identity for scheduled SQLite recovery sources.

use std::fs::{File, Metadata, OpenOptions};
use std::io;
use std::path::Path;

use database::SqliteFileIdentity;
use ring::digest::{Context, SHA256};

/// Pair the scheduled job's fingerprint with the identity used for this copy.
pub(in super::super) fn sqlite_source_identity(path: &Path) -> io::Result<(String, SqliteFileIdentity)> {
    check_source_metadata(&path.symlink_metadata()?)?;
    let before = SqliteFileIdentity::read(path)?;
    let file = open_source(path)?;
    check_source_metadata(&file.metadata()?)?;
    let identity = SqliteFileIdentity::from_open_file(&file)?;
    let mut hash = Context::new(&SHA256);
    hash.update(b"codeyard-scheduled-sqlite-file-v1\0");
    hash_file_identity(&file, &mut hash)?;
    check_source_metadata(&path.symlink_metadata()?)?;
    if before != identity || SqliteFileIdentity::read(path)? != identity {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "The SQLite recovery source changed."));
    }
    let fingerprint = hash.finish().as_ref().iter().map(|byte| format!("{byte:02x}")).collect();
    Ok((fingerprint, identity))
}

fn open_source(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
    }
    options.open(path)
}

fn check_source_metadata(metadata: &Metadata) -> io::Result<()> {
    if !metadata.is_file() {
        return Err(identity_unavailable());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(identity_unavailable());
        }
    }
    Ok(())
}

fn identity_unavailable() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "The SQLite file has no supported persistent identity.")
}

#[cfg(unix)]
fn hash_file_identity(file: &File, hash: &mut Context) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;
    use std::time::UNIX_EPOCH;

    let metadata = file.metadata()?;
    let created = metadata.created()?.duration_since(UNIX_EPOCH).map_err(|_| identity_unavailable())?;
    if metadata.ino() == 0 || created.is_zero() {
        return Err(identity_unavailable());
    }
    #[cfg(target_os = "macos")]
    {
        hash.update(b"macos-volume-uuid\0");
        hash.update(&macos_volume_uuid(file)?);
    }
    #[cfg(not(target_os = "macos"))]
    {
        // Some systems renumber devices on a remount. Such a source requires
        // a new selection instead of following an unverifiable replacement.
        hash.update(b"unix-device\0");
        hash.update(&metadata.dev().to_be_bytes());
    }
    hash.update(&metadata.ino().to_be_bytes());
    hash.update(&created.as_secs().to_be_bytes());
    hash.update(&created.subsec_nanos().to_be_bytes());
    Ok(())
}

#[cfg(target_os = "macos")]
fn macos_volume_uuid(file: &File) -> io::Result<[u8; 16]> {
    use std::os::fd::AsRawFd as _;
    use std::ptr;

    #[repr(C)]
    struct VolumeUuid {
        size: u32,
        uuid: [u8; 16],
    }

    let mut attributes = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: 0,
        volattr: libc::ATTR_VOL_INFO | libc::ATTR_VOL_UUID,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut result = VolumeUuid { size: 0, uuid: [0; 16] };
    // SAFETY: The open file owns the descriptor. The kernel writes the length
    // and the single fixed-size requested UUID within the supplied buffer.
    let status =
        unsafe { libc::fgetattrlist(file.as_raw_fd(), ptr::from_mut(&mut attributes).cast(), ptr::from_mut(&mut result).cast(), size_of::<VolumeUuid>(), 0) };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    if result.size as usize != size_of::<VolumeUuid>() || result.uuid == [0; 16] {
        return Err(identity_unavailable());
    }
    Ok(result.uuid)
}

#[cfg(windows)]
fn hash_file_identity(file: &File, hash: &mut Context) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle as _;
    use std::ptr;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{FILE_BASIC_INFO, FILE_ID_INFO, FileBasicInfo, FileIdInfo, GetFileInformationByHandleEx};
    let handle = HANDLE(file.as_raw_handle());
    let mut identity = FILE_ID_INFO::default();
    let mut basic = FILE_BASIC_INFO::default();
    // SAFETY: The open file owns the handle. Each information class matches
    // the type and size of its writable buffer.
    unsafe {
        GetFileInformationByHandleEx(handle, FileIdInfo, ptr::from_mut(&mut identity).cast(), size_of::<FILE_ID_INFO>() as u32)
            .and_then(|()| GetFileInformationByHandleEx(handle, FileBasicInfo, ptr::from_mut(&mut basic).cast(), size_of::<FILE_BASIC_INFO>() as u32))
    }
    .map_err(io::Error::other)?;
    if identity.VolumeSerialNumber == 0 || identity.FileId.Identifier == [0; 16] || basic.CreationTime <= 0 {
        return Err(identity_unavailable());
    }
    hash.update(b"windows-volume-file-id\0");
    hash.update(&identity.VolumeSerialNumber.to_be_bytes());
    hash.update(&identity.FileId.Identifier);
    hash.update(&basic.CreationTime.to_be_bytes());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduled_sqlite_identity_survives_writes_and_rename_but_refuses_replacement() {
        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().join("source.sqlite");
        let renamed = fixture.path().join("original.sqlite");
        std::fs::write(&source, b"fixture").unwrap();
        let expected = sqlite_source_identity(&source).unwrap();
        assert_eq!(expected.0.len(), 64);
        assert!(expected.0.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f')));
        std::fs::write(&source, b"updated fixture").unwrap();
        assert_eq!(sqlite_source_identity(&source).unwrap(), expected);
        std::fs::rename(&source, &renamed).unwrap();
        assert_eq!(sqlite_source_identity(&renamed).unwrap(), expected);
        std::fs::write(&source, b"updated fixture").unwrap();
        assert_ne!(sqlite_source_identity(&source).unwrap().0, expected.0);
        assert!(sqlite_source_identity(fixture.path()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn scheduled_sqlite_identity_refuses_a_symlink() {
        let fixture = tempfile::tempdir().unwrap();
        let source = fixture.path().join("source.sqlite");
        let link = fixture.path().join("link.sqlite");
        std::fs::write(&source, b"fixture").unwrap();
        std::os::unix::fs::symlink(&source, &link).unwrap();
        assert!(sqlite_source_identity(&link).is_err());
    }
}
