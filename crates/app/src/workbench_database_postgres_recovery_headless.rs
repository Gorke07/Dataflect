//! One pass of scheduled recovery for the current OS user, without a GUI.

use std::time::{Duration, Instant};
use std::{io, path::Path};

use database::QueryCancellation;

use super::super::recovery_jobs_store as jobs;
use super::recovery_runner::{BackupIssue, ClaimedSource, PreparedSource, ScheduledBackup, claim_due, finish_claim};

const MAX_JOBS_PER_INVOCATION: usize = 8;
const CLAIM_WINDOW: Duration = Duration::from_secs(90);

pub(crate) fn run_due() -> io::Result<()> {
    let config = crate::settings::config_dir().ok_or_else(settings_unavailable)?;
    if !enabled(&config)? {
        return Ok(());
    }
    let store = jobs::Store::open_default()?;
    let cancellation = QueryCancellation::default();
    let started = Instant::now();
    let mut failed = false;
    let mut issue = None;
    for index in 0..MAX_JOBS_PER_INVOCATION {
        if (index != 0 && started.elapsed() >= CLAIM_WINDOW) || !enabled(&config)? {
            break;
        }
        let now = jobs::now()?;
        let Some((claim, admitted)) = claim_due(&store, now)? else { break };
        let source = prepare_source(admitted);
        match finish_claim(claim, source, now, &cancellation)? {
            ScheduledBackup::Recorded(outcome) => failed |= outcome != jobs::Outcome::Succeeded,
            ScheduledBackup::Issue(error) => {
                issue.get_or_insert(error);
            }
        }
    }
    if let Some(error) = issue {
        return Err(io::Error::other(error));
    }
    if failed { Err(io::Error::other("A scheduled database backup failed. See Recovery jobs for the run.")) } else { Ok(()) }
}

pub(crate) fn driver_diagnostic(error: &io::Error) -> Option<&dyn std::fmt::Display> {
    Some(error.get_ref()?.downcast_ref::<BackupIssue>()?)
}

fn enabled(_config: &Path) -> io::Result<bool> {
    Ok(true)
}

fn settings_unavailable() -> io::Error {
    io::Error::other("The active user settings could not be read for scheduled database backups.")
}

fn prepare_source(source: ClaimedSource) -> Result<PreparedSource, jobs::BackupFailure> {
    match source {
        ClaimedSource::Ready(source) => source,
        ClaimedSource::Server(source) => {
            let credential = futures::executor::block_on(gpui::read_credentials_noninteractive(&source.credential_key()))
                .ok()
                .flatten()
                .ok_or(jobs::BackupFailure::CredentialUnavailable)?;
            source.authorize(credential).ok_or(jobs::BackupFailure::CredentialUnavailable)
        }
    }
}
