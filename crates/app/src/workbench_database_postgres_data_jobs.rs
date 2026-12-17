//! Freeze a reviewed sequence of signed-key groups and commit each checkpoint.

use super::*;
use crate::workbench::database_glue::transfer_journal::{Group, Job, JobLease, JobMetadata, JobSpec, JobTable, KnownOutcome, Pending, Store};
use driver::{DataTransferPlan, IndexedTransferRow, data::Digest};
use sha2::{Digest as _, Sha256};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

pub(super) struct Prepared {
    pub(super) spec: JobSpec,
    pub(super) plans: Vec<DataTransferPlan>,
}

pub(super) struct Saved {
    pub(super) job: Job,
    pub(super) pending: Option<Pending>,
    pub(super) ready: Option<Prepared>,
    pub(super) same_pair: bool,
}

#[derive(Default)]
pub(super) struct Progress {
    pub(super) completed: AtomicUsize,
    pub(super) pause: AtomicBool,
}

pub(super) enum Stop {
    Complete,
    Paused,
    Unconfirmed,
    Failed(String),
    Checkpoint,
}

pub(in crate::workbench::database_glue::postgres) struct Location<'a> {
    pub(in crate::workbench::database_glue::postgres) source_profile: &'a Profile,
    pub(in crate::workbench::database_glue::postgres) target_profile: &'a Profile,
    pub(in crate::workbench::database_glue::postgres) source_table: RemoteRelation,
    pub(in crate::workbench::database_glue::postgres) target_table: RemoteRelation,
}

pub(in crate::workbench::database_glue::postgres) fn locate<'a>(job: &Job, profiles: &'a [Profile]) -> Option<Location<'a>> {
    let metadata = job.spec.metadata.as_ref()?;
    let profile = |table: &JobTable| profiles.iter().find(|profile| profile.id() == table.profile_id);
    let source_profile = profile(&metadata.source)?;
    let target_profile = profile(&metadata.target)?;
    let relation = |table: &JobTable| RemoteRelation { schema: table.schema.clone(), name: table.table.clone(), kind: "table".into() };
    let source_table = relation(&metadata.source);
    let target_table = relation(&metadata.target);
    if source_profile.endpoint.engine != target_profile.endpoint.engine
        || identity_for_profiles(source_profile, target_profile, &source_table, &target_table)?.as_str() != job.spec.identity
        || reconciliation::scope(&target_profile.endpoint, &target_table) != job.spec.scope
    {
        return None;
    }
    Some(Location { source_profile, target_profile, source_table, target_table })
}

pub(super) fn identity(pair: &Pair, source: &RemoteRelation, target: &RemoteRelation) -> Option<String> {
    identity_for_profiles(pair.source_profile.as_ref()?, &pair.target.profile, source, target)
}

fn identity_for_profiles(source_profile: &Profile, target_profile: &Profile, source: &RemoteRelation, target: &RemoteRelation) -> Option<String> {
    let encoded = serde_json::to_vec(&(source_profile, target_profile, source, target)).ok()?;
    let mut hash = Sha256::new();
    hash.update(b"codeyard-transfer-job-scope-v1");
    hash.update(encoded);
    Some(Digest::from_bytes(hash.finalize().into()).hex())
}

pub(super) fn metadata(pair: &Pair, source: &RemoteRelation, target: &RemoteRelation) -> Option<JobMetadata> {
    let table = |profile: &Profile, relation: &RemoteRelation| JobTable {
        profile_id: profile.id().to_owned(),
        schema: relation.schema.clone(),
        table: relation.name.clone(),
    };
    Some(JobMetadata { source: table(pair.source_profile.as_ref()?, source), target: table(&pair.target.profile, target) })
}

pub(super) fn prepare(comparison: &Comparison, pair: &Pair, source: &RemoteRelation, target: &RemoteRelation, saved: Option<&Job>) -> Option<Prepared> {
    let candidates = comparison.job_candidates()?;
    if candidates.truncated || !candidates.boundary_found || candidates.rows.is_empty() {
        return None;
    }
    let source_layout = candidates.source_layout;
    let target_layout = candidates.target_layout;
    let mut plans = Vec::new();
    let mut groups = Vec::new();
    for rows in candidates.rows.chunks(driver::MAX_DATA_TRANSFER_ROWS) {
        let plan = DataTransferPlan::new_indexed(source_layout, target_layout, rows.to_vec())?;
        groups.push(Group {
            digest: group_digest(rows),
            boundary: reconciliation::key_digest(&rows.last()?.key).hex(),
            inserted: plan.inserted(),
            updated: plan.updated(),
        });
        plans.push(plan);
    }
    let spec = JobSpec {
        scope: reconciliation::scope(&pair.target_login.endpoint, target),
        identity: identity(pair, source, target)?,
        source_layout: source_layout.hex(),
        target_layout: target_layout.hex(),
        groups,
        metadata: metadata(pair, source, target),
    };
    let spec = match saved {
        Some(job) => {
            if spec.scope != job.spec.scope
                || spec.identity != job.spec.identity
                || spec.source_layout != job.spec.source_layout
                || spec.target_layout != job.spec.target_layout
                || spec.groups != job.spec.groups[job.completed..]
            {
                return None;
            }
            job.spec.clone()
        }
        None => spec,
    };
    Some(Prepared { spec, plans })
}

fn group_digest(rows: &[IndexedTransferRow]) -> String {
    let mut hash = Sha256::new();
    hash.update(b"codeyard-transfer-job-group-v1");
    for row in rows {
        hash.update(reconciliation::key_digest(&row.key).bytes());
        hash.update(row.source_revision.bytes());
        hash.update([u8::from(row.target_revision.is_some())]);
        if let Some(before) = row.target_revision {
            hash.update(before.bytes());
        }
    }
    Digest::from_bytes(hash.finalize().into()).hex()
}

pub(super) fn totals(groups: &[Group]) -> (usize, usize) {
    groups.iter().fold((0, 0), |(inserted, updated), group| (inserted + group.inserted, updated + group.updated))
}

pub(super) fn run(pair: &Pair, target: &RemoteRelation, previous: Option<Job>, plan: Prepared, started: &Progress, token: &QueryCancellation) -> Stop {
    let Ok(store) = Store::open_default() else { return Stop::Checkpoint };
    let job = match previous {
        Some(job) if plan.spec == job.spec && plan.plans.len() == job.spec.groups.len() - job.completed => job,
        Some(_) => return Stop::Checkpoint,
        None if plan.plans.len() != plan.spec.groups.len() => return Stop::Checkpoint,
        None => match store.start_job(plan.spec) {
            Ok(job) => job,
            Err(_) => return Stop::Checkpoint,
        },
    };
    let Ok(mut lease) = store.claim_job(&job) else { return Stop::Checkpoint };
    for (group, plan) in job.spec.groups[job.completed..].iter().zip(plan.plans) {
        if started.pause.load(Ordering::Acquire) || token.is_cancelled() {
            return Stop::Paused;
        }
        match apply_group(&mut lease, pair, target, &job.spec.scope, group, &plan, token) {
            Ok(job) => started.completed.store(job.completed, Ordering::Release),
            Err(stop) => return stop,
        }
    }
    Stop::Complete
}

pub(super) fn apply_group(
    lease: &mut JobLease,
    pair: &Pair,
    target: &RemoteRelation,
    scope: &str,
    group: &Group,
    plan: &DataTransferPlan,
    token: &QueryCancellation,
) -> Result<Job, Stop> {
    let Intent::Data { relation: source, .. } = &pair.target.intent else { return Err(Stop::Checkpoint) };
    let Some(batch) = reconciliation::batch(scope.to_owned(), plan) else { return Err(Stop::Checkpoint) };
    let pending = lease.stage_group(batch, &group.digest).map_err(|_| Stop::Checkpoint)?;
    let outcome = transfer::execute(pair, source, target, plan, token);
    if matches!(outcome, transfer::Outcome::Unknown) {
        return Err(Stop::Unconfirmed);
    }
    let applied = matches!(outcome, transfer::Outcome::Applied { .. });
    let confirmed = if applied { KnownOutcome::Applied } else { KnownOutcome::NotApplied };
    let job = lease.complete_group(&pending, confirmed).map_err(|_| Stop::Checkpoint)?;
    if applied { Ok(job) } else { Err(Stop::Failed(outcome.message(Some(pair.target.profile.endpoint.engine)))) }
}

pub(super) fn progress(completed: usize) -> Arc<Progress> {
    Arc::new(Progress { completed: AtomicUsize::new(completed), ..Default::default() })
}
