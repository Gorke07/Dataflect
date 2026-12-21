//! Private, per-connection storage for explicitly saved SQL drafts.

use std::collections::{HashMap, HashSet};
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use ring::digest::{Context, SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

const VERSION: u8 = 1;
const MAX_SQL_BYTES: usize = 128 * 1024;
const MAX_NAME_CHARS: usize = 80;
const MAX_PER_SCOPE: usize = 64;
const MAX_ENTRIES: usize = 512;
const MAX_LIBRARY_BYTES: u64 = 8 * 1024 * 1024;
const LIBRARY_NAME: &str = "queries.json";
const LOCK_NAME: &str = "queries.lock";

#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub(super) struct Scope(String);

impl Scope {
    pub(super) fn remote(key: &str) -> io::Result<Self> {
        if key.trim().is_empty() || key.len() > 512 || key.chars().any(char::is_control) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "The saved connection identity is unavailable."));
        }
        Ok(Self::new(b"remote\0", key.as_bytes()))
    }

    pub(super) fn sqlite(path: &Path) -> io::Result<Self> {
        let canonical = path.canonicalize()?;
        if !canonical.metadata()?.is_file() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Choose a local SQLite database file."));
        }
        Ok(Self::new(b"sqlite\0", canonical.as_os_str().as_encoded_bytes()))
    }

    fn new(domain: &[u8], identity: &[u8]) -> Self {
        let mut digest = Context::new(&SHA256);
        digest.update(b"codeyard-native-saved-sql-v1\0");
        digest.update(domain);
        digest.update(identity);
        Self(hex(digest.finish().as_ref()))
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SavedQuery {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) sql: String,
    revision: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredQuery {
    scope: Scope,
    query: SavedQuery,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Library {
    version: u8,
    entries: Vec<StoredQuery>,
}

pub(super) struct Store {
    directory: PathBuf,
    #[cfg(windows)]
    _directory_handle: File,
}

struct LibraryLock(File);

impl Drop for LibraryLock {
    fn drop(&mut self) {
        // A concurrent child may transiently inherit the descriptor before exec.
        let _ = self.0.unlock();
    }
}

impl Store {
    pub(super) fn open_default() -> io::Result<Self> {
        let state = crate::workbench::state_path().ok_or_else(|| io::Error::other("The local Dataflect state directory is unavailable."))?;
        let root = state.parent().ok_or_else(|| io::Error::other("The local Dataflect state directory is unavailable."))?;
        Self::open(&root.join("database-saved-queries"))
    }

    fn open(directory: &Path) -> io::Result<Self> {
        match directory.symlink_metadata() {
            Ok(metadata) if !metadata.is_dir() || is_reparse_point(&metadata) => return Err(invalid_library()),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        #[cfg(windows)]
        let _directory_handle = open_private_directory(directory)?;
        #[cfg(not(windows))]
        crate::fsutil::create_private_dir(directory)?;
        Ok(Self {
            directory: directory.canonicalize()?,
            #[cfg(windows)]
            _directory_handle,
        })
    }

    pub(super) fn list(&self, scope: &Scope) -> io::Result<Vec<SavedQuery>> {
        let mut entries: Vec<_> = self.load()?.entries.into_iter().filter_map(|entry| (&entry.scope == scope).then_some(entry.query)).collect();
        entries.sort_by_cached_key(|entry| entry.name.to_lowercase());
        Ok(entries)
    }

    pub(super) fn create(&self, scope: &Scope, name: &str, sql: &str) -> io::Result<SavedQuery> {
        let name = validate_name(name)?.to_owned();
        validate_sql(sql)?;
        self.update(|library| {
            if library.entries.len() >= MAX_ENTRIES || library.entries.iter().filter(|entry| &entry.scope == scope).count() >= MAX_PER_SCOPE {
                return Err(io::Error::other("Remove an unused saved query before saving another."));
            }
            ensure_available_name(&library.entries, scope, &name, None)?;
            let mut random = [0u8; 16];
            SystemRandom::new().fill(&mut random).map_err(|_| io::Error::other("Could not create a saved query identifier."))?;
            let id = hex(&random);
            if library.entries.iter().any(|entry| entry.query.id == id) {
                return Err(io::Error::other("Could not create a saved query identifier."));
            }
            let query = SavedQuery { id, name, sql: sql.into(), revision: 1 };
            library.entries.push(StoredQuery { scope: scope.clone(), query: query.clone() });
            Ok(query)
        })
    }

    pub(super) fn rename(&self, scope: &Scope, expected: &SavedQuery, name: &str) -> io::Result<SavedQuery> {
        let name = validate_name(name)?;
        self.update(|library| {
            let index = find_current(&library.entries, scope, expected)?;
            ensure_available_name(&library.entries, scope, name, Some(&expected.id))?;
            let query = &mut library.entries[index].query;
            revise(query)?;
            query.name = name.into();
            Ok(query.clone())
        })
    }

    pub(super) fn replace(&self, scope: &Scope, expected: &SavedQuery, sql: &str) -> io::Result<SavedQuery> {
        validate_sql(sql)?;
        self.update(|library| {
            let index = find_current(&library.entries, scope, expected)?;
            let query = &mut library.entries[index].query;
            revise(query)?;
            query.sql = sql.into();
            Ok(query.clone())
        })
    }

    pub(super) fn remove(&self, scope: &Scope, expected: &SavedQuery) -> io::Result<()> {
        self.update(|library| {
            let index = find_current(&library.entries, scope, expected)?;
            library.entries.remove(index);
            Ok(())
        })
    }

    fn load(&self) -> io::Result<Library> {
        let path = self.directory.join(LIBRARY_NAME);
        match path.symlink_metadata() {
            Ok(metadata) if !metadata.is_file() || is_reparse_point(&metadata) || metadata.len() > MAX_LIBRARY_BYTES => return Err(invalid_library()),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Library { version: VERSION, entries: Vec::new() }),
            Err(error) => return Err(error),
        }
        let mut options = OpenOptions::new();
        options.read(true);
        let file = open_regular(options, &path)?;
        let mut bytes = Vec::new();
        file.take(MAX_LIBRARY_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_LIBRARY_BYTES {
            return Err(invalid_library());
        }
        let library: Library = serde_json::from_slice(&bytes).map_err(|_| invalid_library())?;
        if library.version != VERSION || library.entries.len() > MAX_ENTRIES {
            return Err(invalid_library());
        }
        let mut ids = HashSet::new();
        let mut scoped_names = HashSet::new();
        let mut scope_counts = HashMap::new();
        for StoredQuery { scope, query } in &library.entries {
            let count = scope_counts.entry(scope).or_insert(0);
            *count += 1;
            if !valid_hex(&scope.0, 64)
                || !valid_hex(&query.id, 32)
                || query.revision == 0
                || validate_name(&query.name).ok() != Some(query.name.as_str())
                || validate_sql(&query.sql).is_err()
                || !ids.insert(&query.id)
                || !scoped_names.insert((scope, query.name.to_lowercase()))
                || *count > MAX_PER_SCOPE
            {
                return Err(invalid_library());
            }
        }
        Ok(library)
    }

    fn update<T>(&self, edit: impl FnOnce(&mut Library) -> io::Result<T>) -> io::Result<T> {
        let _lock = self.lock()?;
        let mut library = self.load()?;
        let result = edit(&mut library)?;
        let bytes = serde_json::to_vec(&library).map_err(|_| invalid_library())?;
        if bytes.len() as u64 > MAX_LIBRARY_BYTES {
            return Err(io::Error::other("The saved query library is full. Remove an unused query to make room."));
        }
        crate::fsutil::write_private_entry(&self.directory.join(LIBRARY_NAME), &bytes)?;
        Ok(result)
    }

    fn lock(&self) -> io::Result<LibraryLock> {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(windows)]
        share_read_write(&mut options);
        let file = open_regular(options, &self.directory.join(LOCK_NAME))?;
        // Lock a separate inode so publishing a new library cannot replace its lock.
        crate::fsutil::try_lock_settled(&file).map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => io::Error::new(io::ErrorKind::WouldBlock, "Another Dataflect window is saving a query. Try again."),
            std::fs::TryLockError::Error(error) => error,
        })?;
        Ok(LibraryLock(file))
    }
}

fn open_regular(mut options: OpenOptions, path: &Path) -> io::Result<File> {
    if path.symlink_metadata().is_ok_and(|metadata| !metadata.is_file() || is_reparse_point(&metadata)) {
        return Err(invalid_library());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).mode(0o600);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || is_reparse_point(&metadata) || metadata.len() > MAX_LIBRARY_BYTES {
        return Err(invalid_library());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 || metadata.mode() & 0o077 != 0 {
            return Err(invalid_library());
        }
    }
    #[cfg(windows)]
    check_single_link(&file)?;
    Ok(file)
}

fn is_reparse_point(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

#[cfg(windows)]
fn share_read_write(options: &mut OpenOptions) {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
    // Keep the directory and each held lock at its current name until the handle is closed.
    options.share_mode((FILE_SHARE_READ | FILE_SHARE_WRITE).0);
}

#[cfg(windows)]
fn open_private_directory(path: &Path) -> io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::{FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT};

    std::fs::create_dir_all(path)?;
    let mut options = OpenOptions::new();
    options.read(true).custom_flags((FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT).0);
    share_read_write(&mut options);
    let directory = options.open(path)?;
    let metadata = directory.metadata()?;
    if !metadata.is_dir() || is_reparse_point(&metadata) {
        return Err(invalid_library());
    }
    crate::fsutil::acl::protect_required(path, true)?;
    Ok(directory)
}

#[cfg(windows)]
fn check_single_link(file: &File) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};

    let mut information = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file owns the handle and information provides the writable buffer.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut information) }?;
    if information.nNumberOfLinks == 1 { Ok(()) } else { Err(invalid_library()) }
}

fn find_current(entries: &[StoredQuery], scope: &Scope, expected: &SavedQuery) -> io::Result<usize> {
    entries
        .iter()
        .position(|entry| &entry.scope == scope && &entry.query == expected)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "The saved query changed or was removed. Reopen the library and try again."))
}

fn ensure_available_name(entries: &[StoredQuery], scope: &Scope, name: &str, except_id: Option<&str>) -> io::Result<()> {
    let name = name.to_lowercase();
    if entries.iter().any(|entry| &entry.scope == scope && Some(entry.query.id.as_str()) != except_id && entry.query.name.to_lowercase() == name) {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "This connection already has a saved query with that name."));
    }
    Ok(())
}

fn revise(query: &mut SavedQuery) -> io::Result<()> {
    query.revision = query.revision.checked_add(1).ok_or_else(invalid_library)?;
    Ok(())
}

fn validate_name(name: &str) -> io::Result<&str> {
    let name = name.trim();
    if name.is_empty()
        || name.chars().count() > MAX_NAME_CHARS
        || name.chars().any(|ch| ext_manifest::is_deceptive(ch) || matches!(ch, '\u{2028}' | '\u{2029}'))
    {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Enter a saved query name of 1–80 printable characters."));
    }
    Ok(name)
}

fn validate_sql(sql: &str) -> io::Result<()> {
    if sql.len() > MAX_SQL_BYTES || sql.trim().is_empty() || sql.contains('\0') {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Enter SQL up to 128 KiB without NUL bytes."));
    }
    Ok(())
}

fn valid_hex(text: &str, length: usize) -> bool {
    text.len() == length && text.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn invalid_library() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "The saved query library is invalid or uses an unsupported version.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn finishing_the_library_operation_unlocks_inherited_descriptors() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let scope = Scope::remote("profile").unwrap();
        let lock = store.lock().unwrap();
        let inherited = lock.0.try_clone().unwrap();
        drop(lock);
        assert!(store.create(&scope, "New", "SELECT 1").is_ok());
        drop(inherited);
    }

    #[test]
    fn library_isolates_scopes_and_keeps_exact_drafts_and_ids() {
        let dir = tempfile::tempdir().unwrap();
        let directory = dir.path().join("library");
        let store = Store::open(&directory).unwrap();
        let production = Scope::remote("production-profile").unwrap();
        let sandbox = Scope::remote("sandbox-profile").unwrap();
        let sql = "  UPDATE İtems SET note = 'æ';\r\n-- kept verbatim\t\r\n";
        let query = store.create(&production, "  Audit  ", sql).unwrap();
        assert_eq!(query.name, "Audit");
        assert_eq!(store.create(&production, "audit", "SELECT 1").err().unwrap().kind(), io::ErrorKind::AlreadyExists);
        store.create(&sandbox, "Audit", "SELECT 2").unwrap();

        let reopened = Store::open(&directory).unwrap();
        let listed = reopened.list(&production).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, query.id);
        assert_eq!(listed[0].sql, sql);
        assert_eq!(reopened.remove(&sandbox, &query).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert!(!std::fs::read_to_string(directory.join(LIBRARY_NAME)).unwrap().contains("production-profile"));
    }

    #[test]
    fn existing_v1_saved_sql_preserves_profile_scope_and_revision_on_reload() {
        // The original v1 library stored the SHA-256 of the scoped profile ID.
        // Keep the fixture independent of the current serializer and scope encoder.
        const FIXTURE: &[u8] = br#"{
          "version": 1,
          "entries": [
            {
              "scope": "85062fd0a3ca123fb3d1e99121ece84cbdcc21b663ba9b1a76d67f9d5798998d",
              "query": {"id":"a00102030405060708090a0b0c0d0e0f","name":"Report","sql":"  SELECT '\u6771\u4eac';\r\n-- keep\t\r\n","revision":4}
            },
            {
              "scope": "be2005006f09b9892f9201aa4b68b1ee3de3d82bf379d871bea26a1dbaa36cfd",
              "query": {"id":"a01112131415161718191a1b1c1d1e1f","name":"Report","sql":"SELECT 2","revision":1}
            }
          ]
        }"#;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(LIBRARY_NAME);
        crate::fsutil::write_private(&path, FIXTURE).unwrap();
        let primary_scope = Scope::remote("profile/000102030405060708090a0b0c0d0e0f").unwrap();
        let second_scope = Scope::remote("profile/101112131415161718191a1b1c1d1e1f").unwrap();

        let store = Store::open(directory.path()).unwrap();
        let original = store.list(&primary_scope).unwrap().pop().unwrap();
        let second_query = store.list(&second_scope).unwrap().pop().unwrap();
        assert_eq!(original.id, "a00102030405060708090a0b0c0d0e0f");
        assert_eq!(original.name, "Report");
        assert_eq!(original.sql, "  SELECT '東京';\r\n-- keep\t\r\n");
        assert_eq!(original.revision, 4);
        assert_eq!(second_query.sql, "SELECT 2");
        assert_eq!(std::fs::read(&path).unwrap(), FIXTURE);

        let renamed = store.rename(&primary_scope, &original, "Weekly report").unwrap();
        assert_eq!(renamed.sql, original.sql);
        assert_eq!(renamed.revision, 5);
        assert_eq!(store.replace(&primary_scope, &original, "SELECT 3").err().unwrap().kind(), io::ErrorKind::NotFound);
        let updated = store.replace(&primary_scope, &renamed, " SELECT 'çağrı';\r\n").unwrap();
        drop(store);

        let reopened = Store::open(directory.path()).unwrap();
        let queries = reopened.list(&primary_scope).unwrap();
        assert_eq!(queries.len(), 1);
        assert_eq!(queries[0].id, original.id);
        assert_eq!(queries[0].name, "Weekly report");
        assert_eq!(queries[0].sql, " SELECT 'çağrı';\r\n");
        assert_eq!(queries[0].revision, 6);
        assert!(queries[0] == updated);
        assert!(reopened.list(&second_scope).unwrap() == [second_query]);
    }

    #[test]
    fn compare_and_swap_rejects_old_query_revisions() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let scope = Scope::remote("profile").unwrap();
        let first = store.create(&scope, "First", "SELECT 1").unwrap();
        let renamed = store.rename(&scope, &first, "Second").unwrap();
        let restored = store.rename(&scope, &renamed, "First").unwrap();
        assert_eq!(first.id, restored.id);
        assert_eq!(store.remove(&scope, &first).unwrap_err().kind(), io::ErrorKind::NotFound);
        let changed = store.replace(&scope, &restored, "SELECT 2").unwrap();
        assert_eq!(changed.name, restored.name);
        assert_eq!(changed.id, restored.id);
        store.remove(&scope, &changed).unwrap();
        assert!(store.list(&scope).unwrap().is_empty());
    }

    #[test]
    fn refuses_a_competing_writer_and_preserves_corrupt_state() {
        let dir = tempfile::tempdir().unwrap();
        let a = Store::open(dir.path()).unwrap();
        let b = Store::open(dir.path()).unwrap();
        let scope = Scope::remote("profile").unwrap();
        let lock = a.lock().unwrap();
        assert_eq!(b.create(&scope, "Test", "SELECT 1").err().unwrap().kind(), io::ErrorKind::WouldBlock);
        drop(lock);
        b.create(&scope, "Test", "SELECT 1").unwrap();
        let path = dir.path().join(LIBRARY_NAME);
        let corrupt = br#"{"version":2,"entries":[]}"#;
        crate::fsutil::write_private(&path, corrupt).unwrap();
        assert_eq!(a.create(&scope, "Other", "SELECT 2").err().unwrap().kind(), io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read(path).unwrap(), corrupt);
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn refuses_hard_linked_catalog_and_lock() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("library")).unwrap();
        let scope = Scope::remote("profile").unwrap();
        let original = store.create(&scope, "Original", "SELECT 1").unwrap();
        let library = store.directory.join(LIBRARY_NAME);
        let library_alias = dir.path().join("library-alias");
        std::fs::hard_link(&library, &library_alias).unwrap();
        let bytes = std::fs::read(&library_alias).unwrap();
        assert_eq!(store.list(&scope).err().unwrap().kind(), io::ErrorKind::InvalidData);
        assert_eq!(store.remove(&scope, &original).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read(&library_alias).unwrap(), bytes);
        std::fs::remove_file(library_alias).unwrap();
        assert!(store.list(&scope).unwrap().as_slice() == std::slice::from_ref(&original));

        let lock = store.directory.join(LOCK_NAME);
        let lock_alias = dir.path().join("lock-alias");
        std::fs::hard_link(lock, &lock_alias).unwrap();
        assert_eq!(store.remove(&scope, &original).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert!(std::fs::read(lock_alias).unwrap().is_empty());
        assert!(store.list(&scope).unwrap() == [original]);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_a_symlink_swapped_in_after_loading_the_library() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("library")).unwrap();
        let scope = Scope::remote("profile").unwrap();
        store.create(&scope, "Original", "SELECT 1").unwrap();
        let library = store.directory.join(LIBRARY_NAME);
        let target = dir.path().join("unrelated");
        let prior = dir.path().join("original");
        std::fs::write(&target, b"preserve unrelated bytes").unwrap();
        let original = std::fs::read(&library).unwrap();

        let result = store.update(|catalog| {
            catalog.entries.clear();
            std::fs::rename(&library, &prior)?;
            std::os::unix::fs::symlink(&target, &library)?;
            Ok(())
        });
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read(target).unwrap(), b"preserve unrelated bytes");
        assert_eq!(std::fs::read(prior).unwrap(), original);
        assert!(std::fs::symlink_metadata(library).unwrap().is_symlink());
    }

    #[test]
    fn utf8_byte_limit_preserves_exact_payload() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let scope = Scope::remote("profile").unwrap();
        let sql = format!("--{}", "é".repeat((MAX_SQL_BYTES - 2) / 2));
        assert_eq!(store.create(&scope, "Full", &sql).unwrap().sql, sql);
        assert!(store.create(&scope, "Too long", &(sql + "x")).is_err());
        assert!(store.create(&scope, "NUL", "SELECT '\0'").is_err());
        assert!(store.create(&scope, "Name\u{202e}", "SELECT 1").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn sqlite_file_aliases_share_scope_and_library_refuses_non_private_files() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = tempfile::tempdir().unwrap();
        let actual = dir.path().join("data.sqlite");
        let alias = dir.path().join("alias.sqlite");
        std::fs::write(&actual, b"fixture").unwrap();
        symlink(&actual, &alias).unwrap();
        let scope = Scope::sqlite(&actual).unwrap();
        assert!(scope == Scope::sqlite(&alias).unwrap());
        assert!(scope != Scope::remote(actual.to_str().unwrap()).unwrap());
        assert!(Scope::sqlite(dir.path()).is_err());

        let directory = dir.path().join("private");
        let store = Store::open(&directory).unwrap();
        store.create(&scope, "Example", "SELECT 1").unwrap();
        let path = directory.join(LIBRARY_NAME);
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(store.list(&scope).is_err());
        std::fs::remove_file(&path).unwrap();
        symlink(&actual, path).unwrap();
        assert!(store.list(&scope).is_err());
        assert_eq!(std::fs::read(actual).unwrap(), b"fixture");
    }
}
