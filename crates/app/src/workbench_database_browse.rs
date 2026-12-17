//! Data-tab navigation and filters for the SQLite browser.

use database::{MAX_RELATION_PAGE, MAX_RELATION_SORTS, Preview, SortDirection};

use super::*;
use crate::picker::Picker;
use postgres::postgres_browse::{cycle_sqlite_primary, search_label};

pub(super) struct InlinePicker {
    pub(super) picker: Entity<Picker>,
    pub(super) _subscription: Subscription,
}

impl DatabasePage {
    pub(super) fn can_advance(state: &TabState) -> bool {
        state.browse.page < MAX_RELATION_PAGE && state.output.as_ref().is_some_and(|output| output.snapshot.preview.more_rows)
    }

    pub(super) fn change_page(&mut self, next: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.active() else { return };
        let mut request = tab.state.browse.clone();
        if next && Self::can_advance(&tab.state) {
            request.page += 1;
        } else if !next && request.page > 0 {
            request.page -= 1;
        } else {
            return;
        }
        self.browse(tab.id, request, window, cx);
    }

    pub(super) fn clear_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.active() else { return };
        if !tab.state.browse.filters.is_empty() {
            let request = BrowseRequest { page: 0, filters: Vec::new(), ..tab.state.browse.clone() };
            self.browse(tab.id, request, window, cx);
        }
    }

    pub(super) fn ready_sqlite_browse(&self, tab_id: u64, cx: &App) -> Option<(&BrowseRequest, &Preview)> {
        if self.busy || self.choosing_file || self.postgres.connected() || self.sqlite_edit_tab_blocked(tab_id) || !cx.global::<Settings>().database_enabled {
            return None;
        }
        let tab = self.tabs.active().filter(|tab| tab.id == tab_id && matches!(tab.kind, TabKind::Data(_)) && !tab.state.structure.visible())?;
        Some((&tab.state.browse, &tab.state.output.as_ref()?.snapshot.preview))
    }

    pub(super) fn sort_column(&mut self, tab_id: u64, column: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.inline_picker.is_some() {
            return;
        }
        let Some((applied, preview)) = self.ready_sqlite_browse(tab_id, cx) else { return };
        if preview.columns.iter().any(|name| name == column)
            && let Some(request) = cycle_sqlite_primary(applied, column)
        {
            self.browse(tab_id, request, window, cx);
        }
    }

    pub(super) fn browse(&mut self, tab_id: u64, request: BrowseRequest, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || self.choosing_file || self.sqlite_edit_tab_blocked(tab_id) || !cx.global::<Settings>().database_enabled {
            return;
        }
        let Some(catalog) = &self.catalog else { return };
        let Some(tab) = self.tabs.active().filter(|tab| tab.id == tab_id) else { return };
        let TabKind::Data(relation) = &tab.kind else { return };
        self.preview(tab_id, catalog.path.clone(), PreviewJob::Browse(relation.clone(), request), window, cx);
    }

    pub(super) fn refresh_sqlite_data(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || self.choosing_file || !cx.global::<Settings>().database_enabled {
            return;
        }
        let Some(tab) = self.tabs.active().filter(|tab| !self.sqlite_edit_tab_blocked(tab.id) && matches!(tab.kind, TabKind::Data(_))) else { return };
        let id = tab.id;
        let request = tab.state.browse.clone();
        if let Some(tab) = self.tabs.get_mut(id) {
            tab.state.edit = None;
        }
        self.browse(id, request, window, cx);
    }

    pub(super) fn browse_toolbar(&self, state: &TabState, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("sqlite-browse-toolbar")
            .flex_none()
            .flex()
            .flex_col()
            .border_b_1()
            .border_color(c(p.border))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(4.))
                    .px(px(8.))
                    .py(px(2.))
                    .child(self.button(ToolbarAction::RefreshData, p, cx))
                    .child(self.button(ToolbarAction::Structure, p, cx))
                    .when(self.sqlite_edit_target().is_some() && !state.edit.as_ref().is_some_and(|editor| editor.armed || editor.outcome_unknown), |row| {
                        row.child(self.button(ToolbarAction::EditData, p, cx))
                    })
                    .child(
                        div()
                            .ml_auto()
                            .flex()
                            .flex_none()
                            .items_center()
                            .child(self.button(ToolbarAction::Previous, p, cx))
                            .child(div().px(px(4.)).text_color(c(p.text_muted)).child(tf("Page {}", &[&(state.browse.page + 1)])))
                            .child(self.button(ToolbarAction::Next, p, cx)),
                    )
                    .child(self.button(ToolbarAction::SearchRows, p, cx))
                    .child(self.button(ToolbarAction::VisibleColumns, p, cx))
                    .child(self.button(ToolbarAction::DataActions, p, cx))
                    .child(self.button(ToolbarAction::Sort, p, cx))
                    .child(self.button(ToolbarAction::Filter, p, cx)),
            )
            .when(state.browse.search.is_some() || !state.browse.filters.is_empty() || !state.browse.sorts.is_empty(), |toolbar| {
                let state = &state.browse;
                let surface = t("Database Manager");
                let tab_id = self.tabs.active().map(|tab| tab.id).filter(|&id| self.ready_sqlite_browse(id, cx).is_some());
                let mut remove = |id: String, label: &str, rule: Option<usize>| {
                    tab_id.map(|tab_id| {
                        postgres::postgres_browse::remove_rule_button(id, label, p, cx, move |page, window, cx| {
                            page.remove_sqlite_browse_rule(tab_id, rule, window, cx);
                        })
                    })
                };
                let search_remove = state.search.as_ref().and_then(|_| remove("sqlite-browse-search-remove".into(), t("Clear search"), None));
                let filter_removes: Vec<_> = state
                    .filters
                    .iter()
                    .enumerate()
                    .map(|(index, filter)| {
                        let label = tf("Remove filter {}", &[&tf("{} contains {}", &[&browse_label(&filter.column), &browse_term(&filter.value)])]);
                        remove(format!("sqlite-browse-filter-remove-{index}"), &label, Some(index))
                    })
                    .collect();
                let mut filter_removes = filter_removes.into_iter();
                toolbar.child(
                    div()
                        .debug_selector(|| "sqlite-browse-summary".into())
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(6.))
                        .min_w_0()
                        .px(px(8.))
                        .pb(px(5.))
                        .text_color(c(p.text_muted))
                        .children(state.search.as_deref().map(|term| {
                            let label = search_label(term);
                            div()
                                .relative()
                                .flex()
                                .items_center()
                                .flex_none()
                                .max_w_full()
                                .child(control(Control::text(surface, "sqlite-browse-search-summary", accesskit::Role::Label, &label)))
                                .child(div().min_w_0().truncate().child(label))
                                .children(search_remove)
                        }))
                        .children(state.filters.iter().enumerate().map(|(index, filter)| {
                            let text = tf("{} contains {}", &[&browse_label(&filter.column), &browse_term(&filter.value)]);
                            div()
                                .relative()
                                .flex()
                                .items_center()
                                .flex_none()
                                .max_w_full()
                                .child(control(Control::text(surface, format!("sqlite-browse-filter-summary-{index}"), accesskit::Role::Label, &text)))
                                .child(div().min_w_0().truncate().child(text))
                                .children(filter_removes.next().flatten())
                        }))
                        .when(!state.filters.is_empty(), |summary| summary.child(self.button(ToolbarAction::ClearFilter, p, cx)))
                        .children(state.sorts.iter().enumerate().map(|(index, sort)| {
                            let text = if state.sorts.len() == 1 {
                                tf("Sort by {}", &[&browse_label(&sort.column)])
                            } else {
                                tf("Sort {} · {}", &[&(index + 1), &browse_label(&sort.column)])
                            };
                            let (arrow, direction) = match sort.direction {
                                SortDirection::Ascending => ("↑", t("Sorted ascending")),
                                SortDirection::Descending => ("↓", t("Sorted descending")),
                            };
                            let semantic =
                                Control::text(surface, format!("sqlite-browse-sort-summary-{index}"), accesskit::Role::Label, &text).description(direction);
                            div().relative().flex_none().max_w_full().child(control(semantic)).child(div().truncate().child(format!("{text} {arrow}")))
                        })),
                )
            })
    }

    pub(super) fn browse_column(&self, tab_id: u64, column: &str, state: &TabState, width: f32, p: &Palette, cx: &mut Context<Self>) -> (AnyElement, String) {
        let name = column.to_owned();
        let sorts = &state.browse.sorts;
        let sort = sorts.iter().enumerate().find(|(_, sort)| sort.column == name);
        let available = !self.busy && !self.choosing_file && !self.sqlite_edit_tab_blocked(tab_id) && (sort.is_some() || sorts.len() < MAX_RELATION_SORTS);
        let wire_column = name.clone();
        let mut semantic = Control::new(t("Database Manager"), format!("sqlite-column-{tab_id}-{name}"), accesskit::Role::ColumnHeader, name.clone());
        let label = if let Some((order, sort)) = sort {
            let (arrow, direction) = match sort.direction {
                SortDirection::Ascending => ("↑", t("Ascending")),
                SortDirection::Descending => ("↓", t("Descending")),
            };
            semantic = semantic.description(tf("Sort priority {} · {}", &[&(order + 1), &direction]));
            if sorts.len() == 1 { format!("{name} {arrow}") } else { format!("{name} {arrow}{}", order + 1) }
        } else {
            semantic = semantic.description(t("Sort by this column"));
            name.clone()
        };
        semantic.disabled = !available;
        if available {
            semantic = semantic.on_entity(cx.entity().downgrade(), move |page, window, cx| page.sort_column(tab_id, &wire_column, window, cx));
        }
        let filter = self.sqlite_column_filter_button(tab_id, column, p, cx);
        let debug_column = name.clone();
        let element = div()
            .id(SharedString::from(format!("sqlite-column-{tab_id}-{name}")))
            .debug_selector(move || format!("sqlite-column-{debug_column}"))
            .relative()
            .flex_none()
            .child(control(semantic))
            .child(grid_cell_sized(label.clone(), false, width, p).when(filter.is_some(), |cell| cell.pr(px(grid::FILTER_HEADER_PADDING))))
            .when(available, |el| {
                el.cursor_pointer()
                    .hover(|el| el.bg(c(p.surface_hover)))
                    .on_click(cx.listener(move |page, _, window, cx| page.sort_column(tab_id, &name, window, cx)))
            })
            .children(filter)
            .into_any_element();
        (element, label)
    }
}

pub(super) fn browse_label(value: &str) -> String {
    let mut chars = value.chars();
    let mut label: String =
        chars.by_ref().take(72).map(|ch| if ext_manifest::is_deceptive(ch) || matches!(ch, '\u{2028}' | '\u{2029}') { '�' } else { ch }).collect();
    if chars.next().is_some() {
        label.push('…');
    }
    if label.is_empty() { "\"\"".into() } else { label }
}

fn browse_term(value: &str) -> String {
    let mut chars = value.chars();
    let mut term: String = chars.by_ref().take(72).collect();
    if chars.next().is_some() {
        term.push('…');
    }
    format!("{term:?}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_display_distinguishes_literal_whitespace_and_keeps_metadata_single_line() {
        assert_eq!(browse_label("created\u{202e}at\nlocal"), "created�at�local");
        assert_eq!(browse_label(""), "\"\"");
        assert_eq!(browse_term(" \tquery\n "), r#"" \tquery\n ""#);
        assert_eq!(browse_term(&"é".repeat(73)), format!("\"{}…\"", "é".repeat(72)));
    }
}
