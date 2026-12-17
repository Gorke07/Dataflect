//! The recovery scratch directory on Windows (`server_recovery_scratch_windows.go`): runs live under
//! `%LOCALAPPDATA%\Dataflect-recovery-v1`, with a protected DACL for SYSTEM, Administrators and the user. Each run
//! holds a lease file open without sharing; a run whose lease can be opened belongs to a process that ended, and
//! is swept. Nothing is followed through a reparse point and only the files a run creates are removed.
//!
//! Compiled, not run. Every check that cannot be made fails closed.

use std::fs::File;
use std::io::{Read, Write};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::HANDLE;

use crate::win::{self, Handle, User};

const ROOT: &str = "Dataflect-recovery-v1";
const LEASE: &str = "lease.v1";
const SWEEP_LIMIT: usize = 128;
const LEASE_ACCESS: u32 = win::GENERIC_READ | win::GENERIC_WRITE | win::DELETE | win::READ_CONTROL;
const DIRECTORY_SHARE: u32 = win::SHARE_READ | win::SHARE_WRITE;
/// The files a run may hold (`recoveryScratchFiles`).
const FILES: [&str; 10] = [
    "snapshot.dump",
    "snapshot.sql",
    "postgres.pgpass",
    "postgres-ca.pem",
    "postgres-client.pem",
    "postgres-client-key.pem",
    "mysql-client.cnf",
    "mysql-ca.pem",
    "mysql-cert.pem",
    "mysql-key.pem",
];

/// A live run: its directory and lease stay open until it is removed.
pub(super) struct Run {
    path: PathBuf,
    run: Option<Handle>,
    lease: Option<File>,
    user: User,
}

impl Drop for Run {
    fn drop(&mut self) {
        if let (Some(run), Some(lease)) = (self.run.take(), self.lease.take()) {
            remove(&self.path, run, lease, &self.user);
        }
    }
}

/// `recoveryScratchWindowsPath`.
fn root() -> Option<PathBuf> {
    let base = win::known_folder(&windows::Win32::UI::Shell::FOLDERID_LocalAppData).filter(|path| win::fixed_path(path))?;
    Some(base.join(ROOT))
}

/// `newRecoveryScratch`: a new private run directory.
pub(super) fn create() -> Option<(PathBuf, Run)> {
    let root = root()?;
    let user = user(&root)?;
    let sddl = format!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{})", user.text()?);
    // The directory is private before any credentials or archive bytes can be written; what it holds inherits it.
    if let Err(error) = win::create_directory(&root, &sddl)
        && error.raw_os_error() != Some(win::ALREADY_EXISTS)
    {
        return None;
    }
    let base = open_private_directory(&root, &user, false)?;
    sweep(&root, &user);
    for _ in 0..5 {
        let mut random = [0u8; 16];
        if !win::random(&mut random) {
            return None;
        }
        let name = format!("run-{}", base32(&random));
        let path = root.join(&name);
        match win::create_directory(&path, &sddl) {
            Ok(()) => {}
            Err(error) if error.raw_os_error() == Some(win::ALREADY_EXISTS) => continue,
            Err(_) => break,
        }
        // No secret files exist yet; a run without a lease is never swept.
        let run = open_private_directory(&path, &user, true)?;
        let Some(lease) = open_lease(&path, &user, win::CREATE_NEW) else {
            win::mark_for_deletion(run.0);
            return None;
        };
        let mut lease = lease.into_file();
        if !write_marker(&mut lease, &name) {
            win::mark_for_deletion(HANDLE(lease.as_raw_handle()));
            drop(lease);
            win::mark_for_deletion(run.0);
            return None;
        }
        drop(base);
        return Some((path.clone(), Run { path, run: Some(run), lease: Some(lease), user }));
    }
    None
}

/// `cleanupInactiveRecoveryScratch`: sweep the runs of processes that ended.
pub(super) fn cleanup_inactive() {
    let Some(root) = root() else { return };
    let Some(user) = user(&root) else { return };
    let Some(_base) = open_private_directory(&root, &user, false) else { return };
    sweep(&root, &user);
}

/// `privateRecoveryScratch`: a directory only SYSTEM, Administrators and the user can reach, its DACL protected.
pub(super) fn private(path: &Path) -> bool {
    let Some(user) = User::current() else { return false };
    // A live run pins its directory for DELETE access: share DELETE here only to read that directory's DACL.
    let Ok(handle) = win::open(path, true, win::READ_CONTROL, win::SHARE_READ | win::SHARE_WRITE | win::SHARE_DELETE, win::OPEN_EXISTING, false) else {
        return false;
    };
    private_handle(handle.0, &user, true)
}

/// `recoveryScratchUser`: this user, when every directory above the root is protected by administrators or them.
fn user(root: &Path) -> Option<User> {
    if !win::fixed_path(root) {
        return None;
    }
    let user = User::current()?;
    let allowed = |sid| win::recovery_administrator(sid) || user.is(sid);
    win::protected_ancestors(&win::parent(root), &allowed).then_some(())?;
    Some(user)
}

/// `privateRecoveryScratchHandle`.
fn private_handle(handle: HANDLE, user: &User, require_protected: bool) -> bool {
    let Some(descriptor) = win::Descriptor::of(handle) else { return false };
    if require_protected && !descriptor.protected() {
        return false;
    }
    descriptor.trusted(&|sid| win::administrator(sid) || user.is(sid), u32::MAX, true)
}

/// `openPrivateRecoveryScratchDirectory`.
fn open_private_directory(path: &Path, user: &User, can_delete: bool) -> Option<Handle> {
    let mut access = win::READ_CONTROL | win::FILE_LIST_DIRECTORY;
    if can_delete {
        access |= win::DELETE;
    }
    let handle = win::open(path, true, access, DIRECTORY_SHARE, win::OPEN_EXISTING, true).ok()?;
    private_handle(handle.0, user, true).then_some(handle)
}

/// `openRecoveryScratchLease`: no sharing at all is the kernel's lease, released when the process ends.
fn open_lease(path: &Path, user: &User, disposition: u32) -> Option<Handle> {
    let lease = win::open(&path.join(LEASE), false, LEASE_ACCESS, 0, disposition, true).ok()?;
    private_handle(lease.0, user, false).then_some(lease)
}

/// `recoveryScratchMarker`.
fn marker(name: &str) -> String {
    format!("codeyard-recovery-scratch-v1\n{name}\n")
}

/// `writeRecoveryScratchLease`.
fn write_marker(file: &mut File, name: &str) -> bool {
    file.write_all(marker(name).as_bytes()).is_ok() && file.sync_all().is_ok()
}

/// `validRecoveryScratchName`: `run-` and 26 base32 letters.
fn valid_name(name: &str) -> bool {
    name.strip_prefix("run-").is_some_and(|token| token.len() == 26 && token.bytes().all(|byte| byte.is_ascii_uppercase() || (b'2'..=b'7').contains(&byte)))
}

/// Base32 without padding (`base32.StdEncoding.WithPadding(NoPadding)`).
fn base32(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut out = String::new();
    let (mut buffer, mut bits) = (0u32, 0u32);
    for byte in bytes {
        buffer = (buffer << 8) | u32::from(*byte);
        bits += 8;
        while bits >= 5 {
            bits -= 5;
            out.push(ALPHABET[((buffer >> bits) & 31) as usize] as char);
        }
    }
    if bits > 0 {
        out.push(ALPHABET[((buffer << (5 - bits)) & 31) as usize] as char);
    }
    out
}

/// The first `limit` entries of a directory: their names, and whether each is a directory.
fn entries(path: &Path, limit: usize) -> Option<Vec<(String, bool)>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(path).ok()?.take(limit) {
        let entry = entry.ok()?;
        let name = entry.file_name().into_string().ok()?;
        found.push((name, entry.file_type().ok()?.is_dir()));
    }
    Some(found)
}

/// `sweepRecoveryScratch`.
fn sweep(root: &Path, user: &User) {
    let Some(entries) = entries(root, SWEEP_LIMIT) else { return };
    for (name, directory) in entries {
        if valid_name(&name) && directory {
            sweep_run(&root.join(&name), &name, user);
        }
    }
}

/// `sweepRecoveryScratchRun`: remove a run whose lease is free and names it.
fn sweep_run(path: &Path, name: &str, user: &User) {
    let Some(run) = open_private_directory(path, user, true) else { return };
    let Some(lease) = open_lease(path, user, win::OPEN_EXISTING) else { return };
    let mut lease = lease.into_file();
    let expected = marker(name);
    let mut record = Vec::new();
    if (&mut lease).take(expected.len() as u64 + 1).read_to_end(&mut record).is_err() || record != expected.as_bytes() {
        return;
    }
    remove(path, run, lease, user);
}

/// `removeRecoveryScratchRun`: remove a run's own files, then its lease, then the run.
fn remove(path: &Path, run: Handle, lease: File, user: &User) {
    let Some(entries) = entries(path, FILES.len() + 2) else { return };
    // Never recurse or follow reparse points. Each verified file stays open without sharing until all are marked.
    let mut files = Vec::new();
    for (name, _) in entries {
        if name == LEASE {
            continue;
        }
        if !FILES.contains(&name.as_str()) {
            return;
        }
        let Ok(file) = win::open(&path.join(&name), false, win::DELETE | win::READ_CONTROL, 0, win::OPEN_EXISTING, true) else { return };
        if !private_handle(file.0, user, false) {
            return;
        }
        files.push(file);
    }
    for file in files {
        if !win::mark_for_deletion(file.0) {
            return;
        }
        drop(file);
    }
    // The lease goes only once every data file has.
    if win::mark_for_deletion(HANDLE(lease.as_raw_handle())) {
        drop(lease);
        win::mark_for_deletion(run.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_names_are_base32() {
        let name = format!("run-{}", base32(&[0xff; 16]));
        assert_eq!(name.len(), 30);
        assert!(valid_name(&name));
        assert_eq!(base32(b"foobar"), "MZXW6YTBOI");
    }
}
