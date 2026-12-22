//! Private bounded audit journal for confirmed native server write attempts.
//!
//! A successful start is durable before invoking the companion. The sealed
//! snapshot is replaced atomically. A crash or failed finish leaves its Started record in place.
//! Retention removes only terminal records. A full journal of pending records
//! refuses further starts so none of their evidence has to be discarded.

use std::cmp::Reverse;
use std::fmt::{self, Write as _};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ring::digest::{Context, SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

use super::{Endpoint, Engine, Environment};
use crate::workbench::database_glue::export_file::{PublishError, publish_private_export};

#[cfg(test)]
#[path = "workbench_database_postgres_audit_integrity_tests.rs"]
mod integrity_tests;
#[path = "workbench_database_postgres_audit_outbox.rs"]
mod outbox;
#[path = "workbench_database_postgres_audit_seal.rs"]
mod seal;
#[path = "workbench_database_postgres_audit_transport.rs"]
pub(super) mod transport;
#[path = "workbench_database_postgres_audit_wire.rs"]
pub(super) mod wire;

pub(super) use outbox::Delivery;
use outbox::Outbox;

const VERSION: u8 = 1;
const DIRECTORY: &str = "database-audit";
const LOCK_FILE: &str = ".lock";
const SEALED_FILE: &str = "sealed-v2.bin";
const SEAL_KEY_FILE: &str = "seal-key-v2";
const SEAL_READY_FILE: &str = "seal-ready-v2";
const SEAL_READY: &[u8] = b"codeyard-audit-v2\n";
const TEMP_PREFIX: &str = ".audit-stage-";
const MAX_ENTRIES: usize = 256;
const MAX_SCANNED: usize = MAX_ENTRIES + 64;
const MAX_ENTRY_BYTES: u64 = 1024;
// Every holder fsyncs several files (F_FULLFSYNC on macOS), so a queue of writers can
// legitimately wait seconds. Callers run on background threads, never on the UI thread.
const LOCK_TIMEOUT: Duration = Duration::from_secs(10);
const LOCK_POLL_MIN: Duration = Duration::from_millis(10);
const LOCK_POLL_MAX: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Operation {
    RowEdit,
    Import,
    SqlWrite,
    Transfer,
    Restore,
    Migration,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum Outcome {
    Started,
    Applied,
    Denied,
    Rejected,
    NotStarted,
    CreatedUnrestored,
    Unknown,
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    version: u8,
    pub(super) id: String,
    pub(super) operation: Operation,
    pub(super) outcome: Outcome,
    pub(super) engine: Engine,
    pub(super) environment: Environment,
    pub(super) endpoint_fingerprint: String,
    pub(super) started_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) finished_at_ms: Option<u64>,
}

impl Entry {
    fn valid(&self, file_id: &str) -> bool {
        self.version == VERSION
            && self.id == file_id
            && is_hex(&self.id, 32)
            && is_hex(&self.endpoint_fingerprint, 64)
            && self.started_at_ms != 0
            && match (self.outcome, self.finished_at_ms) {
                (Outcome::Started, None) => true,
                (Outcome::Started, Some(_)) | (_, None) => false,
                (_, Some(finished)) => finished >= self.started_at_ms,
            }
    }
}

/// The audit journal could not safely read or record the operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Unavailable;

impl fmt::Display for Unavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("The local database audit journal is unavailable.")
    }
}

impl std::error::Error for Unavailable {}

pub(super) struct Ticket {
    journal: Journal,
    started: Entry,
    managed: bool,
}

impl Ticket {
    /// Atomically replace this attempt's Started record with a terminal outcome.
    pub(super) fn finish(self, outcome: Outcome) -> Result<(), Unavailable> {
        self.journal.finish(self.started, outcome, self.managed)
    }
}

pub(super) fn start(operation: Operation, endpoint: &Endpoint, environment: Environment) -> Result<Ticket, Unavailable> {
    Journal::open_default()?.start(operation, endpoint, environment)
}

pub(super) fn enroll(installation: &str, binding: &str) -> Result<(), Unavailable> {
    Journal::open_default()?.enroll(installation, binding)
}

pub(super) fn start_enrolled(
    operation: Operation,
    endpoint: &Endpoint,
    environment: Environment,
    installation: &str,
    binding: &str,
) -> Result<Ticket, Unavailable> {
    Journal::open_default()?.start_with(operation, endpoint, environment, Some((installation, binding)))
}

pub(super) fn delivery(installation: &str, binding: &str) -> Result<Delivery, Unavailable> {
    Delivery::claim(Journal::open_default()?, installation, binding)
}

pub(super) fn recent() -> Result<Vec<Entry>, Unavailable> {
    Journal::open_default()?.recent()
}

/// Publish the selected audit snapshot in its present order without reading the journal again.
pub(super) fn export_entries(path: &Path, entries: &[Entry]) -> Result<(), PublishError<io::Error>> {
    if entries.len() > MAX_ENTRIES || entries.iter().any(|entry| !entry.valid(&entry.id)) {
        return Err(PublishError::Producer(io::Error::new(io::ErrorKind::InvalidData, Unavailable)));
    }
    publish_private_export(path, &database::QueryCancellation::default(), |writer| {
        for entry in entries {
            serde_json::to_writer(&mut *writer, entry).map_err(io::Error::other)?;
            writer.write_all(b"\n")?;
        }
        Ok(())
    })
}

struct Journal {
    directory: PathBuf,
}

struct Snapshot {
    key: [u8; 32],
    legacy_seed: [u8; 32],
    entries: Vec<Entry>,
    outbox: Option<Outbox>,
}

impl Journal {
    fn open_default() -> Result<Self, Unavailable> {
        let state = crate::workbench::state_path().ok_or(Unavailable)?;
        Self::open(&state.parent().ok_or(Unavailable)?.join(DIRECTORY))
    }

    fn open(directory: &Path) -> Result<Self, Unavailable> {
        match directory.symlink_metadata() {
            Ok(metadata) if !metadata.is_dir() || is_reparse_point(&metadata) => return Err(Unavailable),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err(Unavailable),
        }
        crate::fsutil::create_private_dir(directory).map_err(|_| Unavailable)?;
        let metadata = directory.symlink_metadata().map_err(|_| Unavailable)?;
        if !metadata.is_dir() || is_reparse_point(&metadata) || !is_private(&metadata) {
            return Err(Unavailable);
        }
        Ok(Self { directory: directory.canonicalize().map_err(|_| Unavailable)? })
    }

    fn start(self, operation: Operation, endpoint: &Endpoint, environment: Environment) -> Result<Ticket, Unavailable> {
        self.start_with(operation, endpoint, environment, None)
    }

    fn start_with(
        self,
        operation: Operation,
        endpoint: &Endpoint,
        environment: Environment,
        delivery_binding: Option<(&str, &str)>,
    ) -> Result<Ticket, Unavailable> {
        // The journal directory's own entry must be durable before a record in it counts. Only a
        // write needs that, and syncing before the lock keeps the lock held for the records alone.
        #[cfg(unix)]
        File::open(self.directory.parent().ok_or(Unavailable)?).and_then(|parent| parent.sync_all()).map_err(|_| Unavailable)?;
        let _lock = self.lock()?;
        let mut snapshot = self.snapshot(true)?;
        match (&snapshot.outbox, delivery_binding) {
            (None, None) => {}
            (Some(outbox), Some((installation, binding))) => outbox.require_binding(installation, binding)?,
            _ => return Err(Unavailable),
        }
        ensure_capacity(&mut snapshot.entries, MAX_ENTRIES)?;
        let mut random = [0; 16];
        SystemRandom::new().fill(&mut random).map_err(|_| Unavailable)?;
        let entry = Entry {
            version: VERSION,
            id: hex(&random),
            operation,
            outcome: Outcome::Started,
            engine: endpoint.engine,
            environment,
            endpoint_fingerprint: fingerprint(endpoint),
            started_at_ms: epoch_ms()?,
            finished_at_ms: None,
        };
        if snapshot.entries.iter().any(|existing| existing.id == entry.id) {
            return Err(Unavailable);
        }
        if let Some(outbox) = &mut snapshot.outbox {
            outbox.start(&entry)?;
        }
        snapshot.entries.push(entry.clone());
        sort_entries(&mut snapshot.entries);
        self.publish_snapshot(&snapshot, true)?;
        Ok(Ticket { journal: self, started: entry, managed: delivery_binding.is_some() })
    }

    fn finish(&self, mut started: Entry, outcome: Outcome, managed: bool) -> Result<(), Unavailable> {
        if outcome == Outcome::Started {
            return Err(Unavailable);
        }
        let _lock = self.lock()?;
        let mut snapshot = self.snapshot(true)?;
        let existing = snapshot.entries.iter_mut().find(|entry| entry.id == started.id).filter(|entry| **entry == started).ok_or(Unavailable)?;
        started.finished_at_ms = Some(epoch_ms()?.max(started.started_at_ms));
        started.outcome = outcome;
        // Enrollment may happen while a previously approved local write is running.
        // Its outcome belongs only to the local history, alongside its original start.
        if managed {
            snapshot.outbox.as_mut().ok_or(Unavailable)?.finish(&started)?;
        }
        *existing = started;
        self.publish_snapshot(&snapshot, true)
    }

    fn recent(&self) -> Result<Vec<Entry>, Unavailable> {
        let _lock = self.lock()?;
        Ok(self.snapshot(false)?.entries)
    }

    fn enroll(&self, installation: &str, binding: &str) -> Result<(), Unavailable> {
        let _lock = self.lock()?;
        let mut snapshot = self.snapshot(true)?;
        if let Some(outbox) = &snapshot.outbox {
            return outbox.require_binding(installation, binding);
        }
        snapshot.outbox = Some(Outbox::new(installation, binding)?);
        self.publish_snapshot(&snapshot, true)
    }

    fn snapshot(&self, clean_staging: bool) -> Result<Snapshot, Unavailable> {
        let ready_path = self.directory.join(SEAL_READY_FILE);
        let key_path = self.directory.join(SEAL_KEY_FILE);
        let sealed_path = self.directory.join(SEALED_FILE);
        let ready = read_optional(&ready_path, SEAL_READY.len() as u64)?;
        if ready.as_deref().is_some_and(|marker| marker != SEAL_READY) {
            return Err(Unavailable);
        }
        let key = read_optional(&key_path, 32)?.map(|key| key.try_into().map_err(|_| Unavailable)).transpose()?;
        let sealed = read_optional(&sealed_path, seal::MAX_SNAPSHOT_BYTES)?;
        let legacy = self.legacy_entries(clean_staging)?;
        let legacy_seed = legacy_digest(&legacy)?;
        if let Some(data) = sealed {
            let snapshot = seal::decode_snapshot(&data, key.ok_or(Unavailable)?)?;
            if snapshot.legacy_seed != legacy_seed {
                return Err(Unavailable);
            }
            if ready.is_none() {
                self.publish_file(&ready_path, SEAL_READY, false)?;
            }
            return Ok(snapshot);
        }
        if ready.is_some() {
            return Err(Unavailable);
        }
        let key = if let Some(key) = key {
            key
        } else {
            let mut key = [0; 32];
            SystemRandom::new().fill(&mut key).map_err(|_| Unavailable)?;
            self.publish_file(&key_path, &key, false)?;
            key
        };
        // A writer can dispatch only after the snapshot and marker are durable.
        let snapshot = Snapshot { key, legacy_seed, entries: legacy, outbox: None };
        self.publish_snapshot(&snapshot, false)?;
        self.publish_file(&ready_path, SEAL_READY, false)?;
        Ok(snapshot)
    }

    fn publish_snapshot(&self, snapshot: &Snapshot, replace: bool) -> Result<(), Unavailable> {
        let data = if let Some(outbox) = &snapshot.outbox {
            seal::encode_enrolled(&snapshot.entries, snapshot.legacy_seed, &snapshot.key, outbox)?
        } else {
            seal::encode(&snapshot.entries, snapshot.legacy_seed, &snapshot.key)?
        };
        self.publish_file(&self.directory.join(SEALED_FILE), &data, replace)
    }

    fn lock(&self) -> Result<File, Unavailable> {
        let file = self.lock_file(LOCK_FILE)?;
        let deadline = Instant::now() + LOCK_TIMEOUT;
        let mut poll = LOCK_POLL_MIN;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(file),
                Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(poll);
                    poll = next_lock_poll(poll);
                }
                Err(_) => return Err(Unavailable),
            }
        }
    }

    fn lock_file(&self, name: &str) -> Result<File, Unavailable> {
        let path = self.directory.join(name);
        let file = match crate::fsutil::create_private(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => open_regular(&path, true, MAX_ENTRY_BYTES)?,
            Err(_) => return Err(Unavailable),
        };
        check_file(&file.metadata().map_err(|_| Unavailable)?, MAX_ENTRY_BYTES)?;
        Ok(file)
    }

    fn legacy_entries(&self, clean_staging: bool) -> Result<Vec<Entry>, Unavailable> {
        let mut entries = Vec::new();
        for (index, item) in fs::read_dir(&self.directory).map_err(|_| Unavailable)?.enumerate() {
            if index == MAX_SCANNED {
                return Err(Unavailable);
            }
            let item = item.map_err(|_| Unavailable)?;
            let name = item.file_name();
            let Some(name) = name.to_str() else { continue };
            if clean_staging && name.starts_with(TEMP_PREFIX) {
                let metadata = item.path().symlink_metadata().map_err(|_| Unavailable)?;
                if !metadata.is_file() || is_reparse_point(&metadata) {
                    return Err(Unavailable);
                }
                fs::remove_file(item.path()).map_err(|_| Unavailable)?;
                continue;
            }
            let Some(id) = name.strip_suffix(".json").filter(|id| is_hex(id, 32)) else { continue };
            if entries.len() == MAX_ENTRIES {
                return Err(Unavailable);
            }
            entries.push(read_entry(&item.path(), id)?);
        }
        sort_entries(&mut entries);
        Ok(entries)
    }

    fn publish_file(&self, path: &Path, data: &[u8], replace: bool) -> Result<(), Unavailable> {
        let mut staged = tempfile::Builder::new().prefix(TEMP_PREFIX).tempfile_in(&self.directory).map_err(|_| Unavailable)?;
        #[cfg(windows)]
        crate::fsutil::acl::protect(staged.path(), false).map_err(|_| Unavailable)?;
        staged.write_all(data).map_err(|_| Unavailable)?;
        staged.as_file().sync_all().map_err(|_| Unavailable)?;
        if replace { staged.persist(path) } else { staged.persist_noclobber(path) }.map_err(|_| Unavailable)?;
        #[cfg(unix)]
        File::open(&self.directory).and_then(|directory| directory.sync_all()).map_err(|_| Unavailable)?;
        Ok(())
    }
}

/// Back off between lock attempts so a long queue of writers does not spin, while a short
/// wait still retries quickly.
fn next_lock_poll(poll: Duration) -> Duration {
    (poll * 2).min(LOCK_POLL_MAX)
}

fn sort_entries(entries: &mut [Entry]) {
    entries.sort_unstable_by(|left, right| (Reverse(left.started_at_ms), Reverse(&left.id)).cmp(&(Reverse(right.started_at_ms), Reverse(&right.id))));
}

fn legacy_digest(entries: &[Entry]) -> Result<[u8; 32], Unavailable> {
    let bytes = serde_json::to_vec(entries).map_err(|_| Unavailable)?;
    ring::digest::digest(&SHA256, &bytes).as_ref().try_into().map_err(|_| Unavailable)
}

fn ensure_capacity(newest_first: &mut Vec<Entry>, limit: usize) -> Result<(), Unavailable> {
    if newest_first.len() < limit {
        return Ok(());
    }
    let oldest_terminal = newest_first.iter().rposition(|entry| entry.outcome != Outcome::Started).ok_or(Unavailable)?;
    newest_first.remove(oldest_terminal);
    Ok(())
}

#[cfg(test)]
fn entry_path(directory: &Path, id: &str) -> PathBuf {
    directory.join(format!("{id}.json"))
}

fn read_entry(path: &Path, id: &str) -> Result<Entry, Unavailable> {
    let data = read_optional(path, MAX_ENTRY_BYTES)?.ok_or(Unavailable)?;
    let entry: Entry = serde_json::from_slice(&data).map_err(|_| Unavailable)?;
    entry.valid(id).then_some(entry).ok_or(Unavailable)
}

pub(super) fn read_optional(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, Unavailable> {
    match path.symlink_metadata() {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(Unavailable),
    }
    let file = open_regular(path, false, limit)?;
    let mut data = Vec::new();
    file.take(limit + 1).read_to_end(&mut data).map_err(|_| Unavailable)?;
    (data.len() as u64 <= limit).then_some(Some(data)).ok_or(Unavailable)
}

pub(super) fn open_regular(path: &Path, write: bool, limit: u64) -> Result<File, Unavailable> {
    check_file(&path.symlink_metadata().map_err(|_| Unavailable)?, limit)?;
    let mut options = OpenOptions::new();
    options.read(true).write(write);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path).map_err(|_| Unavailable)?;
    check_file(&file.metadata().map_err(|_| Unavailable)?, limit)?;
    Ok(file)
}

fn check_file(metadata: &Metadata, limit: u64) -> Result<(), Unavailable> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(Unavailable);
        }
    }
    (metadata.is_file() && !is_reparse_point(metadata) && is_private(metadata) && metadata.len() <= limit).then_some(()).ok_or(Unavailable)
}

#[cfg(windows)]
pub(super) fn is_reparse_point(metadata: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
pub(super) fn is_reparse_point(_: &Metadata) -> bool {
    false
}

#[cfg(unix)]
pub(super) fn is_private(metadata: &Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o077 == 0
}

#[cfg(not(unix))]
pub(super) fn is_private(_: &Metadata) -> bool {
    true
}

fn epoch_ms() -> Result<u64, Unavailable> {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| Unavailable)?;
    let millis = u64::try_from(elapsed.as_millis()).map_err(|_| Unavailable)?;
    (millis != 0).then_some(millis).ok_or(Unavailable)
}

fn fingerprint(endpoint: &Endpoint) -> String {
    let host = endpoint.host.parse::<IpAddr>().map_or_else(|_| endpoint.host.to_ascii_lowercase(), |address| address.to_canonical().to_string());
    let engine = match endpoint.engine {
        Engine::Postgres => "postgres",
        Engine::Mysql => "mysql",
        Engine::SqlServer => "sqlserver",
        Engine::Cockroach => "cockroach",
        Engine::ClickHouse => "clickhouse",
        Engine::DuckDb => "duckdb",
        Engine::Redis => "redis",
        Engine::MongoDb => "mongodb",
    };
    let mut digest = Context::new(&SHA256);
    digest.update(b"codeyard-database-audit-endpoint-v1");
    digest.update(&endpoint.port.to_be_bytes());
    // Jump hosts add one length-prefixed part only when there are any, so routes without them keep their
    // fingerprints.
    let jumps = endpoint.ssh_jumps().join(",");
    let mut parts = vec![engine, &host, &endpoint.database, &endpoint.user, endpoint.ssh_bastion().unwrap_or_default()];
    if !jumps.is_empty() {
        parts.push(&jumps);
    }
    // A DuckDB file is named by its path alone; only it adds this part, so server fingerprints keep their bytes.
    if let Some(path) = endpoint.path() {
        parts.push(path);
    }
    for part in parts {
        digest.update(&(part.len() as u64).to_be_bytes());
        digest.update(part.as_bytes());
    }
    hex(digest.finish().as_ref())
}

fn hex(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(text, "{byte:02x}");
    }
    text
}

fn is_hex(text: &str, len: usize) -> bool {
    text.len() == len && text.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn endpoint() -> Endpoint {
        Endpoint::from_parts(Engine::Postgres, "private account", "Private.Db.Example", 5432, "private database")
            .unwrap()
            .with_ssh_bastion(Some("SecretBastion"))
            .unwrap()
    }

    #[test]
    fn endpoint_fingerprints_keep_their_digests() {
        // Pinned before jump hosts existed: journals of direct and bastion routes keep these fingerprints.
        assert_eq!(fingerprint(&endpoint()), "33b3188fae73a537e650a381ccfd5f3480cfa03fa9d9041636d9081f58618177");
        assert_eq!(fingerprint(&endpoint().with_ssh_bastion(None).unwrap()), "46b6642d9f2ee4793be7c41e82e9192ed18ac188bd277b9db71802e4f3eaadcc");
    }

    #[test]
    fn jump_hosts_change_the_fingerprint_in_order() {
        let routed = endpoint();
        let chain = |names: &[&str]| routed.clone().with_ssh_jumps(&names.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>()).unwrap();
        let one = fingerprint(&chain(&["a", "b"]));
        assert_ne!(one, fingerprint(&routed));
        assert_ne!(one, fingerprint(&chain(&["b", "a"])));
        assert_ne!(one, fingerprint(&chain(&["a"])));
    }

    #[test]
    fn audit_journal_publishes_private_start_before_finishing() {
        let directory = tempfile::tempdir().unwrap();
        let journal = || Journal::open(directory.path()).unwrap();
        let endpoint = endpoint();
        let ticket = journal().start(Operation::SqlWrite, &endpoint, Environment::Development).unwrap();
        let started = journal().recent().unwrap().pop().unwrap();
        assert_eq!(started.outcome, Outcome::Started);
        assert_eq!(started.finished_at_ms, None);
        assert_eq!(started.endpoint_fingerprint, fingerprint(&endpoint));
        assert!(is_hex(&started.id, 32));
        let path = directory.path().join(SEALED_FILE);
        let encoded = fs::read(&path).unwrap();
        let raw = String::from_utf8_lossy(&encoded);
        for private in ["private account", "Private.Db.Example", "private database", "SecretBastion"] {
            assert!(!raw.contains(private));
        }
        assert!(is_private(&path.metadata().unwrap()));

        ticket.finish(Outcome::Applied).unwrap();
        let finished = journal().recent().unwrap().pop().unwrap();
        assert_eq!(finished.id, started.id);
        assert_eq!(finished.operation, Operation::SqlWrite);
        assert_eq!(finished.outcome, Outcome::Applied);
        assert!(finished.finished_at_ms.unwrap() >= finished.started_at_ms);

        let crashed = journal().start(Operation::Import, &endpoint, Environment::Staging).unwrap();
        let id = crashed.started.id.clone();
        drop(crashed);
        assert!(journal().recent().unwrap().iter().any(|entry| entry.id == id && entry.outcome == Outcome::Started));
    }

    #[test]
    fn audit_export_preserves_filtered_order_and_redacted_private_records() {
        let directory = tempfile::tempdir().unwrap();
        let journal_dir = directory.path().join("journal");
        let journal = || Journal::open(&journal_dir).unwrap();
        let endpoint = endpoint();
        for (operation, outcome) in [(Operation::SqlWrite, Outcome::Applied), (Operation::Import, Outcome::Denied), (Operation::SqlWrite, Outcome::Unknown)] {
            journal().start(operation, &endpoint, Environment::Development).unwrap().finish(outcome).unwrap();
        }
        let mut filtered = journal().recent().unwrap().into_iter().filter(|entry| entry.operation == Operation::SqlWrite).collect::<Vec<_>>();
        filtered.reverse();
        let path = directory.path().join("audit.jsonl");
        export_entries(&path, &filtered).unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.ends_with('\n'));
        assert!(is_private(&path.metadata().unwrap()));
        let entries = raw.lines().map(|line| serde_json::from_str::<Entry>(line).unwrap()).collect::<Vec<_>>();
        assert_eq!(entries, filtered);
        assert_eq!(entries.len(), 2);
        for private in ["private account", "Private.Db.Example", "private database", "SecretBastion"] {
            assert!(!raw.contains(private));
        }

        assert!(matches!(export_entries(&path, &filtered[..1]), Err(PublishError::DestinationExists)));
        assert_eq!(fs::read_to_string(&path).unwrap(), raw);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
    }

    #[test]
    fn audit_journal_retention_keeps_started_records_and_orders_ties() {
        let directory = tempfile::tempdir().unwrap();
        let journal = Journal::open(directory.path()).unwrap();
        let entry = |id: u32, outcome| Entry {
            version: VERSION,
            id: format!("{id:032x}"),
            operation: Operation::Transfer,
            outcome,
            engine: Engine::Mysql,
            environment: Environment::Staging,
            endpoint_fingerprint: "a".repeat(64),
            started_at_ms: 100,
            finished_at_ms: (outcome != Outcome::Started).then_some(110),
        };
        let older = entry(1, Outcome::Started);
        let terminal = entry(2, Outcome::Unknown);
        let newer = entry(3, Outcome::Started);
        for record in [&older, &terminal, &newer] {
            journal.publish_file(&entry_path(directory.path(), &record.id), &serde_json::to_vec(record).unwrap(), false).unwrap();
        }
        let mut snapshot = journal.snapshot(false).unwrap();
        assert_eq!(snapshot.entries, [newer.clone(), terminal, older.clone()]);
        ensure_capacity(&mut snapshot.entries, 3).unwrap();
        assert_eq!(snapshot.entries, [newer, older]);
        assert_eq!(ensure_capacity(&mut snapshot.entries, 2), Err(Unavailable));
        journal.publish_snapshot(&snapshot, true).unwrap();
        assert_eq!(journal.recent().unwrap(), snapshot.entries);
    }

    #[test]
    fn audit_journal_lock_poll_backs_off_to_a_bounded_interval() {
        let mut poll = LOCK_POLL_MIN;
        let mut seen = vec![poll];
        for _ in 0..6 {
            poll = next_lock_poll(poll);
            seen.push(poll);
        }
        assert_eq!(seen[1], Duration::from_millis(20));
        assert!(seen.windows(2).all(|pair| pair[0] <= pair[1]));
        assert_eq!(*seen.last().unwrap(), LOCK_POLL_MAX);
        assert!(LOCK_TIMEOUT >= Duration::from_secs(10));
    }

    #[test]
    fn audit_journal_serializes_concurrent_writers_without_lost_outcomes() {
        let directory = tempfile::tempdir().unwrap();
        let directory = directory.path();
        std::thread::scope(|scope| {
            for index in 0..8 {
                scope.spawn(move || {
                    let operation = if index % 2 == 0 { Operation::RowEdit } else { Operation::Transfer };
                    Journal::open(directory).unwrap().start(operation, &endpoint(), Environment::Staging).unwrap().finish(Outcome::Rejected).unwrap();
                });
            }
        });
        let entries = Journal::open(directory).unwrap().recent().unwrap();
        assert_eq!(entries.len(), 8);
        assert!(entries.iter().all(|entry| entry.outcome == Outcome::Rejected));
        let ids = entries.iter().map(|entry| &entry.id).collect::<std::collections::BTreeSet<_>>();
        assert_eq!(ids.len(), entries.len());
    }

    #[test]
    fn audit_journal_rejects_symlinks_corrupt_records_and_replaced_starts() {
        let directory = tempfile::tempdir().unwrap();
        let journal = Journal::open(directory.path()).unwrap();
        let ticket = Journal::open(directory.path()).unwrap().start(Operation::Import, &endpoint(), Environment::Development).unwrap();
        let record = directory.path().join(SEALED_FILE);
        fs::write(&record, b"{}").unwrap();
        assert_eq!(journal.recent(), Err(Unavailable));
        assert_eq!(ticket.finish(Outcome::Applied), Err(Unavailable));
        assert_eq!(fs::read(&record).unwrap(), b"{}");

        #[cfg(unix)]
        {
            let symlink = directory.path().join("linked-journal");
            std::os::unix::fs::symlink(directory.path(), &symlink).unwrap();
            assert!(matches!(Journal::open(&symlink), Err(Unavailable)));
        }
    }
}
