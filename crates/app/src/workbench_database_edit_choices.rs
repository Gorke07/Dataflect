//! Choice controls shown within the active Data tab.

use std::time::{Duration, Instant};

use super::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Scope {
    Local(u64),
    Server(gpui::EntityId, u64),
}

#[derive(Clone)]
pub(super) struct OptionRow {
    label: String,
    detail: Option<String>,
}

impl OptionRow {
    pub(super) fn new(label: &str, detail: Option<String>) -> Self {
        Self { label: label.into(), detail }
    }
}

pub(super) struct Choices {
    pub(super) title: &'static str,
    pub(super) rows: Vec<OptionRow>,
    pub(super) selected: Option<usize>,
}

pub(super) struct ActiveChoices {
    scope: Scope,
    view: Entity<ChoiceList>,
    _subscription: Subscription,
}

struct ChoiceList {
    choices: Choices,
    selected: usize,
    focus: FocusHandle,
    scroll: gpui::ScrollHandle,
    typeahead: Option<(String, Instant)>,
    _blur: Subscription,
}

enum ChoiceEvent {
    Select(usize),
    Cancel,
    Blur,
}

impl gpui::EventEmitter<ChoiceEvent> for ChoiceList {}

impl DatabasePage {
    pub(super) fn show_edit_choices(
        &mut self,
        scope: Scope,
        choices: Choices,
        confirm: impl FnOnce(&mut Self, usize, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if choices.rows.is_empty() {
            return;
        }
        let return_focus = window.focused(cx).unwrap_or_else(|| self.tab_focus.clone());
        let view = cx.new(|cx| {
            let focus = cx.focus_handle();
            let blur = cx.on_focus_out(&focus, window, |_, _, _, cx| cx.emit(ChoiceEvent::Blur));
            let selected = choices.selected.unwrap_or_default().min(choices.rows.len() - 1);
            let scroll = gpui::ScrollHandle::new();
            scroll.scroll_to_item(selected);
            ChoiceList { choices, selected, focus, scroll, typeahead: None, _blur: blur }
        });
        let mut confirm = Some(confirm);
        let subscription = cx.subscribe_in(&view, window, move |page, view, event: &ChoiceEvent, window, cx| {
            if page.edit_choices.as_ref().is_none_or(|active| &active.view != view) {
                return;
            }
            page.edit_choices = None;
            if !matches!(event, ChoiceEvent::Blur) {
                window.focus(&return_focus);
            }
            if let ChoiceEvent::Select(index) = event
                && let Some(confirm) = confirm.take()
            {
                confirm(page, *index, window, cx);
            }
            cx.notify();
        });
        window.focus(&view.read(cx).focus);
        self.edit_choices = Some(ActiveChoices { scope, view, _subscription: subscription });
        cx.notify();
    }

    pub(super) fn edit_choice_workspace(&self, scope: Scope, grid: AnyElement, p: &Palette) -> AnyElement {
        let Some(choice) = self.edit_choices.as_ref().filter(|choice| choice.scope == scope) else { return grid };
        let compact = self.workspace_width.get().is_some_and(|width| width < px(900.));
        let panel = div()
            .flex()
            .flex_col()
            .flex_none()
            .min_h_0()
            .border_color(c(p.border))
            .when_else(compact, |panel| panel.h(px(145.)).border_t_1(), |panel| panel.w(px(288.)).border_l_1())
            .child(choice.view.clone());
        inspector::row_workspace(grid, panel.into_any_element(), compact)
    }
}

impl ChoiceList {
    fn key_down(&mut self, event: &gpui::KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let count = self.choices.rows.len();
        let keystroke = &event.keystroke;
        match keystroke.key.as_str() {
            "escape" => cx.emit(ChoiceEvent::Cancel),
            "enter" | "space" => cx.emit(ChoiceEvent::Select(self.selected)),
            "up" => self.selected = (self.selected + count - 1) % count,
            "down" => self.selected = (self.selected + 1) % count,
            "home" => self.selected = 0,
            "end" => self.selected = count - 1,
            _ => {
                if keystroke.modifiers.platform || keystroke.modifiers.control || keystroke.modifiers.alt {
                    return;
                }
                let Some(text) = keystroke.key_char.as_deref().or_else(|| (keystroke.key.len() == 1).then_some(keystroke.key.as_str())) else { return };
                if text.chars().any(char::is_control) {
                    return;
                }
                let now = Instant::now();
                let mut query = self
                    .typeahead
                    .take()
                    .filter(|(_, last)| now.duration_since(*last) < Duration::from_millis(850))
                    .map_or_else(String::new, |(query, _)| query);
                query.push_str(&text.to_lowercase());
                if let Some(index) = self.choices.rows.iter().position(|option| option.label.to_lowercase().starts_with(&query)) {
                    self.selected = index;
                    self.typeahead = Some((query, now));
                }
            }
        }
        cx.stop_propagation();
        self.scroll.scroll_to_item(self.selected);
        cx.notify();
    }
}

impl gpui::Render for ChoiceList {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *palette(cx);
        let scope = t("Database Manager");
        let title = self.choices.title;
        let selected = self.selected;
        div()
            .id("database-edit-choices")
            .debug_selector(|| "database-edit-choices".into())
            .relative()
            .track_focus(&self.focus.clone().tab_stop(true))
            .on_key_down(cx.listener(Self::key_down))
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .px(px(8.))
            .py(px(5.))
            .gap(px(4.))
            .bg(c(p.surface))
            .child(control(Control::text(scope, "database-edit-choices", accesskit::Role::ListBox, title).focus(self.focus.clone())))
            .child(
                div().flex().justify_between().items_center().child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(title)).child(
                    div()
                        .id("database-edit-choice-cancel")
                        .relative()
                        .px(px(6.))
                        .cursor_pointer()
                        .hover(move |button| button.bg(c(p.surface_hover)))
                        .child(control(
                            Control::text(scope, "database-edit-choice-cancel", accesskit::Role::Button, t("Cancel"))
                                .on_entity(cx.entity().downgrade(), |_, _, cx| cx.emit(ChoiceEvent::Cancel)),
                        ))
                        .child(t("Cancel"))
                        .on_click(cx.listener(|_, _, _, cx| cx.emit(ChoiceEvent::Cancel))),
                ),
            )
            .child(div().id("database-edit-choice-list").flex().flex_col().flex_1().min_h_0().overflow_y_scroll().track_scroll(&self.scroll).children(
                self.choices.rows.iter().enumerate().map(|(index, row)| {
                    let label = Control::text(scope, format!("database-edit-choice-{index}"), accesskit::Role::ListBoxOption, &row.label)
                        .child_of("database-edit-choices")
                        .selected(index == selected)
                        .on_entity(cx.entity().downgrade(), move |_, _, cx| cx.emit(ChoiceEvent::Select(index)));
                    let label = if let Some(detail) = &row.detail { label.description(detail.clone()) } else { label };
                    div()
                        .id(("database-edit-choice", index))
                        .debug_selector(move || format!("database-edit-choice-{index}"))
                        .relative()
                        .flex()
                        .flex_none()
                        .items_center()
                        .h(px(24.))
                        .gap(px(10.))
                        .px(px(6.))
                        .cursor_pointer()
                        .border_l_2()
                        .border_color(gpui::transparent_black())
                        .when(index == selected, |row| row.bg(c(p.surface_active)).border_color(c(p.accent)))
                        .hover(move |row| row.bg(c(p.surface_hover)))
                        .child(control(label))
                        .child(div().min_w_0().when(row.detail.is_some(), |label| label.max_w(gpui::relative(0.45))).truncate().child(row.label.clone()))
                        .children(row.detail.clone().map(|detail| div().min_w_0().flex_1().truncate().text_color(c(p.text_muted)).child(detail)))
                        .on_click(cx.listener(move |_, _, _, cx| cx.emit(ChoiceEvent::Select(index))))
                }),
            ))
    }
}
