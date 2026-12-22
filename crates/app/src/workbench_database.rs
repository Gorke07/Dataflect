//! The native Database Manager editor page.

use std::cell::Cell as LayoutCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use database::{BrowseRequest, Cell, CompletionRelation, InspectablePreview, QueryCancellation, Relation, SqliteFileIdentity};
use gpui::{App, ScrollStrategy, UniformListScrollHandle, uniform_list};

use super::*;
use crate::a11y_controls::{Control, control};
use crate::i18n::{t, tf, tn};
use crate::input::{FieldEvent, TextField};
use crate::picker::{Pick, Picker, PickerEvent, Source};

#[path = "workbench_database_browse.rs"]
mod browse;
#[path = "workbench_database_cells.rs"]
mod cells;
#[path = "workbench_database_edit_choices.rs"]
mod edit_choices;
#[path = "workbench_database_keys.rs"]
pub(crate) mod keys;
#[path = "workbench_database_notebook.rs"]
mod notebook;
#[path = "workbench_database_result_analysis.rs"]
mod result_analysis;
#[path = "workbench_database_sidebar.rs"]
mod sidebar;
use cells::cell_text;
#[path = "workbench_database_chrome.rs"]
mod chrome;
#[path = "workbench_database_copy_rows.rs"]
mod copy_rows;
#[path = "workbench_database_drafts.rs"]
mod drafts;
#[path = "workbench_database_export.rs"]
mod export;
#[path = "workbench_database_export_file.rs"]
mod export_file;
#[path = "workbench_database_export_parameters.rs"]
mod export_parameters;
#[path = "workbench_database_grid.rs"]
mod grid;
#[path = "workbench_database_grid_pin.rs"]
mod grid_pin;
#[path = "workbench_database_history.rs"]
mod history;
#[path = "workbench_database_import_file.rs"]
mod import_file;
#[path = "workbench_database_import_ui.rs"]
mod import_ui;
#[path = "workbench_database_inspector.rs"]
mod inspector;
#[path = "workbench_database_postgres.rs"]
mod postgres;
#[path = "workbench_database_query_plan.rs"]
mod query_plan;
#[path = "workbench_database_query_plan_ui.rs"]
mod query_plan_ui;
#[path = "workbench_database_recovery_cli.rs"]
mod recovery_cli;
#[path = "workbench_database_recovery_jobs.rs"]
mod recovery_jobs;
#[path = "workbench_database_recovery_jobs_store.rs"]
mod recovery_jobs_store;
#[path = "workbench_database_recovery_service.rs"]
mod recovery_service;
#[path = "workbench_database_related_record.rs"]
mod related_record;
#[path = "workbench_database_saved_queries_store.rs"]
mod saved_queries_store;
#[path = "workbench_database_saved_queries_ui.rs"]
mod saved_queries_ui;
#[path = "workbench_database_schema_diagram.rs"]
mod schema_diagram;
#[path = "workbench_database_schema_refresh.rs"]
mod schema_refresh;
#[path = "workbench_database_schema.rs"]
mod schema_view;
#[path = "workbench_database_search.rs"]
mod search;
#[path = "workbench_database_split.rs"]
mod split;
#[path = "workbench_database_sql_check.rs"]
mod sql_check;
#[path = "workbench_database_sql_parameters.rs"]
mod sql_parameters;
#[path = "workbench_database_sql_results.rs"]
mod sql_results;
#[path = "workbench_database_sql_scope.rs"]
mod sql_scope;
#[path = "workbench_database_sqlite_drafts.rs"]
mod sqlite_drafts;
#[path = "workbench_database_sqlite_edit.rs"]
mod sqlite_edit;
#[path = "workbench_database_sqlite_edit_ui.rs"]
mod sqlite_edit_ui;
#[path = "workbench_database_sqlite_errors.rs"]
mod sqlite_errors;
#[path = "workbench_database_sqlite_import.rs"]
mod sqlite_import;
#[path = "workbench_database_sqlite_preview.rs"]
mod sqlite_preview;
#[path = "workbench_database_sqlite_query.rs"]
mod sqlite_query;
use sqlite_preview::PreviewJob;
#[path = "workbench_database_sqlite_recovery.rs"]
mod sqlite_recovery;
#[path = "workbench_database_tab_strip.rs"]
mod tab_strip;
#[path = "workbench_database_table_designer.rs"]
mod table_designer;
#[path = "workbench_database_tabs.rs"]
mod tabs;
#[path = "workbench_database_transfer_journal.rs"]
mod transfer_journal;

use history::QueryHistory;
use split::ResultsSplit;
use tabs::{DatabaseTabs, TabKind};


pub(crate) use postgres::{
    CHECK_DATABASE_DRIVER_ARG, CHECK_DATABASE_WRITE_POLICY_ARG,
    audit_enrollment::{CHECK_DATABASE_AUDIT_ENROLLMENT_ARG, run_cli as check_database_audit_enrollment},
    audit_heartbeat::{SEND_DATABASE_AUDIT_HEARTBEAT_ARG, run_cli as send_database_audit_heartbeat, start as start_database_audit_heartbeat},
    check_database_driver_cli, check_database_write_policy_cli,
    client_check::{CHECK_DATABASE_CLIENT_CONNECTION_ARG, run_database_client_check},
    recovery_runner::start as start_database_recovery_jobs,
    ssh_master::start as start_database_ssh_masters,
};
pub(crate) use recovery_cli::{BACKGROUND_BACKUPS_ARG, run_database_backups_cli};

const COLUMN_WIDTH: f32 = 152.;
const ROW_HEIGHT: f32 = 24.;

const COMPACT_WORKSPACE_WIDTH: gpui::Pixels = px(720.);
const TABLE_DESIGNER_SPLIT_WIDTH: gpui::Pixels = px(1050.);
const FINDER_LABEL_MIN_WIDTH: gpui::Pixels = px(440.);

fn desktop_catalog_width<T: gpui::Styled>(panel: T) -> T {
    panel.w(gpui::relative(0.17)).min_w(px(236.)).max_w(px(360.))
}

fn empty_sql_result(p: &Palette) -> impl IntoElement {
    let label = t("The query returned no rows.");
    div()
        .id("sql-result-empty")
        .debug_selector(|| "sql-result-empty".into())
        .relative()
        .flex_none()
        .px(px(10.))
        .py(px(8.))
        .text_color(c(p.text_muted))
        .child(control(Control::text(t("Database Manager"), "sql-result-empty", accesskit::Role::Status, label)))
        .child(label)
}

struct Catalog {
    more_relations: bool,
    path: PathBuf,
    identity: SqliteFileIdentity,
    relations: Vec<Relation>,
}

struct Output {
    title: String,
    snapshot: InspectablePreview,
    statement: Option<String>,
    parameters: Vec<String>,
    revision: u64,
    cell: Option<cells::CellPosition>,
    row_selection: grid::RowSelection,
    /// How long the query took, measured around the read; table pages and plans have none.
    elapsed: Option<std::time::Duration>,
    inspector_open: bool,
    row_inspector: Option<inspector::RowMode>,
    column_widths: grid::ColumnWidths,
}

impl Output {
    fn new(title: String, snapshot: InspectablePreview, statement: Option<String>, revision: u64) -> Self {
        Self {
            title,
            snapshot,
            statement,
            parameters: Vec::new(),
            revision,
            cell: None,
            row_selection: grid::RowSelection::default(),
            elapsed: None,
            inspector_open: false,
            row_inspector: None,
            column_widths: grid::ColumnWidths::default(),
        }
    }

    fn inherit_column_widths(&mut self, previous: &mut Self) {
        if self.snapshot.preview.columns == previous.snapshot.preview.columns {
            self.column_widths = std::mem::take(&mut previous.column_widths);
        }
    }
}

struct GridOutput {
    output: Output,
    grid_x: gpui::ScrollHandle,
    grid_y: UniformListScrollHandle,
}

impl GridOutput {
    fn new(output: Output) -> Self {
        Self { output, grid_x: gpui::ScrollHandle::new(), grid_y: UniformListScrollHandle::new() }
    }
}

#[derive(Default)]
struct TabState {
    sql: Option<SqlField>,
    output: Option<Output>,
    error: Option<String>,
    grid_x: gpui::ScrollHandle,
    grid_y: UniformListScrollHandle,
    browse: BrowseRequest,
    table_column_widths: grid::ColumnWidths,
    plan: Option<GridOutput>,
    results: Option<sql_results::Results<GridOutput>>,
    showing_plan: bool,
    structure: schema_view::Structure,
    edit: Option<sqlite_edit_ui::Editor>,
}

impl TabState {
    fn shown_plan(&self) -> Option<&GridOutput> {
        self.plan.as_ref().filter(|_| self.showing_plan)
    }

    fn rows_output(&self) -> Option<&Output> {
        self.results.as_ref().map(sql_results::Results::active).map(|result| &result.output).or(self.output.as_ref())
    }

    fn displayed_output(&self) -> Option<&Output> {
        self.shown_plan().map(|plan| &plan.output).or_else(|| self.rows_output())
    }

    fn displayed_output_mut(&mut self) -> Option<&mut Output> {
        if self.showing_plan
            && let Some(plan) = &mut self.plan
        {
            Some(&mut plan.output)
        } else if let Some(results) = &mut self.results {
            Some(&mut results.active_mut().output)
        } else {
            self.output.as_mut()
        }
    }

    fn grid_scroll(&self) -> (&gpui::ScrollHandle, &UniformListScrollHandle) {
        self.shown_plan()
            .or_else(|| self.results.as_ref().map(sql_results::Results::active))
            .map_or((&self.grid_x, &self.grid_y), |grid| (&grid.grid_x, &grid.grid_y))
    }

    fn replace_output(&mut self, output: Output) {
        self.output = Some(output);
        self.showing_plan = false;
        self.grid_x = gpui::ScrollHandle::new();
        self.grid_y = UniformListScrollHandle::new();
    }
}

#[derive(Clone, Copy)]
enum QueryMode {
    Rows,
    Plan,
}

struct SqlField {
    input: Entity<TextField>,
    _subscription: Subscription,
    _observer: Subscription,
    number: usize,
    results: sql_results::Controls,
    parameters: Option<sqlite_query::Prompt>,
}

#[derive(Clone, Copy)]
#[repr(usize)]
enum ToolbarAction {
    Open,
    NewConnectionForm,
    OpenObject,
    ProbePostgres,
    SavePostgres,
    DisconnectPostgres,
    Run,
    RunScript,
    SqlActions,
    DataActions,
    CheckSql,
    Explain,
    Format,
    History,
    CopyHistory,
    SavedQueries,
    CompareSchemas,
    CompareData,
    SwitchOutput,
    Previous,
    Next,
    SearchRows,
    VisibleColumns,
    BuildSelect,
    DesignTable,
    SchemaDiagram,
    AnalyzeResult,
    Notebook,
    Filter,
    EditData,
    RefreshData,
    Structure,
    CopyDefinition,
    ClearFilter,
    Sort,
    CopyCsv,
    Inspect,
    InspectRow,
    Export,
    ExportRemote,
    ImportRemote,
    TransferSqlite,
    ImportLocal,
    RefreshSchema,
    ToggleCatalog,
    CancelServerQuery,
    Cancel,
}

impl ToolbarAction {
    const COUNT: usize = Self::Cancel as usize + 1;

    fn activate(self, page: &mut DatabasePage, window: &mut Window, cx: &mut Context<DatabasePage>) {
        match self {
            Self::Open => page.open_file(window, cx),
            Self::NewConnectionForm => page.open_new_database_connection_form(window, cx),
            Self::OpenObject => page.pick_database_object(window, cx),
            Self::ProbePostgres => page.open_postgres_probe(window, cx),
            Self::SavePostgres => page.prompt_save_postgres(window, cx),
            Self::DisconnectPostgres => page.disconnect_postgres(window, cx),
            Self::Run => page.run_sql(window, cx),
            Self::CheckSql => page.check_sqlite_sql(window, cx),
            Self::SqlActions | Self::DataActions => page.sqlite_action_menu(self, None, window, cx),
            Self::RunScript => page.run_sql_script(window, cx),
            Self::Explain => page.execute_sql(QueryMode::Plan, window, cx),
            Self::Format => page.format_sql(window, cx),
            Self::History => page.show_sql_history(history::Destination::NewTab, window, cx),
            Self::CopyHistory => page.show_sql_history(history::Destination::Clipboard, window, cx),
            Self::SavedQueries => page.show_saved_queries(window, cx),
            Self::CompareSchemas => page.pick_database_comparison(window, cx),
            Self::CompareData => page.begin_remote_data_compare(window, cx),
            Self::SwitchOutput => page.switch_output(cx),
            Self::Previous => page.change_page(false, window, cx),
            Self::Next => page.change_page(true, window, cx),
            Self::SearchRows => page.pick_sqlite_browse_search(window, cx),
            Self::VisibleColumns => page.pick_sqlite_browse_columns(window, cx),
            Self::BuildSelect => page.pick_sqlite_select_columns(window, cx),
            Self::DesignTable => page.toggle_table_designer(window, cx),
            Self::SchemaDiagram => page.toggle_schema_diagram(window, cx),
            Self::AnalyzeResult => page.open_result_analysis(window, cx),
            Self::Notebook => page.toggle_notebook(window, cx),
            Self::Filter => page.pick_sqlite_browse_rule(postgres::postgres_browse::Edit::Filter, window, cx),
            Self::EditData => page.begin_active_sqlite_edit(window, cx),
            Self::RefreshData => page.refresh_sqlite_data(window, cx),
            Self::Structure => page.toggle_structure(window, cx),
            Self::CopyDefinition => page.copy_definition(cx),
            Self::ClearFilter => page.clear_filter(window, cx),
            Self::Sort => page.pick_sqlite_browse_rule(postgres::postgres_browse::Edit::Sort, window, cx),
            Self::CopyCsv => page.copy_preview(cx),
            Self::Inspect => page.inspect_current(window, cx),
            Self::InspectRow => page.toggle_sqlite_row_inspector(window, cx),
            Self::Export => page.offer_export(window, cx),
            Self::ExportRemote => page.offer_postgres_export(window, cx),
            Self::ImportRemote => page.offer_postgres_import(window, cx),
            Self::TransferSqlite => page.offer_sqlite_transfer(window, cx),
            Self::ImportLocal => page.offer_sqlite_import(window, cx),
            Self::RefreshSchema => page.refresh_database_schema(window, cx),
            Self::ToggleCatalog => {
                page.toggle_catalog();
                window.focus(&page.toolbar_focus[Self::ToggleCatalog as usize]);
                cx.notify();
            }
            Self::CancelServerQuery | Self::Cancel => page.cancel_from_toolbar(self, window, cx),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
enum SavedQueryOwner {
    Local { path: PathBuf, identity: SqliteFileIdentity, tab: u64, catalog_revision: u64 },
    Remote { connection: gpui::EntityId, document: u64, scope_key: String },
}

impl SavedQueryOwner {
    fn scope(&self) -> std::io::Result<saved_queries_store::Scope> {
        match self {
            Self::Local { path, .. } => saved_queries_store::Scope::sqlite(path),
            Self::Remote { scope_key, .. } => saved_queries_store::Scope::remote(scope_key),
        }
    }
}

struct ConnectionContext {
    id: &'static str,
    label: String,
    details: String,
    environment: (String, u32),
    path: Option<String>,
    security: Option<(&'static str, String)>,
}

pub(crate) struct DatabasePage {
    catalog: Option<Catalog>,
    catalog_revision: u64,
    postgres: postgres::PostgresPreview,
    completion_load: Option<gpui::Task<()>>,
    completion_catalog: Option<Arc<[CompletionRelation]>>,
    sqlite_schema_refresh: bool,
    cursor: usize,
    matches: Vec<usize>,
    filter: Entity<TextField>,
    _filter_subscription: Subscription,
    catalog_scroll: UniformListScrollHandle,
    workspace_width: Rc<LayoutCell<Option<gpui::Pixels>>>,
    viewport_width: Option<gpui::Pixels>,
    action_menu_position: Option<(gpui::EntityId, gpui::Point<gpui::Pixels>)>,
    connection_menu_anchor: Rc<LayoutCell<Option<gpui::Bounds<gpui::Pixels>>>>,
    sidebar: sidebar::Sidebar,
    tabs: DatabaseTabs<TabState>,
    tab_scroll: gpui::ScrollHandle,
    sqlite_drafts: drafts::DraftCache<SqliteFileIdentity>,
    tab_focus: FocusHandle,
    new_tab_focus: FocusHandle,
    next_sql_number: usize,
    results_split: ResultsSplit,
    _settings_subscription: Subscription,
    toolbar_focus: [FocusHandle; ToolbarAction::COUNT],
    catalog_focus: FocusHandle,
    grid_focus: FocusHandle,
    column_filter_focus: [FocusHandle; postgres::postgres_browse::MAX_COLUMNS],
    inspection_copy_focus: FocusHandle,
    inspection_close_focus: FocusHandle,
    record_form_focus: FocusHandle,
    record_json_focus: FocusHandle,
    record_follow_focus: FocusHandle,
    next_result_revision: u64,
    choosing_file: bool,
    busy: bool,
    error: Option<String>,
    info: Option<String>,
    query_cancel: Option<QueryCancellation>,
    sql_check: Option<sql_check::Check>,
    query_script_phase: Option<sql_results::ScriptPhase>,
    #[cfg(test)]
    run_sql_off_executor_for_test: bool,
    export_cancel: Option<QueryCancellation>,
    export_parameters: Option<export_parameters::Prompt>,
    export_generation: u64,
    inline_picker: Option<browse::InlinePicker>,
    object_lookup: Option<QueryCancellation>,
    edit_choices: Option<edit_choices::ActiveChoices>,
    column_filter_picker: Option<gpui::EntityId>,
    saved_query_notice: Option<&'static str>,
    saved_query_generation: u64,
    sqlite_edit_work: Option<(sqlite_edit_ui::Target, sqlite_edit::Operation)>,
    sqlite_import: Option<sqlite_import::Flow>,
    table_designer: Option<table_designer::Designer>,
    schema_diagram: Option<schema_diagram::Diagram>,
    result_analysis: Option<result_analysis::Analysis>,
    notebook: Option<notebook::Notebook>,
    sqlite_import_work: Option<sqlite_import::Work>,
    sqlite_recovery_work: Option<sqlite_recovery::Work>,
    history: QueryHistory,
}

impl Workbench {
    /// The Database page is the whole window in Dataflect.
    pub(super) fn new_database_page(window: &mut Window, cx: &mut Context<Self>) -> Entity<DatabasePage> {
        cx.new(|cx| DatabasePage::new(window, cx))
    }

    /// Opens a local SQLite file given on the command line.
    pub(crate) fn open_sqlite(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Result<(), String> {
        if !path.is_absolute() || !std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file()) {
            return Err(t("An absolute path to a regular SQLite file is required.").into());
        }
        self.page().clone().update(cx, |page, cx| {
            if !page.can_open_sqlite_file(cx) {
                return Err(t("Another operation is active.").into());
            }
            page.load(path, window, cx);
            Ok(())
        })
    }
}

impl DatabasePage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let filter = cx.new(|cx| TextField::new(t("Find tables and views"), cx).with_tab_stop());
        let filter_subscription = cx.subscribe_in(&filter, window, |this, _, event: &FieldEvent, window, cx| match event {
            FieldEvent::Changed => this.filter_relations(cx),
            FieldEvent::Submit => this.open_current_relation(window, cx),
            _ => {}
        });
        let mut page = Self {
            catalog: None,
            catalog_revision: 0,
            postgres: postgres::PostgresPreview::default(),
            completion_load: None,
            completion_catalog: None,
            sqlite_schema_refresh: false,
            cursor: 0,
            matches: Vec::new(),
            filter,
            _filter_subscription: filter_subscription,
            catalog_scroll: UniformListScrollHandle::new(),
            workspace_width: Rc::default(),
            viewport_width: None,
            action_menu_position: None,
            connection_menu_anchor: Rc::default(),
            sidebar: sidebar::Sidebar::new(cx),
            tabs: DatabaseTabs::default(),
            tab_scroll: gpui::ScrollHandle::new(),
            sqlite_drafts: drafts::DraftCache::default(),
            tab_focus: cx.focus_handle(),
            new_tab_focus: cx.focus_handle(),
            next_sql_number: 1,
            results_split: ResultsSplit::new(cx),
            _settings_subscription: cx.observe_global::<Settings>(|page, cx| {
                if !cx.global::<Settings>().database_enabled {
                    page.postgres.stop(cx);
                    page.sql_check = None;
                    for token in [page.query_cancel.as_ref(), page.export_cancel.as_ref()].into_iter().flatten() {
                        token.cancel();
                    }
                    page.clear_sqlite_parameters();
                    page.export_parameters = None;
                    page.export_generation = page.export_generation.wrapping_add(1);
                    page.clear_inactive_sqlite_import();
                }
                cx.notify();
            }),
            toolbar_focus: std::array::from_fn(|_| cx.focus_handle()),
            catalog_focus: cx.focus_handle(),
            grid_focus: cx.focus_handle(),
            column_filter_focus: std::array::from_fn(|_| cx.focus_handle()),
            inspection_copy_focus: cx.focus_handle(),
            inspection_close_focus: cx.focus_handle(),
            record_form_focus: cx.focus_handle(),
            record_json_focus: cx.focus_handle(),
            record_follow_focus: cx.focus_handle(),
            next_result_revision: 1,
            choosing_file: false,
            busy: false,
            error: None,
            info: None,
            query_cancel: None,
            query_script_phase: None,
            sql_check: None,
            #[cfg(test)]
            run_sql_off_executor_for_test: false,
            export_cancel: None,
            export_parameters: None,
            export_generation: 0,
            inline_picker: None,
            object_lookup: None,
            edit_choices: None,
            column_filter_picker: None,
            saved_query_notice: None,
            saved_query_generation: 0,
            sqlite_edit_work: None,
            sqlite_import: None,
            table_designer: None,
            schema_diagram: None,
            result_analysis: None,
            notebook: None,
            sqlite_import_work: None,
            sqlite_recovery_work: None,
            history: QueryHistory::default(),
        };
        page.new_sql(window, cx);
        page.refresh_saved_connection_list(cx);
        page.watch_database_policy(cx);
        page
    }

    fn new_sql(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sqlite_import_blocks_navigation() || !self.tabs.can_open_sql() {
            return;
        }
        self.inline_picker = None;
        if self.add_sqlite_draft(self.next_sql_number, "", window, cx).is_some()
            && self.catalog.is_some()
            && let Some(input) = self.active_sql()
        {
            window.focus(&input.focus_handle(cx));
        }
        cx.notify();
    }

    fn active_sql(&self) -> Option<&Entity<TextField>> {
        self.tabs.active()?.state.sql.as_ref().map(|sql| &sql.input)
    }

    fn saved_query_owner(&self, cx: &App) -> Option<SavedQueryOwner> {
        if self.busy || self.choosing_file || self.export_parameters.is_some() || self.postgres.running() || !cx.global::<Settings>().database_enabled {
            return None;
        }
        if self.postgres.connected() {
            return self.postgres.saved_query_owner();
        }
        let catalog = self.catalog.as_ref()?;
        Some(SavedQueryOwner::Local {
            path: catalog.path.clone(),
            identity: catalog.identity.clone(),
            tab: self.tabs.active()?.id,
            catalog_revision: self.catalog_revision,
        })
    }

    fn saved_query_draft<'a>(&'a self, cx: &'a App) -> Option<&'a str> {
        let field = if self.postgres.connected() { self.postgres.saved_query_sql()? } else { self.active_sql()? };
        Some(field.read(cx).text())
    }

    fn can_open_saved_query(&self) -> bool {
        if self.postgres.connected() { self.postgres.can_open_saved_query() } else { self.catalog.is_some() && self.tabs.can_open_sql() }
    }

    fn saved_query_picker_open(&self) -> bool {
        self.inline_picker.is_some() || self.postgres.picker_is_open()
    }

    fn install_saved_query_picker(
        &mut self,
        picker: Entity<Picker>,
        mut confirm: impl FnMut(&mut Self, &Entity<Picker>, Pick, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.postgres.connected() {
            self.set_postgres_picker(picker, confirm, window, cx);
            return;
        }
        let subscription = cx.subscribe_in(&picker, window, move |page, picker, event: &PickerEvent, window, cx| {
            if page.inline_picker.as_ref().is_none_or(|active| &active.picker != picker) {
                return;
            }
            match event {
                PickerEvent::Confirm(pick) => confirm(page, picker, *pick, window, cx),
                PickerEvent::Dismiss => page.dismiss_saved_query_picker(window, cx),
                _ => {}
            }
        });
        window.focus(&picker.focus_handle(cx));
        self.inline_picker = Some(browse::InlinePicker { picker, _subscription: subscription });
        cx.notify();
    }

    fn dismiss_saved_query_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.postgres.connected() {
            self.dismiss_postgres_picker(window, cx);
        } else {
            self.inline_picker = None;
            window.focus(&self.toolbar_focus[ToolbarAction::SavedQueries as usize]);
            cx.notify();
        }
    }

    fn open_saved_query_draft(&mut self, owner: &SavedQueryOwner, sql: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.sqlite_import_blocks_navigation()
            || self.saved_query_owner(cx).as_ref() != Some(owner)
            || self.saved_query_picker_open()
            || !self.can_open_saved_query()
        {
            return;
        }
        if self.postgres.connected() {
            self.open_remote_saved_query(sql, window, cx);
            return;
        }
        self.new_sql(window, cx);
        if let Some(field) = self.active_sql() {
            field.update(cx, |field, cx| field.set_text(sql, cx));
        }
    }

    fn select_tab(&mut self, id: u64, cx: &mut Context<Self>) {
        if !self.sqlite_import_blocks_navigation() && self.tabs.select(id) {
            self.inline_picker = None;
            self.reveal_active_sqlite_tab();
            cx.notify();
        }
    }

    fn active_sqlite_tab_index(&self) -> Option<usize> {
        let active = self.tabs.active()?;
        self.tabs.tabs().iter().position(|tab| tab.id == active.id)
    }

    fn reveal_active_sqlite_tab(&self) {
        if let Some(index) = self.active_sqlite_tab_index() {
            self.tab_scroll.scroll_to_item(index);
        }
    }

    fn tab_key(&mut self, event: &gpui::KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let tabs = self.tabs.tabs();
        let Some(active) = self.tabs.active() else { return };
        let Some(position) = tabs.iter().position(|tab| tab.id == active.id) else { return };
        let next = match event.keystroke.key.as_str() {
            "left" => (position + tabs.len() - 1) % tabs.len(),
            "right" => (position + 1) % tabs.len(),
            "home" => 0,
            "end" => tabs.len() - 1,
            "backspace" | "delete" => {
                self.close_tab(active.id, window, cx);
                cx.stop_propagation();
                return;
            }
            _ => return,
        };
        self.select_tab_with_preview(tabs[next].id, window, cx);
        cx.stop_propagation();
    }

    fn close_tab(&mut self, id: u64, window: &mut Window, cx: &mut Context<Self>) {
        if self.sqlite_import_blocks_navigation() || self.sqlite_edit_tab_blocked(id) {
            return;
        }
        self.inline_picker = None;
        let was_active = self.tabs.active().is_some_and(|tab| tab.id == id);
        if self.tabs.close(id).is_some() {
            if was_active {
                if self.tabs.tabs().is_empty() {
                    self.new_sql(window, cx);
                } else {
                    self.load_active_sqlite_preview(window, cx);
                }
            }
            self.reveal_active_sqlite_tab();
        }
        cx.notify();
    }

    fn filter_relations(&mut self, cx: &mut Context<Self>) {
        let query = self.filter.read(cx).text();
        if !query.is_empty() {
            self.sidebar.sqlite_collapsed = false;
        }
        self.matches = self.catalog.as_ref().map_or_else(Vec::new, |catalog| search::matching_relation_indices(&catalog.relations, query));
        self.cursor = 0;
        self.catalog_scroll.scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();
    }

    fn open_current_relation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(&index) = self.matches.get(self.cursor) {
            self.open_relation(index, window, cx);
        }
    }

    fn can_open_sqlite_file(&self, cx: &Context<Self>) -> bool {
        !self.busy
            && !self.choosing_file
            && !self.postgres.navigation_blocked()
            && !self.sqlite_edit_navigation_blocked()
            && !self.sqlite_import_blocks_navigation()
            && cx.global::<Settings>().database_enabled
    }

    fn open_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_sqlite_file(cx) {
            return;
        }
        self.choosing_file = true;
        let response =
            cx.prompt_for_paths(gpui::PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some(t("Open local SQLite…").into()) });
        cx.spawn_in(window, async move |this, cx| {
            let chosen = response.await;
            this.update_in(cx, |this, window, cx| {
                this.choosing_file = false;
                match chosen {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.into_iter().next() {
                            this.load(path, window, cx);
                        }
                    }
                    Ok(Err(error)) => this.error = Some(error.to_string()),
                    _ => {}
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn load(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_sqlite_file(cx) {
            return;
        }
        self.busy = true;
        self.error = None;
        self.info = None;
        self.inline_picker = None;
        let task = cx.background_spawn(async move {
            let path = std::fs::canonicalize(path).map_err(|error| error.to_string())?;
            let identity = SqliteFileIdentity::read(&path).map_err(|error| match error.kind() {
                std::io::ErrorKind::InvalidInput => t("Choose a regular SQLite file.").to_string(),
                _ => error.to_string(),
            })?;
            let (relations, more_relations) = database::sqlite_catalog_page(&path).map_err(|error| sqlite_errors::message(&error))?;
            if SqliteFileIdentity::read(&path).ok().as_ref() != Some(&identity) {
                return Err(t("The SQLite file changed while opening it. Try again.").to_string());
            }
            Ok(Catalog { path, identity, relations, more_relations })
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.busy = false;
                if cx.global::<Settings>().database_enabled {
                    match result {
                        Ok(catalog) => this.install_sqlite_catalog(catalog, window, cx),
                        Err(error) => this.error = Some(error),
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn format_sql(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(field) = self.active_sql().cloned() else { return };
        let updated = database::format_sqlite(field.read(cx).text());
        self.error = None;
        self.info = None;
        match updated {
            Ok(Some(formatted)) => {
                field.update(cx, |field, cx| field.apply_code_format(&formatted, cx));
                self.info = Some(t("SQL draft formatted.").into());
            }
            Ok(None) => self.info = Some(t("SQL draft is already formatted.").into()),
            Err(error) => self.error = Some(tf("Could not format SQL: {}", &[&error])),
        }
        window.focus(&field.focus_handle(cx));
        cx.notify();
    }

    fn switch_output(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.tabs.active().map(|tab| tab.id)
            && let Some(tab) = self.tabs.get_mut(id)
            && tab.state.plan.is_some()
            && tab.state.rows_output().is_some()
        {
            tab.state.showing_plan = !tab.state.showing_plan;
            cx.notify();
        }
    }

    fn open_relation(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(catalog) = &self.catalog else { return };
        let Some(relation) = catalog.relations.get(index).cloned() else { return };
        self.open_sqlite_relation(relation, window, cx);
    }

    fn open_sqlite_relation(&mut self, relation: Relation, window: &mut Window, cx: &mut Context<Self>) {
        let Some(catalog) = &self.catalog else { return };
        if self.choosing_file || self.sqlite_schema_refresh || self.sqlite_import_blocks_navigation() || !cx.global::<Settings>().database_enabled {
            return;
        }
        self.sidebar.drawer = false;
        let path = catalog.path.clone();
        if let Some(existing) = self.tabs.data_id(&relation) {
            self.select_tab(existing, cx);
            if !self.busy
                && let Some(tab) = self.tabs.get(existing).filter(|tab| tab.state.output.is_none())
            {
                self.preview(existing, path, PreviewJob::Browse(relation, tab.state.browse.clone()), window, cx);
            }
            return;
        } else if self.busy {
            return;
        }
        let Some(id) = self.tabs.open_data(relation.clone(), TabState::default()) else {
            self.error = Some(t("Close a data tab before opening another.").into());
            cx.notify();
            return;
        };
        self.reveal_active_sqlite_tab();
        self.preview(id, path, PreviewJob::Browse(relation, BrowseRequest::default()), window, cx);
    }

    fn spawn_sql_read<T: Send + 'static>(&self, run: impl FnOnce() -> T + Send + 'static, cx: &App) -> gpui::Task<T> {
        #[cfg(test)]
        if self.run_sql_off_executor_for_test {
            return tests::spawn_sql_worker(run, cx);
        }
        cx.background_spawn(async move { run() })
    }

    fn active_cancellation(&self) -> Option<&QueryCancellation> {
        self.sqlite_import_work
            .as_ref()
            .and_then(sqlite_import::Work::cancellable)
            .or(self.sqlite_recovery_work.as_ref().map(|work| &work.cancellation))
            .or(self.export_cancel.as_ref())
            .or(self.query_cancel.as_ref())
    }

    fn cancel_operation(&mut self, cx: &mut Context<Self>) {
        if let Some(token) = self.active_cancellation() {
            token.cancel();
            cx.notify();
        }
    }

    fn copy_preview(&mut self, cx: &mut Context<Self>) {
        if let Some(output) = self.tabs.active().and_then(|tab| tab.state.displayed_output()) {
            let preview = &output.snapshot.preview;
            let columns: Vec<_> = (0..preview.columns.len()).collect();
            let rows: Vec<_> = (0..preview.rows.len()).collect();
            let source = copy_rows::Rows { preview, exact: Some(&output.snapshot), columns: &columns, rows: &rows };
            let target = copy_rows::SqlTarget { dialect: database::SqlDialect::Sqlite, relation: None };
            let Ok(copied) = copy_rows::copy(&source, copy_rows::Format::Csv, &target) else { return };
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(copied.text));
            let mut info = if preview.more_rows {
                tf("Copied the {} rows shown as CSV. Rows that are not loaded are not included.", &[&copied.rows])
            } else {
                tn("Copied {} row as CSV.", "Copied {} rows as CSV.", copied.rows, &[])
            };
            if copied.clipped > 0 {
                info = format!("{info} {}", copy_rows::clipped_note(copied.clipped));
            }
            self.info = Some(info);
            cx.notify();
        }
    }

    fn split_handle(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let focus = self.results_split.focus();
        let owner = cx.entity().downgrade();
        let range = self.results_split.range();
        let adjustable = range.min != range.max;
        let mut semantic = Control::new(t("Database Manager"), "sqlite-results-sash", accesskit::Role::Splitter, t("Resize SQL results")).focus(focus.clone());
        semantic.disabled = !adjustable;
        let semantic = semantic.slider(range, move |size, _, cx| {
            owner
                .update(cx, |page, cx| {
                    if page.results_split.set_height(size) {
                        cx.notify();
                    }
                })
                .ok();
        });
        div()
            .id("sqlite-results-sash")
            .debug_selector(|| "sqlite-results-sash".into())
            .relative()
            .h(split::SASH_HEIGHT)
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .bg(c(p.surface))
            .border_t_1()
            .border_color(c(p.border))
            .track_focus(&focus.clone().tab_stop(adjustable))
            .child(control(semantic))
            .child(div().w(px(24.)).h(px(2.)).rounded_full().bg(c(p.text_muted)))
            .when(adjustable, |sash| {
                sash.cursor(gpui::CursorStyle::ResizeUpDown)
                    .focus(|element| element.bg(c(p.surface_active)))
                    .hover(|element| element.bg(c(p.surface_hover)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|page, event: &gpui::MouseDownEvent, window, cx| {
                            window.focus(page.results_split.focus());
                            page.results_split.begin(event.position.y);
                            cx.stop_propagation();
                        }),
                    )
                    .on_key_down(cx.listener(|page, event: &gpui::KeyDownEvent, _, cx| {
                        if let Some(changed) = page.results_split.adjust(&event.keystroke.key, event.keystroke.modifiers.shift) {
                            cx.stop_propagation();
                            if changed {
                                cx.notify();
                            }
                        }
                    }))
            })
    }

    fn tab_content(&self, window: &Window, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = self.tabs.active();
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(self.tab_strip(p, cx))
            .children(self.database_picker_layer(self.inline_picker.as_ref().map(|picker| &picker.picker), window, cx))
            .when_some(tab, |element, tab| {
                let output = tab.state.displayed_output();
                let mut body = div().relative().flex().flex_col().flex_1().min_w_0().min_h_0();
                if let Some(sql) = &tab.state.sql {
                    body = body
                        .child(self.results_split.body_probe(cx))
                        .child(
                            div()
                                .id("sqlite-sql-editor")
                                .debug_selector(|| "sqlite-sql-editor".into())
                                .h(self.results_split.editor_height())
                                .flex_none()
                                .min_h_0()
                                .flex()
                                .flex_col()
                                .gap(split::EDITOR_GAP)
                                .p(split::EDITOR_PADDING)
                                .overflow_hidden()
                                .child(div().relative().flex().flex_1().min_h_0().min_w_0().child(sql.input.clone()))
                                .child(
                                    div()
                                        .relative()
                                        .debug_selector(|| "sqlite-sql-actions".into())
                                        .flex()
                                        .flex_wrap()
                                        .gap(px(6.))
                                        .flex_none()
                                        .child(self.results_split.toolbar_probe(cx))
                                        .child(self.button(ToolbarAction::Run, p, cx))
                                        .child(self.button(ToolbarAction::RunScript, p, cx))
                                        .when(self.query_cancel.is_some(), |row| row.child(self.button(ToolbarAction::Cancel, p, cx)))
                                        .child(self.button(ToolbarAction::Explain, p, cx))
                                        .child(self.button(ToolbarAction::CheckSql, p, cx))
                                        .child(self.button(ToolbarAction::SqlActions, p, cx)),
                                ),
                        )
                        .child(self.split_handle(p, cx))
                        .children(self.sql_check_panel(&sql.input, p, cx))
                        .when_some(sql.parameters.as_ref().filter(|_| self.sqlite_sql_available(cx)), |body, parameters| {
                            body.child(parameters.render(tab.id, p, cx))
                        })
                        .child(split::drag_events(cx, |page| Some(&mut page.results_split)));
                }
                element.child(
                    body.when(tab.state.sql.is_none(), |body| {
                        if tab.state.structure.visible() {
                            body.child(self.structure_toolbar(p, cx)).child(tab.state.structure.render(p, cx))
                        } else {
                            let edit = self.sqlite_edit_target().zip(tab.state.edit.as_ref()).zip(output).and_then(|((target, editor), output)| {
                                sqlite_edit_ui::render(
                                    target,
                                    editor,
                                    &output.snapshot,
                                    !self.busy && !self.choosing_file && self.inline_picker.is_none(),
                                    p,
                                    cx,
                                )
                            });
                            body.on_mouse_down(
                                MouseButton::Right,
                                cx.listener(|page, event: &gpui::MouseDownEvent, window, cx| {
                                    page.sqlite_action_menu(ToolbarAction::DataActions, Some(event.position), window, cx);
                                    cx.stop_propagation();
                                }),
                            )
                            .child(self.browse_toolbar(&tab.state, p, cx))
                            .children(self.render_column_filter(self.inline_picker.as_ref(), p))
                            .children(edit)
                        }
                    })
                    .when(!tab.state.structure.visible(), |body| {
                        body.when_some(output, |body, output| {
                            let grid = self.render_sqlite_output(tab.id, output, &tab.state, window.viewport_size().height, p, cx);
                            body.child(self.edit_choice_workspace(edit_choices::Scope::Local(tab.id), grid, p))
                        })
                    })
                    .when(output.is_none() && tab.state.sql.as_ref().is_some_and(|sql| sql.parameters.is_none()), |body| {
                        body.child(div().p(px(10.)).text_color(c(p.text_muted)).child(t("Run SQL to see results.")))
                    }),
                )
            })
    }

    fn workspace_size_probe(&self, cx: &Context<Self>) -> impl IntoElement {
        let observed = self.workspace_width.clone();
        let page = cx.entity().downgrade();
        gpui::canvas(
            move |bounds, _, cx| {
                let width = bounds.size.width;
                if observed.replace(Some(width)) != Some(width) {
                    cx.defer(move |cx| {
                        page.update(cx, |_, cx| cx.notify()).ok();
                    });
                }
            },
            |_, (), _, _| {},
        )
        .absolute()
        .size_full()
    }
}

impl Focusable for DatabasePage {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        if let Some(focus) = self.postgres_focus(cx) {
            focus
        } else if self.catalog.is_some() {
            self.active_sql().map_or_else(|| self.tab_focus.clone(), |field| field.focus_handle(cx))
        } else {
            self.toolbar_focus[ToolbarAction::Open as usize].clone()
        }
    }
}

impl DatabasePage {
    pub(super) fn a11y_picker(&self) -> Option<&Entity<Picker>> {
        self.postgres.active_picker().or_else(|| self.inline_picker.as_ref().map(|state| &state.picker))
    }
}

impl Render for DatabasePage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *palette(cx);
        if !cx.global::<Settings>().database_enabled {
            return div()
                .id("database-disabled")
                .debug_selector(|| "database-disabled".into())
                .relative()
                .size_full()
                .p(px(12.))
                .bg(c(p.bg))
                .text_color(c(p.text_muted))
                .child(control(Control::text(
                    t("Database Manager"),
                    "database-disabled",
                    accesskit::Role::Status,
                    t("Database Manager is disabled in Settings."),
                )))
                .child(t("Database Manager is disabled in Settings."))
                .into_any_element();
        }
        let postgres_connected = self.postgres.connected();
        let connected = self.catalog.is_some();
        // Resize the dock in the same frame as the window. The probe below accounts
        // for changes to the surrounding Explorer and Projects panes.
        let viewport = window.viewport_size().width;
        if let Some(previous) = self.viewport_width.replace(viewport)
            && let Some(width) = self.workspace_width.get()
            && previous != viewport
        {
            self.workspace_width.set(Some((width + viewport - previous).clamp(px(0.), viewport)));
        }
        let compact = self.workspace_width.get().unwrap_or(viewport) < COMPACT_WORKSPACE_WIDTH;
        let show_catalog_toggle = if postgres_connected { self.postgres.uses_workspace_catalog() } else { connected && self.sqlite_import.is_none() };
        let cancel_local_sql_in_editor = self.query_cancel.is_some() && self.active_sql().is_some();
        let cancel_server_sql_in_editor = self.postgres.running_sql() && self.postgres.sql_editor_visible();
        let tab_error = if self.info.is_none() { self.tabs.active().and_then(|tab| tab.state.error.as_ref()) } else { None };
        let error = self.error.as_ref().or(tab_error);
        let mut status = error.cloned().or_else(|| self.info.clone());
        if self.busy {
            status = Some(
                match (self.export_cancel.as_ref(), self.query_cancel.as_ref()) {
                    (Some(token), _) if token.is_cancelled() => t("Cancelling export…"),
                    (Some(_), _) => t("Exporting data…"),
                    (_, Some(token)) if token.is_cancelled() => t("Cancelling query…"),
                    (_, Some(_)) => self.query_script_phase.map_or_else(|| t("Running SQL…"), sql_results::ScriptPhase::label),
                    _ if self.sqlite_schema_refresh => t("Refreshing schema…"),
                    _ => self
                        .sqlite_import_work
                        .as_ref()
                        .map(sqlite_import::Work::label)
                        .or_else(|| self.sqlite_recovery_work.as_ref().map(sqlite_recovery::Work::label))
                        .or_else(|| self.sqlite_edit_work.map(|(_, operation)| operation.label()))
                        .unwrap_or_else(|| t("Reading SQLite…")),
                }
                .into(),
            );
        }
        if postgres_connected {
            status = None;
        }
        let sidebar_menu = (!connected && !postgres_connected) || (show_catalog_toggle && self.catalog_visible());
        let body = if let Some(form) = self.render_database_connection_form(&p, cx) {
            form
        } else if let Some(prompt) = &self.export_parameters {
            prompt.render(&p, cx).into_any_element()
        } else if let Some(designer) = &self.table_designer {
            let narrow = self.workspace_width.get().unwrap_or_else(|| window.viewport_size().width) < TABLE_DESIGNER_SPLIT_WIDTH;
            designer.render(narrow, &p, cx)
        } else if let Some(diagram) = &self.schema_diagram {
            diagram.render(self, compact, &p, cx)
        } else if let Some(analysis) = &self.result_analysis {
            analysis.render(&p, cx)
        } else if let Some(notebook) = self.notebook.as_ref().filter(|notebook| notebook.visible()) {
            notebook.render(self.notebook_connection(), &p, cx)
        } else if postgres_connected {
            self.render_postgres_workspace(compact, &p, cx).into_any_element()
        } else if let Some(flow) = &self.sqlite_import {
            self.render_sqlite_import(flow, &p, cx).into_any_element()
        } else if connected {
            div()
                .flex()
                .flex_1()
                .min_w_0()
                .min_h_0()
                .when(self.catalog_visible(), |pane| {
                    pane.child(self.relation_list(&p, cx)).when(!self.catalog_only(), |pane| pane.child(self.sidebar_handle(sidebar::Axis::Width, &p, cx)))
                })
                .when(!self.catalog_only(), |pane| pane.child(self.tab_content(window, &p, cx)))
                .into_any_element()
        } else {
            self.saved_connection_landing(compact, &p, cx).into_any_element()
        };
        let connection_context = if let Some(label) = self.postgres.connection_label() {
            let access = self.postgres.write_access_label();
            let details = self.postgres.engine_label().map_or_else(|| access.to_owned(), |engine| format!("{engine} · {access}"));
            // A DuckDB file is local, as a SQLite file is: it shows its path and no server environment.
            let path = self.postgres.connection_path().map(str::to_owned);
            let environment = if path.is_some() { (t("Local").to_owned(), p.text_muted) } else { self.postgres.environment_indicator(&p) };
            Some(ConnectionContext {
                id: "database-connection-context",
                label: label.to_owned(),
                details,
                environment,
                path,
                security: self.postgres.connection_security(),
            })
        } else {
            self.catalog.as_ref().map(|catalog| {
                let access = match self.sqlite_edit_target() {
                    Some(target) if self.active_sqlite_edit(target).is_some_and(|(editor, _)| editor.armed) => t("Staged edits enabled"),
                    Some(_) => t("Writes require review"),
                    None => t("Read-only"),
                };
                ConnectionContext {
                    id: "sqlite-file",
                    label: file_label(&catalog.path),
                    details: format!("SQLite · {access}"),
                    environment: (t("Local").to_owned(), p.text_muted),
                    path: Some(catalog.path.to_string_lossy().into_owned()),
                    security: None,
                }
            })
        };
        div()
            .id("native-database")
            .debug_selector(|| "native-database".into())
            .key_context("DatabaseWorkspace")
            .on_action(cx.listener(|page, _: &OpenDatabaseObject, window, cx| page.pick_database_object(window, cx)))
            .on_action(|_: &DatabaseFocusNext, window, _| window.focus_next())
            .on_action(|_: &DatabaseFocusPrevious, window, _| window.focus_prev())
            .map(|element| keys::bind(element, cx))
            .tab_group()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .min_h_0()
            .min_w_0()
            .text_size(px(text::SM.0))
            .text_color(c(p.text))
            .bg(c(p.bg))
            .child(self.workspace_size_probe(cx))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(5.))
                    .px(px(10.))
                    .py(px(4.))
                    .bg(c(p.surface))
                    .border_b_1()
                    .border_color(c(p.border))
                    .when_some(connection_context, |element, ConnectionContext { id, label, details, environment: (environment, color), path, security }| {
                        let local = path.is_some();
                        let context = if local { details.clone() } else { format!("{environment} · {details}") };
                        let description = security.as_ref().map_or_else(|| context.clone(), |(trust, route)| format!("{context} · {trust} · {route}"));
                        let tooltip = path.map_or_else(|| description.clone(), |path| format!("{path}\n{description}"));
                        element.child(
                            div()
                                .id(id)
                                .debug_selector(move || id.into())
                                .relative()
                                .flex()
                                .min_w_0()
                                .min_w(px(168.))
                                .when_else(compact && postgres_connected, |header| header.flex_none().w_full(), |header| header.flex_1())
                                .flex_col()
                                .child(control(Control::text(t("Database Manager"), id, accesskit::Role::Label, format!("{label} · {description}"))))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(6.))
                                        .child(div().min_w_0().truncate().font_weight(gpui::FontWeight::SEMIBOLD).child(label))
                                        .child(
                                            div()
                                                .debug_selector(|| "database-connection-environment".into())
                                                .flex_none()
                                                .px(px(5.))
                                                .border_l_2()
                                                .border_color(c(color))
                                                .bg(c(p.surface))
                                                .text_size(px(text::XXS.0))
                                                .when(local, |badge| {
                                                    badge.relative().child(control(Control::text(
                                                        t("Database Manager"),
                                                        "database-local-environment",
                                                        accesskit::Role::Label,
                                                        environment.clone(),
                                                    )))
                                                })
                                                .child(environment),
                                        ),
                                )
                                .child(div().line_clamp(2).text_color(c(p.text_muted)).text_size(px(text::XXS.0)).child(details))
                                .when_some(security, |element, (trust, route)| {
                                    element.child(
                                        div()
                                            .debug_selector(|| "database-connection-security".into())
                                            .flex()
                                            .min_w_0()
                                            .gap(px(4.))
                                            .text_color(c(p.text_muted))
                                            .text_size(px(text::XXS.0))
                                            .child(div().flex_none().child(trust))
                                            .child(div().min_w_0().truncate().child(format!("· {route}"))),
                                    )
                                })
                                .tooltip(move |_, cx| cx.new(|_| Tooltip(tooltip.clone().into())).into()),
                        )
                    })
                    .when(
                        self.export_parameters.is_none()
                            && self.table_designer.is_none()
                            && self.schema_diagram.is_none()
                            && self.result_analysis.is_none()
                            && !self.notebook.as_ref().is_some_and(notebook::Notebook::visible)
                            && !self.postgres.connection_form_is_open()
                            && !self.postgres.session_activity_open(),
                        |row| {
                            row.when(connected || postgres_connected, |row| row.child(self.button(ToolbarAction::OpenObject, &p, cx)))
                                .child(self.button(ToolbarAction::Open, &p, cx))
                                .when(!self.postgres.notebook_unavailable(), |row| row.child(self.button(ToolbarAction::Notebook, &p, cx)))
                                .when(connected || postgres_connected, |row| row.child(self.button(ToolbarAction::DesignTable, &p, cx)))
                                .when(self.schema_diagram_available(), |row| row.child(self.button(ToolbarAction::SchemaDiagram, &p, cx)))
                                .when(!cancel_server_sql_in_editor && (!sidebar_menu || self.postgres.can_cancel()), |row| {
                                    row.child(self.button(ToolbarAction::ProbePostgres, &p, cx))
                                })
                                .when(connected || postgres_connected, |row| row.child(self.button(ToolbarAction::RefreshSchema, &p, cx)))
                                .when(connected && !postgres_connected && !self.sqlite_import_blocks_navigation(), |row| {
                                    row.child(self.button(ToolbarAction::SavedQueries, &p, cx))
                                })
                                .when(postgres_connected && self.postgres.unsaved(), |row| row.child(self.button(ToolbarAction::SavePostgres, &p, cx)))
                                .when(postgres_connected, |row| row.child(self.button(ToolbarAction::DisconnectPostgres, &p, cx)))
                                .when(show_catalog_toggle, |row| row.child(self.button(ToolbarAction::ToggleCatalog, &p, cx)))
                        },
                    ),
            )
            .child(self.postgres.panel(&p))
            .when(self.postgres.ssh_reauth_needed(), |element| element.child(self.ssh_reauth_row(&p, cx)))
            .when_some(self.saved_query_notice, |element, message| {
                element.child(
                    div()
                        .relative()
                        .flex_none()
                        .px(px(10.))
                        .py(px(5.))
                        .text_color(c(p.text_muted))
                        .child(control(Control::text(t("Database Manager"), "database-saved-query-status", accesskit::Role::Status, message)))
                        .child(message),
                )
            })
            .when_some(status, |element, status| {
                element.child(
                    div()
                        .relative()
                        .flex_none()
                        .px(px(10.))
                        .py(px(5.))
                        .text_color(c(if !self.busy && error.is_some() { p.danger } else { p.text_muted }))
                        .flex()
                        .items_center()
                        .gap(px(8.))
                        .child(control(Control::live_status(t("Database Manager"), "sqlite-status", status.clone())))
                        .child(status)
                        .when(!cancel_local_sql_in_editor && self.active_cancellation().is_some(), |row| row.child(self.button(ToolbarAction::Cancel, &p, cx))),
                )
            })
            .child(body)
            .children(self.sidebar_drag_events(cx))
            .children(self.database_picker_layer(self.postgres.active_picker(), window, cx))
            .into_any_element()
    }
}

fn file_label(path: &Path) -> String {
    path.file_name().unwrap_or(path.as_os_str()).to_string_lossy().into_owned()
}

fn grid_cell(value: String, subdued: bool, p: &Palette) -> impl IntoElement {
    grid_cell_sized(value, subdued, COLUMN_WIDTH, p)
}

fn grid_cell_sized(value: String, subdued: bool, width: f32, p: &Palette) -> gpui::Div {
    div()
        .w(px(width))
        .flex_none()
        .px(px(grid::CELL_PADDING))
        .border_r_1()
        .border_b_1()
        .border_color(c(p.border))
        .font_family(ui::MONO_FONT)
        .text_color(c(if subdued { p.text_muted } else { p.text }))
        .line_height(px(ROW_HEIGHT))
        .truncate()
        .child(value)
}

#[cfg(test)]
#[path = "workbench_database_tests.rs"]
mod tests;
