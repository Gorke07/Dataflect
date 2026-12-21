//! Review and apply verified additive schema changes.

use std::sync::Arc;

use futures::{StreamExt as _, channel::mpsc};

use super::*;
use driver::{MigrationApplyError, MigrationEndpoint, MigrationIssue, MigrationReviewError, MigrationStep, ReviewedMigration};

#[path = "workbench_database_schema_migration_progress.rs"]
mod progress;

/// The durable comparison-time snapshot must still match when the first ALTER starts.
#[derive(Clone)]
pub(super) struct PreviousProgress {
    key: String,
    record: Arc<Result<Option<progress::Record>, progress::Unavailable>>,
}

impl PreviousProgress {
    pub(super) fn read(endpoint: &Endpoint, schema: &str) -> Option<Self> {
        (endpoint.engine == Engine::Mysql).then(|| {
            let key = progress::scope_key(endpoint, schema);
            let record = Arc::new(progress::read(&key));
            Self { key, record }
        })
    }

    fn available(&self) -> bool {
        self.record.is_ok()
    }
}

pub(super) struct Flow {
    scope: Option<Scope>,
    stage: Stage,
}

struct Scope {
    pair: Pair,
    source_schema: String,
    target_schema: String,
    groups: Vec<Vec<MigrationStep>>,
    previous: Option<PreviousProgress>,
}

enum Stage {
    Preview,
    Preparing,
    Reviewed(Vec<ReviewedMigration>),
    Applying(Vec<progress::Group>),
    Finished(Finished),
}

struct Finished {
    outcome: Outcome,
    groups: Vec<progress::Group>,
}

impl Finished {
    fn new(outcome: Outcome) -> Self {
        Self { outcome, groups: Vec::new() }
    }
}

enum Outcome {
    Applied(usize),
    Conflict,
    Blocked(String),
    Unknown,
}

impl Flow {
    pub(super) fn new(pair: Pair, source_schema: String, target_schema: String, previous: Option<PreviousProgress>) -> Option<Self> {
        if pair.source_profile.is_none() || edit::sql_write_profile(&pair.target.profile).is_none() {
            return None;
        }
        // The MySQL and SQL Server drivers migrate only between direct connections.
        if pair.target_login.endpoint.engine != Engine::Postgres
            && (pair.source_login.endpoint.ssh_bastion.is_some() || pair.target_login.endpoint.ssh_bastion.is_some())
        {
            return None;
        }
        let scope = Scope { pair, source_schema, target_schema, groups: Vec::new(), previous };
        Some(Self { scope: Some(scope), stage: Stage::Preview })
    }

    pub(super) fn eligible(&self, policy: &policy::Policy) -> bool {
        self.scope.as_ref().is_some_and(|scope| {
            let profile = &scope.pair.target.profile;
            policy.allows_sql_write(&profile.endpoint, profile.environment)
        })
    }

    pub(super) fn progress_available(&self) -> bool {
        self.scope.as_ref().and_then(|scope| scope.previous.as_ref()).is_none_or(PreviousProgress::available)
    }

    pub(super) fn reviewed(&self) -> bool {
        matches!(self.stage, Stage::Reviewed(_))
    }

    pub(super) fn finished(&self) -> bool {
        matches!(self.stage, Stage::Finished(_))
    }
}

impl Scope {
    fn source(&self) -> MigrationEndpoint<'_> {
        let login = &self.pair.source_login;
        MigrationEndpoint { endpoint: &login.endpoint, password: &login.password, ca: login.ca.as_deref(), schema: &self.source_schema }
    }

    fn target(&self) -> MigrationEndpoint<'_> {
        let login = &self.pair.target_login;
        MigrationEndpoint { endpoint: &login.endpoint, password: &login.password, ca: login.ca.as_deref(), schema: &self.target_schema }
    }

    fn groups(&self) -> Vec<progress::Group> {
        self.groups.iter().map(|steps| progress::Group { table: steps[0].table.clone(), changes: steps.len(), state: progress::State::Pending }).collect()
    }
}

impl DatabasePage {
    pub(super) fn begin_migration_review(&mut self, report_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(report) = self.postgres.schema_report.as_mut().filter(|report| report.id == report_id && report.view == ReportView::Migration) else {
            return;
        };
        let Some(migration) = &report.migration else { return };
        let Some(groups) = migration.preview.apply_groups_for(&|statement| migration.includes(statement)) else { return };
        let Some(flow) =
            report.apply.as_mut().filter(|flow| matches!(flow.stage, Stage::Preview) && flow.eligible(&self.postgres.policy) && flow.progress_available())
        else {
            return;
        };
        let Some(mut scope) = flow.scope.take() else { return };
        scope.groups = groups;
        flow.stage = Stage::Preparing;
        report.view = ReportView::Review;
        reset_report_scroll(report, window);
        let (work, token) = self.postgres.start_work(WorkKind::ReviewingSchemaMigration);
        let task = cx.background_spawn(async move {
            let engine = scope.pair.target_login.endpoint.engine;
            let result = scope.pair.ensure_current().map_err(|error| Outcome::Blocked(error.notice().label().to_owned())).and_then(|()| {
                let (_, env) = edit::sql_write_profile(&scope.pair.target.profile).ok_or_else(policy_blocked)?;
                if !scope.pair.target.store.allows_sql_write(&scope.pair.target.profile) {
                    return Err(policy_blocked());
                }
                let mut receipts = Vec::with_capacity(scope.groups.len());
                for steps in &scope.groups {
                    let receipt =
                        driver::review_migration(scope.source(), scope.target(), env, steps, &token).map_err(|error| Outcome::review_error(engine, error))?;
                    scope.pair.ensure_current().map_err(|error| Outcome::Blocked(error.notice().label().to_owned()))?;
                    receipts.push(receipt);
                }
                Ok(receipts)
            });
            (scope, result)
        });
        cx.spawn_in(window, async move |page, cx| {
            let (scope, result) = task.await;
            page.update_in(cx, |page, _, cx| {
                if page.postgres.finish_work(work)
                    && let Some(flow) = page.postgres.schema_report.as_mut().filter(|report| report.id == report_id).and_then(|report| report.apply.as_mut())
                {
                    flow.scope = Some(scope);
                    flow.stage = match result {
                        Ok(review) => Stage::Reviewed(review),
                        Err(outcome) => Stage::Finished(Finished::new(outcome)),
                    };
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn back_to_migration_preview(&mut self, report_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(report) = self.postgres.schema_report.as_mut().filter(|report| report.id == report_id && report.view == ReportView::Review) else {
            return;
        };
        let Some(flow) = report.apply.as_mut().filter(|flow| flow.reviewed()) else { return };
        flow.stage = Stage::Preview;
        report.view = ReportView::Migration;
        reset_report_scroll(report, window);
        cx.notify();
    }

    pub(super) fn confirm_schema_migration(&mut self, report_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(report) = self.postgres.schema_report.as_mut().filter(|report| report.id == report_id && report.view == ReportView::Review) else {
            return;
        };
        let Some(flow) = report.apply.as_mut().filter(|flow| flow.reviewed() && flow.eligible(&self.postgres.policy)) else { return };
        let Some(scope) = flow.scope.take() else { return };
        let active_groups = if scope.groups.len() > 1 { scope.groups() } else { Vec::new() };
        let Stage::Reviewed(review) = std::mem::replace(&mut flow.stage, Stage::Applying(active_groups)) else { return };
        reset_report_scroll(report, window);
        let (work, token) = self.postgres.start_work(WorkKind::ApplyingSchemaMigration);
        let (progress_tx, mut progress_rx) = mpsc::unbounded();
        let task = cx.background_spawn(async move {
            let outcome = apply(&scope, &review, &token, |index, state| {
                let _ = progress_tx.unbounded_send((index, state));
            });
            (scope, outcome)
        });
        cx.spawn_in(window, async move |page, cx| {
            while let Some((index, state)) = progress_rx.next().await {
                page.update_in(cx, |page, _, cx| {
                    if let Some(flow) = page.postgres.schema_report.as_mut().filter(|report| report.id == report_id).and_then(|report| report.apply.as_mut())
                        && let Stage::Applying(groups) = &mut flow.stage
                        && let Some(group) = groups.get_mut(index)
                    {
                        group.state = state;
                        cx.notify();
                    }
                })
                .ok();
            }
            let (scope, outcome) = task.await;
            page.update_in(cx, |page, _, cx| {
                if page.postgres.finish_work(work)
                    && let Some(flow) = page.postgres.schema_report.as_mut().filter(|report| report.id == report_id).and_then(|report| report.apply.as_mut())
                {
                    flow.scope = Some(scope);
                    flow.stage = Stage::Finished(outcome);
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn compare_schema_migration_again(&mut self, report_id: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(flow) = self.postgres.schema_report.as_ref().filter(|report| report.id == report_id).and_then(|report| report.apply.as_ref()) else {
            return;
        };
        if flow.finished()
            && let Some(scope) = &flow.scope
        {
            self.read_schema_comparison(scope.pair.clone(), scope.source_schema.clone(), scope.target_schema.clone(), window, cx);
        }
    }
}

fn apply(scope: &Scope, receipts: &[ReviewedMigration], token: &QueryCancellation, mut checkpointed: impl FnMut(usize, progress::State)) -> Finished {
    let engine = scope.pair.target_login.endpoint.engine;
    // PostgreSQL and SQL Server apply the whole review in one transaction and return one receipt.
    if matches!(engine, Engine::Postgres | Engine::SqlServer)
        && let [review] = receipts
    {
        return Finished::new(apply_one(scope, review, token));
    }
    let mut groups = scope.groups();
    let Some(previous) = scope.previous.as_ref() else {
        return Finished::new(progress_unavailable());
    };
    let Ok(prior_record) = previous.record.as_ref() else {
        return Finished::new(progress_unavailable());
    };
    if groups.len() != receipts.len() {
        return Finished::new(progress_unavailable());
    }
    let Ok(mut run) = progress::Run::start(&previous.key, prior_record.as_ref(), &groups) else {
        return Finished::new(progress_unavailable());
    };

    let mut applied = 0;
    for (index, (group, review)) in groups.iter_mut().zip(receipts).enumerate() {
        if token.is_cancelled() {
            return Finished { outcome: Outcome::issue(engine, MigrationIssue::Cancelled), groups };
        }
        if run.set(index, progress::State::Started).is_err() {
            return Finished { outcome: progress_unavailable(), groups };
        }
        checkpointed(index, progress::State::Started);
        let outcome = apply_one(scope, review, token);
        group.state = match &outcome {
            Outcome::Applied(count) => {
                applied += count;
                progress::State::Applied
            }
            Outcome::Unknown => progress::State::Unknown,
            Outcome::Conflict | Outcome::Blocked(_) => progress::State::Stopped,
        };
        if run.set(index, group.state).is_err() {
            return Finished { outcome: progress_unavailable(), groups };
        }
        checkpointed(index, group.state);
        if !matches!(outcome, Outcome::Applied(_)) {
            return Finished { outcome, groups };
        }
    }
    Finished { outcome: Outcome::Applied(applied), groups }
}

fn apply_one(scope: &Scope, review: &ReviewedMigration, token: &QueryCancellation) -> Outcome {
    let Some((profile, environment)) = edit::sql_write_profile(&scope.pair.target.profile) else { return policy_blocked() };
    let result = edit::audit_approved_write(
        audit::Operation::Migration,
        &profile,
        || {
            scope.pair.target.store.with_current_sql_write_profile(&profile, || {
                scope.pair.ensure_current().ok()?;
                Some(driver::apply_migration(scope.source(), scope.target(), environment, review, token))
            })
        },
        |result| match result {
            Some(Ok(_)) => audit::Outcome::Applied,
            Some(Err(MigrationApplyError::NotStarted(error))) => edit::audit_not_started(error),
            Some(Err(MigrationApplyError::Conflict | MigrationApplyError::Rejected(_))) => audit::Outcome::Rejected,
            Some(Err(MigrationApplyError::OutcomeUnknown)) => audit::Outcome::Unknown,
            None => audit::Outcome::NotStarted,
        },
    );
    match result {
        Ok(Some(Ok(count))) => Outcome::Applied(count),
        Ok(Some(Err(MigrationApplyError::NotStarted(error)))) => Outcome::Blocked(Notice::Failed(error).label().to_owned()),
        Ok(Some(Err(MigrationApplyError::Conflict))) => Outcome::Conflict,
        Ok(Some(Err(MigrationApplyError::Rejected(issue)))) => Outcome::issue(profile.endpoint.engine, issue),
        Ok(Some(Err(MigrationApplyError::OutcomeUnknown))) => Outcome::Unknown,
        Ok(None) => Outcome::Blocked(Notice::SchemaCompareProfileChanged.label().to_owned()),
        Err(error) => Outcome::Blocked(profile_write_error(error.as_ref()).label().to_owned()),
    }
}

fn progress_unavailable() -> Outcome {
    Outcome::Blocked(t("Migration progress could not be saved or verified. Compare the schemas again.").to_owned())
}

fn policy_blocked() -> Outcome {
    Outcome::Blocked(Notice::Failed(driver::ProbeError::PolicyDenied).label().to_owned())
}

impl Outcome {
    fn review_error(engine: Engine, error: MigrationReviewError) -> Self {
        match error {
            MigrationReviewError::Driver(error) => Self::Blocked(Notice::Failed(error).label().to_owned()),
            MigrationReviewError::Issue(issue) => Self::issue(engine, issue),
        }
    }

    fn issue(engine: Engine, issue: MigrationIssue) -> Self {
        let sqlserver = engine == Engine::SqlServer;
        match issue {
            MigrationIssue::Stale => Self::Conflict,
            MigrationIssue::LockUnavailable => Self::Blocked(t("The target tables are busy. Compare again before applying.").to_owned()),
            MigrationIssue::EventTriggers if sqlserver => Self::Blocked(
                t("The target has enabled DDL triggers on the database or server. Apply the changes separately after reviewing their effects.").to_owned(),
            ),
            MigrationIssue::EventTriggers => {
                Self::Blocked(t("The target has enabled DDL event triggers. Apply the changes separately after reviewing their effects.").to_owned())
            }
            MigrationIssue::SourceUnavailable | MigrationIssue::TargetUnavailable => {
                Self::Blocked(t("A compared schema could not be verified. Check the connections and compare again.").to_owned())
            }
            // SQL Server needs ALTER to add the column and both definition permissions to rule out DDL triggers.
            MigrationIssue::RequiresReviewPrivileges if sqlserver => Self::Blocked(
                t("The target login needs ALTER permission on the table, and VIEW ANY DEFINITION and VIEW DEFINITION to rule out DDL triggers.").to_owned(),
            ),
            MigrationIssue::RequiresReviewPrivileges => {
                Self::Blocked(t("The target role needs permission to inspect, lock, and alter this InnoDB table.").to_owned())
            }
            MigrationIssue::InvalidRequest | MigrationIssue::UnsupportedPlan | MigrationIssue::Failed => {
                Self::Blocked(t("The migration could not be completed. Compare the schemas again.").to_owned())
            }
            MigrationIssue::Cancelled => Self::Blocked(t("Database operation cancelled.").to_owned()),
            MigrationIssue::CommitUnconfirmed => Self::Unknown,
        }
    }

    fn text(&self) -> String {
        match self {
            Self::Applied(count) => tn("{} schema change applied.", "{} schema changes applied.", *count, &[]),
            Self::Conflict => t("The compared schema changed. Compare again before applying.").into(),
            Self::Blocked(message) => message.clone(),
            Self::Unknown => t("The commit could not be confirmed. Compare the target before retrying.").into(),
        }
    }
}

pub(super) fn render(report: &Report, policy: &policy::Policy, p: &Palette) -> gpui::Div {
    let panel = div().flex().flex_col().flex_none().min_w_0().gap(px(8.));
    let Some(flow) = &report.apply else { return panel };
    let panel = panel.child(div().flex().flex_col().gap(px(2.)).child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(t("Target"))).child(
        report_note("postgres-reviewed-migration-target", report.review_target.clone(), p).debug_selector(|| "postgres-reviewed-migration-target".into()),
    ));
    let panel = match &flow.stage {
        Stage::Reviewed(review) => {
            let sql = review.iter().map(ReviewedMigration::sql).collect::<Vec<_>>().join("\n");
            let count = review.iter().map(ReviewedMigration::change_count).sum();
            let mysql = flow.scope.as_ref().is_some_and(|s| s.pair.target_login.endpoint.engine == Engine::Mysql);
            let lock_note = match (mysql, review.len() > 1) {
                (true, true) => t("Each table applies in one instant ALTER TABLE statement. Earlier tables can commit before a later table stops."),
                (true, false) => t("The target table stays locked through one instant ALTER TABLE statement."),
                (false, _) => t("The target tables are locked while the transaction applies the changes."),
            };
            panel
                .child(report_note("postgres-reviewed-migration-count", tn("{} reviewed change", "{} reviewed changes", count, &[]), p))
                .child(report_note("postgres-reviewed-migration-locks", lock_note.into(), p))
                .when_some(flow.scope.as_ref().filter(|scope| scope.groups.len() > 1), |panel, scope| {
                    panel.child(render_groups(&scope.groups(), GroupView::Current, p))
                })
                .when(!flow.eligible(policy), |panel| panel.child(render_policy_denied(p)))
                .child(
                    div()
                        .id("postgres-reviewed-migration-script")
                        .debug_selector(|| "postgres-reviewed-migration-script".into())
                        .relative()
                        .flex_none()
                        .min_w_0()
                        .p(px(9.))
                        .border_1()
                        .border_color(c(p.border))
                        .bg(c(p.surface))
                        .font_family(ui::MONO_FONT)
                        .whitespace_normal()
                        .child(control(
                            Control::text(t("Database Manager"), "postgres-reviewed-migration-script", accesskit::Role::Document, t("Reviewed SQL"))
                                .value(sql.clone()),
                        ))
                        .child(sql),
                )
        }
        Stage::Applying(groups) if !groups.is_empty() => panel.child(render_groups(groups, GroupView::Applying, p)),
        Stage::Finished(finished) => panel
            .child(
                report_note("postgres-migration-apply-outcome", finished.outcome.text(), p)
                    .debug_selector(|| "postgres-migration-apply-outcome".into())
                    .when(!matches!(finished.outcome, Outcome::Applied(_)), |note| note.text_color(c(p.danger))),
            )
            .when(finished.groups.len() > 1, |panel| {
                let applied = finished.groups.iter().filter(|group| matches!(group.state, progress::State::Applied)).count();
                panel
                    .child(report_note("postgres-migration-group-summary", tf("{} of {} tables applied.", &[&applied, &finished.groups.len()]), p))
                    .child(render_groups(&finished.groups, GroupView::Current, p))
            }),
        _ => panel,
    };
    if let Some(migration) = &report.migration { panel.child(render_migration_manual(&migration.preview, p)) } else { panel }
}

pub(super) fn render_previous_progress(previous: &PreviousProgress, p: &Palette) -> Option<gpui::Div> {
    match previous.record.as_ref() {
        Ok(Some(record)) if record.groups.len() > 1 || record.groups.iter().any(|group| !matches!(group.state, progress::State::Applied)) => {
            let heading = t("Previous schema apply");
            Some(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .child(
                        div()
                            .relative()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(control(Control::text(t("Database Manager"), "postgres-previous-migration", accesskit::Role::Heading, heading)))
                            .child(heading),
                    )
                    .child(render_groups(&record.groups, GroupView::Previous, p)),
            )
        }
        Err(_) => Some(report_note("postgres-migration-progress-unavailable", progress_unavailable().text(), p)),
        Ok(_) => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GroupView {
    Current,
    Applying,
    Previous,
}

fn render_groups(groups: &[progress::Group], view: GroupView, p: &Palette) -> gpui::Div {
    let prefix = if view == GroupView::Previous { "postgres-previous-migration-group" } else { "postgres-migration-group" };
    div().flex().flex_col().gap(px(4.)).children(groups.iter().enumerate().map(|(index, group)| {
        let id = format!("{prefix}-{index}");
        let status = match group.state {
            progress::State::Pending => t("Not attempted"),
            progress::State::Started if view == GroupView::Applying => t("Applying"),
            progress::State::Started | progress::State::Unknown => t("Commit unconfirmed"),
            progress::State::Applied => t("Applied"),
            progress::State::Stopped => t("Stopped"),
        };
        let changes = tn("{} change", "{} changes", group.changes, &[]);
        let label = format!("{} · {changes} · {status}", display_text(&group.table));
        div()
            .relative()
            .flex_none()
            .min_w_0()
            .text_color(c(p.text_muted))
            .whitespace_normal()
            .child(control(Control::text(t("Database Manager"), id.clone(), accesskit::Role::Label, label.clone())))
            .child(label)
            .debug_selector(move || id.clone())
    }))
}

pub(super) fn render_policy_denied(p: &Palette) -> gpui::Div {
    report_note("postgres-migration-policy-denied", t("The target's write policy prevents applying these changes.").into(), p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_issues_name_the_sql_server_permissions_and_triggers() {
        let _language = crate::i18n::LangGuard::set("en");
        let text = |engine, issue| Outcome::issue(engine, issue).text();
        assert_eq!(
            text(Engine::SqlServer, MigrationIssue::RequiresReviewPrivileges),
            "The target login needs ALTER permission on the table, and VIEW ANY DEFINITION and VIEW DEFINITION to rule out DDL triggers."
        );
        assert_eq!(
            text(Engine::SqlServer, MigrationIssue::EventTriggers),
            "The target has enabled DDL triggers on the database or server. Apply the changes separately after reviewing their effects."
        );
        for engine in [Engine::Postgres, Engine::Mysql] {
            assert_eq!(
                text(engine, MigrationIssue::RequiresReviewPrivileges),
                "The target role needs permission to inspect, lock, and alter this InnoDB table."
            );
            assert_eq!(
                text(engine, MigrationIssue::EventTriggers),
                "The target has enabled DDL event triggers. Apply the changes separately after reviewing their effects."
            );
        }
        assert!(matches!(Outcome::issue(Engine::SqlServer, MigrationIssue::Stale), Outcome::Conflict));
        assert!(matches!(Outcome::issue(Engine::SqlServer, MigrationIssue::CommitUnconfirmed), Outcome::Unknown));
    }
}
