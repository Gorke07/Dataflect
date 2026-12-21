//! SQL write confirmation, exact statement preview, and transaction receipt.

use super::*;
use driver::SqlWriteAction;

impl DatabasePage {
    pub(in super::super) fn sql_write_review_button(&self, editor: &Editor, ready: bool, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        self.sql_write_button(editor, Action::Review, ready, p, cx)
    }

    pub(in super::super) fn render_sql_write(&self, session: &Session, p: &Palette, cx: &mut Context<Self>) -> Option<AnyElement> {
        let editor = &session.sql;
        let scope = match &editor.write.stage {
            Stage::Review { attempt, plan } => Some(Scope { profile: attempt.profile.clone(), table: plan.object.clone() }),
            Stage::Applying(scope) | Stage::Result { scope, .. } => Some(scope.clone()),
            Stage::Parameters { .. } | Stage::Editing => None,
        };
        let mut actions = div().flex().flex_wrap().gap(px(6.)).items_center();
        let (title, body) = match &editor.write.stage {
            Stage::Parameters { form, .. } => {
                let editor = editor.field.entity_id();
                let owner = form.owner();
                (
                    t("Review SQL write"),
                    form.render(t("Review with parameters"), p, cx, move |action, page, window, cx| {
                        page.sql_write_parameter_action(editor, owner, action, window, cx);
                    }),
                )
            }
            Stage::Review { attempt, plan } => {
                actions = actions.child(self.sql_write_button(editor, Action::Back, true, p, cx)).child(self.sql_write_button(
                    editor,
                    Action::Confirm,
                    plan.matched_rows != 0 && self.postgres.policy.allows_sql_write(&attempt.profile.endpoint, attempt.profile.environment),
                    p,
                    cx,
                ));
                (t("Review SQL write"), render_review(editor, plan, &attempt.profile, p).into_any_element())
            }
            Stage::Applying(_) => (
                t("Applying reviewed SQL…"),
                div()
                    .id("postgres-sql-write-applying")
                    .relative()
                    .track_focus(&editor.write.text)
                    .p(px(10.))
                    .child(control(
                        Control::text(t("Database Manager"), "postgres-sql-write-applying", accesskit::Role::Status, t("Applying reviewed SQL…"))
                            .focus(editor.write.text.clone()),
                    ))
                    .into_any_element(),
            ),
            Stage::Result { message, success, .. } => {
                actions = actions.child(self.sql_write_button(editor, Action::Back, true, p, cx));
                (
                    if *success { t("SQL write complete") } else { t("SQL write status") },
                    div()
                        .id("postgres-sql-write-result")
                        .debug_selector(|| "postgres-sql-write-result".into())
                        .relative()
                        .whitespace_normal()
                        .p(px(10.))
                        .child(control(Control::text(t("Database Manager"), "postgres-sql-write-result", accesskit::Role::Status, message.clone())))
                        .child(message.clone())
                        .into_any_element(),
                )
            }
            Stage::Editing => return None,
        };
        let identity = editor.field.entity_id();
        Some(
            div()
                .id("postgres-sql-write-panel")
                .debug_selector(|| "postgres-sql-write-panel".into())
                .relative()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .min_w_0()
                .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();
                        page.activate_sql_write(identity, Action::Back, window, cx);
                    }
                }))
                .child(control(Control::text(t("Database Manager"), "postgres-sql-write-panel", accesskit::Role::Group, title)))
                .child(
                    div()
                        .flex_none()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .justify_between()
                        .gap(px(6.))
                        .px(px(10.))
                        .py(px(6.))
                        .border_b_1()
                        .border_color(c(p.border))
                        .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(title))
                        .child(actions),
                )
                .when_some(scope, |panel, scope| panel.child(render_scope(&scope, p)))
                .child(body)
                .into_any_element(),
        )
    }

    fn sql_write_button(&self, editor: &Editor, action: Action, ready: bool, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let (id, label, focus) = match action {
            Action::Review => ("postgres-sql-write-review", t("Review write…"), &editor.write.button),
            Action::Back => ("postgres-sql-write-back", t("Back to SQL"), &editor.write.back),
            Action::Confirm => {
                let label = if matches!(&editor.write.stage, Stage::Review { plan, .. } if plan.action == SqlWriteAction::Delete) {
                    t("Confirm deletion")
                } else {
                    t("Apply reviewed SQL")
                };
                ("postgres-sql-write-confirm", label, &editor.write.confirm)
            }
        };
        let identity = editor.field.entity_id();
        let activate = move |page: &mut Self, window: &mut Window, cx: &mut Context<Self>| page.activate_sql_write(identity, action, window, cx);
        let mut semantic = Control::new(t("Database Manager"), id, accesskit::Role::Button, label).focus(focus.clone());
        semantic.disabled = !ready;
        if ready {
            semantic = semantic.on_entity(cx.entity().downgrade(), activate);
        }
        div()
            .id(id)
            .debug_selector(move || id.into())
            .relative()
            .track_focus(&focus.clone().tab_stop(ready))
            .flex()
            .flex_none()
            .items_center()
            .h(px(26.))
            .when_else(matches!(action, Action::Review), |b| b.w(px(26.)).justify_center(), |b| b.px(px(9.)))
            .rounded(px(theme::radius::SM))
            .border_1()
            .border_color(c(p.border))
            .text_color(c(if ready { p.text } else { p.text_muted }))
            .focus(|item| item.border_color(c(p.accent)))
            .when(matches!(action, Action::Confirm), |item| item.font_weight(gpui::FontWeight::SEMIBOLD))
            .child(control(semantic))
            .when_else(
                matches!(action, Action::Review),
                |b| b.child(ui::icon("pencil", 14., if ready { p.text } else { p.text_muted })).tooltip(move |_, cx| cx.new(|_| Tooltip(label.into())).into()),
                |b| b.child(label),
            )
            .when(ready, |item| {
                item.cursor_pointer()
                    .hover(|item| item.bg(c(p.surface_hover)))
                    .when(matches!(action, Action::Review), |item| {
                        // Keep the editor selection intact until the click reads it.
                        item.block_mouse_except_scroll().on_mouse_down(gpui::MouseButton::Left, |_, window, _| window.prevent_default())
                    })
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
}

fn render_scope(scope: &Scope, p: &Palette) -> gpui::Div {
    let object = format!("{}.{}", display_text(&scope.table.schema), display_text(&scope.table.name));
    let detail = format!("{} · {} · {}", display_text(&scope.profile.name), scope.profile.environment.label(), ssh::address_label(&scope.profile.endpoint));
    div()
        .flex()
        .flex_col()
        .flex_none()
        .min_w_0()
        .gap(px(3.))
        .px(px(10.))
        .py(px(7.))
        .border_b_1()
        .border_color(c(p.border))
        .child(div().font_family(ui::MONO_FONT).whitespace_normal().child(object))
        .child(div().text_color(c(p.text_muted)).whitespace_normal().child(detail))
}

fn render_review(editor: &Editor, plan: &ReviewedSqlWrite, profile: &Profile, p: &Palette) -> gpui::Div {
    let rows = plan.matched_rows;
    let summary = if rows == 0 {
        t("No rows match the statement.").to_owned()
    } else {
        match plan.action {
            SqlWriteAction::Insert => tn("{} row to insert.", "{} rows to insert.", rows, &[]),
            SqlWriteAction::Update => tn("{} row to update.", "{} rows to update.", rows, &[]),
            SqlWriteAction::Delete => tn("{} row to delete.", "{} rows to delete.", rows, &[]),
        }
    };
    let scroll = editor.write.scroll.clone();
    let mut statement = String::new();
    for character in plan.sql().chars() {
        if character != '\n' && (ext_manifest::is_deceptive(character) || matches!(character, '\u{2028}' | '\u{2029}')) {
            statement.extend(character.escape_unicode());
        } else {
            statement.push(character);
        }
    }
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .child(
            div()
                .relative()
                .flex()
                .flex_col()
                .flex_none()
                .gap(px(4.))
                .px(px(10.))
                .py(px(7.))
                .child(control(Control::text(t("Database Manager"), "postgres-sql-write-match-count", accesskit::Role::Status, &summary)))
                .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(summary))
                .when(plan.action == SqlWriteAction::Delete && profile.endpoint.engine == Engine::Mysql, |note| {
                    note.child(div().text_color(c(p.text_muted)).child(t("Foreign key cascades can affect related rows in the same transaction.")))
                }),
        )
        .child(
            div()
                .id("postgres-sql-write-statement")
                .relative()
                .track_focus(&editor.write.text)
                .track_scroll(&editor.write.scroll)
                .overflow_scroll()
                .min_h_0()
                .min_w_0()
                .flex_1()
                .p(px(10.))
                .border_1()
                .border_color(c(p.border))
                .focus(|panel| panel.border_color(c(p.accent)))
                .font_family(ui::MONO_FONT)
                .whitespace_nowrap()
                .bg(c(p.surface))
                .on_key_down(move |event: &gpui::KeyDownEvent, window, cx| {
                    let offset = scroll.offset();
                    let end = scroll.max_offset();
                    let page = scroll.bounds().size.height;
                    let (x, y) = match event.keystroke.key.as_str() {
                        "left" => (offset.x + px(32.), offset.y),
                        "right" => (offset.x - px(32.), offset.y),
                        "up" => (offset.x, offset.y + px(24.)),
                        "down" => (offset.x, offset.y - px(24.)),
                        "pageup" => (offset.x, offset.y + page),
                        "pagedown" => (offset.x, offset.y - page),
                        "home" => (px(0.), px(0.)),
                        "end" => (offset.x, -end.height),
                        _ => return,
                    };
                    scroll.set_offset(gpui::point(x.clamp(-end.width, px(0.)), y.clamp(-end.height, px(0.))));
                    window.refresh();
                    cx.stop_propagation();
                })
                .child(control(
                    Control::new(t("Database Manager"), "postgres-sql-write-statement", accesskit::Role::Document, t("Reviewed SQL statement"))
                        .value(statement.clone())
                        .focus(editor.write.text.clone()),
                ))
                .child(div().child(statement))
                .when_some(plan.bindings(), |review, bindings| review.child(render_bindings(bindings, p))),
        )
}

fn render_bindings(bindings: &sql_parameters::Bindings, p: &Palette) -> gpui::Stateful<gpui::Div> {
    let label = t("Bound parameters");
    let lines = bindings
        .names
        .iter()
        .map(|name| {
            let (kind, value) = parameter_display(&bindings.values[name]);
            match value {
                Some(value) => format!("{name} · {kind} · {value}"),
                None => format!("{name} · {kind}"),
            }
        })
        .collect::<Vec<_>>();
    div()
        .id("postgres-sql-write-bindings")
        .debug_selector(|| "postgres-sql-write-bindings".into())
        .relative()
        .mt(px(10.))
        .pt(px(8.))
        .border_t_1()
        .border_color(c(p.border))
        .child(control(Control::new(t("Database Manager"), "postgres-sql-write-bindings", accesskit::Role::Document, label).value(lines.join("\n"))))
        .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(label))
        .children(lines.into_iter().map(|line| div().child(line)))
}

fn parameter_display(value: &database::SqlParameter) -> (&'static str, Option<String>) {
    use database::SqlParameter::{Boolean, Integer, Null, Real, Text};
    match value {
        Text(value) => {
            let mut quoted = String::from("\"");
            for character in value.chars() {
                match character {
                    '"' | '\\' | '\n' | '\r' | '\t' => quoted.extend(character.escape_debug()),
                    character if (character != ' ' && character.is_whitespace()) || ext_manifest::is_deceptive(character) => {
                        quoted.extend(character.escape_unicode());
                    }
                    _ => quoted.push(character),
                }
            }
            quoted.push('"');
            (t("Text"), Some(quoted))
        }
        Integer(value) => (t("Integer"), Some(value.to_string())),
        Real(value) => (t("Real number"), Some(format!("{value:?}"))),
        Boolean(value) => (t("Boolean"), Some(value.to_string())),
        Null => (t("SQL NULL"), None),
    }
}
