//! The result toolbar's first-column pin.

use gpui::RenderOnce;

use super::*;

const ID: &str = "database-pin-first-column";

pub(super) fn viewport_probe(scroll: &gpui::ScrollHandle, width: f32, effective: bool, cx: &Context<DatabasePage>) -> gpui::Canvas<()> {
    let scroll = scroll.clone();
    let page = cx.entity().downgrade();
    // A new result starts with an unmeasured scroll handle. Run after the grid
    // has set its viewport so the button describes the same layout as the cells.
    gpui::canvas(
        move |_, _, cx| {
            if grid::pin_fits(&scroll, width) != effective {
                cx.defer(move |cx| {
                    page.update(cx, |_, cx| cx.notify()).ok();
                });
            }
        },
        |_, (), _, _| {},
    )
    .absolute()
    .size(px(0.))
}

pub(super) fn toggle<K: Copy + 'static>(
    key: K,
    pinned: bool,
    effective: bool,
    p: &Palette,
    cx: &mut Context<DatabasePage>,
    set: impl Fn(&mut DatabasePage, K, bool, &mut Context<DatabasePage>) + 'static,
) -> impl IntoElement {
    let page = cx.entity().downgrade();
    Toggle {
        pinned,
        effective,
        palette: *p,
        activate: Rc::new(move |_, cx| {
            page.update(cx, |page, cx| set(page, key, !pinned, cx)).ok();
        }),
    }
}

#[derive(IntoElement)]
struct Toggle {
    pinned: bool,
    effective: bool,
    palette: Palette,
    activate: crate::a11y_controls::ControlAction,
}

impl RenderOnce for Toggle {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self { pinned, effective, palette: p, activate } = self;
        let focus = window.use_keyed_state(ID, cx, |_, cx| cx.focus_handle()).read(cx).clone();
        let label = t("Pin first column");
        let available_later = pinned && !effective;
        let hint = if available_later { t("The column will be pinned when the grid has more room.") } else { "" };
        let tooltip = if available_later {
            hint
        } else if pinned {
            t("Unpin first column")
        } else {
            label
        };
        let a11y_activate = activate.clone();
        let key_activate = activate.clone();
        let semantic = Control::new(t("Database Manager"), ID, accesskit::Role::Button, label)
            .description(hint)
            .toggled(pinned)
            .focus(focus.clone())
            .on_press(move |window, cx| a11y_activate(window, cx));
        div()
            .id(ID)
            .debug_selector(|| ID.into())
            .relative()
            .size(px(26.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .border_1()
            .border_color(gpui::transparent_black())
            .rounded(px(theme::radius::SM))
            .cursor_pointer()
            .track_focus(&focus.tab_stop(true))
            .when(pinned, |button| button.bg(c(p.surface_active)).border_color(c(p.border)))
            .focus(|button| button.border_color(c(p.accent)))
            .hover(|button| button.bg(c(p.surface_hover)))
            .child(control(semantic))
            .child(ui::icon("pin", 14., if pinned && effective { p.accent } else { p.text_muted }))
            .tooltip(move |_, cx| cx.new(|_| Tooltip(tooltip.into())).into())
            .on_click(move |event, window, cx| {
                if !event.is_keyboard() {
                    activate(window, cx);
                }
            })
            .on_key_down(move |event, window, cx| {
                if !event.keystroke.modifiers.modified() && matches!(event.keystroke.key.as_str(), "space" | "enter") {
                    key_activate(window, cx);
                    cx.stop_propagation();
                }
            })
    }
}
