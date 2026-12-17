//! Successful native Database Manager statements kept for the current database session.

use gpui::{AppContext as _, Context, Focusable as _, Window};

use super::{DatabasePage, browse};
use crate::i18n::{t, tn};
use crate::picker::{Pick, PickItem, Picker, PickerEvent, Source};

const MAX_ENTRIES: usize = 50;
// Matches the native SQLite statement limit.
const MAX_SQL_BYTES: usize = 128 * 1024;
const MAX_LABEL_CHARS: usize = 96;

#[derive(Default)]
pub(super) struct QueryHistory {
    entries: Vec<String>,
}

impl QueryHistory {
    pub(super) fn record(&mut self, sql: &str) {
        if sql.len() > MAX_SQL_BYTES || sql.contains('\0') || sql.trim().is_empty() {
            return;
        }
        let statement = match self.entries.iter().position(|entry| entry == sql) {
            Some(0) => return,
            Some(index) => self.entries.remove(index),
            None => sql.to_owned(),
        };
        self.entries.insert(0, statement);
        self.entries.truncate(MAX_ENTRIES);
    }

    pub(super) fn entries(&self) -> &[String] {
        &self.entries
    }

    pub(super) fn clear(&mut self) {
        self.entries.clear();
    }
}

/// One line for the picker: every line of the statement joined with single spaces. A long statement keeps its start
/// and its end, so two queries that differ only further down still look different.
pub(super) fn history_label(sql: &str) -> String {
    let mut chars = Vec::new();
    for ch in sql.chars() {
        let ch = match ch {
            ch if ch.is_whitespace() => ' ',
            ch if ext_manifest::is_deceptive(ch) => '�',
            ch => ch,
        };
        if ch != ' ' || chars.last().is_some_and(|last| *last != ' ') {
            chars.push(ch);
        }
    }
    if chars.last() == Some(&' ') {
        chars.pop();
    }
    if chars.len() <= MAX_LABEL_CHARS {
        return chars.into_iter().collect();
    }
    let tail = MAX_LABEL_CHARS / 3;
    let head = MAX_LABEL_CHARS - tail - 1;
    let mut label: String = chars[..head].iter().collect::<String>().trim_end().to_owned();
    label.push('…');
    label.push_str(chars[chars.len() - tail..].iter().collect::<String>().trim_start());
    label
}

/// Picker detail for a statement written on several lines.
pub(super) fn history_detail(sql: &str) -> Option<String> {
    let lines = sql.lines().filter(|line| !line.trim().is_empty()).count();
    (lines > 1).then(|| tn("{} line", "{} lines", lines, &[]))
}

pub(super) enum Destination {
    NewTab,
    Clipboard,
}

impl DatabasePage {
    pub(super) fn show_sql_history(&mut self, destination: Destination, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sqlite_sql_available(cx) || self.history.entries().is_empty() {
            return;
        }
        let Some(owner) = self.saved_query_owner(cx) else { return };
        let title = match destination {
            Destination::NewTab => t("Choose a previous query"),
            Destination::Clipboard => t("Copy from SQL history…"),
        };
        let entries = self.history.entries().to_vec();
        let items = entries.iter().map(|sql| PickItem { label: history_label(sql).into(), detail: history_detail(sql).map(Into::into), keys: None }).collect();
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], title, "", None, cx));
        let subscription = cx.subscribe_in(&picker, window, move |page, picker, event: &PickerEvent, window, cx| {
            if page.inline_picker.as_ref().is_none_or(|active| &active.picker != picker) {
                return;
            }
            let query = match event {
                PickerEvent::Confirm(Pick::Item { source: 0, index }) => entries.get(*index),
                PickerEvent::Dismiss => None,
                _ => return,
            };
            page.inline_picker = None;
            if let Some(query) = query
                && page.saved_query_owner(cx).as_ref() == Some(&owner)
            {
                match destination {
                    Destination::NewTab => page.open_saved_query_draft(&owner, query, window, cx),
                    Destination::Clipboard => {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(query.clone()));
                        page.info = Some(t("Copied to clipboard.").into());
                    }
                }
            }
            if let Some(field) = page.active_sql() {
                window.focus(&field.focus_handle(cx));
            }
            cx.notify();
        });
        window.focus(&picker.focus_handle(cx));
        self.inline_picker = Some(browse::InlinePicker { picker, _subscription: subscription });
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_keeps_exact_sql_in_unique_most_recent_order_with_a_bound() {
        let mut history = QueryHistory::default();
        let sql = " \r\nSELECT 'İstanbul'\r\n";
        history.record(sql);
        history.record("SELECT 'İstanbul'");
        history.record(sql);
        assert_eq!(history.entries(), [sql, "SELECT 'İstanbul'"]);

        for index in 0..MAX_ENTRIES {
            history.record(&format!("SELECT {index}"));
        }
        let next = history.entries().last().unwrap().to_owned();
        history.record(&next);
        assert_eq!(history.entries().len(), MAX_ENTRIES);
        assert_eq!(history.entries()[0], "SELECT 0");
        assert!(history.entries().iter().all(|entry| entry != sql));
        history.record(" \r\n");
        history.record("SELECT '\0'");
        history.record(&"é".repeat(MAX_SQL_BYTES / 2 + 1));
        assert_eq!(history.entries().len(), MAX_ENTRIES);
        assert_eq!(history.entries()[0], "SELECT 0");
        history.clear();
        assert!(history.entries().is_empty());
    }

    #[test]
    fn picker_label_is_single_line_safe_and_bounded_without_changing_sql() {
        let _english = crate::i18n::LangGuard::set("en");
        assert_eq!(history_label(" \r\n SELECT\t'🐈\u{202e}'\r\n FROM cats"), "SELECT '🐈�' FROM cats");
        assert_eq!(history_label("SELECT '茶'\r\n  "), "SELECT '茶'");
        let label = history_label(&"🐈".repeat(MAX_LABEL_CHARS + 1));
        assert_eq!(label.chars().count(), MAX_LABEL_CHARS);
        assert_eq!(label, format!("{}…{}", "🐈".repeat(MAX_LABEL_CHARS - MAX_LABEL_CHARS / 3 - 1), "🐈".repeat(MAX_LABEL_CHARS / 3)));
        assert_eq!(history_detail("SELECT 1"), None);
        assert_eq!(history_detail("SELECT 1\r\n\r\nFROM t\nWHERE id = 3").as_deref(), Some("3 lines"));
    }

    #[test]
    fn picker_labels_tell_apart_queries_that_differ_on_a_later_line_or_at_the_end() {
        let first = "SELECT id, name\nFROM customers\nWHERE city = 'İstanbul'";
        let second = "SELECT id, name\nFROM customers\nWHERE city = 'Ankara'";
        assert_eq!(history_label(first), "SELECT id, name FROM customers WHERE city = 'İstanbul'");
        assert_ne!(history_label(first), history_label(second));
        let columns = (0..40).map(|index| format!("column_{index}")).collect::<Vec<_>>().join(", ");
        let long = |id: u32| format!("SELECT {columns}\nFROM orders\nWHERE id = {id}");
        let (one, two) = (history_label(&long(1)), history_label(&long(2)));
        assert!(one.starts_with("SELECT column_0, column_1") && one.contains('…') && one.ends_with("WHERE id = 1"), "{one}");
        assert_ne!(one, two);
        assert!(one.chars().count() <= MAX_LABEL_CHARS);
    }
}
