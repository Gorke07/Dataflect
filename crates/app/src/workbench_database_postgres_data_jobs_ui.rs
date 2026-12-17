//! Review and operate a persisted row transfer without leaving the comparison.

use super::*;
use crate::workbench::database_glue::transfer_journal::{Job, JobSpec, Store};
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

#[derive(Clone, Copy)]
pub(in super::super) enum Action {
    Review,
    Back,
    Start,
    Continue,
    Pause,
    Refresh,
    Discard,
    Keep,
    ConfirmDiscard,
}

pub(super) enum State {
    Review(Box<jobs::Prepared>),
    Saved(Box<jobs::Saved>),
    Running(Run),
    Stopped(Run, jobs::Stop),
}

pub(super) struct Run {
    groups: usize,
    inserted: usize,
    updated: usize,
    pub(super) progress: Arc<jobs::Progress>,
}

impl State {
    pub(super) fn running(&self) -> bool {
        matches!(self, Self::Running(_))
    }
}

pub(super) fn available(comparison: &Comparison) -> bool {
    comparison.job_candidates().is_some_and(|rows| !rows.truncated && rows.rows.len() > MAX_DATA_TRANSFER_ROWS)
}

impl DatabasePage {
    pub(super) fn activate_transfer_job(&mut self, id: u64, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(action, Action::Pause) {
            if let Some(report) = self.postgres.data_report.as_ref().filter(|report| report.id == id)
                && let Some(transfer) = &report.transfer
                && let Stage::Job(state) = &transfer.stage
                && let State::Running(run) = state.as_ref()
            {
                run.progress.pause.store(true, Ordering::Release);
                cx.notify();
            }
            return;
        }
        if !self.document_switch_allowed(cx) || self.postgres.running() {
            return;
        }
        let Some(report) = self.postgres.data_report.as_ref().filter(|report| report.id == id) else { return };
        if self.compare_session(report.owner, cx).is_none_or(|session| !report.scope.current(session)) {
            return;
        }
        let Some(report) = self.postgres.data_report.as_mut() else { return };
        let Some(transfer) = &mut report.transfer else { return };
        let Some(pair) = &transfer.pair else { return };
        match action {
            Action::Review if transfer.selecting() && available(&report.comparison) && transfer.write_allowed(&self.postgres.policy) => {
                let Intent::Data { relation, .. } = &report.scope else { return };
                let Some(plan) = jobs::prepare(&report.comparison, pair, relation, &transfer.target, None) else { return };
                transfer.stage = Stage::Job(Box::new(State::Review(Box::new(plan))));
                window.focus(&transfer.focus[2]);
            }
            Action::Back if matches!(&transfer.stage, Stage::Job(state) if matches!(state.as_ref(), State::Review(_))) => {
                transfer.stage = Stage::Selecting;
                window.focus(&transfer.focus[4]);
            }
            Action::Start | Action::Continue if transfer.write_allowed(&self.postgres.policy) => {
                let Stage::Job(state) = &mut transfer.stage else { return };
                let available = match state.as_ref() {
                    State::Review(_) => matches!(action, Action::Start),
                    State::Saved(saved) => matches!(action, Action::Continue) && !transfer.acknowledging && saved.ready.is_some(),
                    _ => false,
                };
                if !available {
                    return;
                }
                let Stage::Job(state) = std::mem::replace(&mut transfer.stage, Stage::Selecting) else { return };
                let (previous, plan) = match *state {
                    State::Review(plan) => (None, *plan),
                    State::Saved(saved) => {
                        let Some(plan) = saved.ready else { return };
                        (Some(saved.job), plan)
                    }
                    _ => unreachable!("checked review or continuation"),
                };
                self.start_transfer_job(id, previous, plan, window, cx);
                return;
            }
            Action::Refresh if matches!(&transfer.stage, Stage::Job(state) if matches!(state.as_ref(), State::Saved(_) | State::Stopped(_, _))) => {
                let pair = pair.clone();
                let target = transfer.target.clone();
                self.compare_selected_tables(pair, target, window, cx);
                return;
            }
            Action::Discard if matches!(&transfer.stage, Stage::Job(state) if matches!(state.as_ref(), State::Saved(_))) => {
                transfer.acknowledging = true;
                window.focus(&transfer.focus[2]);
            }
            Action::Keep if transfer.acknowledging => {
                transfer.acknowledging = false;
                window.focus(&transfer.focus[2]);
            }
            Action::ConfirmDiscard if transfer.acknowledging => {
                let Stage::Job(state) = &transfer.stage else { return };
                let State::Saved(saved) = state.as_ref() else { return };
                let job = saved.job.clone();
                let pending = saved.pending.clone();
                let pair = pair.clone();
                let target = transfer.target.clone();
                let owner = report.owner;
                self.compare_job(
                    owner,
                    WorkKind::ComparingData,
                    move |_| {
                        let result = Store::open_default().and_then(|store| match &pending {
                            Some(pending) => store.abandon_job(&job, pending),
                            None => store.discard_job(&job),
                        });
                        Ok((pair, target, result.is_ok()))
                    },
                    move |page, (mut pair, target, discarded), window, cx| {
                        if discarded {
                            pair.target.saved_job = None;
                            page.compare_selected_tables(pair, target, window, cx);
                        } else {
                            page.postgres.notice = Some(Notice::DataComparison(t("The transfer job changed. Compare the tables again.").to_owned()));
                        }
                    },
                    window,
                    cx,
                );
                return;
            }
            _ => return,
        }
        cx.notify();
    }

    fn start_transfer_job(&mut self, id: u64, previous: Option<Job>, plan: jobs::Prepared, window: &mut Window, cx: &mut Context<Self>) {
        let Some(transfer) = self.postgres.data_report.as_mut().filter(|report| report.id == id).and_then(|report| report.transfer.as_mut()) else { return };
        let Some(pair) = transfer.pair.take() else { return };
        let target = transfer.target.clone();
        let run = new_run(&plan.spec, previous.as_ref().map_or(0, |job| job.completed));
        let progress = run.progress.clone();
        transfer.stage = Stage::Job(Box::new(State::Running(run)));
        window.focus(&transfer.focus[2]);
        let (work, token) = self.postgres.start_work(WorkKind::ApplyingDataTransfer);
        let task = cx.background_spawn(async move {
            let result = jobs::run(&pair, &target, previous, plan, &progress, &token);
            (pair, result)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (pair, result) = task.await;
            this.update_in(cx, |page, window, cx| {
                if page.postgres.finish_work(work)
                    && let Some(transfer) = page.postgres.data_report.as_mut().filter(|report| report.id == id).and_then(|report| report.transfer.as_mut())
                    && let Stage::Job(state) = &mut transfer.stage
                    && let State::Running(run) = state.as_ref()
                {
                    let finished = Run { groups: run.groups, inserted: run.inserted, updated: run.updated, progress: run.progress.clone() };
                    **state = State::Stopped(finished, result);
                    transfer.pair = Some(pair);
                    if cx.global::<Settings>().database_enabled {
                        window.focus(&transfer.focus[2]);
                    }
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();

        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(400)).await;
                let running = this.update_in(cx, |page, _, cx| {
                    let running = page.postgres.work.as_ref().is_some_and(|item| item.id == work);
                    if running {
                        cx.notify();
                    }
                    running
                });
                if !matches!(running, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }
}

fn new_run(spec: &JobSpec, completed: usize) -> Run {
    let (inserted, updated) = jobs::totals(&spec.groups);
    Run { groups: spec.groups.len(), inserted, updated, progress: jobs::progress(completed) }
}

pub(super) struct Copy {
    pub(super) title: &'static str,
    pub(super) message: String,
    pub(super) groups: usize,
    pub(super) completed: usize,
    pub(super) inserted: usize,
    pub(super) updated: usize,
}

pub(super) fn copy(state: &State, discarding: bool) -> Copy {
    let from_plan = |spec: &JobSpec, completed, title, message| {
        let (inserted, updated) = jobs::totals(&spec.groups);
        Copy { title, message, groups: spec.groups.len(), completed, inserted, updated }
    };
    let from_run = |run: &Run, title, message| Copy {
        title,
        message,
        groups: run.groups,
        completed: run.progress.completed.load(Ordering::Acquire),
        inserted: run.inserted,
        updated: run.updated,
    };
    match state {
        State::Review(plan) => from_plan(
            &plan.spec,
            0,
            t("Review transfer job"),
            t("Transfer all compared inserts and updates in groups of up to 50 rows. Each group commits separately.").to_owned(),
        ),
        State::Saved(saved) => {
            let groups = saved.job.spec.groups.len();
            let completed = saved.job.completed;
            let (title, message) = if discarding {
                (
                    t("Discard transfer job?"),
                    t("Discard the saved plan and any pending record after checking the target. Confirmed changes stay in the database."),
                )
            } else if completed == groups {
                (t("Transfer job complete"), t("Every group has a saved checkpoint."))
            } else if saved.pending.is_some() {
                (t("Transfer needs verification"), t("Dataflect could not confirm the current group. Compare again to check the target."))
            } else if saved.ready.is_some() {
                (t("Transfer job paused"), t("The remaining groups match the saved review. Continue to apply them."))
            } else {
                (
                    t("Transfer job needs review"),
                    t("Dataflect could not verify the remaining rows against the saved review. Check the connections or discard the job and compare again."),
                )
            };
            from_plan(&saved.job.spec, completed, title, message.to_owned())
        }
        State::Running(run) => from_run(
            run,
            t("Transferring rows"),
            if run.progress.pause.load(Ordering::Acquire) {
                t("Pausing after the current group finishes.")
            } else {
                t("Dataflect records a checkpoint after each confirmed group.")
            }
            .to_owned(),
        ),
        State::Stopped(run, stop) => {
            let (title, message) = match stop {
                jobs::Stop::Complete => (t("Transfer job complete"), t("Every group has a saved checkpoint.").to_owned()),
                jobs::Stop::Paused => (t("Transfer job paused"), t("Compare again to review the remaining groups before continuing.").to_owned()),
                jobs::Stop::Unconfirmed => {
                    (t("Transfer needs verification"), t("Dataflect could not confirm the current group. Compare again to check the target.").to_owned())
                }
                jobs::Stop::Failed(reason) => (t("Transfer job stopped"), reason.clone()),
                jobs::Stop::Checkpoint => (
                    t("Transfer job stopped"),
                    t("Dataflect could not save or obtain the transfer checkpoint. Compare again to check its current state.").to_owned(),
                ),
            };
            from_run(run, title, message)
        }
    }
}
