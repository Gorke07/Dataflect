//! Transient inputs for binding a SQL operation.

use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::rc::Rc;

use database::SqlParameter;
use gpui::EntityInputHandler as _;

use super::*;

const MAX_NAMES: usize = 24;
const MAX_NAME_BYTES: usize = 64;
const MAX_VALUE_BYTES: usize = 4096;
const MAX_TOTAL_BYTES: usize = 48 * 1024;

#[derive(Clone, Copy)]
pub(super) enum Action {
    Run,
    Cancel,
    ToggleNull(usize),
}

pub(super) type Values = BTreeMap<String, SqlParameter>;

pub(super) struct Bindings {
    pub(super) names: Vec<String>,
    pub(super) values: Values,
}

pub(super) enum Scope {
    Sqlite,
    Server,
    Export,
    Write,
}

impl Scope {
    fn ids(self) -> FormIds {
        match self {
            Self::Sqlite => FormIds {
                form: "sqlite-sql-parameters",
                rows: "sqlite-sql-parameter-rows",
                row_prefix: "sqlite-sql-parameter",
                submit: "sqlite-sql-parameters-run",
                cancel: "sqlite-sql-parameters-cancel",
                validation: "sqlite-sql-parameters-validation",
            },
            Self::Export => FormIds {
                form: "export-sql-parameters",
                rows: "export-sql-parameter-rows",
                row_prefix: "export-sql-parameter",
                submit: "export-sql-parameters-run",
                cancel: "export-sql-parameters-cancel",
                validation: "export-sql-parameters-validation",
            },
            Self::Server => FormIds {
                form: "postgres-sql-parameters",
                rows: "postgres-sql-parameter-rows",
                row_prefix: "postgres-sql-parameter",
                submit: "postgres-sql-parameters-run",
                cancel: "postgres-sql-parameters-cancel",
                validation: "postgres-sql-parameters-validation",
            },
            Self::Write => FormIds {
                form: "postgres-sql-write-parameters",
                rows: "postgres-sql-write-parameter-rows",
                row_prefix: "postgres-sql-write-parameter",
                submit: "postgres-sql-write-parameters-run",
                cancel: "postgres-sql-write-parameters-cancel",
                validation: "postgres-sql-write-parameters-validation",
            },
        }
    }
}

struct FormIds {
    form: &'static str,
    rows: &'static str,
    row_prefix: &'static str,
    submit: &'static str,
    cancel: &'static str,
    validation: &'static str,
}

struct Row {
    name: String,
    field: Entity<TextField>,
    kind: Rc<Cell<Kind>>,
    kind_focus: FocusHandle,
    choices: [FocusHandle; 4],
    null: bool,
    null_focus: FocusHandle,
    rejected_paste: Rc<Cell<bool>>,
    _changes: Subscription,
}

impl Row {
    fn text<'a>(&self, cx: &'a App) -> Option<&'a str> {
        (!self.null).then(|| self.field.read(cx).text())
    }
}

pub(super) struct Form {
    ids: FormIds,
    rows: Vec<Row>,
    submit: FocusHandle,
    cancel: FocusHandle,
    scroll: gpui::ScrollHandle,
    open_kind: Rc<Cell<Option<usize>>>,
}

impl Form {
    pub(super) fn new(scope: Scope, names: Vec<String>, cx: &mut Context<DatabasePage>) -> Option<Self> {
        if !valid_names(&names) {
            return None;
        }
        let rows = names
            .into_iter()
            .map(|name| {
                let field = cx.new(|cx| TextField::new("", cx).with_tab_stop());
                let rejected_paste = Rc::new(Cell::new(false));
                let rejection = Rc::clone(&rejected_paste);
                let changes = cx.subscribe(&field, move |_, _, event: &FieldEvent, cx| {
                    if matches!(event, FieldEvent::Changed) {
                        rejection.set(false);
                        cx.notify();
                    }
                });
                Row {
                    name,
                    field,
                    kind: Rc::new(Cell::new(Kind::Text)),
                    kind_focus: cx.focus_handle().tab_stop(true),
                    choices: std::array::from_fn(|_| cx.focus_handle().tab_stop(true)),
                    null: false,
                    null_focus: cx.focus_handle().tab_stop(true),
                    rejected_paste,
                    _changes: changes,
                }
            })
            .collect();
        Some(Self {
            ids: scope.ids(),
            rows,
            submit: cx.focus_handle().tab_stop(true),
            cancel: cx.focus_handle().tab_stop(true),
            scroll: gpui::ScrollHandle::new(),
            open_kind: Rc::default(),
        })
    }

    pub(super) fn focus_handle(&self, cx: &App) -> FocusHandle {
        let first = &self.rows[0];
        if first.null { first.null_focus.clone() } else { first.field.focus_handle(cx) }
    }

    pub(super) fn owner(&self) -> gpui::EntityId {
        self.rows[0].field.entity_id()
    }

    pub(super) fn bindings(&self, cx: &App) -> Option<Bindings> {
        Some(Bindings { names: self.rows.iter().map(|row| row.name.clone()).collect(), values: self.values(cx)? })
    }

    pub(super) fn values(&self, cx: &App) -> Option<Values> {
        self.validate(cx).ok()?;
        self.rows
            .iter()
            .map(|row| {
                let value = match row.text(cx) {
                    Some(value) => row.kind.get().parse(value)?.owned(),
                    None => SqlParameter::Null,
                };
                Some((row.name.clone(), value))
            })
            .collect()
    }

    fn validate(&self, cx: &App) -> Result<(), Validation> {
        if self.rows.iter().any(|row| !row.null && row.rejected_paste.get()) {
            return Err(Validation::SingleLine);
        }
        validate(self.rows.iter().filter_map(|row| row.text(cx)))?;
        for row in &self.rows {
            let kind = row.kind.get();
            if let Some(value) = row.text(cx)
                && kind.parse(value).is_none()
            {
                return Err(Validation::Typed { kind, name: row.name.clone() });
            }
        }
        Ok(())
    }

    pub(super) fn toggle_null(&mut self, index: usize) {
        if let Some(row) = self.rows.get_mut(index) {
            row.null = !row.null;
            self.open_kind.set(None);
        }
    }

    pub(super) fn render(
        &self,
        submit_label: &'static str,
        p: &Palette,
        cx: &mut Context<DatabasePage>,
        on_action: impl Fn(Action, &mut DatabasePage, &mut Window, &mut Context<DatabasePage>) + Copy + 'static,
    ) -> gpui::AnyElement {
        let title = t("SQL parameters");
        let error = self.validate(cx).err().map(Validation::label);
        let enabled = error.is_none();
        let cancel = move |page: &mut DatabasePage, window: &mut Window, cx: &mut Context<DatabasePage>| on_action(Action::Cancel, page, window, cx);
        let open_kind = Rc::clone(&self.open_kind);
        let open_focus = self.open_kind.get().map(|index| self.rows[index].kind_focus.clone());
        let escape = move |page: &mut DatabasePage, window: &mut Window, cx: &mut Context<DatabasePage>| {
            if let Some(focus) = &open_focus {
                open_kind.set(None);
                window.focus(focus);
                cx.notify();
            } else {
                cancel(page, window, cx);
            }
        };
        let field_escape = escape.clone();
        let form_id = self.ids.form;
        let rows = div()
            .id(self.ids.rows)
            .flex()
            .flex_col()
            .gap(px(6.))
            .min_w_0()
            .min_h_0()
            .max_h(px(180.))
            .overflow_y_scroll()
            .track_scroll(&self.scroll)
            .children(self.rows.iter().enumerate().map(|(index, row)| self.render_row(index, row, p, cx, on_action)));
        let scroll = self.scroll.clone();
        let cancel_focus = self.cancel.clone();
        let last = self.rows.len() - 1;
        let actions = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.))
            .capture_action(move |_: &DatabaseFocusPrevious, window, _| {
                if cancel_focus.is_focused(window) {
                    scroll.scroll_to_item(last);
                }
            })
            .child(self.button(t("Cancel"), ButtonStyle::Secondary, p, cx, cancel))
            .child(self.button(submit_label, ButtonStyle::Primary { enabled }, p, cx, move |page, window, cx| on_action(Action::Run, page, window, cx)));
        div()
            .id(form_id)
            .debug_selector(move || form_id.into())
            .relative()
            .flex_none()
            .flex()
            .flex_col()
            .gap(px(6.))
            .min_w_0()
            .px(px(10.))
            .py(px(7.))
            .border_b_1()
            .border_color(c(p.border))
            .capture_action(cx.listener(move |page, _: &crate::input::FieldEscape, window, cx| {
                cx.stop_propagation();
                field_escape(page, window, cx);
            }))
            .capture_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    cx.stop_propagation();
                    escape(page, window, cx);
                }
            }))
            .child(control(Control::text(t("Database Manager"), form_id, accesskit::Role::Group, title)))
            .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(title))
            .child(rows)
            .when_some(error, |form, error| {
                let id = self.ids.validation;
                form.child(
                    div()
                        .id(id)
                        .relative()
                        .whitespace_normal()
                        .text_color(c(p.danger))
                        .child(control(Control::text(t("Database Manager"), id, accesskit::Role::Status, error.clone()).child_of(form_id)))
                        .child(error),
                )
            })
            .child(actions)
            .into_any_element()
    }

    fn render_row(
        &self,
        index: usize,
        row: &Row,
        p: &Palette,
        cx: &mut Context<DatabasePage>,
        on_action: impl Fn(Action, &mut DatabasePage, &mut Window, &mut Context<DatabasePage>) + Copy + 'static,
    ) -> gpui::AnyElement {
        let token = format!("{{{{{}}}}}", row.name);
        let value_id = format!("{}-value-{index}", self.ids.row_prefix);
        let null_id = format!("{}-null-{index}", self.ids.row_prefix);
        let value_focus = row.field.focus_handle(cx);
        let mut text = Control::new(t("Database Manager"), &value_id, accesskit::Role::TextInput, tf("Value for {}", &[&token])).child_of(self.ids.form);
        text.disabled = row.null;
        if let Some(value) = row.text(cx) {
            text = text.focus(value_focus.clone()).value(value);
        }
        let rejected = !row.null && row.rejected_paste.get();
        let paste_field = row.field.clone();
        let paste_rejection = Rc::clone(&row.rejected_paste);
        let value = div()
            .id(gpui::ElementId::Name(value_id.clone().into()))
            .debug_selector(move || value_id)
            .relative()
            .flex_1()
            .min_w_0()
            .h(px(28.))
            .border_1()
            .border_color(c(if rejected { p.danger } else { p.border }))
            .rounded(px(theme::radius::SM))
            .overflow_hidden()
            .capture_action(cx.listener(move |_, _: &crate::input::FieldPaste, window, cx| {
                let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else { return };
                cx.stop_propagation();
                if !single_line(&text) {
                    paste_rejection.set(true);
                    cx.notify();
                    return;
                }
                paste_field.update(cx, |field, cx| field.replace_text_in_range(None, &text, window, cx));
            }))
            .child(control(text))
            .when(!row.null, |item| item.child(row.field.clone()));

        let activate =
            move |page: &mut DatabasePage, window: &mut Window, cx: &mut Context<DatabasePage>| on_action(Action::ToggleNull(index), page, window, cx);
        let null = div()
            .id(gpui::ElementId::Name(null_id.clone().into()))
            .debug_selector({
                let id = null_id.clone();
                move || id
            })
            .relative()
            .track_focus(&row.null_focus)
            .flex()
            .flex_none()
            .items_center()
            .gap(px(5.))
            .px(px(7.))
            .h(px(28.))
            .border_1()
            .border_color(c(p.border))
            .focus(|item| item.border_color(c(p.accent)))
            .rounded(px(theme::radius::SM))
            .cursor_pointer()
            .hover(|item| item.bg(c(p.surface_hover)))
            .child(control(
                Control::new(t("Database Manager"), null_id, accesskit::Role::CheckBox, tf("SQL NULL for {}", &[&token]))
                    .child_of(self.ids.form)
                    .toggled(row.null)
                    .focus(row.null_focus.clone())
                    .on_entity(cx.entity().downgrade(), activate),
            ))
            .child(
                div()
                    .size(px(14.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .border_1()
                    .border_color(c(if row.null { p.accent } else { p.border }))
                    .rounded(px(theme::radius::SM))
                    .when(row.null, |check| check.bg(c(p.accent)).text_color(c(p.on_accent)).child("✓")),
            )
            .child(t("SQL NULL"))
            .on_click(cx.listener(move |page, event: &gpui::ClickEvent, window, cx| {
                if !event.is_keyboard() {
                    activate(page, window, cx);
                }
            }))
            .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                if !event.is_held && matches!(event.keystroke.key.as_str(), "enter" | "space") {
                    cx.stop_propagation();
                    activate(page, window, cx);
                }
            }));
        let scroll_forward = self.scroll.clone();
        let scroll_back = self.scroll.clone();
        let kind_focus = row.kind_focus.clone();
        let null_focus = row.null_focus.clone();
        let null_selected = row.null;
        let last = self.rows.len() - 1;
        let (kind, options) = self.kind_controls(index, row, &token, p, cx);
        div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(px(3.))
            .min_w_0()
            .capture_action(move |_: &DatabaseFocusNext, window, _| {
                if null_focus.is_focused(window) && index < last {
                    scroll_forward.scroll_to_item(index + 1);
                }
            })
            .capture_action(move |_: &DatabaseFocusPrevious, window, _| {
                if index > 0 && (null_selected || kind_focus.is_focused(window)) {
                    scroll_back.scroll_to_item(index - 1);
                }
            })
            .child(div().truncate().font_family(ui::MONO_FONT).text_color(c(p.text_muted)).child(token))
            .child(div().flex().items_center().min_w_0().gap(px(6.)).child(kind).child(value).child(null))
            .children(options)
            .into_any_element()
    }

    fn kind_controls(&self, index: usize, row: &Row, token: &str, p: &Palette, cx: &mut Context<DatabasePage>) -> (gpui::AnyElement, Option<gpui::AnyElement>) {
        let id = format!("{}-kind-{index}", self.ids.row_prefix);
        let current = row.kind.get();
        let expanded = self.open_kind.get() == Some(index);
        let mut semantic = Control::new(t("Database Manager"), &id, accesskit::Role::Button, tf("Parameter type for {}", &[&token]))
            .child_of(self.ids.form)
            .value(current.label())
            .expanded(expanded);
        semantic.disabled = row.null;
        let open = Rc::clone(&self.open_kind);
        let kind = Rc::clone(&row.kind);
        let focus = row.choices.clone();
        let scroll = self.scroll.clone();
        let toggle = move |_: &mut DatabasePage, window: &mut Window, cx: &mut Context<DatabasePage>| {
            let next = (open.get() != Some(index)).then_some(index);
            open.set(next);
            if next.is_some() {
                scroll.scroll_to_item(index);
                window.focus(&focus[kind.get() as usize]);
            }
            cx.notify();
        };
        let button = kind_control(semantic, format!("{} ▾", current.label()), &row.kind_focus, p, cx, toggle).into_any_element();
        let options = expanded.then(|| {
            let previous = row.choices.clone();
            let next = row.choices.clone();
            div()
                .key_context("DatabaseParameterKindOptions")
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(4.))
                .on_action(move |_: &crate::picker::PickPrev, window, cx| {
                    focus_adjacent_kind(&previous, window, cx, previous.len() - 1);
                })
                .on_action(move |_: &crate::picker::PickNext, window, cx| {
                    focus_adjacent_kind(&next, window, cx, 1);
                })
                .children(Kind::ALL.into_iter().map(|choice| {
                    let select = {
                        let kind = Rc::clone(&row.kind);
                        let open = Rc::clone(&self.open_kind);
                        let anchor = row.kind_focus.clone();
                        move |_: &mut DatabasePage, window: &mut Window, cx: &mut Context<DatabasePage>| {
                            if open.get() == Some(index) {
                                kind.set(choice);
                                open.set(None);
                                window.focus(&anchor);
                                cx.notify();
                            }
                        }
                    };
                    let label = choice.label();
                    let key = format!("{id}-{}", choice.key());
                    let semantic =
                        Control::new(t("Database Manager"), key, accesskit::Role::RadioButton, label).child_of(self.ids.form).toggled(choice == current);
                    kind_control(semantic, label.to_owned(), &row.choices[choice as usize], p, cx, select)
                }))
                .into_any_element()
        });
        (button, options)
    }

    fn button(
        &self,
        label: &'static str,
        style: ButtonStyle,
        p: &Palette,
        cx: &mut Context<DatabasePage>,
        activate: impl Fn(&mut DatabasePage, &mut Window, &mut Context<DatabasePage>) + Copy + 'static,
    ) -> gpui::AnyElement {
        let (id, focus, enabled, primary) = match style {
            ButtonStyle::Secondary => (self.ids.cancel, &self.cancel, true, false),
            ButtonStyle::Primary { enabled } => (self.ids.submit, &self.submit, enabled, enabled),
        };
        let mut semantic = Control::new(t("Database Manager"), id, accesskit::Role::Button, label).child_of(self.ids.form).focus(focus.clone());
        semantic.disabled = !enabled;
        if enabled {
            semantic = semantic.on_entity(cx.entity().downgrade(), activate);
        }
        div()
            .id(id)
            .debug_selector(move || id.into())
            .relative()
            .track_focus(&focus.clone().tab_stop(enabled))
            .flex()
            .items_center()
            .flex_none()
            .h(px(26.))
            .px(px(9.))
            .rounded(px(theme::radius::SM))
            .border_1()
            .border_color(c(if primary { p.accent } else { p.border }))
            .focus(|button| button.border_color(c(if primary { p.on_accent } else { p.accent })))
            .when(primary, |button| button.bg(c(p.accent)).text_color(c(p.on_accent)))
            .when(!enabled, |button| button.text_color(c(p.text_muted)))
            .when(enabled, |button| {
                button
                    .cursor_pointer()
                    .hover(|button| if primary { button.opacity(0.9) } else { button.bg(c(p.surface_hover)) })
                    .on_click(cx.listener(move |page, event: &gpui::ClickEvent, window, cx| {
                        if !event.is_keyboard() {
                            activate(page, window, cx);
                        }
                    }))
                    .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                        if !event.is_held && matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            cx.stop_propagation();
                            activate(page, window, cx);
                        }
                    }))
            })
            .child(control(semantic))
            .child(label)
            .into_any_element()
    }
}

fn focus_adjacent_kind(options: &[FocusHandle], window: &mut Window, cx: &mut App, offset: usize) {
    if let Some(current) = options.iter().position(|option| option.is_focused(window)) {
        cx.stop_propagation();
        window.focus(&options[(current + offset) % options.len()]);
    }
}

fn kind_control(
    mut semantic: Control,
    label: String,
    focus: &FocusHandle,
    p: &Palette,
    cx: &mut Context<DatabasePage>,
    activate: impl Fn(&mut DatabasePage, &mut Window, &mut Context<DatabasePage>) + Clone + 'static,
) -> gpui::Stateful<gpui::Div> {
    let enabled = !semantic.disabled;
    let selected = semantic.toggled == Some(true);
    let id = semantic.key.clone();
    semantic = semantic.focus(focus.clone());
    if enabled {
        semantic = semantic.on_entity(cx.entity().downgrade(), activate.clone());
    }
    div()
        .id(gpui::ElementId::Name(id.clone().into()))
        .debug_selector(move || id)
        .relative()
        .key_context("DatabaseToolbar")
        .track_focus(&focus.clone().tab_stop(enabled))
        .flex()
        .flex_none()
        .items_center()
        .h(px(28.))
        .px(px(7.))
        .rounded(px(theme::radius::SM))
        .border_1()
        .border_color(c(if selected { p.accent } else { p.border }))
        .focus(|item| item.border_color(c(p.accent)))
        .text_color(c(if enabled { p.text } else { p.text_muted }))
        .when(enabled, |item| {
            let click = activate.clone();
            item.cursor_pointer()
                .hover(|item| item.bg(c(p.surface_hover)))
                .on_click(cx.listener(move |page, event: &gpui::ClickEvent, window, cx| {
                    if !event.is_keyboard() {
                        click(page, window, cx);
                    }
                }))
                .on_action(cx.listener(move |page, _: &ActivateDatabaseToolbarControl, window, cx| {
                    cx.stop_propagation();
                    activate(page, window, cx);
                }))
        })
        .child(control(semantic))
        .child(label)
}

enum ButtonStyle {
    Secondary,
    Primary { enabled: bool },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    Text,
    Integer,
    Real,
    Boolean,
}

impl Kind {
    const ALL: [Self; 4] = [Self::Text, Self::Integer, Self::Real, Self::Boolean];

    fn key(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Integer => "integer",
            Self::Real => "real",
            Self::Boolean => "boolean",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Text => t("Text"),
            Self::Integer => t("Integer"),
            Self::Real => t("Real number"),
            Self::Boolean => t("Boolean"),
        }
    }

    fn parse(self, text: &str) -> Option<Parsed<'_>> {
        match self {
            Self::Text => Some(Parsed::Text(text)),
            Self::Integer => text.parse().ok().map(Parsed::Integer),
            Self::Real => text.parse::<f64>().ok().filter(|value| value.is_finite()).map(Parsed::Real),
            Self::Boolean => text.parse().ok().map(Parsed::Boolean),
        }
    }
}

#[derive(Debug, PartialEq)]
enum Parsed<'a> {
    Text(&'a str),
    Integer(i64),
    Real(f64),
    Boolean(bool),
}

impl Parsed<'_> {
    fn owned(self) -> SqlParameter {
        match self {
            Self::Text(text) => SqlParameter::Text(text.to_owned()),
            Self::Integer(value) => SqlParameter::Integer(value),
            Self::Real(value) => SqlParameter::Real(value),
            Self::Boolean(value) => SqlParameter::Boolean(value),
        }
    }
}

fn valid_names(names: &[String]) -> bool {
    let mut unique = HashSet::new();
    !names.is_empty()
        && names.len() <= MAX_NAMES
        && names.iter().all(|name| {
            let mut bytes = name.bytes();
            name.len() <= MAX_NAME_BYTES
                && bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
                && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                && unique.insert(name)
        })
}

#[derive(Debug, PartialEq, Eq)]
enum Validation {
    ValueTooLong,
    TotalTooLong,
    SingleLine,
    Typed { kind: Kind, name: String },
}

impl Validation {
    fn label(self) -> String {
        match self {
            Self::ValueTooLong => t("Each SQL parameter value must fit in 4 KiB.").into(),
            Self::TotalTooLong => t("SQL parameter values must fit in 48 KiB in total.").into(),
            Self::SingleLine => t("SQL parameter values must be single-line text without tabs or control characters.").into(),
            Self::Typed { kind, name } => {
                let token = format!("{{{{{name}}}}}");
                match kind {
                    Kind::Text => t("SQL parameter values must be single-line text without tabs or control characters.").into(),
                    Kind::Integer => tf("Enter a signed 64-bit integer for {}.", &[&token]),
                    Kind::Real => tf("Enter a finite number for {}.", &[&token]),
                    Kind::Boolean => tf("Enter true or false for {}.", &[&token]),
                }
            }
        }
    }
}

fn single_line(value: &str) -> bool {
    !value.chars().any(|character| character.is_control() || matches!(character, '\u{2028}' | '\u{2029}'))
}

fn validate<'a>(values: impl IntoIterator<Item = &'a str>) -> Result<(), Validation> {
    let mut total = 0;
    for value in values {
        if value.len() > MAX_VALUE_BYTES {
            return Err(Validation::ValueTooLong);
        }
        if !single_line(value) {
            return Err(Validation::SingleLine);
        }
        total += value.len();
        if total > MAX_TOTAL_BYTES {
            return Err(Validation::TotalTooLong);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_parameter_names_and_value_bytes() {
        assert!(valid_names(&["value".into(), "_2".into(), "Value".into()]));
        assert!(!valid_names(&["value".into(), "value".into()]));
        assert!(!valid_names(&["2value".into()]));
        assert!(!valid_names(&["a".repeat(MAX_NAME_BYTES + 1)]));
        assert_eq!(validate(["", "İstanbul 👩🏽‍💻", " a  b "]), Ok(()));
        for value in ["a\0b", "a\nb", "a\r\nb", "a\tb", "a\u{2028}b"] {
            assert_eq!(validate([value]), Err(Validation::SingleLine));
        }
        let maximum = "é".repeat(MAX_VALUE_BYTES / 2);
        assert_eq!(validate([maximum.as_str(); 12]), Ok(()));
        assert_eq!(validate([maximum.as_str(); 13]), Err(Validation::TotalTooLong));
        assert_eq!(validate([(maximum + "x").as_str()]), Err(Validation::ValueTooLong));
    }

    #[test]
    fn validates_parameter_types_without_coercion() {
        assert_eq!(Kind::Text.parse("false"), Some(Parsed::Text("false")));
        assert_eq!(Kind::Integer.parse("9223372036854775807"), Some(Parsed::Integer(i64::MAX)));
        assert_eq!(Kind::Integer.parse("-9223372036854775808"), Some(Parsed::Integer(i64::MIN)));
        assert_eq!(Kind::Integer.parse("9223372036854775808"), None);
        assert_eq!(Kind::Integer.parse("1.25"), None);
        assert_eq!(Kind::Real.parse("1.25e-2"), Some(Parsed::Real(0.0125)));
        for invalid in ["NaN", "Infinity", "-Inf", "1e1000"] {
            assert_eq!(Kind::Real.parse(invalid), None);
        }
        assert_eq!(Kind::Boolean.parse("false"), Some(Parsed::Boolean(false)));
        assert_eq!(Kind::Boolean.parse("true"), Some(Parsed::Boolean(true)));
        assert_eq!(Kind::Boolean.parse("TRUE"), None);
        assert_eq!(Kind::Boolean.parse("1"), None);
    }
}
