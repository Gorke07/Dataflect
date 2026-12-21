//! Private recovery schedules and a bounded history shared by Dataflect processes.
//!
//! The catalog lock protects short read/modify/publish operations. A separate
//! execution lock stays with the worker through the entire recovery operation.
//! A process that can acquire that lock can reconcile a previously abandoned
//! run. Running records have no age-based expiry and are never retried.
//! History eviction keeps each existing job's latest attempt and latest success.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::fs::{File, Metadata, OpenOptions, TryLockError};
use std::io::{self, Read, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

const VERSION: u8 = 1;
const DIRECTORY: &str = "database-recovery";
const CATALOG_FILE: &str = "recovery.json";
const STAGED_CATALOG: &str = ".recovery-stage";
const CATALOG_LOCK: &str = "catalog.lock";
const RUN_LOCK: &str = "run.lock";
const MAX_JOBS: usize = 64;
const MAX_RUNS: usize = 256;
const MAX_PATH_BYTES: usize = 4096;
const MAX_CATALOG_BYTES: usize = 4 << 20;
const LOCK_WAIT: Duration = Duration::from_millis(500);
const LOCK_POLL: Duration = Duration::from_millis(10);

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Engine {
    Postgres,
    Mysql,
}

/// A scheduled SQLite source or the current, explicitly named saved profile.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Source {
    #[serde(rename = "sqlite")]
    SQLite(PathBuf),
    #[serde(rename = "sqlite_bound")]
    SQLiteBound {
        path: PathBuf,
        identity: String,
    },
    Server {
        profile_id: String,
        engine: Engine,
        fingerprint: String,
    },
}

impl Source {
    pub(super) fn sqlite_path(&self) -> Option<&Path> {
        match self {
            Self::SQLite(path) | Self::SQLiteBound { path, .. } => Some(path),
            Self::Server { .. } => None,
        }
    }

    fn valid(&self) -> bool {
        match self {
            Self::SQLite(path) => valid_path(path),
            Self::SQLiteBound { path, identity } => valid_path(path) && lower_hex(identity, 64),
            Self::Server { profile_id, fingerprint, .. } => lower_hex(profile_id, 32) && lower_hex(fingerprint, 64),
        }
    }

    fn history_source(&self) -> RunSource {
        match self {
            Self::SQLite(_) | Self::SQLiteBound { .. } => RunSource::SQLite,
            Self::Server { engine, .. } => RunSource::Server(*engine),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Cadence {
    Daily,
    Weekly,
}

impl Cadence {
    fn next_due(self, now: u64) -> io::Result<u64> {
        const DAY_SECONDS: u64 = 24 * 60 * 60;
        let delay = match self {
            Self::Daily => DAY_SECONDS,
            Self::Weekly => 7 * DAY_SECONDS,
        };
        now.checked_add(delay).ok_or_else(invalid_time)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct JobSpec {
    pub(super) source: Source,
    pub(super) folder: PathBuf,
    pub(super) cadence: Cadence,
    pub(super) enabled: bool,
}

impl JobSpec {
    fn valid(&self) -> bool {
        self.source.valid() && valid_path(&self.folder)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Job {
    pub(super) id: String,
    pub(super) spec: JobSpec,
    pub(super) next_due: u64,
    revision: u64,
}

impl Job {
    fn bump_revision(&mut self) -> io::Result<()> {
        self.revision = self.revision.checked_add(1).ok_or_else(invalid_catalog)?;
        Ok(())
    }
}

/// History omits source and destination paths, endpoint data and credentials.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RunSource {
    #[serde(rename = "sqlite")]
    SQLite,
    Server(Engine),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Operation {
    Backup,
    Restore,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Outcome {
    Running,
    Succeeded,
    Failed,
    Cancelled,
    Partial,
    Interrupted,
    Unknown,
}

/// A stable, non-sensitive diagnostic. The code identifies both the failing stage
/// and its cause; never persist paths, server responses or subprocess output here.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum BackupFailure {
    ProfileUnavailable,
    CredentialUnavailable,
    SourceUnavailable,
    SourceChanged,
    SourceInvalid,
    DestinationUnavailable,
    DestinationExists,
    WriteFailed,
    ToolsUnavailable,
    DriverUnavailable,
    CertificateRequired,
    ConnectionSetup,
    AuthenticationFailed,
    PermissionDenied,
    PolicyDenied,
    RequestRejected,
    ConnectionFailed,
    TlsFailed,
    TimedOut,
    SizeLimit,
    Unsupported,
    CopyFailed,
    FileIo,
    VerificationFailed,
}

impl BackupFailure {
    pub(super) fn stage(self) -> &'static str {
        use crate::i18n::t;
        match self {
            Self::ProfileUnavailable | Self::CredentialUnavailable | Self::SourceUnavailable | Self::SourceChanged | Self::SourceInvalid => {
                t("Check backup source")
            }
            Self::DestinationUnavailable | Self::DestinationExists | Self::WriteFailed => t("Prepare or write backup destination"),
            Self::ToolsUnavailable | Self::DriverUnavailable | Self::CertificateRequired | Self::ConnectionSetup => t("Check backup prerequisites"),
            Self::AuthenticationFailed | Self::ConnectionFailed | Self::TlsFailed => t("Connect to backup source"),
            Self::VerificationFailed => t("Verify backup"),
            Self::PolicyDenied
            | Self::RequestRejected
            | Self::PermissionDenied
            | Self::TimedOut
            | Self::SizeLimit
            | Self::Unsupported
            | Self::CopyFailed
            | Self::FileIo => t("Create backup"),
        }
    }

    pub(super) fn reason(self) -> &'static str {
        use crate::i18n::t;
        match self {
            Self::ProfileUnavailable => t("The saved backup connection is unavailable or has changed."),
            Self::CredentialUnavailable => t("The saved backup credentials are unavailable."),
            Self::SourceUnavailable => t("The SQLite backup source could not be opened."),
            Self::SourceChanged => t("The SQLite backup source changed or could not be verified. Select the source again in Recovery jobs."),
            Self::SourceInvalid => t("The selected file is not a valid SQLite database."),
            Self::DestinationUnavailable => t("The backup destination folder is missing or unavailable."),
            Self::DestinationExists => t("The backup destination file already exists."),
            Self::WriteFailed => t("Could not save the backup. Check the destination and available space."),
            Self::ToolsUnavailable => t("Install the database client tools to create a backup."),
            Self::DriverUnavailable => t("The backup driver is unavailable or incompatible."),
            Self::ConnectionSetup => t("Could not prepare the backup connection."),
            Self::CertificateRequired => t("Add a CA certificate to use PostgreSQL backup and restore on Windows."),
            Self::AuthenticationFailed => t("The database rejected the credentials. Check the username and password."),
            Self::PolicyDenied => t("Managed database policy blocked the backup."),
            Self::RequestRejected => t("The server rejected the request. Check the connection and database permissions."),
            Self::PermissionDenied => t("The database account lacks permission to back up the selected objects."),
            Self::ConnectionFailed => t("Could not reach the database server. Check the address and network connection."),
            Self::TlsFailed => t("Could not establish verified database TLS. Check the server name and trusted CA."),
            Self::TimedOut => t("Database operation timed out."),
            Self::SizeLimit => t("The backup exceeds the supported size or verification limit."),
            Self::Unsupported => t("Some database objects are outside the supported backup scope."),
            Self::CopyFailed => t("The database could not complete the backup."),
            Self::FileIo => t("File access failed while creating the backup."),
            Self::VerificationFailed => t("The backup did not pass database verification."),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Run {
    pub(super) id: String,
    pub(super) job_id: Option<String>,
    pub(super) source: RunSource,
    pub(super) operation: Operation,
    pub(super) started_at: u64,
    pub(super) finished_at: Option<u64>,
    pub(super) outcome: Outcome,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) failure: Option<BackupFailure>,
}

impl Run {
    fn valid(&self) -> bool {
        lower_hex(&self.id, 32)
            && (self.failure.is_none() || self.job_id.is_some() && self.operation == Operation::Backup && self.outcome == Outcome::Failed)
            && self.job_id.as_ref().is_none_or(|id| lower_hex(id, 32) && self.operation == Operation::Backup)
            && match (self.outcome, self.finished_at) {
                (Outcome::Running, None) => true,
                (Outcome::Running, Some(_)) | (_, None) => false,
                (_, Some(finished)) => finished >= self.started_at,
            }
    }

    fn finish(&mut self, outcome: Outcome, now: u64) {
        self.outcome = outcome;
        // Wall time can move backward while a worker is running.
        self.finished_at = Some(now.max(self.started_at));
    }
}

/// Jobs in creation order and runs with the most recently claimed first.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Snapshot {
    pub(super) jobs: Vec<Job>,
    pub(super) runs: Vec<Run>,
    version: u8,
}

impl Snapshot {
    pub(super) fn job_runs<'a>(&'a self, job_id: &'a str) -> impl Iterator<Item = &'a Run> + 'a {
        self.runs.iter().filter(move |run| run.job_id.as_deref() == Some(job_id))
    }

    fn empty() -> Self {
        Self { jobs: Vec::new(), runs: Vec::new(), version: VERSION }
    }

    fn validate(&self) -> io::Result<()> {
        if self.version != VERSION || self.jobs.len() > MAX_JOBS || self.runs.len() > MAX_RUNS {
            return Err(invalid_catalog());
        }
        let mut ids = HashSet::new();
        for job in &self.jobs {
            if !lower_hex(&job.id, 32) || job.revision == 0 || !job.spec.valid() || !ids.insert(&job.id) {
                return Err(invalid_catalog());
            }
        }
        let mut running = 0;
        for run in &self.runs {
            if !run.valid() || !ids.insert(&run.id) {
                return Err(invalid_catalog());
            }
            if run.outcome == Outcome::Running {
                running += 1;
            }
        }
        if running > 1 {
            return Err(invalid_catalog());
        }
        Ok(())
    }

    fn job_index(&self, expected: &Job) -> io::Result<usize> {
        self.jobs
            .iter()
            .position(|job| job == expected)
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "This recovery job changed or was removed. Refresh and try again."))
    }

    fn require_idle_job(&self, id: &str) -> io::Result<()> {
        if self.runs.iter().any(|run| run.job_id.as_deref() == Some(id) && run.outcome == Outcome::Running) {
            return Err(recovery_busy());
        }
        Ok(())
    }

    fn running_mut(&mut self) -> Option<&mut Run> {
        self.runs.iter_mut().find(|run| run.outcome == Outcome::Running)
    }

    fn reconcile(&mut self, now: u64) -> bool {
        let Some(run) = self.running_mut() else { return false };
        run.finish(Outcome::Interrupted, now);
        true
    }

    fn start(&mut self, job_id: Option<String>, source: RunSource, operation: Operation, now: u64) -> io::Result<String> {
        let id = self.new_id()?;
        self.runs.insert(0, Run { id: id.clone(), job_id, source, operation, started_at: now, finished_at: None, outcome: Outcome::Running, failure: None });
        if self.runs.len() > MAX_RUNS {
            let Some(oldest) = self.oldest_evictable_run() else {
                self.runs.remove(0);
                return Err(recovery_busy());
            };
            self.runs.remove(oldest);
        }
        Ok(id)
    }

    fn oldest_evictable_run(&self) -> Option<usize> {
        let mut keep = HashSet::new();
        for job in &self.jobs {
            let mut runs = self.job_runs(&job.id);
            if let Some(latest) = runs.next() {
                keep.insert(latest.id.as_str());
                if latest.outcome != Outcome::Succeeded
                    && let Some(success) = runs.find(|run| run.outcome == Outcome::Succeeded)
                {
                    keep.insert(success.id.as_str());
                }
            }
        }
        self.runs.iter().rposition(|run| run.outcome != Outcome::Running && !keep.contains(run.id.as_str()))
    }

    fn new_id(&self) -> io::Result<String> {
        let mut random = [0u8; 16];
        SystemRandom::new().fill(&mut random).map_err(|_| io::Error::other("Could not create a recovery identifier."))?;
        let mut id = String::with_capacity(32);
        for byte in random {
            write!(id, "{byte:02x}").map_err(io::Error::other)?;
        }
        if self.jobs.iter().any(|job| job.id == id) || self.runs.iter().any(|run| run.id == id || run.job_id.as_ref() == Some(&id)) {
            return Err(io::Error::other("Could not create a unique recovery identifier."));
        }
        Ok(id)
    }
}

#[derive(Clone, Debug)]
pub(super) struct Store {
    directory: PathBuf,
}

#[derive(Debug)]
struct Lock(File);

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

/// Recovery worker ownership. Keep this alive until execution and publication
/// have completed, even if the initiating window closes.
#[derive(Debug)]
pub(super) struct RunLease {
    store: Store,
    id: String,
    _lock: Lock,
}

impl RunLease {
    pub(super) fn id(&self) -> &str {
        &self.id
    }

    /// Publish the terminal outcome while the execution lock remains held.
    pub(super) fn finish(self, outcome: Outcome, now: u64) -> io::Result<()> {
        self.finish_with_failure(outcome, None, now)
    }

    pub(super) fn finish_with_failure(self, outcome: Outcome, failure: Option<BackupFailure>, now: u64) -> io::Result<()> {
        if matches!(outcome, Outcome::Running | Outcome::Interrupted) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Choose a terminal recovery outcome."));
        }
        let _catalog_lock = self.store.catalog_lock()?;
        let mut catalog = self.store.load()?;
        let run = catalog.running_mut().filter(|run| run.id == self.id).ok_or_else(invalid_catalog)?;
        run.finish(outcome, now);
        run.failure = failure;
        self.store.save(&catalog)
    }
}

/// The job snapshot and the exclusive recovery run that belongs to it.
#[derive(Debug)]
pub(super) struct Claim {
    pub(super) job: Job,
    pub(super) lease: RunLease,
}

impl Store {
    #[cfg(test)]
    pub(super) fn open_fixture(directory: &Path) -> io::Result<Self> {
        Self::open(directory)
    }

    pub(super) fn open_default() -> io::Result<Self> {
        let state = crate::workbench::state_path().ok_or_else(unavailable)?;
        let root = state.parent().filter(|path| !path.as_os_str().is_empty()).ok_or_else(unavailable)?;
        let store = Self::open(&root.join(DIRECTORY))?;
        store.snapshot(now()?)?;
        Ok(store)
    }

    fn open(directory: &Path) -> io::Result<Self> {
        match directory.symlink_metadata() {
            Ok(metadata) if !metadata.is_dir() || is_reparse_point(&metadata) => return Err(invalid_catalog()),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        crate::fsutil::create_private_dir(directory)?;
        let metadata = directory.symlink_metadata()?;
        if !metadata.is_dir() || !is_private(&metadata) || is_reparse_point(&metadata) {
            return Err(invalid_catalog());
        }
        Ok(Self { directory: directory.canonicalize()? })
    }

    /// Reconcile an abandoned run only when no process owns the execution lock.
    pub(super) fn snapshot(&self, now: u64) -> io::Result<Snapshot> {
        let _catalog_lock = self.catalog_lock()?;
        let mut catalog = self.load()?;
        self.reconcile_if_idle(&mut catalog, now)?;
        Ok(catalog)
    }

    pub(super) fn create(&self, spec: JobSpec, now: u64) -> io::Result<Job> {
        if !spec.valid() {
            return Err(invalid_spec());
        }
        let _catalog_lock = self.catalog_lock()?;
        let mut catalog = self.load()?;
        if catalog.jobs.len() >= MAX_JOBS {
            return Err(io::Error::other("Remove an unused recovery job before creating another."));
        }
        let next_due = spec.cadence.next_due(now)?;
        let job = Job { id: catalog.new_id()?, spec, next_due, revision: 1 };
        catalog.jobs.push(job.clone());
        self.save(&catalog)?;
        Ok(job)
    }

    /// Update only the revision displayed by the caller.
    pub(super) fn update(&self, expected: &Job, spec: JobSpec, now: u64) -> io::Result<Job> {
        if !spec.valid() {
            return Err(invalid_spec());
        }
        let _catalog_lock = self.catalog_lock()?;
        let mut catalog = self.load()?;
        self.reconcile_if_idle(&mut catalog, now)?;
        let index = catalog.job_index(expected)?;
        catalog.require_idle_job(&expected.id)?;
        if spec == expected.spec {
            return Ok(expected.clone());
        }
        let job = &mut catalog.jobs[index];
        if spec.cadence != job.spec.cadence || spec.source != job.spec.source || (spec.enabled && !job.spec.enabled) {
            job.next_due = spec.cadence.next_due(now)?;
        }
        job.bump_revision()?;
        job.spec = spec;
        let updated = job.clone();
        self.save(&catalog)?;
        Ok(updated)
    }

    pub(super) fn remove(&self, expected: &Job) -> io::Result<()> {
        let _catalog_lock = self.catalog_lock()?;
        let mut catalog = self.load()?;
        self.reconcile_if_idle(&mut catalog, now()?)?;
        let index = catalog.job_index(expected)?;
        catalog.require_idle_job(&expected.id)?;
        catalog.jobs.remove(index);
        self.save(&catalog)
    }

    /// Mark an enabled job due now without claiming the execution lock.
    pub(super) fn queue(&self, expected: &Job, now: u64) -> io::Result<Job> {
        let _catalog_lock = self.catalog_lock()?;
        let mut catalog = self.load()?;
        self.reconcile_if_idle(&mut catalog, now)?;
        let index = catalog.job_index(expected)?;
        catalog.require_idle_job(&expected.id)?;
        let job = &mut catalog.jobs[index];
        if !job.spec.enabled {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Enable this recovery job before running it."));
        }
        if job.next_due <= now {
            return Ok(job.clone());
        }
        job.bump_revision()?;
        job.next_due = now;
        let queued = job.clone();
        self.save(&catalog)?;
        Ok(queued)
    }

    /// Start the oldest due job. Its next due time is measured from this claim,
    /// so restarting late never replays missed occurrences in a burst.
    #[cfg(test)]
    pub(super) fn claim_due(&self, now: u64) -> io::Result<Option<Claim>> {
        self.claim_due_with(now, |_| Ok(Some(()))).map(|result| result.map(|(claim, ())| claim))
    }

    /// Claim the oldest due job admitted by `prepare`. A deferred job keeps
    /// its schedule and history. The callback runs under both locks and must
    /// use nonblocking admission without reentering this store.
    pub(super) fn claim_due_with<T>(&self, now: u64, mut prepare: impl FnMut(&Source) -> io::Result<Option<T>>) -> io::Result<Option<(Claim, T)>> {
        let Some(run_lock) = self.try_run_lock()? else { return Ok(None) };
        let _catalog_lock = self.catalog_lock()?;
        let mut catalog = self.load()?;
        if catalog.reconcile(now) {
            self.save(&catalog)?;
        }
        let mut due: Vec<_> =
            catalog.jobs.iter().enumerate().filter(|(_, job)| job.spec.enabled && job.next_due <= now).map(|(index, job)| (index, job.next_due)).collect();
        due.sort_by_key(|&(_, next_due)| next_due);

        for (index, _) in due {
            let job = &mut catalog.jobs[index];
            let Some(prepared) = prepare(&job.spec.source)? else { continue };
            job.next_due = job.spec.cadence.next_due(now)?;
            job.bump_revision()?;
            let job = job.clone();
            let id = catalog.start(Some(job.id.clone()), job.spec.source.history_source(), Operation::Backup, now)?;
            self.save(&catalog)?;
            return Ok(Some((Claim { job, lease: RunLease { store: self.clone(), id, _lock: run_lock } }, prepared)));
        }
        Ok(None)
    }

    /// Start a manual recovery operation or return WouldBlock when one is active.
    pub(super) fn start_manual(&self, source: RunSource, operation: Operation, now: u64) -> io::Result<RunLease> {
        let run_lock = self.try_run_lock()?.ok_or_else(recovery_busy)?;
        let _catalog_lock = self.catalog_lock()?;
        let mut catalog = self.load()?;
        catalog.reconcile(now);
        let id = catalog.start(None, source, operation, now)?;
        self.save(&catalog)?;
        Ok(RunLease { store: self.clone(), id, _lock: run_lock })
    }

    fn reconcile_if_idle(&self, catalog: &mut Snapshot, now: u64) -> io::Result<()> {
        if catalog.running_mut().is_some()
            && let Some(_run_lock) = self.try_run_lock()?
            && catalog.reconcile(now)
        {
            self.save(catalog)?;
        }
        Ok(())
    }

    fn load(&self) -> io::Result<Snapshot> {
        let file = match open_regular(&self.directory.join(CATALOG_FILE), false) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Snapshot::empty()),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.take((MAX_CATALOG_BYTES + 1) as u64).read_to_end(&mut bytes)?;
        if bytes.len() > MAX_CATALOG_BYTES {
            return Err(invalid_catalog());
        }
        let catalog: Snapshot = serde_json::from_slice(&bytes).map_err(|_| invalid_catalog())?;
        catalog.validate()?;
        Ok(catalog)
    }

    fn save(&self, catalog: &Snapshot) -> io::Result<()> {
        catalog.validate()?;
        let bytes = serde_json::to_vec(catalog).map_err(|_| invalid_catalog())?;
        if bytes.len() > MAX_CATALOG_BYTES {
            return Err(invalid_catalog());
        }
        // Only the catalog lock holder stages writes. Reclaim the one possible
        // leftover from an interrupted save before preparing another snapshot.
        let staging = self.directory.join(STAGED_CATALOG);
        match open_regular(&staging, false) {
            Ok(file) => {
                drop(file);
                std::fs::remove_file(&staging)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let write = || {
            let mut staged = crate::fsutil::create_private(&staging)?;
            staged.write_all(&bytes)?;
            staged.sync_all()?;
            drop(staged);
            std::fs::rename(&staging, self.directory.join(CATALOG_FILE))
        };
        if let Err(error) = write() {
            let _ = std::fs::remove_file(&staging);
            return Err(error);
        }
        #[cfg(unix)]
        {
            File::open(&self.directory)?.sync_all()?;
            File::open(self.directory.parent().ok_or_else(unavailable)?)?.sync_all()?;
        }
        Ok(())
    }

    fn catalog_lock(&self) -> io::Result<Lock> {
        let file = lock_file(&self.directory.join(CATALOG_LOCK))?;
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Lock(file)),
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => std::thread::sleep(LOCK_POLL),
                Err(TryLockError::WouldBlock) => return Err(io::Error::new(io::ErrorKind::WouldBlock, "Recovery history is being updated.")),
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
    }

    fn try_run_lock(&self) -> io::Result<Option<Lock>> {
        let file = lock_file(&self.directory.join(RUN_LOCK))?;
        match crate::fsutil::try_lock_settled(&file) {
            Ok(()) => Ok(Some(Lock(file))),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }
}

/// Seconds since the Unix epoch. Cadence is measured in elapsed UTC seconds.
pub(super) fn now() -> io::Result<u64> {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|elapsed| elapsed.as_secs()).map_err(|_| invalid_time())
}

fn lock_file(path: &Path) -> io::Result<File> {
    match crate::fsutil::create_private(path) {
        Ok(file) => {
            check_file(&file.metadata()?)?;
            Ok(file)
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => open_regular(path, true),
        Err(error) => Err(error),
    }
}

fn open_regular(path: &Path, write: bool) -> io::Result<File> {
    check_file(&path.symlink_metadata()?)?;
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
    let file = options.open(path)?;
    check_file(&file.metadata()?)?;
    Ok(file)
}

fn check_file(metadata: &Metadata) -> io::Result<()> {
    if !metadata.is_file() || metadata.len() > MAX_CATALOG_BYTES as u64 || is_reparse_point(metadata) || !is_private(metadata) {
        return Err(invalid_catalog());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if metadata.nlink() != 1 {
            return Err(invalid_catalog());
        }
    }
    Ok(())
}

#[cfg(windows)]
fn is_reparse_point(metadata: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

#[cfg(not(windows))]
fn is_reparse_point(_: &Metadata) -> bool {
    false
}

#[cfg(unix)]
fn is_private(metadata: &Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    metadata.permissions().mode() & 0o077 == 0
}

#[cfg(not(unix))]
fn is_private(_: &Metadata) -> bool {
    true
}

fn valid_path(path: &Path) -> bool {
    path.is_absolute() && path.to_str().is_some_and(|path| path.len() <= MAX_PATH_BYTES && !path.contains('\0'))
}

fn lower_hex(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn invalid_time() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "The recovery schedule timestamp is out of range.")
}

fn invalid_catalog() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "The local recovery catalog is invalid.")
}

fn invalid_spec() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "Choose a local database or saved profile and an absolute backup folder.")
}

fn unavailable() -> io::Error {
    io::Error::other("The local recovery catalog is unavailable.")
}

fn recovery_busy() -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, "Another database recovery operation is running.")
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 24 * 60 * 60;

    fn fixture() -> (tempfile::TempDir, Store) {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(&directory.path().join(DIRECTORY)).unwrap();
        (directory, store)
    }

    fn spec(directory: &Path) -> JobSpec {
        JobSpec { source: Source::SQLite(directory.join("contacts.sqlite3")), folder: directory.join("backups"), cadence: Cadence::Daily, enabled: true }
    }

    #[test]
    fn recovery_store_rebinding_keeps_the_job_and_history() {
        let (directory, store) = fixture();
        let legacy = store.create(spec(directory.path()), 10).unwrap();
        assert!(matches!(store.snapshot(20).unwrap().jobs[0].spec.source, Source::SQLite(_)));
        let queued = store.queue(&legacy, 20).unwrap();
        let claim = store.claim_due(20).unwrap().unwrap();
        claim.lease.finish(Outcome::Succeeded, 21).unwrap();
        let before = store.snapshot(22).unwrap();
        let succeeded = before.runs[0].clone();
        let saved = &before.jobs[0];
        assert_ne!(queued.next_due, saved.next_due);

        let path = directory.path().join("confirmed.sqlite3");
        let mut next = saved.spec.clone();
        next.source = Source::SQLiteBound { path: path.clone(), identity: "A".repeat(64) };
        assert_eq!(store.update(saved, next.clone(), 22).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        next.source = Source::SQLiteBound { path: path.clone(), identity: "a".repeat(64) };
        let updated = store.update(saved, next, 22).unwrap();
        let after = store.snapshot(22).unwrap();
        assert_eq!(after.jobs, std::slice::from_ref(&updated));
        assert_eq!(after.runs, [succeeded]);
        assert_eq!(updated.id, legacy.id);
        assert_eq!(updated.spec.cadence, legacy.spec.cadence);
        assert_eq!(updated.spec.source.sqlite_path(), Some(path.as_path()));
        assert_eq!(updated.next_due, 22 + DAY);
    }

    #[test]
    fn recovery_schedule_changes_require_exact_revision_and_resume_without_a_backlog() {
        let (directory, store) = fixture();
        let options = spec(directory.path());
        let original = store.create(options.clone(), 42).unwrap();
        assert_eq!(original.next_due, 42 + DAY);
        assert!(store.claim_due(42).unwrap().is_none());

        let mut paused = options.clone();
        paused.enabled = false;
        let paused = store.update(&original, paused, 100).unwrap();
        assert_eq!(paused.id, original.id);
        assert_eq!(paused.next_due, original.next_due);
        assert_eq!(store.remove(&original).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(store.queue(&paused, 101).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert!(store.claim_due(20 * DAY).unwrap().is_none());

        let resumed = store.update(&paused, options, 20 * DAY).unwrap();
        assert_eq!(resumed.id, original.id);
        assert_eq!(resumed.next_due, 21 * DAY);
        assert!(store.claim_due(20 * DAY).unwrap().is_none());

        let queued = store.queue(&resumed, 20 * DAY + 1).unwrap();
        assert_eq!(queued.next_due, 20 * DAY + 1);
        assert_eq!(store.queue(&queued, 20 * DAY + 2).unwrap(), queued);
        let claim = store.claim_due(20 * DAY + 2).unwrap().unwrap();
        assert_eq!(claim.job.next_due, 21 * DAY + 2);
        assert_eq!(store.remove(&claim.job).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        claim.lease.finish(Outcome::Succeeded, 20 * DAY + 10).unwrap();

        store.remove(&claim.job).unwrap();
        let snapshot = store.snapshot(21 * DAY).unwrap();
        assert!(snapshot.jobs.is_empty());
        assert_eq!(snapshot.runs[0].job_id.as_deref(), Some(claim.job.id.as_str()));
        assert_eq!(snapshot.runs[0].outcome, Outcome::Succeeded);
        let history = std::fs::read_to_string(store.directory.join(CATALOG_FILE)).unwrap();
        assert!(!history.contains("contacts.sqlite3"));
        assert!(!history.contains("backups"));
    }

    #[test]
    fn recovery_claim_reconciles_only_an_abandoned_worker_and_skips_missed_runs() {
        let (directory, first) = fixture();
        let second = Store::open(&first.directory).unwrap();
        let original = first.create(spec(directory.path()), 10).unwrap();

        let claim = first.claim_due(15 * DAY).unwrap().unwrap();
        let run_id = claim.lease.id().to_owned();
        assert_eq!(claim.job.next_due, 16 * DAY);
        assert!(second.claim_due(15 * DAY).unwrap().is_none());
        let blocked = second.start_manual(RunSource::Server(Engine::Mysql), Operation::Restore, 15 * DAY).unwrap_err();
        assert_eq!(blocked.kind(), io::ErrorKind::WouldBlock);

        let snapshot = second.snapshot(50 * DAY).unwrap();
        assert_eq!(snapshot.runs[0].id, run_id);
        assert_eq!(snapshot.runs[0].outcome, Outcome::Running);
        assert_eq!(snapshot.runs[0].finished_at, None);

        drop(claim);
        assert!(second.claim_due(15 * DAY + 1).unwrap().is_none());
        let snapshot = first.snapshot(15 * DAY + 2).unwrap();
        assert_eq!(snapshot.runs[0].outcome, Outcome::Interrupted);
        assert_eq!(snapshot.runs[0].finished_at, Some(15 * DAY + 1));
        assert_eq!(snapshot.jobs[0].id, original.id);
        assert_eq!(snapshot.jobs[0].next_due, 16 * DAY);

        let manual = second.start_manual(RunSource::Server(Engine::Postgres), Operation::Restore, 15 * DAY + 5).unwrap();
        let manual_id = manual.id().to_owned();
        manual.finish(Outcome::Partial, 15 * DAY + 4).unwrap();
        let snapshot = first.snapshot(15 * DAY + 6).unwrap();
        assert_eq!(snapshot.runs.len(), 2);
        let report = &snapshot.runs[0];
        assert_eq!(report.id, manual_id);
        assert_eq!(report.job_id, None);
        assert_eq!(report.source, RunSource::Server(Engine::Postgres));
        assert_eq!(report.outcome, Outcome::Partial);
        assert_eq!(report.finished_at, Some(15 * DAY + 5));
    }

    #[test]
    fn recovery_claim_defers_without_changing_the_job_and_continues_in_due_order() {
        let (directory, store) = fixture();
        let mut options = spec(directory.path());
        let older = options.source.clone();
        options.source = Source::SQLite(directory.path().join("second.sqlite3"));
        let newer = store.create(options.clone(), 20).unwrap();
        options.source = older;
        let older = store.create(options.clone(), 10).unwrap();
        options.source = Source::SQLite(directory.path().join("future.sqlite3"));
        let future = store.create(options, 40).unwrap();
        let now = DAY + 30;
        let old_run = store.start_manual(RunSource::SQLite, Operation::Backup, now - 1).unwrap();
        let interrupted = old_run.id().to_owned();
        drop(old_run);

        let mut checked = Vec::new();
        assert!(
            store
                .claim_due_with(now, |source| {
                    checked.push(source.clone());
                    Ok(None::<()>)
                })
                .unwrap()
                .is_none()
        );
        assert_eq!(checked, [older.spec.source.clone(), newer.spec.source.clone()]);
        // Read the persisted catalog directly, so reading cannot itself
        // reconcile the abandoned operation and mask a missed write.
        let before = store.load().unwrap();
        assert_eq!(before.jobs, [newer.clone(), older.clone(), future.clone()]);
        assert_eq!(before.runs.len(), 1);
        assert_eq!(before.runs[0].id, interrupted);
        assert_eq!(before.runs[0].outcome, Outcome::Interrupted);
        assert_eq!(before.runs[0].finished_at, Some(now));

        let (claim, prepared) = store.claim_due_with(now, |source| Ok((source == &newer.spec.source).then(|| source.clone()))).unwrap().unwrap();
        assert_eq!(prepared, newer.spec.source);
        assert_eq!(claim.job.id, newer.id);
        assert_eq!(claim.job.next_due, now + DAY);
        let started = store.load().unwrap();
        assert_eq!(started.jobs, [claim.job.clone(), older, future]);
        assert_eq!(started.runs.len(), 2);
        assert_eq!(started.runs[0].job_id.as_deref(), Some(newer.id.as_str()));
        assert_eq!(started.runs[0].outcome, Outcome::Running);
        assert_eq!(started.runs[1], before.runs[0]);
        claim.lease.finish(Outcome::Succeeded, now + 1).unwrap();
    }

    #[test]
    fn recovery_history_keeps_the_latest_bounded_attempts() {
        let (_directory, store) = fixture();
        let mut snapshot = Snapshot::empty();
        let mut oldest = String::new();
        for i in 0..MAX_RUNS {
            let id = snapshot.start(None, RunSource::SQLite, Operation::Backup, i as u64).unwrap();
            if i == 0 {
                oldest = id;
            }
            snapshot.running_mut().unwrap().finish(Outcome::Succeeded, i as u64);
        }
        store.save(&snapshot).unwrap();
        let lease = store.start_manual(RunSource::SQLite, Operation::Backup, MAX_RUNS as u64).unwrap();
        let active = store.snapshot(MAX_RUNS as u64 + DAY).unwrap();
        assert_eq!(active.runs.len(), MAX_RUNS);
        assert_eq!(active.runs[0].id, lease.id());
        assert_eq!(active.runs[0].outcome, Outcome::Running);
        assert!(active.runs.iter().all(|run| run.id != oldest));
        lease.finish(Outcome::Cancelled, MAX_RUNS as u64 + 1).unwrap();
    }

    #[test]
    fn recovery_history_keeps_job_records_from_an_existing_v1_catalog() {
        let (directory, store) = fixture();
        let job = store.create(spec(directory.path()), 0).unwrap();
        let mut snapshot = store.snapshot(0).unwrap();
        let deleted_job = "f".repeat(32);
        let mut record = |job_id, at, outcome| {
            let id = snapshot.start(job_id, RunSource::SQLite, Operation::Backup, at).unwrap();
            snapshot.running_mut().unwrap().finish(outcome, at);
            id
        };
        let deleted = record(Some(deleted_job), 1, Outcome::Succeeded);
        let obsolete = record(Some(job.id.clone()), 2, Outcome::Succeeded);
        let success = record(Some(job.id.clone()), 3, Outcome::Succeeded);
        let failure = record(Some(job.id.clone()), 2, Outcome::Failed);
        for at in 4..MAX_RUNS as u64 {
            record(None, at, Outcome::Succeeded);
        }
        store.save(&snapshot).unwrap();
        let catalog_path = store.directory.join(CATALOG_FILE);
        let on_disk: serde_json::Value = serde_json::from_slice(&std::fs::read(&catalog_path).unwrap()).unwrap();
        assert_eq!(on_disk["version"], 1);
        assert_eq!(on_disk.as_object().unwrap().len(), 3);

        for at in MAX_RUNS as u64..MAX_RUNS as u64 + 3 {
            store.start_manual(RunSource::SQLite, Operation::Backup, at).unwrap().finish(Outcome::Succeeded, at).unwrap();
        }
        let saved = store.snapshot(MAX_RUNS as u64 + 3).unwrap();
        assert_eq!(saved.runs.len(), MAX_RUNS);
        assert_eq!(
            saved.job_runs(&job.id).map(|run| (run.id.as_str(), run.outcome)).collect::<Vec<_>>(),
            [(failure.as_str(), Outcome::Failed), (success.as_str(), Outcome::Succeeded),]
        );
        assert!(!saved.runs.iter().any(|run| run.id == deleted || run.id == obsolete));

        store.remove(&job).unwrap();
        for at in MAX_RUNS as u64 + 3..MAX_RUNS as u64 + 5 {
            store.start_manual(RunSource::SQLite, Operation::Backup, at).unwrap().finish(Outcome::Succeeded, at).unwrap();
        }
        assert!(store.snapshot(MAX_RUNS as u64 + 5).unwrap().job_runs(&job.id).next().is_none());
    }

    #[test]
    fn recovery_history_protects_recent_attempt_and_success_at_full_job_capacity() {
        let directory = tempfile::tempdir().unwrap();
        let mut snapshot = Snapshot::empty();
        snapshot.jobs = (0..MAX_JOBS).map(|index| Job { id: format!("{index:032x}"), spec: spec(directory.path()), next_due: DAY, revision: 1 }).collect();
        let job_ids = snapshot.jobs.iter().map(|job| job.id.clone()).collect::<Vec<_>>();
        for (index, id) in job_ids.iter().enumerate() {
            for outcome in [Outcome::Succeeded, Outcome::Failed] {
                snapshot.start(Some(id.clone()), RunSource::SQLite, Operation::Backup, index as u64).unwrap();
                snapshot.running_mut().unwrap().finish(outcome, index as u64);
            }
        }
        for at in 2 * MAX_JOBS..=MAX_RUNS {
            snapshot.start(None, RunSource::SQLite, Operation::Backup, at as u64).unwrap();
            snapshot.running_mut().unwrap().finish(Outcome::Succeeded, at as u64);
        }
        assert_eq!(snapshot.runs.len(), MAX_RUNS);
        for id in &job_ids {
            assert_eq!(snapshot.job_runs(id).map(|run| run.outcome).collect::<Vec<_>>(), [Outcome::Failed, Outcome::Succeeded]);
        }

        let latest = snapshot.start(Some(job_ids[0].clone()), RunSource::SQLite, Operation::Backup, MAX_RUNS as u64 + 1).unwrap();
        assert_eq!(snapshot.runs.len(), MAX_RUNS);
        assert_eq!(snapshot.runs[0].id, latest);
        assert_eq!(snapshot.job_runs(&job_ids[0]).map(|run| run.outcome).collect::<Vec<_>>(), [Outcome::Running, Outcome::Succeeded]);
        assert_eq!(snapshot.job_runs(&job_ids[1]).map(|run| run.outcome).collect::<Vec<_>>(), [Outcome::Failed, Outcome::Succeeded]);
        snapshot.validate().unwrap();
    }

    #[test]
    fn recovery_rejects_invalid_paths_profiles_and_unrecognized_catalog_versions() {
        let (directory, store) = fixture();
        let mut options = spec(directory.path());
        options.folder = PathBuf::from("relative");
        assert_eq!(store.create(options, 0).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        let mut options = spec(directory.path());
        options.source = Source::Server { profile_id: "missing".into(), engine: Engine::Mysql, fingerprint: "0".repeat(64) };
        assert_eq!(store.create(options, 0).unwrap_err().kind(), io::ErrorKind::InvalidInput);

        let path = store.directory.join(CATALOG_FILE);
        let invalid = br#"{"version":9,"jobs":[],"runs":[]}"#;
        crate::fsutil::write_private(&path, invalid).unwrap();
        assert_eq!(store.snapshot(20).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(store.create(spec(directory.path()), 0).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read(path).unwrap(), invalid);
    }

    #[test]
    fn recovery_publishes_over_a_staging_file_left_by_an_interrupted_save() {
        let (directory, store) = fixture();
        let first = store.create(spec(directory.path()), 0).unwrap();
        let staging = store.directory.join(STAGED_CATALOG);
        crate::fsutil::write_private(&staging, b"incomplete").unwrap();
        assert_eq!(store.snapshot(1).unwrap().jobs.as_slice(), std::slice::from_ref(&first));
        let second = store.create(spec(directory.path()), 2).unwrap();
        assert_eq!(store.snapshot(3).unwrap().jobs, [first, second]);
        assert!(!staging.exists());
    }

    const CHILD_DIRECTORY: &str = "DATAFLECT_TEST_RECOVERY_CHILD_DIRECTORY";
    const CHILD_MODE: &str = "DATAFLECT_TEST_RECOVERY_CHILD_MODE";

    #[test]
    fn recovery_lease_is_cross_process_and_released_on_process_exit() {
        let (_directory, store) = fixture();
        let probe = |mode: &str| {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("recovery_catalog_lock_child_process_probe")
                .arg("--nocapture")
                .env(CHILD_DIRECTORY, &store.directory)
                .env(CHILD_MODE, mode)
                .output()
                .unwrap();
            assert!(output.status.success(), "probe {mode}: {:?}", output);
            assert!(String::from_utf8_lossy(&output.stdout).contains("recovery child observed requested state"));
        };
        let lease = store.start_manual(RunSource::SQLite, Operation::Backup, 30).unwrap();
        probe("blocked");
        lease.finish(Outcome::Succeeded, 40).unwrap();
        probe("abandon");
        let runs = store.snapshot(100).unwrap().runs;
        assert_eq!(runs[0].outcome, Outcome::Interrupted);
        assert_eq!(runs[0].finished_at, Some(100));
        assert_eq!(runs[1].outcome, Outcome::Succeeded);
    }

    #[test]
    fn recovery_catalog_lock_child_process_probe() {
        let Some(directory) = std::env::var_os(CHILD_DIRECTORY) else { return };
        let store = Store::open(Path::new(&directory)).unwrap();
        match std::env::var(CHILD_MODE).unwrap().as_str() {
            "blocked" => {
                assert_eq!(store.snapshot(80).unwrap().runs[0].outcome, Outcome::Running);
                let blocked = store.start_manual(RunSource::SQLite, Operation::Backup, 80).unwrap_err();
                assert_eq!(blocked.kind(), io::ErrorKind::WouldBlock);
            }
            "abandon" => {
                let _lease = store.start_manual(RunSource::SQLite, Operation::Backup, 70).unwrap();
                println!("recovery child observed requested state");
                // Exercise OS cleanup without dropping the live lease or writing its outcome.
                std::process::exit(0);
            }
            mode => panic!("Unexpected child recovery probe mode {mode}"),
        }
        println!("recovery child observed requested state");
    }
}
