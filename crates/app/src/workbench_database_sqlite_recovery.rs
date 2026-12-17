//! Native SQLite backup and restore into a new file.

use database::SqliteRecoveryError;

use super::recovery_jobs_store as jobs;
use super::*;

#[derive(Clone, Copy)]
enum Operation {
    Backup,
    Restore,
}

#[derive(Clone)]
struct RecoverySource {
    path: PathBuf,
    identity: SqliteFileIdentity,
}

pub(super) struct Work {
    operation: Operation,
    pub(super) cancellation: QueryCancellation,
}

impl Work {
    pub(super) fn label(&self) -> &'static str {
        if self.cancellation.is_cancelled() {
            return t("Cancelling recovery operation…");
        }
        match self.operation {
            Operation::Backup => t("Creating and verifying SQLite backup…"),
            Operation::Restore => t("Restoring and verifying SQLite database…"),
        }
    }
}

impl DatabasePage {
    fn can_start_sqlite_recovery(&self, cx: &App) -> bool {
        !self.busy
            && !self.choosing_file
            && !self.postgres.connected()
            && !self.postgres.running()
            && !self.sqlite_edit_navigation_blocked()
            && !self.sqlite_import_blocks_navigation()
            && cx.global::<Settings>().database_enabled
    }

    pub(super) fn open_sqlite_recovery(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_start_sqlite_recovery(cx) {
            return;
        }
        let source = self.catalog.as_ref().map(|catalog| RecoverySource { path: catalog.path.clone(), identity: catalog.identity.clone() });
        let mut actions = vec![(Operation::Restore, t("Restore a SQLite backup…"), Some(t("Create a new database file").to_owned()))];
        if let Some(source) = &source {
            actions.insert(0, (Operation::Backup, t("Back up the open SQLite database…"), Some(file_label(&source.path))));
        }
        let items = actions.iter().map(|(_, label, detail)| PickItem { label: (*label).into(), detail: detail.clone().map(Into::into), keys: None }).collect();
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("SQLite backup and restore"), "", None, cx));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                let Pick::Item { source: 0, index } = pick else { return };
                let Some(&(operation, _, _)) = actions.get(index) else { return };
                page.dismiss_postgres_picker(window, cx);
                match operation {
                    Operation::Backup => {
                        if let Some(source) = source
                            .as_ref()
                            .filter(|source| page.catalog.as_ref().is_some_and(|catalog| catalog.path == source.path && catalog.identity == source.identity))
                        {
                            page.choose_sqlite_recovery_destination(operation, source.clone(), window, cx);
                        }
                    }
                    Operation::Restore => page.choose_sqlite_restore_source(window, cx),
                }
            },
            window,
            cx,
        );
    }

    fn choose_sqlite_restore_source(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_start_sqlite_recovery(cx) {
            return;
        }
        self.choosing_file = true;
        let response = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(t("Choose a SQLite backup…").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let response = match response.await {
                Ok(Ok(Some(paths))) => match paths.into_iter().next() {
                    Some(path) => cx
                        .background_executor()
                        .spawn(async move { SqliteFileIdentity::read(&path).map(|identity| Some(RecoverySource { path, identity })) })
                        .await
                        .map_err(|_| t("Choose a valid SQLite database file.").to_owned()),
                    None => Ok(None),
                },
                Ok(Err(error)) => Err(error.to_string()),
                _ => Ok(None),
            };
            this.update_in(cx, |page, window, cx| {
                page.choosing_file = false;
                match response {
                    Ok(Some(source)) => page.choose_sqlite_recovery_destination(Operation::Restore, source, window, cx),
                    Err(error) => page.error = Some(error),
                    Ok(None) => {}
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn choose_sqlite_recovery_destination(&mut self, operation: Operation, source: RecoverySource, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_start_sqlite_recovery(cx) {
            return;
        }
        let name = match operation {
            Operation::Backup => "backup.sqlite",
            Operation::Restore => "restored.sqlite",
        };
        self.choosing_file = true;
        let response = cx.prompt_for_new_path(source.path.parent().unwrap_or_else(|| Path::new(".")), Some(name));
        cx.spawn_in(window, async move |this, cx| {
            let response = response.await;
            this.update_in(cx, |page, window, cx| {
                page.choosing_file = false;
                window.focus(&page.toolbar_focus[ToolbarAction::ProbePostgres as usize]);
                match response {
                    Ok(Ok(Some(mut destination))) if page.can_start_sqlite_recovery(cx) => {
                        if destination.extension().is_none() {
                            destination.set_extension("sqlite");
                        }
                        page.run_sqlite_recovery(operation, source, destination, window, cx);
                    }
                    Ok(Err(error)) => page.error = Some(error.to_string()),
                    _ => {}
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn run_sqlite_recovery(&mut self, operation: Operation, source: RecoverySource, destination: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.busy = true;
        self.error = None;
        self.info = None;
        let cancellation = QueryCancellation::default();
        self.sqlite_recovery_work = Some(Work { operation, cancellation: cancellation.clone() });
        let name = file_label(&destination);
        let task = cx.background_spawn(async move {
            let kind = match operation {
                Operation::Backup => jobs::Operation::Backup,
                Operation::Restore => jobs::Operation::Restore,
            };
            recovery_jobs::manual(
                jobs::RunSource::SQLite,
                kind,
                || database::sqlite_recovery_copy_from_identity(&source.path, &destination, &cancellation, &source.identity),
                |result| match result {
                    Ok(()) => jobs::Outcome::Succeeded,
                    Err(SqliteRecoveryError::Cancelled) => jobs::Outcome::Cancelled,
                    Err(_) => jobs::Outcome::Failed,
                },
            )
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |page, _, cx| {
                page.busy = false;
                page.sqlite_recovery_work = None;
                match result {
                    Ok(Ok(())) => {
                        page.info = Some(match operation {
                            Operation::Backup => tf("Verified SQLite backup saved to {}.", &[&name]),
                            Operation::Restore => tf("Restored and verified SQLite database saved to {}.", &[&name]),
                        });
                    }
                    Ok(Err(SqliteRecoveryError::Cancelled)) => page.info = Some(t("SQLite recovery operation cancelled.").into()),
                    Ok(Err(error)) => page.error = Some(recovery_error(&error).into()),
                    Err(error) => page.error = Some(recovery_jobs::error_label(&error).into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}

fn recovery_error(error: &SqliteRecoveryError) -> &'static str {
    match error {
        SqliteRecoveryError::Cancelled => t("SQLite recovery operation cancelled."),
        SqliteRecoveryError::TimedOut => t("SQLite recovery timed out. Choose a destination and try again."),
        SqliteRecoveryError::DestinationExists => t("The destination or a SQLite journal already exists. Choose a new filename."),
        SqliteRecoveryError::SourceInvalid => t("Choose a valid SQLite database file."),
        SqliteRecoveryError::SourceChanged => t("The SQLite recovery source changed. Reopen the database or select the backup again."),
        SqliteRecoveryError::VerificationFailed => t("The SQLite copy failed integrity or foreign key verification."),
        SqliteRecoveryError::Io(_) => t("Could not read the source or save the SQLite copy. Check file access and available space."),
        SqliteRecoveryError::Sqlite(_) => t("SQLite could not copy or verify the database. Check the source file."),
    }
}
