//! Read two saved table scopes and compare typed rows by a complete primary key.

use std::sync::Arc;

use super::{Failure as JobFailure, *};
use crate::workbench::database_glue::{
    postgres::data_compare_model::{self as model, Comparison, DifferenceKind},
    transfer_journal as journal,
};
use driver::{DataScanCursor, DataScanError, DataScanIssue, DataSnapshotError, DataSnapshotIssue, RemoteRelation};

#[path = "workbench_database_postgres_data_compare_ui.rs"]
mod view;

#[path = "workbench_database_postgres_data_jobs.rs"]
pub(in crate::workbench::database_glue::postgres) mod jobs;
#[path = "workbench_database_postgres_data_reconcile.rs"]
mod reconciliation;
#[path = "workbench_database_postgres_data_transfer.rs"]
mod transfer;

#[cfg(test)]
#[path = "workbench_database_postgres_data_compare_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "workbench_database_postgres_data_transfer_tests.rs"]
mod transfer_tests;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Side {
    Source,
    Target,
}

#[derive(Clone)]
pub(super) struct SavedJobTarget {
    expected: Arc<journal::Job>,
    pub(super) relation: RemoteRelation,
}

impl SavedJobTarget {
    pub(super) fn current(&self) -> bool {
        journal::Store::open_default()
            .and_then(|store| store.status(&self.expected.spec.scope))
            .is_ok_and(|(job, _)| job.is_some_and(|job| job.same_id(&self.expected)))
    }
}

pub(in crate::workbench::database_glue::postgres) struct OpenTransferJob {
    profiles: Store,
    source_profile: Profile,
    source_relation: RemoteRelation,
    target_profile: Profile,
    target: SavedJobTarget,
}

pub(in crate::workbench::database_glue::postgres) fn transfer_job_changed_notice() -> Notice {
    Notice::DataComparison(t("The saved transfer job changed. Open Transfer jobs again.").to_owned())
}

impl OpenTransferJob {
    pub(in crate::workbench::database_glue::postgres) fn current(&self) -> bool {
        self.target.current() && self.profiles.load().is_ok_and(|profiles| profiles.contains(&self.source_profile) && profiles.contains(&self.target_profile))
    }

    fn locate(job: journal::Job) -> Result<Self, JobFailure> {
        let store = journal::Store::open_default().map_err(|_| JobFailure::TransferJobChanged)?;
        if !matches!(store.job_is_running(&job.spec.scope), Ok(false)) {
            return Err(JobFailure::TransferJobChanged);
        }
        let (current, _) = store.status(&job.spec.scope).map_err(|_| JobFailure::TransferJobChanged)?;
        let current = current.filter(|current| current.same_id(&job)).ok_or(JobFailure::TransferJobChanged)?;
        let profiles = Store::open_default().map_err(|_| JobFailure::TransferJobProfilesChanged)?;
        let entries = profiles.load().map_err(|_| JobFailure::TransferJobProfilesChanged)?;
        let location = jobs::locate(&current, &entries).ok_or(JobFailure::TransferJobProfilesChanged)?;
        Ok(Self {
            profiles,
            source_profile: location.source_profile.clone(),
            source_relation: location.source_table,
            target_profile: location.target_profile.clone(),
            target: SavedJobTarget { expected: Arc::new(current), relation: location.target_table },
        })
    }
}

pub(super) enum Failure {
    Catalog,
    Snapshot(Side, DataSnapshotError),
    Scan(Side, DataScanError),
    Incompatible(model::CompareError),
}

impl From<model::CompareError> for JobFailure {
    fn from(error: model::CompareError) -> Self {
        Self::Data(Failure::Incompatible(error))
    }
}

impl Failure {
    pub(super) fn notice(self) -> Notice {
        match self {
            Self::Catalog => Notice::DataComparison(t("The target connection has no accessible tables to compare.").to_owned()),
            Self::Snapshot(_, DataSnapshotError::Issue(DataSnapshotIssue::Cancelled) | DataSnapshotError::Driver(driver::ProbeError::Cancelled)) => {
                Notice::Failed(driver::ProbeError::Cancelled)
            }
            Self::Snapshot(side, error) => {
                let detail = match error {
                    DataSnapshotError::Driver(error) => Notice::Failed(error).label().to_owned(),
                    DataSnapshotError::Issue(issue) => match issue {
                        DataSnapshotIssue::UnsupportedKey => t("This table requires a complete primary key with supported types."),
                        DataSnapshotIssue::UnsupportedType => t("This table contains a column type that cannot be compared exactly."),
                        DataSnapshotIssue::TargetUnavailable => t("The table could not be read. Check its name and permissions."),
                        DataSnapshotIssue::Limit => t("The table exceeds the comparison limits. A complete snapshot is required."),
                        _ => t("Could not read a consistent table snapshot."),
                    }
                    .to_owned(),
                };
                snapshot_notice(side, &detail)
            }
            Self::Scan(_, DataScanError::Issue(DataScanIssue::Cancelled) | DataScanError::Driver(driver::ProbeError::Cancelled)) => {
                Notice::Failed(driver::ProbeError::Cancelled)
            }
            Self::Scan(side, error) => {
                let detail = match error {
                    DataScanError::Driver(error) => Notice::Failed(error).label().to_owned(),
                    DataScanError::Issue(issue) => match issue {
                        DataScanIssue::Stale => t("The table layout changed during the scan. Compare the tables again."),
                        DataScanIssue::UnsupportedKey => t("Large tables require a primary key with supported integer columns or PostgreSQL UUID columns."),
                        DataScanIssue::UnsupportedType => t("This table contains a column type that cannot be compared exactly."),
                        DataScanIssue::TargetUnavailable => t("The table could not be read. Check its name and permissions."),
                        DataScanIssue::Limit => t("A page contains more data than the comparison supports."),
                        _ => t("Could not read a consistent table snapshot."),
                    }
                    .to_owned(),
                };
                snapshot_notice(side, &detail)
            }
            Self::Incompatible(error) => {
                let detail = match error {
                    model::CompareError::DifferentEngine => t("The selected tables use different database engines.").to_owned(),
                    model::CompareError::DifferentColumns => t("The selected tables have different columns.").to_owned(),
                    model::CompareError::IncompatibleColumn(column) => tf("The column {} has different types on the two tables.", &[&display_text(&column)]),
                    model::CompareError::DifferentPrimaryKey => t("The selected tables have different primary keys.").to_owned(),
                    model::CompareError::DuplicateKey => t("A table reported duplicate primary key values. Comparison was stopped.").to_owned(),
                    model::CompareError::ReadFailed => return Notice::Failed(driver::ProbeError::DriverFailed),
                };
                Notice::DataComparison(detail)
            }
        }
    }
}

fn snapshot_notice(side: Side, detail: &str) -> Notice {
    Notice::DataComparison(match side {
        Side::Source => tf("Source table · {}", &[&detail]),
        Side::Target => tf("Target table · {}", &[&detail]),
    })
}

pub(in crate::workbench::database_glue::postgres) struct Report {
    id: u64,
    owner: EntityId,
    scope: Intent,
    source: String,
    target: String,
    comparison: Comparison,
    transfer: Option<transfer::Transfer>,
    filter: Option<DifferenceKind>,
    selected: Option<usize>,
    close: FocusHandle,
    list_focus: FocusHandle,
    detail_focus: FocusHandle,
    filter_focus: [FocusHandle; 4],
    list_scroll: ScrollHandle,
    detail_scroll: ScrollHandle,
}

impl Report {
    pub(in crate::workbench::database_glue::postgres) fn is_paged(&self) -> bool {
        self.comparison.paged
    }

    pub(in crate::workbench::database_glue::postgres) fn focus_handle(&self) -> FocusHandle {
        self.transfer.as_ref().and_then(transfer::Transfer::focus_handle).unwrap_or_else(|| self.list_focus.clone())
    }

    fn visible_rows(&self) -> impl Iterator<Item = usize> + '_ {
        self.comparison.differences.iter().enumerate().filter(|(_, row)| self.filter.is_none_or(|filter| filter == row.kind)).map(|(index, _)| index)
    }
}

/// Whether a comparison of this engine's tables may run: the full workspace, or SQL Server, whose tables are compared by
/// key-ordered pages and snapshots.
fn compare_offered(engine: Engine) -> bool {
    engine.supports_full_workspace() || engine == Engine::SqlServer
}

/// Whether a comparison offers no transfer: SQL Server has no transfer journal or reviewed transfer yet, so its pages carry
/// no layout revision, and no row or deletion is offered.
fn transfer_closed(engine: Engine) -> bool {
    engine == Engine::SqlServer
}

fn compare_source(session: &Session) -> Option<(&RemoteRelation, u64)> {
    let engine = session.endpoint.engine;
    if !compare_offered(engine) || !session.data_active() || session.data.preview.is_none() || session.data.edit.has_pending() {
        return None;
    }
    Some((session.data.selected.as_ref().filter(|object| object.kind == "table")?, session.data.id))
}

impl DatabasePage {
    pub(in crate::workbench::database_glue::postgres) fn open_saved_transfer_job(&mut self, job: journal::Job, window: &mut Window, cx: &mut Context<Self>) {
        if !self.document_switch_allowed(cx)
            || self.postgres.navigation_blocked()
            || self.sqlite_edit_navigation_blocked()
            || self.sqlite_import_blocks_navigation()
        {
            return;
        }
        self.dismiss_postgres_picker(window, cx);
        if !driver::available() {
            self.postgres.notice = Some(Notice::Failed(driver::ProbeError::Unavailable));
            cx.notify();
            return;
        }
        let (id, _) = self.postgres.start_work(WorkKind::Credentials);
        let task = cx.background_spawn(async move { OpenTransferJob::locate(job) });
        cx.spawn_in(window, async move |this, cx| {
            let job = task.await;
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(id) || !page.document_switch_allowed(cx) {
                    return;
                }
                match job {
                    Ok(job) if page.postgres.session.as_ref().is_some_and(|session| session.profile.as_ref() == Some(&job.source_profile)) => {
                        page.compare_saved_transfer_source(job, window, cx);
                    }
                    Ok(job) => page.read_postgres_credential_for_job(job.profiles.clone(), job.source_profile.clone(), Some(job), window, cx),
                    Err(error) => page.postgres.notice = Some(error.notice()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(in crate::workbench::database_glue::postgres) fn compare_saved_transfer_source(
        &mut self,
        job: OpenTransferJob,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.document_switch_allowed(cx) {
            return;
        }
        let Some(session) = self.postgres.session.as_ref().filter(|session| session.profile.as_ref() == Some(&job.source_profile)) else { return };
        let owner = session.connection_id();
        let login = Login { endpoint: session.endpoint.clone(), password: session.password.clone(), ca: session.ca.clone() };
        self.compare_job(
            owner,
            WorkKind::Reading,
            move |token| {
                if !job.current() {
                    return Err(JobFailure::TransferJobChanged);
                }
                let preview =
                    driver::browse_object(login.endpoint, login.password, login.ca.as_deref(), &job.source_relation, &driver::BrowseRequest::default(), &token)
                        .map_err(JobFailure::Driver)?;
                Ok((job, preview))
            },
            move |page, (job, preview), window, cx| {
                let Some(session) = page.postgres.session.as_mut().filter(|session| session.profile.as_ref() == Some(&job.source_profile)) else { return };
                if !session.open_data(job.source_relation.clone(), cx) {
                    page.postgres.notice = Some(Notice::DataTabLimit);
                    return;
                }
                session.show_data();
                if session.data.preview.is_none() {
                    session.set_preview(preview);
                }
                let intent = Intent::Data { relation: job.source_relation, document: session.data.id };
                page.postgres.clear_comparison_reports();
                page.read_comparison_target_credential(
                    Target { owner, store: job.profiles, profile: job.target_profile, intent, saved_job: Some(job.target) },
                    window,
                    cx,
                );
            },
            window,
            cx,
        );
    }

    pub(in crate::workbench::database_glue) fn can_compare_remote_data(&self, cx: &App) -> bool {
        self.document_switch_allowed(cx)
            && !self.postgres.comparison_open()
            && self.postgres.session.as_ref().filter(|session| !session.endpoint.client_identity_required()).and_then(compare_source).is_some()
    }

    pub(in crate::workbench::database_glue) fn begin_remote_data_compare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_compare_remote_data(cx) {
            return;
        }
        let Some(session) = &self.postgres.session else { return };
        let Some((relation, document)) = compare_source(session) else { return };
        self.start_comparison(session.connection_id(), Intent::Data { relation: relation.clone(), document }, window, cx);
    }

    pub(super) fn read_data_comparison_targets(&mut self, pair: Pair, window: &mut Window, cx: &mut Context<Self>) {
        let owner = pair.target.owner;
        self.compare_job(
            owner,
            WorkKind::ReadingDataTargets,
            move |token| {
                pair.ensure_current()?;
                let login = &pair.target_login;
                let catalog = driver::objects(login.endpoint.clone(), login.password.clone(), login.ca.as_deref(), &token).map_err(JobFailure::Driver)?;
                pair.ensure_current()?;
                let tables: Vec<_> = catalog.relations.into_iter().filter(|item| item.kind == "table").collect();
                if tables.is_empty() {
                    return Err(JobFailure::Data(Failure::Catalog));
                }
                Ok((pair, tables, catalog.more))
            },
            |page, (pair, tables, limited), window, cx| page.pick_data_comparison_target(pair, tables, limited, window, cx),
            window,
            cx,
        );
    }

    fn pick_data_comparison_target(&mut self, pair: Pair, tables: Vec<RemoteRelation>, limited: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Intent::Data { relation, .. } = &pair.target.intent else { return };
        if self.compare_session(pair.target.owner, cx).is_none_or(|session| !pair.target.intent.current(session)) {
            return;
        }
        let items = tables.iter().map(|table| pick_item(&relation_label(table), None)).collect();
        let initial = tables
            .iter()
            .position(|item| item == relation)
            .or_else(|| tables.iter().position(|item| item.name == relation.name))
            .map(|index| Pick::Item { source: 0, index });
        let title = tf("Target table on {}", &[&pair.target.profile.name]);
        let picker = cx.new(|cx| {
            let picker = Picker::new(vec![Source::List { prefix: "", items }], &title, "", initial, cx);
            if limited { picker.with_message(t("Only the first 1,000 visible catalog objects are listed.")) } else { picker }
        });
        let mut pair = Some(pair);
        self.set_postgres_picker(
            picker,
            move |page, _, choice, window, cx| {
                page.dismiss_postgres_picker(window, cx);
                if let Pick::Item { source: 0, index } = choice
                    && let Some(table) = tables.get(index)
                    && let Some(pair) = pair.take()
                {
                    page.compare_selected_tables(pair, table.clone(), window, cx);
                }
            },
            window,
            cx,
        );
    }

    pub(super) fn compare_selected_tables(&mut self, pair: Pair, target_table: RemoteRelation, window: &mut Window, cx: &mut Context<Self>) {
        let owner = pair.target.owner;
        let Intent::Data { relation, .. } = &pair.target.intent else { return };
        if !self.document_switch_allowed(cx) || self.compare_session(owner, cx).is_none_or(|session| !pair.target.intent.current(session)) {
            return;
        }
        let source = table_label(pair.source_profile.as_ref(), &pair.source_login.endpoint, relation, &self.postgres.policy);
        let target = table_label(Some(&pair.target.profile), &pair.target_login.endpoint, &target_table, &self.postgres.policy);
        let scope = pair.target.intent.clone();
        let source_table = relation.clone();
        self.compare_job(
            owner,
            WorkKind::ComparingData,
            move |token| {
                pair.ensure_current()?;
                let transfer_closed = transfer_closed(pair.target_login.endpoint.engine);
                let destination = reconciliation::scope(&pair.target_login.endpoint, &target_table);
                let store = journal::Store::open_default().ok();
                let identity = jobs::identity(&pair, &source_table, &target_table);
                let mut source_reader = DataPageReader::new(&pair.source_login, &source_table, &token);
                let mut target_reader = DataPageReader::new(&pair.target_login, &target_table, &token);
                let mut read_source = |cursor: Option<&DataScanCursor>| {
                    pair.ensure_current()?;
                    source_reader.read(cursor).map_err(|error| JobFailure::Data(Failure::Scan(Side::Source, error)))
                };
                let mut read_target = |cursor: Option<&DataScanCursor>| {
                    pair.ensure_current()?;
                    target_reader.read(cursor).map_err(|error| JobFailure::Data(Failure::Scan(Side::Target, error)))
                };
                // The journal's scopes name only PostgreSQL and MySQL tables: a SQL Server table has no transfer to recover.
                let lot = store.as_ref().filter(|_| !transfer_closed).and_then(|store| {
                    let (job, pending) = store.status(&destination).ok()?;
                    Some((store, job, pending))
                });
                if let Some(saved) = &pair.target.saved_job
                    && !lot.as_ref().is_some_and(|(_, job, _)| {
                        job.as_ref().is_some_and(|job| job.same_id(&saved.expected) && identity.as_deref() == Some(job.spec.identity.as_str()))
                    })
                {
                    return Err(JobFailure::TransferJobChanged);
                }
                let recovery = match lot {
                    Some((store, _, Some(pending))) if !pending.is_job() && pair.target.saved_job.is_none() => {
                        reconciliation::inspect(store, pending, &pair, &target_table, &token)
                    }
                    Some((store, Some(mut job), pending)) => {
                        let same_pair = identity.as_deref() == Some(job.spec.identity.as_str());
                        let unresolved = match pending.filter(|pending| pending.is_job()) {
                            Some(pending) if same_pair => match reconciliation::inspect_job(store, pending, &pair, &source_table, &target_table, &token) {
                                reconciliation::JobRecovery::Cleared(next) => {
                                    job = next;
                                    None
                                }
                                reconciliation::JobRecovery::Pending(pending) => Some(pending),
                            },
                            pending => pending,
                        };
                        if same_pair
                            && job.spec.metadata.is_none()
                            && !token.is_cancelled()
                            && let Some(metadata) = jobs::metadata(&pair, &source_table, &target_table)
                            && let Ok(updated) = store.attach_job_metadata(&job, metadata)
                        {
                            job = updated;
                        }
                        let (comparison, ready) = if same_pair && unresolved.is_none() && job.completed < job.spec.groups.len() {
                            let boundary = job.completed.checked_sub(1).and_then(|index| driver::data::Digest::from_hex(&job.spec.groups[index].boundary));
                            match model::compare_paged_for_job(&mut read_source, &mut read_target, boundary, reconciliation::key_digest) {
                                Ok(comparison) => {
                                    let ready = jobs::prepare(&comparison, &pair, &source_table, &target_table, Some(&job));
                                    (comparison, ready)
                                }
                                Err(_) => (Comparison::pending(), None),
                            }
                        } else {
                            (Comparison::pending(), None)
                        };
                        if token.is_cancelled() {
                            return Err(JobFailure::Driver(driver::ProbeError::Cancelled));
                        }
                        pair.ensure_current()?;
                        if pair.target.saved_job.as_ref().is_some_and(|saved| !saved.current()) {
                            return Err(JobFailure::TransferJobChanged);
                        }
                        let saved = jobs::Saved { job, pending: unresolved, ready, same_pair };
                        return Ok((comparison, pair, target_table, reconciliation::Recovery::None, Some(saved)));
                    }
                    _ => reconciliation::Recovery::None,
                };
                if token.is_cancelled() {
                    return Err(JobFailure::Driver(driver::ProbeError::Cancelled));
                }
                pair.ensure_current()?;
                if matches!(recovery, reconciliation::Recovery::Pending(_)) {
                    return Ok((Comparison::pending(), pair, target_table, recovery, None));
                }
                let read = |login: &Login, table: &RemoteRelation, side| {
                    let mut snapshot = driver::data_snapshot(login.endpoint.clone(), login.password.clone(), login.ca.as_deref(), table, &token)
                        .map_err(|error| JobFailure::Data(Failure::Snapshot(side, error)))?;
                    // Without layout revisions no row is offered for transfer and no deletion is reviewed.
                    if transfer_closed {
                        snapshot.layout_revision = None;
                    }
                    Ok(snapshot)
                };
                let comparison = match pair.read_both(|login| read(login, &source_table, Side::Source), |login| read(login, &target_table, Side::Target)) {
                    Ok((source, target)) => model::compare(&source, &target)?,
                    // A table beyond the snapshot limits is read in key-ordered pages, on every engine that scans.
                    Err(JobFailure::Data(Failure::Snapshot(_, DataSnapshotError::Issue(DataSnapshotIssue::Limit)))) => {
                        let comparison = model::compare_paged(read_source, read_target)?;
                        pair.ensure_current()?;
                        comparison
                    }
                    Err(error) => return Err(error),
                };
                Ok((comparison, pair, target_table, recovery, None))
            },
            move |page, (comparison, pair, target_table, recovery, saved), window, cx| {
                if page.compare_session(owner, cx).is_none_or(|session| !scope.current(session)) {
                    return;
                }
                let selected = comparison
                    .differences
                    .iter()
                    .position(|difference| difference.kind == DifferenceKind::Changed)
                    .or_else(|| (!comparison.differences.is_empty()).then_some(0));
                let list_focus = cx.focus_handle();
                let list_scroll = ScrollHandle::new();
                if let Some(index) = selected {
                    list_scroll.scroll_to_item(index);
                }
                let transfer = match (saved, recovery) {
                    (Some(saved), _) => Some(transfer::Transfer::saved_job(pair, target_table, saved, cx)),
                    (None, reconciliation::Recovery::Pending(pending)) => Some(transfer::Transfer::pending(pair, target_table, pending, cx)),
                    (None, recovery) => {
                        if matches!(recovery, reconciliation::Recovery::Verified) {
                            page.postgres.notice =
                                Some(Notice::DataComparison(t("The target contains the expected rows from the previous transfer.").to_owned()));
                        }
                        transfer::Transfer::new(pair, target_table, &comparison, cx)
                    }
                };
                let focus = transfer.as_ref().and_then(transfer::Transfer::focus_handle).unwrap_or_else(|| list_focus.clone());
                window.focus(&focus);
                page.postgres.clear_comparison_reports();
                page.postgres.data_report = Some(Report {
                    id: page.postgres.item_generation,
                    owner,
                    scope,
                    source,
                    target,
                    transfer,
                    comparison,
                    filter: None,
                    selected,
                    close: cx.focus_handle(),
                    list_focus,
                    detail_focus: cx.focus_handle(),
                    filter_focus: std::array::from_fn(|_| cx.focus_handle()),
                    list_scroll,
                    detail_scroll: ScrollHandle::new(),
                });
            },
            window,
            cx,
        );
    }
}

struct DataPageReader<'a> {
    login: &'a Login,
    table: &'a RemoteRelation,
    token: &'a QueryCancellation,
    limit: usize,
}

impl<'a> DataPageReader<'a> {
    fn new(login: &'a Login, table: &'a RemoteRelation, token: &'a QueryCancellation) -> Self {
        Self { login, table, token, limit: driver::MAX_DATA_SCAN_ROWS }
    }

    fn read(&mut self, cursor: Option<&DataScanCursor>) -> Result<driver::DataScanPage, DataScanError> {
        let Login { endpoint, password, ca } = self.login;
        let mut page = adaptive_page(&mut self.limit, |limit| driver::data_scan(endpoint, password, ca.as_deref(), self.table, limit, cursor, self.token))?;
        // A layout revision is what a transfer proves its target with; where no transfer is offered, no page carries one.
        if transfer_closed(endpoint.engine) {
            page.layout_revision = None;
        }
        Ok(page)
    }
}

fn adaptive_page<T>(limit: &mut usize, mut read: impl FnMut(usize) -> Result<T, DataScanError>) -> Result<T, DataScanError> {
    const TIMEOUT_RETRY_ROWS: usize = 128;
    loop {
        match read(*limit) {
            Err(DataScanError::Issue(DataScanIssue::Limit)) if *limit > 1 => *limit /= 2,
            Err(DataScanError::Driver(driver::ProbeError::TimedOut) | DataScanError::Issue(DataScanIssue::Cancelled)) if *limit > TIMEOUT_RETRY_ROWS => {
                // The companion can time out before reaching its byte limit.
                // A real user cancellation is returned as a driver error.
                *limit = TIMEOUT_RETRY_ROWS;
            }
            result => return result,
        }
    }
}

fn relation_label(table: &RemoteRelation) -> String {
    format!("{}.{}", display_text(&table.schema), display_text(&table.name))
}

fn table_label(profile: Option<&Profile>, endpoint: &Endpoint, table: &RemoteRelation, policy: &policy::Policy) -> String {
    scope_label(profile, endpoint, &relation_label(table), policy)
}
