//! Bind values to the SQLite document and statement that requested them.

use std::ops::Range;

use super::sql_parameters::{Action, Bindings, Form, Scope as FormScope};
use super::*;

#[derive(PartialEq, Eq)]
struct SelectedSql {
    draft: String,
    range: Range<usize>,
    selection: bool,
}

impl SelectedSql {
    fn capture(input: &TextField) -> Result<Option<Self>, ()> {
        let Some(scope) = sql_scope::resolve(input, database::SqlDialect::Sqlite)? else { return Ok(None) };
        let (range, selection) = match scope {
            sql_scope::Scope::Selection(_) => (input.code_selection_or_cursor(), true),
            sql_scope::Scope::Statement { range, .. } => (range, false),
        };
        Ok(Some(Self { draft: input.text().to_owned(), range, selection }))
    }
}

enum Operation {
    Statement { sql: SelectedSql, mode: QueryMode },
    Script(String),
}

pub(super) struct Attempt {
    editor: gpui::EntityId,
    operation: Operation,
    pub(super) identity: SqliteFileIdentity,
}

impl Attempt {
    pub(super) fn mode(&self) -> Option<QueryMode> {
        match &self.operation {
            Operation::Statement { mode, .. } => Some(*mode),
            Operation::Script(_) => None,
        }
    }

    pub(super) fn sql(&self) -> &str {
        match &self.operation {
            Operation::Statement { sql, .. } => &sql.draft[sql.range.clone()],
            Operation::Script(draft) => draft,
        }
    }

    fn matches(&self, editor: &SqlField, cx: &App) -> bool {
        if editor.input.entity_id() != self.editor {
            return false;
        }
        let field = editor.input.read(cx);
        match &self.operation {
            Operation::Statement { sql, .. } => field.text() == sql.draft && SelectedSql::capture(field).ok().flatten().as_ref() == Some(sql),
            Operation::Script(draft) => field.text() == draft,
        }
    }
}

pub(super) struct Prompt {
    attempt: Attempt,
    form: Form,
}

impl Prompt {
    pub(super) fn render(&self, tab_id: u64, p: &Palette, cx: &mut Context<DatabasePage>) -> impl IntoElement {
        let label = match self.attempt.mode() {
            Some(QueryMode::Rows) => t("Run with parameters"),
            Some(QueryMode::Plan) => t("Explain with parameters"),
            None => t("Run script with parameters"),
        };
        self.form.render(label, p, cx, move |action, page, window, cx| page.sqlite_parameter_action(tab_id, action, window, cx))
    }
}

impl DatabasePage {
    pub(super) fn run_sql(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.execute_sql(QueryMode::Rows, window, cx);
    }

    pub(super) fn sqlite_sql_available(&self, cx: &App) -> bool {
        !self.busy
            && self.export_parameters.is_none()
            && !self.choosing_file
            && self.inline_picker.is_none()
            && !self.postgres.connected()
            && cx.global::<Settings>().database_enabled
    }

    pub(super) fn execute_sql(&mut self, mode: QueryMode, window: &mut Window, cx: &mut Context<Self>) {
        self.start_sqlite_read(Some(mode), None, window, cx);
    }

    pub(super) fn run_sql_script(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.start_sqlite_read(None, None, window, cx);
    }

    pub(super) fn run_sqlite_bound_query(&mut self, sql: &str, bindings: Bindings, window: &mut Window, cx: &mut Context<Self>) {
        if self.add_sqlite_draft(self.next_sql_number, sql, window, cx).is_some() {
            self.start_sqlite_read(Some(QueryMode::Rows), (!bindings.names.is_empty()).then_some(bindings), window, cx);
        }
    }

    fn start_sqlite_read(&mut self, mode: Option<QueryMode>, bindings: Option<Bindings>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sqlite_sql_available(cx) {
            return;
        }
        let Some(catalog) = &self.catalog else { return };
        let Some(tab_id) = self.tabs.active().map(|tab| tab.id) else { return };
        let Some(editor) = self.tabs.get_mut(tab_id).and_then(|tab| tab.state.sql.as_mut()) else { return };
        editor.parameters = None;
        let field = editor.input.read(cx);
        let operation = if let Some(mode) = mode {
            match SelectedSql::capture(field) {
                Ok(Some(sql)) => Operation::Statement { sql, mode },
                Ok(None) => {
                    cx.notify();
                    return;
                }
                Err(()) => {
                    self.error = Some(sql_scope::unavailable().into());
                    cx.notify();
                    return;
                }
            }
        } else {
            let draft = field.text();
            if draft.trim().is_empty() {
                cx.notify();
                return;
            }
            Operation::Script(draft.to_owned())
        };
        editor.input.update(cx, |field, cx| field.dismiss_sql_suggestions(cx));
        let attempt = Attempt { editor: editor.input.entity_id(), operation, identity: catalog.identity.clone() };
        self.preview(tab_id, catalog.path.clone(), PreviewJob::Query(attempt, QueryCancellation::default(), bindings), window, cx);
    }

    pub(super) fn clear_sqlite_tab_parameters(&mut self, tab_id: u64) {
        if let Some(editor) = self.tabs.get_mut(tab_id).and_then(|tab| tab.state.sql.as_mut()) {
            editor.parameters = None;
        }
    }

    pub(super) fn clear_sqlite_parameters(&mut self) {
        let tabs = self.tabs.tabs().iter().filter(|tab| tab.state.sql.is_some()).map(|tab| tab.id).collect::<Vec<_>>();
        for tab_id in tabs {
            self.clear_sqlite_tab_parameters(tab_id);
        }
    }

    pub(super) fn show_sqlite_parameters(&mut self, tab_id: u64, attempt: Attempt, names: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sqlite_sql_available(cx) {
            return;
        }
        let active = self.tabs.active().is_some_and(|tab| tab.id == tab_id);
        let Some(editor) = self.tabs.get_mut(tab_id).and_then(|tab| tab.state.sql.as_mut()).filter(|editor| attempt.matches(editor, cx)) else { return };
        if let Some(form) = Form::new(FormScope::Sqlite, names, cx) {
            if active {
                window.focus(&form.focus_handle(cx));
            }
            editor.parameters = Some(Prompt { attempt, form });
        }
    }

    fn sqlite_parameter_action(&mut self, tab_id: u64, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sqlite_sql_available(cx) || !self.tabs.active().is_some_and(|tab| tab.id == tab_id) {
            return;
        }
        let Some(catalog) = &self.catalog else { return };
        let Some(tab) = self.tabs.get_mut(tab_id) else { return };
        let Some(editor) = tab.state.sql.as_mut() else { return };
        let Some(prompt) = editor.parameters.as_mut() else { return };
        match action {
            Action::ToggleNull(index) => prompt.form.toggle_null(index),
            Action::Cancel => {
                editor.parameters = None;
                window.focus(&editor.input.focus_handle(cx));
            }
            Action::Run => {
                let Some(bindings) = prompt.form.bindings(cx) else { return };
                let prompt = editor.parameters.take().expect("active SQLite parameter form");
                window.focus(&editor.input.focus_handle(cx));
                if catalog.identity != prompt.attempt.identity || !prompt.attempt.matches(editor, cx) {
                    tab.state.error = Some(t("SQL changed. Run it again to review its parameters.").into());
                } else {
                    let job = PreviewJob::Query(prompt.attempt, QueryCancellation::default(), Some(bindings));
                    self.preview(tab_id, catalog.path.clone(), job, window, cx);
                }
            }
        }
        cx.notify();
    }
}
