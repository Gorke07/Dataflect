//! The managed database write policy (`database_policy.go`, `database_policy_parse.go`, `database_policy_unix.go`,
//! `database_policy_darwin.go`, `database_policy_diagnostic.go`).
//!
//! A machine policy in a root-owned path, and optionally a supplemental file named by `DATAFLECT_DATABASE_POLICY`,
//! say which write environments are allowed and, from version 2, classify endpoints. Any doubt about a policy file
//! denies writes.

use std::collections::HashMap;

use serde_json::Value;

/// The largest policy file (`databasePolicyLimit`).
const LIMIT: usize = 16 << 10;
/// The most endpoints a version 2 policy lists.
const MAX_ENDPOINTS: usize = 64;
pub const DENIED: &str = "This database write is disabled by the managed database policy.";
const SUPPLEMENTAL_ENV: &str = "DATAFLECT_DATABASE_POLICY";

const DEVELOPMENT: u8 = 1;
const STAGING: u8 = 2;

/// A policy file could not be trusted or read: writes are denied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Denied;

/// An endpoint a version 2 policy classifies (`databasePolicyEndpoint`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Endpoint {
    engine: String,
    host: String,
    port: u16,
    database: String,
    ssh: String,
    /// The jump hosts before the bastion, in order: a rule for the bastion alone does not cover a chain.
    jumps: Vec<String>,
}

/// `databasePolicy`.
#[derive(Debug, Default, Clone)]
pub struct Policy {
    managed: bool,
    writes: u8,
    classifiers: Vec<HashMap<Endpoint, String>>,
}

/// `databaseWriteBit`.
pub(crate) fn write_bit(environment: &str) -> u8 {
    match environment {
        "development" => DEVELOPMENT,
        "staging" => STAGING,
        _ => 0,
    }
}

impl Policy {
    /// Whether the policy classifies endpoints, which asks for the stronger checks of a classified write.
    pub fn classified(&self) -> bool {
        !self.classifiers.is_empty()
    }

    /// `databasePolicy.allows`: writes to this connection in this environment.
    pub fn allows(&self, engine: &str, host: &str, port: u16, database: &str, ssh: &str, jumps: &[String], environment: &str) -> bool {
        if !self.managed {
            return true;
        }
        if self.writes & write_bit(environment) == 0 {
            return false;
        }
        if self.classifiers.is_empty() {
            return true;
        }
        let Some(identity) = endpoint_identity(engine, host, port, database, ssh, jumps) else { return false };
        self.classifiers.iter().all(|rules| rules.get(&identity).is_some_and(|rule| rule == environment))
    }
}

/// `decodeDatabasePolicy`. A null anywhere leaves a field empty in Go, which always ends as an invalid policy, so
/// it is refused here directly.
pub fn decode(data: &[u8]) -> Result<Policy, Denied> {
    if data.len() > LIMIT || std::str::from_utf8(data).is_err() || !crate::request::strict_deep(data) {
        return Err(Denied);
    }
    let Ok(Value::Object(fields)) = serde_json::from_slice::<Value>(data) else { return Err(Denied) };
    let mut version = None;
    let mut writes = None;
    let mut endpoints = None;
    for (key, value) in fields {
        match key.as_str() {
            "version" => version = Some(value.as_i64().ok_or(Denied)?),
            "allowed_write_environments" => {
                let Value::Array(items) = value else { return Err(Denied) };
                writes = Some(items.into_iter().map(|item| item.as_str().map(str::to_owned).ok_or(Denied)).collect::<Result<Vec<_>, _>>()?);
            }
            "endpoints" => {
                let Value::Array(items) = value else { return Err(Denied) };
                endpoints = Some(items);
            }
            _ => return Err(Denied),
        }
    }
    let version = version.unwrap_or(0);
    let Some(writes) = writes else { return Err(Denied) };
    if writes.len() > 2
        || version != 1 && version != 2
        || version == 1 && endpoints.is_some()
        || version == 2 && endpoints.as_ref().is_none_or(|endpoints| endpoints.len() > MAX_ENDPOINTS)
    {
        return Err(Denied);
    }
    let mut policy = Policy { managed: true, ..Policy::default() };
    for environment in &writes {
        let bit = write_bit(environment);
        if bit == 0 || policy.writes & bit != 0 {
            return Err(Denied);
        }
        policy.writes |= bit;
    }
    if version == 2 {
        let mut rules = HashMap::new();
        for endpoint in endpoints.unwrap_or_default() {
            let (identity, environment) = decode_endpoint(endpoint)?;
            if rules.insert(identity, environment).is_some() {
                return Err(Denied);
            }
        }
        policy.classifiers = vec![rules];
    }
    Ok(policy)
}

/// `decodeDatabasePolicyEndpoint`.
fn decode_endpoint(value: Value) -> Result<(Endpoint, String), Denied> {
    let Value::Object(fields) = value else { return Err(Denied) };
    let (mut engine, mut host, mut database, mut route, mut environment) = (String::new(), String::new(), String::new(), String::new(), String::new());
    let mut port = 0;
    let mut jumps = None;
    for (key, value) in fields {
        let text = || value.as_str().map(str::to_owned).ok_or(Denied);
        match key.as_str() {
            "engine" => engine = text()?,
            "host" => host = text()?,
            "port" => port = value.as_u64().and_then(|port| u16::try_from(port).ok()).ok_or(Denied)?,
            "database" => database = text()?,
            "ssh_bastion" => {
                route = text()?;
                if !crate::ssh::valid_alias(&route) {
                    return Err(Denied);
                }
            }
            // A Rust-only key, present only with at least one jump host.
            "ssh_jumps" => {
                let Value::Array(items) = value else { return Err(Denied) };
                let items = items.into_iter().map(|item| item.as_str().map(str::to_owned).ok_or(Denied)).collect::<Result<Vec<_>, _>>()?;
                if items.is_empty() {
                    return Err(Denied);
                }
                jumps = Some(items);
            }
            "environment" => environment = text()?,
            _ => return Err(Denied),
        }
    }
    let identity = endpoint_identity(&engine, &host, port, &database, &route, &jumps.unwrap_or_default()).ok_or(Denied)?;
    if !matches!(environment.as_str(), "development" | "staging" | "production" | "unclassified") {
        return Err(Denied);
    }
    Ok((identity, environment))
}

/// `policyEndpointIdentity`.
fn endpoint_identity(engine: &str, host: &str, port: u16, database: &str, route: &str, jumps: &[String]) -> Option<Endpoint> {
    let host = normalized_host(host)?;
    if port == 0
        || !matches!(engine, "postgres" | "mysql" | "sqlserver")
        || database.trim_matches(crate::go_text::is_space).is_empty()
        || database.chars().count() > 256
        || database.chars().any(unsafe_character)
        || !route.is_empty() && !crate::ssh::valid_alias(route)
        || !jumps.is_empty() && (route.is_empty() || jumps.len() > crate::ssh::MAX_JUMPS || !jumps.iter().all(|jump| crate::ssh::valid_alias(jump)))
        || engine == "sqlserver" && (!route.is_empty() || database.encode_utf16().count() > 128)
    {
        return None;
    }
    Some(Endpoint { engine: engine.to_owned(), host, port, database: database.to_owned(), ssh: route.to_owned(), jumps: jumps.to_vec() })
}

/// `normalizedDatabasePolicyHost`: an IP address in its canonical form, or a DNS name in lower case.
pub(crate) fn normalized_host(host: &str) -> Option<String> {
    if let Ok(address) = host.parse::<std::net::IpAddr>() {
        return Some(match address {
            std::net::IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or_else(|| v6.to_string(), |v4| v4.to_string()),
            v4 => v4.to_string(),
        });
    }
    if host.is_empty() || host.len() > 253 {
        return None;
    }
    for label in host.strip_suffix('.').unwrap_or(host).split('.') {
        if label.is_empty() || label.len() > 63 || label.starts_with('-') || label.ends_with('-') {
            return None;
        }
        if !label.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-') {
            return None;
        }
    }
    Some(host.to_ascii_lowercase())
}

/// `unsafeDatabasePolicyCharacter`.
pub(crate) fn unsafe_character(char: char) -> bool {
    crate::go_text::is_control(char)
        || ('\u{200b}'..='\u{200f}').contains(&char)
        || ('\u{2028}'..='\u{202e}').contains(&char)
        || ('\u{2060}'..='\u{2064}').contains(&char)
        || ('\u{2066}'..='\u{2069}').contains(&char)
        || matches!(char, '\u{061c}' | '\u{feff}' | '\u{00ad}')
}

/// The machine policy's path (`currentMachineDatabasePolicy`).
fn machine_path() -> Option<String> {
    if cfg!(target_os = "macos") {
        Some("/Library/Application Support/Dataflect/database-policy.json".into())
    } else if cfg!(target_os = "linux") {
        Some("/etc/dataflect/database-policy.json".into())
    } else {
        windows_machine_path()
    }
}

/// `windowsSystemDatabasePolicy`: `Dataflect\database-policy.json` in ProgramData.
#[cfg(windows)]
fn windows_machine_path() -> Option<String> {
    let directory = crate::win::known_folder(&windows::Win32::UI::Shell::FOLDERID_ProgramData).filter(|path| path.is_absolute())?;
    directory.join("Dataflect").join("database-policy.json").into_os_string().into_string().ok()
}

#[cfg(not(windows))]
fn windows_machine_path() -> Option<String> {
    None
}

/// `currentDatabasePolicy`: the machine policy, narrowed by the supplemental one when it is configured.
pub fn current() -> Result<Policy, Denied> {
    let base = machine_path().ok_or(Denied).and_then(|path| read_machine(&path));
    match std::env::var_os(SUPPLEMENTAL_ENV) {
        Some(path) => add_supplemental(base, &path),
        None => base,
    }
}

/// `currentMachineDatabasePolicy` for a SQL Server row write.
fn sqlserver_machine() -> Result<Policy, Denied> {
    // Tests of SQL Server row edits stand in for the root-owned machine policy with a file of their own, only in a
    // debug build made with the `test-machine-policy` feature. Other writes never read it.
    #[cfg(feature = "test-machine-policy")]
    if let Some(path) = std::env::var_os("DATAFLECT_TEST_MACHINE_POLICY") {
        return read_file(std::path::Path::new(&path));
    }
    machine_path().ok_or(Denied).and_then(|path| read_machine(&path))
}

#[cfg(all(feature = "test-machine-policy", not(debug_assertions)))]
compile_error!("the test-machine-policy feature is for debug test builds only");

/// `checkSQLServerRowWritePolicy`: only an exact rule of a classifying machine policy grants a SQL Server row write,
/// and a supplemental policy can only narrow it.
pub(crate) fn sqlserver_row_write(source: &crate::source::Source, environment: &str) -> bool {
    sqlserver_machine().is_ok_and(|machine| authorize_sqlserver_row_write(machine, std::env::var_os(SUPPLEMENTAL_ENV).as_deref(), source, environment))
}

/// `authorizeSQLServerRowWrite`.
fn authorize_sqlserver_row_write(machine: Policy, supplemental: Option<&std::ffi::OsStr>, source: &crate::source::Source, environment: &str) -> bool {
    let ssh = source.ssh_bastion.as_deref().unwrap_or_default();
    let allows = |policy: &Policy| policy.allows(&source.engine, &source.host, source.port, &source.database, ssh, &source.ssh_jumps, environment);
    if source.engine != "sqlserver" || !machine.managed || machine.classifiers.is_empty() || !allows(&machine) {
        return false;
    }
    let effective = match supplemental {
        Some(path) => add_supplemental(Ok(machine), path),
        None => Ok(machine),
    };
    effective.is_ok_and(|policy| allows(&policy))
}

/// `addSupplementalDatabasePolicy`.
fn add_supplemental(base: Result<Policy, Denied>, path: &std::ffi::OsStr) -> Result<Policy, Denied> {
    let base = base?;
    let extra = read_file(std::path::Path::new(path))?;
    if !base.managed {
        return Ok(extra);
    }
    let mut classifiers = base.classifiers;
    classifiers.extend(extra.classifiers);
    Ok(Policy { managed: true, writes: base.writes & extra.writes, classifiers })
}

#[cfg(unix)]
mod files {
    use std::ffi::CString;
    use std::fs::File;
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    use super::{Denied, LIMIT, Policy, decode};

    const OPEN_FLAGS: libc::c_int = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC;

    fn c_path(path: &[u8]) -> Result<CString, Denied> {
        CString::new(path).map_err(|_| Denied)
    }

    fn open_at(parent: Option<&OwnedFd>, name: &[u8], flags: libc::c_int) -> std::io::Result<OwnedFd> {
        let name = c_path(name).map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
        // SAFETY: a valid NUL-terminated path and, when given, an open directory descriptor.
        let fd = unsafe {
            match parent {
                Some(parent) => libc::openat(parent.as_raw_fd(), name.as_ptr(), flags, 0),
                None => libc::open(name.as_ptr(), flags, 0),
            }
        };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        // SAFETY: a descriptor this call just opened and owns.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// `trustedMachinePolicyUnixDescriptor`: owned by root, not writable by group or others, and without an ACL
    /// entry that could grant anything.
    fn trusted(fd: &OwnedFd) -> bool {
        // SAFETY: fstat writes only into the stat it is given.
        let mut info: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd.as_raw_fd(), &mut info) } != 0 {
            return false;
        }
        info.st_uid == 0 && info.st_mode & 0o022 == 0 && trusted_acl(fd)
    }

    #[cfg(target_os = "macos")]
    fn trusted_acl(fd: &OwnedFd) -> bool {
        const ACL_TYPE_EXTENDED: libc::c_int = 0x100;
        const ACL_FIRST_ENTRY: libc::c_int = 0;
        const ACL_NEXT_ENTRY: libc::c_int = -1;
        const ACL_EXTENDED_DENY: libc::c_int = 2;
        unsafe extern "C" {
            fn acl_get_fd_np(fd: libc::c_int, kind: libc::c_int) -> *mut libc::c_void;
            fn acl_get_entry(acl: *mut libc::c_void, entry_id: libc::c_int, entry: *mut *mut libc::c_void) -> libc::c_int;
            fn acl_get_tag_type(entry: *mut libc::c_void, tag: *mut libc::c_int) -> libc::c_int;
            fn acl_free(object: *mut libc::c_void) -> libc::c_int;
        }
        // SAFETY: the calls follow `trusted_machine_policy_acl` in `database_policy_darwin.go`: the ACL is freed once
        // and its entries are only read while it lives.
        unsafe {
            let acl = acl_get_fd_np(fd.as_raw_fd(), ACL_TYPE_EXTENDED);
            if acl.is_null() {
                return std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT);
            }
            let mut entry_id = ACL_FIRST_ENTRY;
            let mut trusted = false;
            loop {
                let mut entry = std::ptr::null_mut();
                if acl_get_entry(acl, entry_id, &mut entry) != 0 {
                    trusted = std::io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL);
                    break;
                }
                let mut tag = 0;
                if entry.is_null() || acl_get_tag_type(entry, &mut tag) != 0 || tag != ACL_EXTENDED_DENY {
                    break;
                }
                entry_id = ACL_NEXT_ENTRY;
            }
            acl_free(acl);
            trusted
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn trusted_acl(_: &OwnedFd) -> bool {
        true
    }

    /// `openMachineDatabasePolicyFile`: walk from `/` without following links, trusting every step. A missing
    /// Dataflect directory or file means there is no machine policy.
    fn open_machine(path: &str) -> Result<Option<File>, Denied> {
        let parts: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        if parts.len() < 3 {
            return Err(Denied);
        }
        let mut parent = open_at(None, b"/", OPEN_FLAGS | libc::O_DIRECTORY).map_err(|_| Denied)?;
        if !trusted(&parent) {
            return Err(Denied);
        }
        for (index, name) in parts.iter().enumerate() {
            let last = index == parts.len() - 1;
            let flags = if last { OPEN_FLAGS } else { OPEN_FLAGS | libc::O_DIRECTORY };
            let child = match open_at(Some(&parent), name.as_bytes(), flags) {
                Ok(child) => child,
                Err(error) if index >= parts.len() - 2 && error.raw_os_error() == Some(libc::ENOENT) => return Ok(None),
                Err(_) => return Err(Denied),
            };
            if !trusted(&child) {
                return Err(Denied);
            }
            if last {
                return Ok(Some(File::from(child)));
            }
            parent = child;
        }
        Err(Denied)
    }

    fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
        a.dev() == b.dev() && a.ino() == b.ino()
    }

    fn modified(metadata: &std::fs::Metadata) -> (i64, i64) {
        (metadata.mtime(), metadata.mtime_nsec())
    }

    /// `readOpenedDatabasePolicy`: read the open file, check that it did not change while read, decode it, and
    /// check that the path still names the same file.
    fn read_opened(path: &Path, mut file: File, opened: &std::fs::Metadata) -> Result<Policy, Denied> {
        let mut data = Vec::new();
        (&mut file).take(LIMIT as u64 + 1).read_to_end(&mut data).map_err(|_| Denied)?;
        let after = file.metadata().map_err(|_| Denied)?;
        if after.size() != opened.size() || data.len() as u64 != after.size() || modified(&after) != modified(opened) {
            return Err(Denied);
        }
        let policy = decode(&data)?;
        let current = File::from(open_at(None, path.as_os_str().as_bytes(), OPEN_FLAGS).map_err(|_| Denied)?);
        let reached = current.metadata().map_err(|_| Denied)?;
        if !reached.is_file() || !same_file(opened, &reached) || opened.size() != reached.size() || modified(opened) != modified(&reached) {
            return Err(Denied);
        }
        Ok(policy)
    }

    /// `readMachineDatabasePolicyFile`.
    pub fn read_machine(path: &str) -> Result<Policy, Denied> {
        let Some(file) = open_machine(path)? else { return Ok(Policy::default()) };
        let opened = file.metadata().map_err(|_| Denied)?;
        if !opened.is_file() || opened.size() > LIMIT as u64 {
            return Err(Denied);
        }
        read_opened(Path::new(path), file, &opened)
    }

    /// `readDatabasePolicyFile` for a required file.
    pub fn read_file(path: &Path) -> Result<Policy, Denied> {
        if !path.is_absolute() {
            return Err(Denied);
        }
        let metadata = std::fs::symlink_metadata(path).map_err(|_| Denied)?;
        if !metadata.is_file() || metadata.size() > LIMIT as u64 {
            return Err(Denied);
        }
        let file = File::from(open_at(None, path.as_os_str().as_bytes(), OPEN_FLAGS).map_err(|_| Denied)?);
        let opened = file.metadata().map_err(|_| Denied)?;
        if !opened.is_file() || !same_file(&metadata, &opened) {
            return Err(Denied);
        }
        read_opened(path, file, &opened)
    }
}

#[cfg(unix)]
use files::{read_file, read_machine};

/// The policy files on Windows (`database_policy_windows.go`). Compiled, not run.
#[cfg(windows)]
mod files {
    use std::fs::File;
    use std::io::Read;
    use std::path::{Path, PathBuf};

    use windows::Win32::Foundation::HANDLE;

    use super::{Denied, LIMIT, Policy, decode};
    use crate::win;

    /// `openDatabasePolicyFile`.
    fn open_file(path: &Path) -> Result<File, Denied> {
        let handle =
            win::create(path, win::GENERIC_READ, win::SHARE_READ | win::SHARE_WRITE | win::SHARE_DELETE, win::OPEN_EXISTING, false).map_err(|_| Denied)?;
        let info = win::information(handle.0).ok_or(Denied)?;
        if info.dwFileAttributes & windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(Denied);
        }
        Ok(handle.into_file())
    }

    #[derive(Clone, Copy, PartialEq)]
    enum Scope {
        DriveRoot,
        Parent,
        Directory,
        File,
    }

    /// `openMachinePolicyWindowsObject`: `Ok(None)` when it does not exist.
    fn open_object(path: &Path, scope: Scope) -> Result<Option<win::Handle>, Denied> {
        let directory = scope != Scope::File;
        let access = match scope {
            Scope::File => win::GENERIC_READ,
            Scope::DriveRoot => win::FILE_READ_ATTRIBUTES,
            // Listing access makes the directory handle take part in delete-sharing checks.
            Scope::Parent | Scope::Directory => win::FILE_LIST_DIRECTORY | win::FILE_READ_ATTRIBUTES | win::READ_CONTROL,
        };
        // Parent handles are held without delete sharing while the descendant is opened.
        let handle = match win::create(path, access, win::SHARE_READ | win::SHARE_WRITE, win::OPEN_EXISTING, directory) {
            Ok(handle) => handle,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(Denied),
        };
        let info = win::information(handle.0).ok_or(Denied)?;
        if !win::plain(&info, directory, false) || scope != Scope::DriveRoot && !trusted(handle.0, scope == Scope::Parent) {
            return Err(Denied);
        }
        Ok(Some(handle))
    }

    /// `trustedMachinePolicyWindowsACL`: owned by an administrator, and no one else may remove or replace it.
    fn trusted(handle: HANDLE, parent_only: bool) -> bool {
        // Mirror the installer: ProgramData can allow unrelated child creation but cannot grant users rights that
        // remove or replace Dataflect.
        let forbidden = if parent_only { 0x500d_0040 } else { 0x500d_0040 | 0x116 };
        win::Descriptor::of(handle).is_some_and(|descriptor| descriptor.trusted(&win::administrator, forbidden, false))
    }

    /// `openMachineDatabasePolicyFile`: from the drive root down, each directory trusted and held open. A missing
    /// Dataflect directory or file means there is no machine policy.
    fn open_machine(path: &Path) -> Result<Option<File>, Denied> {
        if !win::fixed_drive_of(path) {
            return Err(Denied);
        }
        let directory = win::parent(path);
        let mut ancestors: Vec<PathBuf> = Vec::new();
        let mut current = win::parent(&directory);
        loop {
            ancestors.push(current.clone());
            let next = win::parent(&current);
            if next == current {
                break;
            }
            current = next;
        }
        let mut held = Vec::new();
        for (index, ancestor) in ancestors.iter().enumerate().rev() {
            let scope = if index == ancestors.len() - 1 { Scope::DriveRoot } else { Scope::Parent };
            held.push(open_object(ancestor, scope)?.ok_or(Denied)?);
        }
        let Some(dataflect) = open_object(&directory, Scope::Directory)? else { return Ok(None) };
        held.push(dataflect);
        let file = open_object(path, Scope::File)?;
        drop(held);
        Ok(file.map(win::Handle::into_file))
    }

    fn modified(metadata: &std::fs::Metadata) -> Option<std::time::SystemTime> {
        metadata.modified().ok()
    }

    /// `readOpenedDatabasePolicy`.
    fn read_opened(path: &Path, mut file: File, opened: &std::fs::Metadata) -> Result<Policy, Denied> {
        let mut data = Vec::new();
        (&mut file).take(LIMIT as u64 + 1).read_to_end(&mut data).map_err(|_| Denied)?;
        let after = file.metadata().map_err(|_| Denied)?;
        if after.len() != opened.len() || data.len() as u64 != after.len() || modified(&after) != modified(opened) || modified(opened).is_none() {
            return Err(Denied);
        }
        let policy = decode(&data)?;
        let current = open_file(path)?;
        let reached = current.metadata().map_err(|_| Denied)?;
        let same = win::identity(&file).is_some() && win::identity(&file) == win::identity(&current);
        if !reached.is_file() || !same || opened.len() != reached.len() || modified(opened) != modified(&reached) {
            return Err(Denied);
        }
        Ok(policy)
    }

    /// `readMachineDatabasePolicyFile`.
    pub fn read_machine(path: &str) -> Result<Policy, Denied> {
        let path = Path::new(path);
        if !path.is_absolute() {
            return Err(Denied);
        }
        let path: PathBuf = path.components().collect();
        let Some(file) = open_machine(&path)? else { return Ok(Policy::default()) };
        let opened = file.metadata().map_err(|_| Denied)?;
        if !opened.is_file() || opened.len() > LIMIT as u64 {
            return Err(Denied);
        }
        read_opened(&path, file, &opened)
    }

    /// `readDatabasePolicyFile` for a required file.
    pub fn read_file(path: &Path) -> Result<Policy, Denied> {
        if !path.is_absolute() {
            return Err(Denied);
        }
        let metadata = std::fs::symlink_metadata(path).map_err(|_| Denied)?;
        if !metadata.is_file() || metadata.len() > LIMIT as u64 {
            return Err(Denied);
        }
        // `os.SameFile` with the link's own metadata: the path, opened without following it, names the file.
        let named = open_file(path)?;
        let file = open_file(path)?;
        let opened = file.metadata().map_err(|_| Denied)?;
        if !opened.is_file() || win::identity(&named).is_none() || win::identity(&named) != win::identity(&file) {
            return Err(Denied);
        }
        read_opened(path, file, &opened)
    }
}

#[cfg(windows)]
use files::{read_file, read_machine};

#[cfg(not(any(unix, windows)))]
fn read_machine(_: &str) -> Result<Policy, Denied> {
    Err(Denied)
}

#[cfg(not(any(unix, windows)))]
fn read_file(_: &std::path::Path) -> Result<Policy, Denied> {
    Err(Denied)
}

/// `--check-database-write-policy [--validate-stdin]`: the policy's state, or whether stdin holds a valid policy.
pub fn diagnostic(args: &[std::ffi::OsString]) -> std::process::ExitCode {
    use std::io::{Read, Write};
    let validate = match args {
        [flag] if flag == "--check-database-write-policy" => false,
        [flag, option] if flag == "--check-database-write-policy" && option == "--validate-stdin" => true,
        _ => return std::process::ExitCode::from(2),
    };
    let status = if validate {
        let mut data = Vec::new();
        match std::io::stdin().lock().take(LIMIT as u64 + 1).read_to_end(&mut data).map_err(|_| Denied).and_then(|_| decode(&data)) {
            Ok(_) => Ok("policy_valid"),
            Err(denied) => Err(denied),
        }
    } else {
        current().map(|policy| if policy.managed { "managed" } else { "not_configured" })
    };
    let (status, code) = match status {
        Ok(status) => (status, 0),
        Err(Denied) => ("policy_invalid", 1),
    };
    let mut stdout = std::io::stdout().lock();
    if stdout.write_all(format!("{{\"version\":1,\"status\":\"{status}\"}}\n").as_bytes()).and_then(|()| stdout.flush()).is_err() {
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::from(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policies_decode_as_in_go() {
        let valid = |text: &str| decode(text.as_bytes()).is_ok();
        assert!(valid(r#"{"version":1,"allowed_write_environments":["development"]}"#));
        assert!(valid(r#"{"version":1,"allowed_write_environments":[]}"#));
        assert!(!valid(r#"{"version":1,"allowed_write_environments":["development","development"]}"#));
        assert!(!valid(r#"{"version":1,"allowed_write_environments":["production"]}"#));
        assert!(!valid(r#"{"version":1}"#));
        assert!(!valid(r#"{"version":1,"allowed_write_environments":[],"endpoints":[]}"#));
        assert!(!valid(r#"{"version":2,"allowed_write_environments":[]}"#));
        assert!(valid(r#"{"version":2,"allowed_write_environments":["staging"],"endpoints":[]}"#));
        assert!(!valid(r#"{"version":1.0,"allowed_write_environments":[]}"#));
        assert!(!valid(r#"{"version":1,"version":1,"allowed_write_environments":[]}"#));
        let endpoint = |fields: &str| valid(&format!(r#"{{"version":2,"allowed_write_environments":["staging"],"endpoints":[{{{fields}}}]}}"#));
        assert!(endpoint(r#""engine":"postgres","host":"DB.Example.com.","port":5432,"database":"app","environment":"staging""#));
        assert!(endpoint(r#""engine":"postgres","host":"::ffff:10.0.0.1","port":5432,"database":"app","environment":"production","ssh_bastion":"jump""#));
        assert!(!endpoint(r#""engine":"postgres","host":"db","port":0,"database":"app","environment":"staging""#));
        assert!(!endpoint(r#""engine":"postgres","host":"-db","port":1,"database":"app","environment":"staging""#));
        assert!(!endpoint(r#""engine":"postgres","host":"db","port":1,"database":" ","environment":"staging""#));
        assert!(!endpoint(r#""engine":"postgres","host":"db","port":1,"database":"a\u200bb","environment":"staging""#));
        assert!(!endpoint(r#""engine":"postgres","host":"db","port":1,"database":"app","environment":"staging","ssh_bastion":"-x""#));
        assert!(!endpoint(r#""engine":"oracle","host":"db","port":1,"database":"app","environment":"staging""#));
        assert!(!endpoint(r#""engine":"postgres","host":"db","port":70000,"database":"app","environment":"staging""#));
        assert_eq!(normalized_host("::FFFF:1.2.3.4").as_deref(), Some("1.2.3.4"));
        assert_eq!(normalized_host("2001:DB8:0:0:0:0:0:1").as_deref(), Some("2001:db8::1"));
    }

    #[test]
    fn classified_policies_allow_only_their_endpoints() {
        let policy = decode(
            br#"{"version":2,"allowed_write_environments":["staging","development"],"endpoints":[{"engine":"postgres","host":"DB","port":5432,"database":"app","environment":"staging"}]}"#,
        )
        .unwrap();
        assert!(policy.allows("postgres", "db", 5432, "app", "", &[], "staging"));
        assert!(!policy.allows("postgres", "db", 5432, "app", "", &[], "development"));
        assert!(!policy.allows("postgres", "db", 5432, "other", "", &[], "staging"));
        assert!(Policy::default().allows("postgres", "", 0, "", "", &[], "anything"));
    }

    /// A chain is its own endpoint: a rule for the bastion alone does not cover it, and the order of the jump hosts
    /// counts.
    #[test]
    fn jump_hosts_are_part_of_the_endpoint() {
        let rule = |route: &str| {
            format!(
                r#"{{"version":2,"allowed_write_environments":["staging"],"endpoints":[{{"engine":"postgres","host":"db","port":5432,"database":"app","environment":"staging",{route}}}]}}"#
            )
        };
        let jumps = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>();
        let bastion = decode(rule(r#""ssh_bastion":"edge""#).as_bytes()).unwrap();
        assert!(bastion.allows("postgres", "db", 5432, "app", "edge", &[], "staging"));
        assert!(!bastion.allows("postgres", "db", 5432, "app", "edge", &jumps(&["a"]), "staging"));
        let chain = decode(rule(r#""ssh_bastion":"edge","ssh_jumps":["a","b"]"#).as_bytes()).unwrap();
        assert!(chain.allows("postgres", "db", 5432, "app", "edge", &jumps(&["a", "b"]), "staging"));
        assert!(!chain.allows("postgres", "db", 5432, "app", "edge", &jumps(&["b", "a"]), "staging"));
        assert!(!chain.allows("postgres", "db", 5432, "app", "edge", &jumps(&["A", "b"]), "staging"));
        assert!(!chain.allows("postgres", "db", 5432, "app", "edge", &[], "staging"));
        for route in [
            r#""ssh_jumps":["a"]"#,
            r#""ssh_bastion":"edge","ssh_jumps":[]"#,
            r#""ssh_bastion":"edge","ssh_jumps":["-a"]"#,
            r#""ssh_bastion":"edge","ssh_jumps":["a","b","c","d"]"#,
            r#""ssh_bastion":"edge","ssh_jumps":"a""#,
            r#""ssh_bastion":"edge","ssh_jumps":[1]"#,
        ] {
            assert!(decode(rule(route).as_bytes()).is_err(), "{route}");
        }
        assert!(decode(rule(r#""ssh_bastion":"edge","ssh_jumps":["a","b","c"]"#).as_bytes()).is_ok());
        let sqlserver = rule(r#""ssh_bastion":"edge","ssh_jumps":["a"]"#).replace("postgres", "sqlserver");
        assert!(decode(sqlserver.as_bytes()).is_err());
    }
}
