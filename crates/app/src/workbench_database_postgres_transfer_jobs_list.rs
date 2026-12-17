//! Find, review, and open locally saved transfer jobs from Database connections.

use super::super::transfer_journal::{JobRecord, JobTable, Pending, Store};
use super::{jobs_ui::JobList, recovery_jobs_ui::time_label, schema_compare::data::jobs, *};

#[derive(Clone)]
pub(super) struct Row {
    record: JobRecord,
    source: Option<String>,
    target: Option<String>,
    label: String,
    status: Status,
    can_open: bool,
}

#[derive(Clone, Copy)]
enum Status {
    InUse,
    Unavailable,
    Pending,
    Paused,
    Complete,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Self::InUse => t("Transfer record in use"),
            Self::Unavailable => t("Transfer status unavailable"),
            Self::Pending => t("Transfer needs verification"),
            Self::Paused => t("Transfer job paused"),
            Self::Complete => t("Transfer job complete"),
        }
    }

    fn can_change(self) -> bool {
        !matches!(self, Self::InUse | Self::Unavailable)
    }
}

impl Row {
    pub(super) fn load(profiles: &[Profile]) -> std::io::Result<Vec<Self>> {
        let store = Store::open_default()?;
        Ok(store.jobs()?.into_iter().map(|record| Self::new(&store, record, profiles)).collect())
    }

    fn new(store: &Store, record: JobRecord, profiles: &[Profile]) -> Self {
        let (source, target, label) = if let Some(metadata) = &record.job.spec.metadata {
            let source = table_label(&metadata.source, profiles);
            let target = table_label(&metadata.target, profiles);
            let label = format!("{source} → {target}");
            (Some(source), Some(target), label)
        } else {
            let label = tf("Previous transfer job · {}", &[&&record.job.spec.scope[..12]]);
            (None, None, label)
        };
        let can_open = jobs::locate(&record.job, profiles).is_some();
        let status = match store.job_is_running(&record.job.spec.scope) {
            Ok(true) => Status::InUse,
            Err(_) => Status::Unavailable,
            Ok(false) if record.job.completed == record.job.spec.groups.len() => Status::Complete,
            Ok(false) if record.pending.as_ref().is_some_and(Pending::is_job) => Status::Pending,
            Ok(false) => Status::Paused,
        };
        Self { record, source, target, label, status, can_open }
    }

    fn progress(&self) -> String {
        tf("{} of {} groups confirmed", &[&self.record.job.completed, &self.record.job.spec.groups.len()])
    }

    fn timing(&self) -> [String; 2] {
        let job = &self.record.job;
        [
            job.last_attempt_at.map_or_else(|| t("No transfer attempt time recorded.").to_owned(), |time| tf("Last transfer attempt {}", &[&time_label(time)])),
            job.last_success_at
                .map_or_else(|| t("No confirmed transfer time recorded.").to_owned(), |time| tf("Last confirmed transfer {}", &[&time_label(time)])),
        ]
    }

    pub(super) fn overview_item(&self) -> PickItem {
        let [attempt, success] = self.timing();
        let details = [self.status.label().to_owned(), self.progress(), attempt, success].join(" · ");
        pick_item(&tf("Transfer · {}", &[&self.label]), Some(details))
    }
}

fn table_label(table: &JobTable, profiles: &[Profile]) -> String {
    let profile = profiles.iter().find(|profile| profile.id() == table.profile_id);
    let profile = profile.map_or_else(|| t("Saved connection unavailable").to_owned(), |profile| display_text(&profile.name));
    format!("{profile} · {}.{}", display_text(&table.schema), display_text(&table.table))
}

#[derive(Clone, Copy)]
enum Action {
    Open,
    Remove,
    Back,
}

impl DatabasePage {
    pub(super) fn open_transfer_jobs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.transfer_job_list_available(cx) {
            return;
        }
        self.dismiss_postgres_picker(window, cx);
        let (work, _) = self.postgres.start_work(WorkKind::ReadingTransferJobs);
        let load = cx.background_spawn(async {
            let profiles = profiles::Store::open_default().and_then(|profiles| profiles.load()).unwrap_or_default();
            Row::load(&profiles)
        });
        cx.spawn_in(window, async move |this, cx| {
            let loaded = load.await;
            this.update_in(cx, |page, window, cx| {
                if page.postgres.finish_work(work) && page.transfer_job_list_available(cx) {
                    match loaded {
                        Ok(rows) => page.pick_transfer_jobs(rows, None, window, cx),
                        Err(_) => page.pick_transfer_jobs(Vec::new(), Some(t("Could not read saved transfer jobs.")), window, cx),
                    }
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn transfer_job_list_available(&self, cx: &App) -> bool {
        !self.busy
            && !self.choosing_file
            && self.query_cancel.is_none()
            && self.sqlite_recovery_work.is_none()
            && !self.sqlite_edit_navigation_blocked()
            && !self.sqlite_import_blocks_navigation()
            && !self.postgres.running()
            && !self.postgres.navigation_blocked()
            && cx.global::<Settings>().database_enabled
    }

    fn pick_transfer_jobs(&mut self, rows: Vec<Row>, error: Option<&'static str>, window: &mut Window, cx: &mut Context<Self>) {
        let mut items: Vec<_> = rows.iter().map(|row| pick_item(&row.label, Some(format!("{} · {}", row.status.label(), row.progress())))).collect();
        items.push(pick_item(t("Refresh transfer jobs"), None));
        let picker = cx.new(|cx| {
            let picker = Picker::new(vec![Source::List { prefix: "", items }], t("Transfer jobs"), "", None, cx).with_stacked_details();
            if let Some(message) = error.or_else(|| rows.is_empty().then(|| t("No saved transfer jobs."))) { picker.with_message(message) } else { picker }
        });
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                if let Pick::Item { source: 0, index } = pick {
                    if let Some(row) = rows.get(index) {
                        page.pick_transfer_job_details(row.clone(), JobList::ByType, window, cx);
                    } else if index == rows.len() {
                        page.open_transfer_jobs(window, cx);
                    }
                }
            },
            window,
            cx,
        );
    }

    pub(super) fn pick_transfer_job_details(&mut self, row: Row, list: JobList, window: &mut Window, cx: &mut Context<Self>) {
        let mut actions = Vec::with_capacity(3);
        if row.can_open && row.status.can_change() {
            actions.push((Action::Open, t("Open saved transfer")));
        }
        if row.status.can_change() {
            actions.push((Action::Remove, t("Review job removal…")));
        }
        actions.push((
            Action::Back,
            match list {
                JobList::ByType => t("Back to transfer jobs"),
                JobList::Overview => t("Back to database jobs"),
            },
        ));
        let items = actions.iter().map(|(_, label)| pick_item(label, None)).collect();
        let mut lines = Vec::with_capacity(5);
        if let (Some(source), Some(target)) = (&row.source, &row.target) {
            lines.push(tf("Source table · {}", &[source]));
            lines.push(tf("Target table · {}", &[target]));
        } else {
            lines.push(row.label.clone());
        }
        lines.push(format!("{} · {}", row.status.label(), row.progress()));
        lines.extend(row.timing());
        if !row.can_open {
            let message = if row.record.job.spec.metadata.is_none() {
                t("Compare the original tables to reopen this older transfer job.")
            } else {
                t("The saved connections no longer match this transfer job.")
            };
            lines.push(message.to_owned());
        }
        let message = lines.join("\n");
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Transfer job details"), "", None, cx).with_message(message));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                let Pick::Item { source: 0, index } = pick else { return };
                match actions.get(index).map(|(action, _)| *action) {
                    Some(Action::Open) => {
                        page.dismiss_postgres_picker(window, cx);
                        page.open_saved_transfer_job(row.record.job.clone(), window, cx);
                    }
                    Some(Action::Remove) => page.confirm_transfer_job_removal(row.clone(), list, window, cx),
                    Some(Action::Back) => page.return_to_transfer_jobs(list, window, cx),
                    None => {}
                }
            },
            window,
            cx,
        );
    }

    fn confirm_transfer_job_removal(&mut self, row: Row, list: JobList, window: &mut Window, cx: &mut Context<Self>) {
        let items = vec![pick_item(t("Keep transfer job"), None), pick_item(t("Remove transfer record"), None)];
        let message = format!("{}\n{}", row.label, t("Remove the saved record after checking the target. Confirmed changes stay in the database."));
        let picker = cx.new(|cx| {
            Picker::new(vec![Source::List { prefix: "", items }], t("Discard transfer job?"), "", Some(Pick::Item { source: 0, index: 0 }), cx)
                .with_message(message)
        });
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| match pick {
                Pick::Item { source: 0, index: 0 } => page.pick_transfer_job_details(row.clone(), list, window, cx),
                Pick::Item { source: 0, index: 1 } => page.remove_transfer_job_record(row.record.clone(), list, window, cx),
                _ => {}
            },
            window,
            cx,
        );
    }

    fn return_to_transfer_jobs(&mut self, list: JobList, window: &mut Window, cx: &mut Context<Self>) {
        match list {
            JobList::ByType => self.open_transfer_jobs(window, cx),
            JobList::Overview => self.open_database_jobs(window, cx),
        }
    }

    fn remove_transfer_job_record(&mut self, record: JobRecord, list: JobList, window: &mut Window, cx: &mut Context<Self>) {
        if !self.transfer_job_list_available(cx) {
            return;
        }
        self.dismiss_postgres_picker(window, cx);
        let (work, _) = self.postgres.start_work(WorkKind::RemovingTransferJobRecord);
        let remove = cx.background_spawn(async move {
            let store = Store::open_default()?;
            match record.pending.filter(Pending::is_job) {
                Some(pending) => store.abandon_job(&record.job, &pending),
                None => store.discard_job(&record.job),
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = remove.await;
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(work) || !page.transfer_job_list_available(cx) {
                    return;
                }
                if result.is_ok() {
                    page.return_to_transfer_jobs(list, window, cx);
                } else {
                    page.pick_transfer_jobs(Vec::new(), Some(t("The transfer record changed or is in use. Refresh the list.")), window, cx);
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn native_transfer_jobs_distinguish_empty_from_read_failure(cx: &mut gpui::TestAppContext) {
        let _language = crate::i18n::LangGuard::set("en");
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        cx.run_until_parked();
        let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
            Some(Page::Database(page)) => page.clone(),
            _ => panic!("Database Manager did not open"),
        });
        for (error, expected) in [(None, "No saved transfer jobs."), (Some("Could not read saved transfer jobs."), "Could not read saved transfer jobs.")] {
            page.update_in(cx, |page, window, cx| page.pick_transfer_jobs(Vec::new(), error, window, cx));
            cx.run_until_parked();
            let picker =
                page.update_in(cx, |page, window, cx| page.postgres.picker.as_ref().expect("transfer jobs picker").picker.read(cx).a11y_view(10, window));
            assert_eq!(picker.placeholder, "Transfer jobs");
            assert_eq!(picker.message.as_deref(), Some(expected));
            assert_eq!(picker.rows.len(), 1);
            assert_eq!(picker.rows[0].0, "Refresh transfer jobs");
            cx.simulate_keystrokes("escape");
            cx.run_until_parked();
            assert!(page.read_with(cx, |page, _| page.postgres.picker.is_none()));
        }
    }
}
