//! Detail panel for a cell in the native Database Manager's retained preview.

use std::fmt::Write;

use database::{Cell, ExactCell, InspectablePreview, Preview};
use gpui::{AnyElement, Context, FocusHandle, Window, div, prelude::*, px, relative};

use super::DatabasePage;
use crate::a11y_controls::{Control, control, said};
use crate::i18n::{t, tf};
use crate::ui::{self, c};
use theme::Palette;

const MAX_TEXT_DISPLAY: usize = 8_192;
const MAX_BINARY_DISPLAY: usize = 128;

pub(super) struct Inspection<'a> {
    pub(super) row: usize,
    pub(super) column: usize,
    pub(super) name: &'a str,
    pub(super) cell: &'a Cell,
    pub(super) exact: Option<ExactCell<'a>>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum RowMode {
    #[default]
    Form,
    Json,
}

#[derive(Clone, Copy)]
pub(super) enum RowAction {
    Show(RowMode),
    Follow,
    Copy,
    Close,
}

pub(super) struct RowRecord<'a> {
    pub(super) row: usize,
    pub(super) preview: &'a Preview,
    pub(super) snapshot: Option<&'a InspectablePreview>,
}

impl RowRecord<'_> {
    fn fields(&self) -> impl Iterator<Item = Inspection<'_>> {
        self.preview.columns.iter().enumerate().zip(self.preview.rows.get(self.row).into_iter().flatten()).map(|((column, name), cell)| Inspection {
            row: self.row,
            column,
            name,
            cell,
            exact: self.snapshot.and_then(|snapshot| snapshot.exact_cell(self.row, column)),
        })
    }

    pub(super) fn lookup_values(&self) -> std::collections::BTreeMap<String, database::SqlParameter> {
        use database::SqlParameter;
        self.fields()
            .filter_map(|field| {
                let value = match field.cell {
                    Cell::Integer(value) => SqlParameter::Integer(*value),
                    Cell::Real(value) if value.is_finite() => SqlParameter::Real(*value),
                    Cell::Text { .. } => {
                        let (text, complete) = field.text()?;
                        if !complete || text.len() > 4096 || text.contains('\0') {
                            return None;
                        }
                        SqlParameter::Text(text.to_owned())
                    }
                    _ => return None,
                };
                Some((field.name.to_owned(), value))
            })
            .collect()
    }

    pub(super) fn json(&self, full: bool) -> String {
        use serde_json::{Map, Value, json};
        let values: Vec<_> = self
            .fields()
            .map(|field| {
                if let Some((value, complete)) = field.text() {
                    let preview = if full { value } else { &value[..value.floor_char_boundary(256)] };
                    return if complete && preview.len() == value.len() { json!(value) } else { json!({"$preview": preview, "$truncated": true}) };
                }
                if let Some((bytes, length)) = field.binary() {
                    let bytes = if full { bytes } else { &bytes[..bytes.len().min(MAX_BINARY_DISPLAY)] };
                    return json!({"$hex": hex(bytes, false, false), "$bytes": length, "$truncated": bytes.len() < length});
                }
                match field.cell {
                    Cell::Null => Value::Null,
                    Cell::Integer(value) => json!(value),
                    Cell::Real(value) if value.is_finite() => json!(value),
                    Cell::Real(value) => json!(value.to_string()),
                    Cell::Text { value, .. } => json!({"$preview": value, "$truncated": true}),
                    Cell::Blob { length, .. } => json!({"$bytes": length, "$truncated": true}),
                }
            })
            .collect();
        let object: Map<String, Value> = self.preview.columns.iter().cloned().zip(values.iter().cloned()).collect();
        let value = if object.len() == values.len() { Value::Object(object) } else { json!({"columns": self.preview.columns, "values": values}) };
        format!("{value:#}")
    }
}

pub(super) fn row_workspace(grid: AnyElement, panel: AnyElement, compact: bool) -> AnyElement {
    div().flex().flex_1().min_w_0().min_h_0().when(compact, |pane| pane.flex_col()).child(grid).child(panel).into_any_element()
}

pub(super) fn row_panel(
    page: &DatabasePage,
    record: RowRecord<'_>,
    mode: RowMode,
    compact: bool,
    can_follow: bool,
    p: &Palette,
    cx: &mut Context<DatabasePage>,
    apply: impl Fn(&mut DatabasePage, RowAction, &mut Window, &mut Context<DatabasePage>) + Copy + 'static,
) -> AnyElement {
    let title = tf("Row {}", &[&(record.row + 1)]);
    let button = |id, label, focus: &FocusHandle, action, cx: &mut Context<DatabasePage>| {
        let selected = matches!(action, RowAction::Show(value) if value == mode);
        inspector_button(id, label, focus, selected, p, cx, move |page, window, cx| apply(page, action, window, cx))
    };
    let content = match mode {
        RowMode::Form => div()
            .flex()
            .flex_col()
            .children(record.fields().map(|field| {
                let (value, guidance) = field.display();
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.))
                    .px(px(12.))
                    .py(px(8.))
                    .border_b_1()
                    .border_color(c(p.border))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .text_size(px(ui::text::XS.0))
                            .child(div().flex_1().min_w_0().font_weight(gpui::FontWeight::SEMIBOLD).child(visible(field.name, 120, false).0))
                            .child(div().flex_none().text_color(c(p.text_muted)).child(field.kind().to_owned())),
                    )
                    .child(div().font_family(ui::MONO_FONT).whitespace_normal().child(value))
                    .children(guidance.map(|label| div().text_color(c(p.text_muted)).text_size(px(ui::text::XS.0)).child(label.to_owned())))
            }))
            .into_any_element(),
        RowMode::Json => div()
            .debug_selector(|| "database-record-json".into())
            .p(px(12.))
            .font_family(ui::MONO_FONT)
            .line_height(px(19.))
            .whitespace_normal()
            .child(record.json(false))
            .into_any_element(),
    };
    div()
        .id("database-row-inspector")
        .debug_selector(|| "database-row-inspector".into())
        .flex()
        .flex_none()
        .flex_col()
        .min_h_0()
        .min_w_0()
        .border_color(c(p.border))
        .bg(c(p.surface))
        .when_else(
            compact,
            |panel| panel.h(px(210.)).max_h(relative(0.5)).border_t_1(),
            |panel| panel.w(relative(0.30)).min_w(px(320.)).max_w(px(600.)).border_l_1(),
        )
        .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
            if event.keystroke.key == "escape" {
                cx.stop_propagation();
                apply(page, RowAction::Close, window, cx);
            }
        }))
        .child(
            div()
                .flex()
                .flex_none()
                .flex_wrap()
                .items_center()
                .gap(px(3.))
                .px(px(8.))
                .py(px(5.))
                .border_b_1()
                .border_color(c(p.border))
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .min_w(px(50.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(said(t("Database Manager"), "database-row-inspector-title", accesskit::Role::Heading, title.clone()))
                        .child(title),
                )
                .child(button("database-row-form", t("Form"), &page.record_form_focus, RowAction::Show(RowMode::Form), cx))
                .child(button("database-row-json", t("JSON"), &page.record_json_focus, RowAction::Show(RowMode::Json), cx))
                .when(mode == RowMode::Json, |bar| bar.child(button("database-row-copy", t("Copy JSON"), &page.inspection_copy_focus, RowAction::Copy, cx)))
                .when(can_follow, |bar| bar.child(button("database-row-follow", t("Follow foreign key…"), &page.record_follow_focus, RowAction::Follow, cx)))
                .child(button("database-row-close", t("Close inspector"), &page.inspection_close_focus, RowAction::Close, cx)),
        )
        .child(div().id("database-row-content").flex_1().min_h_0().overflow_y_scroll().child(content))
        .into_any_element()
}

/// What a cell copy put on the clipboard, so the notice can say it truthfully.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Copied {
    Value,
    /// A shortened value or one with control-character markers.
    Preview,
    /// SQL NULL: an empty string, which a spreadsheet pastes as a blank cell.
    Null,
}

impl Copied {
    pub(super) fn notice(self) -> &'static str {
        match self {
            Self::Value => t("Copied to clipboard."),
            Self::Preview => t("Copied a preview, not the full value."),
            Self::Null => t("The cell is NULL. Copied an empty value."),
        }
    }
}

impl Inspection<'_> {
    pub(super) fn copy(&self) -> (String, Copied) {
        if let Some((text, complete)) = self.text() {
            // A NUL terminates plain text on some clipboards, including CF_UNICODETEXT on Windows.
            let mut value = text.replace('\0', "␀");
            if !complete {
                value.push('…');
            }
            let kind = if complete && !text.contains('\0') { Copied::Value } else { Copied::Preview };
            return (value, kind);
        }
        if let Some((bytes, length)) = self.binary() {
            let clipped = length > bytes.len();
            return (hex(bytes, clipped, false), if clipped { Copied::Preview } else { Copied::Value });
        }
        match self.cell {
            Cell::Null => (String::new(), Copied::Null),
            cell => (super::cell_text(cell), Copied::Value),
        }
    }

    fn copy_label(&self) -> Option<&str> {
        if let Some((text, complete)) = self.text() {
            return Some(if complete && !text.contains('\0') { t("Copy value") } else { t("Copy preview") });
        }
        if let Some((bytes, length)) = self.binary() {
            return Some(if bytes.len() == length { t("Copy hex") } else { t("Copy preview") });
        }
        (!matches!(self.cell, Cell::Null)).then(|| t("Copy value"))
    }

    fn text(&self) -> Option<(&str, bool)> {
        let Cell::Text { value, complete } = self.cell else { return None };
        match self.exact {
            Some(ExactCell::Text(exact)) => Some((exact, true)),
            _ => Some((value, *complete)),
        }
    }

    fn binary(&self) -> Option<(&[u8], usize)> {
        let Cell::Blob { prefix, length } = self.cell else { return None };
        match self.exact {
            Some(ExactCell::Blob(exact)) => Some((exact, exact.len())),
            _ => Some((prefix, *length)),
        }
    }

    fn kind(&self) -> &str {
        match self.cell {
            Cell::Null => t("SQL NULL"),
            Cell::Integer(_) => t("Integer"),
            Cell::Real(_) => t("Real number"),
            Cell::Text { .. } => t("Text"),
            Cell::Blob { .. } => t("Binary"),
        }
    }

    fn display(&self) -> (String, Option<&str>) {
        if let Some((value, complete)) = self.text() {
            if value.is_empty() && complete {
                return (t("Empty text").into(), None);
            }
            let (mut text, clipped, escaped) = visible(value, MAX_TEXT_DISPLAY, true);
            let guidance = if !complete {
                Some(t("Only a preview is available."))
            } else if value.contains('\0') {
                Some(t("Control characters are shown as markers."))
            } else if clipped {
                Some(t("Display shortened. Copy keeps the full value."))
            } else {
                escaped.then(|| t("Control characters are shown as markers."))
            };
            if !complete && !clipped {
                text.push('…');
            }
            return (text, guidance);
        }
        if let Some((bytes, length)) = self.binary() {
            if length == 0 {
                return (t("Empty binary value").into(), None);
            }
            let preview = &bytes[..bytes.len().min(MAX_BINARY_DISPLAY)];
            let guidance = if bytes.len() < length {
                Some(t("Only a preview is available."))
            } else {
                (preview.len() < length).then(|| t("Display shortened. Copy keeps the full value."))
            };
            return (hex(preview, preview.len() < length, true), guidance);
        }
        (if matches!(self.cell, Cell::Null) { t("SQL NULL").into() } else { super::cell_text(self.cell) }, None)
    }
}

pub(super) fn render(
    this: &DatabasePage,
    inspection: &Inspection<'_>,
    viewport_height: gpui::Pixels,
    p: &Palette,
    cx: &mut Context<DatabasePage>,
) -> AnyElement {
    let title = t("Cell inspector");
    let name = visible(inspection.name, 96, false).0;
    let name = if name.is_empty() { "\"\"" } else { &name };
    let metadata = tf("Row {0} · Column {1} · {2}", &[&inspection.row.saturating_add(1), &inspection.column.saturating_add(1), &name]);
    let kind = inspection.kind();
    let (value, guidance) = inspection.display();
    let surface = t("Database Manager");
    let tagged = |id: &'static str, value: String, role| div().relative().child(said(surface, id, role, value.clone())).child(value);
    div()
        .id("sqlite-inspector")
        .debug_selector(|| "sqlite-inspector".into())
        .h((viewport_height * 0.23).clamp(px(190.), px(420.)))
        .max_h(gpui::relative(0.55))
        .min_h_0()
        .flex_none()
        .flex()
        .flex_col()
        .gap(px(5.))
        .border_t_1()
        .border_color(c(p.border))
        .bg(c(p.surface))
        .px(px(9.))
        .py(px(6.))
        .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
            if event.keystroke.key == "escape" {
                cx.stop_propagation();
                this.close_inspection(window, cx);
            }
        }))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(div().flex_1().min_w_0().child(tagged("sqlite-inspector-title", title.into(), accesskit::Role::Heading).truncate()))
                .children(
                    inspection
                        .copy_label()
                        .map(|label| button("sqlite-inspector-copy", label, &this.inspection_copy_focus, p, cx, |this, _, cx| this.copy_inspected_cell(cx))),
                )
                .child(button("sqlite-inspector-close", t("Close inspector"), &this.inspection_close_focus, p, cx, DatabasePage::close_inspection)),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap(px(6.))
                .text_color(c(p.text_muted))
                .text_size(px(ui::text::XS.0))
                .child(tagged("sqlite-inspector-location", metadata, accesskit::Role::Label))
                .children((!matches!(inspection.cell, Cell::Null)).then(|| tagged("sqlite-inspector-kind", kind.into(), accesskit::Role::Label))),
        )
        .child(
            div()
                .id(gpui::SharedString::from(format!("sqlite-cell-inspector-value-{}-{}", inspection.row, inspection.column)))
                .debug_selector(|| "sqlite-inspector-value".into())
                .flex_1()
                .min_h_0()
                .min_w_0()
                .overflow_y_scroll()
                .font_family(ui::MONO_FONT)
                .whitespace_normal()
                .p(px(6.))
                .bg(c(p.bg))
                .child(tagged("sqlite-inspector-document", value, accesskit::Role::Document)),
        )
        .children(guidance.map(|guidance| tagged("sqlite-inspector-guidance", guidance.into(), accesskit::Role::Label).text_color(c(p.text_muted))))
        .into_any_element()
}

fn button(
    id: &'static str,
    title: &str,
    focus: &FocusHandle,
    p: &Palette,
    cx: &mut Context<DatabasePage>,
    activate: fn(&mut DatabasePage, &mut Window, &mut Context<DatabasePage>),
) -> AnyElement {
    inspector_button(id, title, focus, false, p, cx, activate)
}

pub(super) fn inspector_button(
    id: impl Into<gpui::SharedString>,
    title: &str,
    focus: &FocusHandle,
    selected: bool,
    p: &Palette,
    cx: &mut Context<DatabasePage>,
    activate: impl Fn(&mut DatabasePage, &mut Window, &mut Context<DatabasePage>) + Copy + 'static,
) -> AnyElement {
    let id = id.into();
    let glyph = match id.as_ref() {
        "postgres-inspect-row" => Some("panel-right"),
        "database-row-follow" => Some("external-link"),
        "database-row-copy" => Some("copy"),
        "database-row-close" => Some("x"),
        _ => None,
    };
    let json_tab = id.as_ref() == "database-row-json";
    let form_tab = id.as_ref() == "database-row-form";
    let label = title.to_owned();
    let semantic = Control::new(t("Database Manager"), id.to_string(), accesskit::Role::Button, title)
        .focus(focus.clone())
        .selected(selected)
        .on_entity(cx.entity().downgrade(), activate);
    div()
        .id(id.clone())
        .debug_selector(move || id.to_string())
        .relative()
        .track_focus(&focus.clone().tab_stop(true))
        .h(px(26.))
        .when_else(glyph.is_some(), |button| button.w(px(26.)).justify_center(), |button| button.px(px(8.)))
        .flex()
        .flex_none()
        .items_center()
        .border_1()
        .border_color(if glyph.is_some() || form_tab || json_tab { gpui::transparent_black() } else { c(p.border).into() })
        .when(selected, |element| element.bg(c(p.surface_active)))
        .focus(|element| element.border_color(c(p.accent)))
        .rounded(px(theme::radius::SM))
        .hover(|element| element.bg(c(p.surface_hover)))
        .cursor_pointer()
        .when_else(
            glyph.is_some(),
            |button| {
                button
                    .children(glyph.map(|name| ui::icon(name, 14., if selected { p.accent } else { p.text })))
                    .tooltip(move |_, cx| cx.new(|_| super::Tooltip(label.clone().into())).into())
            },
            |button| button.child(if json_tab { "JSON" } else { title }.to_owned()),
        )
        .child(control(semantic))
        .on_click(cx.listener(move |page, event: &gpui::ClickEvent, window, cx| {
            if !event.is_keyboard() {
                activate(page, window, cx);
            }
        }))
        .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
            if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                cx.stop_propagation();
                activate(this, window, cx);
            }
        }))
        .into_any_element()
}

fn hex(bytes: &[u8], truncated: bool, multiline: bool) -> String {
    let mut text = String::from("0x");
    for (index, byte) in bytes.iter().enumerate() {
        if multiline && index > 0 && index % 16 == 0 {
            text.push('\n');
        }
        let _ = write!(text, "{byte:02x}");
    }
    if truncated {
        text.push('…');
    }
    text
}

fn visible(text: &str, limit: usize, multiline: bool) -> (String, bool, bool) {
    let mut chars = text.chars();
    let mut escaped = false;
    let mut value: String = chars
        .by_ref()
        .take(limit)
        .map(|ch| match ch {
            '\t' | '\n' if multiline => ch,
            ch if ext_manifest::is_deceptive(ch) || matches!(ch, '\u{2028}' | '\u{2029}') => {
                escaped = true;
                match ch {
                    '\0' => '␀',
                    '\r' => '␍',
                    _ => '�',
                }
            }
            ch => ch,
        })
        .collect();
    let clipped = chars.next().is_some();
    if clipped {
        value.push('…');
    }
    (value, clipped, escaped)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inspection<'a>(cell: &'a Cell, exact: Option<ExactCell<'a>>) -> Inspection<'a> {
        Inspection { row: 0, column: 0, name: "payload", cell, exact }
    }

    #[test]
    fn inspector_preserves_exact_or_marks_preview_text_and_null() {
        let cell = Cell::Text { value: "first line".into(), complete: false };
        let copy = |exact| inspection(&cell, exact).copy();
        assert_eq!(copy(None), ("first line…".into(), Copied::Preview));
        let exact = "a\r\nb\tc";
        assert_eq!(copy(Some(ExactCell::Text(exact))), (exact.into(), Copied::Value));
        assert_eq!(copy(Some(ExactCell::Text("a\0b"))), ("a␀b".into(), Copied::Preview));
        assert_eq!(copy(Some(ExactCell::Text(""))), (String::new(), Copied::Value));
        assert_eq!(inspection(&Cell::Text { value: "whole".into(), complete: true }, None).copy(), ("whole".into(), Copied::Value));
        assert_eq!(inspection(&Cell::Null, None).copy(), (String::new(), Copied::Null));
        assert_eq!(inspection(&Cell::Integer(-7), None).copy(), ("-7".into(), Copied::Value));
        assert_eq!(visible("a\nb\r\u{202e}", 10, true), ("a\nb␍�".into(), false, true));
    }

    #[test]
    fn inspector_copy_hex_uses_exact_bytes_when_available() {
        let cell = Cell::Blob { prefix: vec![0, 1], length: 3 };
        assert_eq!(inspection(&cell, None).copy(), ("0x0001…".into(), Copied::Preview));
        assert_eq!(inspection(&cell, Some(ExactCell::Blob(&[0, 1, 255]))).copy(), ("0x0001ff".into(), Copied::Value));
        assert_eq!(hex(&[0; 17], false, true), format!("0x{}\n00", "00".repeat(16)));
    }
}
