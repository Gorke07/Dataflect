//! Native PostgreSQL catalog and data workspace.

use database::Preview;
use gpui::{EntityId, Pixels, ScrollHandle};

use super::super::tabs::{MAX_DATA_TABS, MAX_SQL_TABS, new_sql_tab_hint};
use super::{
    driver::{RemoteCatalog, RemoteRelation},
    *,
};
use crate::workbench::database_glue::grid::ColumnWidths;

#[path = "workbench_database_postgres_edit_ui.rs"]
pub(super) mod edit_ui;
#[path = "workbench_database_postgres_workspace_refresh.rs"]
mod refresh;
#[path = "workbench_database_postgres_result_grid.rs"]
mod result_grid;
#[path = "workbench_database_postgres_sql.rs"]
pub(super) mod sql;
#[path = "workbench_database_postgres_workspace_drafts.rs"]
mod sql_drafts;
#[path = "workbench_database_postgres_structure_ui.rs"]
pub(super) mod structure_ui;

const RELATION_HEIGHT: f32 = ROW_HEIGHT;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CatalogRow {
    Schema(usize),
    Relation(usize),
}

struct CatalogSchema {
    name: String,
    relations: Vec<usize>,
    expanded: bool,
}

fn catalog_schemas(relations: &[RemoteRelation]) -> Vec<CatalogSchema> {
    let mut schemas = Vec::<CatalogSchema>::new();
    let mut indices = std::collections::HashMap::new();
    for (index, relation) in relations.iter().enumerate() {
        let group = *indices.entry(relation.schema.as_str()).or_insert_with(|| {
            let group = schemas.len();
            schemas.push(CatalogSchema { name: relation.schema.clone(), relations: Vec::new(), expanded: false });
            group
        });
        schemas[group].relations.push(index);
    }
    schemas
}

fn grouped_catalog_rows(schemas: &[CatalogSchema]) -> Vec<CatalogRow> {
    schemas
        .iter()
        .enumerate()
        .flat_map(|(index, schema)| {
            std::iter::once(CatalogRow::Schema(index)).chain(schema.relations.iter().copied().filter(|_| schema.expanded).map(CatalogRow::Relation))
        })
        .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WorkspaceView {
    Data,
    Sql,
    Structure,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DocumentKind {
    Data,
    Sql,
}

struct DocumentTab<'a> {
    id: u64,
    kind: DocumentKind,
    label: String,
    controls: &'a TabControls,
    selected: bool,
    closable: bool,
    pending: bool,
}

pub(super) struct GridNavigation {
    focus: FocusHandle,
    cursor: usize,
    row_selection: grid::RowSelection,
    x: ScrollHandle,
    y: UniformListScrollHandle,
    revision: u64,
}

pub(super) struct TabControls {
    focus: FocusHandle,
    close: FocusHandle,
}

impl TabControls {
    pub(super) fn new(cx: &mut Context<DatabasePage>) -> Self {
        Self { focus: cx.focus_handle(), close: cx.focus_handle() }
    }
}

pub(super) struct DataTab {
    pub(super) id: u64,
    pub(super) selected: Option<RemoteRelation>,
    pub(super) preview: Option<Preview>,
    pub(super) edit: edit_ui::Editor,
    pub(super) structure: super::structure::State,
    pub(super) browse: postgres_browse::State,
    controls: TabControls,
    data_grid: GridNavigation,
    pub(super) data_widths: ColumnWidths,
    row_inspector: Option<crate::workbench::database_glue::inspector::RowMode>,
    column_layout: Vec<String>,
    structure_navigation: structure_ui::Navigation,
    show_structure: bool,
}

impl DataTab {
    fn new(id: u64, selected: Option<RemoteRelation>, cx: &mut Context<DatabasePage>) -> Self {
        Self {
            id,
            selected,
            preview: None,
            edit: edit_ui::Editor::new(cx),
            structure: super::structure::State::new(cx),
            browse: postgres_browse::State::new(cx),
            controls: TabControls::new(cx),
            data_grid: GridNavigation::new(cx),
            data_widths: ColumnWidths::default(),
            row_inspector: None,
            column_layout: Vec::new(),
            structure_navigation: structure_ui::Navigation::new(cx),
            show_structure: false,
        }
    }
}

impl GridNavigation {
    pub(super) fn new(cx: &mut Context<DatabasePage>) -> Self {
        Self {
            focus: cx.focus_handle(),
            cursor: 0,
            row_selection: grid::RowSelection::default(),
            x: ScrollHandle::new(),
            y: UniformListScrollHandle::new(),
            revision: 0,
        }
    }

    pub(super) fn reset(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.cursor = 0;
        self.row_selection.clear();
        self.x = ScrollHandle::new();
        self.y = UniformListScrollHandle::new();
    }
}

pub(in crate::workbench::database_glue) struct Session {
    pub(super) endpoint: Endpoint,
    pub(super) ca: Option<String>,
    pub(super) password: String,
    pub(super) entered_saved_password: bool,
    pub(super) catalog: RemoteCatalog,
    pub(super) activity: Option<super::session_activity::Report>,
    pub(super) schema_revision: u64,
    pub(super) profile: Option<profiles::Profile>,
    pub(super) data: DataTab,
    filter: Entity<TextField>,
    _filter_subscription: Subscription,
    catalog_schemas: Vec<CatalogSchema>,
    catalog_rows: Vec<CatalogRow>,
    catalog_searching: bool,
    cursor: usize,
    list_focus: FocusHandle,
    list_scroll: UniformListScrollHandle,
    view: WorkspaceView,
    data_focus: FocusHandle,
    structure_focus: FocusHandle,
    pub(super) sql: sql::Editor,
    pub(super) history: sql::history_ui::History,
    parked_data: Vec<DataTab>,
    parked_sql: Vec<sql::Editor>,
    arm_new_data: bool,
    next_document: u64,
    next_sql_number: u64,
    new_sql_focus: FocusHandle,
    tab_scroll: ScrollHandle,
    pub(super) completion: Arc<crate::database_sql_completion::PostgresCompletion>,
}

impl Session {
    pub(in crate::workbench::database_glue) fn analysis_sources(
        &self,
    ) -> Option<(crate::workbench::database_glue::result_analysis::Snapshot, Vec<crate::workbench::database_glue::result_analysis::Snapshot>)> {
        use crate::workbench::database_glue::result_analysis::Snapshot;

        let sql_data = |editor: &sql::Editor| {
            let result = editor.result.as_ref()?;
            if !editor.has_query_result() {
                return None;
            }
            Some(Snapshot { title: result.active_title(editor.tab_number), preview: result.active().preview.clone() })
        };
        let table_data = |tab: &DataTab| {
            let relation = tab.selected.as_ref()?;
            Some(Snapshot { title: format!("{}.{}", display_text(&relation.schema), display_text(&relation.name)), preview: tab.preview.clone()? })
        };
        let source = match self.view {
            WorkspaceView::Data => table_data(&self.data)?,
            WorkspaceView::Sql => sql_data(&self.sql)?,
            WorkspaceView::Structure => return None,
        };
        let mut others = Vec::new();
        if self.sql_active()
            && let Some(results) = &self.sql.result
        {
            others.extend(results.other_results(self.sql.tab_number).map(|(title, result)| Snapshot { title, preview: result.preview.clone() }));
        }
        others.extend(self.parked_sql.iter().filter_map(sql_data).chain(self.parked_data.iter().filter_map(table_data)));
        let other = if self.sql_active() { table_data(&self.data) } else { sql_data(&self.sql) };
        others.extend(other);
        Some((source, others))
    }

    pub(super) fn new(
        endpoint: Endpoint,
        ca: Option<String>,
        password: String,
        catalog: RemoteCatalog,
        profile: Option<profiles::Profile>,
        window: &mut Window,
        cx: &mut Context<DatabasePage>,
    ) -> Self {
        let filter = cx.new(|cx| TextField::new(t("Find tables and views"), cx).with_tab_stop());
        let subscription = cx.subscribe_in(&filter, window, |page, field, event: &FieldEvent, window, cx| {
            let Some(session) = page.postgres.session.as_mut().filter(|session| field.entity_id() == session.filter.entity_id()) else { return };
            match event {
                FieldEvent::Changed => {
                    session.filter_relations(field.read(cx).text());
                    cx.notify();
                }
                FieldEvent::Submit => page.open_current_postgres_relation(window, cx),
                _ => {}
            }
        });
        let catalog_schemas = catalog_schemas(&catalog.relations);
        let catalog_rows = grouped_catalog_rows(&catalog_schemas);
        let completion = Arc::new(completion_matcher(&endpoint, &[], false));
        Self {
            endpoint,
            ca,
            password,
            entered_saved_password: false,
            catalog,
            activity: None,
            schema_revision: 0,
            profile,
            data: DataTab::new(0, None, cx),
            filter,
            _filter_subscription: subscription,
            catalog_schemas,
            catalog_rows,
            catalog_searching: false,
            cursor: 0,
            list_focus: cx.focus_handle(),
            list_scroll: UniformListScrollHandle::new(),
            view: WorkspaceView::Data,
            data_focus: cx.focus_handle(),
            structure_focus: cx.focus_handle(),
            sql: sql::Editor::new(1, 1, completion.clone(), window, cx),
            history: sql::history_ui::History::new(cx),
            parked_data: Vec::new(),
            parked_sql: Vec::new(),
            arm_new_data: false,
            next_document: 2,
            next_sql_number: 2,
            new_sql_focus: cx.focus_handle(),
            tab_scroll: ScrollHandle::new(),
            completion,
        }
    }

    pub(in crate::workbench::database_glue) fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self.view {
            WorkspaceView::Data => self.filter.focus_handle(cx),
            WorkspaceView::Sql => self.sql.focus_handle(cx),
            WorkspaceView::Structure if self.data.structure.snapshot.is_some() && self.data.structure.comparison.is_none() => {
                self.data.structure_navigation.focus_handle()
            }
            WorkspaceView::Structure => self.structure_focus.clone(),
        }
    }

    pub(super) fn sql_active(&self) -> bool {
        self.view == WorkspaceView::Sql
    }

    pub(super) fn data_active(&self) -> bool {
        self.view == WorkspaceView::Data
    }

    #[cfg(test)]
    pub(super) fn catalog_filter(&self) -> &Entity<TextField> {
        &self.filter
    }

    pub(super) fn structure_active(&self) -> bool {
        self.view == WorkspaceView::Structure
    }

    pub(super) fn connection_id(&self) -> EntityId {
        self.filter.entity_id()
    }

    pub(super) fn data_identity(&self) -> (EntityId, u64) {
        (self.connection_id(), self.data.id)
    }

    pub(super) fn show_data(&mut self) {
        self.view = WorkspaceView::Data;
        self.data.show_structure = false;
        self.reveal_document(self.data.id);
    }

    fn grid_is_current(&self, identity: EntityId, document_id: u64, view: WorkspaceView) -> bool {
        self.connection_id() == identity
            && self.view == view
            && match view {
                WorkspaceView::Sql => self.sql.tab_id == document_id,
                WorkspaceView::Data => self.data.id == document_id,
                WorkspaceView::Structure => false,
            }
    }

    pub(super) fn has_pending_edits(&self) -> bool {
        self.data.edit.has_pending() || self.parked_data.iter().any(|tab| tab.edit.has_pending())
    }

    pub(super) fn disarm_edits(&mut self) {
        self.arm_new_data = false;
        self.data.edit.armed = false;
        for tab in &mut self.parked_data {
            tab.edit.armed = false;
        }
    }

    pub(super) fn arm_edits(&mut self) {
        if self.endpoint.engine == Engine::SqlServer && self.data.edit.sqlserver_target.is_none() {
            return;
        }
        self.data.edit.armed = true;
        if self.endpoint.engine != Engine::Postgres {
            return;
        }
        self.arm_new_data = true;
        for tab in &mut self.parked_data {
            if !tab.edit.outcome_unknown {
                tab.edit.armed = true;
            }
        }
    }

    pub(super) fn can_disarm_active_edits(&self) -> bool {
        match self.endpoint.engine {
            Engine::Postgres => !self.has_pending_edits(),
            Engine::Mysql | Engine::SqlServer | Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => {
                !self.data.edit.has_pending()
            }
        }
    }

    pub(super) fn disarm_active_edits(&mut self) {
        match self.endpoint.engine {
            Engine::Postgres => self.disarm_edits(),
            Engine::Mysql | Engine::SqlServer | Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => {
                self.data.edit.armed = false
            }
        }
    }

    pub(super) fn set_completion(&mut self, completion: Arc<crate::database_sql_completion::PostgresCompletion>, cx: &mut Context<DatabasePage>) {
        self.completion = completion;
        for editor in std::iter::once(&self.sql).chain(&self.parked_sql) {
            editor.field.update(cx, |field, cx| field.set_postgres_completion(self.completion.clone(), cx));
        }
    }

    pub(super) fn open_data(&mut self, relation: RemoteRelation, cx: &mut Context<DatabasePage>) -> bool {
        if self.data.selected.as_ref() == Some(&relation) {
            return true;
        }
        let next = if let Some(index) = self.parked_data.iter().position(|tab| tab.selected.as_ref() == Some(&relation)) {
            self.parked_data.remove(index)
        } else {
            let limit = self.parked_data.len() + usize::from(self.data.selected.is_some()) >= MAX_DATA_TABS;
            if limit || self.next_document == u64::MAX {
                return false;
            }
            let id = self.next_document;
            self.next_document += 1;
            let mut tab = DataTab::new(id, Some(relation), cx);
            tab.edit.armed = self.arm_new_data;
            tab
        };
        let previous = std::mem::replace(&mut self.data, next);
        if previous.selected.is_some() {
            self.parked_data.push(previous);
        }
        true
    }

    fn select_document(&mut self, id: u64, kind: DocumentKind) -> bool {
        match kind {
            DocumentKind::Data => {
                if self.data.id != id {
                    let Some(index) = self.parked_data.iter().position(|tab| tab.id == id) else { return false };
                    std::mem::swap(&mut self.data, &mut self.parked_data[index]);
                }
                self.view = if self.data.show_structure { WorkspaceView::Structure } else { WorkspaceView::Data };
            }
            DocumentKind::Sql => {
                if self.sql.tab_id != id {
                    let Some(index) = self.parked_sql.iter().position(|tab| tab.tab_id == id) else { return false };
                    std::mem::swap(&mut self.sql, &mut self.parked_sql[index]);
                }
                self.view = WorkspaceView::Sql;
            }
        }
        true
    }

    pub(super) fn can_open_sql(&self) -> bool {
        self.next_document < u64::MAX && self.parked_sql.len() + 1 < MAX_SQL_TABS
    }

    pub(super) fn open_sql(&mut self, window: &mut Window, cx: &mut Context<DatabasePage>) -> bool {
        if !self.can_open_sql() {
            return false;
        }
        let id = self.next_document;
        self.next_document += 1;
        let next = sql::Editor::new(id, self.next_sql_number, self.completion.clone(), window, cx);
        self.next_sql_number += 1;
        self.parked_sql.push(std::mem::replace(&mut self.sql, next));
        self.view = WorkspaceView::Sql;
        true
    }

    fn close_document(&mut self, id: u64, kind: DocumentKind, cx: &mut Context<DatabasePage>) -> bool {
        match kind {
            DocumentKind::Data if self.data.id == id => {
                if self.data.edit.has_pending() {
                    return false;
                }
                let next = self.parked_data.iter().enumerate().max_by_key(|(_, tab)| tab.id).map(|(index, _)| index);
                self.data = next.map_or_else(|| DataTab::new(0, None, cx), |index| self.parked_data.remove(index));
                if !self.sql_active() {
                    self.view = if self.data.show_structure { WorkspaceView::Structure } else { WorkspaceView::Data };
                }
            }
            DocumentKind::Data => {
                let Some(index) = self.parked_data.iter().position(|tab| tab.id == id && !tab.edit.has_pending()) else { return false };
                self.parked_data.remove(index);
            }
            DocumentKind::Sql if self.sql.tab_id == id => {
                let Some(index) = self.parked_sql.iter().enumerate().max_by_key(|(_, tab)| tab.tab_id).map(|(index, _)| index) else { return false };
                self.sql = self.parked_sql.remove(index);
            }
            DocumentKind::Sql => {
                let Some(index) = self.parked_sql.iter().position(|tab| tab.tab_id == id) else { return false };
                self.parked_sql.remove(index);
            }
        }
        true
    }

    fn documents(&self) -> Vec<DocumentTab<'_>> {
        let has_other_sql = !self.parked_sql.is_empty();
        let mut tabs = std::iter::once(&self.sql)
            .chain(&self.parked_sql)
            .map(|editor| DocumentTab {
                id: editor.tab_id,
                kind: DocumentKind::Sql,
                label: if editor.tab_number == 1 { t("SQL").into() } else { format!("{} {}", t("SQL"), editor.tab_number) },
                controls: &editor.tab,
                selected: self.sql_active() && editor.tab_id == self.sql.tab_id,
                closable: has_other_sql,
                pending: false,
            })
            .chain(std::iter::once(&self.data).chain(&self.parked_data).filter_map(|tab| {
                let relation = tab.selected.as_ref()?;
                let pending = tab.edit.has_pending();
                Some(DocumentTab {
                    id: tab.id,
                    kind: DocumentKind::Data,
                    label: format!("{}.{}", display_text(&relation.schema), display_text(&relation.name)),
                    controls: &tab.controls,
                    selected: !self.sql_active() && tab.id == self.data.id,
                    closable: !pending,
                    pending,
                })
            }))
            .collect::<Vec<_>>();
        tabs.sort_unstable_by_key(|tab| tab.id);
        tabs
    }

    pub(super) fn reveal_document(&self, id: u64) {
        if let Some(index) = self.documents().iter().position(|tab| tab.id == id) {
            self.tab_scroll.scroll_to_item(index);
        }
    }

    pub(super) fn reset_structure_scroll(&mut self) {
        self.data.structure_navigation.reset();
    }

    pub(super) fn set_preview(&mut self, preview: Preview) {
        self.data.edit.preview_changed();
        if self.data.column_layout != preview.columns {
            self.data.data_widths = ColumnWidths::default();
            self.data.column_layout.clone_from(&preview.columns);
        }
        self.data.preview = Some(preview);
        self.data.row_inspector = None;
        self.data.data_grid.reset();
    }

    pub(super) fn invalidate_written_table(&mut self, relation: &RemoteRelation) {
        for tab in std::iter::once(&mut self.data).chain(&mut self.parked_data) {
            if tab.selected.as_ref() == Some(relation) && !tab.edit.has_pending() {
                tab.preview = None;
                tab.row_inspector = None;
                tab.data_grid.reset();
            }
        }
    }

    fn filter_relations(&mut self, query: &str) {
        let query = query.trim();
        self.catalog_searching = !query.is_empty();
        if !self.catalog_searching {
            self.catalog_rows = grouped_catalog_rows(&self.catalog_schemas);
            self.cursor = 0;
            self.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
            return;
        }
        let relations = self.catalog.relations.iter().map(|relation| (relation.schema.as_str(), relation.name.as_str()));
        self.catalog_rows = super::super::search::matching_server_relation_indices(relations, query).into_iter().map(CatalogRow::Relation).collect();
        self.cursor = 0;
        self.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
    }
}

impl DatabasePage {
    pub(in crate::workbench::database_glue) fn postgres_query_cancel_focus(&self, cx: &App) -> Option<FocusHandle> {
        if let Some(session) = &self.postgres.session
            && session.data_active()
            && session.data.selected.is_some()
        {
            // The data tab stays visible even when the compact catalog is closed.
            return Some(session.data.controls.focus.clone());
        }
        self.postgres_focus(cx)
    }

    pub(in crate::workbench::database_glue) fn postgres_workspace(&self, compact: bool, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let body = div().id("postgres-workspace").debug_selector(|| "postgres-workspace".into()).flex().flex_1().min_h_0().min_w_0();
        let Some(session) = self.postgres.session.as_ref() else { return body };
        if let Some(activity) = &session.activity {
            return body.child(activity.render(p, cx));
        }
        if let Some(flow) = &self.postgres.import {
            return body.child(self.render_postgres_import(flow, p, cx));
        }
        if let Some(report) = &self.postgres.schema_report {
            return body.child(self.render_schema_comparison(report, p, cx));
        }
        if let Some(report) = self.postgres.data_report.as_ref().filter(|report| report.is_paged()) {
            return body.child(self.render_data_comparison(report, compact, p, cx));
        }
        let available = !self.postgres.running() && !self.choosing_file && self.postgres.picker.is_none();
        let view = if let Some(report) = &self.postgres.data_report {
            self.render_data_comparison(report, compact, p, cx).into_any_element()
        } else if session.sql_active() {
            self.postgres_sql_editor(session, available, p, cx).into_any_element()
        } else if session.structure_active() {
            let content = if let Some(comparison) = &session.data.structure.comparison {
                super::structure::render_comparison(comparison, p).into_any_element()
            } else if let Some(snapshot) = &session.data.structure.snapshot {
                structure_ui::render(session.endpoint.engine, snapshot, &session.data.structure_navigation, session.data.structure.visible_diagram(), p, cx)
                    .into_any_element()
            } else {
                let hint = if session.data.selected.is_some() {
                    t("Load the structure of the selected relation.")
                } else {
                    t("Choose a relation to inspect its structure.")
                };
                structure_ui::status(hint, false, p).into_any_element()
            };
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .child(self.postgres_structure_toolbar(session, available, p, cx))
                .child(content)
                .into_any_element()
        } else if let Some((relation, preview)) = session.data.selected.as_ref().zip(session.data.preview.as_ref()) {
            let title = format!("{}.{}", display_text(&relation.schema), display_text(&relation.name));
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .on_mouse_down(MouseButton::Right, {
                    let owner = session.data_identity();
                    cx.listener(move |page, event: &gpui::MouseDownEvent, window, cx| {
                        page.pick_postgres_data_action(owner, Some(event.position), window, cx);
                        cx.stop_propagation();
                    })
                })
                .child(postgres_browse::toolbar(
                    postgres_browse::Target { identity: session.connection_id(), tab_id: session.data.id },
                    session.endpoint.engine,
                    &session.data.browse,
                    preview,
                    available && !session.data.edit.has_pending(),
                    p,
                    cx,
                ))
                .children(self.render_column_filter(self.postgres.picker.as_ref(), p))
                .children(self.postgres_edit_controls(session, relation, preview, available, p, cx))
                .child(self.edit_choice_workspace(
                    super::super::edit_choices::Scope::Server(session.connection_id(), session.data.id),
                    self.postgres_grid(session, &title, preview, p, cx).into_any_element(),
                    p,
                ))
                .into_any_element()
        } else {
            let hint = if self.postgres.running() {
                t("Loading database rows…")
            } else if session.data.selected.is_some() {
                t("No data preview is loaded.")
            } else {
                t("Choose a table or view to preview its data.")
            };
            data_preview_status(hint, p).into_any_element()
        };
        let contents = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(self.postgres_document_strip(session, available, compact, p, cx))
            .when(!self.postgres.comparison_open() && !session.sql_active() && session.data.selected.is_some(), |panel| {
                panel.child(
                    div()
                        .flex()
                        .flex_none()
                        .gap(px(8.))
                        .px(px(8.))
                        .border_b_1()
                        .border_color(c(p.border))
                        .child(self.postgres_view_button(session, false, available, p, cx))
                        .child(self.postgres_view_button(session, true, available, p, cx)),
                )
            })
            .child(view);
        body.when(self.catalog_visible(), |body| {
            body.child(self.postgres_catalog(session, available, p, cx))
                .when(!self.catalog_only(), |body| body.child(self.sidebar_handle(sidebar::Axis::Width, p, cx)))
        })
        .when(!self.catalog_only(), |body| body.child(contents))
    }

    fn postgres_document_strip(&self, session: &Session, available: bool, compact: bool, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let identity = session.connection_id();
        let documents = session.documents();
        let tab_width = px(if compact { 146. } else { 240. });
        let new_sql = available && session.can_open_sql();
        let label = t("New SQL tab");
        let mut semantic = Control::new(t("Database Manager"), "postgres-new-sql", accesskit::Role::Button, label).focus(session.new_sql_focus.clone());
        semantic.disabled = !new_sql;
        if new_sql {
            semantic = semantic.on_entity(cx.entity().downgrade(), move |page, window, cx| page.new_postgres_sql(identity, window, cx));
        }
        let at_cap = available && !new_sql;
        if at_cap {
            semantic = semantic.description(new_sql_tab_hint(false));
        }
        let new = div()
            .id("postgres-new-sql")
            .debug_selector(|| "postgres-new-sql".into())
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .w(px(36.))
            .h(px(30.))
            .border_l_1()
            .border_color(c(p.border))
            .text_color(c(if new_sql { p.text } else { p.text_muted }))
            .track_focus(&session.new_sql_focus.clone().tab_stop(new_sql))
            .focus(|button| button.bg(c(p.surface_active)))
            .child(control(semantic))
            .child(icon("plus", 15., if new_sql { p.text } else { p.text_muted }))
            .tooltip(move |_, cx| cx.new(|_| Tooltip(new_sql_tab_hint(!at_cap).into())).into())
            .when(new_sql, |element| {
                element
                    .cursor_pointer()
                    .hover(|button| button.bg(c(p.surface_hover)))
                    .on_click(cx.listener(move |page, event: &gpui::ClickEvent, window, cx| {
                        if !event.is_keyboard() {
                            page.new_postgres_sql(identity, window, cx);
                        }
                    }))
                    .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            cx.stop_propagation();
                            page.new_postgres_sql(identity, window, cx);
                        }
                    }))
            });
        div()
            .flex()
            .flex_none()
            .min_w_0()
            .debug_selector(|| "postgres-tab-strip".into())
            .border_b_1()
            .border_color(c(p.border))
            .bg(c(p.surface))
            .child(div().id("postgres-document-tabs").flex().flex_1().min_w_0().overflow_x_scroll().track_scroll(&session.tab_scroll).children(
                documents.into_iter().map(|tab| {
                    let selectable = available || self.can_select_cached_postgres_tab(cx) && session.document_is_cached(tab.id, tab.kind);
                    self.postgres_document_tab(identity, tab, selectable, available, tab_width, p, cx).into_any_element()
                }),
            ))
            .child(new)
    }

    fn postgres_document_tab(
        &self,
        identity: EntityId,
        tab: DocumentTab<'_>,
        selectable: bool,
        available: bool,
        max_width: Pixels,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let DocumentTab { id, kind, label, controls, selected, closable, pending } = tab;
        let key = format!("postgres-document-{id}");
        let choose = move |page: &mut Self, window: &mut Window, cx: &mut Context<Self>| page.select_postgres_document(identity, id, kind, window, cx);
        let close = move |page: &mut Self, window: &mut Window, cx: &mut Context<Self>| page.close_postgres_document(identity, id, kind, window, cx);
        let mut semantic =
            Control::new(t("Database Manager"), key.clone(), accesskit::Role::Tab, label.clone()).focus(controls.focus.clone()).selected(selected);
        if pending {
            semantic = semantic.description(t("Pending edits"));
        }
        semantic.disabled = !selectable;
        if selectable {
            semantic = semantic.on_entity(cx.entity().downgrade(), choose);
        }
        let close_key = format!("postgres-close-document-{id}");
        let mut close_semantic =
            Control::new(t("Database Manager"), close_key.clone(), accesskit::Role::Button, tf("Close tab {}", &[&label])).focus(controls.close.clone());
        close_semantic.disabled = !available;
        if available {
            close_semantic = close_semantic.on_entity(cx.entity().downgrade(), close);
        }
        crate::workbench::database_glue::tab_strip::document_tab(selected, p)
            .max_w(max_width)
            .min_w(px(94.))
            .when(closable && available, |tab| {
                tab.on_mouse_up(
                    gpui::MouseButton::Middle,
                    cx.listener(move |page, _, window, cx| {
                        cx.stop_propagation();
                        close(page, window, cx);
                    }),
                )
            })
            .child(
                div()
                    .id(("postgres-document", id))
                    .debug_selector(move || key.clone())
                    .relative()
                    .flex()
                    .flex_grow()
                    .min_w_0()
                    .h_full()
                    .items_center()
                    .px(px(9.))
                    .gap(px(5.))
                    .track_focus(&controls.focus.clone().tab_stop(selectable))
                    .focus(|button| button.bg(c(p.surface_active)))
                    .when(selected, |tab| tab.font_weight(gpui::FontWeight::SEMIBOLD))
                    .child(control(semantic))
                    .child(icon(if kind == DocumentKind::Sql { "code" } else { "table" }, 13., if selected { p.accent } else { p.text_muted }))
                    .child(div().min_w_0().truncate().child(label.clone()))
                    .tooltip(move |_, cx| cx.new(|_| Tooltip(label.clone().into())).into())
                    .when(pending, |tab| tab.child(div().ml(px(5.)).text_color(c(p.accent)).child("•")))
                    .when(selectable, |element| {
                        element
                            .cursor_pointer()
                            .hover(|button| button.bg(c(p.surface_hover)))
                            .on_click(cx.listener(move |page, event: &gpui::ClickEvent, window, cx| {
                                if !event.is_keyboard() {
                                    choose(page, window, cx);
                                }
                            }))
                            .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                                match event.keystroke.key.as_str() {
                                    "enter" | "space" => choose(page, window, cx),
                                    key @ ("left" | "right" | "home" | "end") => page.navigate_postgres_documents(identity, id, key, window, cx),
                                    _ => return,
                                }
                                cx.stop_propagation();
                            }))
                    }),
            )
            .when(closable, |tab| {
                tab.child(
                    div()
                        .id(("postgres-close-document", id))
                        .debug_selector(move || close_key.clone())
                        .relative()
                        .flex()
                        .flex_none()
                        .size(px(22.))
                        .items_center()
                        .justify_center()
                        .mr(px(3.))
                        .rounded(px(theme::radius::SM))
                        .text_color(c(p.text_muted))
                        .track_focus(&controls.close.clone().tab_stop(available))
                        .focus(|button| button.bg(c(p.surface_active)))
                        .child(control(close_semantic))
                        .child("×")
                        .when(available, |element| {
                            element
                                .cursor_pointer()
                                .hover(|button| button.bg(c(p.surface_hover)))
                                .on_click(cx.listener(move |page, event: &gpui::ClickEvent, window, cx| {
                                    if !event.is_keyboard() {
                                        close(page, window, cx);
                                    }
                                }))
                                .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                                        cx.stop_propagation();
                                        close(page, window, cx);
                                    }
                                }))
                        }),
                )
            })
    }

    pub(in crate::workbench::database_glue) fn document_switch_allowed(&self, cx: &App) -> bool {
        !self.postgres.running()
            && !self.postgres.session_activity_open()
            && self.export_parameters.is_none()
            && self.postgres.picker.is_none()
            && self.postgres.import.is_none()
            && !self.choosing_file
            && cx.global::<Settings>().database_enabled
    }

    fn can_select_cached_postgres_tab(&self, cx: &App) -> bool {
        self.postgres.running_sql() && self.postgres.picker.is_none() && !self.choosing_file && cx.global::<Settings>().database_enabled
    }

    pub(super) fn new_postgres_sql(&mut self, identity: EntityId, window: &mut Window, cx: &mut Context<Self>) {
        if !self.document_switch_allowed(cx) {
            return;
        }
        if let Some(session) = self.postgres.session.as_mut().filter(|session| session.connection_id() == identity)
            && session.open_sql(window, cx)
        {
            self.postgres.schema_report = None;
            self.postgres.data_report = None;
            session.reveal_document(session.sql.tab_id);
            window.focus(&session.sql.field.focus_handle(cx));
            cx.notify();
        }
    }

    fn select_postgres_document(&mut self, identity: EntityId, id: u64, kind: DocumentKind, window: &mut Window, cx: &mut Context<Self>) {
        let available = self.document_switch_allowed(cx);
        if !available && !self.can_select_cached_postgres_tab(cx) {
            return;
        }
        let Some(session) = self.postgres.session.as_mut().filter(|session| session.connection_id() == identity) else {
            return;
        };
        if (available || session.document_is_cached(id, kind)) && session.select_document(id, kind) {
            self.postgres.schema_report = None;
            self.postgres.data_report = None;
            session.reveal_document(id);
            let focus = match kind {
                DocumentKind::Data => session.data.controls.focus.clone(),
                DocumentKind::Sql => session.sql.tab.focus.clone(),
            };
            window.focus(&focus);
            if available {
                self.load_active_postgres_document(window, cx);
            }
            cx.notify();
        }
    }

    fn navigate_postgres_documents(&mut self, identity: EntityId, id: u64, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.postgres.session.as_ref().filter(|session| session.connection_id() == identity) else { return };
        let mut documents = session.documents();
        if self.can_select_cached_postgres_tab(cx) {
            documents.retain(|tab| session.document_is_cached(tab.id, tab.kind));
        }
        let Some(index) = documents.iter().position(|tab| tab.id == id) else { return };
        let next = match key {
            "left" => (index + documents.len() - 1) % documents.len(),
            "right" => (index + 1) % documents.len(),
            "home" => 0,
            "end" => documents.len() - 1,
            _ => return,
        };
        let tab = &documents[next];
        self.select_postgres_document(identity, tab.id, tab.kind, window, cx);
    }

    fn close_postgres_document(&mut self, identity: EntityId, id: u64, kind: DocumentKind, window: &mut Window, cx: &mut Context<Self>) {
        if !self.document_switch_allowed(cx) {
            return;
        }
        let Some(session) = self.postgres.session.as_mut().filter(|session| session.connection_id() == identity) else {
            return;
        };
        let was_active = match kind {
            DocumentKind::Data => !session.sql_active() && session.data.id == id,
            DocumentKind::Sql => session.sql_active() && session.sql.tab_id == id,
        };
        if session.close_document(id, kind, cx) {
            self.postgres.schema_report = None;
            self.postgres.data_report = None;
            window.focus(&session.focus_handle(cx));
            if was_active {
                self.load_active_postgres_document(window, cx);
            }
            cx.notify();
        }
    }

    fn postgres_view_button(&self, session: &Session, structure: bool, available: bool, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let (id, label, focus) = if structure {
            ("postgres-structure-view", t("Structure"), &session.structure_focus)
        } else {
            ("postgres-data-view", t("Data"), &session.data_focus)
        };
        let selected = session.data.show_structure == structure;
        let owner = session.data_identity();
        let activate = move |page: &mut Self, window: &mut Window, cx: &mut Context<Self>| page.switch_postgres_view(owner, structure, window, cx);
        let mut semantic = Control::new(t("Database Manager"), id, accesskit::Role::Tab, label).focus(focus.clone()).selected(selected);
        semantic.disabled = !available;
        if available {
            semantic = semantic.on_entity(cx.entity().downgrade(), activate);
        }
        div()
            .id(id)
            .debug_selector(move || id.into())
            .relative()
            .h(px(28.))
            .px(px(8.))
            .flex()
            .items_center()
            .border_b_2()
            .border_color(c(if selected { p.accent } else { p.bg }))
            .text_color(c(if selected { p.text } else { p.text_muted }))
            .focus(|tab| tab.bg(c(p.surface_active)))
            .when(selected, |tab| tab.font_weight(gpui::FontWeight::SEMIBOLD))
            .track_focus(&focus.clone().tab_stop(selected && available))
            .child(control(semantic))
            .child(label)
            .when(available, |element| {
                element
                    .cursor_pointer()
                    .hover(|tab| tab.bg(c(p.surface_hover)))
                    .on_click(cx.listener(move |page, event: &gpui::ClickEvent, window, cx| {
                        if !event.is_keyboard() {
                            activate(page, window, cx);
                        }
                    }))
                    .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                        let target = match event.keystroke.key.as_str() {
                            "enter" | "space" => structure,
                            "left" | "right" => !structure,
                            "home" => false,
                            "end" => true,
                            _ => return,
                        };
                        cx.stop_propagation();
                        page.switch_postgres_view(owner, target, window, cx);
                    }))
            })
    }

    fn switch_postgres_view(&mut self, owner: (EntityId, u64), structure: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.document_switch_allowed(cx) {
            return;
        }
        let Some(session) = self.postgres.session.as_mut().filter(|session| !session.sql_active() && session.data_identity() == owner) else { return };
        let focus = if structure {
            session.view = WorkspaceView::Structure;
            session.data.show_structure = true;
            &session.structure_focus
        } else {
            session.view = WorkspaceView::Data;
            session.data.show_structure = false;
            &session.data_focus
        };
        window.focus(focus);
        self.load_active_postgres_document(window, cx);
        cx.notify();
    }

    fn postgres_catalog(&self, session: &Session, available: bool, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let count = session.catalog_rows.len();
        let palette = *p;
        let identity = session.filter.entity_id();
        div()
            .id("postgres-catalog")
            .debug_selector(|| "postgres-catalog".into())
            .flex()
            .flex_none()
            .flex_col()
            .min_h_0()
            .border_color(c(p.border))
            .relative()
            .h_full()
            .w(self.catalog_width())
            .child(self.sidebar_size_probe(cx))
            .bg(c(p.surface))
            .child(self.database_connection_tree(p, cx))
            .child(self.sidebar_handle(sidebar::Axis::Height, p, cx))
            .child(chrome::catalog_heading("postgres-catalog-heading", t("Tables and views"), p))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .min_w_0()
                    .gap(px(6.))
                    .p(px(6.))
                    .flex_col()
                    .child(
                        div()
                            .debug_selector(|| "postgres-catalog-search".into())
                            .relative()
                            .min_w_0()
                            .child(control(
                                Control::new(t("Database Manager"), "postgres-filter", accesskit::Role::SearchInput, t("Find tables and views"))
                                    .focus(session.filter.focus_handle(cx))
                                    .value(session.filter.read(cx).text()),
                            ))
                            .child(session.filter.clone()),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(4.))
                            .child(self.button(ToolbarAction::SavedQueries, p, cx))
                            .when(session.endpoint.engine.supports_full_workspace(), |actions| {
                                actions.child(self.button(ToolbarAction::CompareSchemas, p, cx))
                            }),
                    ),
            )
            .when(session.catalog.more, |panel| {
                panel.child(
                    div().px(px(8.)).pb(px(4.)).text_size(px(text::XXS.0)).text_color(c(p.text_muted)).child(t("Showing the first 1,000 tables and views.")),
                )
            })
            .when_else(
                count > 0,
                |panel| {
                    panel.child(
                        chrome::catalog_rows()
                            .track_focus(&session.list_focus.clone().tab_stop(true))
                            .on_key_down(cx.listener(|page, event: &gpui::KeyDownEvent, window, cx| {
                                match event.keystroke.key.as_str() {
                                    "up" => page.move_postgres_cursor(-1, cx),
                                    "down" => page.move_postgres_cursor(1, cx),
                                    "enter" | "space" => page.open_current_postgres_relation(window, cx),
                                    "left" | "right" if page.navigate_postgres_schema(event.keystroke.key == "right", window, cx) => {}
                                    _ => return,
                                }
                                cx.stop_propagation();
                            }))
                            .child(
                                uniform_list(
                                    "postgres-catalog-rows",
                                    count,
                                    cx.processor(move |page, range: std::ops::Range<usize>, window, cx| {
                                        let Some(session) = page.postgres.session.as_ref().filter(|session| session.filter.entity_id() == identity) else {
                                            return Vec::new();
                                        };
                                        let focused = session.list_focus.is_focused(window);
                                        range
                                            .filter_map(|position| page.postgres_catalog_row(session, position, available, focused, &palette, cx))
                                            .collect::<Vec<_>>()
                                    }),
                                )
                                .track_scroll(session.list_scroll.clone())
                                .flex_1()
                                .min_h_0(),
                            ),
                    )
                },
                |panel| panel.child(chrome::catalog_empty("postgres-catalog-empty", session.filter.read(cx).text(), p)),
            )
    }

    fn postgres_catalog_row(
        &self,
        session: &Session,
        position: usize,
        available: bool,
        focused: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let index = match *session.catalog_rows.get(position)? {
            CatalogRow::Schema(group) => return self.postgres_schema_row(session, group, available, focused && session.cursor == position, p, cx),
            CatalogRow::Relation(index) => index,
        };
        let relation = session.catalog.relations.get(index)?;
        let owner = (session.connection_id(), session.schema_revision);
        let schema = display_text(&relation.schema);
        let name = display_text(&relation.name);
        let kind = session.catalog.kind_label(relation);
        let selected = session.data.selected.as_ref() == Some(relation);
        let tooltip = format!("{schema}.{name}");
        let key = format!("postgres-relation-{index}");
        let mut semantic = Control::new(t("Database Manager"), key, accesskit::Role::Button, format!("{schema}.{name}")).description(kind).selected(selected);
        semantic.disabled = !available;
        if available {
            semantic = semantic.on_entity(cx.entity().downgrade(), move |page, window, cx| {
                page.open_postgres_catalog_index(owner, index, window, cx);
            });
        }
        Some(
            div()
                .id(("postgres-relation", index))
                .debug_selector(move || format!("postgres-relation-{index}"))
                .relative()
                .h(px(RELATION_HEIGHT))
                .w_full()
                .flex()
                .items_center()
                .gap(px(5.))
                .pr(px(8.))
                .pl(px(if session.catalog_searching { 8. } else { 27. }))
                .border_l_2()
                .border_color(c(if focused && session.cursor == position { p.accent } else { p.bg }))
                .when(selected, |row| row.bg(c(p.surface_active)))
                .when(available, |row| {
                    row.cursor_pointer()
                        .hover(|row| row.bg(c(p.surface_hover)))
                        .on_click(cx.listener(move |page, _, window, cx| page.open_postgres_catalog_index(owner, index, window, cx)))
                })
                .child(control(semantic))
                .child(icon(if relation.kind == "table" { "table" } else { "list" }, 13., if selected { p.accent } else { p.text_muted }))
                .tooltip(move |_, cx| cx.new(|_| Tooltip(tooltip.clone().into())).into())
                .child(div().min_w_0().flex_1().truncate().child(name))
                .when(session.catalog_searching, |row| {
                    row.child(div().max_w(px(76.)).truncate().text_size(px(text::XXS.0)).text_color(c(p.text_muted)).child(schema))
                })
                .into_any_element(),
        )
    }

    fn postgres_schema_row(&self, session: &Session, group: usize, available: bool, focused: bool, p: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let schema = session.catalog_schemas.get(group)?;
        let owner = (session.connection_id(), session.schema_revision);
        let name = display_text(&schema.name);
        let key = format!("postgres-schema-{group}");
        let mut semantic = Control::new(t("Database Manager"), key, accesskit::Role::Button, name.clone()).expanded(schema.expanded);
        semantic.disabled = !available;
        if available {
            semantic = semantic.on_entity(cx.entity().downgrade(), move |page, window, cx| page.toggle_postgres_schema(owner, group, window, cx));
        }
        Some(
            div()
                .id(("postgres-schema", group))
                .debug_selector(move || format!("postgres-schema-{group}"))
                .relative()
                .h(px(RELATION_HEIGHT))
                .w_full()
                .flex()
                .items_center()
                .gap(px(4.))
                .px(px(8.))
                .border_l_2()
                .border_color(c(if focused { p.accent } else { p.bg }))
                .text_color(c(p.text))
                .when(available, |row| {
                    row.cursor_pointer()
                        .hover(|row| row.bg(c(p.surface_hover)))
                        .on_click(cx.listener(move |page, _, window, cx| page.toggle_postgres_schema(owner, group, window, cx)))
                })
                .child(control(semantic))
                .child(icon(if schema.expanded { "chevron-down" } else { "chevron-right" }, 13., p.text_muted))
                .child(icon("database", 13., p.text_muted))
                .child(div().min_w_0().flex_1().truncate().font_weight(gpui::FontWeight::SEMIBOLD).child(name))
                .child(div().text_color(c(p.text_muted)).text_size(px(text::XS.0)).child(schema.relations.len().to_string()))
                .into_any_element(),
        )
    }

    fn toggle_postgres_schema(&mut self, owner: (EntityId, u64), group: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.document_switch_allowed(cx) {
            return;
        }
        let Some(session) =
            self.postgres.session.as_mut().filter(|session| (session.connection_id(), session.schema_revision) == owner && !session.catalog_searching)
        else {
            return;
        };
        let Some(position) = session.catalog_rows.iter().position(|&row| row == CatalogRow::Schema(group)) else { return };
        let Some(schema) = session.catalog_schemas.get_mut(group) else { return };
        schema.expanded = !schema.expanded;
        session.catalog_rows = grouped_catalog_rows(&session.catalog_schemas);
        session.cursor = position;
        window.focus(&session.list_focus);
        cx.notify();
    }

    fn navigate_postgres_schema(&mut self, right: bool, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(session) = self.postgres.session.as_ref().filter(|session| !session.catalog_searching) else { return false };
        match session.catalog_rows.get(session.cursor).copied() {
            Some(CatalogRow::Schema(group)) if session.catalog_schemas[group].expanded != right => {
                self.toggle_postgres_schema((session.connection_id(), session.schema_revision), group, window, cx);
            }
            Some(CatalogRow::Schema(_)) if right => self.move_postgres_cursor(1, cx),
            Some(CatalogRow::Relation(_)) if !right => {
                let heading = session.catalog_rows[..session.cursor].iter().rposition(|row| matches!(row, CatalogRow::Schema(_)));
                if let Some(heading) = heading
                    && let Some(session) = self.postgres.session.as_mut()
                {
                    session.cursor = heading;
                    session.list_scroll.scroll_to_item(heading, ScrollStrategy::Top);
                    cx.notify();
                }
            }
            _ => return false,
        }
        true
    }

    fn move_postgres_cursor(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(session) = self.postgres.session.as_mut() else { return };
        session.cursor = session.cursor.saturating_add_signed(delta).min(session.catalog_rows.len().saturating_sub(1));
        session.list_scroll.scroll_to_item(session.cursor, if delta < 0 { ScrollStrategy::Top } else { ScrollStrategy::Bottom });
        cx.notify();
    }

    fn open_current_postgres_relation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.postgres.session.as_ref() else { return };
        let owner = (session.connection_id(), session.schema_revision);
        match session.catalog_rows.get(session.cursor).copied() {
            Some(CatalogRow::Schema(group)) => self.toggle_postgres_schema(owner, group, window, cx),
            Some(CatalogRow::Relation(index)) => self.open_postgres_catalog_index(owner, index, window, cx),
            None => {}
        }
    }

    fn open_postgres_catalog_index(&mut self, owner: (EntityId, u64), index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.document_switch_allowed(cx) {
            return;
        }
        let Some(session) = self.postgres.session.as_mut().filter(|session| (session.connection_id(), session.schema_revision) == owner) else {
            return;
        };
        let Some(position) = session.catalog_rows.iter().position(|&row| row == CatalogRow::Relation(index)) else { return };
        let Some(relation) = session.catalog.relations.get(index).cloned() else { return };
        self.postgres.schema_report = None;
        self.postgres.data_report = None;
        self.sidebar.drawer = false;
        session.cursor = position;
        session.list_scroll.scroll_to_item(position, ScrollStrategy::Top);
        window.focus(&session.list_focus);
        if session.structure_active() {
            if !session.open_data(relation, cx) {
                self.postgres.notice = Some(Notice::DataTabLimit);
            } else {
                session.data.show_structure = true;
                session.reveal_document(session.data.id);
                self.load_active_postgres_document(window, cx);
            }
        } else {
            session.view = WorkspaceView::Data;
            self.open_postgres_relation(relation, window, cx);
        }
        cx.notify();
    }

    fn postgres_data_actions(&self, session: &Session, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let id = "postgres-data-actions";
        let label = t("Data actions…");
        let focus = &self.toolbar_focus[ToolbarAction::ExportRemote as usize];
        let owner = session.data_identity();
        let enabled = self.can_export_postgres(cx);
        let activate = move |page: &mut Self, window: &mut Window, cx: &mut Context<Self>| page.pick_postgres_data_action(owner, None, window, cx);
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
            .flex()
            .flex_none()
            .items_center()
            .border_1()
            .border_color(c(p.border))
            .rounded(px(theme::radius::SM))
            .focus(|button| button.border_color(c(p.accent)))
            .child(control(semantic))
            .child(label)
            .when_else(
                enabled,
                |button| {
                    button
                        .cursor_pointer()
                        .hover(|button| button.bg(c(p.surface_hover)))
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

    fn pick_postgres_data_action(&mut self, owner: (EntityId, u64), at: Option<gpui::Point<Pixels>>, window: &mut Window, cx: &mut Context<Self>) {
        let is_current = move |page: &Self| page.postgres.session.as_ref().is_some_and(|session| session.data_active() && session.data_identity() == owner);
        if !is_current(self) || !self.can_export_postgres(cx) {
            return;
        }
        let mut actions = vec![(ToolbarAction::ExportRemote, t("Export…"))];
        if self.can_start_postgres_import(cx) {
            actions.push((ToolbarAction::ImportRemote, t("Import…")));
        }
        if self.can_start_sqlite_transfer(cx) {
            actions.push((ToolbarAction::TransferSqlite, t("Transfer from SQLite…")));
        }
        if self.can_compare_remote_data(cx) {
            actions.push((ToolbarAction::CompareData, t("Compare data…")));
        }
        if self.postgres.session.as_ref().is_some_and(|s| {
            s.endpoint.engine.supports_full_workspace() && s.can_open_sql() && s.data.preview.as_ref().is_some_and(|preview| !preview.columns.is_empty())
        }) {
            actions.push((ToolbarAction::BuildSelect, t("Open as SQL…")));
        }
        let items = actions.iter().map(|(_, label)| pick_item(label, None)).collect();
        let picker = cx.new(|cx| {
            let picker = Picker::new(vec![Source::List { prefix: "", items }], t("Data actions"), "", None, cx);
            if at.is_some() { picker.with_action_menu([actions.len(), 0, 0, 0]) } else { picker }
        });
        self.action_menu_position = at.map(|point| (picker.entity_id(), point));
        let focus = self.toolbar_focus[ToolbarAction::ExportRemote as usize].clone();
        self.set_postgres_picker_with_focus(
            picker,
            Some(focus.clone()),
            move |page, _, pick, window, cx| {
                let Pick::Item { source: 0, index } = pick else { return };
                let Some(&(action, _)) = actions.get(index) else { return };
                page.postgres.picker = None;
                window.focus(&focus);
                if is_current(page) {
                    if matches!(action, ToolbarAction::BuildSelect) {
                        page.open_server_select(owner, window, cx);
                    } else {
                        action.activate(page, window, cx);
                    }
                }
                cx.notify();
            },
            window,
            cx,
        );
    }
}

fn data_preview_status(message: &'static str, p: &Palette) -> impl IntoElement {
    div()
        .id("postgres-preview-status")
        .debug_selector(|| "postgres-preview-status".into())
        .relative()
        .px(px(10.))
        .py(px(6.))
        .text_color(c(p.text_muted))
        .child(control(Control::text(t("Database Manager"), "postgres-preview-status", accesskit::Role::Status, message)))
        .child(message)
}

pub(in crate::workbench::database_glue) fn display_text(value: &str) -> String {
    value.chars().map(|character| if ext_manifest::is_deceptive(character) || matches!(character, '\u{2028}' | '\u{2029}') { '�' } else { character }).collect()
}

#[cfg(test)]
mod catalog_tree_tests {
    use super::*;

    #[test]
    fn catalog_schemas_are_collapsed_and_group_exact_names() {
        let relation = |schema: &str, name: &str| RemoteRelation { schema: schema.into(), name: name.into(), kind: "table".into() };
        let mut schemas = catalog_schemas(&[relation("a", "first"), relation("A", "second"), relation("a", "third")]);
        assert_eq!(grouped_catalog_rows(&schemas), [CatalogRow::Schema(0), CatalogRow::Schema(1)]);
        assert_eq!(schemas[0].name, "a");
        assert_eq!(schemas[1].name, "A");
        schemas[0].expanded = true;
        assert_eq!(grouped_catalog_rows(&schemas), [CatalogRow::Schema(0), CatalogRow::Relation(0), CatalogRow::Relation(2), CatalogRow::Schema(1)]);
        schemas[0].expanded = false;
        schemas[1].expanded = true;
        assert_eq!(grouped_catalog_rows(&schemas), [CatalogRow::Schema(0), CatalogRow::Schema(1), CatalogRow::Relation(1)]);
    }
}
