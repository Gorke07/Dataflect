//! Inspect, map and review an immutable file before inserting rows into SQLite.

use std::sync::Arc;

use database::{
    ExportFormat, ImportDocument, ImportParseError, ImportParseErrorKind, InspectablePreview, SqliteImportError, SqliteImportInspection, SqliteImportMapping,
    SqliteImportReview, sqlite_import_apply, sqlite_import_inspect_from_identity, sqlite_import_preview,
};
use gpui::ScrollHandle;

use super::import_file::{CaptureError, CapturedFile};
use super::import_ui::{self, Action, Field, Form, Panel, Sample, Stage};
use super::*;

#[derive(Clone)]
struct Target {
    path: PathBuf,
    identity: SqliteFileIdentity,
    relation: Relation,
    tab: u64,
    catalog: u64,
}

impl Target {
    fn current(page: &DatabasePage) -> Option<Self> {
        let tab = page.tabs.active()?;
        let TabKind::Data(relation) = &tab.kind else { return None };
        if relation.kind != database::RelationKind::Table || tab.state.structure.visible() {
            return None;
        }
        let catalog = page.catalog.as_ref()?;
        Some(Self { path: catalog.path.clone(), identity: catalog.identity.clone(), relation: relation.clone(), tab: tab.id, catalog: page.catalog_revision })
    }

    fn matches(&self, page: &DatabasePage) -> bool {
        page.catalog_revision == self.catalog
            && page.tabs.active().is_some_and(|tab| tab.id == self.tab && matches!(&tab.kind, TabKind::Data(relation) if relation == &self.relation))
    }
}

pub(super) struct Flow {
    id: u64,
    target: Target,
    filename: Arc<str>,
    format: ExportFormat,
    inspection: Arc<SqliteImportInspection>,
    document: ImportDocument,
    form: Form,
    phase: Phase,
}

enum Phase {
    Mapping,
    Reviewed(Box<SqliteImportReview>),
    Applying,
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Inspect,
    Review,
    Apply,
}

pub(super) struct Work {
    operation: Operation,
    cancellation: QueryCancellation,
}

impl Work {
    pub(super) fn cancellable(&self) -> Option<&QueryCancellation> {
        (self.operation != Operation::Apply).then_some(&self.cancellation)
    }

    pub(super) fn label(&self) -> &'static str {
        if self.cancellation.is_cancelled() {
            return t("Cancelling import…");
        }
        match self.operation {
            Operation::Inspect => t("Reading import file and destination columns…"),
            Operation::Review => t("Validating import rows…"),
            Operation::Apply => t("Importing rows…"),
        }
    }
}

struct Prepared {
    filename: Arc<str>,
    format: ExportFormat,
    document: ImportDocument,
    inspection: SqliteImportInspection,
}

enum PreparationError {
    Capture(CaptureError),
    Parse(ImportParseError),
    Sqlite(SqliteImportError),
}

impl DatabasePage {
    pub(super) fn sqlite_import_blocks_navigation(&self) -> bool {
        self.sqlite_import.is_some() || self.sqlite_import_work.is_some()
    }

    pub(super) fn clear_inactive_sqlite_import(&mut self) {
        if let Some(token) = self.sqlite_import_work.as_ref().and_then(Work::cancellable) {
            token.cancel();
        }
        if self.sqlite_import.as_ref().is_some_and(|flow| !matches!(flow.phase, Phase::Applying | Phase::Unknown)) {
            self.inline_picker = None;
            self.sqlite_import = None;
        }
    }

    pub(super) fn can_start_sqlite_import(&self, cx: &App) -> bool {
        !self.postgres.connected()
            && !self.busy
            && !self.choosing_file
            && self.inline_picker.is_none()
            && self.sqlite_import.is_none()
            && !self.sqlite_edit_navigation_blocked()
            && cx.global::<Settings>().database_enabled
            && Target::current(self).is_some()
    }

    pub(super) fn offer_sqlite_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_start_sqlite_import(cx) {
            return;
        }
        let Some(target) = Target::current(self) else { return };
        self.error = None;
        self.info = None;
        self.choosing_file = true;
        let reply = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(t("Choose a CSV or JSON Lines file…").into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let reply = reply.await;
            this.update_in(cx, |page, window, cx| {
                page.choosing_file = false;
                if page.can_start_sqlite_import(cx) && target.matches(page) {
                    window.focus(&page.toolbar_focus[ToolbarAction::DataActions as usize]);
                    match reply {
                        Ok(Ok(Some(paths))) => {
                            if let Some(source) = paths.into_iter().next() {
                                page.inspect_sqlite_import(target, source, window, cx);
                            }
                        }
                        Ok(Err(_)) => page.set_sqlite_import_error(CaptureError::Unavailable.label().to_owned()),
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

    fn inspect_sqlite_import(&mut self, target: Target, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let inspected = target.clone();
        let id = self.next_result_revision;
        self.next_result_revision = self.next_result_revision.wrapping_add(1);
        self.run_sqlite_import_task(
            Operation::Inspect,
            move |token| {
                let file = CapturedFile::capture(&path, &token).map_err(PreparationError::Capture)?;
                let document = ImportDocument::parse(&file.contents, file.format, &token).map_err(PreparationError::Parse)?;
                let inspection =
                    sqlite_import_inspect_from_identity(&inspected.path, &inspected.relation, &token, &inspected.identity).map_err(PreparationError::Sqlite)?;
                Ok(Prepared { filename: file.name, format: file.format, document, inspection })
            },
            move |page, result, window, cx| {
                if !target.matches(page) || !cx.global::<Settings>().database_enabled {
                    return;
                }
                match result {
                    Ok(prepared) => {
                        let fields = prepared
                            .inspection
                            .target_fields
                            .iter()
                            .map(|field| Field { name: field.name.clone(), data_type: field.data_type.clone(), required: field.required })
                            .collect();
                        let form = Form::new(prepared.document.field_names().to_vec(), fields, None, cx);
                        window.focus(&form.scroll_focus);
                        page.sqlite_import = Some(Flow {
                            id,
                            target,
                            filename: prepared.filename,
                            format: prepared.format,
                            document: prepared.document,
                            inspection: Arc::new(prepared.inspection),
                            form,
                            phase: Phase::Mapping,
                        });
                    }
                    Err(error) => {
                        window.focus(&page.toolbar_focus[ToolbarAction::DataActions as usize]);
                        page.report_sqlite_import_preparation(error);
                    }
                }
            },
            window,
            cx,
        );
    }

    pub(super) fn render_sqlite_import(&self, flow: &Flow, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let phase = match &flow.phase {
            Phase::Mapping => Stage::Mapping,
            Phase::Reviewed(review) => Stage::Reviewed(Sample { rows: review.rows(), preview: review.preview() }),
            Phase::Applying => Stage::Applying,
            Phase::Unknown => Stage::Unknown,
        };
        let context = file_label(&flow.target.path);
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .when_some(self.inline_picker.as_ref(), |body, picker| body.child(div().m(px(8.)).max_w(px(480.)).child(picker.picker.clone())))
            .child(import_ui::render(
                Panel {
                    prefix: "sqlite",
                    id: flow.id,
                    form: &flow.form,
                    phase,
                    source_label: match flow.format {
                        ExportFormat::Csv => t("CSV file"),
                        ExportFormat::JsonLines => t("JSON Lines file"),
                    },
                    source_types: None,
                    already_matches: false,
                    filename: &flow.filename,
                    destination: &flow.target.relation.name,
                    context: &context,
                    available: self.sqlite_import_available(cx),
                    write_allowed: true,
                },
                Self::sqlite_import_action,
                p,
                cx,
            ))
    }

    fn sqlite_import_available(&self, cx: &App) -> bool {
        !self.busy && self.inline_picker.is_none() && !self.choosing_file && cx.global::<Settings>().database_enabled
    }

    fn sqlite_import_action(&mut self, id: u64, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sqlite_import_available(cx)
            || self.sqlite_import.as_ref().is_none_or(|flow| flow.id != id || !matches!(action, Action::Close) && !flow.target.matches(self))
        {
            return;
        }
        match action {
            Action::Close => {
                let unknown = self.sqlite_import.as_ref().is_some_and(|flow| matches!(flow.phase, Phase::Unknown));
                self.sqlite_import = None;
                if !unknown {
                    self.error = None;
                }
                window.focus(&self.toolbar_focus[ToolbarAction::DataActions as usize]);
                cx.notify();
            }
            Action::Back => {
                if let Some(flow) = self.sqlite_import.as_mut().filter(|flow| matches!(flow.phase, Phase::Reviewed(_))) {
                    flow.phase = Phase::Mapping;
                    flow.form.scroll = ScrollHandle::new();
                    self.error = None;
                    window.focus(&flow.form.scroll_focus);
                    cx.notify();
                }
            }
            Action::Map(index) => self.map_sqlite_import(id, index, window, cx),
            Action::Review => self.review_sqlite_import(id, window, cx),
            Action::Apply => self.confirm_sqlite_import(id, window, cx),
        }
    }

    fn map_sqlite_import(&mut self, id: u64, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(flow) = self.sqlite_import.as_ref().filter(|flow| matches!(flow.phase, Phase::Mapping)) else { return };
        let Some((picker, options)) = flow.form.destination_picker(index, cx) else { return };
        self.set_sqlite_import_picker(
            picker,
            flow.form.mapping_buttons[index].clone(),
            move |page, pick, _, cx| {
                if let Pick::Item { index: selected, .. } = pick
                    && let Some(chosen) = options.get(selected)
                    && let Some(flow) = page.sqlite_import.as_mut().filter(|flow| flow.id == id && matches!(flow.phase, Phase::Mapping))
                {
                    flow.form.mapping[index] = *chosen;
                    page.error = None;
                    cx.notify();
                }
            },
            window,
            cx,
        );
    }

    fn review_sqlite_import(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(flow) = self.sqlite_import.as_ref().filter(|flow| matches!(flow.phase, Phase::Mapping) && flow.form.can_review()) else { return };
        let inspection = flow.inspection.clone();
        let document = flow.document.clone();
        let mapping: Vec<_> = flow.form.selected().map(|(source, target)| SqliteImportMapping { source: source.into(), target: target.into() }).collect();
        self.run_sqlite_import_task(
            Operation::Review,
            move |token| sqlite_import_preview(&inspection, &document, &mapping, &token),
            move |page, result, window, _| {
                if let Some(flow) = page.sqlite_import.as_mut().filter(|flow| flow.id == id) {
                    match result {
                        Ok(review) => {
                            flow.phase = Phase::Reviewed(Box::new(review));
                            flow.form.scroll = ScrollHandle::new();
                            window.focus(&flow.form.scroll_focus);
                        }
                        Err(error) => {
                            window.focus(&flow.form.next);
                            page.report_sqlite_import_error(error);
                        }
                    }
                }
            },
            window,
            cx,
        );
    }

    fn confirm_sqlite_import(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(flow) = self.sqlite_import.as_ref() else { return };
        let Phase::Reviewed(review) = &flow.phase else { return };
        let message =
            tf("Import {} rows into {} in {}?", &[&review.rows(), &postgres::display_text(&flow.target.relation.name), &file_label(&flow.target.path)]);
        let items = vec![import_ui::pick_item(t("Cancel"), None), import_ui::pick_item(t("Import reviewed rows"), None)];
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Confirm import"), "", None, cx).with_message(message));
        self.set_sqlite_import_picker(
            picker,
            flow.form.next.clone(),
            move |page, pick, window, cx| {
                if matches!(pick, Pick::Item { index: 1, .. }) {
                    page.commit_sqlite_import(id, window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn commit_sqlite_import(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sqlite_import_available(cx) || self.sqlite_import.as_ref().is_none_or(|flow| flow.id != id || !flow.target.matches(self)) {
            return;
        }
        let Some(flow) = &mut self.sqlite_import else { return };
        if !matches!(flow.phase, Phase::Reviewed(_)) {
            return;
        }
        let Phase::Reviewed(review) = std::mem::replace(&mut flow.phase, Phase::Applying) else { return };
        let target = flow.target.clone();
        let Some(browse) = self.tabs.get(target.tab).map(|tab| tab.state.browse.clone()) else { return };
        self.run_sqlite_import_task(
            Operation::Apply,
            move |token| {
                let imported = sqlite_import_apply(&target.path, &review, &token)?;
                let still_selected = || SqliteFileIdentity::read(&target.path).ok().as_ref() == Some(&target.identity);
                let refreshed = still_selected()
                    .then(|| database::sqlite_inspectable_relation_page(&target.path, &target.relation, &browse).ok())
                    .flatten()
                    .filter(|_| still_selected());
                Ok((imported, refreshed))
            },
            move |page, result, window, _| page.finish_sqlite_import(id, result, window),
            window,
            cx,
        );
    }

    fn finish_sqlite_import(&mut self, id: u64, result: Result<(usize, Option<InspectablePreview>), SqliteImportError>, window: &mut Window) {
        let Some(flow) = self.sqlite_import.as_mut().filter(|flow| flow.id == id) else { return };
        match result {
            Ok((rows, refreshed)) => {
                let target = flow.target.clone();
                self.sqlite_import = None;
                if let Some(tab) = self.tabs.get_mut(target.tab) {
                    tab.state.edit = None;
                    if let Some(refreshed) = refreshed {
                        let revision = self.next_result_revision;
                        self.next_result_revision = self.next_result_revision.wrapping_add(1);
                        tab.state.replace_output(Output::new(target.relation.name, refreshed, None, revision));
                        tab.state.error = None;
                        self.info = Some(tn("Imported {} row.", "Imported {} rows.", rows, &[]));
                    } else {
                        tab.state.output = None;
                        self.info =
                            Some(tn("Imported {} row. Refresh data to see the result.", "Imported {} rows. Refresh data to see the result.", rows, &[]));
                    }
                }
                window.focus(&self.toolbar_focus[ToolbarAction::DataActions as usize]);
            }
            Err(error) => {
                flow.phase = if matches!(error, SqliteImportError::OutcomeUnknown) { Phase::Unknown } else { Phase::Mapping };
                flow.form.scroll = ScrollHandle::new();
                window.focus(&flow.form.scroll_focus);
                self.report_sqlite_import_error(error);
            }
        }
    }

    fn set_sqlite_import_picker(
        &mut self,
        picker: Entity<Picker>,
        return_focus: FocusHandle,
        mut confirm: impl FnMut(&mut Self, Pick, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let subscription = cx.subscribe_in(&picker, window, move |page, picker, event: &PickerEvent, window, cx| {
            if page.inline_picker.as_ref().is_none_or(|active| &active.picker != picker) {
                return;
            }
            let choice = match event {
                PickerEvent::Dismiss => None,
                PickerEvent::Confirm(pick) => Some(*pick),
                _ => return,
            };
            page.inline_picker = None;
            window.focus(&return_focus);
            if let Some(choice) = choice.filter(|_| page.sqlite_import_available(cx)) {
                confirm(page, choice, window, cx);
            }
            cx.notify();
        });
        window.focus(&picker.focus_handle(cx));
        self.inline_picker = Some(browse::InlinePicker { picker, _subscription: subscription });
        cx.notify();
    }

    fn run_sqlite_import_task<R: Send + 'static>(
        &mut self,
        operation: Operation,
        run: impl FnOnce(QueryCancellation) -> R + Send + 'static,
        finish: impl FnOnce(&mut Self, R, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let token = QueryCancellation::default();
        self.sqlite_import_work = Some(Work { operation, cancellation: token.clone() });
        self.busy = true;
        self.error = None;
        self.info = None;
        if operation != Operation::Apply {
            window.focus(&self.toolbar_focus[ToolbarAction::Cancel as usize]);
        }
        let task = cx.background_spawn(async move { run(token) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |page, window, cx| {
                page.sqlite_import_work = None;
                page.busy = false;
                finish(page, result, window, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn set_sqlite_import_error(&mut self, message: String) {
        self.info = None;
        self.error = Some(message);
    }

    fn report_sqlite_import_preparation(&mut self, error: PreparationError) {
        match error {
            PreparationError::Sqlite(SqliteImportError::ChangedTarget) => self.set_sqlite_import_error(t("The SQLite file changed. Open it again.").into()),
            PreparationError::Sqlite(error) => self.report_sqlite_import_error(error),
            PreparationError::Capture(CaptureError::Cancelled) => self.info = Some(t("Database operation cancelled.").into()),
            PreparationError::Capture(error) => self.set_sqlite_import_error(error.label().to_owned()),
            PreparationError::Parse(error) if error.kind == ImportParseErrorKind::Cancelled => self.info = Some(t("Database operation cancelled.").into()),
            PreparationError::Parse(error) => {
                let label = match error.kind {
                    ImportParseErrorKind::FileLimit | ImportParseErrorKind::RowLimit | ImportParseErrorKind::FieldLimit => {
                        t("The import exceeds the supported file, row, or field limit.")
                    }
                    _ => t("The import file could not be parsed. Check its headers and row format."),
                };
                self.set_sqlite_import_error(import_ui::diagnostic(label, error.row, error.field));
            }
        }
    }

    fn report_sqlite_import_error(&mut self, error: SqliteImportError) {
        let label = match error {
            SqliteImportError::Cancelled => {
                self.info = Some(t("Database operation cancelled.").into());
                return;
            }
            SqliteImportError::TargetUnavailable => t("The destination cannot accept this import. Check the table and permissions."),
            SqliteImportError::ChangedTarget => t("The SQLite file or table changed. Choose the import file again."),
            SqliteImportError::InvalidMapping => t("Check the source and destination column mapping."),
            SqliteImportError::MissingRequired => t("A required destination column is missing a value."),
            SqliteImportError::InvalidValue { .. } => t("A value is incompatible with its destination column."),
            SqliteImportError::Conflict { .. } => t("The destination rejected a row. The import was rolled back."),
            SqliteImportError::ReviewConsumed => t("The import review has already been used. Review the import again."),
            SqliteImportError::OutcomeUnknown => t("The import outcome is unconfirmed. Verify the target rows before retrying."),
            SqliteImportError::Failed => t("The database could not complete the import."),
        };
        let (row, field) = match error {
            SqliteImportError::InvalidValue { row, field } => (Some(row), Some(field)),
            SqliteImportError::Conflict { row } => (row, None),
            _ => (None, None),
        };
        self.set_sqlite_import_error(import_ui::diagnostic(label, row, field));
    }
}

#[cfg(test)]
#[path = "workbench_database_sqlite_import_tests.rs"]
mod tests;
