//! Reviewed row changes for a local SQLite Data tab.

use std::collections::BTreeMap;

use database::{EditCapabilities, EditValue, ReviewedEdits, RowEdit};
use gpui::ScrollHandle;

use super::*;
use edit_choices::{Choices, OptionRow, Scope};

#[path = "workbench_database_sqlite_value_review.rs"]
mod value_review;

const PREVIEW_TEXT_CHARS: usize = 192;
const PREVIEW_BLOB_BYTES: usize = 24;
const MAX_CHANGES: usize = 50;
const MAX_VALUE_BYTES: usize = 64 * 1024;
const MAX_BATCH_BYTES: usize = 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Target {
    pub(super) tab: u64,
    pub(super) revision: u64,
    pub(super) catalog_revision: u64,
}

pub(super) struct Editor {
    pub(super) capabilities: EditCapabilities,
    pub(super) armed: bool,
    pub(super) drafts: Vec<RowEdit>,
    pub(super) conflict: Option<database::EditConflict>,
    pub(super) conflict_page: usize,
    pub(super) reviewed: Option<ReviewedEdits>,
    pub(super) outcome_unknown: bool,
    pub(super) unknown_reloaded: bool,
    pub(super) unknown_snapshot: Option<InspectablePreview>,
    pub(super) revision: u64,
    insert: Option<InsertForm>,
    input: Option<Input>,
    message: Option<&'static str>,
    buttons: [FocusHandle; Action::Clear as usize + 1],
    review_focus: FocusHandle,
    review_scroll: ScrollHandle,
    value_buttons: Vec<FocusHandle>,
    value_review: Option<value_review::Open>,
}

#[derive(Default)]
struct InsertForm {
    edit_index: Option<usize>,
    values: BTreeMap<String, EditValue>,
}

struct Input {
    column: ColumnChoice,
    kind: Scalar,
    field: Entity<TextField>,
    _subscription: Subscription,
}

#[derive(Clone)]
struct ColumnChoice {
    row: Option<usize>,
    name: String,
    inline: bool,
}

impl Editor {
    pub(super) fn new(capabilities: EditCapabilities, cx: &mut Context<DatabasePage>) -> Self {
        Self {
            capabilities,
            armed: true,
            drafts: Vec::new(),
            reviewed: None,
            conflict: None,
            conflict_page: 0,
            outcome_unknown: false,
            unknown_reloaded: false,
            unknown_snapshot: None,
            revision: 0,
            insert: None,
            input: None,
            message: None,
            buttons: std::array::from_fn(|_| cx.focus_handle()),
            review_focus: cx.focus_handle(),
            review_scroll: ScrollHandle::new(),
            value_buttons: Vec::new(),
            value_review: None,
        }
    }

    pub(super) fn inline_input(&self, row: usize, column: &str) -> Option<&Entity<TextField>> {
        self.input.as_ref().filter(|input| input.column.inline && input.column.row == Some(row) && input.column.name == column).map(|input| &input.field)
    }

    pub(super) fn conflict_focus(&self) -> Option<&FocusHandle> {
        self.conflict.as_ref().map(|_| &self.review_focus)
    }

    pub(super) fn has_pending(&self) -> bool {
        self.entering_value() || !self.drafts.is_empty() || self.outcome_unknown
    }

    pub(super) fn clear(&mut self) {
        self.conflict = None;
        self.drafts.clear();
        self.reviewed = None;
        self.outcome_unknown = false;
        self.unknown_reloaded = false;
        self.unknown_snapshot = None;
        self.insert = None;
        self.input = None;
        self.message = None;
        self.changed();
    }

    pub(super) fn entering_value(&self) -> bool {
        self.insert.is_some() || self.input.is_some()
    }

    pub(super) fn install_review(&mut self, reviewed: ReviewedEdits, cx: &mut Context<DatabasePage>) {
        self.reviewed = Some(reviewed);
        self.value_buttons = self.drafts.iter().map(|_| cx.focus_handle()).collect();
        self.value_review = None;
    }

    fn changed(&mut self) {
        self.value_review = None;
        self.revision = self.revision.wrapping_add(1);
        self.review_scroll = ScrollHandle::new();
    }

    fn same_key(&self, left: &BTreeMap<String, EditValue>, right: &BTreeMap<String, EditValue>) -> bool {
        self.capabilities.has_primary_key()
            && self
                .capabilities
                .columns
                .iter()
                .filter(|column| column.primary_key)
                .all(|column| left.get(&column.name).zip(right.get(&column.name)).is_some_and(|(a, b)| a == b))
    }

    pub(super) fn staged_row<'a>(&'a self, snapshot: &InspectablePreview, row: usize) -> Vec<&'a RowEdit> {
        if self.outcome_unknown || self.drafts.is_empty() || !self.capabilities.has_primary_key() {
            return Vec::new();
        }
        let key = self
            .capabilities
            .columns
            .iter()
            .filter(|column| column.primary_key)
            .map(|column| Some((column.name.as_str(), read_value(snapshot, row, &column.name)?)))
            .collect::<Option<Vec<_>>>();
        let Some(key) = key else { return Vec::new() };
        self.drafts
            .iter()
            .filter(|draft| match draft {
                RowEdit::Update { original, .. } | RowEdit::Delete { original } => key.iter().all(|(name, value)| original.get(*name) == Some(value)),
                RowEdit::Insert { .. } => false,
            })
            .collect()
    }

    fn row_conflicts(&self, key: &BTreeMap<String, EditValue>, deleting: bool) -> bool {
        self.drafts.iter().any(|draft| match draft {
            RowEdit::Delete { original } => self.same_key(original, key),
            RowEdit::Update { original, .. } if deleting => self.same_key(original, key),
            _ => false,
        })
    }

    fn stage(&mut self, draft: RowEdit, replace: Option<usize>) -> bool {
        if replace.is_none() && self.drafts.len() == MAX_CHANGES {
            self.message = Some(t("Remove a change before staging more than 50."));
            return false;
        }
        let sizes = self.drafts.iter().enumerate().filter(|(index, _)| Some(*index) != replace).map(|(_, draft)| draft_bytes(draft)).sum::<usize>();
        if sizes + draft_bytes(&draft) > MAX_BATCH_BYTES {
            self.message = Some(t("The staged values exceed 1 MiB. Remove a change and try again."));
            return false;
        }
        if let Some(index) = replace {
            self.drafts[index] = draft;
        } else {
            self.drafts.push(draft);
        }
        self.input = None;
        self.insert = None;
        self.reviewed = None;
        self.message = None;
        self.changed();
        true
    }
}

#[derive(Clone, Copy)]
enum Action {
    Stop,
    Update,
    Insert,
    SetColumn,
    StageInsert,
    CancelInsert,
    Delete,
    Remove,
    EditInsert,
    StageValue,
    CancelInput,
    Review,
    Apply,
    Discard,
    Reload,
    KeepDraft,
    DropDraft,
    PreviousConflictPage,
    NextConflictPage,
    Clear,
}

impl Action {
    fn label(self) -> (&'static str, &'static str) {
        match self {
            Self::Stop => ("sqlite-stop-editing", t("Stop editing")),
            Self::Update => ("sqlite-edit-cell", t("Edit cell…")),
            Self::Insert => ("sqlite-insert-row", t("Insert row…")),
            Self::SetColumn => ("sqlite-insert-column", t("Set column…")),
            Self::StageInsert => ("sqlite-stage-insert", t("Stage insert")),
            Self::CancelInsert => ("sqlite-cancel-insert", t("Cancel insert")),
            Self::Delete => ("sqlite-delete-row", t("Delete row…")),
            Self::Remove => ("sqlite-remove-change", t("Remove staged change…")),
            Self::EditInsert => ("sqlite-edit-staged-insert", t("Edit staged insert…")),
            Self::StageValue => ("sqlite-stage-cell", t("Stage value")),
            Self::CancelInput => ("sqlite-cancel-edit-cell", t("Cancel cell edit")),
            Self::Review => ("sqlite-review-edit", t("Review changes")),
            Self::Apply => ("sqlite-apply-edit", t("Apply changes")),
            Self::Discard => ("sqlite-discard-edit", t("Discard changes")),
            Self::Reload => ("sqlite-reload-after-edit", t("Reload table…")),
            Self::KeepDraft => ("sqlite-conflict-keep", t("Keep my change for review")),
            Self::DropDraft => ("sqlite-conflict-drop", t("Use database value")),
            Self::PreviousConflictPage => ("sqlite-conflict-prev", t("Previous page")),
            Self::NextConflictPage => ("sqlite-conflict-next", t("Next page")),
            Self::Clear => ("sqlite-clear-reconciled-edits", t("Clear reviewed changes")),
        }
    }
}

#[derive(Clone)]
struct Intent {
    target: Target,
    revision: u64,
    focus: FocusHandle,
}

impl Intent {
    fn active<'a>(&self, page: &'a DatabasePage, cx: &App) -> Option<(&'a Editor, &'a InspectablePreview)> {
        if page.busy || page.choosing_file || page.postgres.connected() || !cx.global::<Settings>().database_enabled {
            return None;
        }
        page.active_sqlite_edit(self.target).filter(|(editor, _)| editor.revision == self.revision)
    }
}

pub(super) fn render(
    target: Target,
    editor: &Editor,
    snapshot: &InspectablePreview,
    available: bool,
    p: &Palette,
    cx: &mut Context<DatabasePage>,
) -> Option<AnyElement> {
    if !editor.armed && !editor.outcome_unknown && !editor.has_pending() {
        return None;
    }
    if let Some(panel) = value_review::render(target, editor, p, cx) {
        return Some(panel);
    }
    let ready = available && editor.armed && !editor.outcome_unknown;
    let mut button = |action, enabled| edit_button(target, editor, action, enabled, p, cx);
    let mut tools = div().flex().flex_wrap().items_center().gap(px(6.));
    let mut panel =
        div().id("sqlite-edit-panel").flex().flex_col().flex_none().min_w_0().gap(px(6.)).px(px(8.)).py(px(5.)).border_b_1().border_color(c(p.border));
    if let Some(conflict) = &editor.conflict {
        let (description, last_page) = conflict_description(editor, conflict);
        panel = panel
            .child(
                div()
                    .id("sqlite-conflict-values")
                    .debug_selector(|| "sqlite-conflict-values".into())
                    .track_focus(&editor.review_focus.clone().tab_stop(true))
                    .track_scroll(&editor.review_scroll)
                    .on_key_down(scroll_edit_details(editor.review_scroll.clone()))
                    .relative()
                    .max_h(px(170.))
                    .overflow_y_scroll()
                    .child(control(
                        Control::text(t("Database Manager"), "sqlite-conflict-detail", accesskit::Role::Document, t("Conflicting change"))
                            .value(description.clone())
                            .focus(editor.review_focus.clone()),
                    ))
                    .child(description),
            )
            .child(
                tools
                    .child(button(Action::DropDraft, available))
                    .when(matches!(conflict.current, database::ConflictRow::Present(_)), |tools| tools.child(button(Action::KeepDraft, available)))
                    .when(last_page > 0, |tools| {
                        tools
                            .child(button(Action::PreviousConflictPage, available && editor.conflict_page > 0))
                            .child(button(Action::NextConflictPage, available && editor.conflict_page < last_page))
                    }),
            );
    } else if editor.outcome_unknown {
        let summary = if editor.unknown_reloaded {
            t("Compare the refreshed table with the reviewed changes before clearing them.")
        } else {
            t("The edit outcome is unknown. Reload the table before editing again.")
        };
        tools = tools.child(summary).child(button(Action::Reload, available));
        if editor.unknown_reloaded {
            tools = tools.child(button(Action::Clear, available));
        }
        panel = panel.child(tools).child(diff(target, editor, p, cx));
    } else if let Some(input) = &editor.input {
        let column = safe(&input.column.name, 80);
        tools =
            tools.child(format!("{column} · {}", input.kind.label())).child(button(Action::StageValue, ready)).child(button(Action::CancelInput, available));
        let access = Control::new(t("Database Manager"), "sqlite-edit-value", accesskit::Role::TextInput, t("Replacement value"))
            .focus(input.field.focus_handle(cx))
            .value(input.field.read(cx).text());
        panel = panel.child(tools).when(!input.column.inline, |panel| {
            panel.child(div().relative().min_w_0().border_1().border_color(c(p.border)).child(control(access)).child(input.field.clone()))
        });
    } else if let Some(insert) = &editor.insert {
        tools = tools
            .child(t("Insert row"))
            .child(button(Action::SetColumn, ready && !editor.capabilities.columns.is_empty()))
            .child(button(Action::StageInsert, ready))
            .child(button(Action::CancelInsert, available));
        panel = panel.child(tools).child(
            div()
                .id("sqlite-insert-values")
                .flex()
                .flex_col()
                .max_h(px(104.))
                .overflow_y_scroll()
                .child(div().text_color(c(p.text_muted)).child(t("Unspecified columns use SQL DEFAULT.")))
                .children(insert.values.iter().map(|(column, value)| detail(&safe(column, 80), &show_value(value), p))),
        );
    } else {
        let can_update = !snapshot.preview.rows.is_empty()
            && editor.capabilities.has_primary_key()
            && editor.capabilities.columns.iter().any(|column| !column.primary_key && !column.generated);
        let can_delete = !snapshot.preview.rows.is_empty() && editor.capabilities.has_primary_key() && snapshot.preview.hidden_columns == 0;
        let under_cap = editor.drafts.len() < MAX_CHANGES;
        if editor.drafts.is_empty() {
            tools = tools.child(button(Action::Stop, available)).when(!editor.capabilities.has_primary_key(), |tools| {
                tools.child(div().text_color(c(p.text_muted)).child(t("A primary key is required to update or delete an existing row.")))
            });
        } else {
            let count = editor.drafts.len();
            let reviewed = editor.reviewed.is_some();
            let status =
                if reviewed { tn("{} reviewed change", "{} reviewed changes", count, &[]) } else { tn("{} staged change", "{} staged changes", count, &[]) };
            tools = tools
                .child(status)
                .child(button(if reviewed { Action::Apply } else { Action::Review }, ready))
                .child(button(Action::Remove, available))
                .when(editor.drafts.iter().any(|draft| matches!(draft, RowEdit::Insert { .. })), |tools| tools.child(button(Action::EditInsert, ready)))
                .child(button(Action::Discard, available));
        }
        tools = tools
            .child(button(Action::Update, ready && can_update))
            .child(button(Action::Insert, ready && under_cap))
            .child(button(Action::Delete, ready && can_delete && under_cap));
        panel = panel.child(tools).when(editor.reviewed.is_some(), |panel| {
            let deleted = editor.drafts.iter().filter(|draft| matches!(draft, RowEdit::Delete { .. })).count();
            panel
                .when(deleted > 0, |panel| panel.child(tn("{} row will be deleted.", "{} rows will be deleted.", deleted, &[])))
                .child(diff(target, editor, p, cx))
        });
    }
    Some(
        panel
            .children(editor.message.map(|message| {
                div()
                    .relative()
                    .text_color(c(p.danger))
                    .child(control(Control::text(t("Database Manager"), "sqlite-edit-status", accesskit::Role::Status, message)))
                    .child(message)
            }))
            .into_any_element(),
    )
}

fn edit_button(target: Target, editor: &Editor, action: Action, enabled: bool, p: &Palette, cx: &mut Context<DatabasePage>) -> AnyElement {
    let (id, label) = action.label();
    let focus = &editor.buttons[action as usize];
    let intent = Intent { target, revision: editor.revision, focus: focus.clone() };
    let activate = move |page: &mut DatabasePage, window: &mut Window, cx: &mut Context<DatabasePage>| {
        page.sqlite_edit_action(intent.clone(), action, window, cx);
    };
    let mut semantic = Control::new(t("Database Manager"), id, accesskit::Role::Button, label).focus(focus.clone());
    semantic.disabled = !enabled;
    if enabled {
        semantic = semantic.on_entity(cx.entity().downgrade(), activate.clone());
    }
    div()
        .id(id)
        .debug_selector(move || id.into())
        .relative()
        .track_focus(&focus.clone().tab_stop(enabled))
        .h(px(26.))
        .px(px(9.))
        .flex()
        .flex_none()
        .items_center()
        .border_1()
        .border_color(c(p.border))
        .rounded(px(theme::radius::SM))
        .focus(|button| button.border_color(c(p.accent)))
        .child(control(semantic))
        .child(label)
        .when_else(
            enabled,
            |button| {
                let click = activate.clone();
                button
                    .cursor_pointer()
                    .hover(|button| button.bg(c(p.surface_hover)))
                    .on_click(cx.listener(move |page, event: &gpui::ClickEvent, window, cx| {
                        if !event.is_keyboard() {
                            click(page, window, cx);
                        }
                    }))
                    .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                        if matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            cx.stop_propagation();
                            activate(page, window, cx);
                        }
                    }))
            },
            |button| button.text_color(c(p.text_muted)),
        )
        .into_any_element()
}

impl DatabasePage {
    pub(super) fn edit_sqlite_grid_cell(&mut self, key: cells::GridKey, position: cells::CellPosition, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.inline_picker.is_some() {
            return false;
        }
        let Some(target) = self.sqlite_edit_target().filter(|target| target.tab == key.tab) else { return false };
        if self.tabs.active().and_then(|tab| tab.state.displayed_output()).is_none_or(|output| output.revision != key.revision) {
            return false;
        }
        let Some((editor, snapshot)) = self.active_sqlite_edit(target) else { return false };
        if !editor.armed || editor.outcome_unknown || editor.conflict.is_some() || editor.entering_value() {
            return false;
        }
        let Some(name) = snapshot.preview.columns.get(position.column) else { return false };
        if !editor.capabilities.columns.iter().any(|column| &column.name == name && !column.generated && !column.primary_key) {
            return false;
        }
        let Some(original) = original_row(editor, snapshot, position.row, Some(name), false).filter(|key| !editor.row_conflicts(key, false)) else {
            return false;
        };
        let current = editor
            .drafts
            .iter()
            .find_map(|draft| match draft {
                RowEdit::Update { original: staged, column, value } if column == name && editor.same_key(staged, &original) => Some(value),
                _ => None,
            })
            .or_else(|| original.get(name))
            .cloned();
        let kind = match current.as_ref() {
            Some(EditValue::Integer(_)) => Scalar::Integer,
            Some(EditValue::Real(_)) => Scalar::Real,
            Some(EditValue::Blob(_)) => Scalar::Blob,
            _ => Scalar::Text,
        };
        let inline = !matches!(current.as_ref(), Some(EditValue::Text(value)) if value.contains(['\n', '\r']));
        let column = ColumnChoice { row: Some(position.row), name: name.clone(), inline };
        let intent = Intent { target, revision: editor.revision, focus: self.grid_focus.clone() };
        if intent.active(self, cx).is_none() {
            return false;
        }
        self.select_cell(key, position, false, window, cx);
        self.open_sqlite_cell_input(intent, column, kind, current.as_ref(), window, cx);
        true
    }

    fn sqlite_edit_action(&mut self, intent: Intent, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        if self.inline_picker.is_some() {
            return;
        }
        let Some((editor, _)) = intent.active(self, cx) else { return };
        if editor.conflict.is_some() {
            let Some(editor) = self.active_sqlite_edit_mut(intent.target) else { return };
            if let Some(conflict) = editor.conflict.as_ref() {
                match action {
                    Action::PreviousConflictPage => editor.conflict_page = editor.conflict_page.saturating_sub(1),
                    Action::NextConflictPage => editor.conflict_page = (editor.conflict_page + 1).min(conflict_description(editor, conflict).1),
                    Action::DropDraft => {
                        editor.drafts.remove(conflict.change_index);
                        editor.conflict = None;
                    }
                    Action::KeepDraft => {
                        let database::ConflictRow::Present(current) = &conflict.current else { return };
                        match &mut editor.drafts[conflict.change_index] {
                            RowEdit::Update { original, .. } | RowEdit::Delete { original } => original.clone_from(current),
                            RowEdit::Insert { .. } => return,
                        }
                        editor.conflict = None;
                    }
                    _ => return,
                }
            }
            editor.changed();
            if editor.conflict.is_none() {
                window.focus(&editor.buttons[if editor.drafts.is_empty() { Action::Insert } else { Action::Review } as usize]);
            }
            cx.notify();
            return;
        }
        if editor.outcome_unknown {
            match action {
                Action::Reload => self.reload_sqlite_after_unknown(intent.target, window, cx),
                Action::Clear if editor.unknown_reloaded => {
                    if let Some(editor) = self.active_sqlite_edit_mut(intent.target) {
                        editor.armed = false;
                        editor.clear();
                        cx.notify();
                    }
                }
                _ => {}
            }
            return;
        }
        if !editor.armed {
            return;
        }
        match action {
            Action::Update | Action::Delete if !editor.entering_value() => self.pick_sqlite_edit_row(intent, matches!(action, Action::Delete), window, cx),
            Action::SetColumn if editor.insert.is_some() && editor.input.is_none() => self.pick_sqlite_edit_column(intent, None, window, cx),
            Action::Remove | Action::EditInsert if !editor.entering_value() => {
                self.pick_sqlite_staged(intent, matches!(action, Action::EditInsert), window, cx)
            }
            Action::StageValue if editor.input.is_some() => self.stage_sqlite_input(intent, window, cx),
            Action::Review if !editor.entering_value() && !editor.drafts.is_empty() && editor.reviewed.is_none() => {
                self.review_sqlite_edits(intent.target, window, cx);
            }
            Action::Apply if !editor.entering_value() && editor.reviewed.is_some() => self.apply_sqlite_edits(intent.target, window, cx),
            _ => {
                let Some(editor) = self.active_sqlite_edit_mut(intent.target) else { return };
                match action {
                    Action::Stop if !editor.has_pending() => editor.armed = false,
                    Action::Insert if !editor.entering_value() && editor.drafts.len() < MAX_CHANGES => {
                        editor.insert = Some(InsertForm::default());
                        window.focus(&editor.buttons[Action::SetColumn as usize]);
                    }
                    Action::StageInsert if editor.input.is_none() => {
                        let Some(form) = &editor.insert else { return };
                        if editor.stage(RowEdit::Insert { values: form.values.clone() }, form.edit_index) {
                            window.focus(&editor.buttons[Action::Review as usize]);
                        }
                        cx.notify();
                        return;
                    }
                    Action::CancelInsert => {
                        editor.insert = None;
                        editor.input = None;
                        window.focus(&editor.buttons[Action::Insert as usize]);
                    }
                    Action::CancelInput => {
                        let inline = editor.input.take().is_some_and(|input| input.column.inline);
                        let next = if editor.insert.is_some() { Action::SetColumn } else { Action::Update };
                        if inline {
                            window.focus(&intent.focus);
                        } else {
                            window.focus(&editor.buttons[next as usize]);
                        }
                    }
                    Action::Discard if !editor.entering_value() => {
                        editor.clear();
                        window.focus(&editor.buttons[Action::Insert as usize]);
                    }
                    _ => return,
                }
                editor.message = None;
                editor.changed();
                cx.notify();
            }
        }
    }

    fn pick_sqlite_edit_row(&mut self, intent: Intent, deleting: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some((editor, snapshot)) = intent.active(self, cx) else { return };
        if !editor.capabilities.has_primary_key() || deleting && editor.drafts.len() >= MAX_CHANGES {
            return;
        }
        if deleting
            && let Some(output) = self.tabs.get(intent.target.tab).and_then(|tab| tab.state.output.as_ref())
            && !output.row_selection.rows().is_empty()
        {
            let rows: Vec<_> = output.row_selection.rows().iter().copied().collect();
            self.stage_sqlite_deletes(&intent, &rows, window, cx);
            return;
        }
        let rows = snapshot
            .preview
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| {
                let key = original_row(editor, snapshot, index, None, deleting)?;
                if editor.row_conflicts(&key, deleting) {
                    return None;
                }
                let detail = row
                    .iter()
                    .zip(&snapshot.preview.columns)
                    .take(3)
                    .map(|(value, name)| format!("{} = {}", safe(name, 36), safe(&cell_text(value), 48)))
                    .collect::<Vec<_>>()
                    .join(" · ");
                Some((index, OptionRow::new(&tf("Row {}", &[&(index + 1)]), Some(detail))))
            })
            .collect::<Vec<_>>();
        if rows.is_empty() {
            self.sqlite_edit_message(
                intent.target,
                if deleting { t("Deletion needs a complete row and a non-NULL primary key.") } else { t("Editing needs a complete, non-NULL primary key.") },
                cx,
            );
            return;
        }
        let title = if deleting { t("Choose a row to delete") } else { t("Choose a row to edit") };
        let items = rows.iter().map(|(_, item)| item.clone()).collect();
        let choices = Choices { title, rows: items, selected: None };
        self.choose_sqlite_edit_option(
            intent,
            choices,
            move |page, intent, index, window, cx| {
                let Some((row, _)) = rows.get(index) else { return };
                if deleting {
                    page.stage_sqlite_deletes(intent, &[*row], window, cx);
                } else {
                    page.pick_sqlite_edit_column(intent.clone(), Some(*row), window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn stage_sqlite_deletes(&mut self, intent: &Intent, rows: &[usize], window: &mut Window, cx: &mut Context<Self>) {
        let Some((editor, snapshot)) = intent.active(self, cx) else { return };
        if editor.drafts.len() + rows.len() > MAX_CHANGES {
            self.sqlite_edit_message(intent.target, t("Remove a change before staging more than 50."), cx);
            return;
        }
        let deletes = rows
            .iter()
            .map(|&row| {
                let original = original_row(editor, snapshot, row, None, true).filter(|key| !editor.row_conflicts(key, true))?;
                Some(RowEdit::Delete { original })
            })
            .collect::<Option<Vec<_>>>();
        let Some(deletes) = deletes else {
            self.sqlite_edit_message(intent.target, t("Some selected rows cannot be staged for deletion."), cx);
            return;
        };
        if editor.drafts.iter().chain(&deletes).map(draft_bytes).sum::<usize>() > MAX_BATCH_BYTES {
            self.sqlite_edit_message(intent.target, t("The staged values exceed 1 MiB. Remove a change and try again."), cx);
            return;
        }
        if let Some(editor) = self.active_sqlite_edit_mut(intent.target) {
            editor.drafts.extend(deletes);
            editor.reviewed = None;
            editor.message = None;
            editor.changed();
            window.focus(&editor.buttons[Action::Review as usize]);
            cx.notify();
        }
    }

    fn pick_sqlite_edit_column(&mut self, intent: Intent, row: Option<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let Some((editor, snapshot)) = intent.active(self, cx) else { return };
        let columns = editor
            .capabilities
            .columns
            .iter()
            .filter(|column| !column.generated && row.is_none_or(|row| !column.primary_key && read_value(snapshot, row, &column.name).is_some()))
            .collect::<Vec<_>>();
        if columns.is_empty() {
            self.sqlite_edit_message(intent.target, t("There are no columns with editable, complete values."), cx);
            return;
        }
        let items = columns
            .iter()
            .map(|column| {
                let name = &column.name;
                let value =
                    if let Some(row) = row { read_value(snapshot, row, name) } else { editor.insert.as_ref().and_then(|form| form.values.get(name)).cloned() };
                let current = value.as_ref().map_or_else(|| t("SQL DEFAULT").to_owned(), show_value);
                let detail = if column.declared_type.is_empty() { current } else { format!("{} · {current}", safe(&column.declared_type, 72)) };
                OptionRow::new(&safe(name, 80), Some(detail))
            })
            .collect();
        let names = columns.into_iter().map(|column| column.name.clone()).collect::<Vec<_>>();
        let title = if row.is_some() { t("Choose a column to edit") } else { t("Choose a column to set") };
        let choices = Choices { title, rows: items, selected: None };
        self.choose_sqlite_edit_option(
            intent,
            choices,
            move |page, intent, index, window, cx| {
                if let Some(name) = names.get(index) {
                    page.pick_sqlite_value_kind(intent.clone(), ColumnChoice { row, name: name.clone(), inline: false }, window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn pick_sqlite_value_kind(&mut self, intent: Intent, column: ColumnChoice, window: &mut Window, cx: &mut Context<Self>) {
        let Some((editor, snapshot)) = intent.active(self, cx) else { return };
        let Some(metadata) = editor.capabilities.columns.iter().find(|meta| meta.name == column.name) else { return };
        let current = if let Some(row) = column.row {
            let key = original_row(editor, snapshot, row, Some(&column.name), false);
            let staged = key.as_ref().and_then(|key| {
                editor.drafts.iter().find_map(|change| match change {
                    RowEdit::Update { original, column: name, value } if *name == column.name && editor.same_key(original, key) => Some(value.clone()),
                    _ => None,
                })
            });
            staged.or_else(|| read_value(snapshot, row, &column.name))
        } else {
            editor.insert.as_ref().and_then(|insert| insert.values.get(&column.name)).cloned()
        };
        let mut choices = vec![Scalar::Text, Scalar::Integer, Scalar::Real, Scalar::Blob];
        if metadata.nullable {
            choices.push(Scalar::Null);
        }
        if column.row.is_none() {
            choices.push(Scalar::Default);
        }
        let initial_type = match &current {
            Some(EditValue::Integer(_)) => Scalar::Integer,
            Some(EditValue::Real(_)) => Scalar::Real,
            Some(EditValue::Blob(_)) => Scalar::Blob,
            _ => Scalar::Text,
        };
        let initial = choices.iter().position(|kind| *kind == initial_type);
        let items = choices.iter().map(|kind| OptionRow::new(kind.label(), None)).collect();
        let list = Choices { title: t("Choose the SQLite value type"), rows: items, selected: initial };
        self.choose_sqlite_edit_option(
            intent,
            list,
            move |page, intent, index, window, cx| {
                let Some(kind) = choices.get(index).copied() else { return };
                match kind {
                    Scalar::Null => page.stage_sqlite_value(intent, &column, Some(EditValue::Null), window, cx),
                    Scalar::Default => page.stage_sqlite_value(intent, &column, None, window, cx),
                    _ => page.open_sqlite_cell_input(intent.clone(), column.clone(), kind, current.as_ref(), window, cx),
                }
            },
            window,
            cx,
        );
    }

    fn open_sqlite_cell_input(
        &mut self,
        mut intent: Intent,
        column: ColumnChoice,
        kind: Scalar,
        current: Option<&EditValue>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if intent.active(self, cx).is_none() {
            return;
        }
        let initial = match (kind, current) {
            (Scalar::Blob, Some(EditValue::Blob(bytes))) => encode_hex(bytes),
            (Scalar::Blob, _) => String::new(),
            (_, Some(EditValue::Text(value))) => value.clone(),
            (_, Some(EditValue::Integer(value))) => value.to_string(),
            (_, Some(EditValue::Real(value))) => value.to_string(),
            _ => String::new(),
        };
        let field = cx.new(|cx| {
            let placeholder = if kind == Scalar::Blob { t("Enter hexadecimal bytes") } else { t("Replacement value") };
            let field = TextField::new(placeholder, cx);
            let mut field = if column.inline { field } else { field.code_input() };
            field.set_text(&initial, cx);
            field
        });
        let Some(editor) = self.active_sqlite_edit_mut(intent.target) else { return };
        editor.changed();
        editor.message = None;
        intent.revision = editor.revision;
        let active = intent.clone();
        let subscription = cx.subscribe_in(&field, window, move |page, field, event: &FieldEvent, window, cx| {
            if !active.active(page, cx).is_some_and(|(editor, _)| editor.input.as_ref().is_some_and(|input| &input.field == field)) {
                return;
            }
            match event {
                FieldEvent::Changed => {
                    if let Some(editor) = page.active_sqlite_edit_mut(active.target) {
                        editor.message = None;
                        cx.notify();
                    }
                }
                FieldEvent::Submit => page.sqlite_edit_action(active.clone(), Action::StageValue, window, cx),
                FieldEvent::Escape => page.sqlite_edit_action(active.clone(), Action::CancelInput, window, cx),
                _ => {}
            }
        });
        editor.input = Some(Input { column, kind, field: field.clone(), _subscription: subscription });
        window.focus(&field.focus_handle(cx));
        cx.notify();
    }

    fn stage_sqlite_input(&mut self, intent: Intent, window: &mut Window, cx: &mut Context<Self>) {
        let Some((editor, _)) = intent.active(self, cx) else { return };
        let Some(input) = &editor.input else { return };
        let column = input.column.clone();
        let value = input.kind.parse(input.field.read(cx).text());
        if let Some(value) = value {
            self.stage_sqlite_value(&intent, &column, Some(value), window, cx);
        } else {
            let message = if input.kind == Scalar::Blob {
                t("Enter complete byte pairs using ASCII hex digits. The maximum is 64 KiB.")
            } else {
                t("Enter a valid value of the selected type.")
            };
            self.sqlite_edit_message(intent.target, message, cx);
        }
    }

    fn stage_sqlite_value(&mut self, intent: &Intent, column: &ColumnChoice, value: Option<EditValue>, window: &mut Window, cx: &mut Context<Self>) {
        let Some((editor, snapshot)) = intent.active(self, cx) else { return };
        let Some(metadata) = editor
            .capabilities
            .columns
            .iter()
            .find(|meta| meta.name == column.name)
            .filter(|meta| !meta.generated && (!matches!(value, Some(EditValue::Null)) || meta.nullable))
        else {
            return;
        };
        if let Some(row) = column.row {
            let Some(value) = value else { return };
            if metadata.primary_key {
                return;
            }
            let Some(original) = original_row(editor, snapshot, row, Some(&column.name), false).filter(|key| !editor.row_conflicts(key, false)) else { return };
            let existing = editor.drafts.iter().position(
                |draft| matches!(draft, RowEdit::Update { original: old, column: name, .. } if *name == column.name && editor.same_key(old, &original)),
            );
            if original.get(&column.name) == Some(&value) {
                self.sqlite_edit_message(intent.target, t("Enter a value different from the current cell."), cx);
                return;
            }
            if let Some(editor) = self.active_sqlite_edit_mut(intent.target) {
                if editor.stage(RowEdit::Update { original, column: column.name.clone(), value }, existing) {
                    window.focus(if column.inline { &intent.focus } else { &editor.buttons[Action::Review as usize] });
                }
                cx.notify();
            }
        } else {
            let Some(editor) = self.active_sqlite_edit_mut(intent.target) else { return };
            let Some(form) = &mut editor.insert else { return };
            if let Some(value) = value {
                let total = form.values.iter().filter(|(name, _)| *name != &column.name).map(|(_, value)| value_bytes(value)).sum::<usize>();
                if total + value_bytes(&value) > MAX_BATCH_BYTES {
                    self.sqlite_edit_message(intent.target, t("The insert values exceed 1 MiB."), cx);
                    return;
                }
                form.values.insert(column.name.clone(), value);
            } else {
                form.values.remove(&column.name);
            }
            editor.input = None;
            editor.message = None;
            editor.changed();
            window.focus(&editor.buttons[Action::SetColumn as usize]);
            cx.notify();
        }
    }

    fn pick_sqlite_staged(&mut self, intent: Intent, editing_insert: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some((editor, _)) = intent.active(self, cx) else { return };
        let entries = editor
            .drafts
            .iter()
            .enumerate()
            .filter(|(_, change)| !editing_insert || matches!(change, RowEdit::Insert { .. }))
            .map(|(index, change)| (index, OptionRow::new(&tf("Change {} · {}", &[&(index + 1), &change_title(change)]), None)))
            .collect::<Vec<_>>();
        if entries.is_empty() {
            return;
        }
        let title = if editing_insert { t("Choose a staged insert to edit") } else { t("Choose a staged change to remove") };
        let choices = Choices { title, rows: entries.iter().map(|(_, item)| item.clone()).collect(), selected: None };
        self.choose_sqlite_edit_option(
            intent,
            choices,
            move |page, intent, index, window, cx| {
                let Some((index, _)) = entries.get(index) else { return };
                let Some(editor) = page.active_sqlite_edit_mut(intent.target) else { return };
                let focus = if editing_insert {
                    let Some(RowEdit::Insert { values }) = editor.drafts.get(*index) else { return };
                    editor.insert = Some(InsertForm { edit_index: Some(*index), values: values.clone() });
                    Action::SetColumn
                } else {
                    editor.drafts.remove(*index);
                    editor.reviewed = None;
                    if editor.drafts.is_empty() { Action::Insert } else { Action::Review }
                };
                editor.message = None;
                editor.changed();
                window.focus(&editor.buttons[focus as usize]);
                cx.notify();
            },
            window,
            cx,
        );
    }

    fn choose_sqlite_edit_option(
        &mut self,
        intent: Intent,
        choices: Choices,
        confirm: impl FnOnce(&mut Self, &Intent, usize, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&intent.focus);
        self.show_edit_choices(
            Scope::Local(intent.target.tab),
            choices,
            move |page, index, window, cx| {
                if intent.active(page, cx).is_some() && page.inline_picker.is_none() {
                    confirm(page, &intent, index, window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn sqlite_edit_message(&mut self, target: Target, message: &'static str, cx: &mut Context<Self>) {
        if let Some(editor) = self.active_sqlite_edit_mut(target) {
            editor.message = Some(message);
            cx.notify();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Scalar {
    Text,
    Integer,
    Real,
    Blob,
    Null,
    Default,
}

impl Scalar {
    fn label(self) -> &'static str {
        match self {
            Self::Text => t("Text"),
            Self::Integer => t("Integer"),
            Self::Real => t("Real"),
            Self::Blob => t("Hex BLOB"),
            Self::Null => t("SQL NULL"),
            Self::Default => t("SQL DEFAULT"),
        }
    }

    fn parse(self, text: &str) -> Option<EditValue> {
        match self {
            Self::Text if text.len() <= MAX_VALUE_BYTES => Some(EditValue::Text(text.into())),
            Self::Integer => Some(EditValue::Integer(text.trim().parse().ok()?)),
            Self::Real => {
                let value = text.trim().parse::<f64>().ok()?;
                value.is_finite().then_some(EditValue::Real(value))
            }
            Self::Blob if text.len() <= MAX_VALUE_BYTES * 2 => decode_hex(text).map(EditValue::Blob),
            _ => None,
        }
    }
}

fn decode_hex(text: &str) -> Option<Vec<u8>> {
    fn digit(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            _ => None,
        }
    }
    let (pairs, remainder) = text.as_bytes().as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    pairs.iter().map(|&[high, low]| Some((digit(high)? << 4) | digit(low)?)).collect()
}

fn encode_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn read_value(snapshot: &InspectablePreview, row: usize, column: &str) -> Option<EditValue> {
    let position = snapshot.preview.columns.iter().position(|name| name == column)?;
    EditValue::from_preview(snapshot, row, position)
}

fn original_row(editor: &Editor, snapshot: &InspectablePreview, row: usize, edited: Option<&str>, deleting: bool) -> Option<BTreeMap<String, EditValue>> {
    if !editor.capabilities.has_primary_key() || deleting && snapshot.preview.hidden_columns != 0 {
        return None;
    }
    editor
        .capabilities
        .columns
        .iter()
        .filter(|column| deleting || column.primary_key || edited == Some(&column.name))
        .map(|column| {
            let value = read_value(snapshot, row, &column.name)?;
            if column.primary_key && matches!(value, EditValue::Null) {
                return None;
            }
            Some((column.name.clone(), value))
        })
        .collect()
}

fn value_bytes(value: &EditValue) -> usize {
    match value {
        EditValue::Text(text) => text.len(),
        EditValue::Blob(bytes) => bytes.len(),
        _ => 8,
    }
}

fn draft_bytes(draft: &RowEdit) -> usize {
    let values = |row: &BTreeMap<String, EditValue>| row.values().map(value_bytes).sum::<usize>();
    match draft {
        RowEdit::Update { original, value, .. } => values(original) + value_bytes(value),
        RowEdit::Insert { values: row } | RowEdit::Delete { original: row } => values(row),
    }
}

fn scroll_edit_details(scroll: ScrollHandle) -> impl Fn(&gpui::KeyDownEvent, &mut Window, &mut App) {
    move |event: &gpui::KeyDownEvent, window, cx| {
        let current = scroll.offset();
        let end = -scroll.max_offset().height;
        let delta = match event.keystroke.key.as_str() {
            "up" => px(24.),
            "down" => px(-24.),
            "pageup" => px(112.),
            "pagedown" => px(-112.),
            _ => return,
        };
        scroll.set_offset(gpui::point(current.x, (current.y + delta).clamp(end, px(0.))));
        window.refresh();
        cx.stop_propagation();
    }
}

fn diff(target: Target, editor: &Editor, p: &Palette, cx: &mut Context<DatabasePage>) -> impl IntoElement {
    div()
        .id("sqlite-edit-diff")
        .debug_selector(|| "sqlite-edit-diff".into())
        .relative()
        .track_scroll(&editor.review_scroll)
        .track_focus(&editor.review_focus.clone().tab_stop(true))
        .max_h(px(132.))
        .overflow_y_scroll()
        .p(px(7.))
        .flex()
        .flex_col()
        .gap(px(5.))
        .border_1()
        .border_color(c(p.border))
        .focus(|panel| panel.border_color(c(p.accent)))
        .on_key_down(scroll_edit_details(editor.review_scroll.clone()))
        .child(control(
            Control::new(t("Database Manager"), "sqlite-edit-diff", accesskit::Role::Group, t("Staged change details")).focus(editor.review_focus.clone()),
        ))
        .children(editor.drafts.iter().enumerate().map(|(index, draft)| {
            let statement = editor.reviewed.as_ref().and_then(|plan| plan.statements().get(index));
            let title = change_title(draft);
            let mut lines = Vec::new();
            let mut reviewed_detail = |label: &str, value: &str| {
                lines.push(format!("{label}: {value}"));
                detail(label, value, p)
            };
            let mut entry = div().flex().flex_col().flex_none().gap(px(4.)).pb(px(4.)).border_b_1().border_color(c(p.border)).child(title.clone());
            if let Some(pair) = value_review::Pair::from_update(draft)
                && let Some(focus) = editor.value_buttons.get(index)
            {
                let revision = editor.revision;
                let summary = pair.summary();
                entry = entry.child(reviewed_detail(t("Value comparison"), &summary)).child(inspector::inspector_button(
                    format!("sqlite-inspect-values-{index}"),
                    t("Inspect full values"),
                    focus,
                    false,
                    p,
                    cx,
                    move |page, window, cx| value_review::open(page, target, revision, index, window, cx),
                ));
            }
            match draft {
                RowEdit::Update { original, column, value } => {
                    entry = entry
                        .children(original.iter().map(|(name, value)| reviewed_detail(&safe(name, 80), &show_value(value))))
                        .child(reviewed_detail(t("Replacement"), &format!("{} = {}", safe(column, 80), show_value(value))));
                }
                RowEdit::Insert { values } => {
                    entry = entry
                        .children(values.iter().map(|(name, value)| reviewed_detail(&safe(name, 80), &show_value(value))))
                        .child(div().text_color(c(p.text_muted)).child(t("Unspecified columns use SQL DEFAULT.")));
                }
                RowEdit::Delete { original } => {
                    entry = entry.children(original.iter().map(|(name, value)| reviewed_detail(&safe(name, 80), &show_value(value))));
                }
            }
            let entry = entry.when_some(statement, |entry, statement| {
                entry
                    .children(statement.guard.as_deref().map(|guard| reviewed_detail(t("Row guard"), &safe(guard, 4096))))
                    .child(reviewed_detail(t("Statement"), &safe(&statement.sql, 4096)))
            });
            if matches!(draft, RowEdit::Insert { .. }) {
                lines.push(t("Unspecified columns use SQL DEFAULT.").into());
            }
            entry.relative().child(control(
                Control::text(t("Database Manager"), format!("sqlite-reviewed-change-{index}"), accesskit::Role::Document, title)
                    .value(lines.join("\n"))
                    .child_of("sqlite-edit-diff"),
            ))
        }))
}

fn change_title(draft: &RowEdit) -> String {
    match draft {
        RowEdit::Update { column, .. } => tf("Update {}", &[&safe(column, 80)]),
        RowEdit::Insert { .. } => t("Insert row").into(),
        RowEdit::Delete { .. } => t("Delete row").into(),
    }
}

fn conflict_description(editor: &Editor, conflict: &database::EditConflict) -> (String, usize) {
    let draft = &editor.drafts[conflict.change_index];
    let (original, update) = match draft {
        RowEdit::Update { original, column, value } => (original, Some((column, value))),
        RowEdit::Delete { original } => (original, None),
        RowEdit::Insert { .. } => unreachable!("conflicts require a guarded row"),
    };
    let mut lines = vec![tf("Conflicting change {}", &[&(conflict.change_index + 1)])];
    for key in editor.capabilities.columns.iter().filter(|c| c.primary_key) {
        if let Some(value) = original.get(&key.name) {
            lines.push(format!("{} = {}", safe(&key.name, 80), show_value(value)));
        }
    }
    let mut length = 0;
    for (name, old) in original {
        if update.is_some_and(|(column, _)| name != column) {
            continue;
        }
        let current = match &conflict.current {
            database::ConflictRow::Present(row) => row.get(name),
            _ => None,
        };
        if update.is_none() && current == Some(old) {
            continue;
        }
        lines.push(safe(name, 120));
        let mut field = |label: &str, value: &EditValue| {
            length = length.max(value_review::length(value));
            lines.push(format!("{} · {}", label, value_review::segment(value, editor.conflict_page)));
        };
        field(t("Original value"), old);
        if let Some(current) = current {
            field(t("Database value"), current);
        }
        if let Some((_, value)) = update {
            field(t("My draft"), value);
        }
    }
    if update.is_none() {
        lines.push(t("My draft deletes this row.").into());
    }
    match conflict.current {
        database::ConflictRow::Missing => lines.push(t("The row no longer exists.").into()),
        database::ConflictRow::Unavailable => lines.push(t("The current row cannot be used as an edit baseline.").into()),
        database::ConflictRow::Present(_) => {}
    }
    (lines.join("\n"), length.saturating_sub(1) / value_review::PAGE)
}

fn detail(label: &str, value: &str, p: &Palette) -> gpui::Div {
    div()
        .w_full()
        .flex()
        .items_start()
        .gap(px(6.))
        .child(div().flex_none().max_w(gpui::relative(0.4)).truncate().text_color(c(p.text_muted)).child(label.to_owned()))
        .child(div().flex_1().min_w_0().font_family(ui::MONO_FONT).whitespace_normal().child(value.to_owned()))
}

pub(super) fn grid_edit_value(value: &EditValue) -> String {
    match value {
        EditValue::Text(value) => safe(value, 256),
        EditValue::Integer(value) => value.to_string(),
        EditValue::Real(value) => value.to_string(),
        value => show_value(value),
    }
}

fn show_value(value: &EditValue) -> String {
    match value {
        EditValue::Null => t("SQL NULL").into(),
        EditValue::Integer(value) => tf("Integer {}", &[value]),
        EditValue::Real(value) => tf("Real {}", &[value]),
        EditValue::Text(value) => {
            let mut chars = value.chars();
            let prefix: String = chars.by_ref().take(PREVIEW_TEXT_CHARS).collect();
            let mut text = safe(&format!("{prefix:?}"), 1024);
            if chars.next().is_some() {
                text.push('…');
            }
            text
        }
        EditValue::Blob(bytes) => {
            let mut hex = encode_hex(&bytes[..bytes.len().min(PREVIEW_BLOB_BYTES)]);
            if bytes.len() > PREVIEW_BLOB_BYTES {
                hex.push('…');
            }
            tf("BLOB {} bytes · 0x{}", &[&bytes.len(), &hex])
        }
    }
}

fn safe(value: &str, limit: usize) -> String {
    let mut chars = value.chars();
    let mut shown: String =
        chars.by_ref().take(limit).map(|ch| if ext_manifest::is_deceptive(ch) || matches!(ch, '\u{2028}' | '\u{2029}') { '�' } else { ch }).collect();
    if chars.next().is_some() {
        shown.push('…');
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlite_typed_edit_input_preserves_empty_text_and_rejects_nonfinite_numbers() {
        assert_eq!(Scalar::Text.parse(""), Some(EditValue::Text(String::new())));
        assert_eq!(Scalar::Text.parse("001\n"), Some(EditValue::Text("001\n".into())));
        assert_eq!(Scalar::Integer.parse(" 001 "), Some(EditValue::Integer(1)));
        assert_eq!(Scalar::Real.parse("1.25"), Some(EditValue::Real(1.25)));
        assert!(Scalar::Integer.parse("9223372036854775808").is_none());
        assert!(Scalar::Real.parse("NaN").is_none());
        assert!(Scalar::Real.parse("inf").is_none());
        assert!(Scalar::Text.parse(&"é".repeat(MAX_VALUE_BYTES / 2 + 1)).is_none());
        assert!(Scalar::Null.parse("").is_none());
        assert!(Scalar::Default.parse("").is_none());
    }

    #[test]
    fn sqlite_blob_edit_parses_only_explicit_complete_hex_bytes() {
        assert_eq!(Scalar::Blob.parse(""), Some(EditValue::Blob(Vec::new())));
        assert_eq!(Scalar::Blob.parse("00fF0A"), Some(EditValue::Blob(vec![0, 255, 10])));
        assert_eq!(encode_hex(&[0, 255, 10]), "00ff0a");
        for input in ["0", "0x00", " 00", "00\n", "gg", "é", "ＡＡ"] {
            assert!(Scalar::Blob.parse(input).is_none());
        }
        assert!(Scalar::Blob.parse(&"00".repeat(MAX_VALUE_BYTES)).is_some());
        assert!(Scalar::Blob.parse(&"00".repeat(MAX_VALUE_BYTES + 1)).is_none());
    }
}
