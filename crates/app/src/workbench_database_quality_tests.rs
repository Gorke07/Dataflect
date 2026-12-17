use super::*;

struct Opened<'a> {
    workbench: Entity<Workbench>,
    page: Entity<DatabasePage>,
    cx: &'a mut gpui::VisualTestContext,
}

fn open_sqlite<'a>(cx: &'a mut gpui::TestAppContext, name: &str, setup: &str) -> Opened<'a> {
    let root = crate::qa_workbench_tests::fresh(name);
    let path = root.join("quality.sqlite");
    rusqlite::Connection::open(&path).unwrap().execute_batch(setup).unwrap();
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| page.load(path, window, cx));
    cx.run_until_parked();
    Opened { workbench, page, cx }
}

fn click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
    let center = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not drawn")).center();
    cx.simulate_click(center, gpui::Modifiers::none());
    cx.run_until_parked();
}

fn clipboard(cx: &mut gpui::VisualTestContext) -> Option<String> {
    cx.read_from_clipboard().and_then(|item| item.text())
}

#[gpui::test]
fn native_database_cell_copy_says_what_it_copied(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let setup = "CREATE TABLE people (id INTEGER PRIMARY KEY, nickname TEXT);
        WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 150)
        INSERT INTO people SELECT i, CASE WHEN i = 1 THEN NULL ELSE 'name ' || i END FROM n;";
    let Opened { page, cx, .. } = open_sqlite(cx, "native-database-cell-copy", setup);
    let copy = if cfg!(target_os = "macos") { "cmd-c" } else { "ctrl-c" };
    let info = |cx: &mut gpui::VisualTestContext| page.read_with(cx, |page, _| page.info.clone());
    click(cx, "sqlite-relation-0");

    cx.write_to_clipboard(gpui::ClipboardItem::new_string("older copy".into()));
    click(cx, "sqlite-cell-0-1");
    cx.simulate_keystrokes(copy);
    cx.run_until_parked();
    assert_eq!(clipboard(cx).as_deref(), Some(""), "a NULL cell must not leave the older clipboard in place");
    assert_eq!(info(cx).as_deref(), Some("The cell is NULL. Copied an empty value."));

    click(cx, "sqlite-cell-1-1");
    cx.simulate_keystrokes(copy);
    cx.run_until_parked();
    assert_eq!(clipboard(cx).as_deref(), Some("name 2"));
    assert_eq!(info(cx).as_deref(), Some("Copied to clipboard."));

    click(cx, "sqlite-copy-preview");
    assert_eq!(clipboard(cx).map(|csv| csv.lines().count()), Some(101), "header and the 100 loaded rows");
    assert_eq!(info(cx).as_deref(), Some("Copied the 100 rows shown as CSV. Rows that are not loaded are not included."));
    click(cx, "sqlite-page-next");
    click(cx, "sqlite-copy-preview");
    assert_eq!(info(cx).as_deref(), Some("Copied 50 rows as CSV."));
}

#[gpui::test]
fn native_database_new_sql_tab_explains_the_tab_limit(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let Opened { workbench, page, cx } = open_sqlite(cx, "native-database-sql-tab-limit", "CREATE TABLE notes (body TEXT);");
    let new_tab = |cx: &mut gpui::VisualTestContext| {
        let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
        let tree = snapshot.to_tree();
        let (_, node) =
            tree.nodes.into_iter().find(|(_, node)| node.role() == accesskit::Role::Button && node.label() == Some("New SQL tab")).expect("New SQL tab button");
        (node.is_disabled(), node.description().map(str::to_owned))
    };
    assert_eq!(new_tab(cx), (false, None));
    let sql_tabs = |cx: &mut gpui::VisualTestContext| page.read_with(cx, |page, _| page.tabs.tabs().iter().filter(|tab| tab.kind == TabKind::Sql).count());
    while sql_tabs(cx) < tabs::MAX_SQL_TABS {
        click(cx, "sqlite-new-sql");
    }
    assert_eq!(new_tab(cx), (true, Some("Up to 8 SQL tabs can be open. Close one to open another.".into())));
    click(cx, "sqlite-new-sql");
    assert_eq!(sql_tabs(cx), tabs::MAX_SQL_TABS);
}

#[gpui::test]
fn sqlite_copies_sql_history_at_the_tab_limit_without_changing_the_draft(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let Opened { page, cx, .. } = open_sqlite(cx, "sqlite-history-copy", "CREATE TABLE notes (body TEXT);");
    let query = "SELECT 'İstanbul' AS city,\n       'a long value that makes the history label shorter than the actual SQL statement' AS note";
    let field = page.read_with(cx, |page, _| page.active_sql().unwrap().clone());
    field.update(cx, |field, cx| field.set_text(query, cx));
    cx.run_until_parked();
    click(cx, "sqlite-run");
    for _ in 1..tabs::MAX_SQL_TABS {
        click(cx, "sqlite-new-sql");
    }
    let draft = page.read_with(cx, |page, _| page.active_sql().unwrap().clone());
    draft.update(cx, |field, cx| field.set_text("SELECT 42", cx));
    cx.run_until_parked();
    click(cx, "sqlite-run");
    cx.write_to_clipboard(gpui::ClipboardItem::new_string("prior".into()));
    let open_copy = |cx: &mut gpui::VisualTestContext| {
        click(cx, "sqlite-sql-actions-menu");
        cx.simulate_input("Copy");
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        page.update_in(cx, |page, window, cx| {
            let picker = page.a11y_picker().expect("history picker");
            assert_eq!(picker.read(cx).a11y_view(8, window).placeholder, "Copy from SQL history…");
        });
    };
    open_copy(cx);
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert_eq!(clipboard(cx).as_deref(), Some("prior"));
    open_copy(cx);
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    assert_eq!(clipboard(cx).as_deref(), Some(query));
    page.update_in(cx, |page, window, cx| {
        assert_eq!(page.tabs.tabs().len(), tabs::MAX_SQL_TABS);
        assert_eq!(page.active_sql(), Some(&draft));
        assert!(draft.focus_handle(cx).is_focused(window));
        assert_eq!(draft.read(cx).text(), "SELECT 42");
        assert_eq!(page.tabs.active().unwrap().state.rows_output().unwrap().snapshot.preview.rows, [vec![Cell::Integer(42)]]);
        assert_eq!(page.history.entries(), ["SELECT 42", query]);
    });
}

#[gpui::test]
fn result_analysis_opens_on_repeated_values_and_allows_manual_grouping(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let setup = "CREATE TABLE orders (id INTEGER PRIMARY KEY, status TEXT);
        INSERT INTO orders VALUES (1, 'paid'), (2, 'pending'), (3, 'paid');";
    let Opened { workbench, cx, .. } = open_sqlite(cx, "sqlite-analysis-group", setup);
    click(cx, "sqlite-relation-0");
    click(cx, "database-analyze-result");
    let has_label = |cx: &mut gpui::VisualTestContext, label: &str| {
        let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
        snapshot.to_tree().nodes.iter().any(|(_, node)| node.label() == Some(label))
    };
    assert!(has_label(cx, "Rows by status"));
    assert!(has_label(cx, "\"paid\" · 2 rows"));
    click(cx, "database-analysis-column-0");
    assert!(has_label(cx, "Rows by id"));
    click(cx, "database-analysis-close");
    assert!(cx.debug_bounds("sqlite-grid-scroll").is_some());
}

#[gpui::test]
fn sqlite_inspects_and_compares_results_from_the_same_editor(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let Opened { workbench, page, cx } = open_sqlite(cx, "sqlite-result-inspector", "CREATE TABLE inventory (id INTEGER);");
    let field = page.read_with(cx, |page, _| page.active_sql().unwrap().clone());
    let script = "SELECT 1 AS n UNION ALL SELECT 2; SELECT 0 AS n; SELECT 2 AS n UNION ALL SELECT 3 UNION ALL SELECT 3;";
    field.update(cx, |field, cx| field.set_text(script, cx));
    cx.run_until_parked();
    click(cx, "sqlite-run-script");
    click(cx, "sql-result-tab-2");
    let has_label = |cx: &mut gpui::VisualTestContext, label: &str| {
        let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
        snapshot.to_tree().nodes.iter().any(|(_, node)| node.label() == Some(label))
    };
    assert!(has_label(cx, "Inspect row 2"));
    click(cx, "sqlite-result-row-1");
    click(cx, "database-row-json");
    click(cx, "database-row-copy");
    let value = |cx: &mut gpui::VisualTestContext| serde_json::from_str::<serde_json::Value>(&clipboard(cx).unwrap()).unwrap()["n"].clone();
    assert_eq!(value(cx), 3);
    click(cx, "sqlite-result-row-0");
    click(cx, "database-row-copy");
    assert_eq!(value(cx), 2, "moving to another row preserves JSON mode");

    let middle = cx.debug_bounds("sql-result-tab-1").unwrap().center();
    cx.simulate_mouse_down(middle, gpui::MouseButton::Middle, gpui::Modifiers::none());
    cx.simulate_mouse_up(middle, gpui::MouseButton::Middle, gpui::Modifiers::none());
    cx.run_until_parked();
    click(cx, "database-row-copy");
    assert_eq!(value(cx), 2);
    click(cx, "database-row-close");
    cx.simulate_keystrokes("down shift-space");
    cx.run_until_parked();
    assert!(has_label(cx, "Row 2"));
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    click(cx, "database-analyze-result");
    click(cx, "database-analysis-compare");
    assert!(has_label(cx, "SQL 1 · Result 1"));
    assert!(!has_label(cx, "SQL 1 · Result 2"));
    click(cx, "database-analysis-target-0");
    assert!(has_label(cx, "1 matched · 2 only in first · 1 only in second"));
    assert!(has_label(cx, "3 · SQL 1 · Result 3 × 2 · SQL 1 · Result 1 × 0"));
    click(cx, "database-analysis-close");
    page.read_with(cx, |page, cx| {
        let results = page.tabs.active().unwrap().state.results.as_ref().unwrap();
        assert_eq!(results.selection(true).count, 2);
        assert_eq!(results.active_title(1), "SQL 1 · Result 3");
        assert_eq!(results.active().output.cell.unwrap().row, 1);
        assert_eq!(field.read(cx).text(), script);
        assert_eq!(page.history.entries().len(), 3);
    });
}
