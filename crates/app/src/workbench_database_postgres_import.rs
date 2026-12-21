//! Review a bounded file import, then apply its exact contents in one server transaction.

use std::collections::BTreeMap;

use gpui::{EntityId, ScrollHandle};

use super::super::import_ui::{Field, Form};
use super::workspace::Session;
use super::*;
use driver::{CaptureError, ImportApplyError, ImportConnection, ImportError, ImportInspection, ImportIssue, ImportIssueCode, ImportMapping, ImportReview};
use driver::{RemoteRelation, SourceFile, WriteEnvironment};

#[path = "workbench_database_postgres_import_ui.rs"]
mod ui_view;

#[path = "workbench_database_postgres_sqlite_transfer.rs"]
mod sqlite_transfer;

#[derive(Clone, PartialEq, Eq)]
struct Target {
    owner: (EntityId, u64),
    profile: Profile,
    environment: WriteEnvironment,
    relation: RemoteRelation,
}

impl Target {
    fn eligible(session: &Session) -> Option<(&Profile, &RemoteRelation)> {
        if !session.data_active() || session.data.preview.is_none() || session.has_pending_edits() || session.data.edit.outcome_unknown {
            return None;
        }
        let profile = session.profile.as_ref()?;
        if !profile.environment.allows_reviewed_writes() || session.endpoint != profile.endpoint || session.ca != profile.ca {
            return None;
        }
        Some((profile, session.data.selected.as_ref().filter(|relation| relation.kind == "table")?))
    }

    fn from_session(session: &Session) -> Option<Self> {
        let (profile, relation) = Self::eligible(session)?;
        // SQL Server imports under the same exact policy rule as its other writes.
        let (profile, environment) = edit::sql_write_profile(profile)?;
        Some(Self { owner: session.data_identity(), profile, environment, relation: relation.clone() })
    }

    fn connection<'a>(&'a self, password: &'a str) -> ImportConnection<'a> {
        ImportConnection { endpoint: &self.profile.endpoint, password, ca: self.profile.ca.as_deref(), environment: self.environment }
    }

    fn engine(&self) -> Engine {
        self.profile.endpoint.engine
    }

    /// A SQL Server inspection and preview are gated in the app by the current machine policy, as its SQL write and
    /// migration reviews are; the driver reads the policy again before it connects. The apply is gated by
    /// `with_current_sql_write_profile`.
    fn review_denied(&self) -> bool {
        self.engine() == Engine::SqlServer && !profiles::Store::open_default().is_ok_and(|store| store.allows_sql_write(&self.profile))
    }

    fn relation_label(&self) -> String {
        format!("{}.{}", display_text(&self.relation.schema), display_text(&self.relation.name))
    }

    fn matches(&self, session: &Session) -> bool {
        session.data_active()
            && session.data_identity() == self.owner
            && session.profile.as_ref() == Some(&self.profile)
            && session.data.selected.as_ref() == Some(&self.relation)
    }
}

pub(super) struct Flow {
    id: u64,
    target: Target,
    file: SourceFile,
    form: Form,
    source_types: Option<BTreeMap<String, String>>,
    phase: Phase,
}

enum Phase {
    Mapping,
    Reviewed(Box<ImportReview>),
    Applying,
    Unknown,
}

impl Flow {
    fn new(
        id: u64,
        target: Target,
        file: SourceFile,
        inspection: ImportInspection,
        source_types: Option<BTreeMap<String, String>>,
        cx: &mut Context<DatabasePage>,
    ) -> Self {
        let fields =
            inspection.target_fields.into_iter().map(|field| Field { name: field.name, data_type: field.data_type, required: field.required }).collect();
        let form = Form::new(inspection.source_fields, fields, file.snapshot_types().cloned(), cx);
        Self { id, target, file, form, source_types, phase: Phase::Mapping }
    }

    pub(super) fn outcome_unknown(&self) -> bool {
        matches!(self.phase, Phase::Unknown)
    }

    fn selected_mapping(&self) -> Vec<ImportMapping> {
        self.form.selected().map(|(source, target)| ImportMapping { source: source.to_owned(), target: target.to_owned() }).collect()
    }
}

impl DatabasePage {
    pub(in crate::workbench::database_glue) fn postgres_import_eligible(&self) -> bool {
        self.postgres
            .session
            .as_ref()
            .and_then(Target::eligible)
            .is_some_and(|(profile, _)| self.postgres.policy.allows_sql_write(&profile.endpoint, profile.environment))
    }

    pub(in crate::workbench::database_glue) fn can_start_postgres_import(&self, cx: &App) -> bool {
        self.document_switch_allowed(cx) && !self.postgres.comparison_open() && self.postgres_import_eligible()
    }

    pub(in crate::workbench::database_glue) fn offer_postgres_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.choose_import_source(false, window, cx);
    }

    pub(in crate::workbench::database_glue) fn can_start_sqlite_transfer(&self, cx: &App) -> bool {
        self.can_start_postgres_import(cx) && self.postgres.session.as_ref().is_some_and(|session| session.endpoint.engine == Engine::Postgres)
    }

    pub(in crate::workbench::database_glue) fn offer_sqlite_transfer(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.can_start_sqlite_transfer(cx) {
            self.choose_import_source(true, window, cx);
        }
    }

    fn choose_import_source(&mut self, sqlite: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_start_postgres_import(cx) {
            return;
        }
        let Some(target) = self.postgres.session.as_ref().and_then(Target::from_session) else { return };
        self.choosing_file = true;
        self.postgres.notice = None;
        let reply = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(if sqlite { t("Choose a source SQLite database…") } else { t("Choose a CSV or JSON Lines file…") }.into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let reply = reply.await;
            this.update_in(cx, |page, window, cx| {
                page.choosing_file = false;
                if page.can_start_postgres_import(cx) && page.postgres.session.as_ref().is_some_and(|session| target.matches(session)) {
                    window.focus(&page.toolbar_focus[ToolbarAction::ExportRemote as usize]);
                    match reply {
                        Ok(Ok(Some(paths))) => {
                            if let Some(path) = paths.into_iter().next() {
                                if sqlite {
                                    page.list_transfer_tables(target, path, window, cx);
                                } else {
                                    page.inspect_postgres_import(target, path, window, cx);
                                }
                            }
                        }
                        Ok(Err(_)) => page.postgres.notice = Some(capture_notice(CaptureError::Unavailable)),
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

    fn inspect_postgres_import(&mut self, target: Target, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.inspect_import_source(target, move |token| Ok((SourceFile::capture(&path, token).map_err(capture_notice)?, None)), window, cx);
    }

    fn inspect_import_source(
        &mut self,
        target: Target,
        capture: impl FnOnce(&QueryCancellation) -> Result<(SourceFile, Option<BTreeMap<String, String>>), Notice> + Send + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.postgres.session.as_ref().filter(|session| target.matches(session)) else { return };
        let password = session.password.clone();
        let inspected = target.clone();
        let (id, token) = self.postgres.start_work(WorkKind::InspectingImport);
        let task = cx.background_spawn(async move {
            let (file, source_types) = capture(&token)?;
            if inspected.review_denied() {
                return Err(Notice::Failed(driver::ProbeError::PolicyDenied));
            }
            let inspection = driver::inspect_import(inspected.connection(&password), &inspected.relation, &file, &token)
                .map_err(|error| source_import_notice(inspected.engine(), &file, error))?;
            Ok::<_, Notice>((file, inspection, source_types))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(id) {
                    return;
                }
                if !page.postgres.session.as_ref().is_some_and(|session| target.matches(session)) || !cx.global::<Settings>().database_enabled {
                    cx.notify();
                    return;
                }
                match result {
                    Ok((file, inspection, source_types)) => {
                        let flow = Flow::new(id, target, file, inspection, source_types, cx);
                        window.focus(&flow.form.scroll_focus);
                        page.postgres.import = Some(flow);
                    }
                    Err(notice) => page.postgres.notice = Some(notice),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn import_available(&self, cx: &App) -> bool {
        !self.postgres.running() && self.postgres.picker.is_none() && !self.choosing_file && cx.global::<Settings>().database_enabled
    }

    fn edit_import_mapping(&mut self, id: u64, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.import_available(cx) {
            return;
        }
        let Some(flow) = self.postgres.import.as_ref().filter(|flow| flow.id == id && matches!(flow.phase, Phase::Mapping)) else {
            return;
        };
        let Some((picker, options)) = flow.form.destination_picker(index, cx) else { return };
        let focus = flow.form.mapping_buttons[index].clone();
        self.set_postgres_picker_with_focus(
            picker,
            Some(focus.clone()),
            move |page, _, pick, window, cx| {
                let Pick::Item { index: selected, .. } = pick else { return };
                let Some(chosen) = options.get(selected) else { return };
                page.dismiss_postgres_picker(window, cx);
                if page.import_available(cx)
                    && let Some(flow) = page.postgres.import.as_mut().filter(|flow| flow.id == id && matches!(flow.phase, Phase::Mapping))
                {
                    flow.form.mapping[index] = *chosen;
                    window.focus(&focus);
                    cx.notify();
                }
            },
            window,
            cx,
        );
    }

    fn review_postgres_import(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if !self.import_available(cx) {
            return;
        }
        let Some(flow) = self.postgres.import.as_ref().filter(|flow| flow.id == id && matches!(flow.phase, Phase::Mapping) && flow.form.can_review()) else {
            return;
        };
        let Some(session) = self.postgres.session.as_ref().filter(|session| flow.target.matches(session)) else { return };
        let (target, file, mapping, password) = (flow.target.clone(), flow.file.clone(), flow.selected_mapping(), session.password.clone());
        let (work, token) = self.postgres.start_work(WorkKind::ReviewingImport);
        let task = cx.background_spawn(async move {
            if target.review_denied() {
                return Err(ImportError::Driver(driver::ProbeError::PolicyDenied));
            }
            driver::preview_import(target.connection(&password), &target.relation, &file, &mapping, &token)
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(work) {
                    return;
                }
                if let Some(flow) = page.postgres.import.as_mut().filter(|flow| flow.id == id) {
                    match result {
                        Ok(review) => {
                            flow.phase = Phase::Reviewed(Box::new(review));
                            flow.form.scroll = ScrollHandle::new();
                            window.focus(&flow.form.scroll_focus);
                        }
                        Err(error) => page.postgres.notice = Some(source_import_notice(flow.target.engine(), &flow.file, error)),
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn confirm_postgres_import(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if !self.import_available(cx) {
            return;
        }
        let Some(flow) = self.postgres.import.as_ref().filter(|flow| flow.id == id) else { return };
        let Phase::Reviewed(review) = &flow.phase else { return };
        if !self.postgres.policy.allows_sql_write(&flow.target.profile.endpoint, flow.target.profile.environment) {
            self.postgres.notice = Some(Notice::Failed(driver::ProbeError::PolicyDenied));
            cx.notify();
            return;
        }
        if review.already_matches() {
            return;
        }
        let message = tf(
            "Import {} rows into {} on {} ({})?",
            &[&review.rows(), &flow.target.relation_label(), &display_text(&flow.target.profile.name), &flow.target.profile.environment.label()],
        );
        let focus = flow.form.next.clone();
        let items = vec![pick_item(t("Cancel"), None), pick_item(t("Import reviewed rows"), None)];
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Confirm import"), "", None, cx).with_message(message));
        self.set_postgres_picker_with_focus(
            picker,
            Some(focus.clone()),
            move |page, _, pick, window, cx| {
                page.dismiss_postgres_picker(window, cx);
                window.focus(&focus);
                if matches!(pick, Pick::Item { index: 1, .. }) {
                    page.commit_postgres_import(id, window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn commit_postgres_import(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if !self.import_available(cx) {
            return;
        }
        let Some(flow) = self.postgres.import.as_mut().filter(|flow| flow.id == id && matches!(flow.phase, Phase::Reviewed(_))) else { return };
        let Some(session) = self.postgres.session.as_ref().filter(|session| flow.target.matches(session)) else { return };
        let Phase::Reviewed(review) = std::mem::replace(&mut flow.phase, Phase::Applying) else { return };
        let (target, password, browse) = (flow.target.clone(), session.password.clone(), session.data.browse.request.clone());
        let (work, token) = self.postgres.start_work(WorkKind::ApplyingImport);
        let task = cx.background_spawn(async move {
            let result = edit::audit_approved_write(
                audit::Operation::Import,
                &target.profile,
                || {
                    profiles::Store::open_default().and_then(|store| {
                        store.with_current_sql_write_profile(&target.profile, || driver::apply_import(target.connection(&password), &review, &token))
                    })
                },
                |result| match result {
                    Ok(_) => audit::Outcome::Applied,
                    Err(ImportApplyError::NotStarted(ImportError::Driver(error))) => edit::audit_not_started(error),
                    Err(ImportApplyError::NotStarted(_)) => audit::Outcome::NotStarted,
                    Err(ImportApplyError::Rejected(_)) => audit::Outcome::Rejected,
                    Err(ImportApplyError::OutcomeUnknown) => audit::Outcome::Unknown,
                },
            );
            let refresh = matches!(result, Ok(Ok(_)))
                .then(|| driver::browse_object_ordered(target.profile.endpoint, password, target.profile.ca.as_deref(), &target.relation, &browse, &token));
            (review, result, refresh)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (review, result, refresh) = task.await;
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(work) {
                    return;
                }
                let Some(flow) = page.postgres.import.as_mut().filter(|flow| flow.id == id) else { return };
                let Some(session) = page.postgres.session.as_mut().filter(|session| flow.target.matches(session)) else { return };
                page.postgres.notice = Some(match result {
                    Ok(Ok(rows)) => {
                        let copied = flow.file.is_sqlite_snapshot();
                        page.postgres.import = None;
                        let refreshed = matches!(refresh, Some(Ok(_)));
                        if let Some(Ok((preview, time_order))) = refresh {
                            session.set_preview(preview);
                            session.data.browse.request.time_order = time_order;
                            window.focus(&page.toolbar_focus[ToolbarAction::ExportRemote as usize]);
                        }
                        if copied {
                            let result = tn("Verified {} row in the destination table.", "Verified {} rows in the destination table.", rows, &[]);
                            Notice::Imported(if refreshed { result } else { format!("{} {}", result, t("Refresh data to see the result.")) })
                        } else if refreshed {
                            Notice::Imported(tn("Imported {} row.", "Imported {} rows.", rows, &[]))
                        } else {
                            Notice::Imported(tn(
                                "Imported {} row. Refresh data to see the result.",
                                "Imported {} rows. Refresh data to see the result.",
                                rows,
                                &[],
                            ))
                        }
                    }
                    Ok(Err(ImportApplyError::NotStarted(error))) => {
                        flow.phase = Phase::Reviewed(review);
                        import_notice(flow.target.engine(), error)
                    }
                    Ok(Err(ImportApplyError::Rejected(issue))) => {
                        flow.phase = Phase::Mapping;
                        source_import_notice(flow.target.engine(), &flow.file, ImportError::Issue(issue))
                    }
                    Ok(Err(ImportApplyError::OutcomeUnknown)) => {
                        flow.phase = Phase::Unknown;
                        issue_notice(flow.target.engine(), ImportIssue { code: ImportIssueCode::CommitUnconfirmed, row: None, field: None })
                    }
                    Err(error) => {
                        flow.phase = Phase::Reviewed(review);
                        profile_write_error(error.as_ref())
                    }
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}

fn capture_notice(error: CaptureError) -> Notice {
    if error == CaptureError::Cancelled { Notice::Failed(driver::ProbeError::Cancelled) } else { Notice::ImportIssue(error.label().to_owned()) }
}

fn source_import_notice(engine: Engine, file: &SourceFile, error: ImportError) -> Notice {
    if file.is_sqlite_snapshot()
        && let ImportError::Issue(issue) = &error
    {
        match issue.code {
            ImportIssueCode::InvalidMapping => {
                return Notice::ImportIssue(t("Map each SQLite column to a different PostgreSQL column of the matching type.").to_owned());
            }
            ImportIssueCode::Conflict if issue.row.is_none() => {
                return Notice::ImportIssue(t("The destination contains different rows. Choose an empty table or a table matching the source.").to_owned());
            }
            _ => {}
        }
    }
    import_notice(engine, error)
}

fn import_notice(engine: Engine, error: ImportError) -> Notice {
    match error {
        ImportError::Driver(error) => Notice::Failed(error),
        ImportError::Issue(issue) => issue_notice(engine, issue),
        ImportError::SnapshotColumnType { name, expected, actual } => Notice::ImportIssue(tf(
            "Column {} requires {} in PostgreSQL. The destination type is {}.",
            &[&display_text(&name), &expected, &display_text(&actual)],
        )),
    }
}

fn issue_notice(engine: Engine, issue: ImportIssue) -> Notice {
    let label = match issue.code {
        // SQL Server refuses a table its write proof rejects as unavailable, so name what that proof requires.
        ImportIssueCode::TargetUnavailable if engine == Engine::SqlServer => t(
            "SQL Server cannot import into this table now. Check that the login may insert into it and the table is not locked, and that it has a primary key, no triggers or foreign keys, and a NULL, default or generated value for every column the file does not fill.",
        ),
        ImportIssueCode::InvalidRequest => t("The import request is invalid. Choose the file and destination again."),
        ImportIssueCode::InvalidDocument => t("The import file could not be parsed. Check its headers and row format."),
        ImportIssueCode::InvalidMapping => t("Check the source and destination column mapping."),
        ImportIssueCode::TargetUnavailable => t("The destination cannot accept this import. Check the table and permissions."),
        ImportIssueCode::InvalidValue => t("A value is incompatible with its destination column."),
        ImportIssueCode::MissingRequired => t("A required destination column is missing a value."),
        ImportIssueCode::ReviewChanged => t("The destination changed after review. Review the import again."),
        ImportIssueCode::Conflict => t("The destination rejected a row. The import was rolled back."),
        ImportIssueCode::Limit => t("The import exceeds the supported file, row, or field limit."),
        ImportIssueCode::Cancelled => return Notice::Failed(driver::ProbeError::Cancelled),
        ImportIssueCode::CommitUnconfirmed => t("The import outcome is unconfirmed. Verify the target rows before retrying."),
        ImportIssueCode::Failed => t("The database could not complete the import."),
    };
    Notice::ImportIssue(super::super::import_ui::diagnostic(label, issue.row, issue.field))
}

#[cfg(test)]
#[path = "workbench_database_postgres_import_tests.rs"]
mod tests;
