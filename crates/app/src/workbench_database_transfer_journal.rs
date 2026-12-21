//! Private write-ahead evidence for signed table transfer batches.
//!
//! A batch remains pending until its lease publishes a known outcome or a
//! later reader explicitly resolves that exact ticket. Pending records never expire.

use std::collections::BTreeSet;
use std::fs::{File, Metadata, OpenOptions, TryLockError};
use std::io::{self, Read, Write as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const DIRECTORY: &str = "database-transfer";
const CATALOG: &str = "pending.json";
const STAGING: &str = ".pending-stage";
const CATALOG_LOCK: &str = "catalog.lock";
const VERSION: u8 = 4;
const MAX_SCOPES: usize = 32;
const MAX_ROWS: usize = 50;
const MAX_LEGACY_FILE_BYTES: u64 = 512 * 1024;
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
pub(super) const MAX_GROUPS: usize = 1000;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Batch {
    pub(super) scope: String,
    pub(super) source_layout: String,
    pub(super) target_layout: String,
    pub(super) rows: Vec<Row>,
}

impl Batch {
    fn valid(&self) -> bool {
        let mut keys = BTreeSet::new();
        digest(&self.scope)
            && digest(&self.source_layout)
            && digest(&self.target_layout)
            && (1..=MAX_ROWS).contains(&self.rows.len())
            && self.rows.iter().all(|row| digest(&row.key) && keys.insert(row.key.as_str()) && row.before.as_deref().is_none_or(digest) && digest(&row.after))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Row {
    pub(super) key: String,
    pub(super) before: Option<String>,
    pub(super) after: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Pending {
    pub(super) batch: Batch,
    // Legacy manual records can be acknowledged with their exact ticket, but
    // cannot establish which TLS trust source authenticated their target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    target_identity: Option<String>,
    ticket: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    group: Option<PendingGroup>,
}

impl Pending {
    pub(super) fn is_job(&self) -> bool {
        self.group.is_some()
    }

    pub(super) fn matches_target_identity(&self, identity: &str) -> bool {
        self.target_identity.as_deref() == Some(identity)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct PendingGroup {
    job_id: u64,
    index: usize,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Group {
    pub(super) digest: String,
    pub(super) boundary: String,
    pub(super) inserted: usize,
    pub(super) updated: usize,
}

impl Group {
    fn valid(&self) -> bool {
        digest(&self.digest) && digest(&self.boundary) && self.inserted.checked_add(self.updated).is_some_and(|count| (1..=MAX_ROWS).contains(&count))
    }

    fn matches(&self, batch: &Batch) -> bool {
        let updated = batch.rows.iter().filter(|row| row.before.is_some()).count();
        self.updated == updated
            && self.inserted == batch.rows.len() - updated
            && batch.rows.last().is_some_and(|row| row.key == self.boundary)
            && group_digest(&batch.rows).is_some_and(|digest| digest == self.digest)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct JobSpec {
    pub(super) scope: String,
    pub(super) identity: String,
    pub(super) source_layout: String,
    pub(super) target_layout: String,
    pub(super) groups: Vec<Group>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) metadata: Option<JobMetadata>,
}

/// Local locators for display and reopening. The reviewed hashes provide the binding.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct JobMetadata {
    pub(super) source: JobTable,
    pub(super) target: JobTable,
}

impl JobMetadata {
    fn valid(&self) -> bool {
        self.source.valid() && self.target.valid()
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct JobTable {
    pub(super) profile_id: String,
    pub(super) schema: String,
    pub(super) table: String,
}

impl JobTable {
    fn valid(&self) -> bool {
        let identifier = |value: &str| !value.is_empty() && value.len() <= 512 && !value.contains('\0');
        self.profile_id.len() == 32 && lower_hex(&self.profile_id) && identifier(&self.schema) && identifier(&self.table)
    }
}

impl JobSpec {
    fn valid(&self) -> bool {
        let mut boundaries = BTreeSet::new();
        let mut groups = BTreeSet::new();
        digest(&self.scope)
            && digest(&self.identity)
            && digest(&self.source_layout)
            && digest(&self.target_layout)
            && (1..=MAX_GROUPS).contains(&self.groups.len())
            && self.metadata.as_ref().is_none_or(JobMetadata::valid)
            && self.groups.iter().all(|group| group.valid() && boundaries.insert(group.boundary.as_str()) && groups.insert(group.digest.as_str()))
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Job {
    pub(super) spec: JobSpec,
    pub(super) completed: usize,
    id: u64,
    last_receipt: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) last_attempt_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) last_success_at: Option<u64>,
}

impl Job {
    pub(super) fn same_id(&self, other: &Self) -> bool {
        self.id == other.id && self.spec.scope == other.spec.scope
    }

    fn same_checkpoint(&self, other: &Self) -> bool {
        self.id == other.id && self.spec == other.spec && self.completed == other.completed && self.last_receipt == other.last_receipt
    }

    fn finished(&self) -> bool {
        self.completed == self.spec.groups.len()
    }

    fn validates_group(&self, pending: &Pending) -> bool {
        pending.group == Some(PendingGroup { job_id: self.id, index: self.completed })
            && pending.ticket > self.last_receipt.unwrap_or(self.id)
            && self.spec.scope == pending.batch.scope
            && self.spec.source_layout == pending.batch.source_layout
            && self.spec.target_layout == pending.batch.target_layout
            && self.spec.groups.get(self.completed).is_some_and(|group| group.matches(&pending.batch))
    }
}

/// One job and its current scope's pending batch, captured together.
#[derive(Clone, Debug)]
pub(super) struct JobRecord {
    pub(super) job: Job,
    pub(super) pending: Option<Pending>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    version: u8,
    last_ticket: u64,
    pending: Vec<Pending>,
    #[serde(default)]
    jobs: Vec<Job>,
}

impl Catalog {
    fn empty() -> Self {
        Self { version: VERSION, last_ticket: 0, pending: Vec::new(), jobs: Vec::new() }
    }

    fn validate(&self) -> io::Result<()> {
        let mut pending_scopes = BTreeSet::new();
        let mut job_scopes = BTreeSet::new();
        let mut tickets = BTreeSet::new();
        if !matches!(self.version, 1..=VERSION)
            || self.version == 1 && (!self.jobs.is_empty() || self.pending.iter().any(Pending::is_job))
            || self.pending.len() > MAX_SCOPES
            || self.jobs.len() > MAX_SCOPES
            || self.jobs.iter().any(|job| {
                !job.spec.valid()
                    || self.version < 3 && job.spec.metadata.is_some()
                    || !job_scopes.insert(job.spec.scope.as_str())
                    || !tickets.insert(job.id)
                    || job.id == 0
                    || job.id > self.last_ticket
                    || job.completed > job.spec.groups.len()
                    || (job.completed == 0) != job.last_receipt.is_none()
                    || job.last_receipt.is_some_and(|ticket| ticket <= job.id || ticket > self.last_ticket || !tickets.insert(ticket))
            })
            || self.pending.iter().any(|entry| {
                !entry.batch.valid()
                    || entry.target_identity.as_deref().is_some_and(|identity| self.version < 4 || entry.is_job() || !digest(identity))
                    || !pending_scopes.insert(entry.batch.scope.as_str())
                    || !tickets.insert(entry.ticket)
                    || entry.ticket == 0
                    || entry.ticket > self.last_ticket
                    || if entry.is_job() {
                        self.job(&entry.batch.scope).is_none_or(|job| !job.validates_group(entry))
                    } else {
                        self.job(&entry.batch.scope).is_some_and(|job| !job.finished())
                    }
            })
            || pending_scopes.union(&job_scopes).count() > MAX_SCOPES
        {
            return Err(invalid_catalog());
        }
        Ok(())
    }

    fn job(&self, scope: &str) -> Option<&Job> {
        self.jobs.iter().find(|job| job.spec.scope == scope)
    }

    fn pending(&self, scope: &str) -> Option<&Pending> {
        self.pending.iter().find(|entry| entry.batch.scope == scope)
    }

    fn pending_index(&self, expected: &Pending) -> io::Result<usize> {
        self.pending.iter().position(|entry| entry == expected).ok_or_else(changed)
    }

    fn job_index(&self, expected: &Job) -> io::Result<usize> {
        // Recording an attempt does not advance or invalidate a checkpoint.
        self.jobs.iter().position(|job| job.same_checkpoint(expected)).ok_or_else(changed)
    }

    fn require_manual(&self, scope: &str) -> io::Result<()> {
        if self.pending(scope).is_some() || self.job(scope).is_some_and(|job| !job.finished()) {
            return Err(unfinished());
        }
        Ok(())
    }

    fn next_ticket(&mut self) -> io::Result<u64> {
        self.last_ticket = self.last_ticket.checked_add(1).ok_or_else(unavailable)?;
        Ok(self.last_ticket)
    }

    fn permit_scope(&self, scope: &str) -> io::Result<()> {
        let scopes =
            self.jobs.iter().map(|job| job.spec.scope.as_str()).chain(self.pending.iter().map(|entry| entry.batch.scope.as_str())).collect::<BTreeSet<_>>();
        if !scopes.contains(scope) && scopes.len() == MAX_SCOPES {
            return Err(io::Error::other("The transfer journal is full."));
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub(super) struct Store {
    directory: PathBuf,
}

/// Holds a scope's execution lock independently from the initiating window.
/// Dropping it is deliberately not a notification of a known outcome.
#[derive(Debug)]
pub(super) struct Lease {
    store: Store,
    pending: Pending,
    _execution: ScopeLease,
}

impl Lease {
    /// Clear the pending batch after the caller has established a known outcome.
    pub(super) fn finish(self) -> io::Result<()> {
        self.store.clear(&self.pending)
    }
}

#[derive(Debug)]
pub(super) struct ScopeLease {
    _file: File,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum KnownOutcome {
    Applied,
    NotApplied,
}

#[derive(Debug)]
pub(super) struct JobLease {
    store: Store,
    job: Job,
    _execution: ScopeLease,
}

impl JobLease {
    pub(super) fn stage_group(&mut self, batch: Batch, digest: &str) -> io::Result<Pending> {
        if !batch.valid() {
            return Err(invalid_input());
        }
        let _catalog = self.store.catalog_lock()?;
        let mut catalog = self.store.load()?;
        let job_index = catalog.job_index(&self.job)?;
        if catalog.pending(&batch.scope).is_some() {
            return Err(unfinished());
        }
        let Group { digest: expected, .. } = self.job.spec.groups.get(self.job.completed).ok_or_else(changed)?;
        if digest != expected {
            return Err(changed());
        }
        let group = PendingGroup { job_id: self.job.id, index: self.job.completed };
        let pending = Pending { batch, target_identity: None, ticket: catalog.next_ticket()?, group: Some(group) };
        if !self.job.validates_group(&pending) {
            return Err(invalid_input());
        }
        let job = &mut catalog.jobs[job_index];
        job.last_attempt_at = super::recovery_jobs_store::now().ok().or(job.last_attempt_at);
        let updated = job.clone();
        catalog.pending.push(pending.clone());
        self.store.save(&catalog)?;
        self.job = updated;
        Ok(pending)
    }

    /// The pending ticket, receipt, and cursor are changed by a single publication.
    pub(super) fn complete_group(&mut self, expected: &Pending, outcome: KnownOutcome) -> io::Result<Job> {
        if !self.job.validates_group(expected) {
            return Err(changed());
        }
        let job = self.store.settle_group(expected, outcome)?;
        self.job = job.clone();
        Ok(job)
    }
}

impl Store {
    pub(super) fn open_default() -> io::Result<Self> {
        let state = crate::workbench::state_path().ok_or_else(unavailable)?;
        let root = state.parent().filter(|path| !path.as_os_str().is_empty()).ok_or_else(unavailable)?;
        Self::open(&root.join(DIRECTORY))
    }

    fn open(directory: &Path) -> io::Result<Self> {
        match directory.symlink_metadata() {
            Ok(metadata) => check_dir(&metadata)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => crate::fsutil::create_private_dir(directory)?,
            Err(error) => return Err(error),
        }
        check_dir(&directory.symlink_metadata()?)?;
        protect_path(directory, true)?;
        Ok(Self { directory: directory.canonicalize()? })
    }

    pub(super) fn status(&self, scope: &str) -> io::Result<(Option<Job>, Option<Pending>)> {
        validate_scope(scope)?;
        let _catalog = self.catalog_lock()?;
        let catalog = self.load()?;
        Ok((catalog.job(scope).cloned(), catalog.pending(scope).cloned()))
    }

    /// List recent jobs first, including records predating reopen metadata.
    pub(super) fn jobs(&self) -> io::Result<Vec<JobRecord>> {
        let _catalog = self.catalog_lock()?;
        let Catalog { jobs, pending, .. } = self.load()?;
        let mut records = jobs
            .into_iter()
            .map(|job| {
                let pending = pending.iter().find(|entry| entry.batch.scope == job.spec.scope).cloned();
                JobRecord { job, pending }
            })
            .collect::<Vec<_>>();
        records.sort_unstable_by_key(|record| std::cmp::Reverse(record.job.id));
        Ok(records)
    }

    /// Advisory only. A colliding scope stripe also counts as busy.
    pub(super) fn job_is_running(&self, scope: &str) -> io::Result<bool> {
        validate_scope(scope)?;
        match self.execution_lock(scope) {
            Ok(_) => Ok(false),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(true),
            Err(error) => Err(error),
        }
    }

    #[cfg(test)]
    pub(super) fn pending(&self, scope: &str) -> io::Result<Option<Pending>> {
        self.status(scope).map(|(_, pending)| pending)
    }

    pub(super) fn begin(&self, batch: Batch, target_identity: String) -> io::Result<Lease> {
        if !batch.valid() || !digest(&target_identity) {
            return Err(invalid_input());
        }
        let execution = self.execution_lock(&batch.scope)?;
        let _catalog = self.catalog_lock()?;
        let mut catalog = self.load()?;
        catalog.require_manual(&batch.scope)?;
        catalog.permit_scope(&batch.scope)?;
        let pending = Pending { batch, target_identity: Some(target_identity), ticket: catalog.next_ticket()?, group: None };
        catalog.pending.push(pending.clone());
        self.save(&catalog)?;
        Ok(Lease { store: self.clone(), pending, _execution: execution })
    }

    pub(super) fn resolve(&self, expected: &Pending) -> io::Result<()> {
        validate_scope(&expected.batch.scope)?;
        if expected.is_job() {
            return Err(invalid_input());
        }
        let _execution = self.execution_lock(&expected.batch.scope)?;
        self.clear(expected)
    }

    fn clear(&self, expected: &Pending) -> io::Result<()> {
        let _catalog = self.catalog_lock()?;
        let mut catalog = self.load()?;
        let index = catalog.pending_index(expected)?;
        catalog.pending.remove(index);
        self.save(&catalog)
    }

    /// Keep an unjournaled manual transfer mutually exclusive through its apply.
    pub(super) fn guard_manual(&self, scope: &str) -> io::Result<ScopeLease> {
        validate_scope(scope)?;
        let execution = self.execution_lock(scope)?;
        let _catalog = self.catalog_lock()?;
        self.load()?.require_manual(scope)?;
        Ok(execution)
    }

    #[cfg(test)]
    pub(super) fn job(&self, scope: &str) -> io::Result<Option<Job>> {
        self.status(scope).map(|(job, _)| job)
    }

    pub(super) fn start_job(&self, spec: JobSpec) -> io::Result<Job> {
        if !spec.valid() {
            return Err(invalid_input());
        }
        let _execution = self.execution_lock(&spec.scope)?;
        let _catalog = self.catalog_lock()?;
        let mut catalog = self.load()?;
        if catalog.pending(&spec.scope).is_some() || catalog.job(&spec.scope).is_some() {
            return Err(unfinished());
        }
        catalog.permit_scope(&spec.scope)?;
        let job = Job { spec, completed: 0, id: catalog.next_ticket()?, last_receipt: None, last_attempt_at: None, last_success_at: None };
        catalog.jobs.push(job.clone());
        self.save(&catalog)?;
        Ok(job)
    }

    pub(super) fn claim_job(&self, expected: &Job) -> io::Result<JobLease> {
        let scope = &expected.spec.scope;
        validate_scope(scope)?;
        let execution = self.execution_lock(scope)?;
        let _catalog = self.catalog_lock()?;
        let catalog = self.load()?;
        catalog.job_index(expected)?;
        if expected.finished() || catalog.pending(scope).is_some() {
            return Err(unfinished());
        }
        Ok(JobLease { store: self.clone(), job: expected.clone(), _execution: execution })
    }

    /// Add local reopening information to an unchanged job after its binding was checked.
    pub(super) fn attach_job_metadata(&self, expected: &Job, metadata: JobMetadata) -> io::Result<Job> {
        let scope = &expected.spec.scope;
        validate_scope(scope)?;
        if !metadata.valid() {
            return Err(invalid_input());
        }
        let _execution = self.execution_lock(scope)?;
        let _catalog = self.catalog_lock()?;
        let mut catalog = self.load()?;
        let index = catalog.job_index(expected)?;
        let job = &mut catalog.jobs[index];
        if job.spec.metadata.is_some() {
            return Err(unfinished());
        }
        job.spec.metadata = Some(metadata);
        let refreshed = job.clone();
        self.save(&catalog)?;
        Ok(refreshed)
    }

    pub(super) fn discard_job(&self, expected: &Job) -> io::Result<()> {
        let scope = &expected.spec.scope;
        validate_scope(scope)?;
        let _execution = self.execution_lock(scope)?;
        let _catalog = self.catalog_lock()?;
        let mut catalog = self.load()?;
        let index = catalog.job_index(expected)?;
        if catalog.pending(scope).is_some_and(Pending::is_job) {
            return Err(unfinished());
        }
        catalog.jobs.remove(index);
        self.save(&catalog)
    }

    /// Explicitly forget an unresolved job and its pending ticket together.
    pub(super) fn abandon_job(&self, expected: &Job, pending: &Pending) -> io::Result<()> {
        let scope = &expected.spec.scope;
        validate_scope(scope)?;
        if !expected.validates_group(pending) {
            return Err(changed());
        }
        let _execution = self.execution_lock(scope)?;
        let _catalog = self.catalog_lock()?;
        let mut catalog = self.load()?;
        let job_index = catalog.job_index(expected)?;
        let pending_index = catalog.pending_index(pending)?;
        catalog.jobs.remove(job_index);
        catalog.pending.remove(pending_index);
        self.save(&catalog)
    }

    /// Confirm a pending job group after its target postimages were verified.
    pub(super) fn resolve_job(&self, expected: &Pending) -> io::Result<Job> {
        self.resolve_group(expected, KnownOutcome::Applied)
    }

    /// Remove only this pending group after the caller verifies its target preimages.
    pub(super) fn resolve_job_not_applied(&self, expected: &Pending) -> io::Result<Job> {
        self.resolve_group(expected, KnownOutcome::NotApplied)
    }

    fn resolve_group(&self, expected: &Pending, outcome: KnownOutcome) -> io::Result<Job> {
        validate_scope(&expected.batch.scope)?;
        if !expected.is_job() {
            return Err(invalid_input());
        }
        let _execution = self.execution_lock(&expected.batch.scope)?;
        self.settle_group(expected, outcome)
    }

    fn settle_group(&self, expected: &Pending, outcome: KnownOutcome) -> io::Result<Job> {
        let _catalog = self.catalog_lock()?;
        let mut catalog = self.load()?;
        let index = catalog.pending_index(expected)?;
        let job = catalog.jobs.iter_mut().find(|job| job.validates_group(expected)).ok_or_else(changed)?;
        if outcome == KnownOutcome::Applied {
            job.completed += 1;
            job.last_receipt = Some(expected.ticket);
            job.last_success_at = super::recovery_jobs_store::now().ok().or(job.last_success_at);
        }
        let job = job.clone();
        catalog.pending.remove(index);
        self.save(&catalog)?;
        Ok(job)
    }

    fn load(&self) -> io::Result<Catalog> {
        let file = match open_regular(&self.directory.join(CATALOG), false) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Catalog::empty()),
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        file.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(invalid_catalog());
        }
        let mut catalog: Catalog = serde_json::from_slice(&bytes).map_err(|_| invalid_catalog())?;
        if catalog.version == 1 && bytes.len() as u64 > MAX_LEGACY_FILE_BYTES {
            return Err(invalid_catalog());
        }
        catalog.validate()?;
        catalog.version = VERSION;
        Ok(catalog)
    }

    fn save(&self, catalog: &Catalog) -> io::Result<()> {
        catalog.validate()?;
        let bytes = serde_json::to_vec(catalog).map_err(|_| invalid_catalog())?;
        if bytes.len() as u64 > MAX_FILE_BYTES {
            return Err(invalid_catalog());
        }
        // Staging is reclaimed only under the catalog lock, and only after
        // checking that it is an ordinary private journal file.
        let staging = self.directory.join(STAGING);
        match open_regular(&staging, false) {
            Ok(file) => {
                drop(file);
                std::fs::remove_file(&staging)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let mut file = private_file(&staging)?;
        let written = file.write_all(&bytes).and_then(|()| file.sync_all());
        drop(file);
        if let Err(error) = written.and_then(|()| replace(&staging, &self.directory.join(CATALOG))) {
            let _ = std::fs::remove_file(staging);
            return Err(error);
        }
        #[cfg(unix)]
        {
            File::open(&self.directory)?.sync_all()?;
            File::open(self.directory.parent().ok_or_else(unavailable)?)?.sync_all()?;
        }
        Ok(())
    }

    fn catalog_lock(&self) -> io::Result<File> {
        let path = self.directory.join(CATALOG_LOCK);
        // Catalog readers can overlap a short publication or an inherited file
        // handle being closed in a freshly spawned helper. Keep retries bounded.
        for _ in 0..4 {
            match exclusive(&path) {
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => std::thread::sleep(std::time::Duration::from_millis(2)),
                result => return result,
            }
        }
        exclusive(&path)
    }

    fn execution_lock(&self, scope: &str) -> io::Result<ScopeLease> {
        // A fixed 256-way stripe keeps the lock footprint bounded without
        // unlinking locked files (which would split process ownership).
        exclusive(&self.directory.join(format!("scope-{}.lock", &scope[..2]))).map(|file| ScopeLease { _file: file })
    }
}

fn validate_scope(scope: &str) -> io::Result<()> {
    if digest(scope) { Ok(()) } else { Err(invalid_input()) }
}

fn digest(value: &str) -> bool {
    value.len() == 64 && lower_hex(value)
}

fn lower_hex(value: &str) -> bool {
    value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn digest_bytes(value: &str) -> Option<[u8; 32]> {
    if !digest(value) {
        return None;
    }
    let mut bytes = [0u8; 32];
    let (pairs, _) = value.as_bytes().as_chunks::<2>();
    let nibble = |digit: u8| if digit.is_ascii_digit() { digit - b'0' } else { digit - b'a' + 10 };
    for (byte, pair) in bytes.iter_mut().zip(pairs) {
        *byte = (nibble(pair[0]) << 4) | nibble(pair[1]);
    }
    Some(bytes)
}

/// Commit to the ordered row witnesses without retaining signed keys or data values.
pub(super) fn group_digest(rows: &[Row]) -> Option<String> {
    if !(1..=MAX_ROWS).contains(&rows.len()) {
        return None;
    }
    let mut hash = Sha256::new();
    hash.update(b"codeyard-transfer-job-group-v1");
    for row in rows {
        hash.update(digest_bytes(&row.key)?);
        hash.update(digest_bytes(&row.after)?);
        hash.update([u8::from(row.before.is_some())]);
        if let Some(before) = &row.before {
            hash.update(digest_bytes(before)?);
        }
    }
    Some(hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect())
}

fn exclusive(path: &Path) -> io::Result<File> {
    let file = match private_file(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => open_regular(path, true)?,
        Err(error) => return Err(error),
    };
    match crate::fsutil::try_lock_settled(&file) {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(io::Error::new(io::ErrorKind::WouldBlock, "The transfer journal is in use.")),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

fn private_file(path: &Path) -> io::Result<File> {
    let file = crate::fsutil::create_private(path)?;
    check_file(&file.metadata()?)?;
    protect_path(path, false)?;
    Ok(file)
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
    protect_path(path, false)?;
    Ok(file)
}

fn check_dir(metadata: &Metadata) -> io::Result<()> {
    if !metadata.is_dir() || !private_metadata(metadata) {
        return Err(invalid_catalog());
    }
    Ok(())
}

fn check_file(metadata: &Metadata) -> io::Result<()> {
    if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES || !private_metadata(metadata) {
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

#[cfg(unix)]
fn private_metadata(metadata: &Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid just returns the effective ID of this process.
    metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 == 0
}

#[cfg(windows)]
fn private_metadata(metadata: &Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0
}

#[cfg(windows)]
fn protect_path(path: &Path, directory: bool) -> io::Result<()> {
    crate::fsutil::acl::protect_required(path, directory)
}

#[cfg(not(windows))]
fn protect_path(_: &Path, _: bool) -> io::Result<()> {
    Ok(())
}

#[cfg(not(windows))]
fn replace(staging: &Path, target: &Path) -> io::Result<()> {
    std::fs::rename(staging, target)
}

#[cfg(windows)]
fn replace(staging: &Path, target: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;

    const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
    const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
    #[link(name = "Kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(existing: *const u16, new: *const u16, flags: u32) -> i32;
    }
    let from = staging.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    let to = target.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
    // SAFETY: both path arguments are live NUL-terminated UTF-16 strings.
    let moved = unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH) };
    if moved == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn invalid_input() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "The transfer batch is invalid.")
}

fn invalid_catalog() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "The transfer journal is invalid.")
}

fn unavailable() -> io::Error {
    io::Error::other("The transfer journal is unavailable.")
}

fn changed() -> io::Error {
    io::Error::new(io::ErrorKind::NotFound, "The pending transfer or its job changed.")
}

fn unfinished() -> io::Error {
    io::Error::new(io::ErrorKind::AlreadyExists, "This target has a transfer record that must be reconciled or dismissed.")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn trusted_target() -> String {
        "f".repeat(64)
    }

    fn batch(scope: u8) -> Batch {
        Batch {
            scope: format!("{scope:02x}{}", "0".repeat(62)),
            source_layout: "a".repeat(64),
            target_layout: "b".repeat(64),
            rows: vec![Row { key: "c".repeat(64), before: Some("d".repeat(64)), after: "e".repeat(64) }],
        }
    }

    #[test]
    fn transfer_journal_recovers_dropped_lease_and_blocks_concurrent_resolution() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(DIRECTORY);
        let first = Store::open(&path).unwrap();
        let second = Store::open(&path).unwrap();
        let selected = batch(2);
        assert!(second.pending(&selected.scope).unwrap().is_none());
        let active = first.begin(selected.clone(), trusted_target()).unwrap();
        let pending = second.pending(&selected.scope).unwrap().unwrap();
        assert!(pending.matches_target_identity(&trusted_target()));
        assert!(!pending.matches_target_identity(&"e".repeat(64)));
        assert_eq!(pending.batch, selected);
        assert_eq!(second.begin(selected.clone(), trusted_target()).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        assert_eq!(second.resolve(&pending).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        second.begin(batch(7), trusted_target()).unwrap().finish().unwrap();

        drop(active);
        let reopened = Store::open(&path).unwrap();
        assert_eq!(reopened.pending(&selected.scope).unwrap(), Some(pending.clone()));
        assert_eq!(reopened.begin(selected.clone(), trusted_target()).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        let mut changed = pending.clone();
        changed.batch.rows[0].after = "f".repeat(64);
        assert_eq!(reopened.resolve(&changed).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(reopened.pending(&selected.scope).unwrap(), Some(pending.clone()));
        reopened.resolve(&pending).unwrap();
        assert!(reopened.pending(&selected.scope).unwrap().is_none());
    }

    #[test]
    fn transfer_journal_stale_ticket_never_clears_a_new_identical_batch() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(DIRECTORY);
        let store = Store::open(&path).unwrap();
        let selected = batch(19);
        let lease = store.begin(selected.clone(), trusted_target()).unwrap();
        let prior = store.pending(&selected.scope).unwrap().unwrap();
        lease.finish().unwrap();
        let reopened = Store::open(&path).unwrap();
        let second = reopened.begin(selected.clone(), trusted_target()).unwrap();
        let current = reopened.pending(&selected.scope).unwrap().unwrap();
        drop(second);
        assert_eq!(prior.batch, current.batch);
        assert_ne!(prior, current);
        assert_eq!(store.resolve(&prior).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(store.pending(&selected.scope).unwrap(), Some(current.clone()));
        store.resolve(&current).unwrap();
    }

    #[test]
    fn transfer_journal_never_evicts_unresolved_records_or_accepts_invalid_evidence() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(&root.path().join(DIRECTORY)).unwrap();
        let mut invalid = batch(0);
        invalid.scope = "../outside".into();
        assert_eq!(store.begin(invalid, trusted_target()).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        let mut duplicate = batch(0);
        duplicate.rows.push(duplicate.rows[0].clone());
        assert_eq!(store.begin(duplicate, trusted_target()).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        let mut raw = batch(0);
        raw.rows[0].before = Some("actual data".into());
        assert_eq!(store.begin(raw, trusted_target()).unwrap_err().kind(), io::ErrorKind::InvalidInput);

        for index in 0..MAX_SCOPES {
            drop(store.begin(batch(index.try_into().unwrap()), trusted_target()).unwrap());
        }
        assert!(store.begin(batch(240), trusted_target()).is_err());
        for index in 0..MAX_SCOPES {
            let selected = batch(index.try_into().unwrap());
            assert_eq!(store.pending(&selected.scope).unwrap().unwrap().batch, selected);
        }
    }

    #[test]
    fn transfer_journal_refuses_an_unknown_version_and_an_oversized_record() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(&root.path().join(DIRECTORY)).unwrap();
        let path = store.directory.join(CATALOG);
        let mut file = private_file(&path).unwrap();
        write!(file, r#"{{"version":{},"last_ticket":0,"pending":[]}}"#, VERSION + 1).unwrap();
        drop(file);
        assert_eq!(store.begin(batch(1), trusted_target()).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(store.pending(&batch(1).scope).unwrap_err().kind(), io::ErrorKind::InvalidData);
        let file = OpenOptions::new().write(true).open(path).unwrap();
        file.set_len(MAX_FILE_BYTES + 1).unwrap();
        assert_eq!(store.begin(batch(1), trusted_target()).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[cfg(unix)]
    #[test]
    fn transfer_journal_refuses_linked_files_and_preserves_their_targets() {
        use std::os::unix::fs::{MetadataExt, symlink};

        let root = tempfile::tempdir().unwrap();
        let store = Store::open(&root.path().join(DIRECTORY)).unwrap();
        let batch = batch(1);
        let real = root.path().join("outside");
        private_file(&real).unwrap().write_all(b"outside data").unwrap();
        let path = store.directory.join(CATALOG);
        symlink(&real, &path).unwrap();
        assert_eq!(store.begin(batch.clone(), trusted_target()).unwrap_err().kind(), io::ErrorKind::InvalidData);
        std::fs::remove_file(&path).unwrap();
        std::fs::hard_link(&real, &path).unwrap();
        assert_eq!(store.pending(&batch.scope).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(std::fs::read(&real).unwrap(), b"outside data");
        std::fs::remove_file(&path).unwrap();
        store.begin(batch, trusted_target()).unwrap().finish().unwrap();
        assert_eq!(path.metadata().unwrap().mode() & 0o077, 0);
    }

    fn job_spec(scope: u8) -> (JobSpec, [Batch; 2]) {
        let first = batch(scope);
        let mut second = first.clone();
        second.rows[0].key = "9".repeat(64);
        second.rows[0].before = None;
        let spec = JobSpec {
            scope: first.scope.clone(),
            identity: "1".repeat(64),
            source_layout: first.source_layout.clone(),
            target_layout: first.target_layout.clone(),
            groups: vec![
                Group { digest: group_digest(&first.rows).unwrap(), boundary: first.rows[0].key.clone(), inserted: 0, updated: 1 },
                Group { digest: group_digest(&second.rows).unwrap(), boundary: second.rows[0].key.clone(), inserted: 1, updated: 0 },
            ],
            metadata: None,
        };
        (spec, [first, second])
    }

    fn job_metadata() -> JobMetadata {
        JobMetadata {
            source: JobTable { profile_id: "a".repeat(32), schema: "schema.with.dots".into(), table: "odd \"quoted\" name".into() },
            target: JobTable { profile_id: "b".repeat(32), schema: "mirror".into(), table: "οrders".into() },
        }
    }

    #[test]
    fn transfer_journal_lists_legacy_and_current_jobs_with_coherent_pending_state() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(&root.path().join(DIRECTORY)).unwrap();
        let path = store.directory.join(CATALOG);
        let (legacy_spec, _) = job_spec(1);
        let legacy = Job { spec: legacy_spec, id: 1, completed: 0, last_receipt: None, last_attempt_at: None, last_success_at: None };
        let wire = serde_json::json!({"version":2,"last_ticket":1,"pending":[],"jobs":[legacy]});
        assert!(wire["jobs"][0]["spec"].get("metadata").is_none());
        private_file(&path).unwrap().write_all(wire.to_string().as_bytes()).unwrap();
        let listed = store.jobs().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].job, legacy);
        assert!(listed[0].pending.is_none());

        let (mut spec, [batch, _]) = job_spec(2);
        spec.metadata = Some(job_metadata());
        let job = store.start_job(spec.clone()).unwrap();
        assert!(!store.job_is_running(&spec.scope).unwrap());
        let mut lease = store.claim_job(&job).unwrap();
        assert!(store.job_is_running(&spec.scope).unwrap());
        let pending = lease.stage_group(batch, &spec.groups[0].digest).unwrap();
        let listed = store.jobs().unwrap();
        assert_eq!(listed.len(), 2);
        assert!(listed[0].job.same_checkpoint(&job));
        assert!(listed[0].job.last_attempt_at.is_some() && listed[0].job.last_success_at.is_none());
        assert_eq!(listed[0].job.spec.metadata, Some(job_metadata()));
        assert_eq!(listed[0].pending, Some(pending.clone()));
        assert_eq!(listed[1].job, legacy);
        assert!(listed[1].job.spec.metadata.is_none());
        assert!(listed[1].pending.is_none());

        let progressed = lease.complete_group(&pending, KnownOutcome::Applied).unwrap();
        assert!(job.same_id(&progressed));
        assert_ne!(job, progressed);
        assert!(!job.same_id(&legacy));
        drop(lease);
        assert!(!store.job_is_running(&spec.scope).unwrap());
        assert_eq!(store.jobs().unwrap()[0].job, progressed);
        let mut persisted: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(persisted["version"], VERSION);
        assert_eq!(
            persisted["jobs"][1]["spec"]["metadata"],
            serde_json::json!({
                "source":{"profile_id":"a".repeat(32),"schema":"schema.with.dots","table":"odd \"quoted\" name"},
                "target":{"profile_id":"b".repeat(32),"schema":"mirror","table":"οrders"}
            })
        );
        persisted["version"] = serde_json::json!(3);
        std::fs::write(&path, serde_json::to_vec(&persisted).unwrap()).unwrap();
        assert_eq!(store.jobs().unwrap()[0].job, progressed);
        store.discard_job(&legacy).unwrap();
        assert_eq!(store.jobs().unwrap().len(), 1);
    }

    #[test]
    fn transfer_journal_refuses_invalid_or_unrecognized_reopen_metadata() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(&root.path().join(DIRECTORY)).unwrap();
        let (mut spec, _) = job_spec(1);
        let mut invalid = job_metadata();
        invalid.source.profile_id = "A".repeat(32);
        spec.metadata = Some(invalid);
        assert_eq!(store.start_job(spec.clone()).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        let mut invalid = job_metadata();
        invalid.target.schema = "contains\0nul".into();
        spec.metadata = Some(invalid);
        assert_eq!(store.start_job(spec.clone()).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        let mut invalid = job_metadata();
        invalid.source.table = "x".repeat(513);
        spec.metadata = Some(invalid);
        assert_eq!(store.start_job(spec.clone()).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        spec.metadata = Some(job_metadata());
        store.start_job(spec).unwrap();
        let path = store.directory.join(CATALOG);
        let mut wire: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        wire["jobs"][0]["spec"]["metadata"]["target"]["host"] = serde_json::json!("localhost");
        std::fs::write(path, serde_json::to_vec(&wire).unwrap()).unwrap();
        assert_eq!(store.jobs().unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn transfer_journal_attaches_metadata_with_exact_job_cas_and_keeps_pending() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(&root.path().join(DIRECTORY)).unwrap();
        let (spec, [first, _]) = job_spec(2);
        let job = store.start_job(spec.clone()).unwrap();
        let mut lease = store.claim_job(&job).unwrap();
        let pending = lease.stage_group(first, &spec.groups[0].digest).unwrap();
        assert_eq!(store.attach_job_metadata(&job, job_metadata()).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        drop(lease);

        let updated = store.attach_job_metadata(&job, job_metadata()).unwrap();
        assert!(updated.same_id(&job));
        assert_eq!(updated.completed, job.completed);
        assert_eq!(updated.spec.metadata, Some(job_metadata()));
        assert_eq!(store.pending(&spec.scope).unwrap(), Some(pending.clone()));
        assert_eq!(store.attach_job_metadata(&job, job_metadata()).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(store.attach_job_metadata(&updated, job_metadata()).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(store.resolve_job(&pending).unwrap().spec.metadata, Some(job_metadata()));
    }

    #[test]
    fn transfer_journal_promotes_legacy_pending_without_losing_its_ticket() {
        for version in 1..=3 {
            let root = tempfile::tempdir().unwrap();
            let store = Store::open(&root.path().join(DIRECTORY)).unwrap();
            let legacy = batch(4);
            let path = store.directory.join(CATALOG);
            let wire = serde_json::json!({"version":version,"last_ticket":2,"pending":[{"batch":legacy,"ticket":2}]});
            private_file(&path).unwrap().write_all(wire.to_string().as_bytes()).unwrap();
            let previous = store.pending(&legacy.scope).unwrap().unwrap();
            assert_eq!(previous.ticket, 2);
            assert!(!previous.is_job());
            assert!(!previous.matches_target_identity(&trusted_target()));
            assert_eq!(store.begin(legacy.clone(), trusted_target()).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
            let (spec, _) = job_spec(7);
            let started = store.start_job(spec).unwrap();
            assert_eq!(started.id, 3);
            assert_eq!(store.pending(&legacy.scope).unwrap(), Some(previous.clone()));
            assert_eq!(serde_json::from_slice::<serde_json::Value>(&std::fs::read(&path).unwrap()).unwrap()["version"], VERSION);
            store.resolve(&previous).unwrap();
        }
    }

    #[test]
    fn transfer_journal_checkpoints_applied_groups_atomically_across_a_crash() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(DIRECTORY);
        let store = Store::open(&path).unwrap();
        let (spec, [first, second]) = job_spec(5);
        let started = store.start_job(spec.clone()).unwrap();
        let mut lease = store.claim_job(&started).unwrap();
        assert_eq!(lease.stage_group(first.clone(), &spec.groups[1].digest).unwrap_err().kind(), io::ErrorKind::NotFound);
        let mut malformed = first.clone();
        malformed.rows[0].before = None;
        assert_eq!(lease.stage_group(malformed, &spec.groups[0].digest).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        let pending = lease.stage_group(first, &spec.groups[0].digest).unwrap();
        assert!(pending.is_job());
        let advanced = lease.complete_group(&pending, KnownOutcome::Applied).unwrap();
        assert_eq!(advanced.completed, 1);
        assert_eq!(advanced.last_receipt, Some(pending.ticket));
        assert!(advanced.last_attempt_at.is_some() && advanced.last_success_at.is_some());
        assert_eq!(store.pending(&spec.scope).unwrap(), None);
        assert_eq!(lease.complete_group(&pending, KnownOutcome::Applied).unwrap_err().kind(), io::ErrorKind::NotFound);

        let pending_second = lease.stage_group(second, &spec.groups[1].digest).unwrap();
        drop(lease);
        let reopened = Store::open(&path).unwrap();
        let checkpoint = reopened.job(&spec.scope).unwrap().unwrap();
        assert!(checkpoint.same_id(&advanced));
        assert_eq!(checkpoint.completed, advanced.completed);
        assert_eq!(checkpoint.last_receipt, advanced.last_receipt);
        assert_eq!(checkpoint.last_success_at, advanced.last_success_at);
        assert!(checkpoint.last_attempt_at.is_some());
        assert_eq!(reopened.pending(&spec.scope).unwrap(), Some(pending_second.clone()));
        assert_eq!(reopened.claim_job(&advanced).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(reopened.resolve(&pending_second).unwrap_err().kind(), io::ErrorKind::InvalidInput);

        let done = reopened.resolve_job(&pending_second).unwrap();
        assert_eq!(done.completed, 2);
        assert_eq!(done.last_receipt, Some(pending_second.ticket));
        assert_eq!(reopened.pending(&spec.scope).unwrap(), None);
        assert_eq!(reopened.job(&spec.scope).unwrap(), Some(done.clone()));
        assert_eq!(reopened.claim_job(&advanced).unwrap_err().kind(), io::ErrorKind::NotFound);
        assert_eq!(reopened.resolve_job(&pending_second).unwrap_err().kind(), io::ErrorKind::NotFound);
        reopened.guard_manual(&spec.scope).unwrap();
        let manual = reopened.begin(batch(5), trusted_target()).unwrap();
        assert_eq!(reopened.discard_job(&done).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        let manual_pending = reopened.pending(&spec.scope).unwrap().unwrap();
        assert!(!manual_pending.is_job());
        drop(manual);
        reopened.discard_job(&done).unwrap();
        assert_eq!(reopened.pending(&spec.scope).unwrap(), Some(manual_pending));
    }

    #[test]
    fn transfer_journal_refuses_changed_witnesses_before_write_and_after_reopen() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(DIRECTORY);
        let store = Store::open(&path).unwrap();
        let (mut spec, [mut batch, second]) = job_spec(8);
        batch.rows.push(second.rows[0].clone());
        let expected = "92d1764fd02f3550d59648d9b64795778b940adc2077f190482954a1bf2006c1";
        assert_eq!(group_digest(&batch.rows).as_deref(), Some(expected));
        let mut reversed = batch.rows.clone();
        reversed.reverse();
        assert_ne!(group_digest(&reversed).as_deref(), Some(expected));
        spec.groups = vec![Group { digest: expected.into(), boundary: batch.rows[1].key.clone(), inserted: 1, updated: 1 }];
        let job = store.start_job(spec).unwrap();
        let mut lease = store.claim_job(&job).unwrap();
        let mut changed_witness = batch.clone();
        changed_witness.rows[0].after = "7".repeat(64);
        assert_eq!(lease.stage_group(changed_witness, expected).unwrap_err().kind(), io::ErrorKind::InvalidInput);
        lease.stage_group(batch, expected).unwrap();
        drop(lease);

        let catalog_path = store.directory.join(CATALOG);
        let mut raw: serde_json::Value = serde_json::from_slice(&std::fs::read(&catalog_path).unwrap()).unwrap();
        raw["pending"][0]["batch"]["rows"][0]["before"] = serde_json::json!("0".repeat(64));
        std::fs::write(catalog_path, serde_json::to_vec(&raw).unwrap()).unwrap();
        let reopened = Store::open(&path).unwrap();
        assert_eq!(reopened.pending(&job.spec.scope).unwrap_err().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn transfer_journal_coordinates_manual_and_job_and_keeps_not_applied_progress() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(&root.path().join(DIRECTORY)).unwrap();
        let (spec, [first, _]) = job_spec(6);
        let manual = store.guard_manual(&spec.scope).unwrap();
        assert_eq!(store.start_job(spec.clone()).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        drop(manual);
        let job = store.start_job(spec.clone()).unwrap();
        assert_eq!(store.guard_manual(&spec.scope).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(store.begin(first.clone(), trusted_target()).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        let mut lease = store.claim_job(&job).unwrap();
        assert_eq!(store.guard_manual(&spec.scope).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        assert_eq!(store.claim_job(&job).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        store.guard_manual(&batch(12).scope).unwrap();
        let first_ticket = lease.stage_group(first.clone(), &spec.groups[0].digest).unwrap();
        let paused = lease.complete_group(&first_ticket, KnownOutcome::NotApplied).unwrap();
        assert!(paused.same_checkpoint(&job) && paused.last_attempt_at.is_some() && paused.last_success_at.is_none());
        let second_ticket = lease.stage_group(first.clone(), &spec.groups[0].digest).unwrap();
        drop(lease);
        assert_eq!(store.resolve_job_not_applied(&first_ticket).unwrap_err().kind(), io::ErrorKind::NotFound);
        let reconciled = store.resolve_job_not_applied(&second_ticket).unwrap();
        assert!(reconciled.same_checkpoint(&job) && reconciled.last_attempt_at.is_some() && reconciled.last_success_at.is_none());
        assert_eq!(store.pending(&spec.scope).unwrap(), None);
        let mut lease = store.claim_job(&job).unwrap();
        let third_ticket = lease.stage_group(first, &spec.groups[0].digest).unwrap();
        drop(lease);
        assert_eq!(store.discard_job(&job).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(store.abandon_job(&job, &second_ticket).unwrap_err().kind(), io::ErrorKind::NotFound);
        store.abandon_job(&job, &third_ticket).unwrap();
        assert_eq!(store.pending(&spec.scope).unwrap(), None);
        assert_eq!(store.job(&spec.scope).unwrap(), None);
        store.guard_manual(&spec.scope).unwrap();
    }
}
