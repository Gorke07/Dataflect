//! Review and apply a single SQL statement from a saved writable connection.

use super::*;
use crate::workbench::database_glue::{
    postgres::driver::{self, ReviewedSqlWrite, SqlWriteApplyError, SqlWriteError, SqlWriteIssue, SqlWriteReviewOutcome},
    sql_parameters,
};

#[path = "workbench_database_postgres_sql_write_ui.rs"]
mod presentation;

#[cfg(test)]
#[path = "workbench_database_postgres_sql_write_tests.rs"]
mod tests;

pub(super) struct Flow {
    stage: Stage,
    button: FocusHandle,
    back: FocusHandle,
    confirm: FocusHandle,
    text: FocusHandle,
    scroll: ScrollHandle,
}

enum Stage {
    Editing,
    Parameters { attempt: Attempt, form: sql_parameters::Form },
    Review { attempt: Attempt, plan: Box<ReviewedSqlWrite> },
    Applying(Scope),
    Result { scope: Scope, message: String, success: bool },
}

struct Attempt {
    profile: Profile,
    draft: String,
    statement: String,
}

impl Attempt {
    fn matches(&self, editor: &Editor, cx: &App) -> bool {
        self.draft == editor.field.read(cx).text() && self.statement == editor.statement(cx)
    }
}

#[derive(Clone)]
struct Scope {
    profile: Profile,
    table: driver::RemoteRelation,
}

#[derive(Clone, Copy)]
enum Action {
    Review,
    Back,
    Confirm,
}

impl Flow {
    pub(super) fn new(cx: &mut Context<DatabasePage>) -> Self {
        Self {
            stage: Stage::Editing,
            button: cx.focus_handle(),
            back: cx.focus_handle(),
            confirm: cx.focus_handle(),
            text: cx.focus_handle().tab_stop(true),
            scroll: ScrollHandle::new(),
        }
    }

    pub(super) fn panel_open(&self) -> bool {
        !matches!(self.stage, Stage::Editing)
    }

    pub(super) fn panel_focus(&self, cx: &App) -> Option<FocusHandle> {
        match &self.stage {
            Stage::Editing => None,
            Stage::Parameters { form, .. } => Some(form.focus_handle(cx)),
            Stage::Applying(_) => Some(self.text.clone()),
            Stage::Review { .. } | Stage::Result { .. } => Some(self.back.clone()),
        }
    }
}

#[cfg(test)]
impl Editor {
    pub(in crate::workbench::database_glue::postgres) fn write_review_for_test(&self) -> Option<&ReviewedSqlWrite> {
        if let Stage::Review { plan, .. } = &self.write.stage { Some(plan.as_ref()) } else { None }
    }

    pub(in crate::workbench::database_glue::postgres) fn write_result_for_test(&self) -> Option<&str> {
        if let Stage::Result { message, .. } = &self.write.stage { Some(message) } else { None }
    }
}

impl DatabasePage {
    pub(super) fn sql_write_profile<'a>(&self, session: &'a Session) -> Option<&'a Profile> {
        let profile = session.profile.as_ref()?;
        (!session.endpoint.client_identity_required()
            && self.postgres.policy.allows_sql_write(&profile.endpoint, profile.environment)
            && session.endpoint == profile.endpoint
            && session.ca == profile.ca)
            .then_some(profile)
    }

    fn activate_sql_write(&mut self, editor: EntityId, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        if !self.document_switch_allowed(cx)
            || !self.postgres.session.as_ref().is_some_and(|session| session.sql_active() && session.sql.field.entity_id() == editor)
        {
            return;
        }
        match action {
            Action::Review => self.review_sql_write(editor, window, cx),
            Action::Confirm => self.confirm_sql_write(editor, window, cx),
            Action::Back => {
                let Some(session) = self.postgres.session.as_mut() else { return };
                session.sql.write.stage = Stage::Editing;
                window.focus(&session.sql.field.focus_handle(cx));
                cx.notify();
            }
        }
    }

    fn review_sql_write(&mut self, editor: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.postgres.session.as_ref().filter(|session| !session.sql.write_panel_open()) else { return };
        let Some((profile, environment)) = self.sql_write_profile(session).and_then(crate::workbench::database_glue::postgres::edit::sql_write_profile) else {
            return;
        };
        let statement = session.sql.statement(cx);
        if statement.trim().is_empty() {
            return;
        }
        let attempt = Attempt { profile, draft: session.sql.field.read(cx).text().to_owned(), statement: statement.to_owned() };
        self.start_sql_write_review(editor, attempt, environment, None, window, cx);
    }

    fn sql_write_parameter_action(
        &mut self,
        editor: EntityId,
        form_owner: EntityId,
        action: sql_parameters::Action,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.document_switch_allowed(cx) {
            return;
        }
        let allowed = self.postgres.session.as_ref().is_some_and(|session| self.sql_write_profile(session).is_some());
        let Some(session) = self.postgres.session.as_mut().filter(|session| session.sql_active() && session.sql.field.entity_id() == editor) else { return };
        let Stage::Parameters { form, .. } = &mut session.sql.write.stage else { return };
        if form.owner() != form_owner {
            return;
        }
        let bindings = match action {
            sql_parameters::Action::ToggleNull(index) => {
                form.toggle_null(index);
                cx.notify();
                return;
            }
            sql_parameters::Action::Cancel => None,
            sql_parameters::Action::Run => {
                let Some(bindings) = form.bindings(cx) else { return };
                Some(bindings)
            }
        };
        let Stage::Parameters { attempt, .. } = std::mem::replace(&mut session.sql.write.stage, Stage::Editing) else { return };
        window.focus(&session.sql.field.focus_handle(cx));
        if let Some(bindings) = bindings {
            if !attempt.matches(&session.sql, cx) {
                session.sql.set_error(t("The SQL changed. Review the current statement before applying.").to_owned());
            } else if let Some((_, environment)) =
                edit::sql_write_profile(&attempt.profile).filter(|(profile, _)| allowed && session.profile.as_ref() == Some(profile))
            {
                self.start_sql_write_review(editor, attempt, environment, Some(bindings), window, cx);
            } else {
                session.sql.set_error(Notice::ProfileWriteChanged.label().to_owned());
            }
        }
        cx.notify();
    }

    fn start_sql_write_review(
        &mut self,
        editor: EntityId,
        attempt: Attempt,
        environment: driver::WriteEnvironment,
        bindings: Option<sql_parameters::Bindings>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = &mut self.postgres.session else { return };
        session.sql.parameter_prompt = None;
        session.sql.clear_error();
        let password = session.password.clone();
        let connection = session.connection_id();
        let (work, token) = self.postgres.start_work(WorkKind::ReviewingSqlWrite);
        let cancellation = token.clone();
        let task = cx.background_spawn(async move {
            let profile = &attempt.profile;
            let result = profiles::Store::open_default().and_then(|store| {
                store.with_current_sql_write_profile(profile, || {
                    driver::review_sql_write(profile.endpoint.clone(), password, profile.ca.as_deref(), environment, &attempt.statement, bindings, &token)
                })
            });
            (attempt, result)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (attempt, result) = task.await;
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(work) {
                    return;
                }
                let Some(session) = page
                    .postgres
                    .session
                    .as_mut()
                    .filter(|session| session.connection_id() == connection && session.sql_active() && session.sql.field.entity_id() == editor)
                else {
                    return;
                };
                if cancellation.is_cancelled() || !cx.global::<Settings>().database_enabled {
                    cx.notify();
                    return;
                }
                let matching = attempt.matches(&session.sql, cx);
                let allowed = session.profile.as_ref() == Some(&attempt.profile)
                    && page.postgres.policy.allows_sql_write(&attempt.profile.endpoint, attempt.profile.environment);
                let error = match result {
                    Ok(Ok(_)) if !matching => Some(t("The SQL changed. Review the current statement before applying.").to_owned()),
                    Ok(Ok(_)) if !allowed => Some(Notice::ProfileWriteChanged.label().to_owned()),
                    Ok(Ok(SqlWriteReviewOutcome::Reviewed(plan))) => {
                        session.sql.write.stage = Stage::Review { attempt, plan };
                        session.sql.write.scroll.set_offset(gpui::point(px(0.), px(0.)));
                        window.focus(&session.sql.write.back);
                        None
                    }
                    Ok(Ok(SqlWriteReviewOutcome::Parameters(names))) => {
                        if let Some(form) = sql_parameters::Form::new(sql_parameters::Scope::Write, names, cx) {
                            window.focus(&form.focus_handle(cx));
                            session.sql.write.stage = Stage::Parameters { attempt, form };
                            None
                        } else {
                            Some(Notice::Failed(driver::ProbeError::InvalidResponse).label().to_owned())
                        }
                    }
                    Ok(Err(error)) => Some(review_error(error)),
                    Err(error) => Some(profile_write_error(error.as_ref()).label().to_owned()),
                };
                if let Some(error) = error {
                    session.sql.set_error(error);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn confirm_sql_write(&mut self, editor: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.postgres.session.as_mut() else { return };
        let Stage::Review { attempt, plan } = &session.sql.write.stage else { return };
        if plan.matched_rows == 0 || !self.postgres.policy.allows_sql_write(&attempt.profile.endpoint, attempt.profile.environment) {
            return;
        }
        let scope = Scope { profile: attempt.profile.clone(), table: plan.object.clone() };
        if !attempt.matches(&session.sql, cx) {
            session.sql.write.stage =
                Stage::Result { scope, message: t("The SQL changed. Review the current statement before applying.").to_owned(), success: false };
            window.focus(&session.sql.write.back);
            cx.notify();
            return;
        }
        let Some((profile, environment)) = crate::workbench::database_glue::postgres::edit::sql_write_profile(&attempt.profile)
            .filter(|(profile, _)| session.profile.as_ref() == Some(profile) && session.endpoint == profile.endpoint && session.ca == profile.ca)
        else {
            return;
        };
        let Stage::Review { plan, .. } = std::mem::replace(&mut session.sql.write.stage, Stage::Applying(scope.clone())) else { return };
        let password = session.password.clone();
        window.focus(&session.sql.write.text);
        let (work, token) = self.postgres.start_work(WorkKind::ApplyingSqlWrite);
        let task = cx.background_spawn(async move {
            edit::audit_approved_write(
                audit::Operation::SqlWrite,
                &profile,
                || {
                    profiles::Store::open_default().and_then(|store| {
                        store.with_current_sql_write_profile(&profile, || {
                            driver::apply_sql_write(profile.endpoint.clone(), password, profile.ca.as_deref(), environment, &plan, &token)
                        })
                    })
                },
                |result| match result {
                    Ok(_) => audit::Outcome::Applied,
                    Err(SqlWriteApplyError::NotStarted(error)) => edit::audit_not_started(error),
                    Err(SqlWriteApplyError::Conflict | SqlWriteApplyError::Rejected(_)) => audit::Outcome::Rejected,
                    Err(SqlWriteApplyError::OutcomeUnknown) => audit::Outcome::Unknown,
                },
            )
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(work) {
                    return;
                }
                let Some(session) = page.postgres.session.as_mut().filter(|session| session.sql.field.entity_id() == editor) else { return };
                if matches!(&result, Ok(Ok(_) | Err(SqlWriteApplyError::OutcomeUnknown | SqlWriteApplyError::Conflict))) {
                    session.invalidate_written_table(&scope.table);
                }
                let success = matches!(result, Ok(Ok(_)));
                let message = match result {
                    Ok(Ok(rows)) => tn("{} row affected.", "{} rows affected.", rows, &[]),
                    Ok(Err(SqlWriteApplyError::Conflict)) => {
                        t("The SQL write conflicted with current data or constraints. The transaction was rolled back.").to_owned()
                    }
                    Ok(Err(SqlWriteApplyError::OutcomeUnknown)) => {
                        t("The database did not confirm the SQL commit. Check the affected rows before running the statement again.").to_owned()
                    }
                    Ok(Err(SqlWriteApplyError::NotStarted(error))) => Notice::Failed(error).label().to_owned(),
                    Ok(Err(SqlWriteApplyError::Rejected(issue))) => issue_description(issue).to_owned(),
                    Err(error) => profile_write_error(error.as_ref()).label().to_owned(),
                };
                session.sql.write.stage = Stage::Result { scope, message, success };
                if cx.global::<Settings>().database_enabled {
                    window.focus(&session.sql.write.back);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}

fn review_error(error: SqlWriteError) -> String {
    match error {
        SqlWriteError::Driver(error) => Notice::Failed(error).label().to_owned(),
        SqlWriteError::Issue(issue) => issue_description(issue).to_owned(),
    }
}

fn issue_description(issue: SqlWriteIssue) -> &'static str {
    match issue {
        SqlWriteIssue::UnsupportedSql => t("Use one supported INSERT, UPDATE, or DELETE with a schema-qualified table."),
        SqlWriteIssue::InvalidParameters => t("Check the SQL write parameters and try again."),
        SqlWriteIssue::UnsupportedTarget => t("The target table does not support reviewed SQL writes."),
        SqlWriteIssue::TargetUnavailable => t("The target table could not be accessed. Check its name and permissions."),
        SqlWriteIssue::Limit => t("The statement exceeds the reviewed SQL write limits."),
        SqlWriteIssue::Cancelled => t("Database operation cancelled."),
        SqlWriteIssue::Conflict => t("The target changed during review. Review the SQL statement again."),
        _ => t("The database rejected the SQL write."),
    }
}
