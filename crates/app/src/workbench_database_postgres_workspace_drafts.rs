//! Capture exact SQL text and rebuild new editors for a reconnected profile.

use super::*;
use crate::workbench::database_glue::drafts::{Draft, Drafts, MAX_BYTES};

impl Session {
    pub(in super::super) fn capture_sql_drafts(&self, cx: &App) -> Option<Drafts> {
        let mut tabs = std::iter::once(&self.sql)
            .chain(&self.parked_sql)
            .filter_map(|editor| {
                let text = editor.field.read(cx).text();
                (!text.trim().is_empty()).then_some((editor, text))
            })
            .collect::<Vec<_>>();
        if tabs.iter().try_fold(0usize, |size, (_, text)| size.checked_add(text.len()))? > MAX_BYTES {
            return None;
        }
        tabs.sort_unstable_by_key(|(editor, _)| editor.tab_id);
        let active = (self.sql_active() && !tabs.is_empty()).then(|| tabs.iter().position(|(editor, _)| editor.tab_id == self.sql.tab_id).unwrap_or(0));
        let tabs =
            tabs.into_iter().map(|(editor, text)| Draft { number: usize::try_from(editor.tab_number).unwrap_or(usize::MAX), text: text.to_owned() }).collect();
        Some(Drafts { tabs, active })
    }

    pub(in super::super) fn restore_sql_drafts(&mut self, drafts: Drafts, window: &mut Window, cx: &mut Context<DatabasePage>) {
        if drafts.tabs.is_empty() {
            return;
        }
        let active_index = drafts.active.unwrap_or(0).min(drafts.tabs.len() - 1);
        let mut editors = Vec::with_capacity(drafts.tabs.len());
        for (index, draft) in drafts.tabs.into_iter().enumerate() {
            let id = index as u64 + 1;
            let number = draft.number as u64;
            let editor = sql::Editor::new(id, number, self.completion.clone(), window, cx);
            editor.field.update(cx, |field, cx| field.set_text_at_end(&draft.text, cx));
            editors.push(editor);
        }
        self.next_document = editors.len() as u64 + 1;
        self.next_sql_number = editors.iter().map(|editor| editor.tab_number).max().unwrap_or(0).saturating_add(1);
        self.sql = editors.remove(active_index);
        self.parked_sql = editors;
        if drafts.active.is_some() {
            self.view = WorkspaceView::Sql;
            self.reveal_document(self.sql.tab_id);
        }
    }
}
