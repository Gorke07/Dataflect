//! Read-only schema comparison across native server connections.

use std::collections::BTreeMap;

use gpui::{EntityId, ScrollHandle};

use super::{
    profiles::Store,
    schema_compare_model::{self as model, Comparison},
    schema_migration_preview::{self as migration, MigrationPreview},
    workspace::{Session, display_text, structure_ui},
    *,
};

#[path = "workbench_database_postgres_schema_apply.rs"]
mod apply;
#[path = "workbench_database_postgres_data_compare.rs"]
pub(super) mod data;

#[derive(Clone)]
enum Intent {
    Schema,
    SchemaTable(driver::RemoteRelation),
    Data { relation: driver::RemoteRelation, document: u64 },
}

impl Intent {
    fn current(&self, session: &Session) -> bool {
        match self {
            Self::Schema => true,
            Self::SchemaTable(table) => session.catalog.relations.contains(table),
            Self::Data { relation, document } => session.data_active() && session.data.id == *document && session.data.selected.as_ref() == Some(relation),
        }
    }
}

#[derive(Clone)]
struct Target {
    owner: EntityId,
    store: Store,
    profile: Profile,
    intent: Intent,
    saved_job: Option<data::SavedJobTarget>,
}

#[derive(Clone)]
struct Login {
    endpoint: Endpoint,
    password: String,
    ca: Option<String>,
}

#[derive(Clone)]
struct Pair {
    target: Target,
    source_profile: Option<Profile>,
    source_login: Login,
    target_login: Login,
    preferred_schema: Option<String>,
}

impl Pair {
    fn ensure_current(&self) -> Result<(), Failure> {
        let entries = self.target.store.load().map_err(|_| Failure::Profiles)?;
        if entries.contains(&self.target.profile) && self.source_profile.as_ref().is_none_or(|source| entries.contains(source)) {
            Ok(())
        } else {
            Err(Failure::Profiles)
        }
    }

    fn read_both<T: Send>(
        &self,
        source: impl FnOnce(&Login) -> Result<T, Failure> + Send,
        target: impl FnOnce(&Login) -> Result<T, Failure>,
    ) -> Result<(T, T), Failure> {
        self.ensure_current()?;
        let (left, right) = std::thread::scope(|scope| {
            let left = scope.spawn(|| source(&self.source_login));
            let right = target(&self.target_login);
            (left.join(), right)
        });
        self.ensure_current()?;
        let left = left.map_err(|_| Failure::Driver(driver::ProbeError::DriverFailed))?;
        Ok((left?, right?))
    }
}

enum Failure {
    Profiles,
    Driver(driver::ProbeError),
    Comparison,
    Data(data::Failure),
    TransferJobChanged,
    TransferJobProfilesChanged,
}

impl Failure {
    fn notice(self) -> Notice {
        match self {
            Self::Profiles => Notice::SchemaCompareProfileChanged,
            Self::Driver(error) => Notice::Failed(error),
            Self::Comparison => Notice::SchemaComparisonUnavailable,
            Self::Data(error) => error.notice(),
            Self::TransferJobChanged => data::transfer_job_changed_notice(),
            Self::TransferJobProfilesChanged => {
                Notice::DataComparison(t("The saved connections for this transfer job changed. Open Transfer jobs again.").to_owned())
            }
        }
    }
}

pub(super) struct Report {
    id: u64,
    owner: EntityId,
    source: String,
    target: String,
    comparison: Comparison,
    migration: Option<PreparedMigration>,
    apply: Option<apply::Flow>,
    previous_progress: Option<apply::PreviousProgress>,
    review_target: String,
    view: ReportView,
    focus: FocusHandle,
    actions: [FocusHandle; ReportAction::COUNT],
    scroll: ScrollHandle,
}

struct PreparedMigration {
    preview: MigrationPreview,
    sql: SharedString,
    tables: BTreeMap<String, TableSelection>,
    can_apply: bool,
}

struct TableSelection {
    included: bool,
    focus: FocusHandle,
}

impl PreparedMigration {
    fn new(preview: MigrationPreview, cx: &mut Context<DatabasePage>) -> Self {
        let mut tables = BTreeMap::new();
        for statement in &preview.statements {
            tables.entry(statement.table.clone()).or_insert_with(|| TableSelection { included: true, focus: cx.focus_handle() });
        }
        Self { sql: preview.sql().into(), can_apply: preview.apply_groups().is_some(), preview, tables }
    }

    fn includes(&self, statement: &migration::Statement) -> bool {
        self.tables.get(&statement.table).is_some_and(|table| table.included)
    }

    fn toggle(&mut self, table: &str) -> Option<FocusHandle> {
        let selection = self.tables.get_mut(table)?;
        selection.included = !selection.included;
        let focus = selection.focus.clone();
        self.can_apply = self.preview.apply_groups_for(&|statement| self.includes(statement)).is_some();
        self.sql = self.preview.sql_for(&|statement| self.includes(statement)).into();
        Some(focus)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReportView {
    Differences,
    Migration,
    Review,
}

#[derive(Clone, Copy)]
enum ReportAction {
    Migration,
    Differences,
    Copy,
    Close,
    Review,
    BackToPreview,
    Apply,
    CompareAgain,
}

impl ReportAction {
    const COUNT: usize = Self::CompareAgain as usize + 1;

    fn labels(self) -> (&'static str, &'static str) {
        match self {
            Self::Migration => ("postgres-preview-migration", t("Preview migration SQL")),
            Self::Differences => ("postgres-back-to-schema-differences", t("Back to differences")),
            Self::Copy => ("postgres-copy-migration-sql", t("Copy migration SQL")),
            Self::Close => ("postgres-close-schema-comparison", t("Close schema comparison")),
            Self::Review => ("postgres-review-migration", t("Review changes…")),
            Self::BackToPreview => ("postgres-back-to-migration-preview", t("Back to SQL preview")),
            Self::Apply => ("postgres-apply-migration", t("Apply schema changes")),
            Self::CompareAgain => ("postgres-migration-compare-again", t("Compare again")),
        }
    }
}

impl DatabasePage {
    pub(in super::super) fn can_compare_diagram_table(&self, schema: &str, table: &str, cx: &App) -> bool {
        self.document_switch_allowed(cx)
            && self
                .postgres
                .session
                .as_ref()
                .is_some_and(|session| driver::supports_schema_snapshot(session.endpoint.engine) && !session.endpoint.client_identity_required())
            && self.postgres.has_diagram_table(schema, table)
    }

    pub(in super::super) fn compare_diagram_table(&mut self, schema: &str, table: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_compare_diagram_table(schema, table, cx) {
            return;
        }
        let Some(relation) = self.postgres.diagram_table(schema, table).cloned() else { return };
        let Some(owner) = self.postgres.schema_diagram_owner() else { return };
        self.toggle_schema_diagram(window, cx);
        self.start_comparison(owner, Intent::SchemaTable(relation), window, cx);
    }

    pub(in super::super) fn pick_database_comparison(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.document_switch_allowed(cx) {
            return;
        }
        let Some(owner) = self.postgres.session.as_ref().filter(|session| !session.endpoint.client_identity_required()).map(Session::connection_id) else {
            return;
        };
        if !self.can_compare_remote_data(cx) {
            self.start_comparison(owner, Intent::Schema, window, cx);
            return;
        }
        let items = vec![pick_item(t("Compare schemas…"), None), pick_item(t("Compare data…"), None)];
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Compare database"), "", None, cx));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                page.dismiss_postgres_picker(window, cx);
                if page.compare_session(owner, cx).is_none() {
                    return;
                }
                match pick {
                    Pick::Item { source: 0, index: 0 } => page.start_comparison(owner, Intent::Schema, window, cx),
                    Pick::Item { source: 0, index: 1 } => page.begin_remote_data_compare(window, cx),
                    _ => {}
                }
            },
            window,
            cx,
        );
    }

    fn compare_session(&self, owner: EntityId, cx: &App) -> Option<&Session> {
        self.postgres.session.as_ref().filter(|session| {
            driver::supports_schema_snapshot(session.endpoint.engine)
                && session.connection_id() == owner
                && cx.global::<Settings>().database_enabled
                && !self.choosing_file
        })
    }

    fn start_comparison(&mut self, owner: EntityId, intent: Intent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.document_switch_allowed(cx) {
            return;
        }
        let Some(session) = self.compare_session(owner, cx).filter(|session| intent.current(session)) else { return };
        let source = session.endpoint.clone();
        let saved = session.profile.clone();
        self.compare_job(
            owner,
            WorkKind::ChoosingSchemaTarget,
            move |_| {
                let store = Store::open_default().map_err(|_| Failure::Profiles)?;
                let mut profiles = store.load().map_err(|_| Failure::Profiles)?;
                profiles.retain(|profile| {
                    !profile.endpoint.client_identity_required()
                        && profile.endpoint.engine == source.engine
                        && saved.as_ref().map_or(profile.endpoint != source, |entry| profile.id() != entry.id())
                });
                Ok((store, profiles))
            },
            move |page, (store, profiles), window, cx| {
                if profiles.is_empty() {
                    page.postgres.notice = Some(match intent {
                        Intent::Schema | Intent::SchemaTable(_) => Notice::SchemaComparisonNeedsConnection,
                        Intent::Data { .. } => Notice::DataComparison(t("Save another connection for this database engine to compare table data.").to_owned()),
                    });
                } else {
                    page.pick_compare_target(owner, intent, store, profiles, window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn pick_compare_target(&mut self, owner: EntityId, intent: Intent, store: Store, profiles: Vec<Profile>, window: &mut Window, cx: &mut Context<Self>) {
        let items = profiles
            .iter()
            .map(|profile| {
                pick_item(
                    &profile.name,
                    Some(format!(
                        "{} · {}",
                        effective_environment(&self.postgres.policy, &profile.endpoint, profile.environment).label(),
                        ssh::address_label(&profile.endpoint)
                    )),
                )
            })
            .collect();
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Choose a saved target connection"), "", None, cx));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                page.dismiss_postgres_picker(window, cx);
                if let Pick::Item { source: 0, index } = pick
                    && let Some(profile) = profiles.get(index)
                {
                    page.read_comparison_target_credential(
                        Target { owner, store: store.clone(), profile: profile.clone(), intent: intent.clone(), saved_job: None },
                        window,
                        cx,
                    );
                }
            },
            window,
            cx,
        );
    }

    fn read_comparison_target_credential(&mut self, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        if !self.document_switch_allowed(cx)
            || target.profile.endpoint.client_identity_required()
            || self.compare_session(target.owner, cx).is_none_or(|session| !target.intent.current(session))
        {
            return;
        }
        let key = target.store.credential_key(&target.profile);
        let selected = target.clone();
        let (id, _) = self.postgres.start_work(WorkKind::Credentials);
        let check = cx.background_spawn(async move {
            selected.store.load().is_ok_and(|entries| entries.contains(&selected.profile))
                && selected.saved_job.as_ref().is_none_or(data::SavedJobTarget::current)
        });
        cx.spawn_in(window, async move |this, cx| {
            let current = check.await;
            let password = if current {
                let read = this
                    .update_in(cx, |page, _, cx| {
                        (page.postgres.work.as_ref().is_some_and(|work| work.id == id)
                            && page.compare_session(target.owner, cx).is_some_and(|session| target.intent.current(session)))
                        .then(|| cx.read_credentials(&key))
                    })
                    .ok()
                    .flatten();
                match read {
                    Some(read) => read
                        .await
                        .ok()
                        .flatten()
                        .and_then(|(account, bytes)| (account == target.profile.endpoint.user).then_some(bytes))
                        .and_then(|bytes| String::from_utf8(bytes).ok()),
                    None => None,
                }
            } else {
                None
            };
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(id) || page.compare_session(target.owner, cx).is_none_or(|session| !target.intent.current(session)) {
                    return;
                }
                if !current {
                    page.postgres.notice =
                        Some(if target.saved_job.is_some() { Failure::TransferJobChanged.notice() } else { Notice::SchemaCompareProfileChanged });
                } else if let Some(password) = password {
                    page.read_comparison_targets(target, password, window, cx);
                } else {
                    page.prompt_comparison_password(target, window, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn prompt_comparison_password(&mut self, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        let verb = match (&target.intent, &target.saved_job) {
            (_, Some(_)) => t("Open transfer job"),
            (Intent::Schema, None) => t("Choose schemas"),
            (Intent::SchemaTable(_), None) => t("Choose target schema"),
            (Intent::Data { .. }, None) => t("Choose a table"),
        };
        let source = Source::Secret { verb };
        let title = tf("Password for {}", &[&target.profile.name]);
        let picker = cx.new(|cx| Picker::new(vec![source], &title, "", None, cx));
        let mut target = Some(target);
        self.set_postgres_picker(
            picker,
            move |page, picker, _, window, cx| {
                let Some(target) = target.take() else { return };
                let password = picker.read(cx).query().to_owned();
                picker.update(cx, |picker, cx| picker.set_query(String::new(), cx));
                page.dismiss_postgres_picker(window, cx);
                page.read_comparison_targets(target, password, window, cx);
            },
            window,
            cx,
        );
    }

    fn read_comparison_targets(&mut self, target: Target, password: String, window: &mut Window, cx: &mut Context<Self>) {
        if !self.document_switch_allowed(cx) {
            return;
        }
        let owner = target.owner;
        let Some(source) = self.compare_session(owner, cx).filter(|session| target.intent.current(session)) else { return };
        let exact_target = target.saved_job.as_ref().map(|saved| saved.relation.clone());
        let pair = Pair {
            source_login: Login { endpoint: source.endpoint.clone(), password: source.password.clone(), ca: source.ca.clone() },
            target_login: Login { endpoint: target.profile.endpoint.clone(), password, ca: target.profile.ca.clone() },
            source_profile: source.profile.clone(),
            preferred_schema: source.data.selected.as_ref().map(|item| item.schema.clone()),
            target,
        };
        if let Some(table) = exact_target {
            self.verify_saved_transfer_target(pair, table, window, cx);
            return;
        }
        if matches!(pair.target.intent, Intent::Data { .. }) {
            self.read_data_comparison_targets(pair, window, cx);
            return;
        }
        self.compare_job(
            owner,
            WorkKind::ReadingSchemaNames,
            move |token| {
                let names =
                    |login: &Login| driver::schema_names(login.endpoint.clone(), login.password.clone(), login.ca.as_deref(), &token).map_err(Failure::Driver);
                let (source, target) = pair.read_both(names, names)?;
                if source.is_empty() || target.is_empty() || matches!(&pair.target.intent, Intent::SchemaTable(table) if !source.contains(&table.schema)) {
                    return Err(Failure::Comparison);
                }
                Ok((pair, source, target))
            },
            |page, (pair, source, target), window, cx| {
                if let Intent::SchemaTable(table) = &pair.target.intent {
                    let schema = table.schema.clone();
                    page.pick_target_schema(pair, schema, target, window, cx);
                } else {
                    page.pick_source_schema(pair, source, target, window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn verify_saved_transfer_target(&mut self, pair: Pair, table: driver::RemoteRelation, window: &mut Window, cx: &mut Context<Self>) {
        self.compare_job(
            pair.target.owner,
            WorkKind::Connecting,
            move |token| {
                pair.ensure_current()?;
                if !pair.target.saved_job.as_ref().is_some_and(data::SavedJobTarget::current) {
                    return Err(Failure::TransferJobChanged);
                }
                let login = &pair.target_login;
                let verified = driver::verify(login.endpoint.clone(), login.password.clone(), login.ca.as_deref(), &token);
                Ok((pair, table, verified))
            },
            |page, (pair, table, verified), window, cx| match verified {
                Ok(()) => page.compare_selected_tables(pair, table, window, cx),
                Err(error) => {
                    if matches!(error, driver::ProbeError::ReadIssue(driver::ReadIssue::AuthenticationFailed)) {
                        page.prompt_comparison_password(pair.target, window, cx);
                    }
                    page.postgres.notice = Some(Notice::Failed(error));
                }
            },
            window,
            cx,
        );
    }

    fn pick_source_schema(&mut self, pair: Pair, source: Vec<String>, target: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        let initial = pair.preferred_schema.as_ref().and_then(|name| source.iter().position(|item| item == name));
        let title = tf("Source schema on {}", &[&profile_name(pair.source_profile.as_ref(), &pair.source_login.endpoint)]);
        let picker = schema_picker(&title, &source, initial, cx);
        let mut next = Some((pair, target));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                page.dismiss_postgres_picker(window, cx);
                if let Pick::Item { source: 0, index } = pick
                    && let Some(schema) = source.get(index)
                    && let Some((pair, target)) = next.take()
                    && page.compare_session(pair.target.owner, cx).is_some()
                {
                    page.pick_target_schema(pair, schema.clone(), target, window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn pick_target_schema(&mut self, pair: Pair, source: String, targets: Vec<String>, window: &mut Window, cx: &mut Context<Self>) {
        let initial = targets.iter().position(|item| item == &source);
        let title = tf("Target schema on {}", &[&pair.target.profile.name]);
        let picker = schema_picker(&title, &targets, initial, cx);
        let mut next = Some((pair, source));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                page.dismiss_postgres_picker(window, cx);
                if let Pick::Item { source: 0, index } = pick
                    && let Some(schema) = targets.get(index)
                    && let Some((pair, source)) = next.take()
                {
                    page.read_schema_comparison(pair, source, schema.clone(), window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn read_schema_comparison(&mut self, pair: Pair, source: String, target: String, window: &mut Window, cx: &mut Context<Self>) {
        let owner = pair.target.owner;
        if !self.document_switch_allowed(cx) || self.compare_session(owner, cx).is_none() {
            return;
        }
        let table = if let Intent::SchemaTable(relation) = &pair.target.intent { Some(relation.name.clone()) } else { None };
        let scope = |profile, endpoint, schema: &str| {
            let label = scope_label(profile, endpoint, schema, &self.postgres.policy);
            if let Some(name) = &table { format!("{label} · {}", display_text(name)) } else { label }
        };
        let source_label = scope(pair.source_profile.as_ref(), &pair.source_login.endpoint, &source);
        let target_label = scope(Some(&pair.target.profile), &pair.target_login.endpoint, &target);
        let review_target = format!("{} · {}", target_label, display_text(&pair.target_login.endpoint.address()));
        self.compare_job(
            owner,
            WorkKind::ComparingSchemas,
            move |token| {
                let read = |login: &Login, schema: &str| {
                    driver::schema_snapshot(login.endpoint.clone(), login.password.clone(), login.ca.as_deref(), schema, &token).map_err(Failure::Driver)
                };
                let (mut left, mut right) = pair.read_both(|login| read(login, &source), |login| read(login, &target))?;
                if let Some(table) = table {
                    // Retain schema-wide visibility and index-name evidence used by migration preview.
                    left.tables.retain(|entry| entry.object.name == table);
                    if !left.tables.iter().any(|entry| entry.object.kind == "table") {
                        return Err(Failure::Comparison);
                    }
                    right.tables.retain(|entry| entry.object.name == table);
                }
                let comparison = model::compare(&left, &right).map_err(|_| Failure::Comparison)?;
                let migration = migration::preview(&left, &right).ok();
                let previous_progress = apply::PreviousProgress::read(&pair.target_login.endpoint, &target);
                let apply = migration
                    .as_ref()
                    .filter(|migration| !migration.statements.is_empty())
                    .and_then(|_| apply::Flow::new(pair, source, target, previous_progress.clone()));
                Ok((comparison, migration, apply, previous_progress))
            },
            move |page, (comparison, migration, apply, previous_progress), window, cx| {
                let focus = cx.focus_handle();
                window.focus(&focus);
                page.postgres.clear_comparison_reports();
                page.postgres.schema_report = Some(Report {
                    id: page.postgres.item_generation,
                    owner,
                    source: source_label,
                    target: target_label,
                    comparison,
                    migration: migration.map(|preview| PreparedMigration::new(preview, cx)),
                    apply,
                    previous_progress,
                    review_target,
                    view: ReportView::Differences,
                    focus,
                    actions: std::array::from_fn(|_| cx.focus_handle()),
                    scroll: ScrollHandle::new(),
                });
            },
            window,
            cx,
        );
    }

    fn compare_job<T: Send + 'static>(
        &mut self,
        owner: EntityId,
        kind: WorkKind,
        run: impl FnOnce(QueryCancellation) -> Result<T, Failure> + Send + 'static,
        finish: impl FnOnce(&mut Self, T, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (id, token) = self.postgres.start_work(kind);
        let task = cx.background_spawn(async move { run(token) });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |page, window, cx| {
                if page.postgres.finish_work(id) && page.compare_session(owner, cx).is_some() {
                    match result {
                        Ok(data) => finish(page, data, window, cx),
                        Err(error) => page.postgres.notice = Some(error.notice()),
                    }
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(super) fn render_schema_comparison(&self, report: &Report, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let scroll = report.scroll.clone();
        let ready = self.document_switch_allowed(cx);
        let eligible = report.apply.as_ref().is_some_and(|flow| flow.eligible(&self.postgres.policy));
        let selection_applies = report.migration.as_ref().is_some_and(|prepared| prepared.can_apply);
        let progress_available = report.apply.as_ref().is_some_and(apply::Flow::progress_available);
        let previous = (report.view != ReportView::Review || report.apply.as_ref().is_some_and(apply::Flow::reviewed))
            .then_some(report.previous_progress.as_ref())
            .flatten()
            .and_then(|previous| apply::render_previous_progress(previous, p));
        let (title, content) = match report.view {
            ReportView::Differences => (t("Schema comparison"), render_schema_differences(&report.comparison, p)),
            ReportView::Migration => (
                t("Migration SQL preview"),
                div()
                    .flex()
                    .flex_col()
                    .min_w_0()
                    .gap(px(8.))
                    .when_some(report.migration.as_ref().filter(|migration| !migration.tables.is_empty()), |panel, migration| {
                        panel.child(self.migration_selection(report.id, migration, ready, p, cx))
                    })
                    .child(render_migration_preview(report.migration.as_ref(), p))
                    .when(report.apply.is_some() && !eligible, |panel| panel.child(apply::render_policy_denied(p))),
            ),
            ReportView::Review => (t("Review schema changes"), apply::render(report, &self.postgres.policy, p)),
        };
        div()
            .id("postgres-schema-comparison")
            .debug_selector(|| "postgres-schema-comparison".into())
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(control(Control::new(t("Database Manager"), "postgres-schema-comparison", accesskit::Role::Group, title).focus(report.focus.clone())))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .flex_wrap()
                    .gap(px(6.))
                    .flex_none()
                    .px(px(8.))
                    .py(px(5.))
                    .border_b_1()
                    .border_color(c(p.border))
                    .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(title))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(5.))
                            .when(report.view == ReportView::Differences, |tools| {
                                tools.child(self.schema_report_button(report, ReportAction::Migration, ready, p, cx))
                            })
                            .when(report.view == ReportView::Migration, |tools| {
                                tools
                                    .when(report.apply.is_some(), |tools| {
                                        tools.child(self.schema_report_button(
                                            report,
                                            ReportAction::Review,
                                            ready && eligible && progress_available && selection_applies,
                                            p,
                                            cx,
                                        ))
                                    })
                                    .child(self.schema_report_button(
                                        report,
                                        ReportAction::Copy,
                                        ready && report.migration.as_ref().is_some_and(|script| !script.sql.is_empty()),
                                        p,
                                        cx,
                                    ))
                                    .child(self.schema_report_button(report, ReportAction::Differences, ready, p, cx))
                            })
                            .when(report.view == ReportView::Review, |tools| {
                                tools
                                    .when(report.apply.as_ref().is_some_and(apply::Flow::reviewed), |tools| {
                                        tools
                                            .child(self.schema_report_button(report, ReportAction::Apply, ready && eligible && progress_available, p, cx))
                                            .child(self.schema_report_button(report, ReportAction::BackToPreview, ready, p, cx))
                                    })
                                    .when(report.apply.as_ref().is_some_and(apply::Flow::finished), |tools| {
                                        tools.child(self.schema_report_button(report, ReportAction::CompareAgain, ready, p, cx))
                                    })
                            })
                            .child(self.schema_report_button(report, ReportAction::Close, ready, p, cx)),
                    ),
            )
            .child(
                div()
                    .id("postgres-schema-comparison-scroll")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .gap(px(8.))
                    .p(px(8.))
                    .track_focus(&report.focus.clone().tab_stop(true))
                    .track_scroll(&report.scroll)
                    .overflow_y_scroll()
                    .on_key_down(move |event: &gpui::KeyDownEvent, window, cx| {
                        let offset = scroll.offset();
                        let height = scroll.bounds().size.height;
                        let end = -scroll.max_offset().height;
                        let y = match event.keystroke.key.as_str() {
                            "up" => offset.y + px(24.),
                            "down" => offset.y - px(24.),
                            "pageup" => offset.y + height,
                            "pagedown" => offset.y - height,
                            "home" => px(0.),
                            "end" => end,
                            _ => return,
                        };
                        scroll.set_offset(gpui::point(offset.x, y.clamp(end, px(0.))));
                        window.refresh();
                        cx.stop_propagation();
                    })
                    .when(report.view != ReportView::Review, |panel| {
                        panel.child(structure_ui::comparison_header(&report.source, &report.target, report.comparison.total_differences, p))
                    })
                    .children(previous)
                    .child(content),
            )
    }

    fn migration_selection(&self, report_id: u64, migration: &PreparedMigration, enabled: bool, p: &Palette, cx: &mut Context<Self>) -> gpui::Div {
        div().flex().flex_col().gap(px(5.)).child(t("Tables to include")).child(div().flex().flex_wrap().gap(px(6.)).children(
            migration.tables.iter().enumerate().map(|(index, (name, table))| {
                let id = format!("postgres-migration-table-{index}");
                let label = display_text(name);
                let name = name.clone();
                let activate = move |page: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
                    if !page.document_switch_allowed(cx) {
                        return;
                    }
                    let Some(report) = page.postgres.schema_report.as_mut().filter(|r| r.id == report_id && r.view == ReportView::Migration) else { return };
                    if let Some(focus) = report.migration.as_mut().and_then(|migration| migration.toggle(&name)) {
                        window.focus(&focus);
                        cx.notify();
                    }
                };
                let mut semantic = Control::new(t("Database Manager"), id.clone(), accesskit::Role::CheckBox, label.clone())
                    .toggled(table.included)
                    .focus(table.focus.clone());
                semantic.disabled = !enabled;
                if enabled {
                    semantic = semantic.on_entity(cx.entity().downgrade(), activate.clone());
                }
                div()
                    .id(SharedString::from(id.clone()))
                    .debug_selector(move || id.clone())
                    .relative()
                    .flex()
                    .max_w_full()
                    .min_w_0()
                    .items_center()
                    .gap(px(5.))
                    .px(px(7.))
                    .py(px(4.))
                    .border_1()
                    .border_color(c(p.border))
                    .rounded(px(theme::radius::SM))
                    .track_focus(&table.focus.clone().tab_stop(enabled))
                    .focus(|button| button.border_color(c(p.accent)))
                    .child(control(semantic))
                    .child(if table.included { "☑" } else { "☐" })
                    .child(div().min_w_0().truncate().child(label))
                    .when(enabled, |button| {
                        let key_activate = activate.clone();
                        button
                            .cursor_pointer()
                            .hover(|button| button.bg(c(p.surface_hover)))
                            .on_click(cx.listener(move |page, event: &gpui::ClickEvent, window, cx| {
                                if !event.is_keyboard() {
                                    activate(page, window, cx);
                                }
                            }))
                            .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                                if !event.is_held && !event.keystroke.modifiers.modified() && matches!(event.keystroke.key.as_str(), "space" | "enter") {
                                    cx.stop_propagation();
                                    key_activate(page, window, cx);
                                }
                            }))
                    })
            }),
        ))
    }

    fn schema_report_button(&self, report: &Report, action: ReportAction, enabled: bool, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let (id, label) = action.labels();
        let focus = &report.actions[action as usize];
        let owner = report.owner;
        let report_id = report.id;
        let activate =
            move |page: &mut Self, window: &mut Window, cx: &mut Context<Self>| page.activate_schema_report_action(owner, report_id, action, window, cx);
        let primary = matches!(action, ReportAction::Apply) && enabled;
        let color = if primary {
            p.on_accent
        } else if enabled {
            p.text
        } else {
            p.text_muted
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
            .h(px(26.))
            .px(px(9.))
            .items_center()
            .flex()
            .border_1()
            .border_color(c(p.border))
            .rounded(px(theme::radius::SM))
            .text_color(c(color))
            .when(primary, |button| button.bg(c(p.accent)).font_weight(gpui::FontWeight::SEMIBOLD))
            .focus(|button| button.border_color(c(if primary { p.on_accent } else { p.accent })))
            .child(control(semantic))
            .child(label)
            .when(enabled, |button| {
                button
                    .cursor_pointer()
                    .hover(|button| if primary { button.border_color(c(p.on_accent)) } else { button.bg(c(p.surface_hover)) })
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
            })
    }

    fn activate_schema_report_action(&mut self, owner: EntityId, report_id: u64, action: ReportAction, window: &mut Window, cx: &mut Context<Self>) {
        if !self.document_switch_allowed(cx) {
            return;
        }
        let Some(session) = self.compare_session(owner, cx) else {
            return;
        };
        let source_focus = session.focus_handle(cx);
        let Some(report) = self.postgres.schema_report.as_mut().filter(|report| report.owner == owner && report.id == report_id) else {
            return;
        };
        match action {
            ReportAction::Close => {
                self.postgres.clear_comparison_reports();
                window.focus(&source_focus);
            }
            ReportAction::Copy => {
                let Some(script) = report.migration.as_ref().filter(|script| report.view == ReportView::Migration && !script.sql.is_empty()) else {
                    return;
                };
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(script.sql.to_string()));
                self.postgres.notice = Some(Notice::MigrationSqlCopied);
            }
            ReportAction::Migration if report.view == ReportView::Differences => {
                report.view = ReportView::Migration;
                reset_report_scroll(report, window);
                self.postgres.notice = None;
            }
            ReportAction::Differences if report.view == ReportView::Migration => {
                report.view = ReportView::Differences;
                reset_report_scroll(report, window);
                self.postgres.notice = None;
            }
            ReportAction::Review => return self.begin_migration_review(report_id, window, cx),
            ReportAction::BackToPreview => return self.back_to_migration_preview(report_id, window, cx),
            ReportAction::Apply => return self.confirm_schema_migration(report_id, window, cx),
            ReportAction::CompareAgain => return self.compare_schema_migration_again(report_id, window, cx),
            _ => return,
        }
        cx.notify();
    }
}

fn reset_report_scroll(report: &Report, window: &mut Window) {
    report.scroll.set_offset(gpui::point(px(0.), px(0.)));
    window.focus(&report.focus);
}

fn render_schema_differences(comparison: &Comparison, p: &Palette) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .flex_none()
        .min_w_0()
        .gap(px(8.))
        .child(report_note(
            "postgres-schema-comparison-count",
            tf("Visible objects · {} source · {} target", &[&comparison.source_objects, &comparison.target_objects]),
            p,
        ))
        .when(!comparison.source_complete || !comparison.target_complete || comparison.unavailable != 0, |panel| {
            panel.child(report_note(
                "postgres-schema-comparison-incomplete",
                t("Some objects or details may be hidden by connection permissions. Verify them before planning changes.").to_owned(),
                p,
            ))
        })
        .when(comparison.omitted > 0, |panel| {
            panel.child(report_note(
                "postgres-schema-comparison-omitted",
                tn("{} difference omitted from this view", "{} differences omitted from this view", comparison.omitted, &[]),
                p,
            ))
        })
        .children(comparison.differences.iter().enumerate().map(|(index, difference)| schema_difference(index, difference, p)))
}

fn render_migration_preview(prepared: Option<&PreparedMigration>, p: &Palette) -> gpui::Div {
    let panel = div().flex().flex_col().flex_none().min_w_0().gap(px(8.));
    let Some(prepared) = prepared else {
        return panel.child(report_note("postgres-migration-unavailable", t("Migration metadata is unavailable for this comparison.").into(), p));
    };
    let preview = &prepared.preview;
    let selected = preview.statements.iter().filter(|statement| prepared.includes(statement));
    let creates_postgres_indexes = preview.engine == Engine::Postgres && selected.clone().any(|statement| statement.index.is_some());
    let fills_existing_rows = selected.clone().any(|statement| statement.backfill_default.is_some());
    let changes = selected.map(|statement| 1 + statement.additional_indexes.len()).sum();
    let database_behavior = match preview.engine {
        Engine::Postgres => t("The PostgreSQL script wraps all planned changes in one transaction."),
        Engine::Mysql => t("Each statement can commit independently in MySQL and MariaDB."),
        Engine::SqlServer => t("Applying runs all planned SQL Server changes in one transaction."),
        // Unreachable: CockroachDB, ClickHouse, DuckDB and Redis have no schema comparison.
        Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => t("Read-only"),
    };
    panel
        .child(report_note("postgres-migration-direction", t("Review the changes before running this SQL on the target connection.").into(), p))
        .when(prepared.sql.is_empty(), |panel| {
            let message =
                if prepared.tables.is_empty() { t("There are no supported changes in this comparison.") } else { t("Select a table to preview its changes.") };
            panel.child(report_note("postgres-migration-empty", message.into(), p))
        })
        .when(!prepared.sql.is_empty(), |panel| {
            panel
                .child(report_note("postgres-migration-count", tn("{} planned change", "{} planned changes", changes, &[]), p))
                .child(report_note("postgres-migration-engine", database_behavior.into(), p))
                .when(fills_existing_rows, |panel| {
                    panel.child(report_note(
                        "postgres-migration-backfill",
                        t("Existing rows receive the displayed defaults for newly added required columns.").into(),
                        p,
                    ))
                })
                .when(creates_postgres_indexes, |panel| {
                    panel.child(report_note(
                        "postgres-migration-index-lock",
                        t("Index creation locks out writes on the affected tables until the transaction ends.").into(),
                        p,
                    ))
                })
                .child(
                    div()
                        .id("postgres-migration-script")
                        .debug_selector(|| "postgres-migration-script".into())
                        .relative()
                        .flex_none()
                        .min_w_0()
                        .p(px(9.))
                        .border_1()
                        .border_color(c(p.border))
                        .bg(c(p.surface))
                        .font_family(ui::MONO_FONT)
                        .whitespace_normal()
                        .child(control(Control::text(
                            t("Database Manager"),
                            "postgres-migration-script",
                            accesskit::Role::Document,
                            t("Generated migration SQL"),
                        )))
                        .child(prepared.sql.clone()),
                )
        })
        .child(render_migration_manual(preview, p))
}

fn render_migration_manual(preview: &MigrationPreview, p: &Palette) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .min_w_0()
        .gap(px(8.))
        .when(!preview.manual.is_empty(), |panel| {
            panel.child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(t("Manual review"))).children(preview.manual.iter().map(|review| {
                let detail = review.reason.label();
                div()
                    .flex_none()
                    .min_w_0()
                    .px(px(8.))
                    .py(px(5.))
                    .border_b_1()
                    .border_color(c(p.border))
                    .when(!review.table.is_empty(), |row| row.child(div().font_family(ui::MONO_FONT).child(display_text(&review.table))))
                    .child(div().text_color(c(p.text_muted)).whitespace_normal().child(detail))
            }))
        })
        .when(preview.omitted != 0, |panel| {
            panel.child(report_note(
                "postgres-migration-omitted",
                tn("{} migration item omitted from this view", "{} migration items omitted from this view", preview.omitted, &[]),
                p,
            ))
        })
}

impl Report {
    pub(super) fn focus_handle(&self) -> FocusHandle {
        self.focus.clone()
    }
}

fn report_note(id: &'static str, text: String, p: &Palette) -> gpui::Div {
    div()
        .relative()
        .flex_none()
        .text_color(c(p.text_muted))
        .child(control(Control::text(t("Database Manager"), id, accesskit::Role::Status, text.clone())))
        .child(text)
}

fn schema_difference(index: usize, difference: &model::Difference, p: &Palette) -> gpui::Div {
    let section = match difference.section {
        model::Section::Object => t("Object"),
        model::Section::Column => t("Column"),
        model::Section::ColumnOrder => t("Column order"),
        model::Section::ForeignKey => t("Foreign key"),
        model::Section::Definition => t("Definition"),
        model::Section::Constraint => t("Constraint"),
        model::Section::Index => t("Index"),
        model::Section::Trigger => t("Trigger"),
    };
    let object = display_text(&difference.object);
    let title = if difference.name.is_empty() || difference.name == difference.object {
        format!("{object} · {section}")
    } else {
        format!("{object} · {section} · {}", display_text(&difference.name))
    };
    let detail = |value: Option<&model::Detail>| match value {
        Some(model::Detail::Text(text)) => Some(vec![text.clone()]),
        Some(model::Detail::DefinitionPresent) => Some(vec![t("Definition available").to_owned()]),
        None if matches!(difference.migration, model::Migration::InsufficientMetadata) => Some(vec![t("Visibility unverified").to_owned()]),
        None => None,
    };
    let source = detail(difference.source.as_ref());
    let target = detail(difference.target.as_ref());
    let status = match difference.kind {
        model::Kind::SourceOnly => t("Only in source"),
        model::Kind::TargetOnly => t("Only in target"),
        model::Kind::Changed => t("Changed"),
        model::Kind::Unavailable => t("Incomplete metadata"),
    };
    structure_ui::comparison_row_with_status(index, title, source.as_deref(), target.as_deref(), status, p)
}

fn schema_picker(title: &str, schemas: &[String], initial: Option<usize>, cx: &mut Context<DatabasePage>) -> Entity<Picker> {
    let items = schemas.iter().map(|name| pick_item(&display_text(name), None)).collect();
    let initial = initial.map(|index| Pick::Item { source: 0, index });
    cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], title, "", initial, cx))
}

fn profile_name(profile: Option<&Profile>, endpoint: &Endpoint) -> String {
    profile.map_or_else(|| display_text(&endpoint.address()), |profile| profile.name.clone())
}

fn scope_label(profile: Option<&Profile>, endpoint: &Endpoint, schema: &str, policy: &policy::Policy) -> String {
    let local = profile.map_or(Environment::Unclassified, |profile| profile.environment);
    let environment = effective_environment(policy, endpoint, local).label();
    let name = profile_name(profile, endpoint);
    let schema = display_text(schema);
    ssh::route_label(endpoint).map_or_else(|| format!("{name} · {environment} · {schema}"), |route| format!("{name} · {environment} · {schema} · {route}"))
}

#[cfg(test)]
#[path = "workbench_database_postgres_schema_apply_tests.rs"]
mod schema_apply_tests;

#[cfg(test)]
#[path = "workbench_database_mysql_schema_apply_tests.rs"]
mod mysql_schema_apply_tests;

#[cfg(all(test, unix))]
#[path = "workbench_database_sqlserver_schema_apply_tests.rs"]
mod sqlserver_schema_apply_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn native_workspace_compares_two_saved_schema_endpoints(cx: &mut gpui::TestAppContext) {
        let Ok(flavor) = std::env::var("DATAFLECT_TEST_COMPARISON_ENGINE") else {
            crate::test_sshd::skip_missing("native-schema-comparison-fixture");
            return;
        };
        assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some(), "use a disposable state directory for this test");
        let engine = match flavor.as_str() {
            "postgres" => Engine::Postgres,
            "mysql" | "mariadb" => Engine::Mysql,
            _ => panic!("unexpected comparison fixture engine"),
        };
        let index_fixture = std::env::var_os("DATAFLECT_TEST_COMPARISON_MIGRATION_INDEX").is_some();
        let fixture = |side: &str, title: &str, environment| {
            let prefix = format!("DATAFLECT_TEST_COMPARISON_{side}");
            let address = std::env::var(&prefix).unwrap();
            let ca = read_ca(Path::new(&std::env::var_os(format!("{prefix}_CA")).unwrap())).unwrap();
            let schema = std::env::var(format!("{prefix}_SCHEMA")).unwrap();
            let password = std::env::var(format!("{prefix}_PASSWORD")).unwrap();
            let endpoint = Endpoint::parse_for(engine, &address).unwrap();
            (Profile::new(title, endpoint, Some(ca), environment).unwrap(), password, schema)
        };
        let (source, source_password, source_schema) = fixture("SOURCE", "Source baseline", Environment::Staging);
        let (target, target_password, target_schema) = fixture("TARGET", "Target baseline", Environment::Production);
        let store = Store::open_default().unwrap();
        store.save(&source).unwrap();
        store.save(&target).unwrap();
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(1280.), px(800.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
            Some(Page::Database(page)) => page,
            _ => panic!("Database Manager did not open"),
        });
        page.update_in(cx, |page, window, cx| {
            page.connect_postgres(source.endpoint.clone(), source.ca.clone(), Some(source.clone()), source_password, window, cx);
        });
        cx.run_until_parked();
        let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
            cx.simulate_click(bounds.center(), gpui::Modifiers::none());
            cx.run_until_parked();
        };
        let enter = |cx: &mut gpui::VisualTestContext| {
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
        };
        let input = |cx: &mut gpui::VisualTestContext, text: &str| {
            page.update_in(cx, |page, _, cx| {
                let picker = &page.postgres.picker.as_ref().expect("the comparison picker is open").picker;
                picker.update(cx, |picker, cx| picker.set_query(text.into(), cx));
            });
            cx.run_until_parked();
        };
        let draft = "SELECT 42 AS existing_draft";
        click(cx, "postgres-document-1");
        page.update_in(cx, |page, _, cx| {
            page.postgres.saved_query_sql().unwrap().update(cx, |field, cx| field.set_text(draft, cx));
        });
        cx.run_until_parked();
        click(cx, "database-compare-schemas");
        enter(cx);
        input(cx, &target_password);
        assert!(page.read_with(cx, |page, cx| {
            page.postgres.picker.as_ref().unwrap().picker.read(cx).shown_query() == "•".repeat(target_password.chars().count())
        }));
        enter(cx);
        input(cx, &source_schema);
        enter(cx);
        input(cx, &target_schema);
        enter(cx);
        page.read_with(cx, |page, _| {
            let report = page
                .postgres
                .schema_report
                .as_ref()
                .unwrap_or_else(|| panic!("comparison did not open: {:?}", page.postgres.notice.as_ref().map(Notice::label)));
            assert!(report.source.contains(&source_schema) && report.source.contains("Source baseline"));
            assert!(report.target.contains(&target_schema) && report.target.contains("Target baseline"));
            if index_fixture {
                assert!(report.comparison.source_complete && report.comparison.target_complete);
            } else {
                assert!(!report.comparison.target_complete);
                assert!(
                    report
                        .comparison
                        .differences
                        .iter()
                        .any(|entry| { entry.object == "items" && matches!(entry.section, model::Section::Column) && entry.name == "label" })
                );
                assert!(!report.comparison.differences.iter().any(|entry| entry.object == "noise"));
                assert!(!report.comparison.differences.iter().any(|entry| entry.object == "same_items" && entry.kind != model::Kind::Unavailable));
                assert!(!report.comparison.differences.iter().any(|entry| entry.object == "hidden_items" && entry.kind == model::Kind::SourceOnly));
            }
            assert!(page.postgres.session.as_ref().unwrap().endpoint == source.endpoint);
        });
        cx.simulate_resize(gpui::size(px(660.), px(780.)));
        cx.run_until_parked();
        assert!(cx.debug_bounds("postgres-schema-comparison").is_some());
        if index_fixture {
            let applied = std::env::var_os("DATAFLECT_TEST_COMPARISON_MIGRATION_APPLIED").is_some();
            let script = page.read_with(cx, |page, _| {
                let migration = page.postgres.schema_report.as_ref().unwrap().migration.as_ref().expect("comparison migration preview");
                for name in ["index_partial", "index_unique", "index_custom", "index_changed", "index_collision"] {
                    assert!(migration.preview.manual.iter().any(|manual| manual.table == name), "{name} must remain manual: {:?}", migration.preview.manual,);
                }
                if engine == Engine::Mysql {
                    assert!(migration.preview.manual.iter().any(|manual| manual.table == "index_descending"), "descending index must remain manual");
                }
                assert!(
                    migration
                        .preview
                        .manual
                        .iter()
                        .any(|manual| manual.table == "index_collision" && manual.reason == migration::ManualReason::IndexNameCollision),
                    "the target must block the conflicting index name"
                );
                if applied {
                    assert!(migration.preview.statements.is_empty(), "the comparison proposed an already created index");
                } else {
                    let [first, second] = migration.preview.statements.as_slice() else {
                        panic!("expected two safe index statements: {:?}", migration.preview.manual);
                    };
                    assert_eq!(first.table, "index_ready");
                    assert_eq!(first.index.as_deref(), Some("index_ready_lookup"));
                    if engine == Engine::Postgres {
                        assert_eq!(first.sql, r#"CREATE INDEX "index_ready_lookup" ON "cmp_target"."index_ready" USING btree ("lookup");"#);
                        assert_eq!(second.table, "index_ready");
                        assert_eq!(second.index.as_deref(), Some("index_ready_tag"));
                        assert_eq!(second.sql, r#"CREATE INDEX "index_ready_tag" ON "cmp_target"."index_ready" USING btree ("tag");"#);
                    } else {
                        assert_eq!(first.additional_indexes, ["index_ready_tag"]);
                        assert_eq!(
                            first.sql,
                            "ALTER TABLE `cmp_target`.`index_ready` ADD INDEX `index_ready_lookup` (`lookup`), ADD INDEX `index_ready_tag` (`tag`);"
                        );
                        assert_eq!(second.table, "index_secondary");
                        assert_eq!(second.index.as_deref(), Some("index_secondary_lookup"));
                        assert!(second.additional_indexes.is_empty());
                        assert_eq!(second.sql, "ALTER TABLE `cmp_target`.`index_secondary` ADD INDEX `index_secondary_lookup` (`lookup`);");
                    }
                }
                migration.sql.to_string()
            });
            if !applied {
                click(cx, "postgres-preview-migration");
                assert!(cx.debug_bounds("postgres-migration-script").is_some());
                click(cx, "postgres-copy-migration-sql");
                let copied = cx.read_from_clipboard().and_then(|item| item.text()).expect("copied index SQL");
                assert_eq!(copied, script);
                if let Some(path) = std::env::var_os("DATAFLECT_TEST_COMPARISON_MIGRATION_PREVIEW_PATH") {
                    std::fs::write(path, copied).expect("record exact clipboard SQL for disposable execution");
                }
                click(cx, "postgres-back-to-schema-differences");
            }
        }
        if let Ok(table) = std::env::var("DATAFLECT_TEST_COMPARISON_MIGRATION_SAFE") {
            let typed = std::env::var_os("DATAFLECT_TEST_COMPARISON_MIGRATION_TYPED").is_some();
            let signed_defaults = std::env::var_os("DATAFLECT_TEST_COMPARISON_MIGRATION_SIGNED_DEFAULTS").is_some();
            let applied = std::env::var_os("DATAFLECT_TEST_COMPARISON_MIGRATION_APPLIED").is_some();
            let (script, expected_safe) = page.read_with(cx, |page, _| {
                let report = page.postgres.schema_report.as_ref().unwrap();
                let migration = report.migration.as_ref().unwrap();
                let safe = migration.preview.statements.iter().filter(|statement| statement.table == table).collect::<Vec<_>>();
                let expected: &[&str] = if applied {
                    &[]
                } else if typed {
                    &["tag", "score", "amount", "recorded_at", "observed_at"]
                } else {
                    &["tag", "score"]
                };
                assert_eq!(safe.iter().map(|stmt| stmt.column.as_str()).collect::<Vec<_>>(), expected, "{:?}", migration.preview.manual);
                if signed_defaults {
                    let additions = migration.preview.statements.iter().filter(|statement| statement.table == "migration_signed_defaults").collect::<Vec<_>>();
                    if applied {
                        assert!(additions.is_empty(), "the comparison proposed a previously added column");
                        assert!(
                            !report.comparison.differences.iter().any(|difference| difference.object == "migration_signed_defaults"),
                            "the applied defaults must compare equal"
                        );
                    } else {
                        let expected = match engine {
                            Engine::Postgres => [
                                r#"ALTER TABLE ONLY "cmp_target"."migration_signed_defaults" ADD COLUMN "stride" pg_catalog.int2 NOT NULL DEFAULT -7;"#,
                                r#"ALTER TABLE ONLY "cmp_target"."migration_signed_defaults" ADD COLUMN "units" pg_catalog.int4 NOT NULL DEFAULT 0;"#,
                                r#"ALTER TABLE ONLY "cmp_target"."migration_signed_defaults" ADD COLUMN "credit" pg_catalog.int8 NOT NULL DEFAULT -9223372036854775808;"#,
                            ],
                            Engine::Mysql => [
                                "ALTER TABLE `cmp_target`.`migration_signed_defaults` ADD COLUMN `stride` SMALLINT NOT NULL DEFAULT -7;",
                                "ALTER TABLE `cmp_target`.`migration_signed_defaults` ADD COLUMN `units` INT NOT NULL DEFAULT 0;",
                                "ALTER TABLE `cmp_target`.`migration_signed_defaults` ADD COLUMN `credit` BIGINT NOT NULL DEFAULT -9223372036854775808;",
                            ],
                            Engine::SqlServer | Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => panic!("{engine:?} is outside the migration fixture"),
                        };
                        assert_eq!(
                            additions.iter().map(|statement| statement.sql.as_str()).collect::<Vec<_>>(),
                            expected,
                            "{:?}", migration.preview.manual
                        );
                    }
                    let mut unsafe_tables = vec!["migration_default_expr"];
                    if engine == Engine::Mysql {
                        unsafe_tables.push("migration_unsigned");
                    }
                    for name in unsafe_tables {
                        assert!(!migration.preview.statements.iter().any(|statement| statement.table == name));
                        assert!(migration.preview.manual.iter().any(|entry| entry.table == name));
                    }
                }
                for case in ["DEFAULT", "REQUIRED", "REORDERED", "PARTITIONED", "GENERATED", "CHANGED_TYPE"] {
                    if let Ok(name) = std::env::var(format!("DATAFLECT_TEST_COMPARISON_MIGRATION_{case}")) {
                        assert!(!migration.preview.statements.iter().any(|statement| statement.table == name));
                        assert!(migration.preview.manual.iter().any(|entry| entry.table == name));
                    }
                }
                if let (Ok(table), Ok(column)) =
                    (std::env::var("DATAFLECT_TEST_COMPARISON_MIGRATION_UNUSUAL"), std::env::var("DATAFLECT_TEST_COMPARISON_MIGRATION_UNUSUAL_COLUMN"))
                {
                    let statement = migration.preview.statements.iter().find(|statement| statement.table == table && statement.column == column);
                    if applied {
                        assert!(statement.is_none(), "already added quoted column was proposed again");
                    } else {
                        let statement = statement.unwrap_or_else(|| panic!("missing quoted column proof: {:?}", migration.preview.manual));
                        let quote = if engine == Engine::Postgres { '"' } else { '`' };
                        let expected = format!("{quote}{}{quote}", column.replace(quote, &quote.to_string().repeat(2)));
                        assert!(statement.sql.contains(&expected));
                    }
                }
                let expected = safe.iter().map(|record| record.sql.as_str()).collect::<Vec<_>>().join("\n");
                (migration.sql.to_string(), expected)
            });
            if !applied {
                click(cx, "postgres-preview-migration");
                assert!(page.read_with(cx, |page, _| page.postgres.schema_report.as_ref().unwrap().view == ReportView::Migration));
                assert!(cx.debug_bounds("postgres-migration-script").is_some());
                if signed_defaults {
                    let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
                    assert!(
                        snapshot
                            .to_tree()
                            .nodes
                            .iter()
                            .any(|(_, node)| { node.label() == Some("Existing rows receive the displayed defaults for newly added required columns.") })
                    );
                }
                click(cx, "postgres-copy-migration-sql");
                let copied = cx.read_from_clipboard().and_then(|item| item.text()).expect("copied migration SQL");
                assert_eq!(copied, script);
                if let Some(path) = std::env::var_os("DATAFLECT_TEST_COMPARISON_MIGRATION_PREVIEW_PATH") {
                    std::fs::write(path, if typed || signed_defaults { copied } else { expected_safe }).unwrap();
                }
                click(cx, "postgres-back-to-schema-differences");
                assert!(page.read_with(cx, |page, _| page.postgres.schema_report.as_ref().unwrap().view == ReportView::Differences));
            }
        }
        click(cx, "postgres-close-schema-comparison");
        assert!(page.read_with(cx, |page, cx| { page.postgres.schema_report.is_none() && page.postgres.saved_query_sql().unwrap().read(cx).text() == draft }));

        click(cx, "database-compare-schemas");
        store.remove(&target).unwrap();
        enter(cx);
        assert!(page.read_with(cx, |page, _| {
            matches!(page.postgres.notice, Some(Notice::SchemaCompareProfileChanged)) && page.postgres.picker.is_none() && page.postgres.schema_report.is_none()
        }));
        store.remove(&source).unwrap();
    }
}
