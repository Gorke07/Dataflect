//! Keep the editor/results divider with its server SQL document.

use super::{Editor, ResultsSplit, *};
use crate::workbench::database_glue::split::SASH_HEIGHT;

#[cfg(test)]
#[path = "workbench_database_postgres_sql_split_tests.rs"]
mod tests;

const SASH: &str = "postgres-sql-results-sash";

pub(super) fn container(editor: &Editor, cx: &mut Context<DatabasePage>) -> gpui::Stateful<gpui::Div> {
    let identity = editor.field.entity_id();
    div()
        .id("postgres-sql-editor")
        .debug_selector(|| "postgres-sql-editor".into())
        .relative()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .child(editor.split.body_probe(cx))
        .child(crate::workbench::database_glue::split::drag_events(cx, move |page| active_split(page, identity)))
}

pub(super) fn handle(editor: &Editor, p: &Palette, cx: &mut Context<DatabasePage>) -> impl IntoElement {
    let identity = editor.field.entity_id();
    let focus = editor.split.focus();
    let owner = cx.entity().downgrade();
    let range = editor.split.range();
    let adjustable = range.min != range.max;
    let mut semantic = Control::new(t("Database Manager"), SASH, accesskit::Role::Splitter, t("Resize SQL results")).focus(focus.clone());
    semantic.disabled = !adjustable;
    let semantic = semantic.slider(range, move |height, _, cx| {
        owner
            .update(cx, |page, cx| {
                if let Some(split) = active_split(page, identity)
                    && split.set_height(height)
                {
                    cx.notify();
                }
            })
            .ok();
    });
    div()
        .id(SASH)
        .debug_selector(|| SASH.into())
        .relative()
        .h(SASH_HEIGHT)
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .bg(c(p.surface))
        .border_t_1()
        .border_color(c(p.border))
        .track_focus(&focus.clone().tab_stop(adjustable))
        .child(control(semantic))
        .child(div().w(px(24.)).h(px(2.)).rounded_full().bg(c(p.text_muted)))
        .when(adjustable, |sash| {
            sash.cursor(gpui::CursorStyle::ResizeUpDown)
                .focus(|element| element.bg(c(p.surface_active)))
                .hover(|element| element.bg(c(p.surface_hover)))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |page, event: &gpui::MouseDownEvent, window, cx| {
                        if let Some(split) = active_split(page, identity) {
                            window.focus(split.focus());
                            split.begin(event.position.y);
                            cx.stop_propagation();
                        }
                    }),
                )
                .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, _, cx| {
                    if let Some(split) = active_split(page, identity)
                        && let Some(changed) = split.adjust(&event.keystroke.key, event.keystroke.modifiers.shift)
                    {
                        cx.stop_propagation();
                        if changed {
                            cx.notify();
                        }
                    }
                }))
        })
}

fn active_split(page: &mut DatabasePage, identity: EntityId) -> Option<&mut ResultsSplit> {
    let session = page.postgres.session.as_mut()?;
    (session.sql_active() && session.sql.field.entity_id() == identity && !session.sql.write_panel_open()).then_some(&mut session.sql.split)
}
