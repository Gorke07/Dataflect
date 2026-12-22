//! Keyboard commands of the Database Manager: cancel running work, refresh, search and filter rows, and copy rows.
//!
//! Each handler propagates when its command does not apply, so the same keys keep their meaning elsewhere: Escape still
//! clears a row selection or closes an inspector, and Cmd+Shift+F still opens Find in Files outside a data tab.

use super::copy_rows::{self, Format};
use super::postgres::postgres_browse::BrowseKey;
use super::*;

gpui::actions!(
    database,
    [
        CancelDatabaseWork,
        RefreshDatabaseData,
        RefreshDatabaseSchema,
        SearchDatabaseRows,
        FilterDatabaseRows,
        ClearDatabaseFilters,
        CopyDatabaseRows,
        CopyDatabaseRowsAs,
    ]
);

/// Handle the Database Manager's keyboard commands anywhere inside its page.
pub(super) fn bind(element: gpui::Stateful<gpui::Div>, cx: &mut Context<DatabasePage>) -> gpui::Stateful<gpui::Div> {
    let browse = |key: BrowseKey| {
        move |page: &mut DatabasePage, window: &mut Window, cx: &mut Context<DatabasePage>| {
            if !page.browse_from_keyboard(key, window, cx) {
                cx.propagate();
            }
        }
    };
    let refresh = browse(BrowseKey::Refresh);
    let search = browse(BrowseKey::Search);
    let filter = browse(BrowseKey::Filter);
    let clear = browse(BrowseKey::ClearFilters);
    element
        .on_action(cx.listener(|page, _: &CancelDatabaseWork, window, cx| {
            if !page.cancel_running_work(window, cx) {
                cx.propagate();
            }
        }))
        .on_action(cx.listener(move |page, _: &RefreshDatabaseData, window, cx| refresh(page, window, cx)))
        .on_action(cx.listener(|page, _: &RefreshDatabaseSchema, window, cx| {
            if page.can_refresh_database_schema(cx) {
                page.refresh_database_schema(window, cx);
            } else {
                cx.propagate();
            }
        }))
        .on_action(cx.listener(move |page, _: &SearchDatabaseRows, window, cx| search(page, window, cx)))
        .on_action(cx.listener(move |page, _: &FilterDatabaseRows, window, cx| filter(page, window, cx)))
        .on_action(cx.listener(move |page, _: &ClearDatabaseFilters, window, cx| clear(page, window, cx)))
        .on_action(cx.listener(|page, _: &CopyDatabaseRows, _, cx| {
            if !page.copy_grid_rows(Format::Tsv, cx) {
                cx.propagate();
            }
        }))
        .on_action(cx.listener(|page, _: &CopyDatabaseRowsAs, window, cx| {
            if !page.pick_copy_format(window, cx) {
                cx.propagate();
            }
        }))
}

impl DatabasePage {
    /// Cancel the query, export, import or other cancellable work that is running. Returns false when nothing is.
    pub(super) fn cancel_running_work(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.postgres.running_sql() {
            if !self.postgres.can_cancel() {
                return false;
            }
            self.cancel_postgres_query(cx);
            return true;
        }
        if self.postgres.running() && self.postgres.can_cancel() {
            // The connection button turns into Cancel database operation while server work runs.
            self.open_postgres_probe(window, cx);
            return true;
        }
        if self.active_cancellation().is_some_and(|token| !token.is_cancelled()) {
            self.cancel_operation(cx);
            return true;
        }
        false
    }

    /// The rows a copy command takes from the grid of the active tab.
    fn copy_scope(&self) -> Option<copy_rows::Scope<'_>> {
        if self.postgres.connected() {
            return self.postgres_copy_scope();
        }
        let tab = self.tabs.active()?;
        let output = tab.state.displayed_output()?;
        let preview = &output.snapshot.preview;
        let relation = match &tab.kind {
            TabKind::Data(relation) if tab.state.shown_plan().is_none() => Some((None, relation.name.clone())),
            _ => None,
        };
        let cursor = output.cell.map_or(0, |cell| cell.row);
        Some(copy_rows::Scope {
            preview,
            exact: Some(&output.snapshot),
            columns: tab.state.visible_columns(output),
            rows: copy_rows::chosen_rows(output.row_selection.rows(), cursor, preview.rows.len()),
            dialect: database::SqlDialect::Sqlite,
            relation,
            sql_insert: true,
        })
    }

    /// Copy the selected rows (or the row at the cursor) of the active grid. Returns false when there is nothing to copy.
    pub(super) fn copy_grid_rows(&mut self, format: Format, cx: &mut Context<Self>) -> bool {
        let Some(scope) = self.copy_scope().filter(|scope| !scope.rows.is_empty() && !scope.columns.is_empty() && scope.formats().contains(&format)) else {
            return false;
        };
        let message = match scope.copy(format) {
            Ok(copied) => {
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(copied.text));
                let message = tn("Copied {} row as {}.", "Copied {} rows as {}.", copied.rows, &[&format.label()]);
                if copied.clipped > 0 { format!("{message} {}", copy_rows::clipped_note(copied.clipped)) } else { message }
            }
            Err(incomplete) => copy_rows::incomplete_note(incomplete),
        };
        if self.postgres.connected() {
            self.postgres.show_rows_copied(message);
        } else {
            self.error = None;
            self.info = Some(message);
        }
        cx.notify();
        true
    }

    /// Offer every copy format for the selected rows. Returns false when the active grid has no rows to copy.
    fn pick_copy_format(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some((count, formats)) = self.copy_scope().map(|scope| (scope.rows.len(), scope.formats())).filter(|(count, _)| *count > 0) else { return false };
        let return_focus = window.focused(cx);
        let items = formats.iter().map(|format| postgres::pick_item(format.label(), None)).collect();
        let title = tn("Copy {} row as…", "Copy {} rows as…", count, &[]);
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], &title, "", None, cx));
        self.set_postgres_picker_with_focus(
            picker,
            return_focus.clone(),
            move |page, _, pick, window, cx| {
                let Pick::Item { source: 0, index } = pick else { return };
                page.dismiss_postgres_picker(window, cx);
                if let Some(format) = formats.get(index) {
                    page.copy_grid_rows(*format, cx);
                }
                if let Some(focus) = &return_focus {
                    window.focus(focus);
                }
                cx.notify();
            },
            window,
            cx,
        );
        true
    }
}

#[cfg(test)]
#[path = "workbench_database_keys_tests.rs"]
mod tests;
