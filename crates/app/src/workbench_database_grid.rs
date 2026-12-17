//! Shared result labels and column windows for native database grids.

use std::{cell::Cell, ops::Range, rc::Rc};

use gpui::{
    AnyElement, App, Bounds, ContentMask, Context, Element, ElementId, EmptyView, GlobalElementId, InspectorElementId, IntoElement, LayoutId, MouseButton,
    Pixels, RenderOnce, ScrollHandle, Window, div, point, prelude::*, px,
};

use super::{DatabasePage, Palette, Tooltip};
use crate::{
    a11y_controls::{Control, Range as ControlRange, control},
    i18n::{t, tf, tn},
    ui::{self, c},
};

const MIN_WIDTH: f32 = 76.;
const MAX_WIDTH: f32 = 640.;
const RESIZE_STEP: f32 = 16.;
const HANDLE_WIDTH: Pixels = px(9.);
pub(super) const CELL_PADDING: f32 = 8.;
pub(super) const FILTER_HEADER_PADDING: f32 = 36.;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StagedCell {
    Update,
    Delete,
}

impl StagedCell {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Update => t("Staged update"),
            Self::Delete => t("Staged deletion"),
        }
    }

    pub(super) fn mark(self, value: &str) -> String {
        match self {
            Self::Update => format!("✎ {value}"),
            Self::Delete => format!("− {value}"),
        }
    }
}

pub(super) fn fitted_width(
    preview: &database::Preview,
    column: usize,
    heading: &str,
    trailing_padding: f32,
    window: &Window,
    cell_text: impl Fn(&database::Cell) -> String,
) -> f32 {
    let measure = |text: &str| {
        text.split('\n')
            .map(|line| {
                let run = gpui::TextRun {
                    len: line.len(),
                    font: gpui::font(ui::MONO_FONT),
                    color: gpui::transparent_black(),
                    background_color: None,
                    underline: None,
                    strikethrough: None,
                };
                f32::from(window.text_system().shape_line(line.to_owned().into(), px(ui::text::SM.0), &[run], None).width)
            })
            .fold(0., f32::max)
    };
    let padding = 2. * CELL_PADDING + 1. + f32::from(HANDLE_WIDTH);
    let mut width = measure(heading) + padding + (trailing_padding - CELL_PADDING);
    for cell in preview.rows.iter().filter_map(|row| row.get(column)) {
        if width >= MAX_WIDTH {
            break;
        }
        width = width.max(measure(&cell_text(cell)) + padding);
    }
    width.ceil().clamp(MIN_WIDTH, MAX_WIDTH)
}

#[derive(Clone, Default)]
pub(super) struct ColumnWidths {
    columns: Vec<String>,
    custom: Vec<Option<f32>>,
    first_pinned: bool,
    visible: Vec<usize>,
}

impl ColumnWidths {
    pub(super) fn visible(&self, columns: &[String]) -> Vec<usize> {
        if self.columns == columns && !self.visible.is_empty() {
            return self.visible.clone();
        }
        (0..columns.len()).collect()
    }

    pub(super) fn set_visible(&mut self, columns: &[String], visible: &[usize]) {
        if visible.is_empty() || visible.iter().any(|index| *index >= columns.len()) {
            return;
        }
        self.set_layout(columns);
        self.visible = visible.to_vec();
    }

    pub(super) fn widths(&self, columns: &[String], fallback: impl Fn(usize) -> f32) -> Vec<f32> {
        if self.columns == columns {
            return self.custom.iter().enumerate().map(|(index, width)| width.unwrap_or_else(|| fallback(index))).collect();
        }
        (0..columns.len()).map(fallback).collect()
    }

    pub(super) fn set(&mut self, columns: &[String], index: usize, width: f32, fallback: f32) -> bool {
        if index >= columns.len() || !width.is_finite() {
            return false;
        }
        let width = width.round().clamp(MIN_WIDTH, MAX_WIDTH);
        self.set_layout(columns);
        let previous = self.custom[index].unwrap_or(fallback);
        self.custom[index] = (width != fallback).then_some(width);
        previous != width
    }

    pub(super) fn first_pinned(&self, columns: &[String]) -> bool {
        self.first_pinned && self.columns == columns
    }

    pub(super) fn set_first_pinned(&mut self, columns: &[String], pinned: bool) -> bool {
        if columns.len() < 2 || self.first_pinned(columns) == pinned {
            return false;
        }
        self.set_layout(columns);
        self.first_pinned = pinned;
        true
    }

    fn set_layout(&mut self, columns: &[String]) {
        if self.columns != columns {
            self.columns = columns.to_vec();
            self.custom = vec![None; columns.len()];
            self.first_pinned = false;
            self.visible.clear();
        }
    }
}

pub(super) struct ResizeHeader<'a, K> {
    pub(super) key: K,
    pub(super) column: usize,
    pub(super) name: &'a str,
    pub(super) heading: &'a str,
    pub(super) width: f32,
    pub(super) default_width: f32,
    pub(super) column_start: f32,
    pub(super) scroll: &'a ScrollHandle,
    pub(super) pinned: bool,
    pub(super) pinned_width: f32,
}

type ResizeColumn<K> = Rc<dyn Fn(&mut DatabasePage, K, usize, f32, &mut Context<DatabasePage>)>;
type FitColumn<K> = fn(&DatabasePage, K, usize, &str, &Window) -> Option<f32>;

pub(super) fn resizable_header<K: Copy + Eq + 'static>(
    header: ResizeHeader<'_, K>,
    content: impl IntoElement,
    p: &Palette,
    cx: &mut Context<DatabasePage>,
    resize: impl Fn(&mut DatabasePage, K, usize, f32, &mut Context<DatabasePage>) + 'static,
    fit: FitColumn<K>,
) -> impl IntoElement {
    let ResizeHeader { key, column, name, heading, width, default_width, column_start, scroll, pinned, pinned_width } = header;
    div().id(("database-result-header", column)).relative().h_full().w(px(width)).flex_none().child(content).child(ResizeHandle {
        key,
        column,
        label: tf("Resize column {}", &[&name]),
        heading: heading.to_owned(),
        width,
        default_width,
        right: px(column_start + width),
        scroll: scroll.clone(),
        pinned,
        pinned_width: px(pinned_width),
        palette: *p,
        page: cx.entity().downgrade(),
        resize: Rc::new(resize),
        fit,
    })
}

type PointerStart = Rc<Cell<Option<(Pixels, f32)>>>;

struct ColumnDrag<K> {
    key: K,
    column: usize,
    start: PointerStart,
}

#[derive(IntoElement)]
struct ResizeHandle<K: Copy + Eq + 'static> {
    key: K,
    column: usize,
    label: String,
    heading: String,
    width: f32,
    default_width: f32,
    right: Pixels,
    scroll: ScrollHandle,
    pinned: bool,
    pinned_width: Pixels,
    palette: Palette,
    page: gpui::WeakEntity<DatabasePage>,
    resize: ResizeColumn<K>,
    fit: FitColumn<K>,
}

impl<K: Copy + Eq + 'static> RenderOnce for ResizeHandle<K> {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self { key, column, label, heading, width, default_width, right, scroll, pinned, pinned_width, palette, page, resize, fit } = self;
        let state = window.use_keyed_state(("database-column-resize-state", column), cx, |_, cx| (cx.focus_handle(), PointerStart::default()));
        let (focus, start) = state.read(cx).clone();
        let pinned_width = if pin_fits(&scroll, f32::from(pinned_width)) { pinned_width } else { px(0.) };
        let pinned_on_screen = pinned && pinned_width > px(0.);
        let viewport = scroll.bounds().size.width;
        let edge = right + scroll.offset().x;
        let visible = if pinned_on_screen || viewport <= px(0.) { column == 0 } else { edge > pinned_width && edge <= viewport + px(1.) };
        let id = format!("database-column-width-{column}");
        let size_page = page.clone();
        let set = move |value, cx: &mut App| {
            size_page.update(cx, |page, cx| resize(page, key, column, value, cx)).ok();
        };
        let set_from_ax = set.clone();
        let set_and_reveal = {
            let set = set.clone();
            move |value, cx: &mut App| {
                set(value, cx);
                if pinned && pin_fits(&scroll, value) {
                    return;
                }
                let pinned_width = if pinned { px(0.) } else { pinned_width };
                if viewport - pinned_width > HANDLE_WIDTH {
                    let offset = scroll.offset();
                    let edge = right + px(value - width);
                    let left = -offset.x;
                    let corrected = left.clamp((edge - viewport).max(px(0.)), (edge - pinned_width - HANDLE_WIDTH).max(px(0.)));
                    if corrected != left {
                        scroll.set_offset(point(-corrected, offset.y));
                    }
                }
            }
        };
        let fit = {
            let set = set_and_reveal.clone();
            move |window: &mut Window, cx: &mut App| {
                if let Ok(Some(value)) = page.read_with(cx, |page, _| fit(page, key, column, &heading, window)) {
                    set(value, cx);
                }
            }
        };
        let mouse_fit = fit.clone();
        let pointer = start.clone();
        let mouse_focus = focus.clone();
        let range = ControlRange { value: width.into(), min: MIN_WIDTH.into(), max: MAX_WIDTH.into(), step: RESIZE_STEP.into() };
        let fit_hint = t("Double-click or press Enter to fit the column to the preview.");
        let semantic = Control::new(t("Database Manager"), id.clone(), accesskit::Role::Splitter, label.clone())
            .focus(focus.clone())
            .description(format!("{} {fit_hint}", t("Use Left and Right to resize. Home resets the width.")))
            .on_press(fit.clone())
            .slider(range, move |value, _, cx| set_from_ax(value as f32, cx));
        div()
            .id(("database-column-size-handle", column))
            .debug_selector(move || id.clone())
            .absolute()
            .top_0()
            .bottom_0()
            .right_0()
            .w(HANDLE_WIDTH)
            .occlude()
            .cursor(gpui::CursorStyle::ResizeLeftRight)
            .track_focus(&focus.tab_stop(visible))
            .focus(|element| element.bg(c(palette.accent)))
            .hover(|element| element.bg(c(palette.surface_active)))
            .child(control(semantic))
            .tooltip(move |_, cx| cx.new(|_| Tooltip(format!("{label} · {fit_hint}").into())).into())
            .on_mouse_down(MouseButton::Left, move |event, window, _| {
                window.focus(&mouse_focus);
                pointer.set(Some((event.position.x, width)));
            })
            .on_drag(ColumnDrag { key, column, start }, |_, _, _, cx| cx.new(|_| EmptyView))
            .on_drag_move::<ColumnDrag<K>>(move |event, _, cx| {
                let drag = event.drag(cx);
                if drag.key == key
                    && drag.column == column
                    && let Some((start, width)) = drag.start.get()
                {
                    set(width + f32::from(event.event.position.x - start), cx);
                }
            })
            .on_click(move |event, window, cx| {
                if event.click_count() == 2 {
                    mouse_fit(window, cx);
                }
            })
            .on_key_down(move |event, window, cx| {
                if matches!(event.keystroke.key.as_str(), "enter" | "space") && !event.keystroke.modifiers.modified() {
                    if !event.is_held {
                        fit(window, cx);
                    }
                    cx.stop_propagation();
                    return;
                }
                let step = if event.keystroke.modifiers.shift { 3. * RESIZE_STEP } else { RESIZE_STEP };
                let resized = match event.keystroke.key.as_str() {
                    "left" => width - step,
                    "right" => width + step,
                    "home" => default_width,
                    _ => return,
                }
                .clamp(MIN_WIDTH, MAX_WIDTH);
                set_and_reveal(resized, cx);
                cx.stop_propagation();
            })
    }
}

#[derive(Default)]
pub(super) struct RowSelection {
    rows: std::collections::BTreeSet<usize>,
    anchor: Option<usize>,
}

#[derive(Clone, Copy)]
pub(super) enum RowSelect {
    Replace,
    Extend,
    Toggle,
}

impl RowSelect {
    fn from_modifiers(modifiers: gpui::Modifiers) -> Self {
        if modifiers.shift {
            Self::Extend
        } else if modifiers.platform || modifiers.control {
            Self::Toggle
        } else {
            Self::Replace
        }
    }
}

impl RowSelection {
    pub(super) fn apply(&mut self, row: usize, mode: RowSelect) {
        match mode {
            RowSelect::Extend => {
                let anchor = *self.anchor.get_or_insert(row);
                self.rows = (anchor.min(row)..=anchor.max(row)).collect();
            }
            RowSelect::Toggle => {
                if !self.rows.remove(&row) {
                    self.rows.insert(row);
                }
                self.anchor = self.rows.contains(&row).then_some(row).or_else(|| self.rows.first().copied());
            }
            RowSelect::Replace => {
                self.rows.clear();
                self.rows.insert(row);
                self.anchor = Some(row);
            }
        }
    }

    pub(super) fn clear(&mut self) -> bool {
        let had_rows = !self.rows.is_empty();
        self.rows.clear();
        self.anchor = None;
        had_rows
    }

    pub(super) fn rows(&self) -> &std::collections::BTreeSet<usize> {
        &self.rows
    }

    pub(super) fn summary(&self) -> Option<String> {
        let count = self.rows.len();
        (count > 0).then(|| tn("{} row selected", "{} rows selected", count, &[]))
    }
}

pub(super) const ROW_SELECTOR_WIDTH: f32 = 34.;

pub(super) fn row_selector_header(p: &Palette) -> gpui::Div {
    div()
        .w(px(ROW_SELECTOR_WIDTH))
        .h(px(super::ROW_HEIGHT))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .border_r_1()
        .border_b_1()
        .border_color(c(p.border))
        .bg(c(p.surface))
        .text_color(c(p.text_muted))
        .child("#")
}

pub(super) enum RowNumber {
    Select(bool),
    Inspect,
}

pub(super) fn row_selector(
    id: &'static str,
    row: usize,
    number: RowNumber,
    inspected: bool,
    p: &Palette,
    cx: &mut Context<DatabasePage>,
    activate: impl Fn(&mut DatabasePage, RowSelect, &mut Window, &mut Context<DatabasePage>) + Copy + 'static,
) -> AnyElement {
    let (label, selected) = match number {
        RowNumber::Select(selected) => (tf("Select row {}", &[&(row + 1)]), selected),
        RowNumber::Inspect => (tf("Inspect row {}", &[&(row + 1)]), inspected),
    };
    let semantic = Control::text(t("Database Manager"), format!("{id}-{row}"), accesskit::Role::Button, &label)
        .selected(selected)
        .on_entity(cx.entity().downgrade(), move |page, window, cx| activate(page, RowSelect::Replace, window, cx));
    let semantic = if inspected { semantic.description(t("Shown in row inspector")) } else { semantic };
    div()
        .id((id, row))
        .debug_selector(move || format!("{id}-{row}"))
        .relative()
        .w(px(ROW_SELECTOR_WIDTH))
        .h(px(super::ROW_HEIGHT))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .border_r_1()
        .border_b_1()
        .border_color(c(p.border))
        .bg(c(if selected { p.surface_active } else { p.surface }))
        .text_color(c(if selected || inspected { p.accent } else { p.text_muted }))
        .when(inspected, |cell| cell.border_l_2().border_color(c(p.accent)).font_weight(gpui::FontWeight::SEMIBOLD))
        .cursor_pointer()
        .hover(|selector| selector.bg(c(p.surface_hover)))
        .child(control(semantic))
        .child((row + 1).to_string())
        .tooltip(move |_, cx| cx.new(|_| Tooltip(label.clone().into())).into())
        .on_click(cx.listener(move |page, event: &gpui::ClickEvent, window, cx| {
            cx.stop_propagation();
            activate(page, RowSelect::from_modifiers(event.modifiers()), window, cx);
        }))
        .into_any_element()
}

/// A data cell. Numbers line up on the right so their digits compare at a glance, and NULL is a dim italic marker
/// that cannot be mistaken for the text "NULL".
pub(super) fn value_cell(text: String, cell: &database::Cell, subdued: bool, width: f32, p: &Palette) -> gpui::Div {
    let element = super::grid_cell_sized(text, subdued, width, p);
    match value_style(cell) {
        ValueStyle::Null => element.italic().text_color(c(p.text_muted)),
        ValueStyle::Number => element.text_right(),
        ValueStyle::Text => element,
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ValueStyle {
    Null,
    Number,
    Text,
}

pub(super) fn value_style(cell: &database::Cell) -> ValueStyle {
    match cell {
        database::Cell::Null => ValueStyle::Null,
        database::Cell::Integer(_) | database::Cell::Real(_) => ValueStyle::Number,
        database::Cell::Text { .. } | database::Cell::Blob { .. } => ValueStyle::Text,
    }
}

/// A single footer stays outside the scrolling body, even for empty query results.
pub(super) fn result_bar(id: &'static str, count: String, columns: usize, hint: Option<&str>, p: &Palette) -> gpui::Stateful<gpui::Div> {
    let columns = tn("{} column", "{} columns", columns, &[]);
    let summary = format!("{count} · {columns}");
    let tooltip = match hint {
        Some(hint) => format!("{summary}\n{}", hint.chars().take(200).collect::<String>()),
        None => summary.clone(),
    };
    div()
        .id("database-grid-footer")
        .debug_selector(|| "database-grid-footer".into())
        .flex()
        .items_center()
        .flex_none()
        .min_w_0()
        .border_t_1()
        .border_color(c(p.border))
        .bg(c(p.surface))
        .pl(px(10.))
        .pr(px(6.))
        .py(px(2.))
        .gap(px(3.))
        .text_size(px(ui::text::XS.0))
        .text_color(c(p.text_muted))
        .child(
            div()
                .id(id)
                .debug_selector(move || id.into())
                .relative()
                .flex_1()
                .min_w_0()
                .truncate()
                .child(control(Control::live_status(t("Database Manager"), id, count)))
                .child(summary)
                .tooltip(move |_, cx| cx.new(|_| Tooltip(tooltip.clone().into())).into()),
        )
}

pub(super) fn result_strip(tabs: gpui::Stateful<gpui::Div>, p: &Palette) -> gpui::Div {
    div().flex().flex_none().items_center().min_w_0().px(px(6.)).py(px(2.)).bg(c(p.surface)).border_b_1().border_color(c(p.border)).child(tabs)
}

pub(super) struct ResultCount {
    pub(super) rows: String,
    pub(super) hidden_columns: Option<String>,
}

impl ResultCount {
    pub(super) fn new(preview: &database::Preview) -> Self {
        let count = preview.rows.len();
        let rows = if preview.more_rows { tf("{} rows shown · more available", &[&count]) } else { tn("{} row", "{} rows", count, &[]) };
        let hidden_columns = (preview.hidden_columns > 0).then(|| tf("{} more columns", &[&preview.hidden_columns]));
        Self { rows, hidden_columns }
    }

    pub(super) fn label(&self) -> String {
        match &self.hidden_columns {
            Some(columns) => format!("{} · {columns}", self.rows),
            None => self.rows.clone(),
        }
    }

    /// The count, followed by how long the query took when it was just run.
    pub(super) fn timed_label(&self, elapsed: Option<std::time::Duration>) -> String {
        match elapsed {
            Some(elapsed) => format!("{} · {}", self.label(), elapsed_label(elapsed)),
            None => self.label(),
        }
    }
}

/// A query's wall-clock time as people read it: milliseconds below a second, then seconds, then minutes.
pub(super) fn elapsed_label(elapsed: std::time::Duration) -> String {
    let millis = elapsed.as_millis();
    if millis < 1_000 {
        tf("{} ms", &[&millis])
    } else if millis < 60_000 {
        tf("{} s", &[&format!("{:.1}", elapsed.as_secs_f64())])
    } else {
        tf("{} min {} s", &[&(millis / 60_000), &(millis % 60_000 / 1_000)])
    }
}

pub(super) struct ColumnWindow {
    pub(super) range: Range<usize>,
    pub(super) before: f32,
    pub(super) after: f32,
}

/// Row numbers share the first column's pin but occupy their own space in the row.
pub(super) fn visible_columns(scroll: &ScrollHandle, widths: &[f32], pinned: bool, gutter: f32) -> ColumnWindow {
    let left = f32::from(-scroll.offset().x);
    let viewport = f32::from(scroll.bounds().size.width);
    if pinned {
        unpinned_column_window(widths, left, viewport, gutter)
    } else {
        column_window(widths, (left - gutter).max(0.), (viewport - (gutter - left).max(0.)).max(0.))
    }
}

pub(super) fn pin_fits(scroll: &ScrollHandle, width: f32) -> bool {
    pin_fits_viewport(f32::from(scroll.bounds().size.width), width)
}

fn pin_fits_viewport(viewport: f32, width: f32) -> bool {
    width > 0. && viewport - width >= MIN_WIDTH
}

fn unpinned_column_window(widths: &[f32], left: f32, viewport: f32, gutter: f32) -> ColumnWindow {
    let Some((&first, remaining)) = widths.split_first() else { return column_window(widths, left, viewport) };
    let fixed = first + gutter;
    let (left, viewport) =
        if pin_fits_viewport(viewport, fixed) { (left, viewport - fixed) } else { ((left - fixed).max(0.), (viewport - (fixed - left).max(0.)).max(0.)) };
    let ColumnWindow { range, before, after } = column_window(remaining, left, viewport);
    ColumnWindow { range: range.start + 1..range.end + 1, before: before + first, after }
}

/// Keep the first cell at the viewport edge in the same virtual row.
///
/// The content retains an empty first-cell slot so the row and the horizontal
/// extent stay identical whether the pin fits or temporarily scrolls away.
pub(super) fn pin_first_column(content: impl IntoElement, first: impl IntoElement, scroll: &ScrollHandle, width: f32) -> gpui::Div {
    let layer = |child, kind| ColumnLayer { child, kind, scroll: scroll.clone(), width };
    div()
        .relative()
        .flex_none()
        // Register the first cell before the clipped strip for accessibility order.
        .child(layer(div().absolute().top_0().left_0().h_full().w(px(width)).child(first).into_any_element(), ColumnLayerKind::First))
        .child(layer(content.into_any_element(), ColumnLayerKind::Scroll))
}

enum ColumnLayerKind {
    Scroll,
    First,
}

struct ColumnLayer {
    child: AnyElement,
    kind: ColumnLayerKind,
    scroll: ScrollHandle,
    width: f32,
}

impl IntoElement for ColumnLayer {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for ColumnLayer {
    type RequestLayoutState = ();
    type PrepaintState = Option<ContentMask<Pixels>>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(&mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>, window: &mut Window, cx: &mut App) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        // At this point the parent has already computed and clamped the
        // scroll offset for this frame, including after a viewport resize.
        if !pin_fits(&self.scroll, self.width) {
            self.child.prepaint(window, cx);
            return None;
        }
        match self.kind {
            ColumnLayerKind::Scroll => {
                let viewport = self.scroll.bounds();
                let mask = ContentMask { bounds: Bounds::from_corners(point(viewport.left() + px(self.width), viewport.top()), viewport.bottom_right()) };
                window.with_content_mask(Some(mask.clone()), |window| self.child.prepaint(window, cx));
                Some(mask)
            }
            ColumnLayerKind::First => {
                window.with_element_offset(point(self.scroll.bounds().left() - bounds.left(), px(0.)), |window| self.child.prepaint(window, cx));
                None
            }
        }
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        _: Bounds<Pixels>,
        _: &mut (),
        mask: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.with_content_mask(mask.clone(), |window| self.child.paint(window, cx));
    }
}

pub(super) fn reveal_column(scroll: &ScrollHandle, widths: &[f32], column: usize) {
    reveal_column_with_pin(scroll, widths, column, 0.);
}

pub(super) fn reveal_unpinned_column(scroll: &ScrollHandle, widths: &[f32], column: usize) {
    let pin = widths.first().copied().filter(|width| pin_fits(scroll, *width)).unwrap_or(0.);
    if pin == 0. || column != 0 {
        reveal_column_with_pin(scroll, widths, column, pin);
    }
}

fn reveal_column_with_pin(scroll: &ScrollHandle, widths: &[f32], column: usize, pinned_width: f32) {
    let viewport = f32::from(scroll.bounds().size.width);
    let Some(width) = widths.get(column).copied().filter(|_| viewport > pinned_width) else { return };
    let start = widths[..column].iter().sum::<f32>();
    let left = f32::from(-scroll.offset().x);
    let target = if width > viewport - pinned_width || start < left + pinned_width {
        start - pinned_width
    } else if start + width > left + viewport {
        start + width - viewport
    } else {
        return;
    };
    scroll.set_offset(point(px(-target), scroll.offset().y));
}

pub(super) fn step_column(scroll: &ScrollHandle, widths: &[f32], direction: i8) {
    let viewport = f32::from(scroll.bounds().size.width);
    step_column_in_viewport(scroll, widths, direction, viewport);
}

pub(super) fn step_unpinned_column(scroll: &ScrollHandle, widths: &[f32], direction: i8) {
    if let Some((&first, rest)) = widths.split_first()
        && pin_fits(scroll, first)
    {
        step_column_in_viewport(scroll, rest, direction, f32::from(scroll.bounds().size.width) - first);
    } else {
        step_column(scroll, widths, direction);
    }
}

fn step_column_in_viewport(scroll: &ScrollHandle, widths: &[f32], direction: i8, viewport: f32) {
    let offset = scroll.offset();
    let left = f32::from(-offset.x);
    let extent = widths.iter().sum::<f32>();
    let mut boundaries = widths.iter().scan(0., |start, width| {
        let boundary = *start;
        *start += width;
        Some(boundary)
    });
    let target = if direction < 0 {
        boundaries.take_while(|boundary| *boundary < left).last().unwrap_or(0.).max(left - viewport)
    } else {
        boundaries.find(|boundary| *boundary > left).unwrap_or(extent).min(left + viewport)
    };
    scroll.set_offset(point(px(-target.clamp(0., (extent - viewport).max(0.))), offset.y));
}

fn column_window(widths: &[f32], left: f32, viewport: f32) -> ColumnWindow {
    // UniformList measures an item before its enclosing horizontal viewport is
    // laid out. Preserve the full row extent with spacers during that pass too.
    let range = if viewport <= 0. || widths.is_empty() {
        0..widths.len().min(2)
    } else {
        let total = widths.iter().sum::<f32>();
        let left = left.clamp(0., (total - viewport).max(0.));
        let right = left + viewport;
        let mut x = 0.;
        let mut first = None;
        let mut last = 0;
        for (column, width) in widths.iter().enumerate() {
            if x >= right {
                break;
            }
            x += width;
            if x > left {
                first.get_or_insert(column);
                last = column;
            }
        }
        first.unwrap_or(0).saturating_sub(1)..(last + 2).min(widths.len())
    };
    let before = widths[..range.start].iter().sum();
    let after = widths[range.end..].iter().sum();
    ColumnWindow { range, before, after }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_column_window_limits_body_to_visible_cells_and_one_column_buffer() {
        let widths = [152.; 32];
        let measured = column_window(&widths, 0., 0.);
        assert_eq!(measured.range, 0..2);
        assert_eq!(measured.after, 152. * 30.);

        let scrolled = column_window(&widths, 152. * 10., 152. * 4.);
        assert_eq!(scrolled.range, 9..15);
        assert_eq!(scrolled.before, 152. * 9.);
        assert_eq!(scrolled.after, 152. * 17.);
        let edge = column_window(&widths, 20_000., 320.);
        assert_eq!(edge.range, 28..32);
        assert_eq!(edge.after, 0.);
        assert!(column_window(&[], 100., 640.).range.is_empty());
    }

    #[test]
    fn grid_column_window_preserves_plan_geometry_and_handles_a_wide_viewport() {
        let widths = [76., 76., 76., 560., 76.];
        let plan = column_window(&widths, 300., 300.);
        assert_eq!(plan.range, 2..5);
        assert_eq!(plan.before, 152.);
        assert_eq!(plan.after, 0.);

        let wide = column_window(&widths, 500., 1200.);
        assert_eq!(wide.range, 0..5);
        assert_eq!((wide.before, wide.after), (0., 0.));
    }

    #[test]
    fn pinned_window_excludes_first_column_and_preserves_full_horizontal_extent() {
        let widths = [152.; 32];
        let window = unpinned_column_window(&widths, 152. * 10., 152. * 4., 0.);
        assert_eq!(window.range, 10..15);
        assert_eq!(window.before, 152. * 10.);
        assert_eq!(window.after, 152. * 17.);
        let far_edge = unpinned_column_window(&widths, 20_000., 320., ROW_SELECTOR_WIDTH);
        assert_eq!(far_edge.range, 30..32);
        assert_eq!(far_edge.after, 0.);
        let measured_widths = widths[far_edge.range.clone()].iter().sum::<f32>() + far_edge.before + far_edge.after;
        assert_eq!(measured_widths, widths.iter().sum::<f32>());
    }

    #[test]
    fn pin_reserves_space_for_a_visible_scroll_strip() {
        assert!(pin_fits_viewport(228., 152.));
        assert!(!pin_fits_viewport(227., 152.));
        assert!(!pin_fits_viewport(0., 152.));
        assert!(!pin_fits_viewport(640., 0.));

        let widths = [640., 100., 100., 100., 100.];
        let fallback = unpinned_column_window(&widths, 400., 500., ROW_SELECTOR_WIDTH);
        assert_eq!(fallback.range, 1..5);
        assert_eq!(fallback.before, 640.);
        assert_eq!(fallback.after, 0.);
        let single = unpinned_column_window(&[152.], 0., 600., 0.);
        assert!(single.range.is_empty());
        assert_eq!(single.before, 152.);
    }

    #[test]
    fn column_widths_follow_the_ordered_shape_and_clamp_changes() {
        let mut widths = ColumnWidths::default();
        let names = ["id".to_owned(), "details".to_owned(), "details".to_owned()];
        assert_eq!(widths.widths(&names, |_| 152.), [152., 152., 152.]);
        assert!(widths.set(&names, 1, 999., 152.));
        assert!(!widths.set(&names, 1, 641., 152.));
        assert!(widths.set(&names, 2, 4., 152.));
        assert!(!widths.set(&names, 0, f32::NAN, 152.));
        assert_eq!(widths.widths(&names, |_| 152.), [152., 640., 76.]);
        let reordered = ["details".into(), "id".into(), "details".into()];
        assert_eq!(widths.widths(&reordered, |_| 152.), [152., 152., 152.]);
        assert!(widths.set_first_pinned(&names, true));
        assert!(!widths.set_first_pinned(&names, true));
        assert!(widths.first_pinned(&names));
        assert!(!widths.first_pinned(&reordered));
        assert!(!widths.set_first_pinned(&names[..1], true));
        assert!(widths.set(&names, 1, 152., 152.));
        assert_eq!(widths.widths(&names, |_| 152.), [152., 152., 76.]);
        assert!(widths.set_first_pinned(&names, false));
        assert!(!widths.first_pinned(&names));
    }
}
