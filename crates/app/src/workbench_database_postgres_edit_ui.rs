//! Native controls for staged server row changes.

use std::collections::BTreeMap;

use super::super::edit_choices::{Choices, OptionRow, Scope};
use super::*;
use driver::sql_server::{MAX_ROW_EDIT_CELLS, RowEditCellKind};

const MAX_STAGED_CHANGES: usize = 50;

pub(in super::super) enum Draft {
    Update { row: usize, column: usize, replacement: Option<String> },
    SqlServerUpdate { row: usize, column: usize, draft: driver::sql_server::RowEditDraft },
    Insert { values: BTreeMap<String, Option<String>> },
    Delete { row: usize },
}

pub(in super::super) enum ReviewedEdit {
    Batch(driver::ReviewedUpdate),
    SqlServer(driver::sql_server::ReviewedRowEdit),
}

impl ReviewedEdit {
    pub(in super::super) fn count(&self) -> usize {
        match self {
            Self::Batch(review) => review.statements.len(),
            Self::SqlServer(review) => review.count(),
        }
    }

    pub(in super::super) fn statement(&self, index: usize) -> Option<(&str, &str)> {
        match self {
            Self::Batch(review) => review.statements.get(index).map(|statement| (statement.guard_sql.as_str(), statement.sql.as_str())),
            Self::SqlServer(review) => (index + 1 == review.count()).then(|| ("", review.statement())),
        }
    }
}

pub(in super::super) struct Editor {
    pub(in super::super) armed: bool,
    pub(in super::super) has_verified_primary_key: bool,
    pub(in super::super) drafts: Vec<Draft>,
    pub(in super::super) reviewed: Option<ReviewedEdit>,
    pub(in super::super) sqlserver_target: Option<driver::sql_server::RowEditTarget>,
    pub(in super::super) outcome_unknown: bool,
    pub(in super::super) unknown_preview: Option<Preview>,
    pub(in super::super) unknown_reloaded: bool,
    insert: Option<InsertInput>,
    input: Option<CellInput>,
    pub(in crate::workbench::database_glue::postgres) revision: u64,
    focus: [FocusHandle; Action::Reload as usize + 1],
    review_focus: FocusHandle,
    review_scroll: ScrollHandle,
}

struct CellInput {
    target: CellTarget,
    field: Entity<TextField>,
    _subscription: Subscription,
    error: Option<&'static str>,
}

#[derive(Default)]
struct InsertInput {
    staged_index: Option<usize>,
    values: BTreeMap<String, Option<String>>,
}

#[derive(Clone, Copy)]
enum CellTarget {
    Update { row: usize, column: usize },
    Insert { column: usize },
}

impl Editor {
    pub(super) fn new(cx: &mut Context<DatabasePage>) -> Self {
        Self {
            armed: false,
            has_verified_primary_key: false,
            drafts: Vec::new(),
            reviewed: None,
            sqlserver_target: None,
            outcome_unknown: false,
            unknown_preview: None,
            unknown_reloaded: false,
            insert: None,
            input: None,
            revision: 0,
            focus: std::array::from_fn(|_| cx.focus_handle()),
            review_focus: cx.focus_handle(),
            review_scroll: ScrollHandle::new(),
        }
    }

    pub(in super::super) fn has_pending(&self) -> bool {
        !self.drafts.is_empty() || self.insert.is_some() || self.input.is_some() || self.outcome_unknown
    }

    pub(in super::super) fn clear(&mut self) {
        self.drafts.clear();
        self.reviewed = None;
        self.outcome_unknown = false;
        self.unknown_preview = None;
        self.unknown_reloaded = false;
        self.preview_changed();
    }

    pub(super) fn preview_changed(&mut self) {
        self.insert = None;
        self.invalidate_input();
    }

    fn invalidate_input(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.input = None;
        self.review_scroll = ScrollHandle::new();
    }

    fn entering_value(&self) -> bool {
        self.input.is_some() || self.insert.is_some()
    }

    fn has_delete(&self, row: usize) -> bool {
        self.drafts.iter().any(|draft| matches!(draft, Draft::Delete { row: staged } if *staged == row))
    }

    fn has_row_change(&self, row: usize) -> bool {
        self.drafts.iter().any(|draft| matches!(draft, Draft::Delete { row: staged } | Draft::Update { row: staged, .. } if *staged == row))
    }
}

#[derive(Clone, Copy)]
enum Action {
    Arm,
    Disarm,
    Choose,
    Insert,
    InsertColumn,
    StageInsert,
    CancelInsert,
    Delete,
    Remove,
    EditStagedInsert,
    Stage,
    StageNull,
    StageDefault,
    Review,
    Apply,
    CancelInput,
    Discard,
    ClearReconciled,
    Reload,
}

impl Action {
    fn label(self) -> (&'static str, &'static str) {
        match self {
            Self::Arm => ("postgres-edit-data", t("Edit data")),
            Self::Disarm => ("postgres-disable-editing", t("Stop editing")),
            Self::Choose => ("postgres-edit-cell", t("Edit cell…")),
            Self::Insert => ("postgres-insert-row", t("Insert row…")),
            Self::InsertColumn => ("postgres-insert-column", t("Set column…")),
            Self::StageInsert => ("postgres-stage-insert", t("Stage insert")),
            Self::CancelInsert => ("postgres-cancel-insert", t("Cancel insert")),
            Self::Delete => ("postgres-delete-row", t("Delete row…")),
            Self::Remove => ("postgres-remove-change", t("Remove staged change…")),
            Self::EditStagedInsert => ("postgres-edit-staged-insert", t("Edit staged insert…")),
            Self::Stage => ("postgres-stage-cell", t("Stage value")),
            Self::StageNull => ("postgres-stage-null", t("Stage SQL NULL")),
            Self::StageDefault => ("postgres-stage-default", t("Use SQL DEFAULT")),
            Self::Review => ("postgres-review-edit", t("Review changes")),
            Self::Apply => ("postgres-apply-edit", t("Apply changes")),
            Self::CancelInput => ("postgres-cancel-edit-cell", t("Cancel cell edit")),
            Self::Discard => ("postgres-discard-edit", t("Discard changes")),
            Self::ClearReconciled => ("postgres-clear-reconciled-edits", t("Clear reviewed changes")),
            Self::Reload => ("postgres-reload-after-edit", t("Reload table…")),
        }
    }
}

impl DatabasePage {
    pub(super) fn postgres_edit_controls(
        &self,
        session: &Session,
        relation: &RemoteRelation,
        preview: &Preview,
        available: bool,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let editor = &session.data.edit;
        let sqlserver = session.endpoint.engine == Engine::SqlServer;
        let can_start = relation.kind == "table" && self.postgres_edit_allowed();
        if !can_start && !editor.has_pending() {
            return None;
        }

        let ready = available && self.postgres.picker.is_none();
        let change_ready = ready && can_start && editor.armed;
        let mut rail = div().flex().flex_col().flex_none().min_w_0().gap(px(6.)).px(px(10.)).py(px(6.)).border_b_1().border_color(c(p.border));
        let mut tools = div().flex().flex_wrap().items_center().gap(px(6.));
        let mut button = |action, enabled| self.postgres_edit_button(session, action, enabled, p, cx);

        if editor.outcome_unknown {
            let status = if editor.unknown_reloaded {
                t("Compare the refreshed table with the reviewed changes before clearing them.")
            } else {
                t("The edit outcome is unknown. Reload the table before editing again.")
            };
            tools = tools.child(status).child(button(Action::Reload, ready));
            if editor.unknown_reloaded {
                tools = tools.child(button(Action::ClearReconciled, ready));
            }
            return Some(
                rail.child(tools).children(editor.unknown_preview.as_ref().map(|original| postgres_edit_diff(editor, original, p))).into_any_element(),
            );
        } else if let Some(input) = &editor.input {
            let inserting = matches!(input.target, CellTarget::Insert { .. });
            let can_stage_null = !sqlserver
                || matches!(input.target, CellTarget::Update { row, column }
                if editor.sqlserver_target.as_ref().is_some_and(|target| {
                    matches!(target.cell_kind(preview, row, column),
                        Some(RowEditCellKind::Text { nullable: true } | RowEditCellKind::Decimal { nullable: true }))
                }));
            let location = match input.target {
                CellTarget::Update { row, column } => cell_location(preview, row, column),
                CellTarget::Insert { column } => tf("Insert · {}", &[&display_text(&preview.columns[column])]),
            };
            tools = tools
                .child(location)
                .child(button(Action::Stage, change_ready))
                .when(can_stage_null, |tools| tools.child(button(Action::StageNull, change_ready)))
                .when(inserting, |tools| tools.child(button(Action::StageDefault, change_ready)))
                .child(button(Action::CancelInput, ready));
            let input_access = Control::new(t("Database Manager"), "postgres-edit-value", accesskit::Role::TextInput, t("Replacement value"))
                .focus(input.field.focus_handle(cx))
                .value(input.field.read(cx).text());
            rail = rail
                .child(tools)
                .child(div().relative().min_w_0().border_1().border_color(c(p.border)).child(control(input_access)).child(input.field.clone()))
                .children(input.error.map(|error| div().text_color(c(p.text_muted)).child(error)));
            return Some(rail.into_any_element());
        } else if let Some(insert) = &editor.insert {
            tools = tools
                .child(t("Insert row"))
                .child(button(Action::InsertColumn, change_ready && !preview.columns.is_empty()))
                .child(button(Action::StageInsert, change_ready))
                .child(button(Action::CancelInsert, ready));
            rail = rail.child(tools).child(
                div()
                    .id("postgres-insert-values")
                    .flex()
                    .flex_col()
                    .max_h(px(104.))
                    .overflow_y_scroll()
                    .gap(px(4.))
                    .children(insert.values.iter().map(|(column, value)| change_value(&display_text(column), &replacement_text(value.as_deref()), p)))
                    .child(div().text_color(c(p.text_muted)).child(t("Unspecified columns use SQL DEFAULT."))),
            );
            return Some(rail.into_any_element());
        } else if !editor.drafts.is_empty() {
            let count = editor.reviewed.as_ref().map_or(editor.drafts.len(), ReviewedEdit::count);
            let reviewed = editor.reviewed.is_some();
            let status =
                if reviewed { tn("{} reviewed change", "{} reviewed changes", count, &[]) } else { tn("{} staged change", "{} staged changes", count, &[]) };
            tools = tools
                .child(status)
                .child(button(if reviewed { Action::Apply } else { Action::Review }, change_ready))
                .child(button(Action::Remove, ready))
                .when(editor.drafts.iter().any(|draft| matches!(draft, Draft::Insert { .. })), |tools| {
                    tools.child(button(Action::EditStagedInsert, change_ready))
                })
                .child(button(Action::Discard, ready));
        } else if !editor.armed {
            tools = tools.child(button(Action::Arm, ready && can_start));
        } else {
            tools = tools.child(button(Action::Disarm, ready && session.can_disarm_active_edits()));
        }

        if editor.armed {
            let below_limit = editor.drafts.len() < MAX_STAGED_CHANGES;
            let can_target_rows = session.endpoint.engine == Engine::Postgres || editor.has_verified_primary_key;
            let can_update = can_choose_update(session, preview);
            let can_delete = can_target_rows && preview.rows.iter().enumerate().any(|(index, row)| deletable(preview, row) && !editor.has_row_change(index));
            tools = tools.child(button(Action::Choose, change_ready && can_update)).when(!sqlserver, |tools| {
                tools.child(button(Action::Insert, change_ready && below_limit)).child(button(Action::Delete, change_ready && below_limit && can_delete))
            });
        }
        Some(
            rail.child(tools)
                .when(editor.reviewed.is_some(), |rail| {
                    let deleted = editor.drafts.iter().filter(|draft| matches!(draft, Draft::Delete { .. })).count();
                    rail.when(deleted > 0, |rail| rail.child(tn("{} row will be deleted.", "{} rows will be deleted.", deleted, &[])))
                        .when(session.endpoint.engine == Engine::Mysql, |rail| {
                            rail.child(t("Foreign key cascades can affect related rows in the same transaction."))
                        })
                        .child(postgres_edit_diff(editor, preview, p))
                })
                .into_any_element(),
        )
    }

    fn postgres_edit_button(&self, session: &Session, action: Action, enabled: bool, p: &Palette, cx: &mut Context<Self>) -> AnyElement {
        let (id, label) = action.label();
        let identity = session.data_identity();
        let revision = session.data.edit.revision;
        let activate = move |page: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
            page.activate_postgres_edit_action(identity, revision, action, window, cx);
        };
        let focus = &session.data.edit.focus[action as usize];
        let mut semantic = Control::new(t("Database Manager"), id, accesskit::Role::Button, label).focus(focus.clone());
        semantic.disabled = !enabled;
        if enabled {
            semantic = semantic.on_entity(cx.entity().downgrade(), activate);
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
                    button
                        .cursor_pointer()
                        .hover(|button| button.bg(c(p.surface_hover)))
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
                },
                |button| button.text_color(c(p.text_muted)),
            )
            .into_any_element()
    }

    fn activate_postgres_edit_action(&mut self, identity: (EntityId, u64), revision: u64, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        if self.postgres.picker.is_some() {
            return;
        }
        let Some(session) = self.postgres_edit_session(identity, revision, cx) else { return };
        let editor = &session.data.edit;
        let can_edit = self.postgres_edit_allowed() && session.data.selected.as_ref().is_some_and(|relation| relation.kind == "table");
        let change_ready = can_edit && editor.armed && !editor.outcome_unknown;
        let batch = session.endpoint.engine != Engine::SqlServer;
        let can_target_rows = session.endpoint.engine == Engine::Postgres || editor.has_verified_primary_key;
        match action {
            Action::Arm if can_edit && !editor.armed && !editor.has_pending() => self.begin_postgres_edit(window, cx),
            Action::Disarm if editor.armed && session.can_disarm_active_edits() => self.begin_postgres_edit(window, cx),
            Action::Choose
                if change_ready && !editor.entering_value() && session.data.preview.as_ref().is_some_and(|preview| can_choose_update(session, preview)) =>
            {
                self.choose_postgres_edit_row(identity, revision, action, window, cx);
            }
            Action::Delete if batch && change_ready && can_target_rows && !editor.entering_value() => {
                self.choose_postgres_edit_row(identity, revision, action, window, cx);
            }
            Action::Insert if batch && change_ready && !editor.entering_value() && editor.drafts.len() < MAX_STAGED_CHANGES => {
                let editor = &mut self.postgres.session.as_mut().expect("validated active session").data.edit;
                editor.invalidate_input();
                editor.insert = Some(InsertInput::default());
                window.focus(&editor.focus[Action::InsertColumn as usize]);
                cx.notify();
            }
            Action::InsertColumn if batch && change_ready && editor.insert.is_some() && editor.input.is_none() => {
                self.choose_postgres_insert_column(identity, revision, window, cx);
            }
            Action::StageInsert if batch && change_ready && editor.insert.is_some() && editor.input.is_none() => {
                self.stage_postgres_insert(window, cx);
            }
            Action::CancelInsert if editor.insert.is_some() => {
                let focus = if editor.insert.as_ref().is_some_and(|insert| insert.staged_index.is_some()) { Action::EditStagedInsert } else { Action::Insert };
                let editor = &mut self.postgres.session.as_mut().expect("validated active session").data.edit;
                editor.preview_changed();
                window.focus(&editor.focus[focus as usize]);
                cx.notify();
            }
            Action::Remove if !editor.drafts.is_empty() && !editor.entering_value() && !editor.outcome_unknown => {
                self.choose_postgres_staged_change(identity, revision, action, window, cx);
            }
            Action::EditStagedInsert if batch && change_ready && !editor.entering_value() => {
                self.choose_postgres_staged_change(identity, revision, action, window, cx);
            }
            Action::Stage | Action::StageNull | Action::StageDefault
                if change_ready && editor.input.is_some() && (batch || !matches!(action, Action::StageDefault)) =>
            {
                self.stage_postgres_edit(action, window, cx);
            }
            Action::Review if change_ready && !editor.drafts.is_empty() && !editor.entering_value() && editor.reviewed.is_none() => {
                self.review_postgres_edit(window, cx);
            }
            Action::Apply if change_ready && !editor.entering_value() && editor.reviewed.is_some() => {
                self.apply_postgres_edit(window, cx);
            }
            Action::CancelInput if editor.input.is_some() && !editor.outcome_unknown => {
                let session = self.postgres.session.as_mut().expect("validated active session");
                session.data.edit.invalidate_input();
                let focus = if session.data.edit.insert.is_some() { Action::InsertColumn } else { Action::Choose };
                window.focus(&session.data.edit.focus[focus as usize]);
                cx.notify();
            }
            Action::Discard if editor.has_pending() && !editor.outcome_unknown => {
                let session = self.postgres.session.as_mut().expect("validated active session");
                session.data.edit.clear();
                let action = if batch { Action::Insert } else { Action::Choose };
                window.focus(&session.data.edit.focus[action as usize]);
                cx.notify();
            }
            Action::ClearReconciled if editor.outcome_unknown && editor.unknown_reloaded => {
                let session = self.postgres.session.as_mut().expect("validated active session");
                session.data.edit.armed = false;
                session.data.edit.clear();
                self.postgres.notice = None;
                window.focus(&session.data.edit.focus[Action::Arm as usize]);
                cx.notify();
            }
            Action::Reload if editor.outcome_unknown => self.reload_postgres_after_unknown(window, cx),
            _ => {}
        }
    }

    fn postgres_edit_session(&self, identity: (EntityId, u64), revision: u64, cx: &App) -> Option<&Session> {
        if self.postgres.running() || self.choosing_file || !cx.global::<Settings>().database_enabled {
            return None;
        }
        self.postgres.session.as_ref().filter(|session| session.data_identity() == identity && session.data.edit.revision == revision && session.data_active())
    }

    fn choose_postgres_edit_row(&mut self, identity: (EntityId, u64), revision: u64, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.postgres_edit_session(identity, revision, cx) else { return };
        let Some(preview) = &session.data.preview else { return };
        let deleting = matches!(action, Action::Delete);
        if deleting && !session.data.data_grid.row_selection.rows().is_empty() {
            let rows: Vec<_> = session.data.data_grid.row_selection.rows().iter().copied().collect();
            self.stage_postgres_deletes(identity, revision, &rows, window, cx);
            return;
        }
        let rows: Vec<_> = preview
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| {
                let eligible = if deleting {
                    session.data.edit.drafts.len() < MAX_STAGED_CHANGES && !session.data.edit.has_row_change(index) && deletable(preview, row)
                } else {
                    !session.data.edit.has_delete(index) && row.iter().enumerate().any(|(column, _)| editable_cell(session, preview, index, column))
                };
                eligible.then_some(index)
            })
            .collect();
        if rows.is_empty() {
            return;
        }
        let items = rows
            .iter()
            .map(|&row| {
                let detail = preview.rows[row]
                    .iter()
                    .zip(&preview.columns)
                    .take(3)
                    .map(|(cell, column)| format!("{} = {}", short_preview(column), short_preview(&cell_text(cell))))
                    .collect::<Vec<_>>()
                    .join(" · ");
                OptionRow::new(&tf("Row {}", &[&(row + 1)]), Some(detail))
            })
            .collect();
        let selected = rows.iter().position(|&row| row == session.data.data_grid.cursor);
        let title = if deleting { t("Choose a row to delete") } else { t("Choose a row to edit") };
        self.show_edit_choices(
            Scope::Server(identity.0, identity.1),
            Choices { title, rows: items, selected },
            move |page, index, window, cx| {
                let Some(&row) = rows.get(index) else { return };
                if deleting {
                    page.stage_postgres_deletes(identity, revision, &[row], window, cx);
                } else {
                    page.choose_postgres_edit_column(identity, revision, row, window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn stage_postgres_deletes(&mut self, identity: (EntityId, u64), revision: u64, rows: &[usize], window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.postgres_edit_session(identity, revision, cx) else { return };
        let Some(preview) = &session.data.preview else { return };
        if !self.postgres_edit_allowed() || session.endpoint.engine == Engine::SqlServer || !session.data.edit.armed || session.data.edit.entering_value() {
            return;
        }
        if session.data.edit.drafts.len() + rows.len() > MAX_STAGED_CHANGES
            || rows.iter().any(|&row| session.data.edit.has_row_change(row) || driver::UpdateDraft::delete(preview, row).is_err())
        {
            self.postgres.notice = Some(Notice::SelectedRowsCannotBeDeleted);
            cx.notify();
            return;
        }
        let editor = &mut self.postgres.session.as_mut().expect("validated active session").data.edit;
        editor.drafts.extend(rows.iter().map(|&row| Draft::Delete { row }));
        editor.reviewed = None;
        editor.preview_changed();
        window.focus(&editor.focus[Action::Review as usize]);
        cx.notify();
    }

    fn choose_postgres_edit_column(&mut self, identity: (EntityId, u64), revision: u64, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.postgres_edit_session(identity, revision, cx) else { return };
        let Some((preview, cells)) = session.data.preview.as_ref().and_then(|preview| preview.rows.get(row).map(|cells| (preview, cells))) else { return };
        let columns: Vec<_> = (0..cells.len()).filter(|&column| editable_cell(session, preview, row, column)).collect();
        let items =
            columns.iter().map(|&column| OptionRow::new(&display_text(&preview.columns[column]), Some(short_preview(&cell_text(&cells[column]))))).collect();
        self.show_edit_choices(
            Scope::Server(identity.0, identity.1),
            Choices { title: t("Choose a column to edit"), rows: items, selected: None },
            move |page, index, window, cx| {
                if let Some(&column) = columns.get(index) {
                    page.open_postgres_edit_input(identity, revision, CellTarget::Update { row, column }, window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn choose_postgres_insert_column(&mut self, identity: (EntityId, u64), revision: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.postgres_edit_session(identity, revision, cx) else { return };
        let Some((preview, values)) = session.data.preview.as_ref().zip(session.data.edit.insert.as_ref()) else { return };
        let columns: Vec<_> = preview
            .columns
            .iter()
            .enumerate()
            .filter(|(_, name)| !name.is_empty() && name.len() <= 512 && !name.contains('\0'))
            .map(|(index, _)| index)
            .collect();
        if columns.is_empty() {
            return;
        }
        let items = columns
            .iter()
            .map(|&index| {
                let name = &preview.columns[index];
                let detail = values.values.get(name).map_or_else(|| t("SQL DEFAULT").to_owned(), |value| replacement_text(value.as_deref()));
                OptionRow::new(&display_text(name), Some(short_preview(&detail)))
            })
            .collect();
        self.show_edit_choices(
            Scope::Server(identity.0, identity.1),
            Choices { title: t("Choose a column to set"), rows: items, selected: None },
            move |page, index, window, cx| {
                if let Some(&column) = columns.get(index) {
                    page.open_postgres_edit_input(identity, revision, CellTarget::Insert { column }, window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn choose_postgres_staged_change(&mut self, identity: (EntityId, u64), revision: u64, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.postgres_edit_session(identity, revision, cx) else { return };
        let Some(preview) = &session.data.preview else { return };
        let removing = matches!(action, Action::Remove);
        let indices: Vec<_> = session
            .data
            .edit
            .drafts
            .iter()
            .enumerate()
            .filter_map(|(index, draft)| (removing || matches!(draft, Draft::Insert { .. })).then_some(index))
            .collect();
        if indices.is_empty() {
            return;
        }
        let items = indices
            .iter()
            .map(|&index| OptionRow::new(&tf("Change {} · {}", &[&(index + 1), &draft_label(&session.data.edit.drafts[index], preview)]), None))
            .collect();
        let title = if removing { t("Choose a staged change to remove") } else { t("Choose a staged insert to edit") };
        self.show_edit_choices(
            Scope::Server(identity.0, identity.1),
            Choices { title, rows: items, selected: None },
            move |page, index, window, cx| {
                let Some(&index) = indices.get(index) else { return };
                let Some(session) = page.postgres_edit_session(identity, revision, cx) else { return };
                if session.data.edit.outcome_unknown || session.data.edit.entering_value() || index >= session.data.edit.drafts.len() {
                    return;
                }
                if !removing && (!page.postgres_edit_allowed() || !session.data.edit.armed) {
                    return;
                }
                let batch = session.endpoint.engine != Engine::SqlServer;
                let editor = &mut page.postgres.session.as_mut().expect("validated active session").data.edit;
                let focus = if removing {
                    editor.drafts.remove(index);
                    editor.reviewed = None;
                    editor.preview_changed();
                    if editor.drafts.is_empty() { if batch { Action::Insert } else { Action::Choose } } else { Action::Review }
                } else {
                    let Some(Draft::Insert { values }) = editor.drafts.get(index) else { return };
                    editor.insert = Some(InsertInput { staged_index: Some(index), values: values.clone() });
                    editor.invalidate_input();
                    Action::InsertColumn
                };
                window.focus(&editor.focus[focus as usize]);
                cx.notify();
            },
            window,
            cx,
        );
    }

    pub(super) fn edit_postgres_grid_cell(
        &mut self,
        identity: (EntityId, u64),
        revision: u64,
        row: usize,
        column: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.postgres.picker.is_some() || self.postgres.session.as_ref().is_none_or(|session| session.data.edit.input.is_some()) {
            return false;
        }
        self.open_postgres_edit_input(identity, revision, CellTarget::Update { row, column }, window, cx);
        self.postgres.session.as_ref().is_some_and(|session| session.data.edit.input.is_some())
    }

    fn open_postgres_edit_input(&mut self, identity: (EntityId, u64), revision: u64, target: CellTarget, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.postgres_edit_session(identity, revision, cx) else { return };
        if !self.postgres_edit_allowed() || !session.data.edit.armed || session.data.edit.input.is_some() || session.data.edit.outcome_unknown {
            return;
        }
        let Some(preview) = &session.data.preview else { return };
        let initial = match target {
            CellTarget::Update { row, column } => {
                if session.data.edit.insert.is_some() || session.data.edit.has_delete(row) {
                    return;
                }
                if !editable_cell(session, preview, row, column) {
                    return;
                }
                let Some(cell) = preview.rows.get(row).and_then(|cells| cells.get(column)) else { return };
                session
                    .data
                    .edit
                    .drafts
                    .iter()
                    .find_map(|draft| match draft {
                        Draft::Update { row: staged_row, column: staged_column, replacement } if *staged_row == row && *staged_column == column => {
                            Some(replacement.clone().unwrap_or_default())
                        }
                        _ => None,
                    })
                    .unwrap_or_else(|| match cell {
                        Cell::Text { value, .. } => value.clone(),
                        _ => String::new(),
                    })
            }
            CellTarget::Insert { column } => {
                if session.endpoint.engine == Engine::SqlServer {
                    return;
                }
                let Some((name, values)) = preview.columns.get(column).zip(session.data.edit.insert.as_ref()) else { return };
                values.values.get(name).cloned().flatten().unwrap_or_default()
            }
        };
        let field = cx.new(|cx| {
            let mut field = TextField::new(t("Replacement value"), cx).code_input();
            field.set_text(&initial, cx);
            field
        });
        let subscription = cx.subscribe_in(&field, window, move |page, field, event: &FieldEvent, window, cx| {
            let Some(input) = page
                .postgres
                .session
                .as_mut()
                .filter(|session| session.data_identity() == identity && session.data.edit.revision == revision && session.data_active())
                .and_then(|session| session.data.edit.input.as_mut())
                .filter(|input| &input.field == field)
            else {
                return;
            };
            match event {
                FieldEvent::Changed => {
                    input.error = None;
                    cx.notify();
                }
                FieldEvent::Submit => page.activate_postgres_edit_action(identity, revision, Action::Stage, window, cx),
                _ => {}
            }
        });
        window.focus(&field.focus_handle(cx));
        let session = self.postgres.session.as_mut().expect("validated active session");
        session.data.edit.input = Some(CellInput { target, field, _subscription: subscription, error: None });
        cx.notify();
    }

    fn stage_postgres_edit(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = &mut self.postgres.session else { return };
        let Some((preview, input)) = session.data.preview.as_ref().zip(session.data.edit.input.as_mut()) else { return };
        let replacement = matches!(action, Action::Stage).then(|| input.field.read(cx).text());
        if let CellTarget::Insert { column } = input.target {
            let Some((name, values)) = preview.columns.get(column).zip(session.data.edit.insert.as_mut()) else { return };
            if replacement.is_some_and(|text| !complete_edit_text(text)) {
                input.error = Some(t("Enter a value of up to 1,024 bytes."));
                cx.notify();
                return;
            }
            if matches!(action, Action::StageDefault) {
                values.values.remove(name);
            } else {
                values.values.insert(name.clone(), replacement.map(str::to_owned));
            }
            session.data.edit.invalidate_input();
            window.focus(&session.data.edit.focus[Action::InsertColumn as usize]);
            cx.notify();
            return;
        }
        let CellTarget::Update { row, column } = input.target else { return };
        if matches!(action, Action::StageDefault) {
            return;
        }
        let draft = if session.endpoint.engine == Engine::SqlServer {
            if !sqlserver_edit_slot(&session.data.edit.drafts, row, column) {
                return;
            }
            let Some(target) = session.data.edit.sqlserver_target.as_ref() else { return };
            let (draft, validation) = match target.cell_kind(preview, row, column) {
                Some(RowEditCellKind::Integer) => (
                    replacement.and_then(|text| text.parse::<i64>().ok()).and_then(|value| target.draft(preview, row, column, value).ok()),
                    t("Enter a different whole number in the column’s range."),
                ),
                Some(RowEditCellKind::Text { .. }) => {
                    (target.draft_text(preview, row, column, replacement).ok(), t("Enter a different text value that fits the column."))
                }
                Some(RowEditCellKind::Decimal { .. }) => {
                    (target.draft_decimal(preview, row, column, replacement).ok(), t("Enter a different decimal value that fits without rounding."))
                }
                None => return,
            };
            let Some(draft) = draft else {
                input.error = Some(validation);
                window.focus(&input.field.focus_handle(cx));
                cx.notify();
                return;
            };
            Draft::SqlServerUpdate { row, column, draft }
        } else {
            if driver::UpdateDraft::new(preview, row, column, replacement).is_err() {
                input.error = Some(t("Enter a different value of up to 1,024 bytes or choose a different cell."));
                cx.notify();
                return;
            }
            Draft::Update { row, column, replacement: replacement.map(str::to_owned) }
        };
        if let Some(existing) = session
            .data
            .edit
            .drafts
            .iter_mut()
            .find(|old| matches!(old, Draft::Update { row: staged_row, column: staged_column, .. } if *staged_row == row && *staged_column == column))
        {
            *existing = draft;
        } else if session.data.edit.drafts.len() < MAX_STAGED_CHANGES {
            session.data.edit.drafts.push(draft);
        } else {
            input.error = Some(t("Review or discard the 50 staged changes before adding another."));
            cx.notify();
            return;
        }
        session.data.edit.reviewed = None;
        session.data.edit.preview_changed();
        window.focus(&session.data.edit.focus[Action::Review as usize]);
        cx.notify();
    }

    fn stage_postgres_insert(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = self.postgres.session.as_mut() else { return };
        let editor = &mut session.data.edit;
        let Some(insert) = editor.insert.as_ref() else { return };
        if insert.staged_index.is_none() && editor.drafts.len() >= MAX_STAGED_CHANGES {
            return;
        }
        let Some(insert) = editor.insert.take() else { return };
        let draft = Draft::Insert { values: insert.values };
        if let Some(index) = insert.staged_index {
            let Some(old) = editor.drafts.get_mut(index) else { return };
            *old = draft;
        } else {
            editor.drafts.push(draft);
        }
        editor.reviewed = None;
        editor.preview_changed();
        window.focus(&editor.focus[Action::Review as usize]);
        cx.notify();
    }
}

fn can_choose_update(session: &Session, preview: &Preview) -> bool {
    let editor = &session.data.edit;
    let eligible = match session.endpoint.engine {
        Engine::Postgres => true,
        Engine::Mysql => editor.has_verified_primary_key,
        Engine::SqlServer => editor.sqlserver_target.is_some(),
        Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => false,
    };
    eligible
        && preview
            .rows
            .iter()
            .enumerate()
            .any(|(row, cells)| !editor.has_delete(row) && (0..cells.len()).any(|column| editable_cell(session, preview, row, column)))
}

fn editable_cell(session: &Session, preview: &Preview, row: usize, column: usize) -> bool {
    if session.endpoint.engine == Engine::SqlServer {
        let editor = &session.data.edit;
        return sqlserver_edit_slot(&editor.drafts, row, column)
            && editor.sqlserver_target.as_ref().is_some_and(|target| target.can_edit_cell(preview, row, column));
    }
    preview.columns.get(column).is_some() && preview.rows.get(row).and_then(|cells| cells.get(column)).is_some_and(editable)
}

fn sqlserver_edit_slot(drafts: &[Draft], row: usize, column: usize) -> bool {
    drafts.len() < MAX_ROW_EDIT_CELLS
        && drafts.iter().all(|draft| {
            matches!(draft,
            Draft::SqlServerUpdate { row: staged_row, column: staged_column, .. } if *staged_row == row && *staged_column != column)
        })
}

fn postgres_edit_diff(editor: &Editor, preview: &Preview, p: &Palette) -> impl IntoElement {
    let scroll = editor.review_scroll.clone();
    div()
        .id("postgres-edit-diff")
        .debug_selector(|| "postgres-edit-diff".into())
        .relative()
        .track_scroll(&editor.review_scroll)
        .track_focus(&editor.review_focus.clone().tab_stop(true))
        .max_h(px(124.))
        .overflow_y_scroll()
        .px(px(8.))
        .py(px(5.))
        .flex()
        .flex_col()
        .gap(px(4.))
        .border_1()
        .border_color(c(p.border))
        .focus(|panel| panel.border_color(c(p.accent)))
        .rounded(px(theme::radius::SM))
        .on_key_down(move |event: &gpui::KeyDownEvent, _, cx| {
            let delta = match event.keystroke.key.as_str() {
                "up" => px(24.),
                "down" => px(-24.),
                "pageup" => px(100.),
                "pagedown" => px(-100.),
                _ => return,
            };
            let offset = scroll.offset();
            scroll.set_offset(gpui::point(offset.x, (offset.y + delta).clamp(-scroll.max_offset().height, px(0.))));
            cx.stop_propagation();
        })
        .child(control(
            Control::new(t("Database Manager"), "postgres-edit-diff", accesskit::Role::Group, t("Staged change details")).focus(editor.review_focus.clone()),
        ))
        .children(editor.drafts.iter().enumerate().map(|(index, draft)| {
            let reviewed = editor.reviewed.as_ref().and_then(|review| review.statement(index));
            postgres_edit_diff_entry(index, preview, draft, reviewed, p)
        }))
}

fn postgres_edit_diff_entry(index: usize, preview: &Preview, draft: &Draft, review: Option<(&str, &str)>, p: &Palette) -> impl IntoElement {
    let title = draft_label(draft, preview);
    let mut lines = Vec::new();
    let mut reviewed_value = |label: &str, value: &str| {
        lines.push(format!("{label}: {}", display_text(value)));
        change_value(label, value, p)
    };
    let details = div().flex().flex_col().flex_none().gap(px(4.)).pb(px(4.)).border_b_1().border_color(c(p.border)).child(title.clone());
    let (details, sql_label) = match draft {
        Draft::SqlServerUpdate { draft, .. } => {
            let values = if let Some((before, after)) = draft.text_values() {
                Some((sqlserver_review_text(before), sqlserver_review_text(after)))
            } else if let Some((before, after)) = draft.decimal_values() {
                let render = |value: Option<&str>| value.unwrap_or_else(|| t("SQL NULL")).to_owned();
                Some((render(before), render(after)))
            } else {
                draft.integer_values().map(|(before, after)| (before.to_string(), after.to_string()))
            };
            (
                details.when_some(values, |details, (before, after)| {
                    details.child(reviewed_value(t("Before"), &before)).child(reviewed_value(t("After"), &after))
                }),
                t("Update"),
            )
        }
        Draft::Update { row, column, replacement } => {
            let original = preview.rows.get(*row).and_then(|cells| cells.get(*column));
            (
                details
                    .children(original.map(|cell| reviewed_value(t("Before"), &original_text(cell))))
                    .child(reviewed_value(t("After"), &replacement_text(replacement.as_deref()))),
                t("Update"),
            )
        }
        Draft::Insert { values } => (
            details
                .children(values.iter().map(|(column, value)| reviewed_value(&display_text(column), &replacement_text(value.as_deref()))))
                .child(div().text_color(c(p.text_muted)).child(t("Unspecified columns use SQL DEFAULT."))),
            t("Insert"),
        ),
        Draft::Delete { row } => (
            details.children(
                preview
                    .rows
                    .get(*row)
                    .into_iter()
                    .flatten()
                    .zip(&preview.columns)
                    .map(|(cell, column)| reviewed_value(&display_text(column), &original_text(cell))),
            ),
            t("Delete"),
        ),
    };
    let details = details.when_some(review, |panel, (guard_sql, sql)| {
        panel.children((!guard_sql.is_empty()).then(|| reviewed_value(t("Row guard"), guard_sql))).child(reviewed_value(sql_label, sql))
    });
    if matches!(draft, Draft::Insert { .. }) {
        lines.push(t("Unspecified columns use SQL DEFAULT.").into());
    }
    details.relative().child(control(
        Control::text(t("Database Manager"), format!("postgres-reviewed-change-{index}"), accesskit::Role::Document, title)
            .value(lines.join("\n"))
            .child_of("postgres-edit-diff"),
    ))
}

fn draft_label(draft: &Draft, preview: &Preview) -> String {
    match draft {
        Draft::Update { row, column, .. } | Draft::SqlServerUpdate { row, column, .. } => tf("Update {}", &[&cell_location(preview, *row, *column)]),
        Draft::Insert { .. } => t("Insert row").into(),
        Draft::Delete { row } => tf("Delete row {}", &[&(row + 1)]),
    }
}

fn original_text(cell: &Cell) -> String {
    match cell {
        Cell::Text { value, .. } => replacement_text(Some(value)),
        Cell::Null => replacement_text(None),
        other => cell_text(other),
    }
}

fn replacement_text(value: Option<&str>) -> String {
    value.map_or_else(|| t("SQL NULL").into(), |value| format!("{value:?}"))
}

fn sqlserver_review_text(value: Option<&str>) -> String {
    let Some(value) = value else { return replacement_text(None) };
    let trimmed = value.trim_end_matches(' ');
    let mut display = replacement_text(Some(trimmed));
    if trimmed.len() != value.len() {
        display.pop();
        for _ in trimmed.len()..value.len() {
            display.push_str(r"\u0020");
        }
        display.push('"');
    }
    display
}

fn change_value(label: &str, value: &str, p: &Palette) -> gpui::Div {
    div()
        .flex()
        .flex_wrap()
        .items_baseline()
        .gap(px(6.))
        .child(div().text_color(c(p.text_muted)).child(label.to_owned()))
        .child(div().min_w_0().font_family(ui::MONO_FONT).whitespace_normal().child(display_text(value)))
}

fn cell_location(preview: &Preview, row: usize, column: usize) -> String {
    let column = preview.columns.get(column).map_or_else(String::new, |name| display_text(name));
    tf("Row {} · {}", &[&(row + 1), &column])
}

fn editable(cell: &Cell) -> bool {
    match cell {
        Cell::Null => true,
        Cell::Text { value, complete: true } => complete_edit_text(value),
        _ => false,
    }
}

fn complete_edit_text(value: &str) -> bool {
    value.len() <= 1024 && !value.contains('\0')
}

fn deletable(preview: &Preview, row: &[Cell]) -> bool {
    preview.hidden_columns == 0 && !row.is_empty() && row.len() == preview.columns.len() && row.iter().all(editable)
}

fn short_preview(value: &str) -> String {
    let mut chars = value.chars();
    let mut display = display_text(&chars.by_ref().take(56).collect::<String>());
    if chars.next().is_some() {
        display.push('…');
    }
    display
}
