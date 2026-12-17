//! Shared document tab styling and SQLite navigation.

use super::*;

/// Keep the active document visually connected to its contents.
pub(super) fn document_tab(selected: bool, p: &Palette) -> gpui::Div {
    div()
        .flex_none()
        .flex()
        .items_center()
        .mt(px(3.))
        .mx(px(1.))
        .h(px(29.))
        .rounded_t(px(6.))
        .border_t_1()
        .border_l_1()
        .border_r_1()
        .border_color(gpui::transparent_black())
        .when_else(
            selected,
            |tab| tab.bg(c(p.bg)).border_color(c(p.border)).font_weight(gpui::FontWeight::SEMIBOLD),
            |tab| tab.text_color(c(p.text_muted)).hover(|tab| tab.bg(c(p.surface_hover))),
        )
}

impl DatabasePage {
    pub(super) fn tab_strip(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let current = self.tabs.active().map(|tab| tab.id);
        let enabled = self.tabs.can_open_sql();
        let mut add = Control::new(t("Database Manager"), "sqlite-new-sql", accesskit::Role::Button, t("New SQL tab")).focus(self.new_tab_focus.clone());
        add.disabled = !enabled;
        if enabled {
            add = add.on_entity(cx.entity().downgrade(), Self::new_sql);
        } else {
            add = add.description(tabs::new_sql_tab_hint(false));
        }
        let scroll = self.tab_scroll.clone();
        let active = self.active_sqlite_tab_index();
        div()
            .id("sqlite-tab-strip")
            .relative()
            .debug_selector(|| "sqlite-tab-strip".into())
            .flex_none()
            .flex()
            .items_center()
            .bg(c(p.surface))
            .border_b_1()
            .border_color(c(p.border))
            // GPUI resolves a reveal against the previous scroll viewport. The sidebar
            // can also change the strip width while the outer workspace stays fixed.
            .child(
                gpui::canvas(
                    move |bounds, _, _| {
                        let previous = scroll.bounds();
                        let available = (bounds.size.width - px(30.)).max(px(0.));
                        if available < previous.size.width
                            && let Some(tab) = active.and_then(|index| scroll.bounds_for_item(index))
                        {
                            let mut offset = scroll.offset();
                            let overflow = tab.right() + offset.x - previous.left() - available;
                            if overflow > px(0.) {
                                offset.x -= overflow;
                                scroll.set_offset(offset);
                            }
                        }
                    },
                    |_, (), _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(
                div()
                    .id("sqlite-tabs")
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .overflow_x_scroll()
                    .track_scroll(&self.tab_scroll)
                    .track_focus(&self.tab_focus.clone().tab_stop(!self.tabs.tabs().is_empty()))
                    .on_key_down(cx.listener(Self::tab_key))
                    .children(self.tabs.tabs().iter().map(|tab| {
                        let id = tab.id;
                        let key = usize::try_from(id).unwrap_or(0);
                        let (name, glyph) = match &tab.kind {
                            TabKind::Data(relation) => (relation.name.clone(), if relation.kind == database::RelationKind::Table { "table" } else { "list" }),
                            TabKind::Sql => (tab.state.sql.as_ref().map_or_else(|| "SQL".into(), |sql| format!("SQL {}", sql.number)), "code"),
                        };
                        let selected = current == Some(id);
                        let mut semantic = Control::new(t("Database Manager"), format!("sqlite-tab-{id}"), accesskit::Role::Tab, name.clone())
                            .selected(selected)
                            .on_entity(cx.entity().downgrade(), move |this, window, cx| {
                                window.focus(&this.tab_focus);
                                this.select_tab_with_preview(id, window, cx);
                            });
                        let blocked = self.sqlite_edit_tab_blocked(id);
                        if blocked {
                            semantic = semantic.description(t("Pending edits"));
                        }
                        let close = Control::button(t("Database Manager"), format!("sqlite-close-{id}"), tf("Close {}", &[&name]), {
                            let page = cx.entity().downgrade();
                            move |window, cx| {
                                page.update(cx, |this, cx| this.close_tab(id, window, cx)).ok();
                            }
                        });
                        document_tab(selected, p)
                            .id(("sqlite-tab", key))
                            .debug_selector(move || format!("sqlite-tab-{id}"))
                            .relative()
                            .min_w(px(94.))
                            .max_w(px(216.))
                            .gap(px(6.))
                            .pl(px(9.))
                            .pr(px(5.))
                            .cursor_pointer()
                            .when(!blocked, |tab| {
                                tab.on_mouse_up(
                                    gpui::MouseButton::Middle,
                                    cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.close_tab(id, window, cx);
                                    }),
                                )
                            })
                            .child(control(semantic))
                            .child(icon(glyph, 13., if selected { p.accent } else { p.text_muted }))
                            .child(div().min_w_0().flex_grow().truncate().child(name.clone()))
                            .tooltip(move |_, cx| cx.new(|_| Tooltip(name.clone().into())).into())
                            .when(blocked, |tab| tab.child(div().text_color(c(p.accent)).child("•")))
                            .when(!blocked, |tab| {
                                tab.child(
                                    div()
                                        .id(("sqlite-close", key))
                                        .relative()
                                        .flex_none()
                                        .size(px(20.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .rounded(px(3.))
                                        .hover(|element| element.bg(c(p.surface_active)))
                                        .child(control(close))
                                        .child(icon("x", 12., p.text_muted))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.close_tab(id, window, cx);
                                        })),
                                )
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                window.focus(&this.tab_focus);
                                this.select_tab_with_preview(id, window, cx);
                            }))
                    })),
            )
            .child(
                div()
                    .id("sqlite-new-sql")
                    .debug_selector(|| "sqlite-new-sql".into())
                    .relative()
                    .size(px(30.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .track_focus(&self.new_tab_focus.clone().tab_stop(enabled))
                    .focus(|element| element.bg(c(p.surface_active)))
                    .child(control(add))
                    .child(icon("plus", 15., if enabled { p.text } else { p.text_muted }))
                    .tooltip(move |_, cx| cx.new(|_| Tooltip(tabs::new_sql_tab_hint(enabled).into())).into())
                    .when(enabled, |element| {
                        element
                            .cursor_pointer()
                            .hover(|element| element.bg(c(p.surface_hover)))
                            .on_click(cx.listener(|this, event: &gpui::ClickEvent, window, cx| {
                                if !event.is_keyboard() {
                                    this.new_sql(window, cx);
                                }
                            }))
                            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                                if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                                    cx.stop_propagation();
                                    this.new_sql(window, cx);
                                }
                            }))
                    }),
            )
    }
}
