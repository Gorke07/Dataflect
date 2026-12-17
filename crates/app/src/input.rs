//! Text field (search query, globs; commit message in multi-line mode). IME-aware.

use std::ops::Range;
use std::sync::Arc;
use std::time::Instant;

use ext_manifest::limits::UI_TEXT_LEN;
use ext_ui::CodeSuggestion;
use gpui::{
    App, ClipboardItem, Context, ElementInputHandler, EntityInputHandler, EventEmitter, FocusHandle, Focusable, Pixels, Point, ScrollHandle, SharedString,
    UTF16Selection, Window, actions, canvas, div, prelude::*, px, relative,
};

use crate::a11y_controls::{Control, control};
use crate::editor::{IndentLine, OutdentLine, ToggleComment};
use crate::ui::{c, palette, text};

#[path = "input_completion.rs"]
mod completion;
use completion::{Completion, CompletionState};

#[path = "input_history.rs"]
mod history;
use history::{EditGroup, EditHistory, EditSnapshot};

#[path = "input_lines.rs"]
mod lines;
use lines::{LineOperation, edit_lines};

actions!(
    text_field,
    [
        FieldLeft,
        FieldRight,
        FieldUp,
        FieldDown,
        FieldSelectLeft,
        FieldSelectRight,
        FieldSelectUp,
        FieldSelectDown,
        FieldSelectHome,
        FieldSelectEnd,
        FieldShowCompletion,
        FieldCompleteTab,
        FieldCompleteEnter,
        FieldHome,
        FieldEnd,
        FieldBackspace,
        FieldDelete,
        FieldSelectAll,
        FieldPaste,
        FieldCopy,
        FieldCut,
        FieldUndo,
        FieldRedo,
        FieldSubmit,
        FieldSubmitAtCursor,
        FieldEscape,
        FieldNewline
    ]
);

const CODE_LINE_HEIGHT: f32 = 18.;
const CODE_PADDING: f32 = 4.;
const SQL_COMPLETION_SHORTCUT_HINT: &str = crate::i18n::tr("Ctrl+Space for SQL suggestions");
pub(crate) const CODE_VIEW_HEIGHT: f32 = CODE_LINE_HEIGHT * 7. + 2. * CODE_PADDING;
pub(crate) const DATABASE_SQL_MIN_VIEW_HEIGHT: f32 = CODE_LINE_HEIGHT * 2. + 2. * CODE_PADDING;

pub enum FieldEvent {
    Changed,
    Submit,
    SubmitAtCursor { cursor: usize },
    Escape,
}

pub struct TextField {
    text: String,
    /// Byte offset.
    cursor: usize,
    selection_anchor: Option<usize>,
    marked: Option<Range<usize>>,
    placeholder: SharedString,
    focus_handle: FocusHandle,
    /// Line breaks are kept (⇧↵ new line, pasted lines stay).
    multiline: bool,
    /// ↵ is a line break and ⌘↵ (Ctrl+↵) submits: for a message of several paragraphs, where Return is typed often.
    modifier_submits: bool,
    code_scroll: Option<ScrollHandle>,
    code_selecting: bool,
    reveal_caret: bool,
    completion: CompletionState,
    database_sql_accessibility: bool,
    history: Option<EditHistory>,
    /// The user can move the caret, select and copy, but not change the text (a disabled extension view input).
    read_only: bool,
}

impl EventEmitter<FieldEvent> for TextField {}

impl Focusable for TextField {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl TextField {
    pub fn new(placeholder: &str, cx: &mut Context<Self>) -> Self {
        TextField {
            text: String::new(),
            cursor: 0,
            selection_anchor: None,
            marked: None,
            placeholder: placeholder.to_string().into(),
            focus_handle: cx.focus_handle(),
            multiline: false,
            modifier_submits: false,
            code_scroll: None,
            code_selecting: false,
            reveal_caret: false,
            completion: CompletionState::default(),
            database_sql_accessibility: false,
            history: None,
            read_only: false,
        }
    }

    pub fn multiline(mut self) -> Self {
        self.multiline = true;
        self
    }

    pub(crate) fn with_tab_stop(mut self) -> Self {
        self.focus_handle = self.focus_handle.tab_stop(true);
        self
    }

    pub(crate) fn with_database_sql_accessibility(mut self) -> Self {
        self.database_sql_accessibility = true;
        self
    }

    /// A multi-line field in which ↵ starts a new line and ⌘↵ (Ctrl+↵) submits.
    pub fn modifier_submits(mut self) -> Self {
        self.multiline = true;
        self.modifier_submits = true;
        self
    }

    pub(crate) fn code_input(mut self) -> Self {
        self.code_scroll = Some(ScrollHandle::new());
        self.history = Some(EditHistory::default());
        self.modifier_submits()
    }

    pub(crate) fn is_code_input(&self) -> bool {
        self.code_scroll.is_some()
    }

    pub(crate) fn code_suggestions(&self) -> &[CodeSuggestion] {
        self.completion.items()
    }

    pub(crate) fn set_code_suggestions(&mut self, items: &[CodeSuggestion], cx: &mut Context<Self>) {
        self.completion.set_items(items);
        cx.notify();
    }

    pub(crate) fn set_sqlite_completion_catalog(&mut self, catalog: Option<Arc<[database::CompletionRelation]>>, cx: &mut Context<Self>) {
        if self.completion.set_sqlite_catalog(catalog, &self.text, self.cursor) {
            cx.notify();
        }
    }

    pub(crate) fn set_postgres_completion(&mut self, matcher: Arc<crate::database_sql_completion::PostgresCompletion>, cx: &mut Context<Self>) {
        self.completion.set_postgres_matcher(matcher, &self.text, self.cursor);
        cx.notify();
    }

    pub(crate) fn is_read_only(&self) -> bool {
        self.read_only
    }

    /// Read-only: typing, pasting, cutting, undo, the accessible value and submit do nothing; the text set by
    /// `set_text` still shows.
    pub(crate) fn set_read_only(&mut self, read_only: bool, cx: &mut Context<Self>) {
        if self.read_only != read_only {
            self.read_only = read_only;
            self.marked = None;
            self.completion.dismiss();
            cx.notify();
        }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// Shown while the field is empty (a source control provider sets its own).
    pub fn set_placeholder(&mut self, placeholder: &str) {
        if self.placeholder != placeholder {
            self.placeholder = placeholder.to_string().into();
        }
    }

    /// Replace the text and leave all of it selected (so typing replaces it).
    pub fn set_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.replace_text(text, true, cx);
    }

    /// Restore a draft with the caret at its end and no active selection.
    pub(crate) fn set_text_at_end(&mut self, text: &str, cx: &mut Context<Self>) {
        self.replace_text(text, false, cx);
    }

    fn replace_text(&mut self, text: &str, select_all: bool, cx: &mut Context<Self>) {
        if let Some(history) = &mut self.history {
            history.clear();
        }
        self.text = if self.multiline { text.to_string() } else { text.replace('\n', " ") };
        self.cursor = self.text.len();
        self.selection_anchor = (select_all && !self.text.is_empty()).then_some(0);
        self.code_selecting = false;
        self.marked = None;
        self.completion.dismiss();
        if let Some(scroll) = &self.code_scroll {
            scroll.set_offset(Point::default());
        }
        cx.emit(FieldEvent::Changed);
        cx.notify();
    }

    fn user_text(&self, text: &str) -> String {
        text.replace("\r\n", "\n")
            .chars()
            .filter_map(|ch| match ch {
                '\n' if self.multiline => Some('\n'),
                '\t' if self.code_scroll.is_some() => Some('\t'),
                '\n' => Some(' '),
                _ => (!ch.is_control()).then_some(ch),
            })
            .collect()
    }

    /// Replace the value as an edit while retaining the caret or selection where possible.
    pub(crate) fn set_accessible_value(&mut self, text: &str, cx: &mut Context<Self>) {
        let text = self.user_text(text);
        if self.read_only || text == self.text {
            return;
        }
        self.record_edit(EditGroup::Atomic);
        let project = |at: usize| text.char_indices().nth(self.text[..at].chars().count()).map_or(text.len(), |(byte, _)| byte);
        let (anchor, cursor) = if self.selection_range() == Some(0..self.text.len()) {
            if self.selection_reversed() { (Some(text.len()), 0) } else { (Some(0), text.len()) }
        } else {
            (self.selection_anchor.map(project), project(self.cursor))
        };
        self.cursor = cursor;
        self.selection_anchor = anchor.filter(|&at| at != cursor);
        self.marked = None;
        self.text = text;
        self.completion.dismiss();
        self.reveal_caret = self.is_code_input();
        cx.emit(FieldEvent::Changed);
        cx.notify();
    }

    /// Replace a code draft with one undoable edit, preserving formatter output bytes.
    pub(crate) fn apply_code_format(&mut self, text: &str, cx: &mut Context<Self>) {
        if self.is_code_input() && text != self.text && text.chars().count() <= UI_TEXT_LEN {
            self.edit_normalized(0..self.text.len(), text, EditGroup::Atomic, cx);
            self.completion.dismiss();
        }
    }

    fn edit(&mut self, range: Range<usize>, new: &str, cx: &mut Context<Self>) {
        let new = self.user_text(new);
        self.edit_normalized(range, &new, EditGroup::Atomic, cx);
    }

    fn edit_normalized(&mut self, range: Range<usize>, new: &str, group: EditGroup, cx: &mut Context<Self>) {
        if self.read_only || (new.is_empty() && range.is_empty()) {
            return;
        }
        if &self.text[range.clone()] != new || matches!(group, EditGroup::Composition) {
            self.record_edit(group);
        } else if matches!(group, EditGroup::Atomic) {
            self.break_edit_group();
        }
        let start = range.start;
        self.text.replace_range(range, new);
        self.cursor = start + new.len();
        self.selection_anchor = None;
        self.marked = None;
        self.reveal_caret = self.is_code_input();
        if self.is_code_input() {
            self.completion.request(&self.text, self.cursor, false);
        }
        cx.emit(FieldEvent::Changed);
        cx.notify();
    }

    fn record_edit(&mut self, group: EditGroup) {
        if let Some(history) = &mut self.history {
            history.record(EditSnapshot { text: self.text.clone(), cursor: self.cursor, anchor: self.selection_anchor }, group, Instant::now());
        }
    }

    fn break_edit_group(&mut self) {
        if let Some(history) = &mut self.history {
            history.break_group();
        }
    }

    fn restore_history(&mut self, redo: bool, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let Some(history) = &mut self.history else { return };
        let available = if redo { history.can_redo() } else { history.can_undo() };
        if !available {
            return;
        }
        let current = EditSnapshot { text: self.text.clone(), cursor: self.cursor, anchor: self.selection_anchor };
        let restored = if redo { history.redo(current) } else { history.undo(current) };
        let Some(EditSnapshot { text, cursor, anchor }) = restored else { return };
        self.text = text;
        self.cursor = cursor;
        self.selection_anchor = anchor;
        self.marked = None;
        self.code_selecting = false;
        self.reveal_caret = true;
        self.completion.dismiss();
        cx.emit(FieldEvent::Changed);
        cx.notify();
    }

    fn prev_char(&self) -> usize {
        self.text[..self.cursor].char_indices().next_back().map_or(0, |(i, _)| i)
    }

    fn next_char(&self) -> usize {
        self.text[self.cursor..].chars().next().map_or(self.cursor, |c| self.cursor + c.len_utf8())
    }

    fn selection_range(&self) -> Option<Range<usize>> {
        self.selection_anchor.filter(|&anchor| anchor != self.cursor).map(|anchor| anchor.min(self.cursor)..anchor.max(self.cursor))
    }

    pub(crate) fn partial_code_selection(&self) -> Option<Range<usize>> {
        self.selection_range().filter(|range| self.is_code_input() && (range.start != 0 || range.end != self.text.len()))
    }

    pub(crate) fn code_selection_or_cursor(&self) -> Range<usize> {
        debug_assert!(self.is_code_input());
        self.selection_or_cursor()
    }

    fn selection_or_cursor(&self) -> Range<usize> {
        self.selection_range().unwrap_or(self.cursor..self.cursor)
    }

    fn selection_reversed(&self) -> bool {
        self.selection_anchor.is_some_and(|anchor| anchor > self.cursor)
    }

    fn set_caret(&mut self, at: usize, anchor: Option<usize>, cx: &mut Context<Self>) {
        self.break_edit_group();
        self.cursor = self.text.floor_char_boundary(at.min(self.text.len()));
        self.selection_anchor = anchor.filter(|&anchor| anchor != self.cursor);
        self.marked = None;
        self.reveal_caret = self.is_code_input();
        self.completion.dismiss();
        cx.notify();
    }

    pub(crate) fn move_to(&mut self, at: usize, cx: &mut Context<Self>) {
        self.set_caret(at, None, cx);
    }

    fn extend_selection_to(&mut self, at: usize, cx: &mut Context<Self>) {
        self.set_caret(at, Some(self.selection_anchor.unwrap_or(self.cursor)), cx);
    }

    fn left(&mut self, _: &FieldLeft, _: &mut Window, cx: &mut Context<Self>) {
        let at = self.selection_range().map_or_else(|| self.prev_char(), |range| range.start);
        self.move_to(at, cx);
    }
    fn right(&mut self, _: &FieldRight, _: &mut Window, cx: &mut Context<Self>) {
        let at = self.selection_range().map_or_else(|| self.next_char(), |range| range.end);
        self.move_to(at, cx);
    }

    fn code_line_target(&self, down: bool) -> Option<usize> {
        let start = self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1);
        let target = if down {
            self.text[self.cursor..].find('\n').map(|i| self.cursor + i + 1)
        } else {
            start.checked_sub(1).map(|newline| self.text[..newline].rfind('\n').map_or(0, |i| i + 1))
        };
        target.map(|target| {
            let column = self.text[start..self.cursor].chars().count();
            let line = self.text[target..].split('\n').next().unwrap_or_default();
            let at = line.char_indices().nth(column).map_or(line.len(), |(i, _)| i);
            target + at
        })
    }

    fn up(&mut self, _: &FieldUp, _: &mut Window, cx: &mut Context<Self>) {
        self.move_code_cursor(false, cx);
    }

    fn down(&mut self, _: &FieldDown, _: &mut Window, cx: &mut Context<Self>) {
        self.move_code_cursor(true, cx);
    }

    fn select_left(&mut self, _: &FieldSelectLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.extend_selection_to(self.prev_char(), cx);
    }

    fn select_right(&mut self, _: &FieldSelectRight, _: &mut Window, cx: &mut Context<Self>) {
        self.extend_selection_to(self.next_char(), cx);
    }

    fn select_up(&mut self, _: &FieldSelectUp, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(at) = self.code_line_target(false) {
            self.extend_selection_to(at, cx);
        }
    }

    fn select_down(&mut self, _: &FieldSelectDown, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(at) = self.code_line_target(true) {
            self.extend_selection_to(at, cx);
        }
    }

    fn select_home(&mut self, _: &FieldSelectHome, _: &mut Window, cx: &mut Context<Self>) {
        self.extend_selection_to(0, cx);
    }

    fn select_end(&mut self, _: &FieldSelectEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.extend_selection_to(self.text.len(), cx);
    }

    fn show_completion(&mut self, _: &FieldShowCompletion, _: &mut Window, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        self.completion.request(&self.text, self.cursor, true);
        cx.notify();
    }

    fn current_completion(&self) -> Option<Completion<'_>> {
        if self.selection_range().is_some() || self.marked.is_some() {
            return None;
        }
        self.completion.current(&self.text, self.cursor)
    }

    fn native_completion_empty(&self) -> bool {
        self.selection_range().is_none() && self.marked.is_none() && self.completion.native_explicit_empty()
    }

    pub(crate) fn dismiss_sql_suggestions(&mut self, cx: &mut Context<Self>) {
        if self.completion.dismiss_native() {
            cx.notify();
        }
    }

    #[cfg(test)]
    pub(crate) fn completion_count_for_test(&self) -> usize {
        self.current_completion().map_or(0, |completion| completion.items.len())
    }

    fn move_code_cursor(&mut self, down: bool, cx: &mut Context<Self>) {
        if let Some(len) = self.current_completion().map(|c| c.items.len()) {
            self.completion.move_selection(down, len);
            cx.notify();
        } else if let Some(at) = self.code_line_target(down) {
            self.move_to(at, cx);
        }
    }

    fn insert_completion(&mut self, token: Range<usize>, insertion: &str, cx: &mut Context<Self>) {
        self.edit(token, insertion, cx);
        self.completion.dismiss();
    }

    fn accept_completion(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(current) = self.current_completion() else { return false };
        let text = current.items[current.selected].insert_text.clone();
        self.insert_completion(current.token, &text, cx);
        true
    }

    fn complete_tab(&mut self, _: &FieldCompleteTab, window: &mut Window, cx: &mut Context<Self>) {
        if !self.accept_completion(cx) {
            window.focus_next();
        }
    }

    fn complete_enter(&mut self, _: &FieldCompleteEnter, window: &mut Window, cx: &mut Context<Self>) {
        if !self.accept_completion(cx) {
            self.newline(&FieldNewline, window, cx);
        }
    }
    fn home(&mut self, _: &FieldHome, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(0, cx);
    }
    fn end(&mut self, _: &FieldEnd, _: &mut Window, cx: &mut Context<Self>) {
        self.move_to(self.text.len(), cx);
    }
    fn backspace(&mut self, _: &FieldBackspace, _: &mut Window, cx: &mut Context<Self>) {
        let (range, group) = match self.selection_range() {
            Some(range) => (range, EditGroup::Atomic),
            None => (self.prev_char()..self.cursor, EditGroup::Backspace),
        };
        self.edit_normalized(range, "", group, cx);
    }
    fn delete(&mut self, _: &FieldDelete, _: &mut Window, cx: &mut Context<Self>) {
        let (range, group) = match self.selection_range() {
            Some(range) => (range, EditGroup::Atomic),
            None => (self.cursor..self.next_char(), EditGroup::Delete),
        };
        self.edit_normalized(range, "", group, cx);
    }
    fn select_all(&mut self, _: &FieldSelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.set_caret(self.text.len(), Some(0), cx);
        self.reveal_caret = false;
    }
    fn paste(&mut self, _: &FieldPaste, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(t) = cx.read_from_clipboard().and_then(|i| i.text()) {
            self.edit(self.selection_or_cursor(), &t, cx);
        }
    }
    fn copy(&mut self, _: &FieldCopy, _: &mut Window, cx: &mut Context<Self>) {
        let value = self.selection_range().map_or(self.text.as_str(), |range| &self.text[range]);
        cx.write_to_clipboard(ClipboardItem::new_string(value.to_string()));
    }
    fn cut(&mut self, _: &FieldCut, _: &mut Window, cx: &mut Context<Self>) {
        if !self.read_only
            && let Some(range) = self.selection_range()
        {
            cx.write_to_clipboard(ClipboardItem::new_string(self.text[range.clone()].to_string()));
            self.edit(range, "", cx);
        }
    }
    fn undo(&mut self, _: &FieldUndo, _: &mut Window, cx: &mut Context<Self>) {
        self.restore_history(false, cx);
    }

    fn redo(&mut self, _: &FieldRedo, _: &mut Window, cx: &mut Context<Self>) {
        self.restore_history(true, cx);
    }

    fn transform_lines(&mut self, operation: LineOperation, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        let Some(edit) = edit_lines(&self.text, self.cursor, self.selection_anchor, operation) else { return };
        let removed = self.text[edit.range.clone()].chars().count();
        let inserted = edit.replacement.chars().count();
        if inserted > removed && self.text.chars().count() + (inserted - removed) > UI_TEXT_LEN {
            return;
        }
        self.edit_normalized(edit.range, &edit.replacement, EditGroup::Atomic, cx);
        self.cursor = edit.cursor;
        self.selection_anchor = edit.anchor;
        self.completion.dismiss();
    }

    fn indent_line(&mut self, _: &IndentLine, _: &mut Window, cx: &mut Context<Self>) {
        self.transform_lines(LineOperation::Indent, cx);
    }

    fn outdent_line(&mut self, _: &OutdentLine, _: &mut Window, cx: &mut Context<Self>) {
        self.transform_lines(LineOperation::Outdent, cx);
    }

    fn toggle_comment(&mut self, _: &ToggleComment, _: &mut Window, cx: &mut Context<Self>) {
        self.transform_lines(LineOperation::ToggleComment, cx);
    }

    fn submit(&mut self, _: &FieldSubmit, _: &mut Window, cx: &mut Context<Self>) {
        self.emit_submit(FieldEvent::Submit, cx);
    }

    fn submit_at_cursor(&mut self, _: &FieldSubmitAtCursor, _: &mut Window, cx: &mut Context<Self>) {
        self.emit_submit(FieldEvent::SubmitAtCursor { cursor: self.cursor }, cx);
    }

    fn emit_submit(&mut self, event: FieldEvent, cx: &mut Context<Self>) {
        if self.read_only {
            return;
        }
        self.break_edit_group();
        if self.current_completion().is_some() || self.native_completion_empty() {
            self.completion.dismiss();
            cx.notify();
        }
        cx.emit(event);
    }
    fn newline(&mut self, _: &FieldNewline, _: &mut Window, cx: &mut Context<Self>) {
        if self.multiline {
            self.edit(self.selection_or_cursor(), "\n", cx);
        }
    }

    fn escape(&mut self, _: &FieldEscape, _: &mut Window, cx: &mut Context<Self>) {
        if self.current_completion().is_some() || self.native_completion_empty() {
            self.completion.dismiss();
            cx.notify();
        } else {
            cx.emit(FieldEvent::Escape);
        }
    }

    fn byte_of_utf16(text: &str, cu: usize) -> usize {
        let mut units = 0;
        for (b, ch) in text.char_indices() {
            if units >= cu {
                return b;
            }
            units += ch.len_utf16();
        }
        text.len()
    }

    fn byte_range_of_utf16(&self, range: Range<usize>) -> Range<usize> {
        let start = Self::byte_of_utf16(&self.text, range.start);
        let end = Self::byte_of_utf16(&self.text, range.end);
        start.min(end)..start.max(end)
    }

    fn ime_replacement_range(&self, range: Option<Range<usize>>) -> Range<usize> {
        range.map(|r| self.byte_range_of_utf16(r)).or_else(|| self.marked.clone()).unwrap_or_else(|| self.selection_or_cursor())
    }

    fn utf16_of(&self, byte: usize) -> usize {
        self.text[..self.text.floor_char_boundary(byte.min(self.text.len()))].encode_utf16().count()
    }

    fn completion_menu(
        &self,
        list: Completion<'_>,
        semantic: Option<(&str, u64)>,
        announcement: Option<Control>,
        p: &theme::Palette,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let cursor = self.cursor;
        let token = self.text[list.token.clone()].to_string();
        let range = list.token;
        let surface = crate::i18n::t("Database Manager");
        let menu = div()
            .id("code-completion")
            .debug_selector(|| "code-completion".into())
            .relative()
            .w(px(320.))
            .p(px(theme::SPACE[1]))
            .rounded(px(theme::radius::MD))
            .border_1()
            .border_color(c(p.border))
            .bg(c(p.surface))
            .occlude()
            .flex()
            .flex_col()
            .gap(px(theme::SPACE[1]))
            .when_some(semantic, |menu, (key, _)| menu.child(control(Control::text(surface, key, accesskit::Role::ListBox, crate::i18n::t("SQL suggestions")))))
            .children(list.items.into_iter().enumerate().map(|(index, item)| {
                let selected = index == list.selected;
                let item = item.into_owned();
                let (range, token) = (range.clone(), token.clone());
                let option_label = item.label.clone();
                let revision = semantic.map(|(_, revision)| revision);
                let activate = move |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
                    if this.focus_handle.is_focused(window)
                        && revision.is_none_or(|revision| this.completion.native_popup_revision() == Some(revision))
                        && this.cursor == cursor
                        && this.text.get(range.clone()) == Some(token.as_str())
                        && this
                            .current_completion()
                            .is_some_and(|current| current.token == range && current.items.iter().any(|candidate| candidate.as_ref() == &item))
                    {
                        this.insert_completion(range.clone(), &item.insert_text, cx);
                    }
                };
                div()
                    .id(index)
                    .debug_selector(move || format!("code-completion-item-{index}"))
                    .relative()
                    .cursor_pointer()
                    .h(px(25.))
                    .px(px(theme::SPACE[2]))
                    .flex()
                    .items_center()
                    .rounded(px(theme::radius::SM))
                    .when(selected, |d| d.bg(c(crate::ui::focused_selection(p))))
                    .hover(|s| s.bg(c(p.surface_hover)))
                    .when_some(semantic, |row, (key, _)| {
                        row.child(control(
                            Control::new(surface, format!("{key}-{index}"), accesskit::Role::ListBoxOption, &option_label)
                                .child_of(key)
                                .selected(selected)
                                .on_entity(cx.weak_entity(), activate.clone()),
                        ))
                    })
                    .child(div().min_w_0().truncate().child(option_label))
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            activate(this, window, cx);
                            cx.stop_propagation();
                        }),
                    )
            }))
            .children(announcement.map(control));
        Self::completion_popup(menu.into_any_element())
    }

    fn completion_empty_popup(message: &'static str, status: Control, p: &theme::Palette) -> gpui::AnyElement {
        Self::completion_popup(
            div()
                .id("sql-completion-empty")
                .relative()
                .max_w(px(280.))
                .px(px(theme::SPACE[2]))
                .py(px(theme::SPACE[1]))
                .rounded(px(theme::radius::MD))
                .border_1()
                .border_color(c(p.border))
                .bg(c(p.surface))
                .text_color(c(p.text_muted))
                .occlude()
                .whitespace_normal()
                .child(message)
                .child(control(status))
                .into_any_element(),
        )
    }

    fn completion_popup(menu: gpui::AnyElement) -> gpui::AnyElement {
        canvas(
            move |bounds, window, cx| {
                if !window.content_mask().bounds.contains(&bounds.origin) {
                    return;
                }
                let position = gpui::point(bounds.left(), bounds.bottom() + px(2.));
                let mut popup = gpui::anchored().position(position).child(menu).into_any_element();
                popup.layout_as_root(gpui::size(gpui::AvailableSpace::MaxContent, gpui::AvailableSpace::MaxContent), window, cx);
                window.defer_draw(popup, Point::default(), 0);
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full()
        .into_any_element()
    }

    const CODE_TAB: &str = "    ";

    fn code_shape(line: String, color: gpui::Hsla, window: &Window) -> gpui::ShapedLine {
        let run =
            gpui::TextRun { len: line.len(), font: gpui::font(crate::ui::MONO_FONT), color, background_color: None, underline: None, strikethrough: None };
        window.text_system().shape_line(line.into(), px(text::SM.0), &[run], None)
    }

    fn code_display_offset(line: &str, source: usize) -> usize {
        source + (Self::CODE_TAB.len() - 1) * line[..source].bytes().filter(|&ch| ch == b'\t').count()
    }

    fn code_byte_at(&self, position: Point<Pixels>, scroll: &ScrollHandle, color: gpui::Hsla, window: &Window) -> usize {
        let origin = scroll.bounds().origin + scroll.offset();
        let y = (f32::from(position.y - origin.y) - CODE_PADDING).max(0.);
        let mut lines = self.text.split('\n').scan(0, |start, line| {
            let row = (*start, line);
            *start += line.len() + 1;
            Some(row)
        });
        let Some((start, line)) = lines.nth((y / CODE_LINE_HEIGHT) as usize) else {
            return self.text.len();
        };
        if position.x <= origin.x {
            return start;
        }
        let layout = Self::code_shape(line.replace('\t', Self::CODE_TAB), color, window);
        let target = layout.closest_index_for_x(position.x - origin.x);
        let mut displayed = 0;
        for (source, ch) in line.char_indices() {
            let width = if ch == '\t' { Self::CODE_TAB.len() } else { ch.len_utf8() };
            if target < displayed + width {
                return start + source + usize::from(ch == '\t' && target - displayed >= width / 2);
            }
            displayed += width;
        }
        start + line.len()
    }

    fn code_lines(
        &self,
        scroll: ScrollHandle,
        reveal: bool,
        mut popup: Option<gpui::AnyElement>,
        p: &theme::Palette,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let focused = self.focus_handle.is_focused(window);
        let color = c(p.text).into();
        let selection = self.selection_range();
        let display = |text: &str| text.replace('\t', Self::CODE_TAB);
        let end_width = Self::code_shape(" ".into(), color, window).width.max(px(1.5));
        let mut content = div().flex().flex_col().flex_none().min_w(relative(1.)).py(px(CODE_PADDING));
        let mut start = 0;
        for line in self.text.split('\n') {
            let (a, b) = (start, start + line.len());
            start = b + 1;
            let mut row = div().relative().flex().items_center().h(px(CODE_LINE_HEIGHT)).pr(end_width).flex_none();
            let selected = selection.as_ref().filter(|range| range.start <= b && range.end > a);
            let caret_here = (selection.is_none() || reveal && focused) && (a..=b).contains(&self.cursor);
            let shown = display(line);
            let layout = (selected.is_some() || caret_here).then(|| Self::code_shape(shown.clone(), color, window));
            let x_at = |at| layout.as_ref().map_or(px(0.), |layout| layout.x_for_index(Self::code_display_offset(line, at - a)));
            if let Some(range) = selected {
                let x0 = x_at(range.start.max(a));
                let includes_break = range.end > b && b < self.text.len();
                let x1 = x_at(range.end.min(b)) + if includes_break { end_width } else { px(0.) };
                let left = x0.min(x1);
                row = row.child(div().absolute().top_0().left(left).w(x0.max(x1) - left).h_full().bg(c(p.selection)));
            }
            row = row.child(if self.text.is_empty() {
                let placeholder = crate::i18n::t(&self.placeholder);
                let hint = if self.database_sql_accessibility {
                    format!("{placeholder} · {}", crate::i18n::t(SQL_COMPLETION_SHORTCUT_HINT))
                } else {
                    placeholder.to_owned()
                };
                div().text_color(c(p.text_muted)).child(hint)
            } else {
                div().child(shown)
            });
            if caret_here {
                let scroll = scroll.clone();
                let mut caret = div()
                    .absolute()
                    .top_0()
                    .left(x_at(self.cursor))
                    .w(px(1.5))
                    .h_full()
                    .when(focused && selection.is_none(), |d| d.bg(c(p.accent)))
                    .children(popup.take());
                if reveal && focused {
                    caret = caret.child(
                        canvas(
                            |bounds, _, _| bounds,
                            move |_, caret, window, cx| {
                                let viewport = scroll.bounds();
                                let mut offset = scroll.offset();
                                let keep_visible = |start: Pixels, end: Pixels, visible_start: Pixels, visible_end: Pixels| {
                                    (visible_start - start).max(px(0.)) + (visible_end - end).min(px(0.))
                                };
                                offset.x += keep_visible(caret.left(), caret.right(), viewport.left(), viewport.right());
                                offset.y += keep_visible(caret.top(), caret.bottom(), viewport.top() + px(CODE_PADDING), viewport.bottom() - px(CODE_PADDING));
                                if offset != scroll.offset() {
                                    let view = window.current_view();
                                    cx.defer(move |cx| {
                                        scroll.set_offset(offset);
                                        cx.notify(view);
                                    });
                                }
                            },
                        )
                        .absolute()
                        .size_full(),
                    );
                }
                row = row.child(caret);
            }
            content = content.child(row.debug_selector(move || format!("extension-code-line-{a}")));
        }
        let click_scroll = scroll.clone();
        let drag_scroll = scroll.clone();
        div()
            .id("extension-code-viewport")
            .debug_selector(|| "extension-code-viewport".into())
            .flex()
            .flex_col()
            .items_start()
            .w_full()
            .when_else(self.database_sql_accessibility, |viewport| viewport.h_full().min_h_0(), |viewport| viewport.h(px(CODE_VIEW_HEIGHT)))
            .min_w_0()
            .cursor_text()
            .overflow_x_scroll()
            .overflow_y_scroll()
            .track_scroll(&scroll)
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                    window.focus(&this.focus_handle);
                    let at = this.code_byte_at(event.position, &click_scroll, color, window);
                    this.code_selecting = true;
                    if event.modifiers.shift {
                        this.extend_selection_to(at, cx);
                    } else {
                        this.move_to(at, cx);
                    }
                }),
            )
            .on_mouse_move(cx.listener(move |this, event: &gpui::MouseMoveEvent, window, cx| {
                if event.pressed_button != Some(gpui::MouseButton::Left) {
                    this.code_selecting = false;
                } else if this.code_selecting {
                    let at = this.code_byte_at(event.position, &drag_scroll, color, window);
                    if at != this.cursor {
                        this.extend_selection_to(at, cx);
                    }
                }
            }))
            .on_mouse_up(gpui::MouseButton::Left, cx.listener(|this, _, _, _| this.code_selecting = false))
            .on_mouse_up_out(gpui::MouseButton::Left, cx.listener(|this, _, _, _| this.code_selecting = false))
            .when(self.current_completion().is_some(), |d| {
                d.on_scroll_wheel(cx.listener(|this, _, _, cx| {
                    this.completion.dismiss();
                    cx.notify();
                }))
            })
            .child(content)
    }
}

impl EntityInputHandler for TextField {
    fn text_for_range(&mut self, r: Range<usize>, actual: &mut Option<Range<usize>>, _: &mut Window, _: &mut Context<Self>) -> Option<String> {
        let range = self.byte_range_of_utf16(r);
        actual.replace(self.utf16_of(range.start)..self.utf16_of(range.end));
        Some(self.text[range].to_string())
    }

    fn selected_text_range(&mut self, _: bool, _: &mut Window, _: &mut Context<Self>) -> Option<UTF16Selection> {
        let range = self.selection_or_cursor();
        Some(UTF16Selection { range: self.utf16_of(range.start)..self.utf16_of(range.end), reversed: self.selection_reversed() })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked.as_ref().map(|m| self.utf16_of(m.start)..self.utf16_of(m.end))
    }

    fn unmark_text(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if self.marked.take().is_some() {
            self.break_edit_group();
            cx.notify();
        }
    }

    fn replace_text_in_range(&mut self, range: Option<Range<usize>>, new: &str, window: &mut Window, cx: &mut Context<Self>) {
        let committing = self.marked.is_some();
        let explicit_range = range.is_some();
        let range = self.ime_replacement_range(range);
        let new = self.user_text(new);
        let group = if committing {
            EditGroup::CompositionContinuation
        } else if !explicit_range && range.is_empty() && new.chars().count() == 1 && !new.contains(['\n', '\t']) {
            EditGroup::Typing
        } else {
            EditGroup::Atomic
        };
        self.edit_normalized(range, &new, group, cx);
        if committing {
            self.unmark_text(window, cx);
            self.break_edit_group();
        }
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range: Option<Range<usize>>,
        new: &str,
        selected: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.read_only {
            return;
        }
        let group = if self.marked.is_some() { EditGroup::CompositionContinuation } else { EditGroup::Composition };
        let range = self.ime_replacement_range(range);
        let start = range.start;
        // IME offsets refer to the original composing text, before filtering control characters.
        let selected = selected.map(|selected| {
            let offset = |units| start + self.user_text(&new[..Self::byte_of_utf16(new, units)]).len();
            (offset(selected.start), offset(selected.end))
        });
        let new = self.user_text(new);
        self.edit_normalized(range, &new, group, cx);
        self.marked = (!new.is_empty()).then_some(start..start + new.len());
        if self.marked.is_none() {
            self.break_edit_group();
        }
        if let Some((anchor, cursor)) = selected {
            self.cursor = cursor;
            self.selection_anchor = (anchor != cursor).then_some(anchor);
            self.reveal_caret = self.is_code_input();
        }
        cx.notify();
    }

    fn bounds_for_range(&mut self, _: Range<usize>, b: gpui::Bounds<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<gpui::Bounds<Pixels>> {
        Some(b)
    }

    fn character_index_for_point(&mut self, _: Point<Pixels>, _: &mut Window, _: &mut Context<Self>) -> Option<usize> {
        None
    }
}

impl Render for TextField {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = *palette(cx);
        let focused = self.focus_handle.is_focused(window);
        let entity = cx.entity();
        let focus = self.focus_handle.clone();
        let code = self.is_code_input();
        if code {
            self.completion.observe_native_focus(&focus, window, cx);
        }
        let sql = code && self.completion.is_sql_workspace();
        let reveal = std::mem::take(&mut self.reveal_caret);
        let all_selected = self.selection_range() == Some(0..self.text.len());
        let completion = focused.then(|| self.current_completion()).flatten();
        let completing = completion.is_some();
        let sql_key = self.database_sql_accessibility.then(|| format!("database-sql-{}", entity.entity_id()));
        let popup_key =
            sql_key.as_ref().zip(self.completion.native_popup_revision()).map(|(key, revision)| (format!("{key}-suggestions-{revision}"), revision));
        let announcement = sql_key
            .as_ref()
            .zip(self.completion.native_selection_announcement())
            .map(|(key, label)| Control::live_status(crate::i18n::t("Database Manager"), format!("{key}-suggestion-status"), label));
        let field_control = sql_key.as_ref().map(|key| {
            let mut field = Control::new(crate::i18n::t("Database Manager"), key.as_str(), accesskit::Role::TextInput, crate::i18n::t("SQL statement"))
                .focus(focus.clone())
                .description(crate::i18n::t(SQL_COMPLETION_SHORTCUT_HINT))
                .value(self.text.as_str());
            if let Some((list, (key, _))) = completion.as_ref().zip(popup_key.as_ref()) {
                field = field.suggestion_popup(key, &format!("{key}-{}", list.selected));
            }
            field
        });
        let popup = if let Some(list) = completion {
            Some(self.completion_menu(list, popup_key.as_ref().map(|(key, revision)| (key.as_str(), *revision)), announcement, &p, cx))
        } else {
            sql_key.filter(|_| focused && self.native_completion_empty()).map(|key| {
                let message = crate::i18n::t("No SQL suggestions here.");
                let status = Control::live_status(crate::i18n::t("Database Manager"), format!("{key}-suggestion-status"), message);
                Self::completion_empty_popup(message, status, &p)
            })
        };
        let caret = || div().flex_none().w(px(1.5)).h(px(15.)).when(focused, |d| d.bg(c(p.accent)));
        div()
            .key_context(match (self.multiline, self.modifier_submits, code, sql) {
                (_, _, _, true) if completing => "TextField multiline modifier_submits code_input sql_code_input code_completion",
                (_, _, _, true) => "TextField multiline modifier_submits code_input sql_code_input",
                (_, _, true, false) if completing => "TextField multiline modifier_submits code_input code_completion",
                (_, _, true, false) => "TextField multiline modifier_submits code_input",
                (_, true, false, false) => "TextField multiline modifier_submits",
                (true, false, false, false) => "TextField multiline",
                (false, false, false, false) => "TextField",
            })
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::left))
            .on_action(cx.listener(Self::right))
            .when(code, |d| {
                d.on_action(cx.listener(Self::up))
                    .on_action(cx.listener(Self::down))
                    .on_action(cx.listener(Self::show_completion))
                    .on_action(cx.listener(Self::select_left))
                    .on_action(cx.listener(Self::select_right))
                    .on_action(cx.listener(Self::select_up))
                    .on_action(cx.listener(Self::select_down))
                    .on_action(cx.listener(Self::select_home))
                    .on_action(cx.listener(Self::select_end))
                    .on_action(cx.listener(Self::cut))
                    .on_action(cx.listener(Self::undo))
                    .on_action(cx.listener(Self::redo))
                    .on_action(cx.listener(Self::indent_line))
                    .on_action(cx.listener(Self::outdent_line))
            })
            .when(sql, |d| d.on_action(cx.listener(Self::toggle_comment)).on_action(cx.listener(Self::submit_at_cursor)))
            .when(completing, |d| d.on_action(cx.listener(Self::complete_tab)).on_action(cx.listener(Self::complete_enter)))
            .on_action(cx.listener(Self::home))
            .on_action(cx.listener(Self::end))
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::delete))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::submit))
            .on_action(cx.listener(Self::escape))
            .on_action(cx.listener(Self::newline))
            .when(!code, |d| {
                d.on_mouse_down(
                    gpui::MouseButton::Left,
                    cx.listener(|this, _, window, cx| {
                        window.focus(&this.focus_handle);
                        cx.notify();
                    }),
                )
            })
            .relative()
            .flex_1()
            .min_w_0()
            .when(!self.multiline, |d| d.h(px(26.)))
            .when(self.multiline && !code, |d| d.min_h(px(26.)).py(px(4.)))
            .when(code, |d| {
                d.when_else(self.database_sql_accessibility, |d| d.h_full().min_h_0(), |d| d.h(px(CODE_VIEW_HEIGHT)))
                    .font_family(crate::ui::MONO_FONT)
                    .line_height(px(CODE_LINE_HEIGHT))
                    .text_color(c(p.text))
            })
            .px(px(theme::SPACE[3]))
            .flex()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_size(px(text::SM.0))
            .children(field_control.map(control))
            .map(|d| {
                if let Some(scroll) = &self.code_scroll {
                    d.child(self.code_lines(scroll.clone(), reveal, popup, &p, window, cx))
                } else if self.multiline && self.text.contains('\n') {
                    // Line by line; the cursor is on its own line.
                    let mut start = 0;
                    let lines: Vec<gpui::AnyElement> = self
                        .text
                        .split('\n')
                        .map(|line| {
                            let (a, b) = (start, start + line.len());
                            start = b + 1;
                            let row = div().h(px(18.)).flex().items_center().text_color(c(p.text));
                            if all_selected {
                                row.child(div().bg(c(p.selection)).child(line.to_string())).into_any_element()
                            } else if (a..=b).contains(&self.cursor) {
                                let at = self.cursor - a;
                                row.child(line[..at].to_string()).child(caret()).child(line[at..].to_string()).into_any_element()
                            } else {
                                row.child(line.to_string()).into_any_element()
                            }
                        })
                        .collect();
                    d.items_start().child(div().flex().flex_col().children(lines))
                } else if self.text.is_empty() {
                    d.child(caret()).child(div().text_color(c(p.text_muted)).child(crate::i18n::t(&self.placeholder).to_string()))
                } else if all_selected {
                    d.child(div().bg(c(p.selection)).text_color(c(p.text)).child(self.text.clone()))
                } else {
                    // The cursor is between two segments: the layout computes its position.
                    d.text_color(c(p.text)).child(self.text[..self.cursor].to_string()).child(caret()).child(self.text[self.cursor..].to_string())
                }
            })
            .child(
                canvas(
                    |_, _, _| {},
                    move |bounds, _, window, cx| {
                        window.handle_input(&focus, ElementInputHandler::new(bounds, entity), cx);
                    },
                )
                .absolute()
                .size_full(),
            )
    }
}
