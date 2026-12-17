//! Review a bounded set of row differences without leaving the active table.

use super::*;
use driver::DisplayValue;
use model::RowDifference;

const FILTERS: [Option<DifferenceKind>; 4] = [None, Some(DifferenceKind::SourceOnly), Some(DifferenceKind::TargetOnly), Some(DifferenceKind::Changed)];

#[derive(Clone, Copy)]
pub(super) enum Action {
    Close,
    Filter(usize),
    Row(usize),
}

fn kind_label(kind: DifferenceKind) -> &'static str {
    match kind {
        DifferenceKind::SourceOnly => t("Only in source"),
        DifferenceKind::TargetOnly => t("Only in target"),
        DifferenceKind::Changed => t("Changed"),
    }
}

impl DatabasePage {
    pub(in crate::workbench::database_glue::postgres) fn render_data_comparison(
        &self,
        report: &Report,
        compact: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        if let Some(transfer) = &report.transfer
            && !transfer.selecting()
        {
            return self.render_data_transfer(report, transfer, p, cx);
        }
        let comparison = &report.comparison;
        let id = report.id;
        let title = t("Compare table data");
        let list = self.data_difference_list(report, p, cx);
        let detail = data_difference_detail(report, p);
        let compact_review = report.transfer.as_ref().filter(|transfer| compact && transfer.write_allowed(&self.postgres.policy));
        div()
            .id("postgres-data-comparison")
            .debug_selector(|| "postgres-data-comparison".into())
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    page.activate_data_comparison(id, Action::Close, window, cx);
                }
            }))
            .child(control(Control::new(t("Database Manager"), "postgres-data-comparison", accesskit::Role::Group, title)))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .flex_wrap()
                    .items_center()
                    .justify_between()
                    .gap(px(6.))
                    .px(px(10.))
                    .py(px(5.))
                    .border_b_1()
                    .border_color(c(p.border))
                    .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(title))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(6.))
                            .when_some(compact_review, |bar, transfer| bar.child(self.data_transfer_review_button(report, transfer, p, cx)))
                            .child(self.data_report_button(report, Action::Close, p, cx)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(7.))
                    .px(px(10.))
                    .py(px(7.))
                    .child(structure_ui::comparison_endpoints(&report.source, &report.target, p))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(px(5.))
                            .children(FILTERS.iter().enumerate().map(|(index, _)| self.data_report_button(report, Action::Filter(index), p, cx)))
                            .child(div().px(px(4.)).text_color(c(p.text_muted)).child(tf("Unchanged · {}", &[&comparison.unchanged]))),
                    )
                    .when(comparison.target_deletion_unverified, |header| {
                        let label = t("Target-only rows are kept because safe deletion could not be verified.");
                        header.child(
                            div().id("postgres-data-deletion-unverified").relative().text_color(c(p.text_muted)).child(label).child(control(Control::text(
                                t("Database Manager"),
                                "postgres-data-deletion-unverified",
                                accesskit::Role::Status,
                                label,
                            ))),
                        )
                    })
                    .when_some(report.transfer.as_ref(), |header, transfer| {
                        let managed = transfer.managed_target_environment(&self.postgres.policy);
                        let header = header.when_some(managed, |header, environment| {
                            header.child(div().text_color(c(p.text_muted)).child(tf("Managed target environment · {}", &[&environment.label()])))
                        });
                        if transfer.write_allowed(&self.postgres.policy) {
                            header.child(self.data_transfer_selection(report, transfer, compact, p, cx))
                        } else {
                            header.child(div().text_color(c(p.text_muted)).child(t("Managed database policy blocks writes for this environment.")))
                        }
                    })
                    .when(
                        report.selected.is_some_and(|index| {
                            let row = &comparison.differences[index];
                            !comparison.paged && !comparison.target_deletion_unverified && row.kind == DifferenceKind::TargetOnly && !row.can_transfer()
                        }),
                        |header| header.child(div().text_color(c(p.text_muted)).child(t("This target row is unavailable for selected deletion."))),
                    )
                    .child(div().text_color(c(p.text_muted)).child(if comparison.paged {
                        t("Each table is read in pages up to its initial highest key. Changes during the scan can affect the result.")
                    } else {
                        t("Each side shows rows visible to its connection in a separate snapshot.")
                    }))
                    .when(comparison.paged, |header| {
                        header.child(div().text_color(c(p.text_muted)).child(if report.transfer.is_some() {
                            t("The preview shows primary keys. Transfer supports inserts and updates.")
                        } else {
                            t("Read-only comparison. The preview shows primary keys.")
                        }))
                    })
                    .when(comparison.omitted > 0, |header| {
                        header.child(div().text_color(c(p.text_muted)).child(tn(
                            "{} difference omitted from this preview.",
                            "{} differences omitted from this preview.",
                            comparison.omitted,
                            &[],
                        )))
                    }),
            )
            .child(
                div()
                    .flex()
                    .when(compact, |panes| panes.flex_col())
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .border_t_1()
                    .border_color(c(p.border))
                    .child(
                        div()
                            .flex()
                            .min_h_0()
                            .min_w_0()
                            .border_color(c(p.border))
                            .when(compact, |pane| pane.flex_1().border_b_1())
                            .when(!compact, |pane| pane.w(px(228.)).flex_none().border_r_1())
                            .child(list),
                    )
                    .child(detail),
            )
            .into_any_element()
    }

    pub(super) fn data_report_button(&self, report: &Report, action: Action, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let comparison = &report.comparison;
        let (selector, label, focus, active) = match action {
            Action::Close => ("postgres-data-comparison-close", t("Back to table").to_owned(), &report.close, false),
            Action::Filter(index) => {
                let (selector, name, count) = match FILTERS[index] {
                    None => ("postgres-data-filter-all", t("All differences"), comparison.source_only + comparison.target_only + comparison.changed),
                    Some(DifferenceKind::SourceOnly) => ("postgres-data-filter-source", kind_label(DifferenceKind::SourceOnly), comparison.source_only),
                    Some(DifferenceKind::TargetOnly) => ("postgres-data-filter-target", kind_label(DifferenceKind::TargetOnly), comparison.target_only),
                    Some(DifferenceKind::Changed) => ("postgres-data-filter-changed", kind_label(DifferenceKind::Changed), comparison.changed),
                };
                (selector, format!("{name} · {count}"), &report.filter_focus[index], FILTERS[index] == report.filter)
            }
            Action::Row(_) => unreachable!("row selection uses the difference list"),
        };
        let id = report.id;
        let activate = move |page: &mut DatabasePage, window: &mut Window, cx: &mut Context<DatabasePage>| {
            page.activate_data_comparison(id, action, window, cx);
        };
        let accessible = Control::new(t("Database Manager"), selector, accesskit::Role::Button, label.clone())
            .focus(focus.clone())
            .on_entity(cx.entity().downgrade(), activate);
        let accessible = if matches!(action, Action::Filter(_)) { accessible.toggled(active) } else { accessible };
        div()
            .id(selector)
            .debug_selector(move || selector.into())
            .relative()
            .track_focus(&focus.clone().tab_stop(true))
            .flex()
            .items_center()
            .h(px(26.))
            .px(px(8.))
            .rounded(px(theme::radius::SM))
            .border_1()
            .border_color(c(if active { p.accent } else { p.border }))
            .when(active, |button| button.bg(c(p.surface_hover)).font_weight(gpui::FontWeight::SEMIBOLD))
            .focus(|button| button.border_color(c(p.accent)))
            .cursor_pointer()
            .hover(|button| button.bg(c(p.surface_hover)))
            .child(control(accessible))
            .child(label)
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
    }

    fn data_difference_list(&self, report: &Report, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let id = report.id;
        let panel = div()
            .id("postgres-data-difference-list")
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .track_focus(&report.list_focus.clone().tab_stop(true))
            .border_1()
            .border_color(c(p.border))
            .focus(|list| list.border_color(c(p.accent)))
            .track_scroll(&report.list_scroll)
            .overflow_y_scroll()
            .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                let Some(report) = page.postgres.data_report.as_ref().filter(|report| report.id == id) else { return };
                if event.keystroke.key == "space"
                    && let Some(index) = report.selected
                {
                    cx.stop_propagation();
                    page.activate_data_transfer(id, transfer::Action::Toggle(index), window, cx);
                    return;
                }
                let next = match event.keystroke.key.as_str() {
                    "up" => report.visible_rows().take_while(|index| Some(*index) != report.selected).last(),
                    "down" => report.visible_rows().find(|index| report.selected.is_none_or(|selected| *index > selected)),
                    "home" => report.visible_rows().next(),
                    "end" => report.visible_rows().last(),
                    _ => return,
                };
                cx.stop_propagation();
                if let Some(next) = next {
                    page.activate_data_comparison(id, Action::Row(next), window, cx);
                }
            }));
        if report.selected.is_none() {
            let label = if report.comparison.differences.is_empty() { t("The visible rows match.") } else { t("No rows in this preview match the filter.") };
            return panel.child(div().p(px(8.)).text_color(c(p.text_muted)).child(label));
        }

        panel.children(report.visible_rows().map(|index| {
            let row = &report.comparison.differences[index];
            let label = row.key.iter().take(3).map(|value| cell_label(Some(value))).collect::<Vec<_>>().join(" · ");
            let label = if row.key.len() > 3 { format!("{label} · …") } else { label };
            let status = if report.transfer.as_ref().is_some_and(|transfer| transfer.selected.contains(&index)) {
                tf("{} · Selected for transfer", &[&kind_label(row.kind)])
            } else {
                kind_label(row.kind).to_owned()
            };
            let selector = format!("postgres-data-row-{index}");
            let debug = selector.clone();
            let selected = report.selected == Some(index);
            let activate = move |page: &mut DatabasePage, window: &mut Window, cx: &mut Context<DatabasePage>| {
                page.activate_data_comparison(id, Action::Row(index), window, cx);
            };
            div()
                .id(SharedString::from(selector.clone()))
                .debug_selector(move || debug.clone())
                .relative()
                .flex()
                .flex_col()
                .flex_none()
                .min_w_0()
                .px(px(8.))
                .py(px(4.))
                .border_b_1()
                .border_color(c(p.border))
                .cursor_pointer()
                .when(selected, |item| item.bg(c(p.surface_hover)))
                .hover(|item| item.bg(c(p.surface_hover)))
                .child(control(
                    Control::new(t("Database Manager"), selector, accesskit::Role::Button, format!("{status} · {label}"))
                        .selected(selected)
                        .on_entity(cx.entity().downgrade(), activate),
                ))
                .child(div().truncate().font_family(ui::MONO_FONT).child(label))
                .child(div().text_color(c(p.text_muted)).child(status))
                .on_click(cx.listener(move |page, _, window, cx| activate(page, window, cx)))
        }))
    }

    pub(super) fn activate_data_comparison(&mut self, id: u64, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        if !self.document_switch_allowed(cx) {
            return;
        }
        let Some(report) = self.postgres.data_report.as_ref().filter(|report| report.id == id) else { return };
        let Some(session) = self.compare_session(report.owner, cx).filter(|session| report.scope.current(session)) else { return };
        if matches!(action, Action::Close) {
            let focus = session.focus_handle(cx);
            self.postgres.clear_comparison_reports();
            window.focus(&focus);
            cx.notify();
            return;
        }
        let Some(report) = self.postgres.data_report.as_mut() else { return };
        let top = gpui::point(px(0.), px(0.));
        match action {
            Action::Filter(index) => {
                report.filter = FILTERS[index];
                let selected = report.visible_rows().next();
                report.selected = selected;
                report.list_scroll.set_offset(top);
                window.focus(&report.filter_focus[index]);
            }
            Action::Row(index) => {
                let position = report.visible_rows().position(|item| item == index);
                let Some(position) = position else { return };
                report.selected = Some(index);
                report.list_scroll.scroll_to_item(position);
                window.focus(&report.list_focus);
            }
            Action::Close => unreachable!("handled above"),
        }
        report.detail_scroll.set_offset(top);
        cx.notify();
    }
}

fn data_difference_detail(report: &Report, p: &Palette) -> impl IntoElement {
    let column = |label: String| div().flex_1().flex_basis(px(0.)).min_w_0().whitespace_normal().child(label);
    let scroll = report.detail_scroll.clone();
    let panel = div()
        .id("postgres-data-difference-detail")
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .track_focus(&report.detail_focus.clone().tab_stop(report.selected.is_some()))
        .border_1()
        .border_color(c(p.border))
        .focus(|panel| panel.border_color(c(p.accent)))
        .track_scroll(&report.detail_scroll)
        .overflow_y_scroll()
        .on_key_down(move |event: &gpui::KeyDownEvent, window, cx| scroll_data_report(&scroll, event, window, cx))
        .p(px(8.))
        .gap(px(5.));
    let Some(RowDifference { key, kind, cells, omitted_cells, .. }) = report.selected.and_then(|index| report.comparison.differences.get(index)) else {
        return panel;
    };

    panel
        .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(kind_label(*kind)))
        .children(report.comparison.key_columns.iter().zip(key).map(|(name, value)| {
            div()
                .flex()
                .gap(px(6.))
                .child(column(display_text(name)).text_color(c(p.text_muted)))
                .child(div().flex_1().flex_basis(px(0.)).min_w_0().whitespace_normal().font_family(ui::MONO_FONT).child(cell_label(Some(value))))
        }))
        .when(!cells.is_empty(), |panel| {
            panel.child(
                div()
                    .flex()
                    .gap(px(8.))
                    .py(px(4.))
                    .border_b_1()
                    .border_color(c(p.border))
                    .text_color(c(p.text_muted))
                    .child(column(t("Column").to_owned()))
                    .child(column(t("Source").to_owned()))
                    .child(column(t("Target").to_owned())),
            )
        })
        .children(cells.iter().map(|cell| {
            div()
                .flex()
                .flex_none()
                .gap(px(8.))
                .py(px(4.))
                .border_b_1()
                .border_color(c(p.border))
                .child(column(display_text(&cell.column)))
                .child(column(cell_label(cell.source.as_ref())).font_family(ui::MONO_FONT))
                .child(column(cell_label(cell.target.as_ref())).font_family(ui::MONO_FONT))
        }))
        .when(
            cells.iter().any(|cell| {
                cell.source == cell.target
                    && matches!(cell.source, Some(DisplayValue::Text { truncated: true, .. } | DisplayValue::Blob { truncated: true, .. }))
            }),
            |panel| panel.child(div().text_color(c(p.text_muted)).child(t("Some values differ beyond the visible preview."))),
        )
        .when(*omitted_cells > 0, |panel| {
            panel.child(div().text_color(c(p.text_muted)).child(tn("{} cell omitted from this row.", "{} cells omitted from this row.", *omitted_cells, &[])))
        })
}

pub(super) fn scroll_data_report(scroll: &ScrollHandle, event: &gpui::KeyDownEvent, window: &mut Window, cx: &mut App) {
    let offset = scroll.offset();
    let end = -scroll.max_offset().height;
    let page = scroll.bounds().size.height;
    let y = match event.keystroke.key.as_str() {
        "up" => offset.y + px(24.),
        "down" => offset.y - px(24.),
        "pageup" => offset.y + page,
        "pagedown" => offset.y - page,
        "home" => px(0.),
        "end" => end,
        _ => return,
    };
    scroll.set_offset(gpui::point(offset.x, y.clamp(end, px(0.))));
    window.refresh();
    cx.stop_propagation();
}

pub(super) fn cell_label(value: Option<&DisplayValue>) -> String {
    match value {
        None => t("No row").to_owned(),
        Some(DisplayValue::Null) => t("SQL NULL").to_owned(),
        Some(DisplayValue::Text { value, truncated: false }) if value.is_empty() => t("Empty text").to_owned(),
        Some(DisplayValue::Text { value, truncated }) => {
            let preview = display_text(value).replace('\n', "↵").replace('\r', "␍").replace('\0', "␀").replace('\t', "⇥");
            if *truncated { format!("{preview}…") } else { preview }
        }
        Some(DisplayValue::Blob { hex, truncated }) => {
            let tail = if *truncated { "…" } else { "" };
            format!("0x{hex}{tail}")
        }
    }
}
