//! Interactive outline and estimates for a completed SQL explain operation.

use std::{collections::HashSet, sync::Arc};

use gpui::{App, ElementId, FocusHandle, RenderOnce, ScrollStrategy, UniformListScrollHandle};

use super::{query_plan::Plan, *};

#[derive(IntoElement)]
pub(super) struct View {
    pub(super) key: ElementId,
    pub(super) title: String,
    pub(super) title_id: &'static str,
    pub(super) count_id: &'static str,
    pub(super) count_label: String,
    pub(super) count_status: String,
    pub(super) plan: Plan,
    pub(super) raw: AnyElement,
    pub(super) controls: Option<AnyElement>,
    pub(super) palette: Palette,
}

struct Navigation {
    selected: u32,
    collapsed: HashSet<u32>,
    raw: bool,
    scroll: UniformListScrollHandle,
    tree_focus: FocusHandle,
    mode_focus: FocusHandle,
}

#[derive(Clone)]
struct Entry {
    step: usize,
    depth: usize,
    branch: bool,
}

fn visible(plan: &Plan, collapsed: &HashSet<u32>) -> Vec<Entry> {
    let mut visible = Vec::new();
    let mut ancestors = Vec::new();
    for (index, step) in plan.steps.iter().enumerate() {
        while ancestors.last().is_some_and(|&(id, _)| Some(id) != step.parent) {
            ancestors.pop();
        }
        let hidden = ancestors.last().is_some_and(|&(_, hidden)| hidden);
        if !hidden {
            let branch = plan.steps.get(index + 1).is_some_and(|next| next.parent == Some(step.id));
            visible.push(Entry { step: index, depth: ancestors.len(), branch });
        }
        ancestors.push((step.id, hidden || collapsed.contains(&step.id)));
    }
    visible
}

impl RenderOnce for View {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self { key, title, title_id, count_id, count_label, count_status, plan, raw, controls, palette: p } = self;
        let state = window.use_keyed_state(key, cx, |_, cx| Navigation {
            selected: plan.steps[0].id,
            collapsed: HashSet::new(),
            raw: false,
            scroll: UniformListScrollHandle::new(),
            tree_focus: cx.focus_handle(),
            mode_focus: cx.focus_handle(),
        });
        let navigation = state.read(cx);
        let raw_visible = navigation.raw;
        let mode_focus = navigation.mode_focus.clone();
        let mode_label = if raw_visible { t("Visual plan") } else { t("Raw plan") };
        let toggle_state = state.clone();
        let toggle = move |window: &mut Window, cx: &mut App| {
            toggle_state.update(cx, |state, cx| {
                state.raw = !state.raw;
                window.focus(&state.mode_focus);
                cx.notify();
            });
        };
        let mode = control(
            Control::new(t("Database Manager"), "database-plan-mode", accesskit::Role::Button, mode_label).focus(mode_focus.clone()).on_press(toggle.clone()),
        );
        let key_toggle = toggle.clone();
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .px(px(10.))
                    .py(px(4.))
                    .when(!raw_visible, |bar| {
                        bar.child(
                            div()
                                .relative()
                                .min_w_0()
                                .flex_1()
                                .truncate()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(control(Control::text(t("Database Manager"), title_id, accesskit::Role::Heading, title.clone())))
                                .child(title),
                        )
                        .child(
                            div()
                                .relative()
                                .debug_selector(move || count_id.into())
                                .text_size(px(text::XS.0))
                                .text_color(c(p.text_muted))
                                .child(control(Control::live_status(t("Database Manager"), count_id, count_status)))
                                .child(count_label),
                        )
                        .children(controls)
                    })
                    .child(
                        div()
                            .id("database-plan-mode")
                            .debug_selector(|| "database-plan-mode".into())
                            .relative()
                            .flex_none()
                            .px(px(8.))
                            .py(px(4.))
                            .border_1()
                            .border_color(c(p.border))
                            .rounded(px(theme::radius::SM))
                            .cursor_pointer()
                            .track_focus(&mode_focus.tab_stop(true))
                            .focus(|button| button.border_color(c(p.accent)))
                            .hover(|button| button.bg(c(p.surface_hover)))
                            .child(mode)
                            .child(mode_label)
                            .on_click(move |event, window, cx| {
                                if !event.is_keyboard() {
                                    toggle(window, cx);
                                }
                            })
                            .on_key_down(move |event, window, cx| {
                                if !event.is_held && !event.keystroke.modifiers.modified() && matches!(event.keystroke.key.as_str(), "space" | "enter") {
                                    key_toggle(window, cx);
                                    cx.stop_propagation();
                                }
                            }),
                    ),
            )
            .child(if raw_visible { raw } else { outline(plan, state, p, cx).into_any_element() })
    }
}

fn outline(plan: Plan, state: Entity<Navigation>, p: Palette, cx: &App) -> impl IntoElement {
    let navigation = state.read(cx);
    let entries = Arc::new(visible(&plan, &navigation.collapsed));
    let plan = Arc::new(plan);
    let current = entries.iter().position(|entry| plan.steps[entry.step].id == navigation.selected).unwrap_or(0);
    let selected = plan.steps[entries[current].step].clone();
    let focus = navigation.tree_focus.clone();
    let scroll = navigation.scroll.clone();
    let row_state = state.clone();
    let row_plan = plan.clone();
    let row_entries = entries.clone();
    let selected_id = selected.id;
    div()
        .id("database-plan-tree")
        .debug_selector(|| "database-plan-tree".into())
        .relative()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .border_1()
        .border_color(c(p.border))
        .track_focus(&focus.clone().tab_stop(true))
        .focus(|tree| tree.border_color(c(p.accent)))
        .child(control(Control::text(t("Database Manager"), "database-plan-tree", accesskit::Role::Tree, t("Plan operators")).focus(focus)))
        .on_key_down(move |event, _, cx| {
            if event.keystroke.modifiers.modified() {
                return;
            }
            let entry = &entries[current];
            let step = &plan.steps[entry.step];
            let key = event.keystroke.key.as_str();
            state.update(cx, |state, cx| {
                let next = match key {
                    "up" => current.saturating_sub(1),
                    "down" => (current + 1).min(entries.len() - 1),
                    "home" => 0,
                    "end" => entries.len() - 1,
                    "left" if entry.branch && state.collapsed.insert(step.id) => current,
                    "left" => step.parent.and_then(|id| entries.iter().position(|entry| plan.steps[entry.step].id == id)).unwrap_or(current),
                    "right" if entry.branch && state.collapsed.remove(&step.id) => current,
                    "right" if entry.branch => current + 1,
                    "right" => current,
                    _ => return,
                };
                state.selected = plan.steps[entries[next].step].id;
                state.scroll.scroll_to_item(next, if next < current { ScrollStrategy::Top } else { ScrollStrategy::Bottom });
                cx.notify();
                cx.stop_propagation();
            });
        })
        .child(
            uniform_list("database-plan-operators", row_entries.len(), move |range, _, cx| {
                let collapsed = &row_state.read(cx).collapsed;
                row_entries[range]
                    .iter()
                    .map(|entry| {
                        let step = &row_plan.steps[entry.step];
                        let id = step.id;
                        let key = format!("database-plan-step-{id}");
                        let name = postgres::display_text(&step.operation);
                        let pick = {
                            let state = row_state.clone();
                            move |window: &mut Window, cx: &mut App| {
                                state.update(cx, |state, cx| {
                                    state.selected = id;
                                    window.focus(&state.tree_focus);
                                    cx.notify();
                                });
                            }
                        };
                        let expanded = entry.branch && !collapsed.contains(&id);
                        let mut details = vec![t("Level {level}").replace("{level}", &(entry.depth + 1).to_string())];
                        if let Some(rows) = &step.estimated_rows {
                            details.push(format!("{} {rows}", t("Estimated rows")));
                        }
                        if let Some(cost) = &step.estimated_cost {
                            details.push(format!("{} {cost}", t("Estimated subtree cost")));
                        }
                        let semantic = Control::new(t("Database Manager"), key.clone(), accesskit::Role::TreeItem, name.clone())
                            .child_of("database-plan-tree")
                            .description(details.join(" · "))
                            .selected(id == selected_id)
                            .on_press(pick.clone());
                        let semantic = if entry.branch { semantic.expanded(expanded) } else { semantic };
                        div()
                            .id(SharedString::from(key.clone()))
                            .debug_selector(move || key.clone())
                            .relative()
                            .w_full()
                            .h(px(28.))
                            .pl(px(8. + entry.depth.min(10) as f32 * 14.))
                            .pr(px(8.))
                            .flex()
                            .items_center()
                            .gap(px(5.))
                            .cursor_pointer()
                            .hover(|row| row.bg(c(p.surface_hover)))
                            .when(id == selected_id, |row| row.bg(c(p.surface_active)))
                            .child(control(semantic))
                            .child(div().w(px(17.)).flex_none().children(entry.branch.then(|| {
                                let state = row_state.clone();
                                div()
                                    .id(("database-plan-branch", id as usize))
                                    .cursor_pointer()
                                    .child(ui::icon(if expanded { "chevron-down" } else { "chevron-right" }, 13., p.text_muted))
                                    .on_click(move |_, window, cx| {
                                        cx.stop_propagation();
                                        state.update(cx, |state, cx| {
                                            if !state.collapsed.remove(&id) {
                                                state.collapsed.insert(id);
                                            }
                                            state.selected = id;
                                            window.focus(&state.tree_focus);
                                            cx.notify();
                                        });
                                    })
                            })))
                            .child(div().debug_selector(move || format!("database-plan-label-{id}")).min_w_0().flex_1().truncate().child(name))
                            .on_click(move |_, window, cx| pick(window, cx))
                    })
                    .collect::<Vec<_>>()
            })
            .track_scroll(scroll)
            .flex_1()
            .min_h_0(),
        )
        .child(
            div()
                .debug_selector(|| "database-plan-step-details".into())
                .flex_none()
                .flex()
                .flex_wrap()
                .gap(px(8.))
                .px(px(8.))
                .py(px(5.))
                .border_t_1()
                .border_color(c(p.border))
                .bg(c(p.surface))
                .child(div().min_w_0().line_clamp(1).font_weight(gpui::FontWeight::SEMIBOLD).child(postgres::display_text(&selected.operation)))
                .when_some(selected.estimated_rows.clone(), |details, rows| details.child(metric(t("Estimated rows"), rows, &p)))
                .when_some(selected.estimated_cost.clone(), |details, cost| details.child(metric(t("Estimated subtree cost"), cost, &p))),
        )
}

fn metric(label: &'static str, value: String, p: &Palette) -> gpui::Div {
    div().flex_none().flex().gap(px(4.)).child(div().text_color(c(p.text_muted)).child(label)).child(value)
}
