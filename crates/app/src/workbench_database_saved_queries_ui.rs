//! Named, connection-scoped SQL drafts for the native Database Manager.

use std::io;

use super::{
    saved_queries_store::{SavedQuery, Scope, Store},
    *,
};
use crate::picker::InputKind;

const MAX_DRAFT_BYTES: usize = 128 * 1024;

impl SavedQueryOwner {
    fn file_is_current(&self) -> bool {
        match self {
            Self::Local { path, identity, .. } => SqliteFileIdentity::read(path).is_ok_and(|actual| actual == *identity),
            Self::Remote { .. } => true,
        }
    }
}

#[derive(Clone, Copy)]
enum Action {
    Save,
    Open,
    Rename,
    Replace,
    Remove,
}

impl Action {
    fn label(self) -> &'static str {
        match self {
            Self::Save => t("Save SQL draft…"),
            Self::Open => t("Open saved query…"),
            Self::Rename => t("Rename saved query…"),
            Self::Replace => t("Update saved query from draft…"),
            Self::Remove => t("Remove saved query…"),
        }
    }

    fn picker_title(self) -> &'static str {
        match self {
            Self::Save => t("Name saved query"),
            Self::Open => t("Choose a saved query to open"),
            Self::Rename => t("Choose a saved query to rename"),
            Self::Replace => t("Choose a saved query to update"),
            Self::Remove => t("Choose a saved query to remove"),
        }
    }
}

impl DatabasePage {
    pub(super) fn show_saved_queries(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.saved_query_picker_open()
            || self.saved_query_notice.is_some_and(|text| [t("Loading saved queries…"), t("Updating saved queries…")].contains(&text))
        {
            return;
        }
        let Some(owner) = self.saved_query_owner(cx) else { return };
        self.saved_query_task(
            owner,
            t("Loading saved queries…"),
            |store, scope| store.list(scope),
            |page, owner, records, window, cx| page.saved_query_menu(owner, records, window, cx),
            window,
            cx,
        );
    }

    fn saved_query_menu(&mut self, owner: SavedQueryOwner, records: Vec<SavedQuery>, window: &mut Window, cx: &mut Context<Self>) {
        let can_save = self.saved_query_draft(cx).is_some_and(valid_draft);
        let mut actions = Vec::with_capacity(4);
        if can_save {
            actions.push(Action::Save);
        }
        if !records.is_empty() {
            if self.can_open_saved_query() {
                actions.push(Action::Open);
            }
            actions.push(Action::Rename);
            if can_save {
                actions.push(Action::Replace);
            }
            actions.push(Action::Remove);
        }
        if actions.is_empty() {
            self.saved_query_notice = Some(t("No saved queries for this database."));
            cx.notify();
            return;
        }
        let items = actions.iter().map(|action| item(action.label(), None)).collect();
        let picker = list_picker(t("Saved queries"), items, cx);
        let mut records = Some(records);
        self.install_saved_query_picker(
            picker,
            move |page, _, pick, window, cx| {
                let Pick::Item { source: 0, index } = pick else { return };
                let Some(&action) = actions.get(index) else { return };
                if !page.finish_saved_query_pick(&owner, window, cx) {
                    return;
                }
                if matches!(action, Action::Save) {
                    if let Some(draft) = page.saved_query_draft(cx).filter(|draft| valid_draft(draft)).map(str::to_owned) {
                        page.prompt_saved_query_name(owner.clone(), NameIntent::Create(draft), window, cx);
                    }
                } else if let Some(records) = records.take() {
                    page.choose_saved_query(owner.clone(), action, records, window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn choose_saved_query(&mut self, owner: SavedQueryOwner, action: Action, records: Vec<SavedQuery>, window: &mut Window, cx: &mut Context<Self>) {
        let items = records.iter().map(|saved| item(&saved.name, Some(history::history_label(&saved.sql)))).collect();
        let picker = list_picker(action.picker_title(), items, cx);
        self.install_saved_query_picker(
            picker,
            move |page, _, pick, window, cx| {
                let Pick::Item { source: 0, index } = pick else { return };
                let Some(saved) = records.get(index) else { return };
                if !page.finish_saved_query_pick(&owner, window, cx) {
                    return;
                }
                match action {
                    Action::Open if page.can_open_saved_query() => page.load_saved_query(owner.clone(), saved.clone(), window, cx),
                    Action::Rename => page.prompt_saved_query_name(owner.clone(), NameIntent::Rename(saved.clone()), window, cx),
                    Action::Replace => page.confirm_saved_query_update(owner.clone(), saved.clone(), window, cx),
                    Action::Remove => page.confirm_saved_query_removal(owner.clone(), saved.clone(), window, cx),
                    _ => {}
                }
            },
            window,
            cx,
        );
    }

    fn load_saved_query(&mut self, owner: SavedQueryOwner, expected: SavedQuery, window: &mut Window, cx: &mut Context<Self>) {
        self.saved_query_task(
            owner,
            t("Loading saved queries…"),
            move |store, scope| store.list(scope)?.into_iter().find(|record| record == &expected).ok_or_else(|| io::Error::from(io::ErrorKind::NotFound)),
            |page, owner, saved, window, cx| page.open_saved_query_draft(&owner, &saved.sql, window, cx),
            window,
            cx,
        );
    }

    fn prompt_saved_query_name(&mut self, owner: SavedQueryOwner, intent: NameIntent, window: &mut Window, cx: &mut Context<Self>) {
        let (title, verb, initial) = match &intent {
            NameIntent::Create(_) => (t("Name saved query"), t("Save query"), ""),
            NameIntent::Rename(saved) => (t("Rename saved query"), t("Rename query"), saved.name.as_str()),
        };
        let picker = cx.new(|cx| {
            Picker::new(vec![Source::Input { verb, kind: InputKind::Name }], title, initial, None, cx)
                .with_message(t("Enter a unique name of up to 80 characters."))
        });
        let mut intent = Some(intent);
        self.install_saved_query_picker(
            picker,
            move |page, picker, pick, window, cx| {
                if pick != Pick::Input {
                    return;
                }
                let name = picker.read(cx).query().trim().to_owned();
                if !page.finish_saved_query_pick(&owner, window, cx) {
                    return;
                }
                let Some(intent) = intent.take() else { return };
                match &intent {
                    NameIntent::Create(draft) if page.saved_query_draft(cx) != Some(draft.as_str()) => {
                        page.saved_query_notice = Some(t("The SQL draft changed. Open Saved queries again."));
                        cx.notify();
                        return;
                    }
                    NameIntent::Rename(saved) if saved.name == name => return,
                    _ => {}
                }
                page.saved_query_task(
                    owner.clone(),
                    t("Updating saved queries…"),
                    move |store, scope| match intent {
                        NameIntent::Create(draft) => store.create(scope, &name, &draft).map(|_| t("Saved SQL query.")),
                        NameIntent::Rename(saved) => store.rename(scope, &saved, &name).map(|_| t("Renamed saved query.")),
                    },
                    |page, _, message, _, cx| {
                        page.saved_query_notice = Some(message);
                        cx.notify();
                    },
                    window,
                    cx,
                );
            },
            window,
            cx,
        );
    }

    fn confirm_saved_query_removal(&mut self, owner: SavedQueryOwner, saved: SavedQuery, window: &mut Window, cx: &mut Context<Self>) {
        let items = vec![item(t("Cancel"), None), item(t("Remove saved query"), None)];
        let picker =
            cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Remove saved query?"), "", None, cx).with_message(saved.name.clone()));
        let mut saved = Some(saved);
        self.install_saved_query_picker(
            picker,
            move |page, _, pick, window, cx| {
                let current = page.finish_saved_query_pick(&owner, window, cx);
                if !current || !matches!(pick, Pick::Item { source: 0, index: 1 }) {
                    return;
                }
                let Some(saved) = saved.take() else { return };
                page.saved_query_task(
                    owner.clone(),
                    t("Updating saved queries…"),
                    move |store, scope| store.remove(scope, &saved),
                    |page, _, _, _, cx| {
                        page.saved_query_notice = Some(t("Removed saved query."));
                        cx.notify();
                    },
                    window,
                    cx,
                );
            },
            window,
            cx,
        );
    }

    fn confirm_saved_query_update(&mut self, owner: SavedQueryOwner, saved: SavedQuery, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = self.saved_query_draft(cx).filter(|draft| valid_draft(draft)).map(str::to_owned) else { return };
        let items = vec![item(t("Cancel"), None), item(t("Update saved query"), None)];
        let picker = cx.new(|cx| {
            Picker::new(vec![Source::List { prefix: "", items }], t("Replace the saved SQL with this draft?"), "", None, cx).with_message(saved.name.clone())
        });
        self.install_saved_query_picker(
            picker,
            move |page, _, pick, window, cx| {
                if !page.finish_saved_query_pick(&owner, window, cx) || !matches!(pick, Pick::Item { source: 0, index: 1 }) {
                    return;
                }
                if page.saved_query_draft(cx) != Some(draft.as_str()) {
                    page.saved_query_notice = Some(t("The SQL draft changed. Open Saved queries again."));
                    cx.notify();
                    return;
                }
                let sql = draft.clone();
                let expected = saved.clone();
                page.saved_query_task(
                    owner.clone(),
                    t("Updating saved queries…"),
                    move |store, scope| store.replace(scope, &expected, &sql),
                    |page, _, _, _, cx| {
                        page.saved_query_notice = Some(t("Updated saved query."));
                        cx.notify();
                    },
                    window,
                    cx,
                );
            },
            window,
            cx,
        );
    }

    fn finish_saved_query_pick(&mut self, owner: &SavedQueryOwner, window: &mut Window, cx: &mut Context<Self>) -> bool {
        self.dismiss_saved_query_picker(window, cx);
        if self.saved_query_owner(cx).as_ref() != Some(owner) {
            return false;
        }
        if !owner.file_is_current() {
            self.saved_query_notice = Some(t("The SQLite file changed. Open it again."));
            cx.notify();
            return false;
        }
        true
    }

    fn saved_query_task<T: Send + 'static>(
        &mut self,
        owner: SavedQueryOwner,
        pending: &'static str,
        work: impl FnOnce(&Store, &Scope) -> io::Result<T> + Send + 'static,
        finish: impl FnOnce(&mut Self, SavedQueryOwner, T, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.saved_query_notice = Some(pending);
        self.saved_query_generation = self.saved_query_generation.wrapping_add(1);
        let generation = self.saved_query_generation;
        let source = owner.clone();
        let task = cx.background_spawn(async move {
            if !source.file_is_current() {
                return Err(SavedQueryError::FileChanged);
            }
            let result = source.scope().and_then(|scope| work(&Store::open_default()?, &scope));
            if source.file_is_current() { result.map_err(|error| SavedQueryError::Store(error.kind())) } else { Err(SavedQueryError::FileChanged) }
        });
        cx.spawn_in(window, async move |page, cx| {
            let result = task.await;
            page.update_in(cx, |page, window, cx| {
                if page.saved_query_generation != generation {
                    return;
                }
                if page.saved_query_notice == Some(pending) {
                    page.saved_query_notice = None;
                }
                if page.saved_query_owner(cx).as_ref() == Some(&owner) && !page.saved_query_picker_open() {
                    let result = if owner.file_is_current() { result } else { Err(SavedQueryError::FileChanged) };
                    match result {
                        Ok(value) => finish(page, owner, value, window, cx),
                        Err(SavedQueryError::FileChanged) => page.saved_query_notice = Some(t("The SQLite file changed. Open it again.")),
                        Err(SavedQueryError::Store(kind)) => page.saved_query_notice = Some(error_message(kind)),
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}

enum NameIntent {
    Create(String),
    Rename(SavedQuery),
}

enum SavedQueryError {
    FileChanged,
    Store(io::ErrorKind),
}

fn valid_draft(sql: &str) -> bool {
    sql.len() <= MAX_DRAFT_BYTES && !sql.contains('\0') && !sql.trim().is_empty()
}

fn error_message(kind: io::ErrorKind) -> &'static str {
    match kind {
        io::ErrorKind::AlreadyExists => t("A saved query with this name already exists."),
        io::ErrorKind::NotFound => t("The saved query changed or was removed. Open Saved queries again."),
        io::ErrorKind::InvalidInput => t("Enter a valid query name and a nonblank SQL draft."),
        io::ErrorKind::WouldBlock => t("Saved queries are being updated. Try again."),
        _ => t("Could not access saved queries for this database."),
    }
}

fn item(label: &str, detail: Option<String>) -> PickItem {
    PickItem { label: label.to_owned().into(), detail: detail.map(Into::into), keys: None }
}

fn list_picker(title: &str, items: Vec<PickItem>, cx: &mut Context<DatabasePage>) -> Entity<Picker> {
    cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], title, "", None, cx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn saved_query_picker_rejects_replaced_sqlite_file(cx: &mut gpui::TestAppContext) {
        let directory = crate::qa_workbench_tests::fresh("native-saved-query-replaced-file");
        let path = directory.join("library.sqlite3");
        let replacement = directory.join("replacement.sqlite3");
        for database in [&path, &replacement] {
            rusqlite::Connection::open(database).unwrap().execute("CREATE TABLE items (id INTEGER PRIMARY KEY)", []).unwrap();
        }
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(1280.), px(800.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
            Some(Page::Database(page)) => page,
            _ => panic!("Database Manager did not open"),
        });
        page.update_in(cx, |page, window, cx| page.load(path.clone(), window, cx));
        cx.run_until_parked();

        let entry: SavedQuery = serde_json::from_value(serde_json::json!({
            "id": "b9c8e30d644676ffdaed819d853d01af",
            "name": "Recent items",
            "sql": "SELECT id FROM items",
            "revision": 1
        }))
        .unwrap();
        let owner = page.update_in(cx, |page, window, cx| {
            page.active_sql().unwrap().update(cx, |field, cx| field.set_text("SELECT 42", cx));
            let owner = page.saved_query_owner(cx).unwrap();
            page.choose_saved_query(owner.clone(), Action::Open, vec![entry], window, cx);
            owner
        });
        cx.run_until_parked();
        assert!(page.read_with(cx, |page, _| page.inline_picker.is_some()));

        std::fs::rename(&path, directory.join("original.sqlite3")).unwrap();
        std::fs::rename(&replacement, &path).unwrap();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let assert_rejected = |cx: &mut gpui::VisualTestContext| {
            assert!(page.read_with(cx, |page, cx| {
                page.inline_picker.is_none()
                    && page.saved_query_notice == Some(t("The SQLite file changed. Open it again."))
                    && page.active_sql().unwrap().read(cx).text() == "SELECT 42"
            }));
        };
        assert_rejected(cx);

        // Starting again while the old catalog is active also rejects the replacement in the worker.
        page.update_in(cx, |page, window, cx| page.show_saved_queries(window, cx));
        cx.run_until_parked();
        assert_rejected(cx);

        page.update_in(cx, |page, window, cx| page.load(path, window, cx));
        cx.run_until_parked();
        page.read_with(cx, |page, cx| {
            let reopened = page.saved_query_owner(cx).unwrap();
            assert!(!owner.file_is_current());
            assert!(reopened.file_is_current());
            assert!(reopened.scope().unwrap() == owner.scope().unwrap());
        });
    }

    #[gpui::test]
    fn saved_query_menu_protects_changed_drafts_and_defaults_to_cancel_on_removal(cx: &mut gpui::TestAppContext) {
        let path = crate::qa_workbench_tests::fresh("native-saved-query-menu").join("library.sqlite3");
        rusqlite::Connection::open(&path).unwrap().execute("CREATE TABLE items (id INTEGER PRIMARY KEY)", []).unwrap();
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(1280.), px(800.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
            Some(Page::Database(page)) => page,
            _ => panic!("Database Manager did not open"),
        });
        page.update_in(cx, |page, window, cx| page.load(path, window, cx));
        cx.run_until_parked();
        let entry: SavedQuery = serde_json::from_value(serde_json::json!({
            "id": "b9c8e30d644676ffdaed819d853d01af",
            "name": "Recent items",
            "sql": "SELECT id FROM items",
            "revision": 1
        }))
        .unwrap();
        let menu = |cx: &mut gpui::VisualTestContext, draft: &str| {
            page.update_in(cx, |page, window, cx| {
                page.active_sql().unwrap().update(cx, |field, cx| field.set_text(draft, cx));
                page.saved_query_notice = None;
                let owner = page.saved_query_owner(cx).unwrap();
                page.saved_query_menu(owner, vec![entry.clone()], window, cx);
            });
            cx.run_until_parked();
        };
        let keys = |cx: &mut gpui::VisualTestContext, keys: &str| {
            cx.simulate_keystrokes(keys);
            cx.run_until_parked();
        };

        menu(cx, "SELECT 'İstanbul';");
        keys(cx, "enter");
        page.update_in(cx, |page, _, cx| {
            page.active_sql().unwrap().update(cx, |field, cx| field.set_text("SELECT 999", cx));
        });
        cx.simulate_input("Example");
        keys(cx, "enter");
        assert!(page.read_with(cx, |page, cx| {
            page.inline_picker.is_none()
                && page.saved_query_notice == Some(t("The SQL draft changed. Open Saved queries again."))
                && page.active_sql().unwrap().read(cx).text() == "SELECT 999"
                && !page.busy
        }));

        menu(cx, "");
        keys(cx, "down down enter");
        keys(cx, "enter");
        assert!(page.read_with(cx, |page, _| page.inline_picker.is_some()));
        keys(cx, "enter");
        assert!(page.read_with(cx, |page, cx| {
            page.inline_picker.is_none() && page.saved_query_notice.is_none() && page.active_sql().unwrap().read(cx).text().is_empty() && !page.busy
        }));
    }
}
