use std::borrow::Cow;
use std::ops::Range;
use std::sync::Arc;

use database::CompletionRelation;
use ext_manifest::limits::UI_TEXT_LEN;
use ext_ui::{CodeSuggestion, code_completion::CompletionState as ExtensionCompletion};
use gpui::{Context, FocusHandle, Subscription, Window};

use super::TextField;
use crate::database_sql_completion::{PostgresCompletion, SqliteCompletion, Suggestion};

pub(super) use ext_ui::code_completion::Completion;

#[derive(Default)]
pub(super) struct CompletionState {
    extension: ExtensionCompletion,
    native_sql: Option<NativeSqlCompletion>,
    native_blur: Option<Subscription>,
    native_revision: u64,
}

enum NativeMatcher {
    Sqlite { catalog: Arc<[CompletionRelation]>, matcher: SqliteCompletion },
    Postgres(Arc<PostgresCompletion>),
}

impl NativeMatcher {
    fn suggestions(&self, text: &str, caret: usize, explicit: bool) -> Vec<Suggestion> {
        match self {
            Self::Sqlite { matcher, .. } => matcher.suggestions(text, caret, explicit),
            Self::Postgres(matcher) => matcher.suggestions(text, caret, explicit),
        }
    }
}

struct NativeSqlCompletion {
    matcher: NativeMatcher,
    explicit: Option<bool>,
    popup: Option<NativeSqlPopup>,
}

struct NativeSqlPopup {
    caret: usize,
    token: Range<usize>,
    items: Vec<CodeSuggestion>,
    selected: usize,
    navigated: bool,
}

impl CompletionState {
    pub(super) fn items(&self) -> &[CodeSuggestion] {
        self.extension.items()
    }

    pub(super) fn set_items(&mut self, items: &[CodeSuggestion]) {
        self.extension.set_items(items);
    }

    pub(super) fn is_sql_workspace(&self) -> bool {
        self.native_sql.is_some() || self.extension.is_sql_workspace()
    }

    pub(super) fn native_popup_revision(&self) -> Option<u64> {
        self.native_sql.as_ref()?.popup.as_ref()?;
        Some(self.native_revision)
    }

    pub(super) fn native_explicit_empty(&self) -> bool {
        self.native_sql.as_ref().is_some_and(|state| state.explicit == Some(true) && state.popup.is_none())
    }

    pub(super) fn native_selection_announcement(&self) -> Option<&str> {
        let popup = self.native_sql.as_ref()?.popup.as_ref()?;
        popup.navigated.then(|| popup.items[popup.selected].label.as_str())
    }

    pub(super) fn observe_native_focus(&mut self, focus: &FocusHandle, window: &mut Window, cx: &mut Context<TextField>) {
        if self.native_sql.is_some() && self.native_blur.is_none() {
            self.native_blur = Some(cx.on_blur(focus, window, |field, _, cx| {
                if field.completion.dismiss_native() {
                    cx.notify();
                }
            }));
        }
    }

    pub(super) fn set_sqlite_catalog(&mut self, catalog: Option<Arc<[CompletionRelation]>>, text: &str, caret: usize) -> bool {
        let current = match self.native_sql.as_ref().map(|state| &state.matcher) {
            Some(NativeMatcher::Sqlite { catalog, .. }) => Some(catalog),
            _ => None,
        };
        match (current, catalog.as_ref()) {
            (Some(old), Some(new)) if Arc::ptr_eq(old, new) => return false,
            (None, None) => return false,
            _ => {}
        }
        if let Some(catalog) = catalog {
            let matcher = SqliteCompletion::new(&catalog);
            self.set_native(NativeMatcher::Sqlite { catalog, matcher }, text, caret);
        } else {
            self.native_sql = None;
            self.native_blur = None;
        }
        true
    }

    pub(super) fn set_postgres_matcher(&mut self, matcher: Arc<PostgresCompletion>, text: &str, caret: usize) {
        if let Some(NativeMatcher::Postgres(current)) = self.native_sql.as_ref().map(|state| &state.matcher)
            && Arc::ptr_eq(current, &matcher)
        {
            return;
        }
        self.set_native(NativeMatcher::Postgres(matcher), text, caret);
    }

    fn set_native(&mut self, matcher: NativeMatcher, text: &str, caret: usize) {
        if let Some(state) = &mut self.native_sql {
            state.matcher = matcher;
            state.update(text, caret);
            self.native_revision = self.native_revision.wrapping_add(1);
        } else {
            self.extension.dismiss();
            self.native_sql = Some(NativeSqlCompletion { matcher, explicit: None, popup: None });
        }
    }

    pub(super) fn request(&mut self, text: &str, caret: usize, explicit: bool) {
        if let Some(state) = &mut self.native_sql {
            state.explicit = Some(explicit);
            state.update(text, caret);
            self.native_revision = self.native_revision.wrapping_add(1);
        } else if explicit {
            self.extension.show();
        } else {
            self.extension.refresh();
        }
    }

    pub(super) fn dismiss(&mut self) {
        self.extension.dismiss();
        self.dismiss_native();
    }

    pub(super) fn dismiss_native(&mut self) -> bool {
        let Some(state) = &mut self.native_sql else { return false };
        state.popup = None;
        state.explicit.take().is_some()
    }

    pub(super) fn move_selection(&mut self, down: bool, len: usize) {
        if let Some(state) = &mut self.native_sql {
            if let Some(popup) = &mut state.popup {
                let len = popup.items.len();
                popup.selected = if down { (popup.selected + 1) % len } else { (popup.selected + len - 1) % len };
                popup.navigated = true;
            }
        } else {
            self.extension.move_selection(down, len);
        }
    }

    pub(super) fn current(&self, text: &str, caret: usize) -> Option<Completion<'_>> {
        let Some(state) = &self.native_sql else { return self.extension.current(text, caret) };
        let popup = state.popup.as_ref().filter(|popup| popup.caret == caret)?;
        Some(Completion { token: popup.token.clone(), items: popup.items.iter().map(Cow::Borrowed).collect(), selected: popup.selected })
    }
}

impl NativeSqlCompletion {
    fn update(&mut self, text: &str, caret: usize) {
        self.popup = self.explicit.and_then(|explicit| self.suggestions(text, caret, explicit));
    }

    fn suggestions(&self, text: &str, caret: usize, explicit: bool) -> Option<NativeSqlPopup> {
        let suggestions = self.matcher.suggestions(text, caret, explicit);
        let first = suggestions.first()?;
        let token = first.start..first.end;
        let removed = text.get(token.clone())?.chars().count();
        let remaining = UI_TEXT_LEN.checked_sub(text.chars().count() - removed)?;
        let items: Vec<_> = suggestions
            .into_iter()
            .filter(|item| item.start == token.start && item.end == token.end && item.insertion.chars().count() <= remaining)
            .map(|item| CodeSuggestion { label: item.label, insert_text: item.insertion })
            .collect();
        (!items.is_empty()).then_some(NativeSqlPopup { caret, token, items, selected: 0, navigated: false })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog(columns: &[&str]) -> Arc<[CompletionRelation]> {
        Arc::from([CompletionRelation { name: "orders".into(), columns: columns.iter().map(|column| (*column).to_owned()).collect() }])
    }

    #[test]
    fn native_popup_keeps_its_exact_text_range_and_refreshes_on_catalog_change() {
        let sql = "SELECT o.am_old FROM orders o";
        let caret = "SELECT o.am".len();
        let mut state = CompletionState::default();
        let initial = catalog(&["amount", "amortized"]);
        assert!(state.set_sqlite_catalog(Some(initial.clone()), sql, caret));
        assert!(state.is_sql_workspace());
        assert!(state.current(sql, caret).is_none());
        state.request(sql, caret, false);
        let popup = state.current(sql, caret).unwrap();
        assert_eq!(&sql[popup.token], "am_old");
        assert_eq!(popup.items.len(), 2);
        state.move_selection(true, 2);
        assert_eq!(state.current(sql, caret).unwrap().selected, 1);
        assert!(!state.set_sqlite_catalog(Some(initial), sql, caret));
        assert_eq!(state.current(sql, caret).unwrap().selected, 1);
        assert!(state.current(sql, caret - 1).is_none());

        assert!(state.set_sqlite_catalog(Some(catalog(&["amended"])), sql, caret));
        let popup = state.current(sql, caret).unwrap();
        assert_eq!(popup.items[0].insert_text, "\"amended\"");
        assert_eq!(popup.selected, 0);
        state.dismiss();
        assert!(state.current(sql, caret).is_none());
        assert!(state.set_sqlite_catalog(None, sql, caret));
        assert!(!state.is_sql_workspace());
    }

    #[test]
    fn native_empty_feedback_requires_an_explicit_request() {
        let sql = "SELECT o.zzzz FROM orders o";
        let caret = "SELECT o.zzzz".len();
        let mut state = CompletionState::default();
        state.set_sqlite_catalog(Some(catalog(&["amount"])), sql, caret);
        assert!(!state.native_explicit_empty());
        state.request(sql, caret, false);
        assert!(!state.native_explicit_empty());
        state.request(sql, caret, true);
        assert!(state.native_explicit_empty());
        assert!(state.current(sql, caret).is_none());
        state.dismiss();
        assert!(!state.native_explicit_empty());
        state.request(sql, caret, true);
        state.set_sqlite_catalog(Some(catalog(&["zzzz"])), sql, caret);
        assert!(!state.native_explicit_empty());
        assert_eq!(state.current(sql, caret).unwrap().items.len(), 1);
    }
}
