//! Process-wide scheduled recovery jobs, independent of open database pages.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use database::{QueryCancellation, SqliteRecoveryError};
use futures::{StreamExt, channel::mpsc, future};
use gpui::{App, AsyncApp, Global, Subscription};

use super::super::{export_file, recovery_jobs, recovery_jobs_store as jobs};
use super::{Engine, Profile, driver, profiles};
use crate::i18n::t;
use crate::settings::Settings;
use crate::workbench::{Notice, NoticeSource, Workbench};
use jobs::BackupFailure;

const POLL_INTERVAL: Duration = Duration::from_secs(30);

struct RecoveryRunner {
    _settings: Subscription,
    _quit: Subscription,
    wake: RefCell<mpsc::Sender<()>>,
}

impl Global for RecoveryRunner {}

#[cfg(test)]
pub(super) struct TestCredential {
    pub(super) key: String,
    pub(super) account: String,
    pub(super) password: Vec<u8>,
}

#[cfg(test)]
impl Global for TestCredential {}

struct Control {
    enabled: AtomicBool,
    shutdown: QueryCancellation,
}

impl Control {
    fn may_claim(&self) -> bool {
        self.enabled.load(Ordering::Relaxed) && !self.shutdown.is_cancelled()
    }
}

pub(crate) fn start(cx: &mut App) {
    if cx.has_global::<RecoveryRunner>() {
        return;
    }
    let control = Arc::new(Control { enabled: AtomicBool::new(enabled(cx)), shutdown: QueryCancellation::default() });
    let settings = cx.observe_global::<Settings>({
        let control = control.clone();
        move |cx| {
            let enabled = enabled(cx);
            if control.enabled.swap(enabled, Ordering::Relaxed) != enabled {
                wake(cx);
            }
        }
    });
    let quit = cx.on_app_quit({
        let control = control.clone();
        move |cx| {
            control.shutdown.cancel();
            wake(cx);
            std::future::ready(())
        }
    });
    let (sender, mut receiver) = mpsc::channel(1);
    cx.set_global(RecoveryRunner { _settings: settings, _quit: quit, wake: RefCell::new(sender) });
    cx.spawn(async move |cx| {
        while !control.shutdown.is_cancelled() {
            if cx.update(|cx| cx.has_global::<RecoveryRunner>()).ok() != Some(true) {
                break;
            }
            run_due_job(cx, &control).await;
            let timer = cx.background_executor().timer(POLL_INTERVAL);
            if matches!(future::select(receiver.next(), timer).await, future::Either::Left((None, _))) {
                break;
            }
        }
    })
    .detach();
}

pub(super) fn wake(cx: &App) {
    if let Some(runner) = cx.try_global::<RecoveryRunner>() {
        let _ = runner.wake.borrow_mut().try_send(());
    }
}

fn enabled(cx: &App) -> bool {
    cx.try_global::<Settings>().is_some_and(|settings| settings.database_enabled)
}

/// Capture the approved endpoint binding for the current saved trust.
pub(super) fn job_source(profile: &Profile) -> Option<jobs::Source> {
    let engine = profile.endpoint.engine.recovery_engine()?;
    if profile.endpoint.ssh_bastion().is_some()
        || profile.endpoint.client_identity_required()
        || (profile.endpoint.engine == Engine::Mysql && profile.ca.is_none())
    {
        return None;
    }
    let fingerprint = profile.recovery_source_fingerprint()?;
    Some(jobs::Source::Server { profile_id: profile.id().to_owned(), engine, fingerprint })
}

pub(super) fn requires_explicit_ca(engine: Engine) -> bool {
    cfg!(windows) || engine == Engine::Mysql
}

pub(super) fn claim_due(store: &jobs::Store, now: u64) -> std::io::Result<Option<(jobs::Claim, ClaimedSource)>> {
    store.claim_due_with(now, |source| Ok(admit_source(source)))
}

async fn run_due_job(cx: &AsyncApp, control: &Arc<Control>) {
    if !control.may_claim() {
        return;
    }
    let executor = cx.background_executor().clone();
    let Some((claim, admitted, claimed_at)) = executor
        .spawn({
            let control = control.clone();
            async move {
                let store = jobs::Store::open_default().ok()?;
                let now = jobs::now().ok()?;
                if !control.may_claim() {
                    return None;
                }
                let (claim, admitted) = claim_due(&store, now).ok()??;
                Some((claim, admitted, now))
            }
        })
        .await
    else {
        return;
    };
    let source = prepare_source(cx, admitted, &control.shutdown).await;
    let shutdown = control.shutdown.clone();
    let terminal = executor.spawn(async move { finish_claim(claim, source, claimed_at, &shutdown).ok() }).await;
    if let Some(outcome) = terminal {
        cx.update(|cx| announce_completion(cx, outcome)).ok();
    }
}

fn announce_completion(cx: &mut App, outcome: ScheduledBackup) {
    let notice = match outcome {
        ScheduledBackup::Recorded(jobs::Outcome::Succeeded) => Notice::Info(t("Scheduled database backup completed.").into()),
        ScheduledBackup::Recorded(jobs::Outcome::Failed) => Notice::Error(t("Scheduled database backup failed. Open Recovery jobs to see the run.").into()),
        ScheduledBackup::Issue(BackupIssue::Driver(error)) => Notice::Error(super::Notice::Failed(error).label().to_owned().into()),
        ScheduledBackup::Issue(issue) => Notice::Error(issue.to_string().into()),
        _ => return,
    };
    let window =
        cx.active_window().and_then(|window| window.downcast::<Workbench>()).or_else(|| cx.windows().iter().find_map(|window| window.downcast::<Workbench>()));
    if let Some(window) = window {
        window
            .update(cx, |workbench, _, cx| {
                workbench.notify(NoticeSource::App, notice);
                cx.notify();
            })
            .ok();
    }
}

pub(super) enum PreparedSource {
    Sqlite { path: PathBuf, fingerprint: Option<String> },
    Server { store: profiles::Store, profile: Box<Profile>, password: String, transaction: profiles::CatalogTransaction },
}

impl PreparedSource {
    pub(super) fn sqlite(source: &jobs::Source) -> Option<Self> {
        match source {
            jobs::Source::SQLite(path) => Some(Self::Sqlite { path: path.clone(), fingerprint: None }),
            jobs::Source::SQLiteBound { path, identity } => Some(Self::Sqlite { path: path.clone(), fingerprint: Some(identity.clone()) }),
            jobs::Source::Server { .. } => None,
        }
    }
}

pub(super) enum ClaimedSource {
    Ready(Result<PreparedSource, BackupFailure>),
    Server(SavedSource),
}

pub(super) struct SavedSource {
    store: profiles::Store,
    profile: Box<Profile>,
    transaction: profiles::CatalogTransaction,
}

impl SavedSource {
    pub(super) fn credential_key(&self) -> String {
        self.store.credential_key(&self.profile)
    }

    pub(super) fn authorize(self, credential: (String, Vec<u8>)) -> Option<PreparedSource> {
        let (account, password) = credential;
        if account != self.profile.endpoint.user {
            return None;
        }
        let password = String::from_utf8(password).ok()?;
        Some(PreparedSource::Server { store: self.store, profile: self.profile, password, transaction: self.transaction })
    }
}

#[cfg(test)]
pub(super) fn resolve_saved_source(source: &jobs::Source) -> Option<SavedSource> {
    match admit_source(source) {
        Some(ClaimedSource::Server(source)) => Some(source),
        _ => None,
    }
}

fn admit_source(source: &jobs::Source) -> Option<ClaimedSource> {
    let jobs::Source::Server { profile_id, .. } = source else {
        return Some(ClaimedSource::Ready(PreparedSource::sqlite(source).ok_or(BackupFailure::SourceUnavailable)));
    };
    let unavailable = Some(ClaimedSource::Ready(Err(BackupFailure::ProfileUnavailable)));
    let Ok(store) = profiles::Store::open_default() else { return unavailable };
    // The job is still unclaimed here. Never wait on the profile lock while
    // the job catalog is locked, or consume a due occurrence during a rotation.
    let Ok(transaction) = store.try_transaction() else { return unavailable };
    let transaction = transaction?;
    let Ok(profiles) = store.load() else { return unavailable };
    let Some(profile) = profiles.into_iter().find(|profile| profile.id() == profile_id && job_source(profile).as_ref() == Some(source)) else {
        return unavailable;
    };
    Some(ClaimedSource::Server(SavedSource { store, profile: Box::new(profile), transaction }))
}

async fn prepare_source(cx: &AsyncApp, source: ClaimedSource, shutdown: &QueryCancellation) -> Result<PreparedSource, BackupFailure> {
    if shutdown.is_cancelled() {
        return Err(BackupFailure::CredentialUnavailable);
    }
    match source {
        ClaimedSource::Ready(source) => source,
        ClaimedSource::Server(source) => {
            let key = source.credential_key();
            let credential = cx
                .update(|cx| {
                    #[cfg(test)]
                    let read = super::password::read_saved_password(cx, &key);
                    #[cfg(not(test))]
                    let read = cx.read_credentials(&key);
                    read
                })
                .map_err(|_| BackupFailure::CredentialUnavailable)?
                .await
                .ok()
                .flatten()
                .ok_or(BackupFailure::CredentialUnavailable)?;
            source.authorize(credential).ok_or(BackupFailure::CredentialUnavailable)
        }
    }
}

pub(super) enum ScheduledBackup {
    Recorded(jobs::Outcome),
    Issue(BackupIssue),
}

#[derive(Debug)]
pub(super) enum BackupIssue {
    Classified(BackupFailure),
    Driver(driver::ProbeError),
    ToolsUnavailable(Engine),
    SqliteSourceChanged,
}

impl std::fmt::Display for BackupIssue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Classified(reason) => formatter.write_str(reason.reason()),
            Self::Driver(error) => write!(formatter, "{error}"),
            Self::ToolsUnavailable(engine) => formatter.write_str(super::backup::recovery_tools_guidance(*engine)),
            Self::SqliteSourceChanged => formatter.write_str(sqlite_source_changed_message()),
        }
    }
}

impl std::error::Error for BackupIssue {}

fn sqlite_source_changed_message() -> &'static str {
    BackupFailure::SourceChanged.reason()
}

pub(super) fn finish_claim(
    claim: jobs::Claim,
    source: Result<PreparedSource, BackupFailure>,
    claimed_at: u64,
    cancellation: &QueryCancellation,
) -> std::io::Result<ScheduledBackup> {
    let outcome = match source {
        _ if cancellation.is_cancelled() => Ok(jobs::Outcome::Cancelled),
        Ok(source) => run_backup(&claim, source, cancellation),
        Err(issue) => Err(BackupIssue::Classified(issue)),
    };
    record_backup(claim.lease, outcome, claimed_at)
}

fn record_backup(lease: jobs::RunLease, outcome: Result<jobs::Outcome, BackupIssue>, claimed_at: u64) -> std::io::Result<ScheduledBackup> {
    // A clock correction cannot make an occurrence finish before its durable start.
    let finished_at = jobs::now().unwrap_or(claimed_at).max(claimed_at);
    let failure = outcome.as_ref().err().map(|issue| match issue {
        BackupIssue::Classified(reason) => *reason,
        BackupIssue::Driver(error) => classify_driver(error),
        BackupIssue::ToolsUnavailable(_) => BackupFailure::ToolsUnavailable,
        BackupIssue::SqliteSourceChanged => BackupFailure::SourceChanged,
    });
    lease.finish_with_failure(outcome.as_ref().copied().unwrap_or(jobs::Outcome::Failed), failure, finished_at)?;
    Ok(match outcome {
        Ok(outcome) => ScheduledBackup::Recorded(outcome),
        Err(error) => ScheduledBackup::Issue(error),
    })
}

fn run_backup(claim: &jobs::Claim, source: PreparedSource, cancellation: &QueryCancellation) -> Result<jobs::Outcome, BackupIssue> {
    if cancellation.is_cancelled() {
        return Ok(jobs::Outcome::Cancelled);
    }
    let subject = match &source {
        PreparedSource::Sqlite { .. } => jobs::RunSource::SQLite,
        PreparedSource::Server { profile, .. } => {
            let Some(engine) = profile.endpoint.engine.recovery_engine() else { return Err(BackupIssue::Classified(BackupFailure::Unsupported)) };
            jobs::RunSource::Server(engine)
        }
    };
    let Some(destination) = backup_destination(claim, subject) else { return Err(BackupIssue::Classified(BackupFailure::DestinationUnavailable)) };
    Ok(match source {
        PreparedSource::Sqlite { path, fingerprint } => {
            if !same_local_path(&path, std::fs::Metadata::is_file) {
                return if fingerprint.is_some() {
                    Err(BackupIssue::SqliteSourceChanged)
                } else {
                    Err(BackupIssue::Classified(BackupFailure::SourceUnavailable))
                };
            }
            let copied = if let Some(expected) = fingerprint {
                let (actual, identity) = recovery_jobs::sqlite_source_identity(&path).map_err(|_| BackupIssue::SqliteSourceChanged)?;
                if actual != expected {
                    return Err(BackupIssue::SqliteSourceChanged);
                }
                database::sqlite_recovery_copy_from_identity(&path, &destination, cancellation, &identity)
            } else {
                database::sqlite_recovery_copy(&path, &destination, cancellation)
            };
            match copied {
                Ok(()) => jobs::Outcome::Succeeded,
                Err(error) => {
                    let failure = match error {
                        SqliteRecoveryError::Cancelled => return Ok(jobs::Outcome::Cancelled),
                        SqliteRecoveryError::SourceChanged => return Err(BackupIssue::SqliteSourceChanged),
                        SqliteRecoveryError::TimedOut => BackupFailure::TimedOut,
                        SqliteRecoveryError::DestinationExists => BackupFailure::DestinationExists,
                        SqliteRecoveryError::SourceInvalid => BackupFailure::SourceInvalid,
                        SqliteRecoveryError::VerificationFailed => BackupFailure::VerificationFailed,
                        SqliteRecoveryError::Io(_) => BackupFailure::FileIo,
                        SqliteRecoveryError::Sqlite(_) => BackupFailure::CopyFailed,
                    };
                    return Err(BackupIssue::Classified(failure));
                }
            }
        }
        PreparedSource::Server { store, profile, password, transaction } => {
            // Revalidate the exact record after the keychain read. In
            // particular, do not carry a password across changed TLS scope.
            if !store.load().is_ok_and(|profiles| profiles.contains(profile.as_ref())) {
                return Err(BackupIssue::Classified(BackupFailure::ProfileUnavailable));
            }
            // Windows profiles saved before client support remain inspectable
            // and record the specific prerequisite instead of losing their scope.
            if profile.endpoint.engine == Engine::Postgres && requires_explicit_ca(Engine::Postgres) && profile.ca.is_none() {
                return Err(BackupIssue::Driver(driver::ProbeError::PostgresBackupCertificateRequired));
            }
            let profile = *profile;
            server_backup_outcome(
                profile.endpoint.engine,
                export_file::publish_export(&destination, cancellation, |writer| {
                    driver::backup_server(profile.endpoint, password, profile.ca.as_deref(), writer, cancellation, Some(transaction))
                }),
            )?
        }
    })
}

fn server_backup_outcome(engine: Engine, result: Result<usize, export_file::PublishError<driver::ProbeError>>) -> Result<jobs::Outcome, BackupIssue> {
    use driver::ProbeError;
    use export_file::PublishError;

    match result {
        Ok(_) => Ok(jobs::Outcome::Succeeded),
        Err(PublishError::Cancelled | PublishError::Producer(ProbeError::Cancelled)) => Ok(jobs::Outcome::Cancelled),
        Err(PublishError::Producer(ProbeError::BackupToolsUnavailable)) => Err(BackupIssue::ToolsUnavailable(engine)),
        Err(PublishError::Producer(error)) => Err(BackupIssue::Driver(error)),
        Err(PublishError::DestinationExists) => Err(BackupIssue::Classified(BackupFailure::DestinationExists)),
        Err(PublishError::Io(_)) => Err(BackupIssue::Classified(BackupFailure::WriteFailed)),
    }
}

fn classify_driver(error: &driver::ProbeError) -> BackupFailure {
    use driver::{ProbeError as E, ReadIssue as R};
    match error {
        E::Unavailable | E::IncompatibleDriver => BackupFailure::DriverUnavailable,
        E::PostgresBackupCertificateRequired => BackupFailure::CertificateRequired,
        E::BackupToolsUnavailable => BackupFailure::ToolsUnavailable,
        E::TimedOut | E::ReadIssue(R::Timeout) => BackupFailure::TimedOut,
        E::BackupTooLarge => BackupFailure::SizeLimit,
        E::BackupVerificationFailed => BackupFailure::VerificationFailed,
        E::BackupSetupFailed => BackupFailure::ConnectionSetup,
        E::BackupUnsupported => BackupFailure::Unsupported,
        E::OutputFailed => BackupFailure::WriteFailed,
        E::ReadIssue(R::AuthenticationFailed) => BackupFailure::AuthenticationFailed,
        E::ReadIssue(R::ConnectionFailed) => BackupFailure::ConnectionFailed,
        E::ReadIssue(R::TlsFailed) => BackupFailure::TlsFailed,
        E::ReadIssue(R::PermissionDenied) => BackupFailure::PermissionDenied,
        E::PolicyDenied => BackupFailure::PolicyDenied,
        E::Rejected => BackupFailure::RequestRejected,
        _ => BackupFailure::CopyFailed,
    }
}

fn backup_destination(claim: &jobs::Claim, source: jobs::RunSource) -> Option<PathBuf> {
    let directory = &claim.job.spec.folder;
    let name = recovery_jobs::artifact_name(&claim.job.id, claim.lease.id(), source)?;
    same_local_path(directory, std::fs::Metadata::is_dir).then(|| directory.join(name))
}

fn same_local_path(path: &Path, is_expected_type: fn(&std::fs::Metadata) -> bool) -> bool {
    path.is_absolute() && path.symlink_metadata().is_ok_and(|metadata| is_expected_type(&metadata)) && path.canonicalize().is_ok_and(|actual| actual == path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_client_tools_keep_a_failed_run_and_actionable_diagnostic() {
        for engine in [Engine::Postgres, Engine::Mysql] {
            let fixture = tempfile::tempdir().unwrap();
            let folder = fixture.path().canonicalize().unwrap();
            let store = jobs::Store::open_fixture(&folder.join("recovery")).unwrap();
            let now = jobs::now().unwrap();
            let recovery_engine = engine.recovery_engine().unwrap();
            let spec = jobs::JobSpec {
                source: jobs::Source::Server { profile_id: "01".repeat(16), engine: recovery_engine, fingerprint: "02".repeat(32) },
                folder: folder.clone(),
                cadence: jobs::Cadence::Daily,
                enabled: true,
            };
            let job = store.create(spec, now - 86_400).unwrap();
            let claim = store.claim_due(now).unwrap().unwrap();
            let destination = backup_destination(&claim, jobs::RunSource::Server(recovery_engine)).unwrap();
            let failure = export_file::publish_export(&destination, &QueryCancellation::default(), |writer| {
                writer.write_all(b"unverified archive").unwrap();
                Err(driver::ProbeError::BackupToolsUnavailable)
            });
            let reported = record_backup(claim.lease, server_backup_outcome(engine, failure), now).unwrap();
            let ScheduledBackup::Issue(issue @ BackupIssue::ToolsUnavailable(reported_engine)) = reported else {
                panic!("expected the missing-tools diagnostic for {engine:?}");
            };
            assert_eq!(reported_engine, engine);
            assert_eq!(issue.to_string(), super::super::backup::recovery_tools_guidance(engine));
            let history = store.snapshot(now).unwrap().runs;
            assert!(
                matches!(history.as_slice(), [run] if run.job_id.as_ref() == Some(&job.id) && run.outcome == jobs::Outcome::Failed && run.failure == Some(BackupFailure::ToolsUnavailable))
            );
            assert!(!destination.exists());
        }
    }
}
