//! Cell navigation and snapshot-bound inspection for the native results grid.

use super::inspector::{Inspection, RowAction, RowMode, RowRecord};
use super::*;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct CellPosition {
    pub(super) row: usize,
    pub(super) column: usize,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) struct GridKey {
    pub(super) tab: u64,
    pub(super) revision: u64,
}

struct GridLayout<'a> {
    indices: &'a [usize],
    widths: &'a [f32],
    scroll: &'a gpui::ScrollHandle,
    pinned: bool,
    row_selectors: bool,
}

impl Output {
    pub(super) fn inspection(&self) -> Option<Inspection<'_>> {
        let CellPosition { row, column } = self.cell?;
        let name = self.snapshot.preview.columns.get(column)?;
        let cell = self.snapshot.preview.rows.get(row)?.get(column)?;
        Some(Inspection { row, column, name, cell, exact: self.snapshot.exact_cell(row, column) })
    }
}

impl TabState {
    fn column_settings<'a>(&'a self, output: &'a Output) -> &'a grid::ColumnWidths {
        if self.sql.is_some() { &output.column_widths } else { &self.table_column_widths }
    }

    fn column_widths(&self, output: &Output) -> Vec<f32> {
        let columns = &output.snapshot.preview.columns;
        if self.shown_plan().is_some() {
            return (0..columns.len()).map(|index| if index == 3 { 560. } else { 76. }).collect();
        }
        self.column_settings(output).widths(columns, |_| COLUMN_WIDTH)
    }

    pub(super) fn visible_columns(&self, output: &Output) -> Vec<usize> {
        let columns = &output.snapshot.preview.columns;
        if self.sql.is_some() { (0..columns.len()).collect() } else { self.table_column_widths.visible(columns) }
    }

    fn first_column_pinned(&self, output: &Output) -> bool {
        self.shown_plan().is_none() && self.column_settings(output).first_pinned(&output.snapshot.preview.columns)
    }

    fn column_settings_mut(&mut self, revision: u64) -> Option<(&[String], &mut grid::ColumnWidths)> {
        if self.sql.is_some() {
            let output = self.displayed_output_mut().filter(|output| output.revision == revision)?;
            Some((&output.snapshot.preview.columns, &mut output.column_widths))
        } else {
            let output = self.output.as_ref().filter(|output| output.revision == revision)?;
            Some((&output.snapshot.preview.columns, &mut self.table_column_widths))
        }
    }
}

impl DatabasePage {
    pub(super) fn render_sqlite_output(
        &self,
        tab_id: u64,
        output: &Output,
        state: &TabState,
        viewport_height: gpui::Pixels,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let raw = self.result_grid(tab_id, output, state, viewport_height, p, cx).into_any_element();
        if let Some(mode) = output.row_inspector {
            let key = GridKey { tab: tab_id, revision: output.revision };
            let compact = self.workspace_width.get().is_some_and(|width| width < px(900.));
            let record = RowRecord { row: output.cell.map_or(0, |cell| cell.row), preview: &output.snapshot.preview, snapshot: Some(&output.snapshot) };
            let can_follow = !self.busy
                && self.tabs.get(tab_id).is_some_and(|tab| matches!(&tab.kind, TabKind::Data(relation) if relation.kind == database::RelationKind::Table));
            let panel = inspector::row_panel(self, record, mode, compact, can_follow, p, cx, move |page, action, window, cx| {
                page.apply_sqlite_row_action(key, action, window, cx);
            });
            return inspector::row_workspace(raw, panel, compact);
        }
        let Some(plan) = state.shown_plan().and_then(|_| query_plan::Plan::sqlite(&output.snapshot.preview)) else { return raw };
        let count = grid::ResultCount::new(&output.snapshot.preview).label();
        query_plan_ui::View {
            key: gpui::ElementId::Name(format!("sqlite-visual-plan-{tab_id}-{}", output.revision).into()),
            title: output.title.to_string(),
            title_id: "sqlite-output-title",
            count_id: "sqlite-plan-row-count",
            count_label: count.clone(),
            count_status: count,
            plan,
            raw,
            controls: state.rows_output().map(|_| self.button(ToolbarAction::SwitchOutput, p, cx).into_any_element()),
            palette: *p,
        }
        .into_any_element()
    }

    fn pin_sqlite_column(&mut self, key: GridKey, pinned: bool, cx: &mut Context<Self>) {
        if let Some((columns, settings)) = self.active_sqlite_column_settings(key, cx)
            && settings.set_first_pinned(columns, pinned)
        {
            cx.notify();
        }
    }

    fn resize_sqlite_column(&mut self, key: GridKey, index: usize, width: f32, cx: &mut Context<Self>) {
        if let Some((columns, settings)) = self.active_sqlite_column_settings(key, cx)
            && settings.set(columns, index, width, COLUMN_WIDTH)
        {
            cx.notify();
        }
    }

    fn fit_sqlite_column(&self, key: GridKey, column: usize, heading: &str, window: &Window) -> Option<f32> {
        let tab = self.tabs.active().filter(|tab| tab.id == key.tab && tab.state.shown_plan().is_none())?;
        let output = tab.state.displayed_output().filter(|output| output.revision == key.revision)?;
        let padding = if matches!(tab.kind, TabKind::Data(_)) { grid::FILTER_HEADER_PADDING } else { grid::CELL_PADDING };
        Some(grid::fitted_width(&output.snapshot.preview, column, heading, padding, window, cell_text))
    }

    fn active_sqlite_column_settings(&mut self, key: GridKey, cx: &Context<Self>) -> Option<(&[String], &mut grid::ColumnWidths)> {
        if self.postgres.connected()
            || self.choosing_file
            || self.inline_picker.is_some()
            || self.structure_visible()
            || !cx.global::<Settings>().database_enabled
            || !self.tabs.active().is_some_and(|tab| tab.id == key.tab && tab.state.shown_plan().is_none())
        {
            return None;
        }
        self.tabs.get_mut(key.tab)?.state.column_settings_mut(key.revision)
    }

    pub(super) fn inspect_current(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.active() else { return };
        let Some(output) = tab.state.displayed_output() else { return };
        let Some(column) = tab.state.visible_columns(output).first().copied() else { return };
        let key = GridKey { tab: tab.id, revision: output.revision };
        self.select_cell(key, output.cell.unwrap_or(CellPosition { row: 0, column }), true, window, cx);
    }

    pub(super) fn toggle_sqlite_row_inspector(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.active().filter(|tab| tab.state.shown_plan().is_none() && !tab.state.structure.visible()) else { return };
        let Some(output) = tab.state.displayed_output().filter(|output| !output.snapshot.preview.rows.is_empty()) else { return };
        let action = if output.row_inspector.is_some() { RowAction::Close } else { RowAction::Show(RowMode::Form) };
        self.apply_sqlite_row_action(GridKey { tab: tab.id, revision: output.revision }, action, window, cx);
    }

    fn apply_sqlite_row_action(&mut self, key: GridKey, action: RowAction, window: &mut Window, cx: &mut Context<Self>) {
        if !self.tabs.active().is_some_and(|tab| tab.id == key.tab && !tab.state.structure.visible()) {
            return;
        }
        if matches!(action, RowAction::Follow) {
            self.follow_sqlite_foreign_key(key, window, cx);
            return;
        }
        let Some(output) = self.tabs.get_mut(key.tab).and_then(|tab| tab.state.displayed_output_mut()).filter(|output| output.revision == key.revision) else {
            return;
        };
        match action {
            RowAction::Show(mode) => {
                output.inspector_open = false;
                output.row_inspector = Some(mode);
            }
            RowAction::Copy if output.row_inspector == Some(RowMode::Json) => {
                let record = RowRecord { row: output.cell.map_or(0, |cell| cell.row), preview: &output.snapshot.preview, snapshot: Some(&output.snapshot) };
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(record.json(true)));
                self.info = Some(t("Copied to clipboard.").into());
            }
            RowAction::Close => {
                output.row_inspector = None;
                window.focus(&self.grid_focus);
            }
            _ => return,
        }
        cx.notify();
    }

    pub(super) fn copy_inspected_cell(&mut self, cx: &mut Context<Self>) {
        if let Some((text, copied)) = self.tabs.active().and_then(|tab| tab.state.displayed_output()).and_then(Output::inspection).map(|cell| cell.copy()) {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
            self.info = Some(copied.notice().into());
            cx.notify();
        }
    }

    pub(super) fn close_inspection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.tabs.active().map(|tab| tab.id) else { return };
        if let Some(output) = self.tabs.get_mut(id).and_then(|tab| tab.state.displayed_output_mut()) {
            output.inspector_open = false;
            window.focus(&self.grid_focus);
            cx.notify();
        }
    }

    pub(super) fn select_cell(&mut self, key: GridKey, position: CellPosition, inspect: bool, window: &mut Window, cx: &mut Context<Self>) {
        if !self.tabs.active().is_some_and(|tab| tab.id == key.tab) {
            return;
        }
        let Some(tab) = self.tabs.get_mut(key.tab) else { return };
        let Some(output) = tab.state.displayed_output().filter(|output| output.revision == key.revision) else { return };
        if output.snapshot.preview.rows.get(position.row).and_then(|row| row.get(position.column)).is_none() {
            return;
        }
        let indices = tab.state.visible_columns(output);
        let Some(visible_index) = indices.iter().position(|column| *column == position.column) else { return };
        let old = output.cell.unwrap_or_default();
        let all_widths = tab.state.column_widths(output);
        let mut widths: Vec<_> = indices.iter().map(|&index| all_widths[index]).collect();
        if tab.state.shown_plan().is_none() {
            widths[0] += grid::ROW_SELECTOR_WIDTH;
        }
        let (grid_x, grid_y) = tab.state.grid_scroll();
        grid_y.scroll_to_item(position.row, if position.row < old.row { ScrollStrategy::Top } else { ScrollStrategy::Bottom });
        if indices.len() > 1 && tab.state.first_column_pinned(output) {
            grid::reveal_unpinned_column(grid_x, &widths, visible_index);
        } else {
            grid::reveal_column(grid_x, &widths, visible_index);
        }
        if let Some(output) = tab.state.displayed_output_mut() {
            output.cell = Some(position);
            output.row_selection.clear();
            output.inspector_open |= inspect;
            if inspect {
                output.row_inspector = None;
            }
        }
        window.focus(&self.grid_focus);
        cx.notify();
    }

    fn select_sqlite_row(&mut self, key: GridKey, row: usize, mode: grid::RowSelect, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.active().filter(|tab| tab.id == key.tab && tab.state.sql.is_none()) else { return };
        let Some(output) = tab.state.output.as_ref().filter(|output| output.revision == key.revision && row < output.snapshot.preview.rows.len()) else {
            return;
        };
        let columns = tab.state.visible_columns(output);
        let Some(column) = output.cell.map(|cell| cell.column).filter(|column| columns.contains(column)).or_else(|| columns.first().copied()) else { return };
        let strategy = if output.cell.is_some_and(|cell| row < cell.row) { ScrollStrategy::Top } else { ScrollStrategy::Bottom };
        tab.state.grid_scroll().1.scroll_to_item(row, strategy);
        if let Some(output) = self.tabs.get_mut(key.tab).and_then(|tab| tab.state.output.as_mut()) {
            output.cell = Some(CellPosition { row, column });
            output.row_selection.apply(row, mode);
            window.focus(&self.grid_focus);
            cx.notify();
        }
    }

    pub(super) fn grid_key(&mut self, key: GridKey, event: &gpui::KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.active().filter(|tab| tab.id == key.tab) else { return };
        let Some(output) = tab.state.displayed_output().filter(|output| output.revision == key.revision) else { return };
        let keys = &event.keystroke;
        let command = if cfg!(target_os = "macos") { keys.modifiers.platform } else { keys.modifiers.control };
        if command && keys.key == "c" {
            // Selected rows copy as tab-separated lines; without a row selection the cell at the cursor is copied.
            if output.row_selection.rows().is_empty() || !self.copy_grid_rows(copy_rows::Format::Tsv, cx) {
                self.copy_inspected_cell(cx);
            }
            cx.stop_propagation();
            return;
        }
        if command || keys.modifiers.alt {
            return;
        }
        let preview = &output.snapshot.preview;
        if preview.rows.is_empty() || preview.columns.is_empty() {
            return;
        }
        let columns = tab.state.visible_columns(output);
        let mut next = output.cell.unwrap_or(CellPosition { row: 0, column: columns[0] });
        let index = columns.iter().position(|column| *column == next.column).unwrap_or_default();
        match keys.key.as_str() {
            "space" if keys.modifiers.shift && tab.state.sql.is_some() && tab.state.shown_plan().is_none() => {
                self.apply_sqlite_row_action(key, RowAction::Show(output.row_inspector.unwrap_or(RowMode::Form)), window, cx);
            }
            "space" if keys.modifiers.shift && tab.state.sql.is_none() => self.select_sqlite_row(key, next.row, grid::RowSelect::Replace, window, cx),
            "escape" if !output.row_selection.rows().is_empty() => {
                if let Some(output) = self.tabs.get_mut(key.tab).and_then(|tab| tab.state.output.as_mut()) {
                    output.row_selection.clear();
                    cx.notify();
                }
            }
            "escape" if output.row_inspector.is_some() => self.apply_sqlite_row_action(key, RowAction::Close, window, cx),
            "escape" if output.inspector_open => self.close_inspection(window, cx),
            "enter" | "space" => self.select_cell(key, next, true, window, cx),
            "f2" => {
                if !self.edit_sqlite_grid_cell(key, next, window, cx) {
                    return;
                }
            }
            "up" | "down" | "left" | "right" | "home" | "end" => {
                if output.cell.is_some() || tab.state.sql.is_none() && keys.modifiers.shift {
                    match keys.key.as_str() {
                        "up" => next.row = next.row.saturating_sub(1),
                        "down" => next.row = (next.row + 1).min(preview.rows.len() - 1),
                        "left" => next.column = columns[index.saturating_sub(1)],
                        "right" => next.column = columns[(index + 1).min(columns.len() - 1)],
                        "home" => next.column = columns[0],
                        _ => next.column = columns[columns.len() - 1],
                    }
                }
                if tab.state.sql.is_none() && matches!(keys.key.as_str(), "up" | "down") && (keys.modifiers.shift || !output.row_selection.rows().is_empty()) {
                    let mode = if keys.modifiers.shift { grid::RowSelect::Extend } else { grid::RowSelect::Replace };
                    if keys.modifiers.shift && output.row_selection.rows().is_empty() {
                        self.select_sqlite_row(key, output.cell.unwrap_or_default().row, grid::RowSelect::Replace, window, cx);
                    }
                    self.select_sqlite_row(key, next.row, mode, window, cx);
                } else {
                    self.select_cell(key, next, false, window, cx);
                }
            }
            _ => return,
        }
        cx.stop_propagation();
    }

    pub(super) fn result_grid(
        &self,
        tab_id: u64,
        output: &Output,
        state: &TabState,
        viewport_height: gpui::Pixels,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let key = usize::try_from(tab_id).unwrap_or(0);
        let grid_key = GridKey { tab: tab_id, revision: output.revision };
        let palette = *p;
        let plan = state.shown_plan();
        let is_plan = plan.is_some();
        let grid_id = if is_plan { "sqlite-plan-grid" } else { "sqlite-grid-scroll" };
        let rows_id = if is_plan { "sqlite-plan-rows" } else { "sqlite-result-rows" };
        let (scroll_x, scroll_y) = state.grid_scroll();
        let row_scroll_x = scroll_x.clone();
        let indices = state.visible_columns(output);
        let all_widths = state.column_widths(output);
        let column_widths: Vec<_> = indices.iter().map(|&index| all_widths[index]).collect();
        let pinned = column_widths.len() > 1 && state.first_column_pinned(output);
        let data = state.sql.is_none();
        let gutter = if is_plan { 0. } else { grid::ROW_SELECTOR_WIDTH };
        let active_pin = pinned && column_widths.first().is_some_and(|width| grid::pin_fits(scroll_x, *width + gutter));
        let pin_probe = pinned.then(|| grid_pin::viewport_probe(scroll_x, column_widths[0] + gutter, active_pin, cx));
        let header = self.sqlite_grid_header(
            grid_key,
            output,
            state,
            GridLayout { indices: &indices, widths: &column_widths, scroll: scroll_x, pinned, row_selectors: !is_plan },
            p,
            cx,
        );
        let width = px(column_widths.iter().sum::<f32>() + gutter);
        let count = output.snapshot.preview.rows.len();
        let query_empty = count == 0 && !output.snapshot.preview.more_rows && state.sql.is_some() && !is_plan;
        let count_id = if is_plan {
            "sqlite-plan-row-count"
        } else if state.sql.is_some() {
            "sqlite-row-count"
        } else {
            "sqlite-table-row-count"
        };
        let count_label = grid::ResultCount::new(&output.snapshot.preview);
        let count_text = count_label.timed_label(output.elapsed.filter(|_| !is_plan));
        let selector = state.sql.as_ref().zip(state.results.as_ref()).filter(|_| !is_plan).and_then(|(sql, results)| {
            sql.results.render(
                results,
                !self.busy && !self.choosing_file && self.inline_picker.is_none(),
                |grid| grid.output.statement.as_deref().unwrap_or_default(),
                p,
                cx,
                move |page, action, window, cx| page.change_sql_result(tab_id, grid_key.revision, action, window, cx),
            )
        });
        let toolbar = grid::result_bar(count_id, count_text, indices.len(), output.statement.as_deref().or(Some(&output.title)), p)
            .children(output.row_selection.summary().map(|summary| div().min_w_0().truncate().text_color(c(p.text)).child(summary)))
            .when(state.plan.is_some() && state.rows_output().is_some(), |row| row.child(self.button(ToolbarAction::SwitchOutput, p, cx)))
            .when(!is_plan && column_widths.len() > 1, |row| row.child(grid_pin::toggle(grid_key, pinned, active_pin, p, cx, Self::pin_sqlite_column)))
            .when(count > 0, |row| row.child(self.button(ToolbarAction::Inspect, p, cx)))
            .when(!is_plan && count > 0, |row| row.child(self.button(ToolbarAction::InspectRow, p, cx)))
            .when(!is_plan && !output.snapshot.preview.columns.is_empty(), |row| row.child(self.button(ToolbarAction::AnalyzeResult, p, cx)))
            .child(self.button(ToolbarAction::CopyCsv, p, cx))
            .when(plan.is_none(), |row| row.child(self.button(ToolbarAction::Export, p, cx)));
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .children(selector.map(|tabs| grid::result_strip(tabs, p)))
            .child(
                div()
                    .id((grid_id, key))
                    .track_scroll(scroll_x)
                    .track_focus(&self.grid_focus.clone().tab_stop(count > 0))
                    .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| page.grid_key(grid_key, event, window, cx)))
                    .debug_selector(move || grid_id.into())
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .overflow_x_scroll()
                    .border_t_1()
                    .border_color(c(p.border))
                    .child(
                        div()
                            .w(width)
                            .when(data || query_empty, |grid| grid.min_w_full())
                            .h_full()
                            .flex()
                            .flex_col()
                            .child(header)
                            .when(query_empty, |grid| grid.child(empty_sql_result(p)))
                            .when(count == 0 && (state.browse.search.is_some() || !state.browse.filters.is_empty()) && !is_plan, |grid| {
                                let label = if state.browse.search.is_some() {
                                    t("No rows match the current search and filters.")
                                } else {
                                    t("No rows match the current filters.")
                                };
                                grid.child(
                                    div()
                                        .relative()
                                        .flex_none()
                                        .px(px(10.))
                                        .py(px(8.))
                                        .text_color(c(p.text_muted))
                                        .child(control(Control::text(t("Database Manager"), "sqlite-filtered-empty", accesskit::Role::Status, label)))
                                        .child(label),
                                )
                            })
                            .child(
                                uniform_list(
                                    (rows_id, key),
                                    count,
                                    cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                                        let Some(tab) = this.tabs.get(tab_id) else { return Vec::new() };
                                        let Some(output) = tab.state.displayed_output().filter(|output| output.revision == grid_key.revision) else {
                                            return Vec::new();
                                        };
                                        let columns = grid::visible_columns(&row_scroll_x, &column_widths, pinned, gutter);
                                        let layout =
                                            GridLayout { indices: &indices, widths: &column_widths, scroll: &row_scroll_x, pinned, row_selectors: !is_plan };
                                        let editor = tab.state.edit.as_ref();
                                        range.map(|index| Self::grid_row(grid_key, output, index, &layout, &columns, editor, &palette, cx)).collect::<Vec<_>>()
                                    }),
                                )
                                .track_scroll(scroll_y.clone())
                                .flex_1()
                                .min_h_0(),
                            ),
                    ),
            )
            .child(toolbar)
            .when_some(output.inspection().filter(|_| output.inspector_open), |grid, inspection| {
                grid.child(inspector::render(self, &inspection, viewport_height, p, cx))
            })
            .children(pin_probe)
    }

    fn sqlite_grid_header(&self, key: GridKey, output: &Output, state: &TabState, layout: GridLayout<'_>, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let names = &output.snapshot.preview.columns;
        let is_plan = state.shown_plan().is_some();
        let GridLayout { indices, widths, scroll, pinned, row_selectors } = layout;
        let gutter = if row_selectors { grid::ROW_SELECTOR_WIDTH } else { 0. };
        let pinned_width = if pinned { widths[0] + gutter } else { 0. };
        let mut header = |(position, &index): (usize, &usize)| {
            let width = widths[position];
            let name = &names[index];
            if is_plan {
                return grid_cell_sized(name.clone(), false, width, p).into_any_element();
            }
            let (content, heading) = if state.sql.is_some() {
                (grid_cell_sized(name.clone(), false, width, p).into_any_element(), name.clone())
            } else {
                self.browse_column(key.tab, name, state, width, p, cx)
            };
            grid::resizable_header(
                grid::ResizeHeader {
                    key,
                    column: index,
                    name,
                    heading: &heading,
                    width,
                    default_width: COLUMN_WIDTH,
                    scroll,
                    column_start: widths[..position].iter().sum::<f32>() + gutter,
                    pinned: pinned && position == 0,
                    pinned_width,
                },
                content,
                p,
                cx,
                Self::resize_sqlite_column,
                Self::fit_sqlite_column,
            )
            .into_any_element()
        };
        let first = pinned
            .then(|| div().h_full().flex().bg(c(p.surface)).when(row_selectors, |row| row.child(grid::row_selector_header(p))).child(header((0, &indices[0]))));
        let remaining = div()
            .h(px(ROW_HEIGHT))
            .flex_none()
            .flex()
            .bg(c(p.surface))
            .when(pinned, |row| row.child(div().flex_none().w(px(pinned_width))))
            .when(row_selectors && !pinned, |row| row.child(grid::row_selector_header(p)))
            .children(indices.iter().enumerate().skip(usize::from(pinned)).map(header));
        match first {
            Some(first) => grid::pin_first_column(remaining, first, scroll, pinned_width).into_any_element(),
            None => remaining.into_any_element(),
        }
    }

    fn grid_row(
        key: GridKey,
        output: &Output,
        row: usize,
        layout: &GridLayout<'_>,
        columns: &grid::ColumnWindow,
        editor: Option<&sqlite_edit_ui::Editor>,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(values) = output.snapshot.preview.rows.get(row) else { return div().into_any_element() };
        let selected_row = output.row_selection.rows().contains(&row);
        let inspected = output.row_inspector.is_some() && output.cell.map_or(0, |cell| cell.row) == row;
        let selector = layout.row_selectors.then(|| {
            if output.statement.is_some() {
                let column = output.cell.unwrap_or_default().column;
                let mode = output.row_inspector.unwrap_or(RowMode::Form);
                grid::row_selector("sqlite-result-row", row, grid::RowNumber::Inspect, inspected, p, cx, move |page, _, window, cx| {
                    page.select_cell(key, CellPosition { row, column }, false, window, cx);
                    page.apply_sqlite_row_action(key, RowAction::Show(mode), window, cx);
                })
            } else {
                grid::row_selector("sqlite-row-selector", row, grid::RowNumber::Select(selected_row), inspected, p, cx, move |page, mode, window, cx| {
                    page.select_sqlite_row(key, row, mode, window, cx)
                })
            }
        });
        let staged = editor.map_or_else(Vec::new, |editor| editor.staged_row(&output.snapshot, row));
        let cell = |(visible_index, &column): (usize, &usize)| {
            let value = values.get(column)?;
            let position = CellPosition { row, column };
            let selected = output.cell == Some(position);
            let column_name = output.snapshot.preview.columns.get(column).map(String::as_str).unwrap_or("");
            if let Some(field) = editor.and_then(|editor| editor.inline_input(row, column_name)) {
                let semantic = Control::new(t("Database Manager"), "sqlite-edit-value", accesskit::Role::TextInput, t("Replacement value"))
                    .focus(field.focus_handle(cx))
                    .value(field.read(cx).text());
                return Some(
                    div()
                        .id(("sqlite-inline-cell-edit", column))
                        .debug_selector(|| "sqlite-inline-cell-edit".into())
                        .relative()
                        .w(px(layout.widths[visible_index]))
                        .h(px(ROW_HEIGHT))
                        .flex_none()
                        .flex()
                        .items_center()
                        .bg(c(p.bg))
                        .border_1()
                        .border_color(c(p.accent))
                        .overflow_hidden()
                        .child(control(semantic))
                        .child(field.clone())
                        .into_any_element(),
                );
            }
            let (change, text) = staged
                .iter()
                .find_map(|draft| match draft {
                    database::RowEdit::Update { column, value, .. } if column == column_name => {
                        Some((Some(grid::StagedCell::Update), sqlite_edit_ui::grid_edit_value(value)))
                    }
                    database::RowEdit::Delete { .. } => Some((Some(grid::StagedCell::Delete), cell_text(value))),
                    _ => None,
                })
                .unwrap_or_else(|| (None, cell_text(value)));
            let mut semantic = Control::new(
                t("Database Manager"),
                format!("sqlite-cell-{row}-{column}"),
                accesskit::Role::Cell,
                tf("Row {0}, {1}", &[&(row + 1), &column_name]),
            )
            .selected(selected)
            .value(text.clone())
            .on_entity(cx.entity().downgrade(), move |page, window, cx| page.select_cell(key, position, true, window, cx));
            let text = if let Some(change) = change {
                semantic = semantic.description(change.label());
                change.mark(&text)
            } else {
                text
            };
            let subdued = !matches!(value, Cell::Integer(_) | Cell::Real(_) | Cell::Text { complete: true, .. });
            Some(
                div()
                    .id(SharedString::from(format!("sqlite-cell-{row}-{column}")))
                    .debug_selector(move || format!("sqlite-cell-{row}-{column}"))
                    .relative()
                    .flex_none()
                    .cursor_pointer()
                    .when(selected, |element| element.bg(c(p.surface_active)))
                    .when(!selected, |element| element.hover(|element| element.bg(c(p.surface_hover))))
                    .child(control(semantic))
                    .child(grid::value_cell(text, value, subdued, layout.widths[visible_index], p))
                    .on_click(cx.listener(move |page, event: &gpui::ClickEvent, window, cx| {
                        let inspect = event.click_count() > 1;
                        if !inspect || !page.edit_sqlite_grid_cell(key, position, window, cx) {
                            page.select_cell(key, position, inspect, window, cx);
                        }
                    }))
                    .into_any_element(),
            )
        };
        let (first, selector) = if layout.pinned {
            (
                cell((0, &layout.indices[0])).map(|first| {
                    div()
                        .h_full()
                        .flex()
                        .bg(c(if selected_row || inspected {
                            p.surface_active
                        } else if row % 2 == 1 {
                            p.surface
                        } else {
                            p.bg
                        }))
                        .children(selector)
                        .child(first)
                }),
                None,
            )
        } else {
            (None, selector)
        };
        let remaining = div()
            .h(px(ROW_HEIGHT))
            .flex()
            .when(row % 2 == 1, |element| element.bg(c(p.surface)))
            .when(selected_row || inspected, |element| element.bg(c(p.surface_active)))
            .when(layout.row_selectors && layout.pinned, |row| row.child(div().flex_none().w(px(grid::ROW_SELECTOR_WIDTH))))
            .children(selector)
            .when(columns.before > 0., |row| row.child(div().flex_none().w(px(columns.before))))
            .children(layout.indices.iter().enumerate().skip(columns.range.start).take(columns.range.len()).filter_map(cell))
            .when(columns.after > 0., |row| row.child(div().flex_none().w(px(columns.after))));
        match first {
            Some(first) => {
                grid::pin_first_column(remaining, first, layout.scroll, layout.widths[0] + if layout.row_selectors { grid::ROW_SELECTOR_WIDTH } else { 0. })
                    .into_any_element()
            }
            None => remaining.into_any_element(),
        }
    }
}

pub(super) fn cell_text(cell: &Cell) -> String {
    match cell {
        Cell::Null => "NULL".into(),
        Cell::Integer(value) => value.to_string(),
        Cell::Real(value) => value.to_string(),
        Cell::Text { value, complete } => {
            let mut preview = value.replace('\0', "␀").replace('\n', "↵").replace('\r', "␍");
            if !complete {
                preview.push('…');
            }
            preview
        }
        Cell::Blob { prefix, length } => {
            use std::fmt::Write as _;
            let mut output = String::from("0x");
            for byte in prefix {
                let _ = write!(&mut output, "{byte:02x}");
            }
            if prefix.len() < *length {
                output.push('…');
            }
            output
        }
    }
}
