//! Shared run recording for the native recovery entry points.

use std::io;

use super::recovery_jobs_store::{Engine, Operation, Outcome, RunSource, Store, now};
use crate::i18n::t;

#[path = "workbench_database_recovery_sqlite_identity.rs"]
mod sqlite_identity;
pub(super) use sqlite_identity::sqlite_source_identity;

pub(super) fn manual<T>(source: RunSource, operation: Operation, execute: impl FnOnce() -> T, outcome: impl FnOnce(&T) -> Outcome) -> io::Result<T> {
    let lease = Store::open_default()?.start_manual(source, operation, now()?)?;
    let result = execute();
    if now().and_then(|finished| lease.finish(outcome(&result), finished)).is_err() {
        eprintln!("Could not record the database recovery run outcome.");
    }
    Ok(result)
}

pub(super) fn error_label(error: &io::Error) -> &'static str {
    if error.kind() == io::ErrorKind::WouldBlock {
        t("Another recovery operation is running. Try again when it finishes.")
    } else {
        t("Could not access local recovery jobs or history.")
    }
}

pub(super) fn artifact_name(job: &str, run: &str, source: RunSource) -> Option<String> {
    if ![job, run].into_iter().all(|id| id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))) {
        return None;
    }
    let suffix = match source {
        RunSource::SQLite => "sqlite",
        RunSource::Server(Engine::Postgres) => "dump",
        RunSource::Server(Engine::Mysql) => "cydb",
    };
    Some(format!("dataflect-backup-{job}-{run}.{suffix}"))
}
