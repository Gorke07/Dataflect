//! Reviewed, parameterized table edits for a native server session.

use super::{
    driver::{
        ApplyError,
        sql_server::{self, RowEditApplyError, RowEditError, RowEditIssue},
    },
    workspace::edit_ui::{Draft, ReviewedEdit},
    *,
};

enum ReviewDrafts {
    Batch(Vec<driver::EditDraft>),
    SqlServer(Vec<sql_server::RowEditDraft>),
}

#[derive(Debug)]
enum EditRejection {
    Batch,
    SqlServer(RowEditIssue),
}

enum EditError {
    NotStarted(driver::ProbeError),
    Rejected(EditRejection),
    OutcomeUnknown,
}

impl From<ApplyError> for EditError {
    fn from(error: ApplyError) -> Self {
        match error {
            ApplyError::NotStarted(error) => Self::NotStarted(error),
            ApplyError::Rejected => Self::Rejected(EditRejection::Batch),
            ApplyError::OutcomeUnknown => Self::OutcomeUnknown,
        }
    }
}

impl From<RowEditApplyError> for EditError {
    fn from(error: RowEditApplyError) -> Self {
        match error {
            RowEditApplyError::NotStarted(error) => Self::NotStarted(error),
            RowEditApplyError::Rejected(issue) => Self::Rejected(EditRejection::SqlServer(issue)),
            RowEditApplyError::OutcomeUnknown => Self::OutcomeUnknown,
        }
    }
}

impl DatabasePage {
    pub(super) fn postgres_edit_allowed(&self) -> bool {
        self.postgres_edit_available() && self.postgres.row_edits_available()
    }

    fn postgres_edit_available(&self) -> bool {
        if self.choosing_file || self.postgres.running() || self.postgres.picker.is_some() {
            return false;
        }
        let Some(session) = self.postgres.session.as_ref() else { return false };
        session.data_active()
            && session.data.selected.as_ref().is_some_and(|relation| relation.kind == "table")
            && session.data.preview.is_some()
            && session.profile.as_ref().is_some_and(|profile| profile.endpoint == session.endpoint && profile.ca == session.ca)
            && !session.data.edit.outcome_unknown
    }

    pub(super) fn begin_postgres_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.postgres_edit_allowed() || !cx.global::<Settings>().database_enabled {
            return;
        }
        let Some(session) = self.postgres.session.as_mut() else { return };
        if session.data.edit.armed {
            if session.can_disarm_active_edits() {
                session.disarm_active_edits();
                cx.notify();
            }
            return;
        }
        match session.endpoint.engine {
            Engine::Mysql => self.check_mysql_edit_table(window, cx),
            Engine::SqlServer => self.check_sqlserver_edit_table(window, cx),
            Engine::Postgres => self.enable_postgres_row_edits(window, cx),
            // Unreachable: `postgres_edit_allowed` refuses CockroachDB, ClickHouse, DuckDB and Redis, which have no row edits.
            Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => {}
        }
    }

    fn check_sqlserver_edit_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.postgres.session.as_ref() else { return };
        let Some((profile, _)) = session.profile.as_ref().and_then(row_write_profile) else { return };
        let Some(relation) = session.data.selected.clone() else { return };
        let owner = session.data_identity();
        let revision = session.data.edit.revision;
        let password = session.password.clone();
        let (id, token) = self.postgres.start_work(WorkKind::CheckingEditEligibility);
        let task = cx.background_spawn(async move {
            let store = profiles::Store::open_default()?;
            store.with_current_sqlserver_row_profile(&profile, || {
                let structure = driver::structure(profile.endpoint.clone(), password, profile.ca.as_deref(), &relation, &token)?;
                sql_server::RowEditTarget::from_structure(&structure)
            })
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(id) {
                    return;
                }
                if let Some(session) =
                    page.postgres.session.as_mut().filter(|session| session.data_identity() == owner && session.data.edit.revision == revision)
                {
                    match result {
                        Ok(Ok(target)) => {
                            session.data.edit.sqlserver_target = Some(target);
                            page.enable_postgres_row_edits(window, cx);
                        }
                        Ok(Err(driver::ProbeError::Rejected)) => page.postgres.notice = Some(Notice::SqlServerEditTableUnsupported),
                        Ok(Err(error)) => page.postgres.notice = Some(Notice::Failed(error)),
                        Err(error) => page.postgres.notice = Some(profile_write_error(error.as_ref())),
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn check_mysql_edit_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.postgres.session.as_ref() else { return };
        let Some((profile, environment)) = session.profile.as_ref().and_then(write_profile) else { return };
        let Some(relation) = session.data.selected.clone() else { return };
        let owner = session.data_identity();
        let revision = session.data.edit.revision;
        let password = session.password.clone();
        let (id, token) = self.postgres.start_work(WorkKind::CheckingEditEligibility);
        let task = cx.background_spawn(async move {
            let store = profiles::Store::open_default()?;
            store.with_current_profile(&profile, || {
                driver::check_row_edits(profile.endpoint.clone(), password, profile.ca.as_deref(), environment, &relation, &token)
            })
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(id) {
                    return;
                }
                if let Some(session) =
                    page.postgres.session.as_mut().filter(|session| session.data_identity() == owner && session.data.edit.revision == revision)
                {
                    match result {
                        Ok(Ok(has_primary_key)) => {
                            session.data.edit.has_verified_primary_key = has_primary_key;
                            page.enable_postgres_row_edits(window, cx);
                        }
                        Ok(Err(driver::ProbeError::Rejected)) => page.postgres.notice = Some(Notice::MysqlEditTableUnsupported),
                        Ok(Err(error)) => page.postgres.notice = Some(Notice::Failed(error)),
                        Err(error) => page.postgres.notice = Some(profile_write_error(error.as_ref())),
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn enable_postgres_row_edits(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.postgres_edit_allowed() || !cx.global::<Settings>().database_enabled {
            return;
        }
        if let Some(session) = &mut self.postgres.session {
            session.arm_edits();
            window.focus(&session.focus_handle(cx));
            cx.notify();
        }
    }

    pub(super) fn review_postgres_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.postgres_edit_allowed() || !cx.global::<Settings>().database_enabled {
            return;
        }
        let Some(session) = self.postgres.session.as_mut().filter(|session| session.data.edit.armed) else { return };
        let Some((profile, environment)) = session.profile.as_ref().and_then(row_write_profile) else { return };
        let Some((relation, preview)) = session.data.selected.as_ref().cloned().zip(session.data.preview.as_ref()) else { return };
        if session.data.edit.drafts.is_empty() {
            return;
        }
        session.data.edit.reviewed = None;
        let drafts = if session.endpoint.engine == Engine::SqlServer {
            session
                .data
                .edit
                .drafts
                .iter()
                .map(|draft| match draft {
                    Draft::SqlServerUpdate { draft, .. } => Some(draft.clone()),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()
                .map(ReviewDrafts::SqlServer)
        } else {
            session
                .data
                .edit
                .drafts
                .iter()
                .map(|draft| match draft {
                    Draft::Update { row, column, replacement } => driver::EditDraft::new(preview, *row, *column, replacement.as_deref()),
                    Draft::Insert { values } => driver::EditDraft::insert(values.clone()),
                    Draft::Delete { row } => driver::EditDraft::delete(preview, *row),
                    Draft::SqlServerUpdate { .. } => Err(driver::ProbeError::Rejected),
                })
                .collect::<Result<Vec<_>, _>>()
                .ok()
                .map(ReviewDrafts::Batch)
        };
        let Some(drafts) = drafts else {
            self.postgres.notice = Some(Notice::EditReviewRejected);
            cx.notify();
            return;
        };
        let password = session.password.clone();
        let owner = session.data_identity();
        let revision = session.data.edit.revision;
        let (id, token) = self.postgres.start_work(WorkKind::ReviewingEdits);
        let task = cx.background_spawn(async move {
            let store = profiles::Store::open_default()?;
            match drafts {
                ReviewDrafts::Batch(drafts) => store.with_current_profile(&profile, || {
                    driver::plan_update(profile.endpoint.clone(), password, profile.ca.as_deref(), environment, &relation, drafts, &token)
                        .map(ReviewedEdit::Batch)
                        .map_err(RowEditError::Driver)
                }),
                ReviewDrafts::SqlServer(drafts) => store.with_current_sqlserver_row_profile(&profile, || {
                    sql_server::review_row_edits(profile.endpoint.clone(), &password, profile.ca.as_deref(), environment, &relation, drafts, &token)
                        .map(ReviewedEdit::SqlServer)
                }),
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |page, _, cx| {
                if !page.postgres.finish_work(id) {
                    return;
                }
                let Some(session) = page.postgres.session.as_mut().filter(|session| session.data_identity() == owner && session.data.edit.revision == revision)
                else {
                    return;
                };
                match result {
                    Ok(Ok(review)) => session.data.edit.reviewed = Some(review),
                    Ok(Err(RowEditError::Driver(driver::ProbeError::Rejected))) => page.postgres.notice = Some(Notice::EditReviewRejected),
                    Ok(Err(RowEditError::Driver(error))) => page.postgres.notice = Some(Notice::Failed(error)),
                    Ok(Err(RowEditError::Rejected(issue))) => page.postgres.notice = Some(sqlserver_edit_notice(issue, Notice::EditReviewRejected)),
                    Err(error) => page.postgres.notice = Some(profile_write_error(error.as_ref())),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn apply_postgres_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.postgres_edit_allowed() || !cx.global::<Settings>().database_enabled {
            return;
        }
        let Some(session) = self.postgres.session.as_mut().filter(|session| session.data.edit.armed) else { return };
        let Some((profile, environment)) = session.profile.as_ref().and_then(row_write_profile) else { return };
        let Some(relation) = session.data.selected.clone() else { return };
        let Some(review) = session.data.edit.reviewed.take() else { return };
        let password = session.password.clone();
        let owner = session.data_identity();
        let request = session.data.browse.request.clone();
        let (id, token) = self.postgres.start_work(WorkKind::ApplyingEdits);
        let task = cx.background_spawn(async move {
            let result = audit_approved_write(
                audit::Operation::RowEdit,
                &profile,
                || {
                    let store = profiles::Store::open_default()?;
                    match &review {
                        ReviewedEdit::Batch(review) => store.with_current_profile(&profile, || {
                            driver::apply_update(profile.endpoint.clone(), password.clone(), profile.ca.as_deref(), environment, review, &token)
                                .map_err(EditError::from)
                        }),
                        ReviewedEdit::SqlServer(review) => store.with_current_sqlserver_row_profile(&profile, || {
                            sql_server::apply_row_edit(&profile.endpoint, &password, profile.ca.as_deref(), environment, review, &token)
                                .map_err(EditError::from)
                        }),
                    }
                },
                |result| match result {
                    Ok(()) => audit::Outcome::Applied,
                    Err(EditError::NotStarted(error)) => audit_not_started(error),
                    Err(EditError::Rejected(_)) => audit::Outcome::Rejected,
                    Err(EditError::OutcomeUnknown) => audit::Outcome::Unknown,
                },
            );
            let refresh = matches!(result, Ok(Ok(())))
                .then(|| driver::browse_object_ordered(profile.endpoint, password, profile.ca.as_deref(), &relation, &request, &token));
            (relation, review, result, refresh)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (relation, review, result, refresh) = task.await;
            this.update_in(cx, |page, _, cx| {
                if !page.postgres.finish_work(id) {
                    return;
                }
                let Some(session) = page.postgres.session.as_mut().filter(|session| session.data_identity() == owner) else { return };
                match result {
                    Ok(Ok(())) => {
                        session.data.edit.clear();
                        if session.endpoint.engine == Engine::SqlServer {
                            session.invalidate_written_table(&relation);
                        }
                        if let Some(Ok((preview, time_order))) = refresh {
                            session.set_preview(preview);
                            session.data.browse.request.time_order = time_order;
                            page.postgres.notice = Some(Notice::EditApplied);
                        } else {
                            session.data.preview = None;
                            page.postgres.notice = Some(Notice::EditAppliedReloadFailed);
                        }
                    }
                    Ok(Err(EditError::NotStarted(error))) => {
                        session.data.edit.reviewed = Some(review);
                        page.postgres.notice = Some(Notice::Failed(error));
                    }
                    Ok(Err(EditError::Rejected(rejection))) => {
                        page.postgres.notice = Some(match rejection {
                            EditRejection::Batch => Notice::EditApplyRejected,
                            EditRejection::SqlServer(issue) => sqlserver_edit_notice(issue, Notice::EditApplyRejected),
                        });
                    }
                    Ok(Err(EditError::OutcomeUnknown)) => {
                        session.data.edit.armed = false;
                        session.data.edit.outcome_unknown = true;
                        session.data.edit.unknown_preview = session.data.preview.clone();
                        session.data.edit.reviewed = Some(review);
                        page.postgres.notice = Some(Notice::EditOutcomeUnknown);
                    }
                    Err(error) => {
                        if error.downcast_ref::<audit::Unavailable>().is_some() || error.downcast_ref::<audit_delivery::Unavailable>().is_some() {
                            session.data.edit.reviewed = Some(review);
                        }
                        page.postgres.notice = Some(profile_write_error(error.as_ref()));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn reload_postgres_after_unknown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.postgres.running() || self.postgres.picker.is_some() || self.choosing_file || !cx.global::<Settings>().database_enabled {
            return;
        }
        let Some(session) = self.postgres.session.as_ref().filter(|session| session.data.edit.outcome_unknown) else { return };
        let Some(relation) = session.data.selected.clone() else { return };
        let owner = session.data_identity();
        let request = session.data.browse.request.clone();
        let (endpoint, ca, password) = (session.endpoint.clone(), session.ca.clone(), session.password.clone());
        let (id, token) = self.postgres.start_work(WorkKind::ReconcilingEdits);
        let task = cx.background_spawn(async move { driver::browse_object_ordered(endpoint, password, ca.as_deref(), &relation, &request, &token) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |page, _, cx| {
                if !page.postgres.finish_work(id) {
                    return;
                }
                let Some(session) = page.postgres.session.as_mut().filter(|session| session.data_identity() == owner) else { return };
                match result {
                    Ok((preview, time_order)) => {
                        session.set_preview(preview);
                        session.data.browse.request.time_order = time_order;
                        session.data.edit.unknown_reloaded = true;
                    }
                    Err(_) => page.postgres.notice = Some(Notice::EditOutcomeUnknown),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}

pub(super) fn write_profile(profile: &Profile) -> Option<(Profile, driver::WriteEnvironment)> {
    if !profile.endpoint.engine.supports_full_workspace() {
        return None;
    }
    row_write_profile(profile)
}

/// The profile and environment of a reviewed SQL write: SQL Server writes as its row edits do.
pub(super) fn sql_write_profile(profile: &Profile) -> Option<(Profile, driver::WriteEnvironment)> {
    if profile.endpoint.engine == Engine::SqlServer { row_write_profile(profile) } else { write_profile(profile) }
}

fn row_write_profile(profile: &Profile) -> Option<(Profile, driver::WriteEnvironment)> {
    let environment = match profile.environment {
        Environment::Development => driver::WriteEnvironment::Development,
        Environment::Staging => driver::WriteEnvironment::Staging,
        Environment::Production | Environment::Unclassified => return None,
    };
    Some((profile.clone(), environment))
}

fn sqlserver_edit_notice(issue: RowEditIssue, default: Notice) -> Notice {
    match issue {
        RowEditIssue::Stale => Notice::SqlServerEditStale,
        RowEditIssue::Unsupported => Notice::SqlServerEditTableUnsupported,
        RowEditIssue::RequiresReviewPrivileges => Notice::SqlServerEditPrivileges,
        RowEditIssue::Cancelled => Notice::Failed(driver::ProbeError::Cancelled),
        RowEditIssue::InvalidRequest | RowEditIssue::Rejected => default,
    }
}

pub(super) fn audit_approved_write<T>(
    operation: audit::Operation,
    profile: &Profile,
    action: impl FnOnce() -> gpui::Result<T>,
    outcome: impl FnOnce(&T) -> audit::Outcome,
) -> gpui::Result<T> {
    audit_approved_write_at(operation, &profile.endpoint, profile.environment, action, outcome)
}

pub(super) fn audit_approved_write_at<T>(
    operation: audit::Operation,
    endpoint: &Endpoint,
    environment: Environment,
    action: impl FnOnce() -> gpui::Result<T>,
    outcome: impl FnOnce(&T) -> audit::Outcome,
) -> gpui::Result<T> {
    let ticket = audit_delivery::start(operation, endpoint, environment)?;
    let result = action();
    let status = match &result {
        Ok(result) => outcome(result),
        Err(error) if error.downcast_ref::<policy::Denied>().is_some() => audit::Outcome::Denied,
        Err(_) => audit::Outcome::NotStarted,
    };
    // The durable start remains evidence of an unfinished audit update.
    // Preserve the independently confirmed database result in the UI.
    let _ = ticket.finish(status);
    result
}

pub(super) fn audit_not_started(error: &driver::ProbeError) -> audit::Outcome {
    if *error == driver::ProbeError::PolicyDenied { audit::Outcome::Denied } else { audit::Outcome::NotStarted }
}
