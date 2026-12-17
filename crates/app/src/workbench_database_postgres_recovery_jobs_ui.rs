//! Configure scheduled backups and inspect durable recovery runs.

use std::io;

use super::super::{recovery_jobs, recovery_jobs_store as jobs, recovery_service as service};
use super::{jobs_ui::JobList, *};

pub(super) struct RecoveryCatalog {
    snapshot: jobs::Snapshot,
    profiles: Vec<Profile>,
    background: Option<service::Status>,
}

#[derive(Clone, Copy)]
enum JobAction {
    Queue,
    Toggle,
    Cadence,
    Folder,
    Source,
    History,
    Remove,
    Back,
}

#[derive(Clone)]
pub(super) struct JobHistory {
    job: jobs::Job,
    label: String,
    runs: Arc<[jobs::Run]>,
    list: JobList,
}

impl RecoveryCatalog {
    pub(super) fn load(profiles: Vec<Profile>) -> io::Result<Self> {
        let snapshot = jobs::Store::open_default()?.snapshot(jobs::now()?)?;
        let background = service::status().ok();
        Ok(Self { snapshot, profiles, background })
    }

    pub(super) fn overview_rows(&self) -> Vec<(PickItem, JobHistory)> {
        self.snapshot
            .jobs
            .iter()
            .map(|job| {
                let label = source_label(&job.spec.source, &self.profiles);
                let runs: Arc<[jobs::Run]> = self.snapshot.job_runs(&job.id).cloned().collect();
                let detail = [job_timing(job), attempt_label(&runs), success_label(&runs)].join(" · ");
                let item = pick_item(&tf("Backup · {}", &[&label]), Some(detail));
                (item, JobHistory { job: job.clone(), label, runs, list: JobList::Overview })
            })
            .collect()
    }
}

#[derive(Clone)]
enum RecoveryHistory {
    All(Arc<[jobs::Run]>),
    Job(JobHistory),
}

impl RecoveryHistory {
    fn runs(&self) -> &[jobs::Run] {
        match self {
            Self::All(runs) => runs,
            Self::Job(job) => &job.runs,
        }
    }
}

impl DatabasePage {
    pub(super) fn open_recovery_jobs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.recovery_jobs_available(cx) {
            return;
        }
        self.dismiss_postgres_picker(window, cx);
        let (id, _) = self.postgres.start_work(WorkKind::RecoveryJobs);
        let task = cx.background_spawn(async {
            let profiles = profiles::Store::open_default().and_then(|store| store.load()).unwrap_or_default();
            RecoveryCatalog::load(profiles)
        });
        cx.spawn_in(window, async move |page, cx| {
            let result = task.await;
            page.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(id) || !cx.global::<Settings>().database_enabled {
                    return;
                }
                match result {
                    Ok(catalog) => page.pick_recovery_jobs(catalog, window, cx),
                    Err(error) => page.recovery_job_error(&error, cx),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn recovery_jobs_available(&self, cx: &App) -> bool {
        !self.busy && !self.choosing_file && !self.postgres.running() && !self.postgres.navigation_blocked() && cx.global::<Settings>().database_enabled
    }

    #[cfg(test)]
    pub(super) fn show_recovery_jobs_for_test(&mut self, snapshot: jobs::Snapshot, window: &mut Window, cx: &mut Context<Self>) {
        self.pick_recovery_jobs(RecoveryCatalog { snapshot, profiles: Vec::new(), background: None }, window, cx);
    }

    fn pick_recovery_jobs(&mut self, catalog: RecoveryCatalog, window: &mut Window, cx: &mut Context<Self>) {
        let mut items = vec![pick_item(t("New backup job…"), None), pick_item(t("Recovery run history…"), None)];
        let background = catalog.background.as_ref().filter(|status| !matches!(status, service::Status::Unsupported));
        if let Some(status) = background {
            items.push(pick_item(t("Background scheduling…"), Some(service_status(status).into())));
        }
        let jobs_offset = items.len();
        let labels: Vec<_> = catalog.snapshot.jobs.iter().map(|job| source_label(&job.spec.source, &catalog.profiles)).collect();
        items.extend(catalog.snapshot.jobs.iter().zip(&labels).map(|(job, label)| {
            let mut detail = job_timing(job);
            if matches!(job.spec.source, jobs::Source::SQLite(_)) {
                detail.push_str(" · ");
                detail.push_str(t("Follows file path"));
            }
            if let Some(run) = catalog.snapshot.job_runs(&job.id).next() {
                detail.push_str(" · ");
                detail.push_str(&last_attempt(run));
            }
            pick_item(label, Some(detail))
        }));
        let message = match catalog.background {
            Some(service::Status::Installed) => t("Scheduled backups can run while Dataflect is closed and you are signed in."),
            None => t("Scheduled backups run in Dataflect. The operating system schedule could not be checked."),
            _ => t("Scheduled backups run while Dataflect is open."),
        };
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Recovery jobs"), "", None, cx).with_message(message));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                let Pick::Item { source: 0, index } = pick else { return };
                match index {
                    0 => page.pick_recovery_source(&catalog.profiles, window, cx),
                    1 => page.pick_recovery_history(RecoveryHistory::All(catalog.snapshot.runs.clone().into()), window, cx),
                    2 if jobs_offset == 3 => {
                        if let Some(status) = catalog.background.as_ref() {
                            page.pick_background_schedule(status, window, cx);
                        }
                    }
                    index => {
                        if let Some((job, label)) = catalog.snapshot.jobs.get(index - jobs_offset).zip(labels.get(index - jobs_offset)) {
                            let runs = catalog.snapshot.job_runs(&job.id).cloned().collect();
                            page.pick_recovery_job(JobHistory { job: job.clone(), label: label.clone(), runs, list: JobList::ByType }, window, cx);
                        }
                    }
                }
            },
            window,
            cx,
        );
    }

    fn pick_background_schedule(&mut self, status: &service::Status, window: &mut Window, cx: &mut Context<Self>) {
        let mut items = vec![pick_item(t("Back to recovery jobs"), None)];
        let install = match status {
            service::Status::Unsupported => return,
            service::Status::Installed => None,
            service::Status::NotInstalled => Some(t("Enable background scheduling")),
            service::Status::NeedsRepair => Some(t("Repair background scheduling")),
        };
        let install_index = install.map(|label| {
            let index = items.len();
            items.push(pick_item(label, None));
            index
        });
        let remove_index = matches!(status, service::Status::Installed | service::Status::NeedsRepair).then(|| {
            let index = items.len();
            items.push(pick_item(t("Disable background scheduling"), None));
            index
        });
        let details = [service_status(status), t("The operating system starts due backups while you are signed in.")].join("\n");
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Background scheduling"), "", None, cx).with_message(details));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| match pick {
                Pick::Item { source: 0, index: 0 } => page.open_recovery_jobs(window, cx),
                Pick::Item { source: 0, index } if Some(index) == install_index => {
                    page.run_recovery_change(WorkKind::UpdatingRecoveryService, service::install, window, cx);
                }
                Pick::Item { source: 0, index } if Some(index) == remove_index => {
                    page.run_recovery_change(WorkKind::UpdatingRecoveryService, service::remove, window, cx);
                }
                _ => {}
            },
            window,
            cx,
        );
    }

    fn pick_recovery_source(&mut self, profiles: &[Profile], window: &mut Window, cx: &mut Context<Self>) {
        let options: Vec<_> = profiles
            .iter()
            .filter_map(|profile| recovery_runner::job_source(profile).map(|source| (profile.name.clone(), profile.endpoint.engine.label(), source)))
            .collect();
        let mut items = vec![pick_item(t("Choose a SQLite database file…"), None)];
        items.extend(options.iter().map(|(name, engine, _)| pick_item(name, Some((*engine).into()))));
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Backup source"), "", None, cx));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| match pick {
                Pick::Item { source: 0, index: 0 } => page.choose_recovery_sqlite_source(None, window, cx),
                Pick::Item { source: 0, index } => {
                    if let Some((_, _, source)) = options.get(index - 1) {
                        page.choose_recovery_folder(source.clone(), None, window, cx);
                    }
                }
                _ => {}
            },
            window,
            cx,
        );
    }

    fn choose_recovery_sqlite_source(&mut self, job: Option<jobs::Job>, window: &mut Window, cx: &mut Context<Self>) {
        self.choose_recovery_path(false, window, cx, move |page, path, window, cx| {
            let (id, _) = page.postgres.start_work(WorkKind::RecoveryJobs);
            let task = cx.background_spawn(async move { bind_sqlite_source(&path) });
            cx.spawn_in(window, async move |page, cx| {
                let result = task.await;
                page.update_in(cx, |page, window, cx| {
                    if !page.postgres.finish_work(id) || !page.recovery_jobs_available(cx) {
                        return;
                    }
                    match (result, job) {
                        (Ok(source), Some(job)) => page.change_recovery_jobs(
                            move |store, now| {
                                verify_sqlite_source(&source)?;
                                let spec = jobs::JobSpec { source, ..job.spec.clone() };
                                store.update(&job, spec, now).map(|_| ())
                            },
                            window,
                            cx,
                        ),
                        (Ok(source), None) => page.choose_recovery_folder(source, None, window, cx),
                        (Err(error), _) => page.recovery_job_error(&error, cx),
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
            cx.notify();
        });
    }

    fn choose_recovery_folder(&mut self, source: jobs::Source, job: Option<jobs::Job>, window: &mut Window, cx: &mut Context<Self>) {
        self.choose_recovery_path(true, window, cx, move |page, folder, window, cx| {
            if let Some(job) = job {
                page.change_recovery_jobs(
                    move |store, now| {
                        let spec = jobs::JobSpec { folder: canonical_folder(folder)?, ..job.spec.clone() };
                        store.update(&job, spec, now).map(|_| ())
                    },
                    window,
                    cx,
                );
            } else {
                page.pick_recovery_cadence(source, folder, None, window, cx);
            }
        });
    }

    fn choose_recovery_path(
        &mut self,
        folder: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
        selected: impl FnOnce(&mut Self, PathBuf, &mut Window, &mut Context<Self>) + 'static,
    ) {
        if !self.recovery_jobs_available(cx) {
            return;
        }
        self.dismiss_postgres_picker(window, cx);
        self.choosing_file = true;
        let label = if folder { t("Choose the backup folder…") } else { t("Choose a SQLite database file…") };
        let reply = cx.prompt_for_paths(gpui::PathPromptOptions { files: !folder, directories: folder, multiple: false, prompt: Some(label.into()) });
        cx.spawn_in(window, async move |page, cx| {
            let reply = reply.await;
            page.update_in(cx, |page, window, cx| {
                page.choosing_file = false;
                if page.recovery_jobs_available(cx) {
                    match reply {
                        Ok(Ok(Some(paths))) => {
                            if let Some(path) = paths.into_iter().next() {
                                selected(page, path, window, cx);
                            }
                        }
                        Ok(Err(_)) => page.recovery_job_error(&io::Error::other("path selection"), cx),
                        _ => {}
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn pick_recovery_cadence(&mut self, source: jobs::Source, folder: PathBuf, job: Option<jobs::Job>, window: &mut Window, cx: &mut Context<Self>) {
        let cadences = [jobs::Cadence::Daily, jobs::Cadence::Weekly];
        let items = cadences.iter().map(|cadence| pick_item(cadence_label(*cadence), None)).collect();
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Backup frequency"), "", None, cx));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                let Pick::Item { source: 0, index } = pick else { return };
                let Some(&cadence) = cadences.get(index) else { return };
                let (source, folder, job) = (source.clone(), folder.clone(), job.clone());
                page.change_recovery_jobs(
                    move |store, now| {
                        if let Some(job) = job {
                            let spec = jobs::JobSpec { cadence, ..job.spec.clone() };
                            store.update(&job, spec, now).map(|_| ())
                        } else {
                            let folder = canonical_folder(folder)?;
                            verify_sqlite_source(&source)?;
                            let spec = jobs::JobSpec { source, folder, cadence, enabled: true };
                            store.create(spec, now).map(|_| ())
                        }
                    },
                    window,
                    cx,
                );
            },
            window,
            cx,
        );
    }

    pub(super) fn pick_recovery_job(&mut self, history: JobHistory, window: &mut Window, cx: &mut Context<Self>) {
        let job = &history.job;
        let back = match history.list {
            JobList::ByType => t("Back to recovery jobs"),
            JobList::Overview => t("Back to database jobs"),
        };
        let mut actions = vec![
            (JobAction::Back, back),
            (JobAction::Toggle, if job.spec.enabled { t("Pause job") } else { t("Resume job") }),
            (JobAction::Cadence, t("Change frequency…")),
            (JobAction::Folder, t("Change backup folder…")),
        ];
        if job.spec.source.sqlite_path().is_some() {
            actions.push((JobAction::Source, t("Reselect SQLite source…")));
        }
        actions.extend([(JobAction::History, t("Job run history…")), (JobAction::Remove, t("Remove recovery job…"))]);
        if job.spec.enabled {
            actions.insert(1, (JobAction::Queue, t("Run backup now")));
        }
        let mut details = vec![history.label.clone(), job_timing(job), attempt_label(&history.runs), success_label(&history.runs)];
        if let Some(name) = history.runs.iter().find(|run| run.outcome == jobs::Outcome::Succeeded).and_then(backup_file_label) {
            details.push(name);
        }
        if let Some(path) = job.spec.source.sqlite_path() {
            details.push(tf("SQLite source {}", &[&display_text(&path.to_string_lossy())]));
        }
        if matches!(job.spec.source, jobs::Source::SQLite(_)) {
            details.push(t("This job follows the file path. Reselect the SQLite source to bind it to the current file.").into());
        }
        details.push(tf("Current backup folder {}", &[&display_text(&job.spec.folder.to_string_lossy())]));
        let items = actions.iter().map(|(_, label)| pick_item(label, None)).collect();
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Recovery job"), "", None, cx).with_message(details.join("\n")));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                let Pick::Item { source: 0, index } = pick else { return };
                let Some(&(action, _)) = actions.get(index) else { return };
                let job = &history.job;
                match action {
                    JobAction::Back => match history.list {
                        JobList::ByType => page.open_recovery_jobs(window, cx),
                        JobList::Overview => page.open_database_jobs(window, cx),
                    },
                    JobAction::Queue => {
                        let job = job.clone();
                        page.change_recovery_jobs(move |store, now| store.queue(&job, now).map(|_| ()), window, cx);
                    }
                    JobAction::Toggle => {
                        let job = job.clone();
                        page.change_recovery_jobs(
                            move |store, now| {
                                let spec = jobs::JobSpec { enabled: !job.spec.enabled, ..job.spec.clone() };
                                store.update(&job, spec, now).map(|_| ())
                            },
                            window,
                            cx,
                        );
                    }
                    JobAction::Cadence => page.pick_recovery_cadence(job.spec.source.clone(), job.spec.folder.clone(), Some(job.clone()), window, cx),
                    JobAction::Folder => page.choose_recovery_folder(job.spec.source.clone(), Some(job.clone()), window, cx),
                    JobAction::Source => page.choose_recovery_sqlite_source(Some(job.clone()), window, cx),
                    JobAction::History => page.pick_recovery_history(RecoveryHistory::Job(history.clone()), window, cx),
                    JobAction::Remove => page.confirm_recovery_job_removal(job.clone(), window, cx),
                }
            },
            window,
            cx,
        );
    }

    fn confirm_recovery_job_removal(&mut self, job: jobs::Job, window: &mut Window, cx: &mut Context<Self>) {
        let items = vec![pick_item(t("Back to recovery jobs"), None), pick_item(t("Remove recovery job"), None)];
        let picker = cx.new(|cx| {
            Picker::new(vec![Source::List { prefix: "", items }], t("Remove this recovery job?"), "", None, cx)
                .with_message(t("This cancels future backups for this job."))
        });
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| match pick {
                Pick::Item { source: 0, index: 0 } => page.open_recovery_jobs(window, cx),
                Pick::Item { source: 0, index: 1 } => {
                    let job = job.clone();
                    page.change_recovery_jobs(move |store, _| store.remove(&job), window, cx);
                }
                _ => {}
            },
            window,
            cx,
        );
    }

    fn change_recovery_jobs(&mut self, change: impl FnOnce(&jobs::Store, u64) -> io::Result<()> + Send + 'static, window: &mut Window, cx: &mut Context<Self>) {
        self.run_recovery_change(WorkKind::RecoveryJobs, move || change(&jobs::Store::open_default()?, jobs::now()?), window, cx);
    }

    fn run_recovery_change(&mut self, kind: WorkKind, change: impl FnOnce() -> io::Result<()> + Send + 'static, window: &mut Window, cx: &mut Context<Self>) {
        if !self.recovery_jobs_available(cx) {
            return;
        }
        self.dismiss_postgres_picker(window, cx);
        let (id, _) = self.postgres.start_work(kind);
        let task = cx.background_spawn(async move { change() });
        cx.spawn_in(window, async move |page, cx| {
            let result = task.await;
            page.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(id) || !cx.global::<Settings>().database_enabled {
                    return;
                }
                match result {
                    Ok(()) => {
                        recovery_runner::wake(cx);
                        page.open_recovery_jobs(window, cx);
                    }
                    Err(_) if matches!(kind, WorkKind::UpdatingRecoveryService) => {
                        page.postgres.notice = Some(Notice::RecoveryStatus {
                            message: t("Could not update background scheduling. Reopen Recovery jobs to check its current state.").into(),
                            error: true,
                        });
                    }
                    Err(error) => page.recovery_job_error(&error, cx),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn pick_recovery_history(&mut self, history: RecoveryHistory, window: &mut Window, cx: &mut Context<Self>) {
        let (title, back, description) = match &history {
            RecoveryHistory::All(_) => (t("Recovery run history"), t("Back to recovery jobs"), None),
            RecoveryHistory::Job(job) => (t("Job run history"), t("Back to recovery job"), Some(job.label.as_str())),
        };
        let runs = history.runs();
        let mut items = vec![pick_item(back, None)];
        items.extend(runs.iter().map(|run| {
            let label = format!("{} · {}", operation_label(run.operation), outcome_label(run.outcome));
            let trigger = if run.job_id.is_some() { t("Scheduled job") } else { t("Manual run") };
            let time = run_time(run);
            pick_item(&label, Some(format!("{time} · {} · {trigger}", run_source_label(run.source))))
        }));
        let message = if runs.is_empty() {
            Some(match &history {
                RecoveryHistory::All(_) => t("No recovery runs recorded."),
                RecoveryHistory::Job(_) => t("No recovery runs recorded for this job."),
            })
        } else {
            description
        };
        let picker = cx.new(|cx| {
            let picker = Picker::new(vec![Source::List { prefix: "", items }], title, "", None, cx);
            if let Some(message) = message { picker.with_message(message.to_owned()) } else { picker }
        });
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| match pick {
                Pick::Item { source: 0, index: 0 } => match &history {
                    RecoveryHistory::All(_) => page.open_recovery_jobs(window, cx),
                    RecoveryHistory::Job(job) => page.pick_recovery_job(job.clone(), window, cx),
                },
                Pick::Item { source: 0, index } => {
                    if let Some(run) = history.runs().get(index - 1) {
                        page.show_recovery_run(run, history.clone(), window, cx);
                    }
                }
                _ => {}
            },
            window,
            cx,
        );
    }

    fn show_recovery_run(&mut self, run: &jobs::Run, history: RecoveryHistory, window: &mut Window, cx: &mut Context<Self>) {
        let mut details = vec![
            format!("{} · {} · {}", operation_label(run.operation), run_source_label(run.source), outcome_label(run.outcome)),
            tf("Started {}", &[&time_label(run.started_at)]),
            tf("Run ID {}", &[&run.id]),
        ];
        if let Some(failure) = run.failure {
            details.push(tf("Failed stage: {}", &[&failure.stage()]));
            details.push(tf("Failure reason: {}", &[&failure.reason()]));
        } else if run.outcome == jobs::Outcome::Failed && run.job_id.is_some() {
            details.push(t("No failure reason was recorded for this run.").to_owned());
        }
        if let Some(finished) = run.finished_at {
            details.push(tf("Finished {}", &[&time_label(finished)]));
        }
        if let Some(job) = &run.job_id {
            details.push(tf("Job ID {}", &[job]));
        }
        if let Some(name) = backup_file_label(run) {
            details.push(name);
        }
        let back = match &history {
            RecoveryHistory::All(_) => t("Back to recovery jobs"),
            RecoveryHistory::Job(_) => t("Back to job run history"),
        };
        let items = vec![pick_item(back, None)];
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Recovery run"), "", None, cx).with_message(details.join("\n")));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                if matches!(pick, Pick::Item { source: 0, index: 0 }) {
                    match &history {
                        RecoveryHistory::All(_) => page.open_recovery_jobs(window, cx),
                        RecoveryHistory::Job(_) => page.pick_recovery_history(history.clone(), window, cx),
                    }
                }
            },
            window,
            cx,
        );
    }

    fn recovery_job_error(&mut self, error: &io::Error, cx: &mut Context<Self>) {
        let message = match error.kind() {
            io::ErrorKind::InvalidInput => t("Choose an existing SQLite file or backup folder."),
            io::ErrorKind::Interrupted => t("The SQLite source changed. Reselect the database file."),
            io::ErrorKind::NotFound => t("The recovery job or selected path changed. Open the jobs list again."),
            _ => recovery_jobs::error_label(error),
        };
        self.postgres.notice = Some(Notice::RecoveryStatus { message: message.into(), error: true });
        cx.notify();
    }
}

fn service_status(status: &service::Status) -> &'static str {
    match status {
        service::Status::Unsupported => t("Background scheduling is unavailable on this platform."),
        service::Status::NotInstalled => t("Background scheduling is off."),
        service::Status::Installed => t("Background scheduling is on."),
        service::Status::NeedsRepair => t("Background scheduling needs repair."),
    }
}

fn canonical_folder(path: PathBuf) -> io::Result<PathBuf> {
    let path = path.canonicalize()?;
    if path.is_dir() { Ok(path) } else { Err(io::Error::from(io::ErrorKind::InvalidInput)) }
}

fn bind_sqlite_source(path: &Path) -> io::Result<jobs::Source> {
    let selected = database::SqliteFileIdentity::read(path)?;
    let canonical = path.canonicalize().map_err(|_| io::Error::from(io::ErrorKind::Interrupted))?;
    let (identity, actual) = recovery_jobs::sqlite_source_identity(&canonical)?;
    if actual != selected || !database::SqliteFileIdentity::read(path).is_ok_and(|current| current == selected) {
        return Err(io::Error::from(io::ErrorKind::Interrupted));
    }
    Ok(jobs::Source::SQLiteBound { path: canonical, identity })
}

fn verify_sqlite_source(source: &jobs::Source) -> io::Result<()> {
    if let jobs::Source::SQLiteBound { path, identity } = source
        && !recovery_jobs::sqlite_source_identity(path).is_ok_and(|(current, _)| current == *identity)
    {
        return Err(io::Error::from(io::ErrorKind::Interrupted));
    }
    Ok(())
}

fn operation_label(operation: jobs::Operation) -> &'static str {
    match operation {
        jobs::Operation::Backup => t("Backup"),
        jobs::Operation::Restore => t("Restore"),
    }
}

fn outcome_label(outcome: jobs::Outcome) -> &'static str {
    match outcome {
        jobs::Outcome::Running => t("Running"),
        jobs::Outcome::Succeeded => t("Succeeded"),
        jobs::Outcome::Failed => t("Failed"),
        jobs::Outcome::Cancelled => t("Cancelled"),
        jobs::Outcome::Interrupted => t("Interrupted"),
        jobs::Outcome::Partial => t("Database created, restore incomplete"),
        jobs::Outcome::Unknown => t("Outcome unconfirmed"),
    }
}

fn run_source_label(source: jobs::RunSource) -> &'static str {
    match source {
        jobs::RunSource::SQLite => "SQLite",
        jobs::RunSource::Server(jobs::Engine::Postgres) => Engine::Postgres.label(),
        jobs::RunSource::Server(jobs::Engine::Mysql) => Engine::Mysql.label(),
    }
}

fn source_label(source: &jobs::Source, profiles: &[Profile]) -> String {
    match source {
        jobs::Source::SQLite(path) | jobs::Source::SQLiteBound { path, .. } => display_text(&file_label(path)),
        jobs::Source::Server { profile_id, .. } => profiles.iter().find(|profile| profile.id() == profile_id).map_or_else(
            || t("Saved connection unavailable").into(),
            |profile| {
                if recovery_runner::job_source(profile).as_ref() == Some(source) {
                    profile.name.clone()
                } else {
                    tf("{} · Connection changed", &[&profile.name])
                }
            },
        ),
    }
}

fn job_timing(job: &jobs::Job) -> String {
    let next = if job.spec.enabled { tf("Next backup {}", &[&time_label(job.next_due)]) } else { t("Paused").into() };
    format!("{} · {next}", cadence_label(job.spec.cadence))
}

fn last_attempt(run: &jobs::Run) -> String {
    tf("Last attempt {} · {}", &[&run_time(run), &outcome_label(run.outcome)])
}

fn attempt_label(runs: &[jobs::Run]) -> String {
    runs.first().map_or_else(|| t("No backup attempts recorded.").into(), last_attempt)
}

fn success_label(runs: &[jobs::Run]) -> String {
    runs.iter()
        .find(|run| run.outcome == jobs::Outcome::Succeeded)
        .map_or_else(|| t("No successful backup recorded.").into(), |run| tf("Last successful backup {}", &[&run_time(run)]))
}

fn run_time(run: &jobs::Run) -> String {
    time_label(run.finished_at.unwrap_or(run.started_at))
}

fn backup_file_label(run: &jobs::Run) -> Option<String> {
    if run.outcome != jobs::Outcome::Succeeded {
        return None;
    }
    let name = recovery_jobs::artifact_name(run.job_id.as_deref()?, &run.id, run.source)?;
    Some(tf("Backup file {}", &[&name]))
}

fn cadence_label(cadence: jobs::Cadence) -> &'static str {
    match cadence {
        jobs::Cadence::Daily => t("Daily"),
        jobs::Cadence::Weekly => t("Weekly"),
    }
}

pub(super) fn time_label(seconds: u64) -> String {
    let milliseconds = i64::try_from(seconds.saturating_mul(1_000)).unwrap_or(i64::MAX);
    format!("{} UTC", crate::compare_logic::utc_text(milliseconds))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn background_schedule_menu_requires_an_explicit_enable_or_repair_choice(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(660.), px(800.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        cx.run_until_parked();
        let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
            Some(Page::Database(page)) => page.clone(),
            _ => panic!("open Database Manager"),
        });
        for (status, expected) in [
            (service::Status::NotInstalled, vec!["Back to recovery jobs", "Enable background scheduling"]),
            (service::Status::Installed, vec!["Back to recovery jobs", "Disable background scheduling"]),
            (service::Status::NeedsRepair, vec!["Back to recovery jobs", "Repair background scheduling", "Disable background scheduling"]),
        ] {
            page.update_in(cx, |page, window, cx| page.pick_background_schedule(&status, window, cx));
            cx.run_until_parked();
            let menu = page.update_in(cx, |page, window, cx| page.postgres.picker.as_ref().unwrap().picker.read(cx).a11y_view(8, window));
            assert_eq!(menu.placeholder, "Background scheduling");
            assert_eq!(menu.rows.iter().map(|(label, _)| label.as_str()).collect::<Vec<_>>(), expected);
            assert_eq!(menu.selected, Some(0));
        }
    }

    #[gpui::test]
    fn recovery_jobs_menu_creates_queues_and_reports_a_backup(cx: &mut gpui::TestAppContext) {
        if std::env::var_os("DATAFLECT_TEST_RECOVERY_SCHEDULE").is_none() {
            crate::test_sshd::skip_missing("native-recovery-schedule-fixture");
            return;
        }
        let _english = crate::i18n::LangGuard::set("en");
        assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some(), "use disposable recovery state");
        let files = tempfile::tempdir().unwrap();
        let source = files.path().join("operator.sqlite");
        let folder = files.path().join("backups");
        std::fs::create_dir(&folder).unwrap();
        rusqlite::Connection::open(&source).unwrap().execute_batch("CREATE TABLE inventory(sku TEXT); INSERT INTO inventory VALUES ('yüksük');").unwrap();

        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(660.), px(800.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        cx.run_until_parked();
        let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
            Some(Page::Database(page)) => page.clone(),
            _ => panic!("open Database Manager"),
        });
        let choose = |cx: &mut gpui::VisualTestContext, label: &str| {
            cx.simulate_input(label);
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
        };
        let menu = |cx: &mut gpui::VisualTestContext| {
            let bounds = cx.debug_bounds("postgres-probe").unwrap();
            cx.simulate_click(bounds.center(), gpui::Modifiers::none());
            cx.run_until_parked();
            choose(cx, "Recovery jobs");
        };
        let picker = |cx: &mut gpui::VisualTestContext| {
            page.update_in(cx, |page, window, cx| page.postgres.picker.as_ref().expect("recovery picker").picker.read(cx).a11y_view(12, window))
        };
        menu(cx);
        choose(cx, "New backup job");
        choose(cx, "Choose a SQLite database file");
        cx.simulate_path_selection(Some(vec![source.clone()]));
        cx.run_until_parked();
        cx.simulate_path_selection(Some(vec![folder.clone()]));
        cx.run_until_parked();
        choose(cx, "Weekly");
        assert!(picker(cx).rows.iter().any(|(label, detail)| label == "operator.sqlite" && detail.as_deref().is_some_and(|text| text.contains("Weekly"))));
        let store = jobs::Store::open_default().unwrap();
        let source = source.canonicalize().unwrap();
        let created = store
            .snapshot(jobs::now().unwrap())
            .unwrap()
            .jobs
            .into_iter()
            .find(|job| job.spec.source.sqlite_path() == Some(source.as_path()))
            .expect("newly created recovery job");
        let (identity, _) = recovery_jobs::sqlite_source_identity(&source).unwrap();
        assert_eq!(created.spec.source, jobs::Source::SQLiteBound { path: source.clone(), identity });

        choose(cx, "operator.sqlite");
        assert!(picker(cx).rows.iter().any(|(label, _)| label == "Reselect SQLite source…"));
        choose(cx, "Pause job");
        assert!(picker(cx).rows.iter().any(|(label, detail)| label == "operator.sqlite" && detail.as_deref().is_some_and(|text| text.contains("Paused"))));
        choose(cx, "operator.sqlite");
        choose(cx, "Resume job");
        choose(cx, "operator.sqlite");
        choose(cx, "Run backup now");
        cx.update(|_, app| {
            app.update_global::<Settings, _>(|settings, _| settings.database_enabled = false);
            recovery_runner::start(app);
        });
        cx.run_until_parked();
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
        cx.update(|_, app| app.update_global::<Settings, _>(|settings, _| settings.database_enabled = true));
        cx.run_until_parked();

        let mut archives = std::fs::read_dir(&folder).unwrap();
        let archive = archives.next().expect("published scheduled archive").unwrap().path();
        assert!(archives.next().is_none());
        let recovered = rusqlite::Connection::open_with_flags(&archive, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let sku: String = recovered.query_row("SELECT sku FROM inventory", [], |row| row.get(0)).unwrap();
        assert_eq!(sku, "yüksük");

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        menu(cx);
        choose(cx, "Recovery run history");
        assert!(picker(cx).rows.iter().any(|(label, _)| label == "Backup · Succeeded"));
        choose(cx, "Succeeded");
        let detail = picker(cx);
        assert_eq!(detail.placeholder, "Recovery run");
        assert!(detail.message.unwrap().contains(&file_label(&archive)));

        let now = jobs::now().unwrap();
        let snapshot = store.snapshot(now).unwrap();
        let job = snapshot.jobs.iter().find(|job| job.id == created.id).unwrap();
        let run = snapshot.job_runs(&job.id).next().unwrap();
        let legacy = jobs::JobSpec { source: jobs::Source::SQLite(source.clone()), enabled: false, ..job.spec.clone() };
        store.update(job, legacy, now).unwrap();
        std::fs::rename(&source, files.path().join("original.sqlite")).unwrap();
        rusqlite::Connection::open(&source).unwrap().execute_batch("CREATE TABLE inventory(sku TEXT);").unwrap();
        let (identity, _) = recovery_jobs::sqlite_source_identity(&source).unwrap();

        cx.simulate_keystrokes("escape");
        menu(cx);
        assert!(picker(cx).rows.iter().any(|(label, detail)| label == "operator.sqlite" && detail.as_deref().unwrap().contains("Follows file path")));
        choose(cx, "operator.sqlite");
        assert!(picker(cx).message.unwrap().contains("This job follows the file path."));
        choose(cx, "Reselect SQLite source");
        cx.simulate_path_selection(None);
        cx.run_until_parked();
        let unchanged = store.snapshot(jobs::now().unwrap()).unwrap();
        assert!(unchanged.jobs.iter().any(|job| job.id == created.id && job.spec.source == jobs::Source::SQLite(source.clone())));
        menu(cx);
        choose(cx, "operator.sqlite");
        choose(cx, "Reselect SQLite source");
        cx.simulate_path_selection(Some(vec![source.clone()]));
        cx.run_until_parked();
        let current = store.snapshot(jobs::now().unwrap()).unwrap();
        let rebound = current.jobs.iter().find(|job| job.id == created.id).unwrap();
        assert_eq!(rebound.spec.source, jobs::Source::SQLiteBound { path: source, identity });
        assert_eq!(rebound.spec.cadence, jobs::Cadence::Weekly);
        assert_eq!(rebound.spec.folder, job.spec.folder);
        assert!(!rebound.spec.enabled);
        assert_eq!(current.job_runs(&job.id).next().unwrap().id, run.id);
    }

    #[test]
    fn sqlite_job_source_is_rechecked_after_file_selection() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("selected.sqlite");
        let create = || rusqlite::Connection::open(&path).unwrap().execute_batch("CREATE TABLE inventory (id INTEGER)").unwrap();
        create();
        let source = bind_sqlite_source(&path).unwrap();
        verify_sqlite_source(&source).unwrap();
        std::fs::rename(&path, directory.path().join("original.sqlite")).unwrap();
        create();
        assert_eq!(verify_sqlite_source(&source).unwrap_err().kind(), io::ErrorKind::Interrupted);
        assert_ne!(source, bind_sqlite_source(&path).unwrap());
    }
}
