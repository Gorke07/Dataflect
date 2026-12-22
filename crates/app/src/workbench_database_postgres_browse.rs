//! Shared filter and sort pickers, and server Data tab controls.

use database::{Preview, SqlDialect, SqlParameter};
use gpui::EntityId;

use super::{
    driver::{BrowseFilter, BrowseRequest, BrowseSort},
    workspace::display_text,
    *,
};
use crate::picker::InputKind;
use crate::workbench::database_glue::{related_record::quote_identifier, sql_parameters::Bindings};

const MAX_FILTERS: usize = 5;
const MAX_SORTS: usize = 5;
const MAX_PAGE: usize = 1_000_000;
const MAX_FILTER_BYTES: usize = 256;
pub(in crate::workbench::database_glue) const MAX_COLUMNS: usize = 32;

#[derive(Clone, Copy)]
pub(super) struct Target {
    pub(super) identity: EntityId,
    pub(super) tab_id: u64,
}

pub(super) struct State {
    pub(super) request: BrowseRequest,
    buttons: [FocusHandle; Toolbar::Refresh as usize + 1],
    columns: [FocusHandle; MAX_COLUMNS],
    filter_columns: [FocusHandle; MAX_COLUMNS],
}

impl State {
    pub(super) fn new(cx: &mut Context<DatabasePage>) -> Self {
        Self {
            request: BrowseRequest::default(),
            buttons: std::array::from_fn(|_| cx.focus_handle()),
            columns: std::array::from_fn(|_| cx.focus_handle()),
            filter_columns: std::array::from_fn(|_| cx.focus_handle()),
        }
    }
}

#[derive(Clone, Copy)]
enum Toolbar {
    Previous,
    Next,
    Search,
    Columns,
    Filter,
    Sort,
    Refresh,
}

impl Toolbar {
    /// The button's id and label; on a MongoDB grid (`document`) the search box is a JSON filter.
    fn label(self, document: bool) -> (&'static str, &'static str) {
        match self {
            Self::Previous => ("postgres-page-previous", t("Previous page")),
            Self::Next => ("postgres-page-next", t("Next page")),
            Self::Search if document => ("postgres-browse-search", t("JSON filter…")),
            Self::Search => ("postgres-browse-search", t("Search rows…")),
            Self::Columns => ("postgres-browse-columns", t("Columns…")),
            Self::Filter => ("postgres-browse-filter", t("Filter…")),
            Self::Sort => ("postgres-browse-sort", t("Sort…")),
            Self::Refresh => ("postgres-browse-refresh", t("Refresh data")),
        }
    }
}

#[derive(Clone)]
struct BrowseIntent {
    target: BrowseTarget,
    applied: BrowseRequest,
    focus: FocusHandle,
}

#[derive(Clone, Copy)]
enum BrowseTarget {
    Server(Target),
    Sqlite(u64),
}

impl BrowseTarget {
    fn picker(self, page: &DatabasePage) -> &Option<browse::InlinePicker> {
        match self {
            Self::Server(_) => &page.postgres.picker,
            Self::Sqlite(_) => &page.inline_picker,
        }
    }

    fn picker_mut(self, page: &mut DatabasePage) -> &mut Option<browse::InlinePicker> {
        match self {
            Self::Server(_) => &mut page.postgres.picker,
            Self::Sqlite(_) => &mut page.inline_picker,
        }
    }
}

impl BrowseIntent {
    fn preview<'a>(&self, page: &'a DatabasePage, cx: &App) -> Option<&'a Preview> {
        match self.target {
            BrowseTarget::Server(target) => {
                let (current, preview) = page.ready_browse(target, cx)?;
                (current == &self.applied).then_some(preview)
            }
            BrowseTarget::Sqlite(tab_id) => {
                let (current, preview) = page.ready_sqlite_browse(tab_id, cx)?;
                (sqlite_rules(current) == self.applied).then_some(preview)
            }
        }
    }

    fn submit(&self, page: &mut DatabasePage, request: BrowseRequest, window: &mut Window, cx: &mut Context<DatabasePage>) {
        if request != self.applied && self.preview(page, cx).is_some() {
            match self.target {
                BrowseTarget::Server(target) => page.request_postgres_browse(target.identity, target.tab_id, request, window, cx),
                BrowseTarget::Sqlite(tab_id) => page.browse(tab_id, sqlite_request(request), window, cx),
            }
        }
    }
}

/// The grid rules a server engine offers. Redis's key values have none. MongoDB's search box holds a JSON filter
/// document and its columns sort, but a column filter (`contains`) has no meaning for documents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rules {
    search: bool,
    sort: bool,
    filter: bool,
}

fn rules_for(engine: Engine) -> Rules {
    if engine.is_key_value() {
        Rules { search: false, sort: false, filter: false }
    } else if engine.is_document() {
        Rules { search: true, sort: true, filter: false }
    } else {
        Rules { search: true, sort: true, filter: true }
    }
}

/// The last page the companion reads for `request`: Redis reads only so many pages of a value; MongoDB skips at most
/// `mongodb::SKIP_LAST_PAGE` pages of a sorted grid, a view or a time series collection, and pages a collection by its
/// `_id` cursor without a limit.
fn last_page(engine: Engine, request: &BrowseRequest) -> usize {
    if engine.is_key_value() {
        driver::redis::LAST_PAGE
    } else if engine.is_document() && (!request.sorts.is_empty() || request.time_order.is_none()) {
        driver::mongodb::SKIP_LAST_PAGE
    } else {
        MAX_PAGE
    }
}

pub(super) fn toolbar(
    target: Target,
    engine: Engine,
    state: &State,
    preview: &Preview,
    available: bool,
    p: &Palette,
    cx: &mut Context<DatabasePage>,
) -> impl IntoElement {
    let request = &state.request;
    // A Redis key's value is read page by page as the server holds it: it cannot be searched, sorted or filtered there,
    // and the companion reads only so many pages of it. MongoDB filters with a JSON document and sorts, nothing more.
    let rules = rules_for(engine);
    let last_page = last_page(engine, request);
    let page = tf("Page {}", &[&(request.page + 1)]);
    let toolbar = div().id("postgres-browse-toolbar").flex().flex_col().flex_none().gap(px(4.)).px(px(8.)).py(px(2.)).border_b_1().border_color(c(p.border));
    let document = engine.is_document();
    let mut button = |action, enabled| browse_button(target, document, state, action, available && enabled, p, cx).into_any_element();
    toolbar
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(5.))
                .child(button(Toolbar::Refresh, true))
                .child(div().flex_1())
                .child(button(Toolbar::Previous, request.page > 0))
                .child(
                    div()
                        .relative()
                        .text_color(c(p.text_muted))
                        .child(control(Control::text(t("Database Manager"), "postgres-browse-page", accesskit::Role::Status, &page)))
                        .child(page),
                )
                .child(button(Toolbar::Next, preview.more_rows && request.page < last_page))
                .when(rules.search, |bar| bar.child(button(Toolbar::Search, !preview.columns.is_empty() || request.search.is_some())))
                .child(button(Toolbar::Columns, preview.columns.len() > 1))
                .when(rules.sort, |bar| bar.child(button(Toolbar::Sort, !preview.columns.is_empty() || !request.sorts.is_empty())))
                .when(rules.filter, |bar| bar.child(button(Toolbar::Filter, !preview.columns.is_empty() || !request.filters.is_empty()))),
        )
        .when(request.search.is_some() || !request.filters.is_empty() || !request.sorts.is_empty(), |bar| {
            let mut remove = |kind: &str, index: usize, label: &str, rule: Option<usize>| {
                let remove = move |page: &mut DatabasePage, window: &mut Window, cx: &mut Context<DatabasePage>| {
                    page.remove_server_browse_rule(target, rule, window, cx);
                };
                available.then(|| remove_rule_button(format!("postgres-browse-{kind}-remove-{index}"), label, p, cx, remove))
            };
            let search = request.search.as_deref().map(|term| {
                let (label, clear) =
                    if engine.is_document() { (filter_document_label(term), t("Clear JSON filter")) } else { (search_label(term), t("Clear search")) };
                let button = remove("search", 0, clear, None);
                summary("search", 0, label).items_center().children(button)
            });
            let filters: Vec<_> = request
                .filters
                .iter()
                .enumerate()
                .map(|(index, filter)| {
                    let label = filter_label(filter);
                    let button = remove("filter", index, &tf("Remove filter {}", &[&label]), Some(index));
                    summary("filter", index, label).items_center().children(button)
                })
                .collect();
            let clear = (available && request.filters.len() > 1).then(|| {
                remove_rule_button("postgres-browse-clear-filters".into(), t("Clear all filters"), p, cx, move |page, window, cx| {
                    page.clear_server_browse_filters(target, window, cx);
                })
            });
            let sorts = request.sorts.iter().enumerate().map(|(index, sort)| {
                let label = tf("Sort {} · {}", &[&(index + 1), &sort_label(sort)]);
                summary("sort", index, label)
            });
            bar.child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(8.))
                    .text_color(c(p.text_muted))
                    .children(search)
                    .children(filters)
                    .children(clear)
                    .children(sorts),
            )
        })
}

fn summary(kind: &'static str, index: usize, text: String) -> gpui::Div {
    div()
        .relative()
        .flex()
        .flex_none()
        .max_w_full()
        .child(control(Control::text(t("Database Manager"), format!("postgres-browse-{kind}-summary-{index}"), accesskit::Role::Label, &text)))
        .child(div().min_w_0().truncate().child(text))
}

/// The × beside a search or filter chip, or the Clear all filters link. Keyboard users reach the same commands from
/// the filter picker (a blank value removes a filter) and the Database: Clear Filters command.
pub(in crate::workbench::database_glue) fn remove_rule_button(
    id: String,
    label: &str,
    p: &Palette,
    cx: &mut Context<DatabasePage>,
    remove: impl Fn(&mut DatabasePage, &mut Window, &mut Context<DatabasePage>) + Clone + 'static,
) -> AnyElement {
    let whole_link = id.ends_with("clear-filters");
    let semantic = Control::new(t("Database Manager"), id.clone(), accesskit::Role::Button, label).on_entity(cx.entity().downgrade(), remove.clone());
    let tooltip = label.to_owned();
    let debug_id = id.clone();
    div()
        .id(gpui::SharedString::from(id))
        .debug_selector(move || debug_id.clone())
        .relative()
        .flex_none()
        .px(px(4.))
        .rounded(px(theme::radius::SM))
        .cursor_pointer()
        .text_color(c(p.text_muted))
        .hover(|button| button.bg(c(p.surface_hover)).text_color(c(p.text)))
        .child(control(semantic))
        .child(if whole_link { tooltip.clone() } else { "×".to_owned() })
        .when(!whole_link, |button| button.tooltip(move |_, cx| cx.new(|_| Tooltip(tooltip.clone().into())).into()))
        .on_click(cx.listener(move |page, _: &gpui::ClickEvent, window, cx| {
            cx.stop_propagation();
            remove(page, window, cx);
        }))
        .into_any_element()
}

fn browse_button(
    target: Target,
    document: bool,
    state: &State,
    action: Toolbar,
    enabled: bool,
    p: &Palette,
    cx: &mut Context<DatabasePage>,
) -> impl IntoElement {
    let (id, label) = action.label(document);
    let glyph = match action {
        Toolbar::Refresh => "refresh-cw",
        Toolbar::Previous => "arrow-left",
        Toolbar::Next => "arrow-right",
        Toolbar::Search => "search",
        Toolbar::Columns => "sliders",
        Toolbar::Sort => "arrow-down",
        Toolbar::Filter => "list-filter",
    };
    let focus = &state.buttons[action as usize];
    let intent = BrowseIntent { target: BrowseTarget::Server(target), applied: state.request.clone(), focus: focus.clone() };
    let activate = move |page: &mut DatabasePage, window: &mut Window, cx: &mut Context<DatabasePage>| {
        page.activate_browse(intent.clone(), action, window, cx);
    };
    let mut semantic = Control::new(t("Database Manager"), id, accesskit::Role::Button, label).focus(focus.clone());
    semantic.disabled = !enabled;
    if enabled {
        semantic = semantic.on_entity(cx.entity().downgrade(), activate.clone());
    }
    div()
        .id(id)
        .debug_selector(move || id.into())
        .relative()
        .track_focus(&focus.clone().tab_stop(enabled))
        .h(px(26.))
        .w(px(26.))
        .justify_center()
        .flex()
        .flex_none()
        .items_center()
        .border_1()
        .border_color(c(p.border))
        .rounded(px(theme::radius::SM))
        .focus(|button| button.border_color(c(p.accent)))
        .child(control(semantic))
        .child(ui::icon(glyph, 14., if enabled { p.text } else { p.text_muted }))
        .tooltip(move |_, cx| cx.new(|_| Tooltip(label.into())).into())
        .when_else(
            enabled,
            |button| {
                let click = activate.clone();
                button
                    .cursor_pointer()
                    .hover(|button| button.bg(c(p.surface_hover)))
                    .on_click(cx.listener(move |page, event: &gpui::ClickEvent, window, cx| {
                        if !event.is_keyboard() {
                            click(page, window, cx);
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

pub(super) fn header(
    target: Target,
    engine: Engine,
    state: &State,
    column: (usize, &str, f32),
    available: bool,
    p: &Palette,
    cx: &mut Context<DatabasePage>,
) -> (AnyElement, String) {
    let (index, name, width) = column;
    let safe_name = display_text(name);
    let Some(focus) = state.columns.get(index) else {
        return (grid_cell_sized(safe_name.clone(), false, width, p).into_any_element(), safe_name);
    };
    let sort = state.request.sorts.iter().enumerate().find(|(_, sort)| sort.column == name);
    let enabled = available && (sort.is_some() || state.request.sorts.len() < MAX_SORTS);
    let key = format!("postgres-browse-column-{index}");
    // A hypertable opened without sorts is read newest first by its time column; a MongoDB collection in ascending
    // `_id` order.
    let newest = sort.is_none() && state.request.time_column() == Some(name);
    let ascending = engine.is_document();
    let title = sort.map_or_else(
        || if newest { format!("{safe_name} {}", if ascending { "↑" } else { "↓" }) } else { safe_name.clone() },
        |(order, sort)| {
            let arrow = if sort.descending { "↓" } else { "↑" };
            if state.request.sorts.len() == 1 { format!("{safe_name} {arrow}") } else { format!("{safe_name} {arrow}{}", order + 1) }
        },
    );
    let description = sort.map_or_else(
        || {
            match (newest, ascending) {
                (true, true) => t("Ascending · Sort by column"),
                (true, false) => t("Newest first · Sort by column"),
                (false, _) => t("Sort by column"),
            }
            .to_owned()
        },
        |(order, sort)| tf("Sort priority {} · {}", &[&(order + 1), &direction_label(sort.descending)]),
    );
    let intent = BrowseIntent { target: BrowseTarget::Server(target), applied: state.request.clone(), focus: focus.clone() };
    let filter_key = format!("postgres-filter-column-{index}");
    let filter = if available && rules_for(engine).filter {
        let filter_intent = BrowseIntent { focus: state.filter_columns[index].clone(), ..intent.clone() };
        column_filter_button(&filter_key, name, filter_intent, p, cx)
    } else {
        None
    };
    let name = name.to_owned();
    let activate = move |page: &mut DatabasePage, window: &mut Window, cx: &mut Context<DatabasePage>| {
        if page.postgres.picker.is_some() || !intent.preview(page, cx).is_some_and(|preview| preview.columns.get(index) == Some(&name)) {
            return;
        }
        let mut request = intent.applied.clone();
        if cycle_primary(&mut request.sorts, &name) {
            request.page = 0;
            window.focus(&intent.focus);
            intent.submit(page, request, window, cx);
        }
    };
    let mut semantic = Control::new(t("Database Manager"), key.clone(), accesskit::Role::ColumnHeader, safe_name).description(description).focus(focus.clone());
    semantic.disabled = !enabled;
    if enabled {
        semantic = semantic.on_entity(cx.entity().downgrade(), activate.clone());
    }
    let element = div()
        .id(gpui::SharedString::from(key.clone()))
        .debug_selector(move || key.clone())
        .relative()
        .track_focus(&focus.clone().tab_stop(enabled))
        .flex_none()
        .focus(|header| header.bg(c(p.surface_active)))
        .child(control(semantic))
        .child(grid_cell_sized(title.clone(), false, width, p).when(filter.is_some(), |cell| cell.pr(px(grid::FILTER_HEADER_PADDING))))
        .when(enabled, |header| {
            let click = activate.clone();
            header
                .cursor_pointer()
                .hover(|header| header.bg(c(p.surface_hover)))
                .on_click(cx.listener(move |page, event: &gpui::ClickEvent, window, cx| {
                    if !event.is_keyboard() {
                        click(page, window, cx);
                    }
                }))
                .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                    if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                        cx.stop_propagation();
                        activate(page, window, cx);
                    }
                }))
        })
        .children(filter)
        .into_any_element();
    (element, title)
}

fn column_filter_button(key: &str, column: &str, intent: BrowseIntent, p: &Palette, cx: &mut Context<DatabasePage>) -> Option<AnyElement> {
    let index = intent.applied.filters.iter().position(|filter| filter.column == column);
    if index.is_none() && intent.applied.filters.len() >= MAX_FILTERS {
        return None;
    }
    let title = tf("Filter {}…", &[&display_text(column)]);
    let key = key.to_owned();
    let column = column.to_owned();
    let focus = intent.focus.clone();
    let activate = move |page: &mut DatabasePage, window: &mut Window, cx: &mut Context<DatabasePage>| {
        if intent.target.picker(page).is_none() && intent.preview(page, cx).is_some_and(|preview| preview.columns.contains(&column)) {
            page.edit_browse_filter(intent.clone(), column.clone(), index, true, window, cx);
        }
    };
    let semantic = Control::new(t("Database Manager"), key.clone(), accesskit::Role::Button, title.clone())
        .focus(focus.clone())
        .on_entity(cx.entity().downgrade(), activate.clone());
    let click = activate.clone();
    Some(
        div()
            .id(gpui::SharedString::from(key.clone()))
            .debug_selector(move || key.clone())
            .absolute()
            .top(px(1.))
            .right(px(10.))
            .w(px(24.))
            .h(px(super::ROW_HEIGHT - 2.))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(theme::radius::SM))
            .cursor_pointer()
            .track_focus(&focus.tab_stop(true))
            .focus(|button| button.bg(c(p.surface_active)).border_1().border_color(c(p.accent)))
            .hover(|button| button.bg(c(p.surface_active)))
            .child(control(semantic))
            .child(icon("list-filter", 13., if index.is_some() { p.accent } else { p.text_muted }))
            .tooltip(move |_, cx| cx.new(|_| Tooltip(title.clone().into())).into())
            .on_click(cx.listener(move |page, event: &gpui::ClickEvent, window, cx| {
                cx.stop_propagation();
                if !event.is_keyboard() {
                    click(page, window, cx);
                }
            }))
            .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    cx.stop_propagation();
                    activate(page, window, cx);
                }
            }))
            .into_any_element(),
    )
}

fn cycle_primary(sorts: &mut Vec<BrowseSort>, column: &str) -> bool {
    match sorts.iter().position(|sort| sort.column == column) {
        Some(0) if sorts[0].descending => {
            sorts.remove(0);
        }
        Some(0) => sorts[0].descending = true,
        Some(index) => {
            let sort = sorts.remove(index);
            sorts.insert(0, sort);
        }
        None if sorts.len() < MAX_SORTS => sorts.insert(0, BrowseSort { column: column.into(), descending: false }),
        None => return false,
    }
    true
}

#[derive(Clone, Copy)]
pub(in crate::workbench::database_glue) enum Edit {
    Filter,
    Sort,
}

enum DraftChoice {
    Add,
    Edit(usize),
    Clear,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ColumnEdit {
    Visibility,
    Select,
}

impl DatabasePage {
    pub(in crate::workbench::database_glue) fn sqlite_column_filter_button(
        &self,
        tab_id: u64,
        column: &str,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (request, preview) = self.ready_sqlite_browse(tab_id, cx)?;
        let index = preview.columns.iter().position(|name| name == column)?;
        let focus = self.column_filter_focus.get(index)?.clone();
        let intent = BrowseIntent { target: BrowseTarget::Sqlite(tab_id), applied: sqlite_rules(request), focus };
        column_filter_button(&format!("sqlite-filter-column-{column}"), column, intent, p, cx)
    }

    pub(in crate::workbench::database_glue) fn render_column_filter(&self, picker: Option<&browse::InlinePicker>, p: &Palette) -> Option<gpui::Div> {
        let picker = picker.filter(|picker| Some(picker.picker.entity_id()) == self.column_filter_picker)?;
        Some(
            div()
                .debug_selector(|| "database-column-filter".into())
                .flex_none()
                .p(px(6.))
                .border_b_1()
                .border_color(c(p.border))
                .bg(c(p.surface))
                .child(div().w_full().max_w(px(440.)).child(picker.picker.clone())),
        )
    }

    pub(in crate::workbench::database_glue) fn pick_sqlite_browse_rule(&mut self, edit: Edit, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(intent) = self.sqlite_browse_intent(window, cx) {
            self.choose_browse_rule(intent, edit, window, cx);
        }
    }

    pub(in crate::workbench::database_glue) fn pick_sqlite_browse_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(intent) = self.sqlite_browse_intent(window, cx) {
            self.edit_browse_search(intent, window, cx);
        }
    }

    pub(in crate::workbench::database_glue) fn pick_sqlite_browse_columns(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(intent) = self.sqlite_browse_intent(window, cx) {
            self.edit_browse_columns(intent, ColumnEdit::Visibility, window, cx);
        }
    }

    pub(in crate::workbench::database_glue) fn pick_sqlite_select_columns(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(intent) = self.sqlite_browse_intent(window, cx) {
            self.edit_browse_columns(intent, ColumnEdit::Select, window, cx);
        }
    }

    fn sqlite_browse_intent(&self, window: &Window, cx: &App) -> Option<BrowseIntent> {
        let tab_id = self.tabs.active().filter(|_| self.inline_picker.is_none())?.id;
        let (request, _) = self.ready_sqlite_browse(tab_id, cx)?;
        let focus = window.focused(cx).unwrap_or_else(|| self.tab_focus.clone());
        Some(BrowseIntent { target: BrowseTarget::Sqlite(tab_id), applied: sqlite_rules(request), focus })
    }

    pub(super) fn open_server_select(&mut self, owner: (EntityId, u64), window: &mut Window, cx: &mut Context<Self>) {
        let target = Target { identity: owner.0, tab_id: owner.1 };
        let Some((request, _)) = self.ready_browse(target, cx) else { return };
        let intent = BrowseIntent {
            target: BrowseTarget::Server(target),
            applied: request.clone(),
            focus: self.toolbar_focus[ToolbarAction::ExportRemote as usize].clone(),
        };
        self.edit_browse_columns(intent, ColumnEdit::Select, window, cx);
    }

    fn ready_browse(&self, target: Target, cx: &App) -> Option<(&BrowseRequest, &Preview)> {
        if self.choosing_file || self.postgres.running() || !cx.global::<Settings>().database_enabled {
            return None;
        }
        self.postgres.session.as_ref().filter(|session| !session.data.edit.has_pending())?;
        self.active_postgres_browse(target.identity, target.tab_id)
    }

    fn activate_browse(&mut self, intent: BrowseIntent, action: Toolbar, window: &mut Window, cx: &mut Context<Self>) {
        if self.postgres.picker.is_some() {
            return;
        }
        let Some(preview) = intent.preview(self, cx) else { return };
        // A Redis key's value has no rules and only so many pages, and a MongoDB grid has no column filters (`toolbar`);
        // shortcuts must not reach them either.
        let server_engine = match intent.target {
            BrowseTarget::Server(_) => self.postgres.session.as_ref().map(|session| session.endpoint.engine),
            BrowseTarget::Sqlite(_) => None,
        };
        let rules = server_engine.map_or(Rules { search: true, sort: true, filter: true }, rules_for);
        let document = server_engine.is_some_and(Engine::is_document);
        let last_page = server_engine.map_or(MAX_PAGE, |engine| last_page(engine, &intent.applied));
        match action {
            Toolbar::Previous if intent.applied.page > 0 => {
                let request = intent.applied.previous_page();
                intent.submit(self, request, window, cx);
            }
            Toolbar::Next if preview.more_rows && intent.applied.page < last_page => {
                let request = intent.applied.next_page();
                intent.submit(self, request, window, cx);
            }
            Toolbar::Filter if rules.filter => self.choose_browse_rule(intent, Edit::Filter, window, cx),
            Toolbar::Search if rules.search && document => self.edit_document_filter(intent, window, cx),
            Toolbar::Search if rules.search => self.edit_browse_search(intent, window, cx),
            Toolbar::Columns => self.edit_browse_columns(intent, ColumnEdit::Visibility, window, cx),
            Toolbar::Sort if rules.sort => self.choose_browse_rule(intent, Edit::Sort, window, cx),
            Toolbar::Refresh => {
                if let BrowseTarget::Server(target) = intent.target {
                    self.request_postgres_browse(target.identity, target.tab_id, intent.applied, window, cx);
                }
            }
            _ => {}
        }
    }

    fn choose_browse_rule(&mut self, intent: BrowseIntent, edit: Edit, window: &mut Window, cx: &mut Context<Self>) {
        let Some(preview) = intent.preview(self, cx) else { return };
        let (title, add_label, clear_label, labels) = match edit {
            Edit::Filter => (t("Filter rows"), t("Add filter…"), t("Clear all filters"), intent.applied.filters.iter().map(filter_label).collect::<Vec<_>>()),
            Edit::Sort => (t("Sort rows"), t("Add sort column…"), t("Clear all sorting"), intent.applied.sorts.iter().map(sort_label).collect::<Vec<_>>()),
        };
        if labels.is_empty() {
            self.choose_browse_column(intent, edit, window, cx);
            return;
        }
        let can_add = match edit {
            Edit::Filter => labels.len() < MAX_FILTERS && !preview.columns.is_empty(),
            Edit::Sort => labels.len() < MAX_SORTS && preview.columns.iter().any(|column| !intent.applied.sorts.iter().any(|sort| &sort.column == column)),
        };
        let mut choices = Vec::new();
        if can_add {
            choices.push((DraftChoice::Add, pick_item(add_label, None)));
        }
        choices.extend(labels.iter().enumerate().map(|(index, label)| (DraftChoice::Edit(index), pick_item(label, None))));
        choices.push((DraftChoice::Clear, pick_item(clear_label, None)));
        let items = choices.iter().map(|(_, item)| item.clone()).collect();
        let picker = cx.new(|cx| {
            let picker = Picker::new(vec![Source::List { prefix: "", items }], title, "", None, cx);
            if matches!(edit, Edit::Filter) { picker.with_message(t("Rows must match every filter.")) } else { picker }
        });
        self.browse_picker(
            picker,
            intent,
            move |page, intent, pick, _, window, cx| {
                let Pick::Item { source: 0, index } = pick else { return };
                let Some((choice, _)) = choices.get(index) else { return };
                page.dismiss_browse_picker(intent, window);
                match choice {
                    DraftChoice::Add => page.choose_browse_column(intent.clone(), edit, window, cx),
                    DraftChoice::Edit(index) => match edit {
                        Edit::Filter => {
                            let filter = &intent.applied.filters[*index];
                            page.edit_browse_filter(intent.clone(), filter.column.clone(), Some(*index), false, window, cx);
                        }
                        Edit::Sort => {
                            let sort = &intent.applied.sorts[*index];
                            page.edit_browse_sort(intent.clone(), sort.column.clone(), Some(*index), window, cx);
                        }
                    },
                    DraftChoice::Clear => {
                        let mut request = intent.applied.clone();
                        request.page = 0;
                        match edit {
                            Edit::Filter => request.filters.clear(),
                            Edit::Sort => request.sorts.clear(),
                        }
                        intent.submit(page, request, window, cx);
                    }
                }
            },
            window,
            cx,
        );
    }

    fn choose_browse_column(&mut self, intent: BrowseIntent, edit: Edit, window: &mut Window, cx: &mut Context<Self>) {
        let Some(preview) = intent.preview(self, cx) else { return };
        let columns: Vec<_> = preview
            .columns
            .iter()
            .filter(|column| matches!(edit, Edit::Filter) || !intent.applied.sorts.iter().any(|sort| &sort.column == *column))
            .cloned()
            .collect();
        if columns.is_empty() {
            return;
        }
        let title = match edit {
            Edit::Filter => t("Choose a filter column"),
            Edit::Sort => t("Choose a sort column"),
        };
        let items = columns.iter().map(|column| pick_item(&display_text(column), None)).collect();
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], title, "", None, cx));
        self.browse_picker(
            picker,
            intent,
            move |page, intent, pick, _, window, cx| {
                let Pick::Item { source: 0, index } = pick else { return };
                let Some(column) = columns.get(index) else { return };
                page.dismiss_browse_picker(intent, window);
                match edit {
                    Edit::Filter => page.edit_browse_filter(intent.clone(), column.clone(), None, false, window, cx),
                    Edit::Sort => page.edit_browse_sort(intent.clone(), column.clone(), None, window, cx),
                }
            },
            window,
            cx,
        );
    }

    fn edit_browse_columns(&mut self, intent: BrowseIntent, edit: ColumnEdit, window: &mut Window, cx: &mut Context<Self>) {
        let Some(preview) = intent.preview(self, cx) else { return };
        if edit == ColumnEdit::Select && intent.applied.search.is_some() && preview.hidden_columns > 0 {
            match intent.target {
                BrowseTarget::Sqlite(_) => self.info = Some(t("Clear the row search to build a SELECT for this wide relation.").into()),
                BrowseTarget::Server(_) => self.postgres.notice = Some(Notice::BuildSelectRequiresVisibleSearchColumns),
            }
            cx.notify();
            return;
        }
        let columns = preview.columns.clone();
        if columns.is_empty() || edit == ColumnEdit::Visibility && columns.len() < 2 {
            return;
        }
        let settings = match intent.target {
            BrowseTarget::Sqlite(id) => self.tabs.active().filter(|tab| tab.id == id).map(|tab| &tab.state.table_column_widths),
            BrowseTarget::Server(_) => self.postgres.session.as_ref().map(|session| &session.data.data_widths),
        };
        let Some(settings) = settings else { return };
        let visible = settings.visible(&columns);
        let items = columns.iter().map(|name| PickItem { label: display_text(name).into(), detail: None, keys: None }).collect();
        let (title, message) = match edit {
            ColumnEdit::Visibility => (t("Visible columns"), t("Choose columns to show in the grid. Leave at least one selected.")),
            ColumnEdit::Select => {
                (t("Columns for the SQL query"), t("Opens a SQL tab that selects these columns with the current search, filters and sorting."))
            }
        };
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], title, "", None, cx).with_many_selection(visible).with_message(message));
        self.open_browse_picker(
            picker,
            intent,
            move |page, intent, event, _, window, cx| {
                let PickerEvent::ConfirmMany(visible) = event else { return };
                if visible.is_empty() || intent.preview(page, cx).is_none_or(|preview| preview.columns != columns) {
                    return;
                }
                if edit == ColumnEdit::Select {
                    page.dismiss_browse_picker(intent, window);
                    page.preview_built_select(intent, &columns, visible, window, cx);
                    return;
                }
                match intent.target {
                    BrowseTarget::Sqlite(id) => {
                        let Some(tab) = page.tabs.get_mut(id) else { return };
                        tab.state.table_column_widths.set_visible(&columns, visible);
                        if let Some(output) = &mut tab.state.output
                            && output.cell.is_some_and(|cell| !visible.contains(&cell.column))
                        {
                            output.cell = None;
                            output.inspector_open = false;
                        }
                    }
                    BrowseTarget::Server(_) => {
                        let Some(session) = page.postgres.session.as_mut() else { return };
                        session.data.data_widths.set_visible(&columns, visible);
                    }
                }
                page.dismiss_browse_picker(intent, window);
            },
            window,
            cx,
        );
    }

    fn preview_built_select(&mut self, intent: &BrowseIntent, columns: &[String], visible: &[usize], window: &mut Window, cx: &mut Context<Self>) {
        match intent.target {
            BrowseTarget::Sqlite(id) => {
                let Some(tab) = self.tabs.active().filter(|tab| tab.id == id && self.tabs.can_open_sql()) else { return };
                let TabKind::Data(relation) = &tab.kind else { return };
                let Some((sql, bindings)) = select_draft(SqlDialect::Sqlite, "main", &relation.name, columns, visible, &intent.applied) else { return };
                self.run_sqlite_bound_query(&sql, bindings, window, cx);
            }
            BrowseTarget::Server(target) => {
                let Some(session) = self.postgres.session.as_ref().filter(|session| session.can_open_sql()) else { return };
                let Some(relation) = &session.data.selected else { return };
                let dialect = match session.endpoint.engine {
                    // CockroachDB reads PostgreSQL SQL.
                    Engine::Postgres | Engine::Cockroach => SqlDialect::Postgres,
                    Engine::Mysql => SqlDialect::Mysql,
                    // Not offered for these (`pick_postgres_data_action`). MySQL's draft would not run on ClickHouse:
                    // `CAST(NULL AS CHAR)` throws there, so a search over a Nullable column would fail. DuckDB's draft
                    // was never verified against its casts and collations, so it is not offered either.
                    Engine::SqlServer | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => return,
                };
                let Some((sql, bindings)) = select_draft(dialect, &relation.schema, &relation.name, columns, visible, &intent.applied) else { return };
                self.new_postgres_sql(target.identity, window, cx);
                let Some(session) = self.postgres.session.as_ref().filter(|session| session.sql_active()) else { return };
                session.sql.field.update(cx, |field, cx| field.set_text_at_end(&sql, cx));
                self.execute_postgres_sql_with_bindings(workspace::sql::SqlMode::Run, (!bindings.names.is_empty()).then_some(bindings), window, cx);
            }
        }
    }

    fn edit_browse_search(&mut self, intent: BrowseIntent, window: &mut Window, cx: &mut Context<Self>) {
        let value = intent.applied.search.as_deref().unwrap_or_default();
        let picker = cx.new(|cx| {
            Picker::new(vec![Source::Input { verb: t("Apply search"), kind: InputKind::Text }], t("Search rows…"), value, None, cx)
                .with_message(t("Enter up to 256 bytes of text to match across searchable columns. Leave blank to clear the search."))
        });
        self.browse_picker(
            picker,
            intent,
            |page, intent, pick, picker, window, cx| {
                if pick != Pick::Input {
                    return;
                }
                let value = picker.read(cx).query();
                if let Some(problem) = rejected_filter_text(value) {
                    picker.update(cx, |picker, cx| picker.set_message(problem, cx));
                    return;
                }
                let search = (!value.is_empty()).then(|| value.to_owned());
                page.dismiss_browse_picker(intent, window);
                if search != intent.applied.search {
                    intent.submit(page, BrowseRequest { page: 0, search, ..intent.applied.clone() }, window, cx);
                }
            },
            window,
            cx,
        );
    }

    /// MongoDB's search box: a filter document in Extended JSON, which the companion parses and checks again.
    fn edit_document_filter(&mut self, intent: BrowseIntent, window: &mut Window, cx: &mut Context<Self>) {
        let value = intent.applied.search.as_deref().unwrap_or_default();
        let picker = cx.new(|cx| {
            Picker::new(vec![Source::Input { verb: t("Apply JSON filter"), kind: InputKind::Text }], t("Filter documents…"), value, None, cx).with_message(t(
                "Enter a filter document in Extended JSON, such as {\"age\": {\"$gte\": 30}}. Only reading operators run. Leave blank to clear the filter.",
            ))
        });
        self.browse_picker(
            picker,
            intent,
            |page, intent, pick, picker, window, cx| {
                if pick != Pick::Input {
                    return;
                }
                let value = picker.read(cx).query().trim();
                if let Some(problem) = driver::mongodb::rejected_filter_document(value) {
                    picker.update(cx, |picker, cx| picker.set_message(problem, cx));
                    return;
                }
                let search = (!value.is_empty()).then(|| value.to_owned());
                page.dismiss_browse_picker(intent, window);
                if search != intent.applied.search {
                    intent.submit(page, BrowseRequest { page: 0, search, cursors: Vec::new(), time_order: None, ..intent.applied.clone() }, window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn edit_browse_filter(&mut self, intent: BrowseIntent, column: String, index: Option<usize>, inline: bool, window: &mut Window, cx: &mut Context<Self>) {
        let value = index.map_or("", |index| intent.applied.filters[index].value.as_str());
        let title = tf("Filter {}…", &[&display_text(&column)]);
        let message = if index.is_some() {
            t("Enter up to 256 bytes of text to match. Leave blank to remove this filter.")
        } else {
            t("Enter up to 256 bytes of text to match anywhere in the column.")
        };
        let picker =
            cx.new(|cx| Picker::new(vec![Source::Input { verb: t("Apply filter"), kind: InputKind::Text }], &title, value, None, cx).with_message(message));
        if inline {
            self.column_filter_picker = Some(picker.entity_id());
        }
        self.browse_picker(
            picker,
            intent,
            move |page, intent, pick, picker, window, cx| {
                if pick != Pick::Input {
                    return;
                }
                let value = picker.read(cx).query();
                if let Some(problem) = rejected_filter_text(value) {
                    picker.update(cx, |picker, cx| picker.set_message(problem, cx));
                    return;
                }
                let mut request = intent.applied.clone();
                if value.is_empty() {
                    if let Some(index) = index {
                        request.filters.remove(index);
                    }
                } else if let Some(index) = index {
                    request.filters[index].value = value.into();
                } else if request.filters.len() < MAX_FILTERS {
                    request.filters.push(BrowseFilter { column: column.clone(), value: value.into() });
                }
                page.dismiss_browse_picker(intent, window);
                if request.filters != intent.applied.filters {
                    request.page = 0;
                    intent.submit(page, request, window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn edit_browse_sort(&mut self, intent: BrowseIntent, column: String, index: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        #[derive(Clone, Copy)]
        enum OptionKind {
            Ascending,
            Descending,
            Earlier,
            Later,
            Remove,
        }
        let sorts = &intent.applied.sorts;
        let mut choices = vec![(OptionKind::Ascending, t("Ascending")), (OptionKind::Descending, t("Descending"))];
        if let Some(index) = index {
            if index > 0 {
                choices.push((OptionKind::Earlier, t("Move earlier")));
            }
            if index + 1 < sorts.len() {
                choices.push((OptionKind::Later, t("Move later")));
            }
            choices.push((OptionKind::Remove, t("Remove sort column")));
        }
        let title = tf("Sort {}…", &[&display_text(&column)]);
        let initial = index.map(|index| Pick::Item { source: 0, index: usize::from(sorts[index].descending) });
        let items = choices.iter().map(|(_, label)| pick_item(label, None)).collect();
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], &title, "", initial, cx));
        self.browse_picker(
            picker,
            intent,
            move |page, intent, pick, _, window, cx| {
                let Pick::Item { source: 0, index: chosen } = pick else { return };
                let Some((choice, _)) = choices.get(chosen) else { return };
                let mut request = intent.applied.clone();
                match (index, choice) {
                    (Some(index), OptionKind::Earlier) => request.sorts.swap(index, index - 1),
                    (Some(index), OptionKind::Later) => request.sorts.swap(index, index + 1),
                    (Some(index), OptionKind::Remove) => {
                        request.sorts.remove(index);
                    }
                    (Some(index), _) => request.sorts[index].descending = matches!(choice, OptionKind::Descending),
                    (None, _) if request.sorts.len() < MAX_SORTS => {
                        request.sorts.push(BrowseSort { column: column.clone(), descending: matches!(choice, OptionKind::Descending) });
                    }
                    _ => {}
                }
                page.dismiss_browse_picker(intent, window);
                if request.sorts != intent.applied.sorts {
                    request.page = 0;
                    intent.submit(page, request, window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn browse_picker(
        &mut self,
        picker: Entity<Picker>,
        intent: BrowseIntent,
        mut confirm: impl FnMut(&mut Self, &BrowseIntent, Pick, &Entity<Picker>, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_browse_picker(
            picker,
            intent,
            move |page, intent, event, picker, window, cx| {
                if let PickerEvent::Confirm(pick) = event {
                    confirm(page, intent, *pick, picker, window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn open_browse_picker(
        &mut self,
        picker: Entity<Picker>,
        intent: BrowseIntent,
        mut confirm: impl FnMut(&mut Self, &BrowseIntent, &PickerEvent, &Entity<Picker>, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let intent_target = intent.target;
        let subscription = cx.subscribe_in(&picker, window, move |page, picker, event: &PickerEvent, window, cx| {
            if intent.target.picker(page).as_ref().is_none_or(|active| &active.picker != picker) {
                return;
            }
            match event {
                PickerEvent::Confirm(_) | PickerEvent::ConfirmMany(_) if intent.preview(page, cx).is_some() => {
                    confirm(page, &intent, event, picker, window, cx);
                }
                PickerEvent::Confirm(_) | PickerEvent::ConfirmMany(_) | PickerEvent::Dismiss => {
                    let active = match intent.target {
                        BrowseTarget::Server(target) => page.active_postgres_browse(target.identity, target.tab_id).is_some(),
                        BrowseTarget::Sqlite(tab_id) => page.tabs.active().is_some_and(|tab| tab.id == tab_id),
                    };
                    if active {
                        page.dismiss_browse_picker(&intent, window);
                    } else {
                        *intent.target.picker_mut(page) = None;
                    }
                }
                _ => return,
            }
            cx.notify();
        });
        window.focus(&picker.focus_handle(cx));
        *intent_target.picker_mut(self) = Some(browse::InlinePicker { picker, _subscription: subscription });
        cx.notify();
    }

    fn dismiss_browse_picker(&mut self, intent: &BrowseIntent, window: &mut Window) {
        *intent.target.picker_mut(self) = None;
        window.focus(&intent.focus);
    }
}

pub(in crate::workbench::database_glue) fn cycle_sqlite_primary(request: &database::BrowseRequest, column: &str) -> Option<database::BrowseRequest> {
    let mut rules = sqlite_rules(request);
    if !cycle_primary(&mut rules.sorts, column) {
        return None;
    }
    rules.page = 0;
    Some(sqlite_request(rules))
}

fn sqlite_rules(request: &database::BrowseRequest) -> BrowseRequest {
    BrowseRequest {
        page: request.page as usize,
        search: request.search.clone(),
        filters: request.filters.iter().map(|filter| BrowseFilter { column: filter.column.clone(), value: filter.value.clone() }).collect(),
        sorts: request
            .sorts
            .iter()
            .map(|sort| BrowseSort { column: sort.column.clone(), descending: sort.direction == database::SortDirection::Descending })
            .collect(),
        ..BrowseRequest::default()
    }
}

fn sqlite_request(request: BrowseRequest) -> database::BrowseRequest {
    database::BrowseRequest {
        page: request.page as u32,
        search: request.search,
        filters: request.filters.into_iter().map(|filter| database::BrowseFilter { column: filter.column, value: filter.value }).collect(),
        sorts: request
            .sorts
            .into_iter()
            .map(|sort| database::BrowseSort {
                column: sort.column,
                direction: if sort.descending { database::SortDirection::Descending } else { database::SortDirection::Ascending },
            })
            .collect(),
    }
}

/// A data tab command that a shortcut can run on the active SQLite or server data tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::workbench::database_glue) enum BrowseKey {
    Refresh,
    Search,
    Filter,
    ClearFilters,
}

impl DatabasePage {
    /// Run a data tab command from the keyboard. Returns false when it does not apply here, so the key can reach
    /// other bindings (Cmd+Shift+F still searches files outside a data tab).
    pub(in crate::workbench::database_glue) fn browse_from_keyboard(&mut self, key: BrowseKey, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.postgres.connected() {
            let Some(session) = self.postgres.session.as_ref().filter(|session| session.data_active()) else { return false };
            let target = Target { identity: session.connection_id(), tab_id: session.data.id };
            if self.postgres.picker.is_some() || self.ready_browse(target, cx).is_none() {
                return false;
            }
            let focus = window.focused(cx).unwrap_or_else(|| session.data.browse.buttons[Toolbar::Refresh as usize].clone());
            let intent = BrowseIntent { target: BrowseTarget::Server(target), applied: session.data.browse.request.clone(), focus };
            match key {
                BrowseKey::Refresh => self.activate_browse(intent, Toolbar::Refresh, window, cx),
                BrowseKey::Search => self.activate_browse(intent, Toolbar::Search, window, cx),
                BrowseKey::Filter => self.activate_browse(intent, Toolbar::Filter, window, cx),
                BrowseKey::ClearFilters if intent.applied.filters.is_empty() => return false,
                BrowseKey::ClearFilters => self.clear_server_browse_filters(target, window, cx),
            }
            return true;
        }
        let action = match key {
            BrowseKey::Refresh => ToolbarAction::RefreshData,
            BrowseKey::Search => ToolbarAction::SearchRows,
            BrowseKey::Filter => ToolbarAction::Filter,
            BrowseKey::ClearFilters => ToolbarAction::ClearFilter,
        };
        let data_tab = self.tabs.active().filter(|tab| matches!(tab.kind, TabKind::Data(_)) && !tab.state.structure.visible());
        if data_tab.is_none_or(|tab| key == BrowseKey::ClearFilters && tab.state.browse.filters.is_empty()) || self.toolbar_disabled(action, cx) {
            return false;
        }
        action.activate(self, window, cx);
        true
    }

    /// Remove one filter (`Some(index)`) or the search (`None`) from a SQLite data tab and reload its first page.
    pub(in crate::workbench::database_glue) fn remove_sqlite_browse_rule(
        &mut self,
        tab_id: u64,
        rule: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((applied, _)) = self.ready_sqlite_browse(tab_id, cx) else { return };
        let mut request = applied.clone();
        match rule {
            Some(index) if index < request.filters.len() => {
                request.filters.remove(index);
            }
            None if request.search.is_some() => request.search = None,
            _ => return,
        }
        request.page = 0;
        self.browse(tab_id, request, window, cx);
    }

    fn remove_server_browse_rule(&mut self, target: Target, rule: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(request) = self.ready_browse(target, cx).and_then(|(applied, _)| without_rule(applied, rule)) else { return };
        self.request_postgres_browse(target.identity, target.tab_id, request, window, cx);
    }

    fn clear_server_browse_filters(&mut self, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        let Some(request) = self.ready_browse(target, cx).and_then(|(applied, _)| without_filters(applied)) else { return };
        self.request_postgres_browse(target.identity, target.tab_id, request, window, cx);
    }
}

/// The request without one filter (`Some(index)`) or without the search (`None`), back on its first page; `None`
/// when there is nothing to remove, so a stale chip does not reload the page.
fn without_rule(applied: &BrowseRequest, rule: Option<usize>) -> Option<BrowseRequest> {
    let mut request = applied.clone();
    match rule {
        Some(index) if index < request.filters.len() => {
            request.filters.remove(index);
        }
        None if request.search.is_some() => request.search = None,
        _ => return None,
    }
    request.page = 0;
    Some(request)
}

/// The request without filters, keeping its search and sort.
fn without_filters(applied: &BrowseRequest) -> Option<BrowseRequest> {
    (!applied.filters.is_empty()).then(|| BrowseRequest { page: 0, filters: Vec::new(), ..applied.clone() })
}

/// Why typed search or filter text cannot be applied, so the picker can say so instead of ignoring Enter.
fn rejected_filter_text(value: &str) -> Option<String> {
    if value.contains('\0') {
        Some(t("Remove the NUL character: search and filter text cannot contain one.").to_owned())
    } else if value.len() > MAX_FILTER_BYTES {
        Some(tf("Shorten the text to {} bytes or fewer; it is {} bytes now.", &[&MAX_FILTER_BYTES, &value.len()]))
    } else {
        None
    }
}

fn filter_label(filter: &BrowseFilter) -> String {
    tf("{} contains {}", &[&brief(&filter.column), &format!("“{}”", brief(&filter.value))])
}

pub(in crate::workbench::database_glue) fn search_label(term: &str) -> String {
    tf("Search for “{}”", &[&brief(term)])
}

/// A MongoDB grid's JSON filter, as its chip names it.
pub(in crate::workbench::database_glue) fn filter_document_label(document: &str) -> String {
    tf("JSON filter {}", &[&brief(document)])
}

fn select_draft(
    dialect: SqlDialect,
    schema: &str,
    table: &str,
    columns: &[String],
    projection: &[usize],
    request: &BrowseRequest,
) -> Option<(String, Bindings)> {
    let quote = |part: &str| quote_identifier(part, dialect);
    let projection = projection.iter().map(|&index| columns.get(index).map(|name| quote(name))).collect::<Option<Vec<_>>>()?;
    let mut sql = format!("SELECT\n    {}\nFROM {}.{}", projection.join(",\n    "), quote(schema), quote(table));
    let mut bindings = Bindings { names: Vec::new(), values: Default::default() };
    let term = |column: &str, placeholder: &str| {
        let column = quote(column);
        match dialect {
            SqlDialect::Postgres => format!("strpos(lower(CAST({column} AS TEXT)), lower({placeholder})) > 0"),
            SqlDialect::Mysql => format!("locate(lower({placeholder}), lower(CAST({column} AS CHAR))) > 0"),
            _ => format!("instr(lower(CAST({column} AS TEXT)), lower({placeholder})) > 0"),
        }
    };
    let mut predicates = Vec::new();
    if let Some(search) = &request.search {
        let matches: Vec<_> = columns.iter().map(|name| term(name, "{{row_search}}")).collect();
        predicates.push(format!("({})", matches.join(" OR ")));
        bindings.names.push("row_search".into());
        bindings.values.insert("row_search".into(), SqlParameter::Text(search.clone()));
    }
    for (index, filter) in request.filters.iter().enumerate() {
        let name = format!("filter_{}", index + 1);
        predicates.push(term(&filter.column, &format!("{{{{{name}}}}}")));
        bindings.values.insert(name.clone(), SqlParameter::Text(filter.value.clone()));
        bindings.names.push(name);
    }
    if !predicates.is_empty() {
        sql.push_str("\nWHERE ");
        sql.push_str(&predicates.join("\n  AND "));
    }
    let order: Vec<_> = request.sorts.iter().map(|sort| format!("{} {}", quote(&sort.column), if sort.descending { "DESC" } else { "ASC" })).collect();
    if !order.is_empty() {
        sql.push_str("\nORDER BY ");
        sql.push_str(&order.join(", "));
    }
    Some((sql, bindings))
}

fn sort_label(sort: &BrowseSort) -> String {
    format!("{} · {}", brief(&sort.column), direction_label(sort.descending))
}

fn direction_label(descending: bool) -> &'static str {
    if descending { t("Descending") } else { t("Ascending") }
}

fn brief(value: &str) -> String {
    let mut chars = value.chars();
    let mut shown = display_text(&chars.by_ref().take(64).collect::<String>());
    if chars.next().is_some() {
        shown.push('…');
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_filter_text_says_what_to_change() {
        let _english = crate::i18n::LangGuard::set("en");
        assert_eq!(rejected_filter_text("ok"), None);
        assert_eq!(rejected_filter_text(&"x".repeat(MAX_FILTER_BYTES)), None);
        assert_eq!(rejected_filter_text(&"x".repeat(MAX_FILTER_BYTES + 1)).unwrap(), "Shorten the text to 256 bytes or fewer; it is 257 bytes now.");
        assert!(rejected_filter_text("a\0b").unwrap().starts_with("Remove the NUL character"));
    }

    #[test]
    fn chip_removal_drops_one_rule_and_returns_to_the_first_page() {
        let filter = |column: &str| BrowseFilter { column: column.into(), value: "v".into() };
        let applied = BrowseRequest {
            page: 3,
            search: Some("s".into()),
            filters: vec![filter("a"), filter("b")],
            sorts: vec![BrowseSort { column: "a".into(), descending: true }],
            ..BrowseRequest::default()
        };
        let removed = without_rule(&applied, Some(0)).unwrap();
        assert_eq!((removed.page, removed.filters, removed.search.as_deref()), (0, vec![filter("b")], Some("s")));
        let unsearched = without_rule(&applied, None).unwrap();
        assert_eq!((unsearched.search, unsearched.filters.len(), unsearched.sorts), (None, 2, applied.sorts.clone()));
        assert_eq!(without_rule(&applied, Some(2)), None, "a stale chip changes nothing");
        assert_eq!(without_rule(&BrowseRequest::default(), None), None);
        let cleared = without_filters(&applied).unwrap();
        assert_eq!((cleared.page, cleared.filters.len(), cleared.search, cleared.sorts), (0, 0, applied.search.clone(), applied.sorts.clone()));
        assert_eq!(without_filters(&BrowseRequest::default()), None);
    }

    #[test]
    fn clicking_primary_sort_cycles_without_discarding_other_keys() {
        let mut sorts: Vec<_> = (0..MAX_SORTS).map(|column| BrowseSort { column: column.to_string(), descending: column == 2 }).collect();
        assert!(!cycle_primary(&mut sorts, "new"));
        assert!(cycle_primary(&mut sorts, "2"));
        assert!(sorts[0].descending);
        assert_eq!(sorts.iter().map(|sort| sort.column.as_str()).collect::<Vec<_>>(), ["2", "0", "1", "3", "4"]);
        assert!(cycle_primary(&mut sorts, "2"));
        assert_eq!(sorts.iter().map(|sort| sort.column.as_str()).collect::<Vec<_>>(), ["0", "1", "3", "4"]);
        assert!(cycle_primary(&mut sorts, "new"));
        assert!(!sorts[0].descending);
        assert!(cycle_primary(&mut sorts, "new"));
        assert!(sorts[0].descending);
    }

    #[gpui::test]
    fn server_browse_state_follows_its_document_and_stale_picker_is_inert(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(1280.), px(800.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
            Some(Page::Database(page)) => page,
            _ => panic!("Database Manager did not open"),
        });
        let relation = |name: &str| driver::RemoteRelation { schema: "public".into(), name: name.into(), kind: "table".into() };
        let first = relation("inventory");
        let second = relation("orders");
        let applied = BrowseRequest {
            filters: vec![BrowseFilter { column: "label".into(), value: "Part".into() }, BrowseFilter { column: "label".into(), value: "%".into() }],
            sorts: vec![BrowseSort { column: "label".into(), descending: true }],
            page: 2,
            search: Some("Part".into()),
            ..BrowseRequest::default()
        };
        let preview = |text: &str| Preview {
            columns: vec!["label".into()],
            rows: vec![vec![database::Cell::Text { value: text.into(), complete: true }]],
            more_rows: true,
            hidden_columns: 0,
        };
        let first_id = page.update_in(cx, |page, window, cx| {
            let endpoint = Endpoint::parse_for(Engine::Postgres, "reader@localhost inventory").expect("fixture address is valid");
            let catalog = driver::RemoteCatalog { relations: vec![first.clone(), second.clone()], more: false, timescale: Vec::new() };
            let mut session = workspace::Session::new(endpoint, None, String::new(), catalog, None, window, cx);
            assert!(session.open_data(first.clone(), cx));
            session.show_data();
            session.set_preview(preview("Part %"));
            session.data.browse.request = applied.clone();
            let id = session.data.id;
            page.postgres.session = Some(session);
            cx.notify();
            id
        });
        cx.run_until_parked();
        let filter = cx.debug_bounds("postgres-browse-filter").expect("filter button is painted");
        cx.simulate_click(filter.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert!(page.read_with(cx, |page, _| page.postgres.picker.is_some()));

        page.update_in(cx, |page, _, cx| {
            let session = page.postgres.session.as_mut().unwrap();
            assert!(session.open_data(second.clone(), cx));
            session.show_data();
            session.set_preview(preview("Other"));
            cx.notify();
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(page.read_with(cx, |page, _| {
            let session = page.postgres.session.as_ref().unwrap();
            session.data.browse.request == BrowseRequest::default()
                && session.data.preview.as_ref() == Some(&preview("Other"))
                && page.postgres.picker.is_none()
                && !page.postgres.running()
        }));

        page.update_in(cx, |page, _, cx| {
            let session = page.postgres.session.as_mut().unwrap();
            assert!(session.open_data(first, cx));
            session.show_data();
            assert_eq!(session.data.id, first_id);
            assert_eq!(session.data.browse.request, applied);
            assert_eq!(session.data.preview.as_ref(), Some(&preview("Part %")));
        });
    }
}
