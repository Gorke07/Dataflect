//! Create a verified and standalone SQLite copy without replacing a database.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::time::{Duration, Instant};

use rusqlite::backup::{Backup, StepResult};
use rusqlite::config::DbConfig;
use rusqlite::{Connection, OpenFlags};

use crate::{QueryCancellation, SqliteFileIdentity};

const COPY_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const SQLITE_HEADER: &[u8; 16] = b"SQLite format 3\0";
const SIDECARS: [&str; 3] = ["-journal", "-wal", "-shm"];

/// A failed SQLite backup or restore to a new file.
#[derive(Debug)]
pub enum SqliteRecoveryError {
    Cancelled,
    TimedOut,
    DestinationExists,
    SourceInvalid,
    SourceChanged,
    VerificationFailed,
    Io(io::Error),
    Sqlite(rusqlite::Error),
}

impl From<io::Error> for SqliteRecoveryError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusqlite::Error> for SqliteRecoveryError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

/// Copy a live SQLite database or verified backup into a fresh, standalone file.
/// SQLite takes the consistent copy through its online backup API. The new file
/// is published after integrity and foreign key checks pass.
///
/// # Errors
/// Returns an error if the source is invalid, the destination or one of its
/// sidecars already exists, verification fails, or the copy cannot finish.
pub fn sqlite_recovery_copy(source: &Path, destination: &Path, cancellation: &QueryCancellation) -> Result<(), SqliteRecoveryError> {
    recovery_copy(source, destination, cancellation, None)
}

/// Copy a SQLite database while checking the identity selected by the caller.
///
/// # Errors
/// Reports the same errors as [`sqlite_recovery_copy`] and returns
/// [`SqliteRecoveryError::SourceChanged`] if the source is no longer the selected file.
pub fn sqlite_recovery_copy_from_identity(
    source: &Path,
    destination: &Path,
    cancellation: &QueryCancellation,
    expected: &SqliteFileIdentity,
) -> Result<(), SqliteRecoveryError> {
    recovery_copy(source, destination, cancellation, Some(expected))
}

fn recovery_copy(
    source_path: &Path,
    destination: &Path,
    cancellation: &QueryCancellation,
    expected: Option<&SqliteFileIdentity>,
) -> Result<(), SqliteRecoveryError> {
    let deadline = Instant::now() + COPY_TIMEOUT;
    check_running(cancellation, deadline)?;

    let name = destination.file_name().ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let parent = destination.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or_else(|| Path::new(".")).canonicalize()?;
    let destination = parent.join(name);
    check_unused_destination(&parent, name)?;

    check_source_identity(source_path, expected)?;
    let source = source_path.canonicalize();
    check_source_identity(source_path, expected)?;
    let source = source?;
    let check_source = || -> Result<(), SqliteRecoveryError> {
        check_source_identity(source_path, expected)?;
        if source != source_path {
            check_source_identity(&source, expected)?;
        }
        Ok(())
    };
    check_source()?;
    reject_source_sidecar(&source, &destination)?;
    if !source.metadata()?.is_file() {
        return Err(SqliteRecoveryError::SourceInvalid);
    }
    let mut source_file = File::open(&source)?;
    if !source_file.metadata()?.is_file() {
        return Err(SqliteRecoveryError::SourceInvalid);
    }
    let mut header = [0; SQLITE_HEADER.len()];
    match source_file.read_exact(&mut header) {
        Ok(()) if &header == SQLITE_HEADER => {}
        Ok(()) => return Err(SqliteRecoveryError::SourceInvalid),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Err(SqliteRecoveryError::SourceInvalid),
        Err(error) => return Err(error.into()),
    }

    drop(source_file);
    let mut staging = tempfile::Builder::new();
    staging.prefix(".dataflect-sqlite-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        staging.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let stage = staging.tempdir_in(&parent)?;
    let file = tempfile::NamedTempFile::new_in(stage.path())?;
    check_source()?;
    let connection = Connection::open_with_flags(&source, OpenFlags::SQLITE_OPEN_READ_ONLY);
    check_source()?;
    let copied = connection.map_err(SqliteRecoveryError::from).and_then(|connection| build_copy(&connection, file.path(), cancellation, deadline));
    check_source()?;
    copied.map_err(|error| check_running(cancellation, deadline).err().unwrap_or(error))?;
    file.as_file().sync_all()?;
    check_unused_destination(&parent, name)?;
    check_running(cancellation, deadline)?;
    check_source()?;
    file.persist_noclobber(destination)
        .map_err(|failure| if failure.error.kind() == io::ErrorKind::AlreadyExists { SqliteRecoveryError::DestinationExists } else { failure.error.into() })?;
    // A complete file already exists if directory synchronization is unsupported.
    #[cfg(unix)]
    let _ = File::open(parent).and_then(|directory| directory.sync_all());
    Ok(())
}

fn check_source_identity(path: &Path, expected: Option<&SqliteFileIdentity>) -> Result<(), SqliteRecoveryError> {
    if expected.is_some_and(|expected| SqliteFileIdentity::read(path).ok().as_ref() != Some(expected)) {
        return Err(SqliteRecoveryError::SourceChanged);
    }
    Ok(())
}

fn build_copy(source: &Connection, destination: &Path, cancellation: &QueryCancellation, deadline: Instant) -> Result<(), SqliteRecoveryError> {
    source.busy_timeout(Duration::from_millis(100))?;
    let mut target = Connection::open_with_flags(destination, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    target.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
    {
        let backup = Backup::new(source, &mut target)?;
        loop {
            check_running(cancellation, deadline)?;
            match backup.step(128)? {
                StepResult::Done => break,
                StepResult::More => {}
                _ => std::thread::sleep(Duration::from_millis(20)),
            }
        }
    }
    let cancellation = cancellation.clone();
    target.progress_handler(1_000, Some(move || cancellation.is_cancelled() || Instant::now() >= deadline))?;
    let journal: String = target.query_row("PRAGMA main.journal_mode = DELETE", [], |row| row.get(0))?;
    if journal != "delete" {
        return Err(SqliteRecoveryError::VerificationFailed);
    }
    target.pragma_update(None, "query_only", true)?;
    let mut integrity = target.prepare("PRAGMA main.integrity_check(1)")?;
    let mut findings = integrity.query([])?;
    if findings.next()?.map(|row| row.get::<_, String>(0)).transpose()?.as_deref() != Some("ok") || findings.next()?.is_some() {
        return Err(SqliteRecoveryError::VerificationFailed);
    }
    let mut references = target.prepare("PRAGMA main.foreign_key_check")?;
    if references.query([])?.next()?.is_some() {
        return Err(SqliteRecoveryError::VerificationFailed);
    }
    Ok(())
}

fn check_running(cancellation: &QueryCancellation, deadline: Instant) -> Result<(), SqliteRecoveryError> {
    if cancellation.is_cancelled() {
        return Err(SqliteRecoveryError::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(SqliteRecoveryError::TimedOut);
    }
    Ok(())
}

fn check_unused_destination(parent: &Path, name: &std::ffi::OsStr) -> Result<(), SqliteRecoveryError> {
    for suffix in std::iter::once("").chain(SIDECARS) {
        let mut candidate = OsString::from(name);
        candidate.push(suffix);
        match parent.join(candidate).symlink_metadata() {
            Ok(_) => return Err(SqliteRecoveryError::DestinationExists),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn reject_source_sidecar(source: &Path, destination: &Path) -> Result<(), SqliteRecoveryError> {
    if source.parent() == destination.parent()
        && let (Some(source), Some(destination)) = (source.file_name(), destination.file_name())
    {
        for suffix in SIDECARS {
            let mut candidate = OsString::from(source);
            candidate.push(suffix);
            if candidate.eq_ignore_ascii_case(destination) {
                return Err(SqliteRecoveryError::DestinationExists);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_recovery_round_trips_wal_rows_schema_and_constraints() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.sqlite");
        let backup = directory.path().join("backup.sqlite");
        let restored = directory.path().join("restored.sqlite");
        let db = Connection::open(&source).unwrap();
        db.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; PRAGMA foreign_keys=ON;
             CREATE TABLE accounts (tenant INTEGER, id INTEGER, PRIMARY KEY(tenant, id));
             CREATE TABLE records (tenant INTEGER, id INTEGER, qty INTEGER CHECK(qty > 0), label TEXT, data BLOB,
               FOREIGN KEY (tenant, id) REFERENCES accounts(tenant, id));
             CREATE UNIQUE INDEX records_key ON records (id, tenant);
             CREATE VIEW record_names AS SELECT label FROM records;
             INSERT INTO accounts VALUES (4,7), (4,8);
             INSERT INTO records VALUES (4,7,1,'İstanbul',X'00FF'), (4,8,2,NULL,X'');",
        )
        .unwrap();
        assert!(source.with_file_name("source.sqlite-wal").exists());
        let cancel = QueryCancellation::default();
        sqlite_recovery_copy(&source, &backup, &cancel).unwrap();
        db.execute("DELETE FROM records", []).unwrap();
        sqlite_recovery_copy(&backup, &restored, &cancel).unwrap();

        assert!(!restored.with_file_name("restored.sqlite-wal").exists());
        let recovered = Connection::open(&restored).unwrap();
        let rows = recovered
            .prepare("SELECT label, data FROM records ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get::<_, Option<String>>(0)?, row.get::<_, Vec<u8>>(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(rows, vec![(Some("İstanbul".into()), vec![0, 255]), (None, vec![])]);
        assert_eq!(
            recovered.query_row("SELECT count(*) FROM sqlite_schema WHERE name IN ('records_key', 'record_names')", [], |row| row.get::<_, u32>(0)).unwrap(),
            2
        );
        recovered.execute_batch("PRAGMA foreign_keys=ON;").unwrap();
        assert!(recovered.execute("INSERT INTO records VALUES (5,1,1,'unreferenced',X'')", []).is_err());
        assert!(recovered.execute("UPDATE records SET qty=0", []).is_err());
        assert!(recovered.execute("INSERT INTO records VALUES (4,7,1,'duplicate',X'')", []).is_err());
    }

    #[test]
    fn sqlite_recovery_refuses_corrupt_sources_and_existing_paths_without_publishing() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("source.sqlite");
        let target = directory.path().join("restore.sqlite");
        let target_wal = directory.path().join("restore.sqlite-wal");
        let cancel = QueryCancellation::default();

        std::fs::write(&source, "not a database").unwrap();
        assert!(matches!(sqlite_recovery_copy(&source, &target, &cancel), Err(SqliteRecoveryError::SourceInvalid)));
        assert!(!target.exists());
        std::fs::remove_file(&source).unwrap();
        let db = Connection::open(&source).unwrap();
        db.execute_batch(
            "PRAGMA foreign_keys=OFF;
             CREATE TABLE parent(id INTEGER PRIMARY KEY);
             CREATE TABLE child(id INTEGER REFERENCES parent(id));
             INSERT INTO child VALUES (3);",
        )
        .unwrap();
        assert!(matches!(sqlite_recovery_copy(&source, &target, &cancel), Err(SqliteRecoveryError::VerificationFailed)));
        assert!(!target.exists());
        assert!(!directory.path().read_dir().unwrap().any(|entry| entry.unwrap().file_name().to_string_lossy().starts_with(".dataflect-sqlite-")));

        db.execute("INSERT INTO parent VALUES (3)", []).unwrap();
        std::fs::write(&target_wal, b"existing WAL").unwrap();
        assert!(matches!(sqlite_recovery_copy(&source, &target, &cancel), Err(SqliteRecoveryError::DestinationExists)));
        assert_eq!(std::fs::read(&target_wal).unwrap(), b"existing WAL");
        std::fs::remove_file(&target_wal).unwrap();
        std::fs::write(&target, b"do not replace").unwrap();
        assert!(matches!(sqlite_recovery_copy(&source, &target, &cancel), Err(SqliteRecoveryError::DestinationExists)));
        assert_eq!(std::fs::read(&target).unwrap(), b"do not replace");
        std::fs::remove_file(&target).unwrap();
        cancel.cancel();
        assert!(matches!(sqlite_recovery_copy(&source, &target, &cancel), Err(SqliteRecoveryError::Cancelled)));
        assert!(!target.exists());
    }

    #[test]
    fn sqlite_recovery_rejects_a_replacement_at_the_selected_path() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("selected.sqlite");
        let original = directory.path().join("original.sqlite");
        let destination = directory.path().join("backup.sqlite");
        let cancel = QueryCancellation::default();
        let create = |path: &Path, id: i64| {
            let connection = Connection::open(path).unwrap();
            connection.execute_batch("CREATE TABLE records(id INTEGER PRIMARY KEY);").unwrap();
            connection.execute("INSERT INTO records VALUES (?)", [id]).unwrap();
        };

        create(&source, 42);
        let identity = SqliteFileIdentity::read(&source).unwrap();
        std::fs::rename(&source, &original).unwrap();
        create(&source, 99);

        assert!(matches!(sqlite_recovery_copy_from_identity(&source, &destination, &cancel, &identity), Err(SqliteRecoveryError::SourceChanged)));
        assert!(!destination.exists(), "the replacement must not be published");
        sqlite_recovery_copy_from_identity(&original, &destination, &cancel, &identity).unwrap();

        let read = |path: &Path| {
            let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
            connection.query_row("SELECT id FROM records", [], |row| row.get::<_, i64>(0)).unwrap()
        };
        assert_eq!(read(&destination), 42);
        assert_eq!(read(&source), 99);
    }

    #[test]
    fn sqlite_recovery_cancels_while_waiting_for_an_exclusive_lock() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("locked.sqlite");
        let target = directory.path().join("backup.sqlite");
        let db = Connection::open(&source).unwrap();
        db.execute_batch("PRAGMA journal_mode=DELETE; CREATE TABLE rows(id INTEGER PRIMARY KEY); BEGIN EXCLUSIVE;").unwrap();
        let cancellation = QueryCancellation::default();
        let started = std::thread::scope(|scope| {
            let worker = scope.spawn(|| sqlite_recovery_copy(&source, &target, &cancellation));
            let started = wait_for_recovery_stage(directory.path());
            cancellation.cancel();
            assert!(matches!(worker.join().unwrap(), Err(SqliteRecoveryError::Cancelled)));
            started
        });
        db.execute_batch("ROLLBACK").unwrap();
        assert!(started, "the copy should enter staging before cancellation");
        assert!(!target.exists());
        assert!(!directory.path().read_dir().unwrap().any(|entry| entry.unwrap().file_name().to_string_lossy().starts_with(".dataflect-sqlite-")));
    }

    #[test]
    fn sqlite_recovery_preserves_destination_and_journal_created_during_copy() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("archive.sqlite");
        let destination = directory.path().join("restored.sqlite");
        let mut db = Connection::open(&source).unwrap();
        db.execute_batch("PRAGMA journal_mode=DELETE; CREATE TABLE records(id INTEGER PRIMARY KEY); INSERT INTO records VALUES (42);").unwrap();
        let cancellation = QueryCancellation::default();

        for late_file in [&destination, &destination.with_file_name("restored.sqlite-wal")] {
            std::thread::scope(|scope| {
                let source_lock = db.transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive).unwrap();
                let worker = scope.spawn(|| sqlite_recovery_copy(&source, &destination, &cancellation));
                assert!(wait_for_recovery_stage(directory.path()), "the restore should reach staging while the source is locked");
                std::fs::write(late_file, b"created by another process").unwrap();
                source_lock.rollback().unwrap();
                assert!(matches!(worker.join().unwrap(), Err(SqliteRecoveryError::DestinationExists)));
            });
            assert_eq!(std::fs::read(late_file).unwrap(), b"created by another process");
            std::fs::remove_file(late_file).unwrap();
            assert!(!destination.exists());
            assert_eq!(directory.path().read_dir().unwrap().count(), 1, "the rejected restore should clean its staging files");
        }

        sqlite_recovery_copy(&source, &destination, &cancellation).unwrap();
        let restored = Connection::open_with_flags(&destination, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        assert_eq!(restored.query_row("SELECT id FROM records", [], |row| row.get::<_, i64>(0)).unwrap(), 42);
    }

    fn wait_for_recovery_stage(directory: &Path) -> bool {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let staged = directory.read_dir().unwrap().any(|entry| entry.unwrap().file_name().to_string_lossy().starts_with(".dataflect-sqlite-"));
            if staged || Instant::now() >= deadline {
                return staged;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}
