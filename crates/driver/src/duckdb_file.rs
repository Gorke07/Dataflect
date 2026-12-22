//! Opening a DuckDB file for one request: the path check, the file header check, the locked-down configuration and
//! the worker thread that runs DuckDB within the operation's budget.
//!
//! DuckDB runs in this process, never in the app, so its C++ code and any crash stay out of the app. Every request
//! opens the file anew, read-only, on its own thread, and closes it when the request ends.
//!
//! The configuration is the guarantee that a request only reads the chosen file, whatever SQL it runs:
//!
//! - `access_mode=READ_ONLY`: DuckDB refuses every write to the file, and never writes a WAL or checkpoints it.
//! - `temp_directory=''`: no spill files. The default is a `.tmp` directory beside the user's file; a large sort now
//!   fails within `memory_limit` instead of writing there.
//! - `autoinstall_known_extensions=false`, `autoload_known_extensions=false`, `allow_community_extensions=false`,
//!   `allow_unsigned_extensions=false`: no extension is downloaded or loaded. Only the statically linked ones exist
//!   (core and `json`).
//! - `enable_external_access=false`: no file or URL other than the database itself is read or written: `read_csv`,
//!   `read_text`, `glob`, `COPY`, `EXPORT DATABASE`, `ATTACH`, `INSTALL`/`LOAD` of an extension file, secrets and the
//!   extension directory are all refused by DuckDB.
//! - `memory_limit` and `threads` bound what one request can take from the machine.
//! - `lock_configuration=true`, last: a statement cannot change any of the above (`SET`, `RESET`, `PRAGMA`).
//!
//! DuckDB applies the options in the order they are given (`duckdb_set_config`), and refuses to change
//! `temp_directory` once external access is off, so the order below matters. Verified against the bundled DuckDB
//! v2.0.1 (`crates/driver/tests/live_duckdb.rs`).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use duckdb::{AccessMode, Config, Connection, InterruptHandle};

use crate::issue::Issue;
use crate::postgres::Limits;
use crate::source::Source;

/// The longest path accepted, in bytes (macOS `PATH_MAX` is 1024, Linux 4096).
const PATH_LIMIT: usize = 4096;
/// A DuckDB file starts with its main header block and two database header blocks of 4 KiB each.
const HEADER_BLOCK: usize = 4096;
const MINIMUM_SIZE: u64 = 3 * HEADER_BLOCK as u64;
/// The main header: an 8-byte block checksum, the magic bytes, the storage version and four flag words
/// (`MainHeader` in DuckDB's `storage_info.hpp`).
const MAGIC_OFFSET: usize = 8;
const MAGIC: &[u8; 4] = b"DUCK";
const VERSION_OFFSET: usize = 12;
const FLAGS_OFFSET: usize = 20;
/// `MainHeader::ENCRYPTED_DATABASE_FLAG` in the first flag word.
const ENCRYPTED_FLAG: u64 = 1;
/// The storage versions the bundled DuckDB v2.0.1 reads in the main header (`VERSION_NUMBER_LOWER` to
/// `VERSION_NUMBER_UPPER`: DuckDB v0.10 to v2.0), and `MainHeader::DEPRECATED_VERSION_NUMBER`, which files written
/// by v2.0 and later carry there, with the real version in the database header that DuckDB itself checks.
const STORAGE_VERSIONS: std::ops::RangeInclusive<u64> = 64..=69;
const DEPRECATED_VERSION: u64 = 999;
/// SQLite's header, for the `.db` files the picker also offers.
const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
/// The memory one request may use before DuckDB fails it (nothing spills to disk).
const MEMORY_LIMIT: &str = "2GB";
/// The most threads one request uses.
const THREAD_LIMIT: usize = 4;
/// How long a stopped request waits for DuckDB to notice its interrupt and return, so the process does not exit
/// while DuckDB still runs a query.
const INTERRUPT_GRACE: Duration = Duration::from_secs(2);

/// Whether the connection is one this driver reads DuckDB with: a read-only file and nothing a server connection
/// has.
pub(crate) fn valid_source(source: &Source) -> bool {
    source.engine == "duckdb"
        && source.read_only
        && source.path().is_some_and(|path| !path.is_empty())
        && source.host.is_empty()
        && source.port == 0
        && source.database.is_empty()
        && source.user.is_empty()
        && source.password.is_empty()
        && source.ca_certificate_pem.is_none()
        && !source.has_client_identity()
        && source.client_certificate_pem.is_none()
        && source.client_private_key_pem.is_none()
        && !source.uses_ssh()
        && source.ssh_bastion.is_none()
        && !source.has_session_time_zone()
        && source.local_plaintext.is_none()
}

/// The path of a DuckDB connection when it names a regular file the driver may open: absolute, canonical (no
/// symbolic link anywhere in it, no `.` or `..`), not a link itself. The app canonicalizes the path the user picks,
/// as it does for a local SQLite file, so a path that differs from its canonical form was not chosen in the app.
pub(crate) fn checked_path(source: &Source) -> Result<PathBuf, Issue> {
    let text = source.path().unwrap_or_default();
    if text.is_empty() || text.len() > PATH_LIMIT || text.contains('\0') {
        return Err(Issue::FileUnavailable);
    }
    let path = Path::new(text);
    if !path.is_absolute() {
        return Err(Issue::FileUnavailable);
    }
    let metadata = std::fs::symlink_metadata(path).map_err(file_issue)?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(Issue::FileUnavailable);
    }
    // Compared as bytes: `Path` equality skips `.` components, so `/a/./b` would equal `/a/b`.
    if std::fs::canonicalize(path).map_err(file_issue)?.as_os_str() != path.as_os_str() {
        return Err(Issue::FileUnavailable);
    }
    check_header(path)?;
    Ok(path.to_path_buf())
}

fn file_issue(error: std::io::Error) -> Issue {
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => Issue::PermissionDenied,
        _ => Issue::FileUnavailable,
    }
}

/// Read the main header without following a link, and refuse what the bundled DuckDB cannot read before it tries:
/// another kind of file, a storage version outside its range, an encrypted file.
fn check_header(path: &Path) -> Result<(), Issue> {
    use std::io::Read;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Never a FIFO or device that blocks, never a link swapped in after the check above.
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options.open(path).map_err(file_issue)?;
    let metadata = file.metadata().map_err(file_issue)?;
    if !metadata.is_file() {
        return Err(Issue::FileUnavailable);
    }
    let mut header = [0u8; HEADER_BLOCK];
    let read = file.read(&mut header).map_err(file_issue)?;
    header_issue(&header[..read], metadata.len())
}

/// The verdict on a file's first bytes and its size.
fn header_issue(header: &[u8], size: u64) -> Result<(), Issue> {
    if header.starts_with(SQLITE_MAGIC) || size < MINIMUM_SIZE || header.len() < FLAGS_OFFSET + 8 || &header[MAGIC_OFFSET..VERSION_OFFSET] != MAGIC {
        return Err(Issue::NotDuckDb);
    }
    let word = |offset: usize| u64::from_le_bytes(header[offset..offset + 8].try_into().unwrap_or_default());
    let version = word(VERSION_OFFSET);
    if !STORAGE_VERSIONS.contains(&version) && version != DEPRECATED_VERSION || word(FLAGS_OFFSET) & ENCRYPTED_FLAG != 0 {
        return Err(Issue::UnsupportedDuckDbStorage);
    }
    Ok(())
}

/// The locked-down configuration of the module description, in the order DuckDB needs.
fn config() -> duckdb::Result<Config> {
    let threads = std::thread::available_parallelism().map_or(1, usize::from).min(THREAD_LIMIT);
    Config::default()
        .access_mode(AccessMode::ReadOnly)?
        .with("temp_directory", "")?
        .with("autoinstall_known_extensions", "false")?
        .with("autoload_known_extensions", "false")?
        .with("allow_community_extensions", "false")?
        .with("allow_unsigned_extensions", "false")?
        .enable_external_access(false)?
        .with("memory_limit", MEMORY_LIMIT)?
        .with("threads", threads.to_string())?
        .with("lock_configuration", "true")
}

/// The text of a DuckDB error: DuckDB writes `<Type> Error: <message>`.
fn message(error: &duckdb::Error) -> String {
    match error {
        duckdb::Error::DuckDBFailure(_, Some(message)) => message.clone(),
        error => error.to_string(),
    }
}

/// The issue for a failure to open the file. DuckDB's open errors carry no code, only their text; the texts matched
/// here are those of the bundled DuckDB v2.0.1 (`single_file_block_manager.cpp`, `local_file_system.cpp`).
pub(crate) fn open_issue(text: &str) -> Issue {
    if text.contains("Could not set lock on file") {
        Issue::DuckDbFileLocked
    } else if text.contains("Trying to read a database file with storage version")
        || text.contains("Unsupported Storage Version")
        || text.contains("Cannot open encrypted database")
    {
        Issue::UnsupportedDuckDbStorage
    } else if text.contains("not a valid DuckDB database file") || text.contains("Corrupt database file") || text.starts_with("Data Corruption Error") {
        Issue::NotDuckDb
    } else if text.contains("Permission denied") {
        Issue::PermissionDenied
    } else {
        Issue::Failed
    }
}

/// The issue for a failed statement, by DuckDB's error type. The text itself never leaves the driver: it can quote
/// file paths and data.
pub(crate) fn statement_issue(error: &duckdb::Error) -> Issue {
    let text = message(error);
    if text.starts_with("Parser Error:") || text.starts_with("Syntax Error:") {
        Issue::SyntaxError
    } else if text.starts_with("Permission Error:") || text.contains("attached in read-only mode") || text.contains("the configuration has been locked") {
        // A refused file, URL, extension, write or setting: what the configuration exists to refuse.
        Issue::PermissionDenied
    } else if text.starts_with("INTERRUPT Error:") {
        // Only `run` interrupts, and it reports why (timeout or cancellation) itself.
        Issue::Cancelled
    } else {
        Issue::Failed
    }
}

/// One request's open connection to the file.
pub(crate) struct Session {
    pub(crate) conn: Connection,
}

/// Run `work` on a fresh read-only connection to the source's file, on a thread of its own, within `budget`, and
/// stopped by SIGTERM or the cancellation event. A stopped request interrupts DuckDB's running statement and waits
/// briefly for DuckDB to return before it answers, so the process never exits with DuckDB mid-query.
pub(crate) async fn run<T: Send + 'static>(
    source: &Source,
    budget: Duration,
    work: impl FnOnce(&Session) -> Result<T, Issue> + Send + 'static,
) -> Result<T, Issue> {
    let path = checked_path(source)?;
    let deadline = tokio::time::Instant::now() + budget;
    let interrupt: Arc<Mutex<Option<Arc<InterruptHandle>>>> = Arc::default();
    let (sender, mut receiver) = tokio::sync::oneshot::channel();
    let handle = interrupt.clone();
    std::thread::Builder::new()
        .name("duckdb".into())
        .spawn(move || {
            let result = (|| {
                let conn = Connection::open_with_flags(&path, config().map_err(|_| Issue::Failed)?).map_err(|error| open_issue(&message(&error)))?;
                if let Ok(mut slot) = handle.lock() {
                    *slot = Some(conn.interrupt_handle());
                }
                let session = Session { conn };
                let result = work(&session);
                if let Ok(mut slot) = handle.lock() {
                    *slot = None;
                }
                result
            })();
            let _ = sender.send(result);
        })
        .map_err(|_| Issue::Failed)?;
    let mut limits = Limits::new(deadline.into_std(), true);
    // Whether the DuckDB thread answered; a oneshot receiver must not be polled again once it has.
    let mut answered = false;
    let result = limits
        .run(async {
            let result = (&mut receiver).await.unwrap_or(Err(Issue::Failed));
            answered = true;
            result
        })
        .await;
    if !answered {
        // Stopped by the budget, SIGTERM or the cancellation event while DuckDB still works: interrupt its statement
        // and give it a moment to return, so the process does not exit with DuckDB mid-query. DuckDB notices an
        // interrupt between vectors; an open still reading the file cannot be interrupted and is left to the exit.
        if let Ok(slot) = interrupt.lock()
            && let Some(handle) = slot.as_ref()
        {
            handle.interrupt();
        }
        let _ = tokio::time::timeout(INTERRUPT_GRACE, &mut receiver).await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The hard guarantee under the driver's statement check: on a connection opened with [`config`], DuckDB itself
    /// refuses writes, other files, extensions and changes of the configuration, and what it allows changes no byte.
    #[test]
    fn duckdb_refuses_what_the_configuration_forbids() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("app.duckdb");
        let other = dir.path().join("other.duckdb");
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("CREATE TABLE t (a INTEGER); INSERT INTO t VALUES (1); CHECKPOINT;").unwrap();
        drop(writer);
        Connection::open(&other).unwrap().execute_batch("CREATE TABLE o (a INTEGER);").unwrap();
        let before = std::fs::read(&path).unwrap();
        let conn = Connection::open_with_flags(&path, config().unwrap()).unwrap();
        let out = dir.path().join("out.csv");
        let out = out.to_str().unwrap();
        for (sql, kind) in [
            ("SET enable_external_access = true".to_owned(), Issue::PermissionDenied),
            ("RESET lock_configuration".to_owned(), Issue::PermissionDenied),
            ("SET autoload_known_extensions = true".to_owned(), Issue::PermissionDenied),
            ("SET temp_directory = '/tmp'".to_owned(), Issue::PermissionDenied),
            (format!("COPY t TO '{out}'"), Issue::PermissionDenied),
            (format!("EXPORT DATABASE '{}'", dir.path().join("dump").display()), Issue::PermissionDenied),
            (format!("ATTACH '{}' AS other_db", other.display()), Issue::PermissionDenied),
            ("INSTALL httpfs".to_owned(), Issue::PermissionDenied),
            ("SELECT * FROM read_text('/etc/passwd')".to_owned(), Issue::PermissionDenied),
            ("INSERT INTO t VALUES (2)".to_owned(), Issue::PermissionDenied),
            ("CREATE TABLE made (a INTEGER)".to_owned(), Issue::PermissionDenied),
            ("LOAD httpfs".to_owned(), Issue::PermissionDenied),
            ("ATTACH ':memory:' AS m".to_owned(), Issue::Failed),
        ] {
            let error = conn.execute_batch(&sql).unwrap_err();
            assert_eq!(statement_issue(&error), kind, "{sql}: {}", message(&error));
        }
        // Allowed, and harmless: a temporary table lives in memory, a checkpoint of an unchanged file writes nothing.
        conn.execute_batch("CREATE TEMP TABLE scratch (a INTEGER); INSERT INTO scratch VALUES (1); CHECKPOINT; FORCE CHECKPOINT;").unwrap();
        drop(conn);
        assert_eq!(std::fs::read(&path).unwrap(), before, "the file changed");
        let mut names: Vec<String> = std::fs::read_dir(dir.path()).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        assert_eq!(names, ["app.duckdb", "other.duckdb"], "nothing was written beside the files");
    }

    fn header(version: u64, flags: u64) -> Vec<u8> {
        let mut bytes = vec![0u8; HEADER_BLOCK];
        bytes[MAGIC_OFFSET..VERSION_OFFSET].copy_from_slice(MAGIC);
        bytes[VERSION_OFFSET..FLAGS_OFFSET].copy_from_slice(&version.to_le_bytes());
        bytes[FLAGS_OFFSET..FLAGS_OFFSET + 8].copy_from_slice(&flags.to_le_bytes());
        bytes
    }

    #[test]
    fn headers_are_checked_before_duckdb_reads_them() {
        let size = MINIMUM_SIZE;
        for version in [64, 65, 67, 69, 999] {
            assert_eq!(header_issue(&header(version, 0), size), Ok(()), "{version}");
        }
        for version in [0, 1, 39, 51, 63, 70, 998, 1000, u64::MAX] {
            assert_eq!(header_issue(&header(version, 0), size), Err(Issue::UnsupportedDuckDbStorage), "{version}");
        }
        assert_eq!(header_issue(&header(999, ENCRYPTED_FLAG), size), Err(Issue::UnsupportedDuckDbStorage));
        // A SQLite file, a short file, other bytes.
        let mut sqlite = header(999, 0);
        sqlite[..16].copy_from_slice(SQLITE_MAGIC);
        assert_eq!(header_issue(&sqlite, size), Err(Issue::NotDuckDb));
        assert_eq!(header_issue(&header(999, 0), size - 1), Err(Issue::NotDuckDb));
        assert_eq!(header_issue(&header(999, 0)[..20], size), Err(Issue::NotDuckDb));
        let mut other = header(999, 0);
        other[MAGIC_OFFSET] = b'X';
        assert_eq!(header_issue(&other, size), Err(Issue::NotDuckDb));
        assert_eq!(header_issue(&[], 0), Err(Issue::NotDuckDb));
    }

    fn source(path: &str) -> Source {
        serde_json::from_value(serde_json::json!({"engine": "duckdb", "path": path, "read_only": true})).unwrap()
    }

    #[test]
    fn only_read_only_file_connections_are_read() {
        assert!(valid_source(&source("/data/a.duckdb")));
        for (key, setting) in [
            ("read_only", serde_json::json!(false)),
            ("engine", serde_json::json!("postgres")),
            ("path", serde_json::json!("")),
            ("host", serde_json::json!("db")),
            ("port", serde_json::json!(5432)),
            ("database", serde_json::json!("main")),
            ("user", serde_json::json!("u")),
            ("password", serde_json::json!("p")),
            ("ca_certificate_pem", serde_json::json!("x")),
            ("client_certificate_pem", serde_json::json!("x")),
            ("client_private_key_pem", serde_json::json!("x")),
            ("ssh_bastion", serde_json::json!("jump")),
            ("ssh_jumps", serde_json::json!(["a"])),
            ("mysql_session_time_zone", serde_json::json!("+00:00")),
            ("local_plaintext", serde_json::json!(false)),
        ] {
            let mut value = serde_json::json!({"engine": "duckdb", "path": "/data/a.duckdb", "read_only": true});
            value[key] = setting;
            let source: Source = serde_json::from_value(value).unwrap();
            assert!(!valid_source(&source), "{key}");
        }
    }
}
