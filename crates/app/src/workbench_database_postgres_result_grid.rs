//! Virtualized rendering and keyboard navigation for server-side SQL and data previews.

use database::Cell;

use super::*;
use crate::workbench::database_glue::{
    copy_rows,
    grid::{
        self, ColumnWindow, ResizeHeader, ResultCount, StagedCell, fitted_width, pin_first_column, pin_fits, resizable_header, step_column,
        step_unpinned_column, visible_columns,
    },
    grid_pin,
    inspector::{self, RowAction, RowMode, RowRecord},
    related_record,
    schema_view::relationships::Node,
};

#[derive(Clone, Copy, PartialEq, Eq)]
struct GridKey {
    identity: EntityId,
    document_id: u64,
    view: WorkspaceView,
    revision: u64,
}

impl GridKey {
    fn is_current(self, session: &Session) -> bool {
        session.grid_is_current(self.identity, self.document_id, self.view)
            && match self.view {
                WorkspaceView::Data => session.data.data_grid.revision == self.revision,
                WorkspaceView::Sql => session.sql.grid.revision == self.revision,
                WorkspaceView::Structure => false,
            }
    }
}

impl Session {
    fn inspectable_grid(&mut self) -> Option<(&Preview, &mut GridNavigation, &mut Option<RowMode>)> {
        match self.view {
            WorkspaceView::Data => Some((self.data.preview.as_ref()?, &mut self.data.data_grid, &mut self.data.row_inspector)),
            WorkspaceView::Sql if self.sql.has_query_result() => {
                let result = self.sql.result.as_mut()?.active_mut();
                Some((&result.preview, &mut self.sql.grid, &mut result.row_inspector))
            }
            _ => None,
        }
    }
}

impl DatabasePage {
    pub(super) fn postgres_grid(&self, session: &Session, title: &str, preview: &Preview, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let identity = session.filter.entity_id();
        let document_id = if session.sql_active() { session.sql.tab_id } else { session.data.id };
        let view = session.view;
        let query_result = view == WorkspaceView::Sql && session.sql.has_query_result();
        let query_plan = view == WorkspaceView::Sql && !query_result;
        let (pane_id, grid_id, rows_id, count_id, navigation) = match view {
            WorkspaceView::Data => ("postgres-preview", "postgres-grid", "postgres-grid-rows", "postgres-row-count", &session.data.data_grid),
            WorkspaceView::Sql if query_plan => {
                ("postgres-sql-result", "postgres-sql-grid", "postgres-sql-grid-rows", "postgres-plan-row-count", &session.sql.grid)
            }
            WorkspaceView::Sql => ("postgres-sql-result", "postgres-sql-grid", "postgres-sql-grid-rows", "postgres-sql-row-count", &session.sql.grid),
            WorkspaceView::Structure => return gpui::Empty.into_any_element(),
        };
        let palette = *p;
        let rows = preview.rows.len();
        let query_empty = query_result && rows == 0 && !preview.more_rows;
        let key = GridKey { identity, document_id, view, revision: navigation.revision };
        let column_widths = match view {
            WorkspaceView::Data => Some(&session.data.data_widths),
            WorkspaceView::Sql if query_result => session.sql.result.as_ref().map(|result| &result.active().widths),
            _ => None,
        };
        let indices = column_widths.map_or_else(|| (0..preview.columns.len()).collect(), |layout| layout.visible(&preview.columns));
        let all_widths = column_widths.map_or_else(|| vec![COLUMN_WIDTH; preview.columns.len()], |layout| layout.widths(&preview.columns, |_| COLUMN_WIDTH));
        let widths: Vec<_> = indices.iter().map(|&index| all_widths[index]).collect();
        let data = view == WorkspaceView::Data;
        let gutter = if query_plan { 0. } else { grid::ROW_SELECTOR_WIDTH };
        let width = px(widths.iter().sum::<f32>() + gutter);
        let scroll_x = navigation.x.clone();
        let pin_available = !query_plan && widths.len() >= 2;
        let pinned = pin_available && column_widths.is_some_and(|layout| layout.first_pinned(&preview.columns));
        let pinned_width = if pinned { widths[0] + gutter } else { 0. };
        let effective = pinned && pin_fits(&scroll_x, pinned_width);
        let pin_probe = pinned.then(|| grid_pin::viewport_probe(&scroll_x, pinned_width, effective, cx));
        let target = postgres_browse::Target { identity, tab_id: document_id };
        let can_browse = self.document_switch_allowed(cx) && !session.data.edit.has_pending();
        let mut left = gutter;
        let mut headers = indices.iter().zip(&widths).enumerate().map(|(position, (&column, &width))| {
            let name = &preview.columns[column];
            let column_start = left;
            left += width;
            // A Redis key's grid has no server-side sort or filter to offer in its headers.
            let (content, heading) = if view == WorkspaceView::Data && !session.endpoint.engine.is_key_value() {
                postgres_browse::header(target, session.endpoint.engine, &session.data.browse, (column, name, width), can_browse, p, cx)
            } else {
                let heading = display_text(name);
                (grid_cell_sized(heading.clone(), false, width, p).into_any_element(), heading)
            };
            if query_plan {
                content
            } else {
                let name = display_text(name);
                let header = ResizeHeader {
                    key,
                    column,
                    name: &name,
                    heading: &heading,
                    width,
                    default_width: COLUMN_WIDTH,
                    scroll: &scroll_x,
                    column_start,
                    pinned: pinned && position == 0,
                    pinned_width,
                };
                resizable_header(header, content, p, cx, Self::resize_postgres_column, Self::fit_postgres_column).into_any_element()
            }
        });
        let first = if pinned { headers.next() } else { None };
        let strip = div()
            .size_full()
            .flex()
            .bg(c(p.surface))
            .when(pinned, |strip| strip.child(div().w(px(pinned_width)).flex_none()))
            .when(!query_plan && !pinned, |strip| strip.child(grid::row_selector_header(p)))
            .children(headers);
        let headers = if let Some(first) = first {
            let pinned_header = div().size_full().flex().bg(c(p.surface)).when(!query_plan, |row| row.child(grid::row_selector_header(p))).child(first);
            pin_first_column(strip, pinned_header, &scroll_x, pinned_width).size_full().into_any_element()
        } else {
            strip.into_any_element()
        };
        let elapsed = if query_result { session.sql.result.as_ref().and_then(|results| results.active().elapsed) } else { None };
        let selector = if query_result { self.postgres_result_selector(session, p, cx) } else { None };
        let count = ResultCount::new(preview).timed_label(elapsed);
        let announced_count = if query_plan { format!("{title} · {count}") } else { count };
        let row_mode = if rows == 0 || query_plan {
            None
        } else if data {
            session.data.row_inspector
        } else {
            session.sql.result.as_ref().and_then(|group| group.active().row_inspector)
        };
        let inspected_row = row_mode.map(|_| navigation.cursor);
        let toolbar = grid::result_bar(count_id, announced_count, indices.len(), Some(title), p)
            .when(!data, |bar| {
                bar.relative().child(control(Control::text(t("Database Manager"), "postgres-sql-result-title", accesskit::Role::Heading, title)))
            })
            .children(navigation.row_selection.summary().map(|summary| div().min_w_0().truncate().text_color(c(p.text)).child(summary)))
            .when(
                view == WorkspaceView::Data
                    && (super::remote_export::exports_every_relation(session.endpoint.engine)
                        || session.data.selected.as_ref().is_some_and(|relation| relation.kind == "table")),
                |row| row.child(self.postgres_data_actions(session, p, cx)),
            )
            .when(query_result, |row| row.child(self.button(ToolbarAction::ExportRemote, p, cx)))
            .when(!query_plan && !preview.columns.is_empty(), |row| row.child(self.button(ToolbarAction::AnalyzeResult, p, cx)))
            .when(!query_plan && rows > 0, |row| {
                row.child(inspector::inspector_button(
                    "postgres-inspect-row",
                    t("Inspect row"),
                    &self.toolbar_focus[ToolbarAction::InspectRow as usize],
                    row_mode.is_some(),
                    p,
                    cx,
                    move |page, window, cx| {
                        let action = if row_mode.is_some() { RowAction::Close } else { RowAction::Show(RowMode::Form) };
                        page.apply_postgres_row_action(key, action, window, cx);
                    },
                ))
            })
            .when(pin_available, |row| row.child(grid_pin::toggle(key, pinned, effective, p, cx, Self::pin_postgres_first_column)));
        let grid = div()
            .id(pane_id)
            .debug_selector(move || pane_id.into())
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .children(selector.map(|tabs| grid::result_strip(tabs, p)))
            .when(view == WorkspaceView::Data && rows == 0, |pane| {
                let request = &session.data.browse.request;
                let message = if request.page > 0 {
                    t("No rows on this page.")
                } else if request.search.is_some() {
                    t("No rows match the current search and filters.")
                } else if !request.filters.is_empty() {
                    t("No rows match the current filters.")
                } else {
                    t("This relation has no rows.")
                };
                pane.child(data_preview_status(message, p))
            })
            .child(
                div()
                    .id(grid_id)
                    .debug_selector(move || grid_id.into())
                    .track_focus(&navigation.focus.clone().tab_stop(rows > 0))
                    .track_scroll(&navigation.x)
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .overflow_x_scroll()
                    .border_t_1()
                    .border_color(c(p.border))
                    .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                        let keys = &event.keystroke;
                        let command = if cfg!(target_os = "macos") { keys.modifiers.platform } else { keys.modifiers.control };
                        if command && !keys.modifiers.shift && !keys.modifiers.alt && keys.key == "c" {
                            if page.copy_grid_rows(copy_rows::Format::Tsv, cx) {
                                cx.stop_propagation();
                            }
                            return;
                        }
                        if data && event.keystroke.key == "space" && event.keystroke.modifiers.shift {
                            if let Some(row) =
                                page.postgres.session.as_ref().filter(|session| key.is_current(session)).map(|session| session.data.data_grid.cursor)
                            {
                                page.select_postgres_grid_row(key, row, grid::RowSelect::Replace, window, cx);
                            }
                            cx.stop_propagation();
                            return;
                        }
                        if data
                            && event.keystroke.key == "escape"
                            && let Some(session) = page.postgres.session.as_mut().filter(|session| key.is_current(session))
                            && session.data.data_grid.row_selection.clear()
                        {
                            cx.notify();
                            cx.stop_propagation();
                            return;
                        }
                        if event.keystroke.key == "escape" && row_mode.is_some() {
                            page.apply_postgres_row_action(key, RowAction::Close, window, cx);
                            cx.stop_propagation();
                            return;
                        }
                        let inspect = keys.key == "enter" || (query_result && keys.key == "space" && keys.modifiers.shift);
                        if !query_plan && rows > 0 && inspect && row_mode.is_none() {
                            page.apply_postgres_row_action(key, RowAction::Show(RowMode::Form), window, cx);
                            cx.stop_propagation();
                            return;
                        }
                        if page.scroll_postgres_grid(key, event.keystroke.key.as_str(), event.keystroke.modifiers.shift, cx) {
                            cx.stop_propagation();
                        }
                    }))
                    .child(
                        div()
                            .w(width)
                            .when(data || query_empty, |grid| grid.min_w_full())
                            .h_full()
                            .flex()
                            .flex_col()
                            .child(div().h(px(ROW_HEIGHT)).flex_none().child(headers))
                            .when(query_empty, |grid| grid.child(crate::workbench::database_glue::empty_sql_result(p)))
                            .child(
                                uniform_list(
                                    rows_id,
                                    rows,
                                    cx.processor(move |page, range: std::ops::Range<usize>, _, cx| {
                                        let Some(session) = page.postgres.session.as_ref().filter(|session| key.is_current(session)) else {
                                            return Vec::new();
                                        };
                                        let (preview, staged) = match view {
                                            WorkspaceView::Data => {
                                                let editor = &session.data.edit;
                                                let staged = if editor.outcome_unknown { &[][..] } else { editor.drafts.as_slice() };
                                                (session.data.preview.as_ref(), staged)
                                            }
                                            WorkspaceView::Sql => (session.sql.result.as_ref().map(|result| &result.active().preview), &[][..]),
                                            WorkspaceView::Structure => return Vec::new(),
                                        };
                                        let Some(preview) = preview else { return Vec::new() };
                                        if preview.columns.len() != all_widths.len() {
                                            return Vec::new();
                                        }
                                        let columns = visible_columns(&scroll_x, &widths, pinned, gutter);
                                        let names: Vec<_> = indices[columns.range.clone()].iter().map(|&index| display_text(&preview.columns[index])).collect();
                                        let first = pinned.then(|| display_text(&preview.columns[indices[0]]));
                                        let layout = RowLayout {
                                            width,
                                            widths: &widths,
                                            indices: &indices,
                                            columns: &columns,
                                            names: &names,
                                            pinned: first.as_deref().map(|first| (first, &scroll_x)),
                                            palette: &palette,
                                            staged,
                                            edit: (data && session.data.edit.armed).then_some((key, session.data.edit.revision)),
                                            inspected_row,
                                            row_selection: (!query_plan)
                                                .then_some((key, if data { &session.data.data_grid.row_selection } else { &session.sql.grid.row_selection })),
                                        };
                                        range
                                            .filter_map(|index| {
                                                let row = postgres_grid_row(preview, index, &layout, cx)?;
                                                Some(row.when(!query_plan, |row| {
                                                    row.on_click(cx.listener(move |page, event: &gpui::ClickEvent, window, cx| {
                                                        page.select_postgres_record(key, index, event.click_count() > 1, window, cx);
                                                    }))
                                                }))
                                            })
                                            .collect::<Vec<_>>()
                                    }),
                                )
                                .track_scroll(navigation.y.clone())
                                .flex_1()
                                .min_h_0(),
                            ),
                    ),
            )
            .child(toolbar)
            .children(pin_probe)
            .into_any_element();
        let Some(mode) = row_mode else { return grid };
        let compact = self.workspace_width.get().is_some_and(|width| width < px(900.));
        let record = RowRecord { row: navigation.cursor, preview, snapshot: None };
        let can_follow = self.postgres_foreign_key_source(key, cx).is_some();
        let panel = inspector::row_panel(self, record, mode, compact, can_follow, p, cx, move |page, action, window, cx| {
            page.apply_postgres_row_action(key, action, window, cx);
        });
        inspector::row_workspace(grid, panel, compact)
    }

    fn select_postgres_record(&mut self, key: GridKey, row: usize, inspect: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.postgres.session.as_mut().filter(|session| key.is_current(session)) else { return };
        let Some((preview, grid, mode)) = session.inspectable_grid() else { return };
        if row >= preview.rows.len() {
            return;
        }
        grid.cursor = row;
        grid.row_selection.clear();
        window.focus(&grid.focus);
        if inspect {
            mode.get_or_insert(RowMode::Form);
        }
        cx.notify();
    }

    fn select_postgres_grid_row(&mut self, key: GridKey, row: usize, mode: grid::RowSelect, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.postgres.session.as_mut().filter(|session| key.view == WorkspaceView::Data && key.is_current(session)) else { return };
        if session.data.preview.as_ref().is_none_or(|preview| row >= preview.rows.len()) {
            return;
        }
        let navigation = &mut session.data.data_grid;
        navigation.cursor = row;
        navigation.row_selection.apply(row, mode);
        window.focus(&navigation.focus);
        cx.notify();
    }

    fn apply_postgres_row_action(&mut self, key: GridKey, action: RowAction, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(action, RowAction::Follow) {
            self.follow_postgres_foreign_key(key, window, cx);
            return;
        }
        let Some(session) = self.postgres.session.as_mut().filter(|session| key.is_current(session)) else { return };
        let Some((preview, grid, mode)) = session.inspectable_grid() else { return };
        if grid.cursor >= preview.rows.len() {
            return;
        }
        match action {
            RowAction::Show(next) => *mode = Some(next),
            RowAction::Copy if *mode == Some(RowMode::Json) => {
                let record = RowRecord { row: grid.cursor, preview, snapshot: None };
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(record.json(true)));
            }
            RowAction::Close => {
                *mode = None;
                window.focus(&grid.focus);
            }
            _ => return,
        }
        cx.notify();
    }

    fn postgres_foreign_key_source(&self, key: GridKey, cx: &App) -> Option<&Session> {
        if key.view != WorkspaceView::Data || !self.document_switch_allowed(cx) {
            return None;
        }
        self.postgres.session.as_ref().filter(|session| {
            key.is_current(session)
                && session.endpoint.engine.has_relationships()
                && session.can_open_sql()
                && !session.data.edit.has_pending()
                && session.data.selected.as_ref().is_some_and(|relation| relation.kind == "table")
                && session.data.row_inspector.is_some()
        })
    }

    fn follow_postgres_foreign_key(&mut self, key: GridKey, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.postgres_foreign_key_source(key, cx) else { return };
        let Some((relation, preview)) = session.data.selected.clone().zip(session.data.preview.as_ref()) else { return };
        let row = session.data.data_grid.cursor;
        let values = RowRecord { row, preview, snapshot: None }.lookup_values();
        let endpoint = session.endpoint.clone();
        let password = session.password.clone();
        let ca = session.ca.clone();
        let dialect = match endpoint.engine {
            Engine::Postgres | Engine::Cockroach => database::SqlDialect::Postgres,
            Engine::Mysql => database::SqlDialect::Mysql,
            Engine::SqlServer => database::SqlDialect::SqlServer,
            // Unreachable: `postgres_foreign_key_source` refuses ClickHouse, DuckDB and Redis, which have no relationships here.
            Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => return,
        };
        let (id, token) = self.postgres.start_work(WorkKind::ReadingStructure);
        let task = cx.background_spawn(async move {
            let graph = driver::relationships(endpoint, password, ca.as_deref(), &relation, &token)?;
            let source = Node { schema: relation.schema, name: relation.name };
            Ok(related_record::targets(&graph, &source, &values, dialect))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(id) || page.postgres_foreign_key_source(key, cx).is_none_or(|session| session.data.data_grid.cursor != row) {
                    return;
                }
                match result {
                    Ok(targets) if !targets.is_empty() => page.pick_postgres_related_record(key, row, targets, window, cx),
                    Ok(_) => page.postgres.notice = Some(Notice::NoRelatedRecord),
                    Err(error) => page.postgres.notice = Some(Notice::Failed(error)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn pick_postgres_related_record(&mut self, key: GridKey, row: usize, targets: Vec<related_record::Target>, window: &mut Window, cx: &mut Context<Self>) {
        let items = targets.iter().map(|target| pick_item(&target.label, None)).collect();
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Choose a related record"), "", None, cx));
        let mut targets = Some(targets);
        self.set_postgres_picker_with_focus(
            picker,
            Some(self.record_follow_focus.clone()),
            move |page, _, pick, window, cx| {
                let Pick::Item { source: 0, index } = pick else { return };
                let Some(target) = targets.take().and_then(|targets| targets.into_iter().nth(index)) else { return };
                page.dismiss_postgres_picker(window, cx);
                if page.postgres_foreign_key_source(key, cx).is_none_or(|session| session.data.data_grid.cursor != row) {
                    return;
                }
                page.new_postgres_sql(key.identity, window, cx);
                let Some(session) = page.postgres.session.as_ref().filter(|session| session.sql_active()) else { return };
                session.sql.field.update(cx, |field, cx| field.set_text_at_end(&target.sql, cx));
                page.execute_postgres_sql_with_bindings(sql::SqlMode::Run, Some(target.bindings), window, cx);
            },
            window,
            cx,
        );
    }

    fn pin_postgres_first_column(&mut self, key: GridKey, pinned: bool, cx: &mut Context<Self>) {
        let Some(session) = self.postgres.session.as_mut().filter(|session| key.is_current(session)) else { return };
        let (preview, widths) = match key.view {
            WorkspaceView::Data => {
                let Some(preview) = session.data.preview.as_ref() else { return };
                (preview, &mut session.data.data_widths)
            }
            WorkspaceView::Sql if session.sql.has_query_result() => {
                let Some(result) = session.sql.result.as_mut().map(sql::Results::active_mut) else { return };
                (&result.preview, &mut result.widths)
            }
            _ => return,
        };
        if widths.set_first_pinned(&preview.columns, pinned) {
            cx.notify();
        }
    }

    fn resize_postgres_column(&mut self, key: GridKey, column: usize, width: f32, cx: &mut Context<Self>) {
        let Some(session) = self.postgres.session.as_mut().filter(|session| key.is_current(session)) else { return };
        let (preview, widths) = match key.view {
            WorkspaceView::Data => {
                let Some(preview) = session.data.preview.as_ref() else { return };
                (preview, &mut session.data.data_widths)
            }
            WorkspaceView::Sql if session.sql.has_query_result() => {
                let Some(result) = session.sql.result.as_mut().map(sql::Results::active_mut) else { return };
                (&result.preview, &mut result.widths)
            }
            _ => return,
        };
        if widths.set(&preview.columns, column, width, COLUMN_WIDTH) {
            cx.notify();
        }
    }

    fn fit_postgres_column(&self, key: GridKey, column: usize, heading: &str, window: &Window) -> Option<f32> {
        let session = self.postgres.session.as_ref().filter(|session| key.is_current(session))?;
        let preview = match key.view {
            WorkspaceView::Data => session.data.preview.as_ref()?,
            WorkspaceView::Sql if session.sql.has_query_result() => &session.sql.result.as_ref()?.active().preview,
            _ => return None,
        };
        let padding = if key.view == WorkspaceView::Data { grid::FILTER_HEADER_PADDING } else { grid::CELL_PADDING };
        Some(fitted_width(preview, column, heading, padding, window, postgres_cell_text))
    }

    /// The rows a copy command takes from the active server grid: the selected rows, or the row at the cursor.
    pub(in crate::workbench::database_glue) fn postgres_copy_scope(&self) -> Option<copy_rows::Scope<'_>> {
        let session = self.postgres.session.as_ref()?;
        let dialect = match session.endpoint.engine {
            // Copied rows become PostgreSQL text, which CockroachDB reads.
            Engine::Postgres | Engine::Cockroach => database::SqlDialect::Postgres,
            // ClickHouse reads MySQL's literals: doubled or backslash-escaped quotes, X'..' bytes, backtick names.
            Engine::Mysql | Engine::ClickHouse => database::SqlDialect::Mysql,
            Engine::SqlServer => database::SqlDialect::SqlServer,
            // DuckDB reads PostgreSQL's names and text; SQL INSERT statements are not offered for it (`sql_insert`).
            // Redis has no SQL at all: rows copy as text, CSV or JSON only.
            Engine::DuckDb | Engine::Redis | Engine::MongoDb => database::SqlDialect::Postgres,
        };
        let sql_insert = !matches!(session.endpoint.engine, Engine::DuckDb | Engine::Redis | Engine::MongoDb);
        let (preview, widths, navigation, relation) = if session.sql_active() {
            let result = session.sql.result.as_ref().filter(|_| session.sql.has_query_result())?.active();
            (&result.preview, &result.widths, &session.sql.grid, None)
        } else if session.data_active() {
            let relation = session.data.selected.as_ref().map(|relation| (Some(relation.schema.clone()), relation.name.clone()));
            (session.data.preview.as_ref()?, &session.data.data_widths, &session.data.data_grid, relation)
        } else {
            return None;
        };
        let rows = copy_rows::chosen_rows(navigation.row_selection.rows(), navigation.cursor, preview.rows.len());
        Some(copy_rows::Scope { preview, exact: None, columns: widths.visible(&preview.columns), rows, dialect, relation, sql_insert })
    }

    fn scroll_postgres_grid(&mut self, grid_key: GridKey, key: &str, extend: bool, cx: &mut Context<Self>) -> bool {
        let Some(session) = self.postgres.session.as_mut().filter(|session| grid_key.is_current(session)) else {
            return false;
        };
        let query_result = session.sql.has_query_result();
        let (preview, widths, navigation) = match grid_key.view {
            WorkspaceView::Data => (session.data.preview.as_ref(), Some(&session.data.data_widths), &mut session.data.data_grid),
            WorkspaceView::Sql => {
                let result = session.sql.result.as_ref().map(sql::Results::active);
                (result.map(|result| &result.preview), result.filter(|_| query_result).map(|result| &result.widths), &mut session.sql.grid)
            }
            WorkspaceView::Structure => return false,
        };
        let Some(preview) = preview else { return false };
        match key {
            "left" | "right" => {
                let indices = widths.map_or_else(|| (0..preview.columns.len()).collect(), |layout| layout.visible(&preview.columns));
                let pinned = indices.len() > 1 && widths.is_some_and(|layout| layout.first_pinned(&preview.columns));
                let all_widths = widths.map_or_else(|| vec![COLUMN_WIDTH; preview.columns.len()], |widths| widths.widths(&preview.columns, |_| COLUMN_WIDTH));
                let mut widths: Vec<_> = indices.iter().map(|&index| all_widths[index]).collect();
                // The row selector scrolls and pins with the first data column.
                if (grid_key.view == WorkspaceView::Data || query_result)
                    && let Some(first) = widths.first_mut()
                {
                    *first += grid::ROW_SELECTOR_WIDTH;
                }
                let direction = if key == "left" { -1 } else { 1 };
                if pinned {
                    step_unpinned_column(&navigation.x, &widths, direction);
                } else {
                    step_column(&navigation.x, &widths, direction);
                }
            }
            "up" | "down" => {
                let last = preview.rows.len().saturating_sub(1);
                let previous = navigation.cursor;
                let strategy = if key == "up" {
                    navigation.cursor = navigation.cursor.saturating_sub(1);
                    ScrollStrategy::Top
                } else {
                    navigation.cursor = (navigation.cursor + 1).min(last);
                    ScrollStrategy::Bottom
                };
                if grid_key.view == WorkspaceView::Data && extend && !preview.rows.is_empty() {
                    if navigation.row_selection.rows().is_empty() {
                        navigation.row_selection.apply(previous, grid::RowSelect::Replace);
                    }
                    navigation.row_selection.apply(navigation.cursor, grid::RowSelect::Extend);
                } else if !navigation.row_selection.rows().is_empty() {
                    navigation.row_selection.apply(navigation.cursor, grid::RowSelect::Replace);
                }
                navigation.y.scroll_to_item(navigation.cursor, strategy);
            }
            _ => return false,
        }
        cx.notify();
        true
    }
}

struct RowLayout<'a> {
    width: Pixels,
    widths: &'a [f32],
    indices: &'a [usize],
    columns: &'a ColumnWindow,
    names: &'a [String],
    pinned: Option<(&'a str, &'a ScrollHandle)>,
    palette: &'a Palette,
    staged: &'a [edit_ui::Draft],
    edit: Option<(GridKey, u64)>,
    inspected_row: Option<usize>,
    row_selection: Option<(GridKey, &'a grid::RowSelection)>,
}

fn postgres_grid_row(preview: &Preview, index: usize, layout: &RowLayout<'_>, cx: &mut Context<DatabasePage>) -> Option<gpui::Stateful<gpui::Div>> {
    let RowLayout { width, widths, indices, columns, names, pinned, palette: p, staged, edit, row_selection, inspected_row } = *layout;
    let inspected = inspected_row == Some(index);
    let selected = row_selection.is_some_and(|(_, selection)| selection.rows().contains(&index));
    let selector = row_selection.map(|(key, _)| {
        if key.view == WorkspaceView::Sql {
            grid::row_selector("postgres-result-row", index, grid::RowNumber::Inspect, inspected, p, cx, move |page, _, window, cx| {
                page.select_postgres_record(key, index, true, window, cx)
            })
        } else {
            grid::row_selector("postgres-row-selector", index, grid::RowNumber::Select(selected), inspected, p, cx, move |page, mode, window, cx| {
                page.select_postgres_grid_row(key, index, mode, window, cx)
            })
        }
    });
    let row = preview.rows.get(index)?;
    let render_cell = |position: usize, column: usize, cell: &Cell, name: &str| {
        let change = staged.iter().find_map(|draft| match draft {
            edit_ui::Draft::Update { row, column: changed, .. } | edit_ui::Draft::SqlServerUpdate { row, column: changed, .. }
                if *row == index && *changed == column =>
            {
                Some(StagedCell::Update)
            }
            edit_ui::Draft::Delete { row } if *row == index => Some(StagedCell::Delete),
            _ => None,
        });
        let cell = postgres_grid_cell(index, column, cell, name, widths[position], change, p);
        if let Some((key, revision)) = edit {
            cell.id(("postgres-editable-grid-cell", index * preview.columns.len() + column))
                .on_click(cx.listener(move |page, event: &gpui::ClickEvent, window, cx| {
                    if event.click_count() > 1
                        && page.postgres.session.as_ref().is_some_and(|session| key.is_current(session))
                        && page.edit_postgres_grid_cell((key.identity, key.document_id), revision, index, column, window, cx)
                    {
                        cx.stop_propagation();
                    }
                }))
                .into_any_element()
        } else {
            cell.into_any_element()
        }
    };
    let cells = indices.iter().enumerate().skip(columns.range.start).take(columns.range.len()).zip(names);
    let (pinned_selector, scrolling_selector) = if pinned.is_some() { (selector, None) } else { (None, selector) };
    let gutter = if row_selection.is_some() { grid::ROW_SELECTOR_WIDTH } else { 0. };
    let strip = div()
        .size_full()
        .flex()
        .when(pinned.is_some() && gutter > 0., |row| row.child(div().flex_none().w(px(gutter))))
        .children(scrolling_selector)
        .when(columns.before > 0., |row| row.child(div().w(px(columns.before)).flex_none()))
        .children(cells.filter_map(|((position, &column), name)| row.get(column).map(|cell| render_cell(position, column, cell, name))))
        .when(columns.after > 0., |row| row.child(div().w(px(columns.after)).flex_none()));
    let result = div()
        .id(("postgres-grid-row", index))
        .w(width)
        .min_w_full()
        .h(px(ROW_HEIGHT))
        .when(index % 2 == 1, |row| row.bg(c(p.surface)))
        .when(selected || inspected, |row| row.bg(c(p.surface_active)));
    if let Some((name, scroll)) = pinned {
        let first_column = indices[0];
        let first = div()
            .flex()
            .bg(c(if selected || inspected {
                p.surface_active
            } else if index % 2 == 1 {
                p.surface
            } else {
                p.bg
            }))
            .children(pinned_selector)
            .child(render_cell(0, first_column, row.get(first_column)?, name));
        Some(result.child(pin_first_column(strip, first, scroll, widths[0] + gutter).size_full()))
    } else {
        Some(result.child(strip))
    }
}

fn postgres_grid_cell(index: usize, column: usize, cell: &Cell, name: &str, width: f32, change: Option<StagedCell>, p: &Palette) -> gpui::Div {
    let text = postgres_cell_text(cell);
    let key = format!("postgres-cell-{index}-{column}");
    let mut semantic = Control::text(t("Database Manager"), key.clone(), accesskit::Role::Cell, format!("{name}: {text}"));
    let text = if let Some(change) = change {
        semantic = semantic.description(change.label());
        change.mark(&text)
    } else {
        text
    };
    div().debug_selector(|| key.clone()).relative().child(control(semantic)).child(grid::value_cell(text, cell, matches!(cell, Cell::Null), width, p))
}

fn postgres_cell_text(cell: &Cell) -> String {
    display_text(&cell_text(cell))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preview(columns: [&str; 2]) -> Preview {
        Preview { columns: columns.map(str::to_owned).into(), rows: vec![vec![Cell::Integer(1), Cell::Integer(2)]], more_rows: true, hidden_columns: 0 }
    }

    #[gpui::test]
    fn server_grid_copies_selected_rows_and_shows_removable_filter_chips(cx: &mut gpui::TestAppContext) {
        let _english = crate::i18n::LangGuard::set("en");
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(1280.), px(800.)));
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.chrome.panel = None;
            window.dispatch_action(Box::new(OpenDatabaseManager), cx);
        });
        let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
            Some(Page::Database(page)) => page.clone(),
            _ => panic!("Database Manager did not open"),
        });
        page.update_in(cx, |page, window, cx| {
            let endpoint = Endpoint::parse("reader@127.0.0.1 copy_fixture").unwrap();
            let relation = RemoteRelation { schema: "public".into(), name: "items".into(), kind: "table".into() };
            let catalog = RemoteCatalog { relations: vec![relation.clone()], more: false, timescale: Vec::new() };
            let mut session = Session::new(endpoint, None, String::new(), catalog, None, window, cx);
            assert!(session.open_data(relation, cx));
            session.show_data();
            let text = |value: &str| Cell::Text { value: value.into(), complete: true };
            let rows = vec![vec![Cell::Integer(1), text("it's")], vec![Cell::Integer(2), Cell::Null], vec![Cell::Integer(3), text("c")]];
            session.set_preview(Preview { columns: vec!["id".into(), "label".into()], rows, more_rows: false, hidden_columns: 0 });
            let request = &mut session.data.browse.request;
            request.search = Some("x".into());
            request.filters =
                vec![driver::BrowseFilter { column: "label".into(), value: "a".into() }, driver::BrowseFilter { column: "id".into(), value: "1".into() }];
            page.postgres.session = Some(session);
            cx.notify();
        });
        cx.run_until_parked();
        for selector in
            ["postgres-browse-search-remove-0", "postgres-browse-filter-remove-0", "postgres-browse-filter-remove-1", "postgres-browse-clear-filters"]
        {
            assert!(cx.debug_bounds(selector).is_some(), "{selector} is painted");
        }
        let key = page.read_with(cx, |page, _| {
            let session = page.postgres.session.as_ref().unwrap();
            GridKey { identity: session.filter.entity_id(), document_id: session.data.id, view: WorkspaceView::Data, revision: session.data.data_grid.revision }
        });
        page.update_in(cx, |page, window, cx| {
            page.select_postgres_grid_row(key, 0, grid::RowSelect::Replace, window, cx);
            page.select_postgres_grid_row(key, 1, grid::RowSelect::Extend, window, cx);
            window.focus(&page.postgres.session.as_ref().unwrap().data.data_grid.focus);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-c" } else { "ctrl-c" });
        cx.run_until_parked();
        let clipboard = |cx: &mut gpui::VisualTestContext| cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default());
        assert_eq!(clipboard(cx), "1\tit's\n2\t");
        assert!(page.read_with(cx, |page, _| page.postgres.notice.as_ref().is_some_and(|notice| notice.label() == "Copied 2 rows as TSV.")));
        page.update_in(cx, |page, _, cx| {
            assert!(page.copy_grid_rows(copy_rows::Format::SqlInsert, cx));
        });
        assert_eq!(
            clipboard(cx),
            "INSERT INTO \"public\".\"items\" (\"id\", \"label\") VALUES (1, 'it''s');\nINSERT INTO \"public\".\"items\" (\"id\", \"label\") VALUES (2, NULL);"
        );
        // Escape from the grid cancels a running server query; with nothing running it would clear the selection.
        let (_, token) = page.update(cx, |page, _| page.postgres.start_work(WorkKind::Sql(SqlMode::Run)));
        page.update_in(cx, |page, window, _| window.focus(&page.postgres.session.as_ref().unwrap().data.data_grid.focus));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(token.is_cancelled(), "Escape cancels the running server query");
        let id = page.update(cx, |page, _| page.postgres.work.as_ref().map(|work| work.id)).unwrap();
        page.update(cx, |page, _| assert!(page.postgres.finish_work(id)));
        // Refreshing would discard staged edits, so Cmd+R does nothing while any are pending.
        page.update(cx, |page, _| {
            let edit = &mut page.postgres.session.as_mut().unwrap().data.edit;
            edit.drafts.push(edit_ui::Draft::Update { row: 0, column: 1, replacement: Some("x".into()) });
        });
        cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-r" } else { "ctrl-r" });
        cx.run_until_parked();
        assert!(!page.read_with(cx, |page, _| page.postgres.running()), "no reload starts over staged edits");
        page.update(cx, |page, _| page.postgres.session.as_mut().unwrap().data.edit.clear());
        cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-f" } else { "ctrl-f" });
        cx.run_until_parked();
        assert!(page.read_with(cx, |page, _| page.postgres.picker.is_some()), "Cmd+F opens the server row search");
    }

    #[gpui::test]
    fn staged_server_change_marks_only_its_cell_and_stays_on_the_data_tab(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(660.), px(780.)));
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.chrome.panel = None;
            window.dispatch_action(Box::new(OpenDatabaseManager), cx);
        });
        let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
            Some(Page::Database(page)) => page.clone(),
            _ => panic!("Database Manager did not open"),
        });
        page.update_in(cx, |page, window, cx| {
            let endpoint = Endpoint::parse("reader@127.0.0.1 stage_fixture").unwrap();
            let relation = RemoteRelation { schema: "public".into(), name: "items".into(), kind: "table".into() };
            let catalog = RemoteCatalog { relations: vec![relation.clone()], more: false, timescale: Vec::new() };
            let mut session = Session::new(endpoint, None, String::new(), catalog, None, window, cx);
            assert!(session.open_data(relation, cx));
            session.show_data();
            session.set_preview(preview(["id", "quantity"]));
            session.data.edit.drafts.push(edit_ui::Draft::Update { row: 0, column: 1, replacement: Some("3".into()) });
            page.postgres.session = Some(session);
            cx.notify();
        });
        cx.run_until_parked();
        let description = |cx: &mut gpui::VisualTestContext, label| {
            let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
            snapshot.to_tree().nodes.into_iter().find(|(_, node)| node.label() == Some(label)).map(|(_, node)| node.description().map(str::to_owned))
        };
        let environment = cx.debug_bounds("database-connection-environment").expect("active server environment should be visible in the compact layout");
        assert!(environment.right() <= px(660.));
        assert_eq!(description(cx, "quantity: 2"), Some(Some(t("Staged update").to_owned())));
        assert_eq!(description(cx, "id: 1"), Some(None));
        page.update_in(cx, |page, window, cx| {
            assert!(page.postgres.session.as_mut().unwrap().open_sql(window, cx));
            cx.notify();
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("database-connection-environment").is_some());
        assert_eq!(description(cx, "quantity: 2"), None);
        page.update_in(cx, |page, _, cx| {
            page.postgres.session.as_mut().unwrap().show_data();
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(description(cx, "quantity: 2"), Some(Some(t("Staged update").to_owned())));
        page.update_in(cx, |page, _, cx| {
            page.postgres.session.as_mut().unwrap().data.edit.clear();
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(description(cx, "quantity: 2"), Some(None));
    }

    #[gpui::test]
    fn native_server_column_resize_keeps_table_widths_and_guards_replaced_sql_results(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(900.), px(780.)));
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.chrome.panel = None;
            window.dispatch_action(Box::new(OpenDatabaseManager), cx);
        });
        cx.run_until_parked();
        let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
            Some(Page::Database(page)) => page.clone(),
            _ => panic!("Database Manager did not open"),
        });
        page.update_in(cx, |page, window, cx| {
            let endpoint = Endpoint::parse("reader@127.0.0.1 resize_fixture").unwrap();
            let relation = RemoteRelation { schema: "public".into(), name: "items".into(), kind: "table".into() };
            let catalog = RemoteCatalog { relations: vec![relation.clone()], more: false, timescale: Vec::new() };
            let mut session = Session::new(endpoint, None, String::new(), catalog, None, window, cx);
            assert!(session.open_data(relation, cx));
            session.show_data();
            session.set_preview(preview(["id", "quantity"]));
            page.postgres.session = Some(session);
            cx.notify();
        });
        cx.run_until_parked();
        let width = |cx: &mut gpui::VisualTestContext| cx.debug_bounds("postgres-cell-0-0").expect("first server result cell").size.width;
        let resize_with_keyboard = |cx: &mut gpui::VisualTestContext| {
            let handle = cx.debug_bounds("database-column-width-0").expect("visible resize handle");
            cx.simulate_click(handle.center(), gpui::Modifiers::none());
            cx.simulate_keystrokes("right");
            cx.run_until_parked();
        };
        assert_eq!(width(cx), px(COLUMN_WIDTH));
        resize_with_keyboard(cx);
        let resized = width(cx);
        assert!(resized > px(COLUMN_WIDTH), "keyboard resizing must reflow the rendered table cell");
        assert_eq!(cx.debug_bounds("postgres-browse-column-0").unwrap().size.width, resized);
        let key = |session: &Session| GridKey {
            identity: session.connection_id(),
            document_id: if session.sql_active() { session.sql.tab_id } else { session.data.id },
            view: session.view,
            revision: if session.sql_active() { session.sql.grid.revision } else { session.data.data_grid.revision },
        };
        let stale_data = page.read_with(cx, |page, _| key(page.postgres.session.as_ref().unwrap()));
        page.update_in(cx, |page, window, cx| {
            let session = page.postgres.session.as_mut().unwrap();
            session.data.browse.request.page = 1;
            session.data.browse.request.filters.push(driver::BrowseFilter { column: "quantity".into(), value: "2".into() });
            session.set_preview(preview(["id", "quantity"]));
            assert!(page.fit_postgres_column(stale_data, 0, "id", window).is_none());
            page.resize_postgres_column(stale_data, 0, 300., cx);
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(width(cx), resized, "refreshing the page keeps width and invalidates old resize events");
        page.update(cx, |page, cx| {
            page.postgres.session.as_mut().unwrap().set_preview(preview(["changed", "quantity"]));
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(width(cx), px(COLUMN_WIDTH));

        let stale_query = page.update_in(cx, |page, window, cx| {
            let session = page.postgres.session.as_mut().unwrap();
            assert!(session.open_sql(window, cx));
            session.sql.set_result(sql::SqlMode::Run, preview(["id", "quantity"]), "SELECT 1".into(), Vec::new());
            cx.notify();
            key(session)
        });
        cx.run_until_parked();
        assert_eq!(width(cx), px(COLUMN_WIDTH));
        resize_with_keyboard(cx);
        assert_eq!(width(cx), resized);
        page.update(cx, |page, cx| {
            page.postgres.session.as_mut().unwrap().sql.set_result(sql::SqlMode::Run, preview(["id", "quantity"]), "SELECT 2".into(), Vec::new());
            page.resize_postgres_column(stale_query, 0, 300., cx);
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(width(cx), resized, "same-layout reruns keep width and invalidate old resize events");
        page.update(cx, |page, cx| {
            page.postgres.session.as_mut().unwrap().sql.set_result(sql::SqlMode::Run, preview(["renamed", "quantity"]), "SELECT 3".into(), Vec::new());
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(width(cx), px(COLUMN_WIDTH), "different SQL result columns start at their default widths");
        let last = cx.debug_bounds("sql-result-tab-2").unwrap();
        let strip = cx.debug_bounds("sql-results-selector").unwrap();
        assert!(strip.contains(&last.center()), "last result {last:?} in {strip:?}");
        cx.simulate_click(last.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        cx.simulate_keystrokes("home");
        cx.run_until_parked();
        assert_eq!(width(cx), resized);
        let statement =
            |cx: &gpui::VisualTestContext| page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().sql.export_statement().unwrap().to_owned());
        assert_eq!(statement(cx), "SELECT 1");
        cx.simulate_keystrokes("end");
        cx.run_until_parked();
        assert_eq!(statement(cx), "SELECT 3");
        assert_eq!(width(cx), px(COLUMN_WIDTH));
        let click = |cx: &mut gpui::VisualTestContext, id| {
            let center = cx.debug_bounds(id).unwrap().center();
            cx.simulate_click(center, gpui::Modifiers::none());
            cx.run_until_parked();
        };
        click(cx, "postgres-result-row-0");
        click(cx, "database-row-json");
        click(cx, "database-row-copy");
        let copied = cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()).unwrap());
        assert_eq!(serde_json::from_str::<serde_json::Value>(&copied).unwrap()["renamed"], 1);
        click(cx, "database-row-close");
        cx.simulate_keystrokes("shift-space");
        cx.run_until_parked();
        click(cx, "database-row-close");
        page.read_with(cx, |page, _| {
            let (source, targets) = page.postgres.analysis_sources().unwrap();
            assert!(source.title.ends_with(" · Result 3"));
            assert!(targets[0].title.ends_with(" · Result 1"));
            assert!(targets[1].title.ends_with(" · Result 2"));
            assert_eq!(targets[0].preview.columns, ["id", "quantity"]);
        });
        let divider = cx.debug_bounds("database-column-width-0").unwrap().center();
        cx.simulate_click(divider, gpui::Modifiers::none());
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(width(cx) < px(COLUMN_WIDTH), "fitting the short server SQL result makes room for other columns");
        cx.simulate_keystrokes("home");
        cx.run_until_parked();
        assert_eq!(width(cx), px(COLUMN_WIDTH));
    }

    #[gpui::test]
    fn native_server_pin_first_column_survives_scroll_and_matching_documents(cx: &mut gpui::TestAppContext) {
        use gpui::{ScrollDelta, ScrollWheelEvent, VisualTestContext, point};

        let _english = crate::i18n::LangGuard::set("en");
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(900.), px(780.)));
        workbench.update_in(cx, |workbench, window, cx| {
            workbench.chrome.panel = None;
            window.dispatch_action(Box::new(OpenDatabaseManager), cx);
        });
        cx.run_until_parked();
        let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
            Some(Page::Database(page)) => page.clone(),
            _ => panic!("Database Manager did not open"),
        });
        let wide = || Preview {
            columns: (0..12).map(|index| format!("field_{index}")).collect(),
            rows: vec![(0..12).map(Cell::Integer).collect()],
            more_rows: false,
            hidden_columns: 0,
        };
        let data_id = page.update_in(cx, |page, window, cx| {
            let endpoint = Endpoint::parse("reader@127.0.0.1 pin_fixture").unwrap();
            let relation = RemoteRelation { schema: "public".into(), name: "items".into(), kind: "table".into() };
            let catalog = RemoteCatalog { relations: vec![relation.clone()], more: false, timescale: Vec::new() };
            let mut session = Session::new(endpoint, None, String::new(), catalog, None, window, cx);
            assert!(session.open_data(relation, cx));
            session.show_data();
            session.set_preview(wide());
            let id = session.data.id;
            page.postgres.session = Some(session);
            cx.notify();
            id
        });
        cx.run_until_parked();
        let toggle = |cx: &mut VisualTestContext| {
            let button = cx.debug_bounds("database-pin-first-column").expect("pin control");
            cx.simulate_click(button.center(), gpui::Modifiers::none());
            cx.run_until_parked();
        };
        let state = |cx: &mut VisualTestContext| {
            // Read the controls from the last painted frame without drawing a new one.
            let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
            tree.nodes
                .iter()
                .find(|(_, node)| node.role() == accesskit::Role::Button && node.label() == Some("Pin first column"))
                .and_then(|(_, node)| node.toggled().map(|toggled| (toggled, node.description().map(str::to_owned))))
        };
        let unpinned = Some((accesskit::Toggled::False, None));
        let pinned = Some((accesskit::Toggled::True, None));
        let x = |cx: &mut VisualTestContext, cell: &'static str| cx.debug_bounds(cell).expect("painted server cell").left();
        let verify_scroll = |cx: &mut VisualTestContext, grid: &'static str| {
            let first = x(cx, "postgres-cell-0-0");
            let fourth = x(cx, "postgres-cell-0-3");
            let bounds = cx.debug_bounds(grid).unwrap();
            cx.simulate_event(ScrollWheelEvent { position: bounds.center(), delta: ScrollDelta::Pixels(point(px(-260.), px(0.))), ..Default::default() });
            cx.run_until_parked();
            assert!((first - x(cx, "postgres-cell-0-0")).abs() <= px(1.));
            assert!(fourth - x(cx, "postgres-cell-0-3") > px(200.));
            let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
            assert_eq!(
                tree.nodes.iter().filter(|(_, node)| node.role() == accesskit::Role::Cell && node.label() == Some("field_0: 0")).count(),
                1,
                "the pinned cell has exactly one accessible identity"
            );
        };
        assert_eq!(state(cx), unpinned);
        toggle(cx);
        assert_eq!(state(cx), pinned);
        verify_scroll(cx, "postgres-grid");
        let sql_id = page.update_in(cx, |page, window, cx| {
            let session = page.postgres.session.as_mut().unwrap();
            assert!(session.open_sql(window, cx));
            session.sql.set_result(sql::SqlMode::Run, wide(), "SELECT 1".into(), Vec::new());
            cx.notify();
            session.sql.tab_id
        });
        cx.run_until_parked();
        assert_eq!(state(cx), unpinned, "the SQL document starts with its own pin state");
        toggle(cx);
        verify_scroll(cx, "postgres-sql-grid");

        page.update(cx, |page, cx| {
            let session = page.postgres.session.as_mut().unwrap();
            assert!(session.select_document(data_id, DocumentKind::Data));
            session.set_preview(wide());
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(state(cx), pinned, "refreshing the same table shape keeps its pin without a space hint");
        page.update(cx, |page, cx| {
            let session = page.postgres.session.as_mut().unwrap();
            assert!(session.select_document(sql_id, DocumentKind::Sql));
            session.sql.set_result(sql::SqlMode::Run, wide(), "SELECT 2".into(), Vec::new());
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(state(cx), pinned, "rerunning the same SQL shape keeps its pin without a space hint");

        let first_width = 600.;
        cx.simulate_resize(gpui::size(px(1280.), px(780.)));
        page.update(cx, |page, cx| {
            let session = page.postgres.session.as_mut().unwrap();
            let result = session.sql.result.as_mut().unwrap().active_mut();
            assert!(result.widths.set(&result.preview.columns, 0, first_width, COLUMN_WIDTH));
            cx.notify();
        });
        let fits = |cx: &VisualTestContext| {
            page.read_with(cx, |page, _| pin_fits(&page.postgres.session.as_ref().unwrap().sql.grid.x, first_width + grid::ROW_SELECTOR_WIDTH))
        };
        cx.run_until_parked();
        assert!(fits(cx), "the wide viewport accommodates the resized pinned column");
        assert_eq!(state(cx), pinned);
        cx.simulate_resize(gpui::size(px(660.), px(780.)));
        cx.run_until_parked();
        assert!(!fits(cx), "the narrow viewport leaves too little room beside the pin");
        assert_eq!(state(cx), Some((accesskit::Toggled::True, Some("The column will be pinned when the grid has more room.".to_owned()))));
        cx.simulate_resize(gpui::size(px(1280.), px(780.)));
        cx.run_until_parked();
        assert!(fits(cx));
        assert_eq!(state(cx), pinned, "the pin resumes without a space hint when the grid grows");

        cx.simulate_resize(gpui::size(px(660.), px(780.)));
        page.update(cx, |page, cx| {
            let session = page.postgres.session.as_mut().unwrap();
            let mut long = wide();
            long.rows[0][0] = Cell::Text { value: "x".repeat(180), complete: true };
            session.sql.set_result(sql::SqlMode::Run, long, "SELECT 3".into(), Vec::new());
            let result = session.sql.result.as_mut().unwrap().active_mut();
            assert!(result.widths.set(&result.preview.columns, 0, COLUMN_WIDTH, COLUMN_WIDTH));
            session.sql.grid.x.set_offset(point(px(-900.), px(0.)));
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(state(cx), pinned);
        let divider = cx.debug_bounds("database-column-width-0").unwrap().center();
        cx.simulate_click(divider, gpui::Modifiers::none());
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        page.read_with(cx, |page, _| {
            let session = page.postgres.session.as_ref().unwrap();
            let result = session.sql.result.as_ref().unwrap().active();
            let fitted = result.widths.widths(&result.preview.columns, |_| COLUMN_WIDTH)[0];
            let scroll = &session.sql.grid.x;
            let edge = px(fitted + grid::ROW_SELECTOR_WIDTH) + scroll.offset().x;
            let viewport = scroll.bounds().size.width;
            assert_eq!(fitted, 640.);
            assert!(!pin_fits(scroll, fitted + grid::ROW_SELECTOR_WIDTH));
            assert!(edge >= px(8.) && edge <= viewport + px(1.), "the focused divider moved outside the viewport: {edge:?} / {viewport:?}");
        });

        page.update(cx, |page, cx| {
            let session = page.postgres.session.as_mut().unwrap();
            let mut changed = wide();
            changed.columns[0] = "different".into();
            session.sql.set_result(sql::SqlMode::Run, changed, "SELECT 3".into(), Vec::new());
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(state(cx), unpinned);
        page.update(cx, |page, cx| {
            page.postgres.session.as_mut().unwrap().sql.set_result(sql::SqlMode::Explain, wide(), "SELECT 3".into(), Vec::new());
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(state(cx), None, "query plans have no pin control");
    }
}
