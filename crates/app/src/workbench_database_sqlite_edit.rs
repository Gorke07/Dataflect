//! Reviewed edit lifecycle for a local SQLite data tab.

use super::{
    sqlite_edit_ui::{Editor, Target},
    *,
};
use database::{EditError, RelationKind, ReviewedEdits};

struct EditSource {
    path: PathBuf,
    identity: SqliteFileIdentity,
    relation: Relation,
    request: BrowseRequest,
}

impl EditSource {
    fn verify(&self) -> Result<(), EditError> {
        if SqliteFileIdentity::read(&self.path).is_ok_and(|actual| actual == self.identity) { Ok(()) } else { Err(EditError::ChangedFile) }
    }

    fn refresh(&self) -> Result<InspectablePreview, EditError> {
        self.verify()?;
        let preview = database::sqlite_inspectable_relation_page(&self.path, &self.relation, &self.request);
        self.verify()?;
        preview.map_err(|_| EditError::Unavailable)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Operation {
    Checking,
    Reviewing,
    Applying,
    Reloading,
}

impl Operation {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Checking => t("Checking table editing requirements…"),
            Self::Reviewing => t("Preparing change review…"),
            Self::Applying => t("Applying reviewed edits…"),
            Self::Reloading => t("Reloading table data…"),
        }
    }
}

impl DatabasePage {
    pub(super) fn sqlite_edit_target(&self) -> Option<Target> {
        let tab = self.tabs.active()?;
        let target = Target { tab: tab.id, revision: tab.state.output.as_ref()?.revision, catalog_revision: self.catalog_revision };
        self.sqlite_edit_tab(target).map(|_| target)
    }

    fn sqlite_edit_tab(&self, target: Target) -> Option<&tabs::DatabaseTab<TabState>> {
        if self.catalog_revision != target.catalog_revision || self.postgres.connected() {
            return None;
        }
        self.tabs.get(target.tab).filter(|tab| {
            matches!(&tab.kind, TabKind::Data(relation) if relation.kind == RelationKind::Table)
                && !tab.state.structure.visible()
                && tab.state.output.as_ref().is_some_and(|out| out.revision == target.revision)
        })
    }

    pub(super) fn active_sqlite_edit(&self, target: Target) -> Option<(&Editor, &InspectablePreview)> {
        let tab = self.sqlite_edit_tab(target).filter(|_| self.tabs.active().is_some_and(|tab| tab.id == target.tab))?;
        Some((tab.state.edit.as_ref()?, &tab.state.output.as_ref()?.snapshot))
    }

    pub(super) fn active_sqlite_edit_mut(&mut self, target: Target) -> Option<&mut Editor> {
        self.active_sqlite_edit(target)?;
        self.tabs.get_mut(target.tab)?.state.edit.as_mut()
    }

    pub(super) fn sqlite_edit_tab_blocked(&self, id: u64) -> bool {
        self.sqlite_edit_work.is_some_and(|(target, _)| target.tab == id)
            || self.tabs.get(id).and_then(|tab| tab.state.edit.as_ref()).is_some_and(Editor::has_pending)
    }

    pub(super) fn sqlite_edit_navigation_blocked(&self) -> bool {
        self.sqlite_edit_work.is_some() || self.tabs.tabs().iter().any(|tab| tab.state.edit.as_ref().is_some_and(Editor::has_pending))
    }

    fn sqlite_edit_ready(&self, target: Target, cx: &App) -> bool {
        !self.busy
            && !self.choosing_file
            && !self.saved_query_picker_open()
            && cx.global::<Settings>().database_enabled
            && self.sqlite_edit_target() == Some(target)
    }

    fn sqlite_edit_source(&self, target: Target) -> Option<EditSource> {
        let tab = self.sqlite_edit_tab(target)?;
        let TabKind::Data(relation) = &tab.kind else { return None };
        let catalog = self.catalog.as_ref()?;
        Some(EditSource { path: catalog.path.clone(), identity: catalog.identity.clone(), relation: relation.clone(), request: tab.state.browse.clone() })
    }

    pub(super) fn begin_active_sqlite_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(target) = self.sqlite_edit_target() {
            self.begin_sqlite_edit(target, window, cx);
        }
    }

    pub(super) fn begin_sqlite_edit(&mut self, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sqlite_edit_ready(target, cx) || self.sqlite_edit_tab_blocked(target.tab) {
            return;
        }
        if let Some(editor) = self.active_sqlite_edit_mut(target).filter(|editor| editor.armed) {
            editor.armed = false;
            cx.notify();
            return;
        }
        let Some(source) = self.sqlite_edit_source(target) else { return };
        self.sqlite_edit_task(
            target,
            Operation::Checking,
            move || database::sqlite_edit_capabilities_from_identity(&source.path, &source.relation, &source.identity),
            move |page, outcome, window, cx| match outcome {
                Ok(capabilities) if page.sqlite_edit_ready(target, cx) => {
                    if let Some(tab) = page.tabs.get_mut(target.tab) {
                        tab.state.edit = Some(Editor::new(capabilities, cx));
                        window.focus(&page.grid_focus);
                    }
                }
                Ok(_) => {}
                Err(error) => page.report_sqlite_edit_error(target, &error),
            },
            window,
            cx,
        );
    }

    pub(super) fn review_sqlite_edits(&mut self, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sqlite_edit_ready(target, cx) {
            return;
        }
        let Some(source) = self.sqlite_edit_source(target) else { return };
        let Some(editor) = self
            .active_sqlite_edit_mut(target)
            .filter(|editor| editor.armed && !editor.drafts.is_empty() && editor.conflict.is_none() && !editor.outcome_unknown)
        else {
            return;
        };
        let drafts = editor.drafts.clone();
        editor.reviewed = None;
        self.sqlite_edit_task(
            target,
            Operation::Reviewing,
            move || database::sqlite_plan_edits_from_identity(&source.path, &source.relation, &drafts, &source.identity),
            move |page, outcome, _, cx| match outcome {
                Ok(reviewed) => {
                    if let Some(editor) = page.tabs.get_mut(target.tab).and_then(|tab| tab.state.edit.as_mut()) {
                        editor.install_review(reviewed, cx);
                    }
                }
                Err(error) => page.report_sqlite_edit_error(target, &error),
            },
            window,
            cx,
        );
    }

    pub(super) fn apply_sqlite_edits(&mut self, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sqlite_edit_ready(target, cx) {
            return;
        }
        let Some(source) = self.sqlite_edit_source(target) else { return };
        let Some(reviewed) =
            self.active_sqlite_edit_mut(target).filter(|editor| editor.armed && !editor.outcome_unknown).and_then(|editor| editor.reviewed.take())
        else {
            return;
        };
        self.sqlite_edit_task(
            target,
            Operation::Applying,
            move || {
                let applied = source.verify().and_then(|()| database::sqlite_apply_edits(&source.path, &reviewed));
                let conflict = if matches!(applied, Err(EditError::ChangedRow)) { reviewed.first_conflict() } else { Ok(None) };
                let refreshed = (applied.is_ok() || matches!(conflict, Ok(Some(_)))).then(|| source.refresh());
                (reviewed, applied, refreshed, conflict)
            },
            move |page, (reviewed, applied, refreshed, conflict), window, _| {
                page.finish_sqlite_apply(target, reviewed, applied, refreshed, conflict);
                if let Some(active) = page.sqlite_edit_target().filter(|active| active.tab == target.tab)
                    && let Some((editor, _)) = page.active_sqlite_edit(active)
                    && let Some(focus) = editor.conflict_focus()
                {
                    window.focus(focus);
                }
            },
            window,
            cx,
        );
    }

    fn finish_sqlite_apply(
        &mut self,
        target: Target,
        reviewed: ReviewedEdits,
        applied: Result<usize, EditError>,
        refreshed: Option<Result<InspectablePreview, EditError>>,
        conflict: Result<Option<database::EditConflict>, EditError>,
    ) {
        match applied {
            Ok(_) => {
                if let Some(editor) = self.tabs.get_mut(target.tab).and_then(|tab| tab.state.edit.as_mut()) {
                    editor.clear();
                }
                if let Some(Ok(snapshot)) = refreshed {
                    self.install_sqlite_edit_preview(target, snapshot);
                    self.info = Some(t("Reviewed edits applied.").into());
                } else {
                    if let Some(tab) = self.tabs.get_mut(target.tab) {
                        tab.state.output = None;
                        tab.state.edit = None;
                    }
                    self.info = Some(t("Reviewed edits applied. Reload the table to see the new values.").into());
                }
            }
            Err(EditError::ChangedRow) => match conflict {
                Ok(Some(conflict)) => {
                    if let Some(Ok(snapshot)) = refreshed {
                        self.install_sqlite_edit_preview(target, snapshot);
                    }
                    if let Some(editor) = self.tabs.get_mut(target.tab).and_then(|tab| tab.state.edit.as_mut()) {
                        editor.conflict = Some(conflict);
                        editor.conflict_page = 0;
                    }
                }
                Ok(None) => self.report_sqlite_edit_error(target, &EditError::ChangedRow),
                Err(error) => self.report_sqlite_edit_error(target, &error),
            },
            Err(EditError::OutcomeUnknown) => {
                if let Some(tab) = self.tabs.get_mut(target.tab)
                    && let Some(editor) = &mut tab.state.edit
                {
                    editor.armed = false;
                    editor.outcome_unknown = true;
                    editor.unknown_reloaded = false;
                    editor.unknown_snapshot = tab.state.output.as_ref().map(|output| output.snapshot.clone());
                    editor.reviewed = Some(reviewed);
                }
                self.report_sqlite_edit_error(target, &EditError::OutcomeUnknown);
            }
            Err(error) => self.report_sqlite_edit_error(target, &error),
        }
    }

    pub(super) fn reload_sqlite_after_unknown(&mut self, target: Target, window: &mut Window, cx: &mut Context<Self>) {
        if !self.sqlite_edit_ready(target, cx) || !self.active_sqlite_edit(target).is_some_and(|(editor, _)| editor.outcome_unknown) {
            return;
        }
        let Some(source) = self.sqlite_edit_source(target) else { return };
        self.sqlite_edit_task(
            target,
            Operation::Reloading,
            move || source.refresh(),
            move |page, outcome, _, _| match outcome {
                Ok(snapshot) => {
                    page.install_sqlite_edit_preview(target, snapshot);
                    if let Some(editor) = page.tabs.get_mut(target.tab).and_then(|tab| tab.state.edit.as_mut()) {
                        editor.unknown_reloaded = true;
                    }
                }
                Err(EditError::ChangedFile) => page.report_sqlite_edit_error(target, &EditError::ChangedFile),
                Err(_) => page.report_sqlite_edit_error(target, &EditError::OutcomeUnknown),
            },
            window,
            cx,
        );
    }

    fn install_sqlite_edit_preview(&mut self, target: Target, snapshot: InspectablePreview) {
        let Some(tab) = self.tabs.get_mut(target.tab) else { return };
        let TabKind::Data(relation) = &tab.kind else { return };
        let revision = self.next_result_revision;
        self.next_result_revision = self.next_result_revision.wrapping_add(1);
        tab.state.replace_output(Output::new(relation.name.clone(), snapshot, None, revision));
        tab.state.error = None;
    }

    fn report_sqlite_edit_error(&mut self, target: Target, error: &EditError) {
        let message = match error {
            EditError::Unavailable => t("Row editing is unavailable for this SQLite table or file."),
            EditError::ChangedSchema => t("The table definition changed. Discard the draft and refresh the table."),
            EditError::ChangedFile => t("The SQLite file changed. Open it again."),
            EditError::ChangedRow => t("A row changed during Apply. Review the staged changes again."),
            EditError::OutcomeUnknown => t("The database did not confirm the commit. Reload the table and verify the affected rows before editing again."),
            EditError::Unsafe(_) => t("This SQLite table has features that prevent reviewed row edits."),
            EditError::Invalid(_) | EditError::Sqlite(_) | EditError::Io(_) => {
                t("SQLite rejected these edits. Check the values, constraints, and file permissions.")
            }
        };
        if let Some(tab) = self.tabs.get_mut(target.tab) {
            tab.state.error = Some(message.into());
        }
    }

    fn sqlite_edit_task<T: Send + 'static>(
        &mut self,
        target: Target,
        operation: Operation,
        work: impl FnOnce() -> T + Send + 'static,
        finish: impl FnOnce(&mut Self, T, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.busy = true;
        self.sqlite_edit_work = Some((target, operation));
        self.error = None;
        self.info = None;
        if let Some(tab) = self.tabs.get_mut(target.tab) {
            tab.state.error = None;
        }
        let task = cx.background_spawn(async move { work() });
        cx.spawn_in(window, async move |page, cx| {
            let outcome = task.await;
            page.update_in(cx, |page, window, cx| {
                if page.sqlite_edit_work != Some((target, operation)) {
                    return;
                }
                page.sqlite_edit_work = None;
                page.busy = false;
                if page.sqlite_edit_tab(target).is_some() {
                    finish(page, outcome, window, cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn sqlite_conflict_resolution_preserves_other_drafts(cx: &mut gpui::TestAppContext) {
        use database::{EditValue, RowEdit};
        let _english = crate::i18n::LangGuard::set("en");
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("conflicts.sqlite");
        let other = rusqlite::Connection::open(&path).unwrap();
        other
            .execute_batch(
                "CREATE TABLE items(id INTEGER PRIMARY KEY, label TEXT);
            INSERT INTO items VALUES(1,'one'),(2,'two'),(3,'three');",
            )
            .unwrap();
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(1920.), px(1080.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
            Some(Page::Database(page)) => page,
            _ => panic!("database page"),
        });
        page.update_in(cx, |page, window, cx| page.load(path.clone(), window, cx));
        cx.run_until_parked();
        page.update_in(cx, |page, window, cx| page.open_relation(0, window, cx));
        cx.run_until_parked();
        page.update_in(cx, |page, window, cx| page.begin_active_sqlite_edit(window, cx));
        cx.run_until_parked();
        page.update(cx, |page, cx| {
            let editor = page.active_sqlite_edit_mut(page.sqlite_edit_target().unwrap()).unwrap();
            for (id, label) in [(1, "one"), (2, "two"), (3, "three")] {
                editor.drafts.push(RowEdit::Update {
                    original: [("id".into(), EditValue::Integer(id)), ("label".into(), EditValue::Text(label.into()))].into(),
                    column: "label".into(),
                    value: EditValue::Text(format!("draft-{id}")),
                });
            }
            cx.notify();
        });
        let click = |cx: &mut gpui::VisualTestContext, name: &'static str| {
            let button = cx.debug_bounds(name).unwrap_or_else(|| panic!("missing {name}"));
            cx.simulate_click(button.center(), gpui::Modifiers::none());
            cx.run_until_parked();
        };
        click(cx, "sqlite-review-edit");
        other.execute_batch("UPDATE items SET label='external' WHERE id=2; DELETE FROM items WHERE id=3;").unwrap();
        click(cx, "sqlite-apply-edit");
        let value = |id: i64| other.query_row("SELECT label FROM items WHERE id=?", [id], |row| row.get::<_, String>(0)).unwrap();
        assert_eq!(value(1), "one");
        let tree = workbench.update_in(cx, |app, window, cx| app.a11y_snapshot(window, cx)).to_tree();
        assert!(tree.nodes.iter().any(|(_, node)| node.value().is_some_and(|s| ["two", "draft-2", "external"].iter().all(|v| s.contains(v)))));
        for (width, height) in [(1920., 1080.), (3840., 2160.)] {
            cx.simulate_resize(gpui::size(px(width), px(height)));
            cx.run_until_parked();
            for id in ["sqlite-conflict-values", "sqlite-conflict-drop", "sqlite-conflict-keep"] {
                let bounds = cx.debug_bounds(id).unwrap_or_else(|| panic!("missing {id} at {width}×{height}"));
                assert!(bounds.left() >= px(0.) && bounds.right() <= px(width));
                assert!(bounds.top() >= px(0.) && bounds.bottom() <= px(height));
            }
        }
        click(cx, "sqlite-conflict-keep");
        click(cx, "sqlite-review-edit");
        click(cx, "sqlite-apply-edit");
        page.read_with(cx, |page, _| {
            let (editor, _) = page.active_sqlite_edit(page.sqlite_edit_target().unwrap()).unwrap();
            assert!(
                matches!(editor.conflict.as_ref(), Some(database::EditConflict { change_index: 2, current: database::ConflictRow::Missing })),
                "second conflict: {:?}; drafts: {:?}",
                editor.conflict,
                editor.drafts
            );
        });
        let tree = workbench.update_in(cx, |app, window, cx| app.a11y_snapshot(window, cx)).to_tree();
        assert!(!tree.nodes.iter().any(|(_, node)| node.label() == Some("Keep my change for review")));
        assert_eq!(value(1), "one");
        click(cx, "sqlite-conflict-drop");
        click(cx, "sqlite-review-edit");
        click(cx, "sqlite-apply-edit");
        assert_eq!((value(1), value(2)), ("draft-1".to_owned(), "draft-2".to_owned()));
    }

    #[gpui::test]
    fn sqlite_workspace_rejects_edit_review_after_the_open_file_is_replaced(cx: &mut gpui::TestAppContext) {
        let _english = crate::i18n::LangGuard::set("en");
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("data.sqlite");
        let original = directory.path().join("original.sqlite");
        let create = |path: &Path, label: &str| {
            let connection = rusqlite::Connection::open(path).unwrap();
            connection.execute_batch("CREATE TABLE inventory (id INTEGER PRIMARY KEY, label TEXT NOT NULL);").unwrap();
            connection.execute("INSERT INTO inventory VALUES (1, ?1)", [label]).unwrap();
        };
        create(&path, "selected database");
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
            Some(Page::Database(page)) => page,
            _ => panic!("Database Manager did not open"),
        });
        page.update_in(cx, |page, window, cx| page.load(path.clone(), window, cx));
        cx.run_until_parked();
        page.update_in(cx, |page, window, cx| page.open_relation(0, window, cx));
        cx.run_until_parked();
        page.update_in(cx, |page, window, cx| page.begin_active_sqlite_edit(window, cx));
        cx.run_until_parked();
        let target = page.update(cx, |page, cx| {
            let target = page.sqlite_edit_target().unwrap();
            let editor = page.active_sqlite_edit_mut(target).unwrap();
            assert!(editor.armed);
            editor.drafts.push(database::RowEdit::Insert {
                values: [("id".into(), database::EditValue::Integer(2)), ("label".into(), database::EditValue::Text("draft".into()))].into(),
            });
            cx.notify();
            target
        });

        std::fs::rename(&path, &original).unwrap();
        create(&path, "replacement database");
        page.update_in(cx, |page, window, cx| page.review_sqlite_edits(target, window, cx));
        cx.run_until_parked();
        page.read_with(cx, |page, _| {
            let tab = page.tabs.active().unwrap();
            assert_eq!(tab.state.error.as_deref(), Some("The SQLite file changed. Open it again."));
            let editor = tab.state.edit.as_ref().unwrap();
            assert!(editor.reviewed.is_none(), "a replacement cannot get an approved write plan");
            assert_eq!(editor.drafts.len(), 1, "the staged change is still available to discard");
        });
        for (path, expected) in [(&original, "selected database"), (&path, "replacement database")] {
            let connection = rusqlite::Connection::open(path).unwrap();
            let all = connection
                .prepare("SELECT label FROM inventory ORDER BY id")
                .unwrap()
                .query_map([], |row| row.get::<_, String>(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();
            assert_eq!(all, [expected]);
        }
    }

    #[gpui::test]
    fn sqlite_workspace_reviews_and_applies_a_mixed_batch(cx: &mut gpui::TestAppContext) {
        let path = crate::qa_workbench_tests::fresh("sqlite-reviewed-workspace").join("data.sqlite");
        let source = rusqlite::Connection::open(&path).unwrap();
        source
            .execute_batch(
                "CREATE TABLE inventory (id INTEGER PRIMARY KEY, label TEXT NOT NULL DEFAULT 'new', note TEXT DEFAULT 'default note');
            INSERT INTO inventory VALUES (1, 'first', 'keep'), (2, 'second', 'remove'), (3, 'third', 'remove too');",
            )
            .unwrap();
        let relation = Relation { name: "inventory".into(), kind: RelationKind::Table };
        let read = || database::sqlite_inspectable_relation_page(&path, &relation, &BrowseRequest::default()).unwrap().preview.rows;
        let initial = read();
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(1280.), px(800.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
            Some(Page::Database(page)) => page,
            _ => panic!("Database Manager did not open"),
        });
        page.update_in(cx, |page, window, cx| page.load(path.clone(), window, cx));
        cx.run_until_parked();
        page.update_in(cx, |page, window, cx| page.open_relation(0, window, cx));
        cx.run_until_parked();
        let id = page.read_with(cx, |page, _| page.tabs.active().unwrap().id);
        let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
            cx.simulate_click(bounds.center(), gpui::Modifiers::none());
            cx.run_until_parked();
        };
        let keys = |cx: &mut gpui::VisualTestContext, input: &str| {
            cx.simulate_keystrokes(input);
            cx.run_until_parked();
        };
        click(cx, "sqlite-edit-data");
        assert!(page.read_with(cx, |page, _| {
            page.a11y_picker().is_none() && page.sqlite_edit_target().and_then(|target| page.active_sqlite_edit(target)).is_some_and(|(editor, _)| editor.armed)
        }));
        let cell = cx.debug_bounds("sqlite-cell-0-1").expect("editable cell");
        click(cx, "sqlite-cell-0-1");
        keys(cx, "f2");
        assert!(page.read_with(cx, |page, _| page.a11y_picker().is_none()));
        assert_eq!(cx.debug_bounds("sqlite-inline-cell-edit"), Some(cell));
        keys(cx, "escape");
        assert!(page.read_with(cx, |page, _| !page.sqlite_edit_tab_blocked(id)));
        keys(cx, "f2");
        let select_all = if cfg!(target_os = "macos") { "cmd-a" } else { "ctrl-a" };
        keys(cx, select_all);
        cx.simulate_input("edited");
        cx.run_until_parked();
        keys(cx, "enter");
        assert!(cx.debug_bounds("sqlite-edit-diff").is_none(), "staging stays in the grid until the user opens review");
        let grid = cx.debug_bounds("sqlite-grid-scroll").expect("data grid");
        click(cx, "sqlite-delete-row");
        let choices = cx.debug_bounds("database-edit-choices").expect("row choices are part of the data tab");
        assert!(choices.left() >= grid.right() - px(288.));
        assert_eq!(cx.debug_bounds("sqlite-grid-scroll").unwrap().top(), grid.top());
        assert!(page.read_with(cx, |page, _| page.a11y_picker().is_none()));
        keys(cx, "escape");
        assert!(page.read_with(cx, |page, _| page.edit_choices.is_none()));
        let selected = |cx: &gpui::VisualTestContext| {
            page.read_with(cx, |page, _| page.tabs.active().unwrap().state.output.as_ref().unwrap().row_selection.rows().iter().copied().collect::<Vec<_>>())
        };
        let third = cx.debug_bounds("sqlite-row-selector-2").expect("third row selector").center();
        let toggle = if cfg!(target_os = "macos") {
            gpui::Modifiers { platform: true, ..Default::default() }
        } else {
            gpui::Modifiers { control: true, ..Default::default() }
        };
        click(cx, "sqlite-row-selector-1");
        assert_eq!(selected(cx), [1]);
        cx.simulate_click(third, toggle);
        cx.run_until_parked();
        assert_eq!(selected(cx), [1, 2]);
        cx.simulate_click(third, toggle);
        cx.run_until_parked();
        assert_eq!(selected(cx), [1]);
        keys(cx, "shift-down");
        assert_eq!(selected(cx), [1, 2]);
        keys(cx, "escape");
        assert!(selected(cx).is_empty());
        click(cx, "sqlite-row-selector-1");
        cx.simulate_click(third, gpui::Modifiers { shift: true, ..Default::default() });
        cx.run_until_parked();
        assert_eq!(selected(cx), [1, 2]);
        let first = cx.debug_bounds("sqlite-row-selector-0").expect("first row selector").center();
        cx.simulate_click(first, toggle);
        cx.run_until_parked();
        click(cx, "sqlite-delete-row");
        assert_eq!(
            page.read_with(cx, |page, _| page.tabs.active().unwrap().state.edit.as_ref().unwrap().drafts.len()),
            1,
            "an ineligible row leaves the whole group unstaged"
        );
        let first = cx.debug_bounds("sqlite-row-selector-0").expect("first row selector after validation").center();
        cx.simulate_click(first, toggle);
        cx.run_until_parked();
        assert_eq!(selected(cx), [1, 2]);
        assert_eq!(read(), initial, "selecting rows does not change the database");
        click(cx, "sqlite-delete-row");
        assert!(page.read_with(cx, |page, _| page.edit_choices.is_none()), "the selected row stages directly");
        assert_eq!(read(), initial, "staging the selected row still requires review and Apply changes");
        click(cx, "sqlite-insert-row");
        click(cx, "sqlite-insert-column");
        keys(cx, "n o t e enter");
        keys(cx, "end up enter");
        click(cx, "sqlite-stage-insert");
        assert!(page.read_with(cx, |page, _| page.sqlite_edit_tab_blocked(id) && page.tabs.active().unwrap().state.edit.as_ref().unwrap().drafts.len() == 4));
        assert_eq!(read(), initial);
        let cell_description = |cx: &mut gpui::VisualTestContext, label| {
            let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
            snapshot.to_tree().nodes.into_iter().find(|(_, node)| node.label() == Some(label)).map(|(_, node)| node.description().map(str::to_owned))
        };
        assert!(cx.debug_bounds("database-connection-environment").is_some());
        assert_eq!(cell_description(cx, "Row 1, label"), Some(Some(t("Staged update").to_owned())));
        assert_eq!(cell_description(cx, "Row 1, id"), Some(None));
        assert_eq!(cell_description(cx, "Row 2, id"), Some(Some(t("Staged deletion").to_owned())));
        assert_eq!(cell_description(cx, "Row 3, id"), Some(Some(t("Staged deletion").to_owned())));

        let revision = page.read_with(cx, |page, _| page.tabs.active().unwrap().state.output.as_ref().unwrap().revision);
        click(cx, "sqlite-show-structure");
        assert!(cx.debug_bounds("sqlite-structure").is_some(), "the schema is readable with staged changes");
        click(cx, "sqlite-new-sql");
        page.update_in(cx, |page, window, cx| {
            assert!(page.active_sql().is_some());
            page.close_tab(id, window, cx);
            assert!(page.tabs.get(id).is_some());
            page.select_tab(id, cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("sqlite-structure").is_some(), "returning to the table restores its active view");
        click(cx, "sqlite-show-data");
        assert_eq!(page.read_with(cx, |page, _| page.tabs.active().unwrap().state.output.as_ref().unwrap().revision), revision);
        assert_eq!(cell_description(cx, "Row 1, label"), Some(Some(t("Staged update").to_owned())));
        assert_eq!(page.read_with(cx, |page, _| page.tabs.active().unwrap().state.edit.as_ref().unwrap().drafts.len()), 4);
        assert_eq!(read(), initial);
        click(cx, "sqlite-review-edit");
        assert!(cx.debug_bounds("sqlite-edit-diff").is_some());
        assert!(page.read_with(cx, |page, _| page.tabs.active().unwrap().state.edit.as_ref().unwrap().reviewed.is_some()));
        let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
        assert!(
            tree.nodes.iter().any(|(_, node)| {
                node.role() == accesskit::Role::Document
                    && node.value().is_some_and(|text| text.contains("first") && text.contains("edited") && text.contains("UPDATE"))
            }),
            "the review exposes the original value, replacement and statement before applying"
        );
        assert_eq!(read(), initial, "review keeps the database unchanged until Apply changes is pressed");
        click(cx, "sqlite-apply-edit");
        assert!(page.read_with(cx, |page, _| page.a11y_picker().is_none()));
        let text = |value: &str| Cell::Text { value: value.into(), complete: true };
        assert_eq!(read(), [vec![Cell::Integer(1), text("edited"), text("keep")], vec![Cell::Integer(2), text("new"), Cell::Null]]);
        assert_eq!(cell_description(cx, "Row 1, label"), Some(None));
        assert!(page.read_with(cx, |page, _| !page.sqlite_edit_navigation_blocked() && page.info.as_deref() == Some(t("Reviewed edits applied."))));

        click(cx, "sqlite-new-sql");
        page.update_in(cx, |page, _, cx| {
            page.active_sql().unwrap().update(cx, |field, cx| field.set_text("DELETE FROM inventory", cx));
        });
        cx.run_until_parked();
        click(cx, "sqlite-run");
        assert!(page.read_with(cx, |page, _| page.tabs.active().unwrap().state.error.is_some()));
        assert_eq!(read().len(), 2);
    }
}
