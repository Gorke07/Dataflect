//! Discover and bind parameters to the SQL operation that requested them.

use super::*;
use crate::workbench::database_glue::sql_parameters::{Action, Bindings, Form, Scope};

struct Attempt {
    mode: SqlMode,
    input: ReadInput,
}

impl Attempt {
    fn matches_editor(&self, editor: &Editor, engine: Engine, cx: &App) -> bool {
        editor.field.read(cx).text() == self.input.draft && editor.read_input(engine, cx).ok().flatten().as_ref() == Some(&self.input)
    }
}

enum Execution {
    Statement(Attempt),
    Script(script::Attempt),
}

pub(super) struct Prompt {
    execution: Execution,
    form: Form,
}

impl Prompt {
    pub(super) fn script(attempt: script::Attempt, names: Vec<String>, cx: &mut Context<DatabasePage>) -> Option<Self> {
        Some(Self { execution: Execution::Script(attempt), form: Form::new(Scope::Server, names, cx)? })
    }

    pub(super) fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.form.focus_handle(cx)
    }

    pub(super) fn render(&self, owner: EntityId, p: &Palette, cx: &mut Context<DatabasePage>) -> impl IntoElement {
        let submit = match &self.execution {
            Execution::Statement(Attempt { mode: SqlMode::Run, .. }) => t("Run with parameters"),
            Execution::Statement(Attempt { mode: SqlMode::Explain, .. }) => t("Explain with parameters"),
            Execution::Script(_) => t("Run script with parameters"),
        };
        let form_owner = self.form.owner();
        self.form.render(submit, p, cx, move |action, page, window, cx| page.postgres_parameter_action(owner, form_owner, action, window, cx))
    }
}

impl DatabasePage {
    pub(in crate::workbench::database_glue::postgres) fn execute_postgres_sql(&mut self, mode: SqlMode, window: &mut Window, cx: &mut Context<Self>) {
        self.execute_postgres_sql_with_bindings(mode, None, window, cx);
    }

    pub(in crate::workbench::database_glue::postgres) fn execute_postgres_sql_with_bindings(
        &mut self,
        mode: SqlMode,
        bindings: Option<Bindings>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.document_switch_allowed(cx) {
            return;
        }
        let Some(session) = self.postgres.session.as_mut().filter(|session| session.sql_active() && !session.sql.write_panel_open()) else { return };
        session.sql.parameter_prompt = None;
        let input = match session.sql.read_input(session.endpoint.engine, cx) {
            Ok(Some(input)) => input,
            Ok(None) => {
                cx.notify();
                return;
            }
            Err(()) => {
                session.sql.set_error(sql_scope::unavailable().into());
                cx.notify();
                return;
            }
        };
        self.start_postgres_sql_read(Attempt { mode, input }, bindings, window, cx);
    }

    fn postgres_parameter_action(&mut self, owner: EntityId, form_owner: EntityId, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        if !self.document_switch_allowed(cx) {
            return;
        }
        let Some(session) =
            self.postgres.session.as_mut().filter(|session| session.sql_active() && session.sql.field.entity_id() == owner && !session.sql.write_panel_open())
        else {
            return;
        };
        let sql = &mut session.sql;
        let Some(prompt) = sql.parameter_prompt.as_mut().filter(|prompt| prompt.form.owner() == form_owner) else { return };
        match action {
            Action::ToggleNull(index) => prompt.form.toggle_null(index),
            Action::Cancel => {
                sql.parameter_prompt = None;
                window.focus(&sql.field.focus_handle(cx));
            }
            Action::Run => {
                let Some(bindings) = prompt.form.bindings(cx) else { return };
                let Some(prompt) = sql.parameter_prompt.take() else { return };
                window.focus(&sql.field.focus_handle(cx));
                match prompt.execution {
                    Execution::Statement(attempt) if attempt.matches_editor(sql, session.endpoint.engine, cx) => {
                        self.start_postgres_sql_read(attempt, Some(bindings), window, cx);
                    }
                    Execution::Script(attempt) if attempt.matches_editor(sql, cx) => {
                        self.start_postgres_script(attempt, Some(bindings), window, cx);
                    }
                    _ => sql.set_error(t("SQL changed. Run it again to review its parameters.").into()),
                }
            }
        }
        cx.notify();
    }

    fn start_postgres_sql_read(&mut self, attempt: Attempt, bindings: Option<Bindings>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.postgres.session.as_mut() else { return };
        session.sql.field.update(cx, |field, cx| field.dismiss_sql_suggestions(cx));
        let connection = session.connection_id();
        let owner = session.sql.field.entity_id();
        let (endpoint, ca, password) = (session.endpoint.clone(), session.ca.clone(), session.password.clone());
        session.sql.clear_error();
        let (id, token) = self.postgres.start_work(WorkKind::Sql(attempt.mode));
        let cancellation = token.clone();
        let started = std::time::Instant::now();
        let task = self.spawn_sql_read(
            move || {
                let explain = attempt.mode == SqlMode::Explain;
                let statement = attempt.input.statement();
                let (sql, range) =
                    if endpoint.engine.supports_full_workspace() && !explain && attempt.input.at_cursor && attempt.input.draft.trim() != statement {
                        (attempt.input.draft.as_str(), Some(attempt.input.range.clone()))
                    } else {
                        (statement, None)
                    };
                let request = driver::SqlRead { sql, range, explain, values: bindings.as_ref().map(|binding| &binding.values) };
                let result = driver::sql_preview(endpoint, password, ca.as_deref(), request, &token);
                (attempt, bindings.map(|binding| binding.names).unwrap_or_default(), result)
            },
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let (attempt, parameters, result) = task.await;
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(id) {
                    return;
                }
                let Some(session) = page.postgres.session.as_mut().filter(|session| session.connection_id() == connection) else { return };
                if cancellation.is_cancelled() || matches!(&result, Err(driver::ProbeError::Cancelled)) {
                    page.postgres.notice = Some(Notice::QueryCancelled);
                    cx.notify();
                    return;
                }
                match result {
                    Ok(driver::SqlOutcome::Preview(preview)) => {
                        session.set_sql_result(owner, attempt.mode, preview, attempt.input.statement().to_owned(), parameters);
                        if let Some(editor) = session.sql_editor_mut(owner).filter(|_| attempt.mode == SqlMode::Run) {
                            editor.set_elapsed(started.elapsed());
                        }
                    }
                    Ok(driver::SqlOutcome::Parameters(names)) => {
                        let active = session.sql_active() && session.sql.field.entity_id() == owner;
                        let engine = session.endpoint.engine;
                        if let Some(sql) = session.sql_editor_mut(owner)
                            && attempt.matches_editor(sql, engine, cx)
                            && let Some(form) = Form::new(Scope::Server, names, cx)
                        {
                            if active {
                                window.focus(&form.focus_handle(cx));
                            }
                            sql.parameter_prompt = Some(Prompt { execution: Execution::Statement(attempt), form });
                        }
                    }
                    Err(error) => {
                        let rejected = error == driver::ProbeError::Rejected;
                        let notice = Notice::Failed(error);
                        let message = if session.endpoint.engine == Engine::SqlServer
                            && (rejected || matches!(notice, Notice::Failed(driver::ProbeError::ReadIssue(driver::ReadIssue::SyntaxError))))
                        {
                            sql_server_query_scope()
                        } else if session.endpoint.engine == Engine::Redis && rejected {
                            redis_query_scope()
                        } else if session.endpoint.engine == Engine::MongoDb && rejected {
                            mongodb_query_scope()
                        } else if rejected {
                            t("The server rejected the statement. Check the SQL and connection permissions.")
                        } else {
                            notice.label()
                        };
                        if let Some(sql) = session.sql_editor_mut(owner) {
                            sql.set_error(message.into());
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
}
