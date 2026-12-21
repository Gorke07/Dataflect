//! Selection, review and execution of a transfer from a table comparison.

use std::collections::BTreeSet;

use super::*;
use crate::workbench::database_glue::transfer_journal::Pending;
use driver::{DataTransferEndpoint, DataTransferError, DataTransferPlan, DataTransferReview, MAX_DATA_TRANSFER_ROWS};
use model::RowDifference;

#[path = "workbench_database_postgres_data_jobs_ui.rs"]
mod job_view;
#[path = "workbench_database_postgres_data_transfer_ui.rs"]
mod presentation;

pub(super) struct Transfer {
    pair: Option<Pair>,
    target: RemoteRelation,
    pub(super) selected: BTreeSet<usize>,
    stage: Stage,
    focus: [FocusHandle; 5],
    scroll: ScrollHandle,
    acknowledging: bool,
}

enum Stage {
    Selecting,
    Preparing,
    Review { plan: DataTransferPlan, review: DataTransferReview },
    Applying,
    Finished(Outcome),
    Job(Box<job_view::State>),
}

pub(super) enum Outcome {
    Applied { inserted: usize, updated: usize, deleted: usize },
    ProfileChanged,
    NotStarted(String),
    Conflict,
    Rejected(driver::DataTransferIssue),
    Unknown,
    Pending(Box<Pending>),
}

#[derive(Clone, Copy)]
pub(super) enum Action {
    Toggle(usize),
    Review,
    Back,
    Apply,
    CompareAgain,
    Acknowledge,
    KeepPending,
    ClearPending,
    Job(job_view::Action),
}

impl Transfer {
    pub(super) fn new(pair: Pair, target: RemoteRelation, comparison: &Comparison, cx: &mut Context<DatabasePage>) -> Option<Self> {
        if (!comparison.differences.iter().any(RowDifference::can_transfer) && !job_view::available(comparison))
            || pair.source_profile.is_none()
            || !pair.target.profile.environment.allows_reviewed_writes()
        {
            return None;
        }

        Some(Self::with_stage(pair, target, Stage::Selecting, cx))
    }

    pub(super) fn pending(pair: Pair, target: RemoteRelation, pending: Pending, cx: &mut Context<DatabasePage>) -> Self {
        Self::with_stage(pair, target, Stage::Finished(Outcome::Pending(Box::new(pending))), cx)
    }

    pub(super) fn saved_job(pair: Pair, target: RemoteRelation, saved: jobs::Saved, cx: &mut Context<DatabasePage>) -> Self {
        Self::with_stage(pair, target, Stage::Job(Box::new(job_view::State::Saved(Box::new(saved)))), cx)
    }

    #[cfg(test)]
    pub(super) fn pair(&self) -> Option<&Pair> {
        self.pair.as_ref()
    }

    fn with_stage(pair: Pair, target: RemoteRelation, stage: Stage, cx: &mut Context<DatabasePage>) -> Self {
        Self {
            pair: Some(pair),
            target,
            selected: BTreeSet::new(),
            stage,
            focus: std::array::from_fn(|_| cx.focus_handle()),
            scroll: ScrollHandle::new(),
            acknowledging: false,
        }
    }

    /// Whether the target may be written: a transfer is a reviewed SQL write, so a SQL Server target needs the exact
    /// managed rule its row edits and SQL writes need.
    pub(super) fn write_allowed(&self, policy: &policy::Policy) -> bool {
        self.pair.as_ref().is_some_and(|pair| {
            let profile = &pair.target.profile;
            policy.allows_sql_write(&profile.endpoint, profile.environment)
        })
    }

    pub(super) fn managed_target_environment(&self, policy: &policy::Policy) -> Option<Environment> {
        let profile = &self.pair.as_ref()?.target.profile;
        if let policy::Classification::Managed(environment) = policy.classification(&profile.endpoint) { Some(environment) } else { None }
    }

    pub(super) fn selecting(&self) -> bool {
        matches!(self.stage, Stage::Selecting)
    }

    pub(super) fn applying(&self) -> bool {
        matches!(self.stage, Stage::Applying) || matches!(&self.stage, Stage::Job(state) if state.running())
    }

    pub(super) fn reviewing(&self) -> bool {
        matches!(self.stage, Stage::Review { .. })
    }

    pub(super) fn focus_handle(&self) -> Option<FocusHandle> {
        match self.stage {
            Stage::Selecting => None,
            Stage::Preparing | Stage::Review { .. } | Stage::Applying | Stage::Finished(_) | Stage::Job(_) => Some(self.focus[2].clone()),
        }
    }

    fn toggle(&mut self, index: usize, row: &RowDifference) {
        if row.can_transfer() && !self.selected.remove(&index) && self.selected.len() < MAX_DATA_TRANSFER_ROWS {
            self.selected.insert(index);
        }
    }
}

impl DatabasePage {
    pub(super) fn activate_data_transfer(&mut self, id: u64, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        if let Action::Job(action) = action {
            self.activate_transfer_job(id, action, window, cx);
            return;
        }
        if !self.document_switch_allowed(cx) {
            return;
        }
        let Some(report) = self.postgres.data_report.as_ref().filter(|report| report.id == id) else { return };
        if self.compare_session(report.owner, cx).is_none_or(|session| !report.scope.current(session)) {
            return;
        }
        let Some(report) = &mut self.postgres.data_report else { return };
        let Some(transfer) = &mut report.transfer else { return };
        if matches!(action, Action::Toggle(_) | Action::Review) && !transfer.write_allowed(&self.postgres.policy) {
            self.postgres.notice = Some(Notice::Failed(driver::ProbeError::PolicyDenied));
            cx.notify();
            return;
        }
        match action {
            Action::Toggle(index)
                if transfer.selecting()
                    && let Some(row) = report.comparison.differences.get(index) =>
            {
                transfer.toggle(index, row)
            }
            Action::Review if transfer.selecting() && !transfer.selected.is_empty() => {
                let indices = transfer.selected.iter().copied().collect::<Vec<_>>();
                match report.comparison.transfer_plan(&indices) {
                    Ok(plan) => return self.prepare_data_transfer(id, plan, window, cx),
                    Err(_) => {
                        self.postgres.notice = Some(Notice::DataComparison(t("The selected rows cannot be transferred. Compare the tables again.").to_owned()))
                    }
                }
            }
            Action::Back if transfer.reviewing() => {
                transfer.stage = Stage::Selecting;
                window.focus(&transfer.focus[1]);
            }
            Action::Apply if transfer.reviewing() => {
                self.apply_data_transfer(id, window, cx);
                return;
            }
            Action::CompareAgain if matches!(transfer.stage, Stage::Finished(_)) => {
                let Some(pair) = transfer.pair.clone() else { return };
                let target = transfer.target.clone();
                self.compare_selected_tables(pair, target, window, cx);
                return;
            }
            Action::Acknowledge if matches!(transfer.stage, Stage::Finished(Outcome::Pending(_))) => {
                transfer.acknowledging = true;
                window.focus(&transfer.focus[2]);
            }
            Action::KeepPending => {
                transfer.acknowledging = false;
                window.focus(&transfer.focus[2]);
            }
            Action::ClearPending
                if transfer.acknowledging
                    && let Stage::Finished(Outcome::Pending(pending)) = &transfer.stage =>
            {
                if reconciliation::acknowledge(pending).is_ok() {
                    let Some(pair) = transfer.pair.clone() else { return };
                    let target = transfer.target.clone();
                    self.compare_selected_tables(pair, target, window, cx);
                    return;
                }
                self.postgres.notice = Some(Notice::DataComparison(t("The pending transfer record could not be cleared. Compare again.").to_owned()));
            }
            _ => return,
        }
        cx.notify();
    }

    fn prepare_data_transfer(&mut self, report_id: u64, plan: DataTransferPlan, window: &mut Window, cx: &mut Context<Self>) {
        let Some(report) = self.postgres.data_report.as_mut().filter(|report| report.id == report_id) else { return };
        let Intent::Data { relation, .. } = &report.scope else { return };
        let Some(transfer) = &mut report.transfer else { return };
        let Some(pair) = transfer.pair.clone() else { return };
        let Some((_, environment)) = edit::sql_write_profile(&pair.target.profile) else { return };
        let source_relation = relation.clone();
        let target_relation = transfer.target.clone();
        let engine = pair.target_login.endpoint.engine;
        transfer.stage = Stage::Preparing;
        window.focus(&transfer.focus[2]);
        let (work, token) = self.postgres.start_work(WorkKind::ReviewingDataTransfer);
        let task = cx.background_spawn(async move {
            let preview = || -> Result<DataTransferReview, Outcome> {
                pair.ensure_current().map_err(|_| Outcome::ProfileChanged)?;
                // A SQL Server review proves the target's write permissions, so it runs only under the current machine
                // policy's exact rule, as a SQL Server import inspection does; the driver checks the rule again.
                if engine == Engine::SqlServer && !pair.target.store.allows_sql_write(&pair.target.profile) {
                    return Err(Outcome::NotStarted(Notice::Failed(driver::ProbeError::PolicyDenied).label().to_owned()));
                }
                let login = &pair.source_login;
                let source = DataTransferEndpoint { endpoint: &login.endpoint, password: &login.password, ca: login.ca.as_deref(), relation: &source_relation };
                let login = &pair.target_login;
                let target = DataTransferEndpoint { endpoint: &login.endpoint, password: &login.password, ca: login.ca.as_deref(), relation: &target_relation };
                let review = driver::review_data_transfer(source, target, environment, &plan, &token).map_err(|error| match error {
                    DataTransferError::Conflict => Outcome::Conflict,
                    DataTransferError::Rejected(issue) => Outcome::Rejected(issue),
                    DataTransferError::NotStarted(error) => Outcome::NotStarted(Notice::Failed(error).label().to_owned()),
                    DataTransferError::OutcomeUnknown => Outcome::NotStarted(Notice::Failed(driver::ProbeError::InvalidResponse).label().to_owned()),
                })?;
                pair.ensure_current().map_err(|_| Outcome::ProfileChanged)?;
                Ok(review)
            };
            (preview(), plan)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (result, plan) = task.await;
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(work) {
                    return;
                }
                let Some(transfer) = page.postgres.data_report.as_mut().filter(|report| report.id == report_id).and_then(|report| report.transfer.as_mut())
                else {
                    return;
                };
                match result {
                    Ok(review) => {
                        transfer.stage = Stage::Review { plan, review };
                        transfer.scroll.set_offset(gpui::point(px(0.), px(0.)));
                        if cx.global::<Settings>().database_enabled {
                            window.focus(&transfer.focus[2]);
                        }
                    }
                    Err(error) => {
                        transfer.stage = Stage::Selecting;
                        page.postgres.notice = Some(Notice::DataComparison(error.message(Some(engine))));
                        if cx.global::<Settings>().database_enabled {
                            window.focus(&transfer.focus[1]);
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn apply_data_transfer(&mut self, report_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(report) = self.postgres.data_report.as_mut().filter(|report| report.id == report_id) else { return };
        let Intent::Data { relation, .. } = &report.scope else { return };
        let Some(transfer) = &mut report.transfer else { return };
        let Some(pair) = transfer.pair.take() else { return };
        if edit::sql_write_profile(&pair.target.profile).is_none() {
            return;
        }
        let Stage::Review { plan, .. } = std::mem::replace(&mut transfer.stage, Stage::Applying) else { return };
        let source = relation.clone();
        let target = transfer.target.clone();
        window.focus(&transfer.focus[2]);
        let (work, token) = self.postgres.start_work(WorkKind::ApplyingDataTransfer);
        let task = cx.background_spawn(async move {
            let lease = match reconciliation::begin(&pair.target.profile, &target, &plan) {
                Ok(lease) => lease,
                Err(error) => {
                    let message = if matches!(error.kind(), std::io::ErrorKind::AlreadyExists | std::io::ErrorKind::WouldBlock) {
                        t("A previous transfer needs verification. Compare the tables again.")
                    } else {
                        t("The transfer recovery record could not be saved.")
                    };
                    return (pair, Outcome::NotStarted(message.to_owned()));
                }
            };
            let outcome = execute(&pair, &source, &target, &plan, &token);
            if !matches!(outcome, Outcome::Unknown) {
                let _ = lease.finish();
            }
            (pair, outcome)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (pair, outcome) = task.await;
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(work) {
                    return;
                }
                if let Some(report) = page.postgres.data_report.as_mut().filter(|report| report.id == report_id)
                    && let Some(transfer) = &mut report.transfer
                {
                    transfer.pair = Some(pair);
                    transfer.stage = Stage::Finished(outcome);
                    if cx.global::<Settings>().database_enabled {
                        window.focus(&transfer.focus[2]);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}

pub(super) fn execute(pair: &Pair, source: &RemoteRelation, target: &RemoteRelation, plan: &DataTransferPlan, token: &QueryCancellation) -> Outcome {
    let Some((profile, environment)) = edit::sql_write_profile(&pair.target.profile) else { return Outcome::ProfileChanged };
    let result = edit::audit_approved_write(
        audit::Operation::Transfer,
        &profile,
        || {
            pair.target.store.with_current_sql_write_profile(&profile, || {
                if pair.ensure_current().is_err() {
                    return None;
                }
                let login = &pair.source_login;
                let source = DataTransferEndpoint { endpoint: &login.endpoint, password: &login.password, ca: login.ca.as_deref(), relation: source };
                let login = &pair.target_login;
                let target = DataTransferEndpoint { endpoint: &login.endpoint, password: &login.password, ca: login.ca.as_deref(), relation: target };
                Some(driver::apply_data_transfer(source, target, environment, plan, token))
            })
        },
        |result| match result {
            Some(Ok(_)) => audit::Outcome::Applied,
            Some(Err(DataTransferError::NotStarted(error))) => edit::audit_not_started(error),
            Some(Err(DataTransferError::Conflict | DataTransferError::Rejected(_))) => audit::Outcome::Rejected,
            Some(Err(DataTransferError::OutcomeUnknown)) => audit::Outcome::Unknown,
            None => audit::Outcome::NotStarted,
        },
    );
    match result {
        Ok(Some(Ok(summary))) => Outcome::Applied { inserted: summary.inserted, updated: summary.updated, deleted: summary.deleted },
        Ok(Some(Err(DataTransferError::NotStarted(error)))) => Outcome::NotStarted(Notice::Failed(error).label().to_owned()),
        Ok(Some(Err(DataTransferError::Conflict))) => Outcome::Conflict,
        Ok(Some(Err(DataTransferError::Rejected(issue)))) => Outcome::Rejected(issue),
        Ok(Some(Err(DataTransferError::OutcomeUnknown))) => Outcome::Unknown,
        Ok(None) => Outcome::ProfileChanged,
        Err(error)
            if error.downcast_ref::<policy::Denied>().is_some()
                || error.downcast_ref::<audit::Unavailable>().is_some()
                || error.downcast_ref::<audit_delivery::Unavailable>().is_some() =>
        {
            Outcome::NotStarted(profile_write_error(error.as_ref()).label().to_owned())
        }
        Err(_) => Outcome::ProfileChanged,
    }
}
