//! Bounded, in-memory results owned by one SQL document, shared by SQLite and server editors.

use futures::{channel::oneshot, future::Either};
use gpui::{ClickEvent, Context, Div, FocusHandle, KeyDownEvent, Stateful, Window, div, prelude::*, px};

use super::DatabasePage;
use crate::a11y_controls::{Control, control};
use crate::i18n::{t, tf};
use crate::ui::{Palette, c, icon, text};
use crate::workbench::Tooltip;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ScriptPhase {
    Processing,
    Running,
}

impl ScriptPhase {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Processing => t("Processing SQL script…"),
            Self::Running => t("Running SQL script…"),
        }
    }
}

pub(super) async fn wait_for_script<T>(task: gpui::Task<T>, started: oneshot::Receiver<()>, on_start: impl FnOnce()) -> T {
    futures::pin_mut!(task);
    // If completion is already available, publish it directly.
    match futures::future::select(task, started).await {
        Either::Left((result, _)) => result,
        Either::Right((signal, task)) => {
            if signal.is_ok() {
                on_start();
            }
            task.await
        }
    }
}

const LIMIT: usize = database::MAX_SCRIPT_STATEMENTS;
const TAB_WIDTH: f32 = 84.;
const BUTTON_SIZE: f32 = 26.;

struct Entry<T> {
    number: usize,
    value: T,
}

/// A script produces a fresh group in statement order. Individual runs append
/// to their own group, even if the same SQL is run again with different bindings.
pub(super) struct Results<T> {
    entries: Vec<Entry<T>>,
    active: usize,
    script: bool,
    next: usize,
}

#[derive(Clone, Copy)]
pub(super) enum Action {
    Select(usize),
    Close(usize),
}

impl<T> Results<T> {
    pub(super) fn run(slot: &mut Option<Self>, value: T) {
        let group = slot.get_or_insert_with(|| Self { entries: Vec::new(), active: 0, script: false, next: 1 });
        if group.script {
            group.entries.clear();
            group.script = false;
            group.next = 1;
        }
        if group.entries.len() >= LIMIT {
            group.entries.remove(0);
        }
        group.active = group.entries.len();
        group.entries.push(Entry { number: group.next, value });
        group.next += 1;
    }

    pub(super) fn script(values: impl IntoIterator<Item = T>) -> Option<Self> {
        let entries: Vec<_> = values.into_iter().take(LIMIT).enumerate().map(|(i, value)| Entry { number: i + 1, value }).collect();
        (!entries.is_empty()).then_some(Self { entries, active: 0, script: true, next: 1 })
    }

    pub(super) fn is_script(&self) -> bool {
        self.script
    }
    pub(super) fn active(&self) -> &T {
        &self.entries[self.active].value
    }
    pub(super) fn active_mut(&mut self) -> &mut T {
        &mut self.entries[self.active].value
    }

    pub(super) fn active_title(&self, tab: impl std::fmt::Display) -> String {
        let document = format!("{} {tab}", t("SQL"));
        if self.entries.len() == 1 { document } else { format!("{document} · {}", tf("Result {}", &[&self.entries[self.active].number])) }
    }

    pub(super) fn other_results(&self, tab: impl std::fmt::Display) -> impl Iterator<Item = (String, &T)> {
        let document = format!("{} {tab}", t("SQL"));
        self.entries
            .iter()
            .enumerate()
            .filter(|(index, _)| *index != self.active)
            .map(move |(_, entry)| (format!("{document} · {}", tf("Result {}", &[&entry.number])), &entry.value))
    }

    pub(super) fn iter_mut(&mut self) -> impl Iterator<Item = &mut T> {
        self.entries.iter_mut().map(|entry| &mut entry.value)
    }

    #[cfg(test)]
    pub(super) fn iter(&self) -> impl DoubleEndedIterator<Item = &T> {
        self.entries.iter().map(|entry| &entry.value)
    }

    pub(super) fn apply(&mut self, action: Action) -> bool {
        match action {
            Action::Select(index) if index < self.entries.len() && index != self.active => self.active = index,
            Action::Close(number) if self.entries.len() > 1 => {
                let Some(index) = self.entries.iter().position(|entry| entry.number == number) else { return false };
                self.entries.remove(index);
                if index < self.active || self.active == self.entries.len() {
                    self.active -= 1;
                }
            }
            _ => return false,
        }
        true
    }

    pub(super) fn selection(&self, enabled: bool) -> Selection {
        Selection { active: self.active, number: self.entries[self.active].number, count: self.entries.len(), enabled }
    }
}

pub(super) struct Controls {
    previous: FocusHandle,
    next: FocusHandle,
    close: FocusHandle,
    tabs: FocusHandle,
    scroll: gpui::ScrollHandle,
    last: std::cell::Cell<Option<(usize, usize)>>,
}

#[derive(Clone, Copy)]
pub(super) struct Selection {
    pub(super) active: usize,
    number: usize,
    pub(super) count: usize,
    enabled: bool,
}

#[derive(Clone, Copy)]
enum Direction {
    Previous,
    Next,
    Close,
}

impl Direction {
    fn from_key(key: &str) -> Option<Self> {
        match key {
            "left" => Some(Self::Previous),
            "right" => Some(Self::Next),
            _ => None,
        }
    }
}

impl Selection {
    fn destination(self, direction: Direction) -> Option<Action> {
        if !self.enabled || self.active >= self.count {
            return None;
        }
        match direction {
            Direction::Previous => self.active.checked_sub(1).map(Action::Select),
            Direction::Next => (self.active + 1 < self.count).then_some(Action::Select(self.active + 1)),
            Direction::Close => (self.count > 1).then_some(Action::Close(self.number)),
        }
    }
}

impl Controls {
    pub(super) fn new(cx: &Context<DatabasePage>) -> Self {
        Self {
            previous: cx.focus_handle(),
            next: cx.focus_handle(),
            close: cx.focus_handle(),
            tabs: cx.focus_handle(),
            scroll: gpui::ScrollHandle::new(),
            last: Default::default(),
        }
    }

    pub(super) fn render<T>(
        &self,
        group: &Results<T>,
        enabled: bool,
        statement: impl Fn(&T) -> &str,
        p: &Palette,
        cx: &mut Context<DatabasePage>,
        select: impl Fn(&mut DatabasePage, Action, &mut Window, &mut Context<DatabasePage>) + Copy + 'static,
    ) -> Option<Stateful<Div>> {
        let state = group.selection(enabled);
        if state.count < 2 || state.active >= state.count {
            return None;
        }
        let label = tf("Result {} of {}", &[&(state.active + 1), &state.count]);
        let current = (state.active, group.entries[state.active].number);
        let reveal = self.last.replace(Some(current)) != Some(current);
        let scroll = self.scroll.clone();
        let list = "sql-results-selector";
        let tabs = group.entries.iter().enumerate().map(|(index, entry)| {
            let active = index == state.active;
            let number = entry.number;
            let key = format!("sql-result-tab-{index}");
            let name = tf("Result {}", &[&entry.number]);
            let tip: String = statement(&entry.value).trim().chars().take(160).collect();
            let mut semantic = Control::new(t("Database Manager"), key, accesskit::Role::Tab, name.clone()).child_of(list).selected(active).description(&tip);
            if active {
                semantic = semantic.focus(self.tabs.clone());
            }
            semantic.disabled = !enabled;
            if enabled {
                semantic = semantic.on_entity(cx.entity().downgrade(), move |page, window, cx| select(page, Action::Select(index), window, cx));
            }
            div()
                .id(("sql-result-tab", index))
                .debug_selector(move || format!("sql-result-tab-{index}"))
                .relative()
                .flex_none()
                .flex()
                .h(px(BUTTON_SIZE))
                .w(px(TAB_WIDTH))
                .items_center()
                .justify_center()
                .overflow_hidden()
                .whitespace_nowrap()
                .border_b_2()
                .border_color(if active { c(p.accent).into() } else { gpui::transparent_black() })
                .rounded_t(px(theme::radius::SM))
                .text_size(px(text::XS.0))
                .text_color(c(if active { p.text } else { p.text_muted }))
                .when(active, |tab| tab.bg(c(p.surface_active)).font_weight(gpui::FontWeight::SEMIBOLD))
                .child(control(semantic))
                .child(name)
                .tooltip(move |_, cx| cx.new(|_| Tooltip(tip.clone().into())).into())
                .when(enabled, |tab| {
                    tab.cursor_pointer()
                        .hover(|tab| tab.bg(c(p.surface_hover)))
                        .on_mouse_up(
                            gpui::MouseButton::Middle,
                            cx.listener(move |page, _, window, cx| {
                                cx.stop_propagation();
                                select(page, Action::Close(number), window, cx);
                            }),
                        )
                        .on_click(cx.listener(move |page, _: &ClickEvent, window, cx| select(page, Action::Select(index), window, cx)))
                })
        });
        Some(
            div()
                .id(list)
                .debug_selector(|| list.into())
                .relative()
                .flex()
                // Reserve three labels before wrapping the row count and actions.
                .w(px(TAB_WIDTH * 3. + BUTTON_SIZE * 3. + 2.))
                .flex_grow()
                .min_w_0()
                .items_center()
                .child(control(Control::text(t("Database Manager"), list, accesskit::Role::TabList, t("Query results"))))
                .child(control(Control::text(t("Database Manager"), "sql-result-index", accesskit::Role::Status, &label)))
                .child(
                    gpui::canvas(
                        move |bounds, _, _| {
                            // ScrollHandle::scroll_to_item uses the preceding frame's bounds,
                            // which may not include a just-appended tab or the resized viewport.
                            let available = bounds.size.width - px(BUTTON_SIZE * 3. + 2.);
                            if reveal || available + px(2.) < scroll.bounds().size.width {
                                let start = px(state.active as f32 * TAB_WIDTH);
                                let mut offset = scroll.offset();
                                offset.x = offset.x.max(-start).min(available - start - px(TAB_WIDTH));
                                scroll.set_offset(offset);
                            }
                        },
                        |_, (), _, _| {},
                    )
                    .absolute()
                    .size_full(),
                )
                .child(self.button(state, Direction::Previous, p, cx, select))
                .child(
                    div()
                        .id("sql-result-tabs")
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .overflow_x_scroll()
                        .track_scroll(&self.scroll)
                        .track_focus(&self.tabs.clone().tab_stop(enabled))
                        .border_1()
                        .border_color(gpui::transparent_black())
                        .focus(|bar| bar.border_color(c(p.accent)))
                        .children(tabs),
                )
                .child(self.button(state, Direction::Next, p, cx, select))
                .child(self.button(state, Direction::Close, p, cx, select))
                .on_key_down(cx.listener(move |page, event: &KeyDownEvent, window, cx| {
                    if !enabled || event.keystroke.modifiers.modified() {
                        return;
                    }
                    let action = match event.keystroke.key.as_str() {
                        "home" => Some(Action::Select(0)),
                        "end" => Some(Action::Select(state.count - 1)),
                        "delete" | "backspace" => state.destination(Direction::Close),
                        key => {
                            let Some(direction) = Direction::from_key(key) else { return };
                            state.destination(direction)
                        }
                    };
                    cx.stop_propagation();
                    if let Some(action) = action {
                        select(page, action, window, cx)
                    }
                })),
        )
    }

    fn button(
        &self,
        state: Selection,
        direction: Direction,
        p: &Palette,
        cx: &Context<DatabasePage>,
        select: impl Fn(&mut DatabasePage, Action, &mut Window, &mut Context<DatabasePage>) + Copy + 'static,
    ) -> Stateful<Div> {
        let (id, label, arrow, focus) = match direction {
            Direction::Previous => ("sql-result-previous", t("Previous result"), "arrow-left", &self.previous),
            Direction::Close => ("sql-result-close", t("Close current result"), "x", &self.close),
            Direction::Next => ("sql-result-next", t("Next result"), "arrow-right", &self.next),
        };
        let destination = state.destination(direction);
        let mut semantic = Control::new(t("Database Manager"), id, accesskit::Role::Button, label).focus(focus.clone());
        semantic.disabled = destination.is_none();
        if let Some(action) = destination {
            semantic = semantic.on_entity(cx.entity().downgrade(), move |page, window, cx| select(page, action, window, cx));
        }
        div()
            .id(id)
            .debug_selector(move || id.into())
            .relative()
            .flex()
            .flex_none()
            .items_center()
            .justify_center()
            .size(px(BUTTON_SIZE))
            .rounded(px(theme::radius::SM))
            .border_1()
            .border_color(c(p.border))
            .track_focus(&focus.clone().tab_stop(destination.is_some()))
            .focus(|button| button.border_color(c(p.accent)))
            .child(control(semantic))
            .child(icon(arrow, 14., if destination.is_some() { p.text } else { p.text_muted }))
            .tooltip(move |_, cx| cx.new(|_| Tooltip(label.into())).into())
            .when_some(destination, |button, action| {
                button
                    .cursor_pointer()
                    .hover(|button| button.bg(c(p.surface_hover)))
                    .on_click(cx.listener(move |page, event: &ClickEvent, window, cx| {
                        if !event.is_keyboard() {
                            select(page, action, window, cx);
                        }
                    }))
                    .on_key_down(cx.listener(move |page, event: &KeyDownEvent, window, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            cx.stop_propagation();
                            select(page, action, window, cx);
                        }
                    }))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_by_number_keeps_the_active_preview_and_ignores_stale_closes() {
        let mut group = Results::script(["a", "b", "c", "d"]).unwrap();
        assert!(group.apply(Action::Select(1)));
        assert!(group.apply(Action::Close(3)));
        assert!(!group.apply(Action::Close(3)));
        assert_eq!(*group.active(), "b");
        assert!(group.apply(Action::Close(1)));
        assert_eq!(*group.active(), "b");
        assert!(group.apply(Action::Close(2)));
        assert_eq!(*group.active(), "d");
        assert!(!group.apply(Action::Close(4)));
    }
}
