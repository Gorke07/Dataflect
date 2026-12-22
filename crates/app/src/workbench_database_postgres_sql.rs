//! SQL editor and preview state for a connected server session.

use std::ops::Range;
use std::sync::Arc;

use super::super::super::split::{EDITOR_GAP, EDITOR_PADDING, ResultsSplit};
use super::super::super::sql_results;
use super::{GridNavigation, Preview, Session, *};
use crate::database_sql_completion::PostgresCompletion;

#[path = "workbench_database_postgres_history.rs"]
pub(in crate::workbench::database_glue::postgres) mod history_ui;

#[path = "workbench_database_postgres_sql_write.rs"]
mod write;

#[path = "workbench_database_postgres_sql_split.rs"]
mod split_ui;

#[path = "workbench_database_postgres_sql_script.rs"]
mod script;

#[path = "workbench_database_postgres_sql_read.rs"]
mod read;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::workbench::database_glue::postgres) enum SqlMode {
    Run,
    Explain,
}

impl SqlMode {
    fn title(self) -> &'static str {
        match self {
            Self::Run => t("Results"),
            Self::Explain => t("Query plan"),
        }
    }
}

#[derive(Eq, PartialEq)]
pub(in crate::workbench::database_glue::postgres) struct ReadInput {
    draft: String,
    range: Range<usize>,
    at_cursor: bool,
}

impl ReadInput {
    fn statement(&self) -> &str {
        &self.draft[self.range.clone()]
    }
}

impl Session {
    pub(in crate::workbench::database_glue::postgres) fn sql_editor_mut(&mut self, owner: EntityId) -> Option<&mut Editor> {
        std::iter::once(&mut self.sql).chain(&mut self.parked_sql).find(|editor| editor.field.entity_id() == owner)
    }

    pub(in crate::workbench::database_glue::postgres) fn set_sql_result(
        &mut self,
        owner: EntityId,
        mode: SqlMode,
        preview: Preview,
        statement: String,
        parameters: Vec<String>,
    ) {
        if let Some(editor) = std::iter::once(&mut self.sql).chain(&mut self.parked_sql).find(|editor| editor.field.entity_id() == owner) {
            if mode == SqlMode::Run {
                self.history.record(&statement);
            }
            editor.set_result(mode, preview, statement, parameters);
        }
    }

    pub(super) fn document_is_cached(&self, id: u64, kind: DocumentKind) -> bool {
        match kind {
            DocumentKind::Sql => true,
            DocumentKind::Data => std::iter::once(&self.data)
                .chain(&self.parked_data)
                .find(|tab| tab.id == id)
                .is_some_and(|tab| if tab.show_structure { tab.structure.snapshot.is_some() } else { tab.preview.is_some() }),
        }
    }
}

pub(super) struct ResultPreview {
    pub(super) preview: Preview,
    pub(super) elapsed: Option<std::time::Duration>,
    scroll: (gpui::ScrollHandle, gpui::UniformListScrollHandle),
    cursor: usize,
    pub(super) row_inspector: Option<crate::workbench::database_glue::inspector::RowMode>,
    pub(super) widths: ColumnWidths,
    mode: SqlMode,
    statement: String,
    parameters: Vec<String>,
}

pub(super) type Results = sql_results::Results<ResultPreview>;

#[derive(Clone, Copy)]
enum SqlAction {
    Read(SqlMode),
    Check,
    Script,
}

pub(in crate::workbench::database_glue::postgres) struct Editor {
    pub(in crate::workbench::database_glue::postgres) tab_id: u64,
    pub(super) tab_number: u64,
    pub(super) tab: super::TabControls,
    pub(in crate::workbench::database_glue::postgres) field: Entity<TextField>,
    _subscription: Subscription,
    _observer: Subscription,
    pub(super) result: Option<Results>,
    result_revision: u64,
    pub(super) grid: GridNavigation,
    split: ResultsSplit,
    error: Option<String>,
    run_focus: FocusHandle,
    explain_focus: FocusHandle,
    check_focus: FocusHandle,
    script_focus: FocusHandle,
    result_controls: sql_results::Controls,
    write: write::Flow,
    parameter_prompt: Option<read::Prompt>,
}

impl Editor {
    pub(super) fn new(tab_id: u64, tab_number: u64, completion: Arc<PostgresCompletion>, window: &mut Window, cx: &mut Context<DatabasePage>) -> Self {
        let field = cx.new(|cx| {
            let mut field = TextField::new(t("Enter SQL"), cx).code_input().with_tab_stop().with_database_sql_accessibility();
            field.set_postgres_completion(completion, cx);
            field
        });
        let subscription = cx.subscribe_in(&field, window, |page, field, event: &FieldEvent, window, cx| {
            if !page.postgres.session.as_ref().is_some_and(|session| session.sql_active() && &session.sql.field == field) {
                return;
            }
            match event {
                FieldEvent::Submit => page.execute_postgres_sql(SqlMode::Run, window, cx),
                FieldEvent::Changed => {
                    page.clear_sql_check(field.entity_id(), cx);
                    if let Some(sql) = page.postgres.session.as_mut().and_then(|session| session.sql_editor_mut(field.entity_id())) {
                        sql.parameter_prompt = None;
                    }
                }
                _ => {}
            }
        });
        let observer = cx.observe(&field, |page, field, cx| {
            if page.postgres.session.as_ref().is_some_and(|session| session.sql_active() && session.sql.field == field) {
                cx.notify();
            }
        });
        Self {
            tab_id,
            tab_number,
            tab: super::TabControls::new(cx),
            field,
            _subscription: subscription,
            _observer: observer,
            result: None,
            result_revision: 0,
            grid: GridNavigation::new(cx),
            split: ResultsSplit::new(cx),
            error: None,
            run_focus: cx.focus_handle(),
            explain_focus: cx.focus_handle(),
            check_focus: cx.focus_handle(),
            script_focus: cx.focus_handle(),
            result_controls: sql_results::Controls::new(cx),
            write: write::Flow::new(cx),
            parameter_prompt: None,
        }
    }

    pub(in crate::workbench::database_glue::postgres) fn statement<'a>(&self, cx: &'a App) -> &'a str {
        let field = self.field.read(cx);
        let draft = field.text();
        field.partial_code_selection().and_then(|range| draft.get(range)).unwrap_or(draft)
    }

    fn read_input(&self, engine: Engine, cx: &App) -> Result<Option<ReadInput>, ()> {
        let field = self.field.read(cx);
        if engine.has_console() {
            return Ok(console_input(field));
        }
        let Some(scope) = sql_scope::resolve(field, dialect(engine).ok_or(())?)? else { return Ok(None) };
        let (range, at_cursor) = match scope {
            sql_scope::Scope::Selection(_) => (field.code_selection_or_cursor(), false),
            sql_scope::Scope::Statement { range, .. } => (range, true),
        };
        Ok(Some(ReadInput { draft: field.text().to_owned(), range, at_cursor }))
    }

    pub(in crate::workbench::database_glue::postgres) fn write_panel_open(&self) -> bool {
        self.write.panel_open()
    }

    pub(super) fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.write.panel_focus(cx).unwrap_or_else(|| self.field.focus_handle(cx))
    }

    pub(in crate::workbench::database_glue::postgres) fn set_result(&mut self, mode: SqlMode, preview: Preview, statement: String, parameters: Vec<String>) {
        // Plans have their own renderer and cannot be mixed into a row result strip.
        if mode == SqlMode::Explain || !self.has_query_result() {
            self.result = None;
        }
        let widths = self
            .result
            .as_ref()
            .filter(|group| !group.is_script())
            .map(Results::active)
            .filter(|previous| previous.preview.columns == preview.columns)
            .map(|previous| previous.widths.clone())
            .unwrap_or_default();
        if let Some(results) = &mut self.result {
            results.active_mut().cursor = self.grid.cursor;
        }
        Results::run(
            &mut self.result,
            ResultPreview { preview, widths, mode, statement, parameters, elapsed: None, scroll: Default::default(), cursor: 0, row_inspector: None },
        );
        self.reset_result_grid();
        self.error = None;
    }

    fn reset_result_grid(&mut self) {
        self.result_revision = self.result_revision.wrapping_add(1);
        self.grid.reset();
        if let Some(group) = &self.result {
            (self.grid.x, self.grid.y) = group.active().scroll.clone();
            self.grid.cursor = group.active().cursor;
        }
    }

    pub(in crate::workbench::database_glue::postgres) fn set_elapsed(&mut self, elapsed: std::time::Duration) {
        if let Some(group) = &mut self.result {
            group.active_mut().elapsed = Some(elapsed);
        }
    }

    pub(in crate::workbench::database_glue::postgres) fn set_error(&mut self, error: String) {
        self.error = Some(error);
    }

    pub(in crate::workbench::database_glue::postgres) fn clear_error(&mut self) {
        self.error = None;
    }

    pub(super) fn has_query_result(&self) -> bool {
        self.result.as_ref().is_some_and(|result| result.active().mode == SqlMode::Run)
    }

    pub(in crate::workbench::database_glue::postgres) fn query_for_export(&self) -> Option<(&str, &[String], u64)> {
        let result = self.result.as_ref()?.active();
        (result.mode == SqlMode::Run).then_some((result.statement.as_str(), result.parameters.as_slice(), self.result_revision))
    }

    #[cfg(test)]
    pub(in crate::workbench::database_glue::postgres) fn export_statement(&self) -> Option<&str> {
        self.query_for_export().map(|(statement, _, _)| statement)
    }

    #[cfg(test)]
    pub(in crate::workbench::database_glue::postgres) fn preview_for_test(&self) -> Option<(SqlMode, &Preview)> {
        self.result.as_ref().map(Results::active).map(|result| (result.mode, &result.preview))
    }

    #[cfg(test)]
    pub(in crate::workbench::database_glue::postgres) fn has_parameter_prompt_for_test(&self) -> bool {
        self.parameter_prompt.is_some()
    }

    #[cfg(test)]
    pub(in crate::workbench::database_glue::postgres) fn has_error_for_test(&self) -> bool {
        self.error.is_some()
    }
}

/// A console command (Redis's line, MongoDB's command): the selection, or the whole editor, without the blanks around
/// it. Neither reads SQL, so no SQL statement is looked for; the companion reads the text and refuses anything but one
/// command.
fn console_input(field: &TextField) -> Option<ReadInput> {
    let draft = field.text();
    let outer = field.partial_code_selection().unwrap_or(0..draft.len());
    let text = draft.get(outer.clone())?;
    let start = outer.start + (text.len() - text.trim_start().len());
    let end = outer.start + text.trim_end().len();
    (start < end).then(|| ReadInput { draft: draft.to_owned(), range: start..end, at_cursor: false })
}

/// What runs the editor's input: Redis and MongoDB run a console command, the other engines a statement.
fn run_label(engine: Engine, field: &TextField) -> &'static str {
    if !engine.has_console() {
        sql_scope::run_label(Some(field))
    } else if field.partial_code_selection().is_some() {
        t("Run selection")
    } else {
        t("Run command")
    }
}

fn mongodb_query_scope() -> &'static str {
    t(
        "Run one read, such as db.users.find({\"age\": {\"$gte\": 30}}) or db.users.aggregate([...]), or a JSON command document. Arguments are Extended JSON. It runs in the connection's database unless db.getSiblingDB(\"name\") names another.",
    )
}

fn redis_query_scope() -> &'static str {
    t("Run one Redis command that reads, such as HGETALL key or LRANGE key 0 99. It runs in this connection's logical database.")
}

fn sql_server_query_scope() -> &'static str {
    t("Use one SELECT from a schema-qualified table. Combine WHERE conditions with AND or OR, and use parentheses to group them.")
}

fn dialect(engine: Engine) -> Option<database::SqlDialect> {
    match engine {
        Engine::Postgres => Some(database::SqlDialect::Postgres),
        Engine::Mysql => Some(database::SqlDialect::Mysql),
        Engine::SqlServer => Some(database::SqlDialect::SqlServer),
        Engine::Cockroach => Some(database::SqlDialect::Postgres),
        // No ClickHouse dialect exists here. MySQL's is the closest: backtick and double-quoted names, backslash
        // escapes in quoted text, `#` comments. The companion checks the statement again with the same lexing.
        Engine::ClickHouse => Some(database::SqlDialect::Mysql),
        // No DuckDB dialect exists here. PostgreSQL's is the closest: DuckDB's parser descends from PostgreSQL's, with
        // double-quoted names, doubled quotes and no backslash escapes in quoted text, `--` and `/* */` comments and
        // dollar quoting. The companion checks the statement again.
        Engine::DuckDb => Some(database::SqlDialect::Postgres),
        // Redis and MongoDB read console commands, not SQL: their editors never lex SQL (`read_redis_input`,
        // `read_console_input`).
        Engine::Redis | Engine::MongoDb => None,
    }
}

impl DatabasePage {
    pub(in crate::workbench::database_glue::postgres) fn postgres_result_selector(
        &self,
        session: &Session,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        let editor = &session.sql;
        let results = editor.result.as_ref()?;
        let owner = editor.field.entity_id();
        let revision = editor.result_revision;
        editor.result_controls.render(
            results,
            self.document_switch_allowed(cx),
            |result| &result.statement,
            p,
            cx,
            move |page, action, window, cx| {
                if !page.document_switch_allowed(cx) {
                    return;
                }
                let Some(session) = page.postgres.session.as_mut().filter(|session| session.sql_active() && session.sql.field.entity_id() == owner) else {
                    return;
                };
                let editor = &mut session.sql;
                if editor.result_revision == revision
                    && let Some(group) = &mut editor.result
                {
                    group.active_mut().cursor = editor.grid.cursor;
                    if !group.apply(action) {
                        return;
                    }
                    if group.selection(true).count == 1 {
                        window.focus(&editor.field.focus_handle(cx));
                    }
                    editor.reset_result_grid();
                    cx.notify();
                }
            },
        )
    }
}

impl DatabasePage {
    pub(super) fn postgres_sql_editor(&self, session: &Session, available: bool, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let editor = &session.sql;
        if let Some(panel) = self.render_sql_write(session, p, cx) {
            return panel;
        }
        let field = editor.field.read(cx);
        let draft = field.text();
        let can_execute = available && !draft.trim().is_empty();
        let full_sql = session.endpoint.engine.supports_full_workspace();
        let result_title = editor.result.as_ref().map(|results| {
            if results.is_script() {
                return t("Script results");
            }
            let result = results.active();
            if result.statement == draft.trim() {
                result.mode.title()
            } else if session.endpoint.engine.has_console() {
                // A console command has no statement scope: it is the selection, or the text it came from changed.
                let selection = field.partial_code_selection().and_then(|range| draft.get(range)).map(str::trim);
                if selection == Some(result.statement.as_str()) { t("Selection results") } else { t("Results from previous command") }
            } else {
                let scope = dialect(session.endpoint.engine)
                    .and_then(|dialect| sql_scope::resolve(field, dialect).ok().flatten())
                    .filter(|scope| scope.text() == result.statement);
                match (result.mode, scope) {
                    (SqlMode::Run, Some(sql_scope::Scope::Selection(_))) => t("Selection results"),
                    (SqlMode::Explain, Some(sql_scope::Scope::Selection(_))) => t("Selection query plan"),
                    (SqlMode::Run, Some(sql_scope::Scope::Statement { .. })) => t("Statement results"),
                    (SqlMode::Explain, Some(sql_scope::Scope::Statement { .. })) => t("Statement query plan"),
                    (SqlMode::Run, None) => t("Results from previous SQL"),
                    (SqlMode::Explain, None) => t("Query plan from previous SQL"),
                }
            }
        });
        split_ui::container(editor, cx)
            .child(
                div()
                    .id("postgres-sql-editor-pane")
                    .debug_selector(|| "postgres-sql-editor-pane".into())
                    .h(editor.split.editor_height())
                    .flex_none()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .min_h_0()
                    .gap(EDITOR_GAP)
                    .p(EDITOR_PADDING)
                    .overflow_hidden()
                    .child(div().relative().flex().flex_1().min_h_0().min_w_0().child(editor.field.clone()))
                    .child(
                        div()
                            .relative()
                            .debug_selector(|| "postgres-sql-actions".into())
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .justify_between()
                            .gap(px(6.))
                            .flex_none()
                            .child(editor.split.toolbar_probe(cx))
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap(px(6.))
                                    .child(self.postgres_sql_button(editor, SqlAction::Read(SqlMode::Run), can_execute, p, cx))
                                    .when(self.postgres.running_sql(), |buttons| buttons.child(self.button(ToolbarAction::CancelServerQuery, p, cx)))
                                    .when(full_sql, |buttons| buttons.child(self.postgres_sql_button(editor, SqlAction::Script, can_execute, p, cx)))
                                    // Redis has no query plans.
                                    .when(session.endpoint.engine != Engine::Redis, |buttons| {
                                        buttons.child(self.postgres_sql_button(editor, SqlAction::Read(SqlMode::Explain), can_execute, p, cx))
                                    })
                                    .when(session.endpoint.engine == Engine::Postgres, |buttons| {
                                        buttons.child(self.postgres_sql_button(editor, SqlAction::Check, can_execute, p, cx))
                                    })
                                    .when(self.sql_write_profile(session).is_some(), |buttons| {
                                        buttons.child(self.sql_write_review_button(editor, can_execute, p, cx))
                                    }),
                            )
                            .child(history_ui::button(session, available, p, cx)),
                    ),
            )
            .child(split_ui::handle(editor, p, cx))
            .children(self.sql_check_panel(&editor.field, p, cx))
            .when_some(editor.parameter_prompt.as_ref().filter(|_| available), |panel, prompt| panel.child(prompt.render(editor.field.entity_id(), p, cx)))
            .when_some(editor.error.as_deref(), |panel, error| {
                let message = display_text(error);
                panel.child(
                    div()
                        .id("postgres-sql-error")
                        .debug_selector(|| "postgres-sql-error".into())
                        .relative()
                        .px(px(10.))
                        .py(px(5.))
                        .text_color(c(p.danger))
                        .child(control(Control::live_status(t("Database Manager"), "postgres-sql-error", message.clone())))
                        .child(message),
                )
            })
            .when_some(editor.result.as_ref().zip(result_title), |panel, (result, title)| {
                let result = result.active();
                let raw = self.postgres_grid(session, title, &result.preview, p, cx).into_any_element();
                let plan = match (result.mode, session.endpoint.engine) {
                    (SqlMode::Explain, Engine::Postgres) => query_plan::Plan::postgres(&result.preview),
                    (SqlMode::Explain, Engine::Mysql) => query_plan::Plan::mysql(&result.preview),
                    (SqlMode::Explain, Engine::SqlServer) => super::sqlserver_plan::Plan::parse(&result.preview).map(super::sqlserver_plan::Plan::into_outline),
                    _ => None,
                };
                let content = if let Some(plan) = plan {
                    let count = grid::ResultCount::new(&result.preview).label();
                    query_plan_ui::View {
                        key: gpui::ElementId::Name(
                            format!("server-visual-plan-{}-{}-{}", session.connection_id(), editor.tab_id, editor.result_revision).into(),
                        ),
                        title: title.to_owned(),
                        title_id: "postgres-sql-result-title",
                        count_id: "postgres-plan-row-count",
                        count_status: format!("{title} · {count}"),
                        count_label: count,
                        plan,
                        raw,
                        controls: None,
                        palette: *p,
                    }
                    .into_any_element()
                } else {
                    raw
                };
                panel.child(content)
            })
            .when(editor.result.is_none() && editor.error.is_none() && editor.parameter_prompt.is_none(), |panel| {
                // DuckDB runs any read-only statement; the scope note describes SQL Server's single-SELECT reads.
                let hint = match session.endpoint.engine {
                    Engine::Redis => redis_query_scope(),
                    Engine::MongoDb => mongodb_query_scope(),
                    Engine::DuckDb => t("Run SQL to see results."),
                    _ if full_sql => t("Run SQL to see results."),
                    _ => sql_server_query_scope(),
                };
                panel.child(div().p(px(10.)).text_color(c(p.text_muted)).child(hint))
            })
            .into_any_element()
    }

    fn check_postgres_sql(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use crate::workbench::database_glue::sql_check::Outcome;
        use driver::SqlDiagnosisKind;
        if !self.document_switch_allowed(cx) {
            return;
        }
        let Some(session) = self.postgres.session.as_ref().filter(|s| s.sql_active() && s.endpoint.engine == Engine::Postgres && !s.sql.write_panel_open())
        else {
            return;
        };
        let (endpoint, password, ca) = (session.endpoint.clone(), session.password.clone(), session.ca.clone());
        self.start_sql_check(
            session.sql.field.clone(),
            database::SqlDialect::Postgres,
            move |sql, token| match driver::diagnose_postgres_sql(&endpoint, &password, ca.as_deref(), &sql, &token) {
                Ok(diagnosis) => {
                    let message = match diagnosis.kind {
                        SqlDiagnosisKind::Valid => return Outcome::Valid,
                        SqlDiagnosisKind::Syntax => t("PostgreSQL found a SQL syntax error."),
                        SqlDiagnosisKind::UnknownTable => t("PostgreSQL could not resolve this table."),
                        SqlDiagnosisKind::UnknownColumn => t("PostgreSQL could not resolve this column."),
                        SqlDiagnosisKind::Unsupported => t("Select one read-only PostgreSQL SELECT or WITH statement."),
                        SqlDiagnosisKind::IndeterminateParameter => t("PostgreSQL needs a parameter type. Add an explicit cast such as ::text."),
                    };
                    Outcome::Issue(message.to_owned(), diagnosis.position)
                }
                Err(error) => Outcome::Issue(Notice::Failed(error).label().to_owned(), None),
            },
            window,
            cx,
        );
    }

    fn postgres_sql_button(&self, editor: &Editor, action: SqlAction, enabled: bool, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let field = Some(editor.field.read(cx));
        let engine = self.postgres.session.as_ref().map_or(Engine::Postgres, |session| session.endpoint.engine);
        let (id, label, focus) = match action {
            SqlAction::Read(SqlMode::Run) => ("postgres-run", run_label(engine, editor.field.read(cx)), &editor.run_focus),
            SqlAction::Read(SqlMode::Explain) => ("postgres-explain", sql_scope::explain_label(field), &editor.explain_focus),
            SqlAction::Check => ("postgres-check-sql", t("Check SQL"), &editor.check_focus),
            SqlAction::Script => ("postgres-run-script", t("Run script"), &editor.script_focus),
        };
        let icon = match action {
            SqlAction::Read(SqlMode::Run) => "play",
            SqlAction::Read(SqlMode::Explain) => "list-tree",
            SqlAction::Script => "file-text",
            SqlAction::Check => "circle-check",
        };
        let primary = matches!(action, SqlAction::Read(SqlMode::Run)) && enabled && editor.parameter_prompt.is_none();
        let identity = editor.field.entity_id();
        let activate = move |page: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
            if page.postgres.session.as_ref().is_some_and(|session| session.sql_active() && session.sql.field.entity_id() == identity) {
                match action {
                    SqlAction::Read(mode) => page.execute_postgres_sql(mode, window, cx),
                    SqlAction::Check => page.check_postgres_sql(window, cx),
                    SqlAction::Script => page.execute_postgres_script(window, cx),
                }
            }
        };
        let mut semantic = Control::new(t("Database Manager"), id, accesskit::Role::Button, label).focus(focus.clone());
        semantic.disabled = !enabled;
        if enabled {
            semantic = semantic.on_entity(cx.entity().downgrade(), activate);
        }
        div()
            .id(id)
            .debug_selector(move || id.into())
            .relative()
            .track_focus(&focus.clone().tab_stop(enabled))
            .border_1()
            .border_color(c(if primary { p.accent } else { p.border }))
            .when(primary, |button| button.bg(c(p.accent)).text_color(c(p.on_accent)))
            .focus(|button| button.border_color(c(if primary { p.on_accent } else { p.accent })))
            .rounded(px(theme::radius::SM))
            .w(px(26.))
            .justify_center()
            .h(px(26.))
            .flex_none()
            .flex()
            .items_center()
            .child(control(semantic))
            .child(ui::icon(
                icon,
                14.,
                if primary {
                    p.on_accent
                } else if enabled {
                    p.text
                } else {
                    p.text_muted
                },
            ))
            .tooltip(move |_, cx| cx.new(|_| Tooltip(label.into())).into())
            .when_else(
                enabled,
                |button| {
                    button
                        .cursor_pointer()
                        .hover(|button| if primary { button.opacity(0.9) } else { button.bg(c(p.surface_hover)) })
                        .when(matches!(action, SqlAction::Read(_) | SqlAction::Check), |button| {
                            // Keep the editor's caret and selection until the click captures the statement.
                            button.block_mouse_except_scroll().on_mouse_down(gpui::MouseButton::Left, |_, window, _| window.prevent_default())
                        })
                        .on_click(cx.listener(move |page, event: &gpui::ClickEvent, window, cx| {
                            if !event.is_keyboard() {
                                activate(page, window, cx);
                            }
                        }))
                        .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                            if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                                cx.stop_propagation();
                                activate(page, window, cx);
                            }
                        }))
                },
                |button| button.text_color(c(p.text_muted)),
            )
    }
}
