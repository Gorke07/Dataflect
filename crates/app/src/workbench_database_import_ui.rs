//! Shared mapping and review controls for local and server imports.

use gpui::ScrollHandle;

use super::*;
use database::Preview;
use postgres::display_text;

#[derive(Clone, Copy)]
pub(super) enum Action {
    Close,
    Back,
    Review,
    Apply,
    Map(usize),
}

type Handler = fn(&mut DatabasePage, u64, Action, &mut Window, &mut Context<DatabasePage>);

pub(super) struct Field {
    pub(super) name: String,
    pub(super) data_type: String,
    pub(super) required: bool,
}

pub(super) struct Form {
    pub(super) source_fields: Vec<String>,
    target_fields: Vec<Field>,
    expected_types: Option<Arc<std::collections::BTreeMap<String, &'static str>>>,
    pub(super) mapping: Vec<Option<usize>>,
    pub(super) mapping_buttons: Vec<FocusHandle>,
    cancel: FocusHandle,
    back: FocusHandle,
    pub(super) next: FocusHandle,
    pub(super) scroll_focus: FocusHandle,
    pub(super) scroll: ScrollHandle,
}

impl Form {
    pub(super) fn new(
        source_fields: Vec<String>,
        target_fields: Vec<Field>,
        expected_types: Option<Arc<std::collections::BTreeMap<String, &'static str>>>,
        cx: &mut Context<DatabasePage>,
    ) -> Self {
        let mapping = source_fields
            .iter()
            .map(|source| {
                target_fields.iter().position(|field| {
                    field.name == *source
                        && expected_types.as_ref().is_none_or(|types| types.get(source).is_some_and(|expected| expected.eq_ignore_ascii_case(&field.data_type)))
                })
            })
            .collect();
        let mapping_buttons = source_fields.iter().map(|_| cx.focus_handle()).collect();
        Self {
            source_fields,
            target_fields,
            expected_types,
            mapping,
            mapping_buttons,
            cancel: cx.focus_handle(),
            back: cx.focus_handle(),
            next: cx.focus_handle(),
            scroll_focus: cx.focus_handle(),
            scroll: ScrollHandle::new(),
        }
    }

    pub(super) fn can_review(&self) -> bool {
        self.expected_types.as_ref().is_none_or(|_| self.mapping.iter().all(Option::is_some))
            && self.mapping.iter().any(Option::is_some)
            && self.target_fields.iter().enumerate().all(|(index, field)| !field.required || self.mapping.contains(&Some(index)))
    }

    pub(super) fn selected(&self) -> impl Iterator<Item = (&str, &str)> {
        self.source_fields.iter().zip(&self.mapping).filter_map(|(source, target)| Some((source.as_str(), self.target_fields[(*target)?].name.as_str())))
    }

    pub(super) fn destination_picker(&self, index: usize, cx: &mut Context<DatabasePage>) -> Option<(Entity<Picker>, Vec<Option<usize>>)> {
        let source = self.source_fields.get(index)?;
        let mut items = Vec::new();
        let mut options = Vec::new();
        if self.expected_types.is_none() || self.mapping[index].is_some() {
            let clear = if self.expected_types.is_some() { t("Clear mapping") } else { t("Skip this field") };
            items.push(pick_item(clear, None));
            options.push(None);
        }
        for (target, field) in self.target_fields.iter().enumerate() {
            let used = self.mapping.iter().enumerate().any(|(row, choice)| row != index && *choice == Some(target));
            if !used
                && self.expected_types.as_ref().is_none_or(|types| types.get(source).is_some_and(|expected| expected.eq_ignore_ascii_case(&field.data_type)))
            {
                items.push(pick_item(&display_text(&field.name), Some(display_text(&field.data_type))));
                options.push(Some(target));
            }
        }
        let title = tf("Destination for {}", &[&display_text(source)]);
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], &title, "", None, cx));
        Some((picker, options))
    }
}

pub(super) fn pick_item(label: &str, detail: Option<String>) -> PickItem {
    PickItem { label: label.to_owned().into(), detail: detail.map(Into::into), keys: None }
}

#[derive(Clone, Copy)]
pub(super) struct Sample<'a> {
    pub(super) rows: usize,
    pub(super) preview: &'a Preview,
}

#[derive(Clone, Copy)]
pub(super) enum Stage<'a> {
    Mapping,
    Reviewed(Sample<'a>),
    Applying,
    Unknown,
}

impl<'a> Stage<'a> {
    fn reviewed(self) -> Option<Sample<'a>> {
        if let Self::Reviewed(sample) = self { Some(sample) } else { None }
    }
}

pub(super) struct Panel<'a> {
    pub(super) prefix: &'static str,
    pub(super) id: u64,
    pub(super) form: &'a Form,
    pub(super) phase: Stage<'a>,
    pub(super) source_label: &'static str,
    pub(super) source_types: Option<&'a std::collections::BTreeMap<String, String>>,
    pub(super) already_matches: bool,
    pub(super) filename: &'a str,
    pub(super) destination: &'a str,
    pub(super) context: &'a str,
    pub(super) available: bool,
    pub(super) write_allowed: bool,
}

impl Panel<'_> {
    fn key(&self, suffix: &str) -> String {
        format!("{}-import-{suffix}", self.prefix)
    }
}

pub(super) fn render(flow: Panel<'_>, action: Handler, p: &Palette, cx: &mut Context<DatabasePage>) -> impl IntoElement {
    let available = flow.available;
    let id = flow.id;
    let panel_id = flow.key("panel");
    let scroll_id = SharedString::from(flow.key("scroll"));
    let title = match flow.phase {
        Stage::Mapping if flow.source_types.is_some() => t("SQLite to PostgreSQL column mapping"),
        Stage::Mapping => t("Map import columns"),
        Stage::Reviewed(_) | Stage::Applying => t("Review import"),
        Stage::Unknown => t("Import outcome unconfirmed"),
    };
    let scroll = flow.form.scroll.clone();
    div()
        .id(SharedString::from(panel_id.clone()))
        .debug_selector({
            let panel_id = panel_id.clone();
            move || panel_id.clone()
        })
        .relative()
        .flex()
        .flex_col()
        .flex_1()
        .min_w_0()
        .min_h_0()
        .child(control(Control::text(t("Database Manager"), panel_id, accesskit::Role::Group, title)))
        .child(
            div()
                .flex()
                .flex_wrap()
                .flex_none()
                .justify_between()
                .items_center()
                .gap(px(8.))
                .p(px(10.))
                .border_b_1()
                .border_color(c(p.border))
                .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(title))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(px(6.))
                        .child(import_button(&flow, action, Action::Close, available, p, cx))
                        .when(matches!(flow.phase, Stage::Reviewed(_)), |row| row.child(import_button(&flow, action, Action::Back, available, p, cx)))
                        .when(matches!(flow.phase, Stage::Mapping), |row| {
                            row.child(import_button(&flow, action, Action::Review, available && flow.form.can_review(), p, cx))
                        })
                        .when(matches!(flow.phase, Stage::Reviewed(_)) && !flow.already_matches, |row| {
                            row.child(import_button(&flow, action, Action::Apply, available && flow.write_allowed, p, cx))
                        }),
                ),
        )
        .child(
            div()
                .id(scroll_id)
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .overflow_y_scroll()
                .track_scroll(&flow.form.scroll)
                .track_focus(&flow.form.scroll_focus)
                .tab_index(0)
                .p(px(10.))
                .gap(px(10.))
                .key_context("DatabaseImport")
                .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                    let key = event.keystroke.key.as_str();
                    if key == "escape" {
                        action(page, id, Action::Close, window, cx);
                        cx.stop_propagation();
                    } else if matches!(key, "pageup" | "pagedown") {
                        let offset = scroll.offset();
                        let direction = if key == "pageup" { 1.0 } else { -1.0 };
                        let y = offset.y + scroll.bounds().size.height * direction;
                        scroll.set_offset(gpui::point(offset.x, y.clamp(-scroll.max_offset().height, px(0.))));
                        window.refresh();
                        cx.stop_propagation();
                    }
                }))
                .child(import_context(&flow, p))
                .when(matches!(flow.phase, Stage::Mapping), |body| body.child(mapping_view(&flow, action, available, p, cx)))
                .when_some(flow.phase.reviewed(), |body, review| body.child(review_view(&flow, review, p))),
        )
}

fn import_context(flow: &Panel<'_>, p: &Palette) -> gpui::Div {
    let context = format!(
        "{} · {} → {} · {} · {}",
        flow.source_label,
        display_text(flow.filename),
        t("Destination table"),
        display_text(flow.destination),
        display_text(flow.context)
    );
    div()
        .relative()
        .child(control(Control::text(t("Database Manager"), flow.key("source-destination"), accesskit::Role::Label, context)))
        .flex()
        .flex_wrap()
        .gap(px(12.))
        .p(px(8.))
        .bg(c(p.surface))
        .border_1()
        .border_color(c(p.border))
        .rounded(px(theme::radius::SM))
        .child(
            div()
                .flex_1()
                .min_w(px(150.))
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(div().text_size(px(text::XXS.0)).text_color(c(p.text_muted)).child(flow.source_label))
                .child(div().min_w_0().truncate().child(display_text(flow.filename))),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(150.))
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(div().text_size(px(text::XXS.0)).text_color(c(p.text_muted)).child(t("Destination table")))
                .child(div().min_w_0().truncate().child(display_text(flow.destination)))
                .child(div().min_w_0().truncate().text_size(px(text::XXS.0)).text_color(c(p.text_muted)).child(display_text(flow.context))),
        )
}

fn mapping_view(flow: &Panel<'_>, action: Handler, enabled: bool, p: &Palette, cx: &mut Context<DatabasePage>) -> gpui::Div {
    let missing = flow.form.target_fields.iter().enumerate().filter(|(index, field)| field.required && !flow.form.mapping.contains(&Some(*index)));
    let missing_labels = missing.map(|(_, field)| display_text(&field.name)).collect::<Vec<_>>().join(", ");
    div()
        .flex()
        .flex_col()
        .gap(px(4.))
        .when(!missing_labels.is_empty(), |body| {
            body.child(div().whitespace_normal().text_color(c(p.text_muted)).child(tf("Required destination columns to map: {}", &[&missing_labels])))
        })
        .children(flow.form.source_fields.iter().enumerate().map(|(index, source)| {
            let source_label = flow
                .source_types
                .and_then(|types| types.get(source))
                .map_or_else(|| display_text(source), |ty| format!("{} ({})", display_text(source), display_text(ty)));
            div()
                .flex()
                .items_center()
                .gap(px(8.))
                .py(px(3.))
                .border_b_1()
                .border_color(c(p.border))
                .child(div().min_w_0().flex_1().truncate().child(source_label))
                .child(div().flex_none().text_color(c(p.text_muted)).child("→"))
                .child(div().min_w_0().flex_1().child(import_button(flow, action, Action::Map(index), enabled, p, cx)))
        }))
}

fn review_view(flow: &Panel<'_>, review: Sample<'_>, p: &Palette) -> gpui::Div {
    let palette = *p;
    let preview = review.preview;
    let rows = review.rows;
    let sample_id = flow.key("sample");
    let mapping = flow.form.selected();
    let impact = if flow.already_matches {
        t("The destination already matches the source. No rows will change.").to_owned()
    } else {
        tn("{} row ready to import", "{} rows ready to import", rows, &[])
    };
    div()
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(
            div()
                .relative()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child(control(Control::text(t("Database Manager"), flow.key("impact"), accesskit::Role::Label, impact.clone())))
                .child(impact),
        )
        .when(flow.source_types.is_none(), |el| {
            el.child(div().text_color(c(p.text_muted)).child(t("Unmapped destination columns use their database defaults.")))
        })
        .child(
            div().flex().flex_wrap().gap(px(8.)).children(
                mapping.map(|(source, target)| div().text_color(c(p.text_muted)).child(format!("{} → {}", display_text(source), display_text(target)))),
            ),
        )
        .when(preview.more_rows, |el| el.child(div().text_color(c(p.text_muted)).child(tf("Showing the first {} rows", &[&preview.rows.len()]))))
        .when(preview.hidden_columns > 0, |el| el.child(div().text_color(c(p.text_muted)).child(tf("{} more columns", &[&preview.hidden_columns]))))
        .child(
            div().id(SharedString::from(sample_id.clone())).debug_selector(move || sample_id.clone()).min_w_0().overflow_x_scroll().child(
                div()
                    .w(px(COLUMN_WIDTH * preview.columns.len() as f32))
                    .flex()
                    .flex_col()
                    .border_1()
                    .border_color(c(p.border))
                    .child(div().flex().bg(c(p.surface)).children(preview.columns.iter().map(|column| grid_cell(display_text(column), false, &palette))))
                    .children(preview.rows.iter().enumerate().map(|(index, row)| {
                        div().flex().when(index % 2 == 1, |row| row.bg(c(p.surface))).children(row.iter().map(|cell| {
                            let text = if matches!(cell, Cell::Text { value, .. } if value.is_empty()) {
                                t("Empty text").to_owned()
                            } else {
                                display_text(&cell_text(cell))
                            };
                            grid_cell(text, matches!(cell, Cell::Null), &palette)
                        }))
                    })),
            ),
        )
}

fn import_button(flow: &Panel<'_>, handler: Handler, action: Action, enabled: bool, p: &Palette, cx: &mut Context<DatabasePage>) -> impl IntoElement {
    let (key, label, focus, primary) = match action {
        Action::Close => (flow.key("close"), t("Return to table").into(), &flow.form.cancel, false),
        Action::Back => (flow.key("back"), t("Edit mapping").into(), &flow.form.back, false),
        Action::Review => (flow.key("review"), t("Review rows").into(), &flow.form.next, true),
        Action::Apply => (flow.key("apply"), t("Import rows…").into(), &flow.form.next, true),
        Action::Map(index) => {
            let label = flow.form.mapping[index].map_or_else(
                || t("Choose destination…").to_owned(),
                |target| {
                    let field = &flow.form.target_fields[target];
                    if flow.source_types.is_some() {
                        format!("{} ({})", display_text(&field.name), display_text(&field.data_type))
                    } else {
                        display_text(&field.name)
                    }
                },
            );
            (flow.key(&format!("map-{index}")), label, &flow.form.mapping_buttons[index], false)
        }
    };
    let id = flow.id;
    let name = if let Action::Map(index) = action {
        let source = &flow.form.source_fields[index];
        if let Some(ty) = flow.source_types.and_then(|types| types.get(source)) {
            format!("{} ({}) → {}", display_text(source), display_text(ty), label)
        } else {
            tf("Map {} · {}", &[&display_text(source), &label])
        }
    } else {
        label.clone()
    };
    let mut semantic = Control::new(t("Database Manager"), key.clone(), accesskit::Role::Button, name).focus(focus.clone());
    semantic.disabled = !enabled;
    let activate = move |page: &mut DatabasePage, window: &mut Window, cx: &mut Context<DatabasePage>| handler(page, id, action, window, cx);
    if enabled {
        semantic = semantic.on_entity(cx.entity().downgrade(), activate);
    }
    let accented = enabled && primary;
    div()
        .id(SharedString::from(key.clone()))
        .debug_selector(move || key.clone())
        .relative()
        .flex()
        .items_center()
        .min_w_0()
        .h(px(28.))
        .px(px(8.))
        .border_1()
        .border_color(c(if accented { p.accent } else { p.border }))
        .rounded(px(theme::radius::SM))
        .track_focus(&focus.clone().tab_stop(enabled))
        .focus(|button| button.border_color(c(if accented { p.on_accent } else { p.accent })))
        .when(accented, |button| button.bg(c(p.accent)).text_color(c(p.on_accent)))
        .when(!enabled, |button| button.text_color(c(p.text_muted)))
        .child(control(semantic))
        .child(div().min_w_0().truncate().child(label))
        .when(enabled, |button| {
            button
                .cursor_pointer()
                .hover(|button| if accented { button.opacity(0.9) } else { button.bg(c(p.surface_hover)) })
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

/// Render a position-only file diagnostic without exposing file data.
pub(super) fn diagnostic(label: &str, row: Option<usize>, field: Option<usize>) -> String {
    match (row, field) {
        (Some(row), Some(field)) => tf("{} Row {}, source field {}.", &[&label, &row, &field]),
        (Some(row), None) => tf("{} Row {}.", &[&label, &row]),
        (None, Some(field)) => tf("{} Source field {}.", &[&label, &field]),
        (None, None) => label.to_owned(),
    }
}
