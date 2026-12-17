use super::*;

const MOD: &str = if cfg!(target_os = "macos") { "cmd" } else { "ctrl" };

fn keys(names: &str) -> String {
    names.replace("mod-", &format!("{MOD}-"))
}

struct Fixture {
    workbench: Entity<Workbench>,
    page: Entity<DatabasePage>,
    _scratch: tempfile::TempDir,
}

fn open_items(cx: &mut gpui::TestAppContext) -> (Fixture, &mut gpui::VisualTestContext) {
    let scratch = tempfile::tempdir().expect("disposable database directory");
    let path = scratch.path().join("items.sqlite");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE items(id INTEGER PRIMARY KEY, name TEXT, note TEXT);
             INSERT INTO items VALUES (1, 'alpha', NULL), (2, 'beta', 'b''s'), (3, 'gamma', 'tab\there');",
        )
        .unwrap();
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.chrome.panel = None;
        window.dispatch_action(Box::new(OpenDatabaseManager), cx);
    });
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    click(cx, "sqlite-open");
    cx.simulate_path_selection(Some(vec![path]));
    cx.run_until_parked();
    cx.simulate_keystrokes(&keys("mod-shift-o"));
    cx.run_until_parked();
    choose(cx, "main.items");
    (Fixture { workbench, page, _scratch: scratch }, cx)
}

fn click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
    let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
    cx.simulate_click(bounds.center(), gpui::Modifiers::none());
    cx.run_until_parked();
}

fn choose(cx: &mut gpui::VisualTestContext, value: &str) {
    cx.simulate_input(value);
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
}

fn focus_grid(fixture: &Fixture, cx: &mut gpui::VisualTestContext) {
    fixture.page.update_in(cx, |page, window, _| window.focus(&page.grid_focus));
    cx.run_until_parked();
}

fn clipboard(cx: &mut gpui::VisualTestContext) -> String {
    cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default())
}

fn browse(fixture: &Fixture, cx: &gpui::VisualTestContext) -> BrowseRequest {
    fixture.page.read_with(cx, |page, _| page.tabs.active().unwrap().state.browse.clone())
}

#[gpui::test]
fn database_shortcuts_search_filter_refresh_and_remove_rules_in_a_data_tab(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let (fixture, cx) = open_items(cx);
    let page = fixture.page.clone();
    focus_grid(&fixture, cx);

    cx.simulate_keystrokes(&keys("mod-f"));
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.a11y_picker().is_some()), "Cmd+F opens Search rows");
    choose(cx, "ETA");
    assert_eq!(browse(&fixture, cx).search.as_deref(), Some("ETA"));

    cx.simulate_keystrokes(&keys("mod-shift-f"));
    cx.run_until_parked();
    choose(cx, "name");
    choose(cx, "a");
    assert_eq!(browse(&fixture, cx).filters.len(), 1);
    assert!(!fixture.workbench.read_with(cx, |workbench, _| workbench.view_shown(Panel::Search)), "Cmd+Shift+F filters inside a data tab");

    click(cx, "sqlite-browse-filter-remove-0");
    assert!(browse(&fixture, cx).filters.is_empty(), "the chip's × removes its filter");
    click(cx, "sqlite-browse-search-remove");
    assert_eq!(browse(&fixture, cx).search, None, "the search chip's × clears the search");

    let revision = |cx: &gpui::VisualTestContext| page.read_with(cx, |page, _| page.tabs.active().unwrap().state.output.as_ref().unwrap().revision);
    let before = revision(cx);
    focus_grid(&fixture, cx);
    cx.simulate_keystrokes(&keys("mod-r"));
    cx.run_until_parked();
    assert_ne!(revision(cx), before, "Cmd+R reloads the data tab");

    let catalog = page.read_with(cx, |page, _| page.catalog_revision);
    cx.simulate_keystrokes(&keys("mod-shift-r"));
    cx.run_until_parked();
    assert_ne!(page.read_with(cx, |page, _| page.catalog_revision), catalog, "Cmd+Shift+R reloads the schema");

    // Clear Filters from the palette applies to the active tab; with no filter it does nothing.
    cx.simulate_keystrokes(&keys("mod-shift-f"));
    cx.run_until_parked();
    choose(cx, "name");
    choose(cx, "a");
    focus_grid(&fixture, cx);
    cx.dispatch_action(ClearDatabaseFilters);
    cx.run_until_parked();
    assert!(browse(&fixture, cx).filters.is_empty());
}

#[gpui::test]
fn database_copy_takes_selected_rows_or_the_cell_and_offers_every_format(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let (fixture, cx) = open_items(cx);
    let page = fixture.page.clone();
    focus_grid(&fixture, cx);
    cx.simulate_keystrokes("down");
    cx.run_until_parked();
    cx.simulate_keystrokes(&keys("mod-c"));
    cx.run_until_parked();
    assert_eq!(clipboard(cx), "1", "without a row selection Cmd+C copies the cell");

    cx.simulate_keystrokes("shift-down shift-down");
    cx.run_until_parked();
    assert_eq!(page.read_with(cx, |page, _| page.tabs.active().unwrap().state.output.as_ref().unwrap().row_selection.rows().len()), 3);
    cx.simulate_keystrokes(&keys("mod-c"));
    cx.run_until_parked();
    assert_eq!(clipboard(cx), "1\talpha\t\n2\tbeta\tb's\n3\tgamma\t\"tab\there\"");
    assert_eq!(page.read_with(cx, |page, _| page.info.clone()).as_deref(), Some("Copied 3 rows as TSV."));

    cx.dispatch_action(CopyDatabaseRowsAs);
    cx.run_until_parked();
    let labels = page.read_with(cx, |page, cx| page.a11y_picker().expect("copy format picker").read(cx).labels());
    assert_eq!(labels, Format::ALL.map(|format| format.label().to_owned()));
    choose(cx, "SQL INSERT");
    assert_eq!(
        clipboard(cx).lines().next(),
        Some("INSERT INTO \"items\" (\"id\", \"name\", \"note\") VALUES (1, 'alpha', NULL);"),
        "SQL INSERT names the table and keeps NULL"
    );
    assert!(page.read_with(cx, |page, _| page.a11y_picker().is_none()));

    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(
        page.read_with(cx, |page, _| page.tabs.active().unwrap().state.output.as_ref().unwrap().row_selection.rows().is_empty()),
        "Escape still clears the selection when nothing runs"
    );
}

#[gpui::test]
fn database_shortcuts_fall_through_when_they_do_not_apply(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.chrome.panel = None;
        window.dispatch_action(Box::new(OpenDatabaseManager), cx);
    });
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, _| window.focus(&page.toolbar_focus[ToolbarAction::Open as usize]));
    cx.simulate_keystrokes("escape");
    cx.simulate_keystrokes(&keys("mod-r"));
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.info.is_none() && page.error.is_none()));
    cx.simulate_keystrokes(&keys("mod-shift-f"));
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.info.is_none() && page.error.is_none()), "without a data tab Cmd+Shift+F does nothing");
}

#[gpui::test]
fn escape_and_command_period_cancel_a_running_sqlite_query(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let (fixture, cx) = open_items(cx);
    let page = fixture.page.clone();
    page.update_in(cx, |page, window, cx| page.new_sql(window, cx));
    cx.run_until_parked();
    let slow = "WITH RECURSIVE counter(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM counter WHERE n<1000000000) SELECT max(n) FROM counter";
    // A finished result puts a focusable grid on screen, so Escape is also tried from the grid.
    page.update_in(cx, |page, window, cx| {
        let editor = page.active_sql().expect("active SQLite editor");
        editor.update(cx, |field, cx| field.set_text("SELECT id FROM items", cx));
        window.focus(&editor.focus_handle(cx));
    });
    cx.simulate_keystrokes(&keys("mod-enter"));
    cx.run_until_parked();
    page.update(cx, |page, _| page.run_sql_off_executor_for_test = true);
    cx.executor().allow_parking();
    for (cancel, in_editor) in [("escape", true), ("mod-.", true), ("escape", false), ("mod-.", false)] {
        page.update_in(cx, |page, window, cx| {
            let editor = page.active_sql().expect("active SQLite editor");
            editor.update(cx, |field, cx| field.set_text(slow, cx));
            window.focus(&editor.focus_handle(cx));
        });
        cx.simulate_keystrokes(&keys("mod-enter"));
        std::thread::sleep(std::time::Duration::from_millis(50));
        cx.run_until_parked();
        assert!(page.read_with(cx, |page, _| page.busy && page.query_cancel.is_some()));
        if !in_editor {
            page.update_in(cx, |page, window, _| window.focus(&page.grid_focus));
            assert!(page.update_in(cx, |page, window, _| page.grid_focus.is_focused(window)), "the earlier result's grid is on screen");
        }
        cx.simulate_keystrokes(&keys(cancel));
        super::super::tests::wait_for_off_thread_sql(cx, |cx| page.read_with(cx, |page, _| !page.busy && page.query_cancel.is_none()));
        assert_eq!(page.read_with(cx, |page, _| page.info.clone()).as_deref(), Some("Query cancelled."), "{cancel} cancels the query");
    }
    cx.executor().forbid_parking();
}

#[gpui::test]
fn sqlite_workspace_tree_tabs_status_and_query_record_panel(cx: &mut gpui::TestAppContext) {
    let _language = crate::i18n::LangGuard::set("tr");
    let (fixture, cx) = open_items(cx);
    let page = fixture.page.clone();
    click(cx, "sqlite-schema-main");
    assert!(page.read_with(cx, |page, _| page.sidebar.sqlite_collapsed));
    cx.simulate_keystrokes("right");
    cx.run_until_parked();
    assert!(!page.read_with(cx, |page, _| page.sidebar.sqlite_collapsed));
    let table = page.read_with(cx, |page, _| page.tabs.active().unwrap().id);
    click(cx, "sqlite-new-sql");
    page.update_in(cx, |page, window, cx| {
        let editor = page.active_sql().unwrap();
        editor.update(cx, |field, cx| field.set_text("SELECT * FROM items ORDER BY id", cx));
        window.focus(&editor.focus_handle(cx));
    });
    cx.simulate_keystrokes(&keys("mod-enter"));
    cx.run_until_parked();
    let grid = cx.debug_bounds("sqlite-grid-scroll").unwrap();
    let sidebar = cx.debug_bounds("sqlite-catalog").unwrap();
    let tabs = cx.debug_bounds("sqlite-tab-strip").unwrap();
    let footer = cx.debug_bounds("database-grid-footer").unwrap();
    assert!(sidebar.right() <= grid.left() && tabs.bottom() <= grid.top());
    assert!(footer.top() >= grid.bottom() && footer.size.height <= px(32.));
    click(cx, "sqlite-cell-1-1");
    click(cx, "sqlite-inspect-row");
    let detail = cx.debug_bounds("database-row-inspector").unwrap();
    let smaller = cx.debug_bounds("sqlite-grid-scroll").unwrap();
    assert!(smaller.right() <= detail.left() + px(1.) && smaller.size.width < grid.size.width);
    click(cx, "database-row-json");
    click(cx, "database-row-copy");
    let json: serde_json::Value = serde_json::from_str(&clipboard(cx)).unwrap();
    assert_eq!(json["name"], "beta");
    click(cx, "sqlite-cell-2-1");
    click(cx, "database-row-copy");
    let json: serde_json::Value = serde_json::from_str(&clipboard(cx)).unwrap();
    assert_eq!(json["name"], "gamma");
    click(cx, "database-row-close");
    assert_eq!(cx.debug_bounds("sqlite-grid-scroll").unwrap().size.width, grid.size.width);
    let target = cx.debug_bounds(format!("sqlite-tab-{table}").leak()).unwrap().center();
    cx.simulate_mouse_down(target, gpui::MouseButton::Middle, gpui::Modifiers::none());
    cx.simulate_mouse_up(target, gpui::MouseButton::Middle, gpui::Modifiers::none());
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.tabs.get(table).is_none() && page.active_sql().is_some()));
}

#[gpui::test]
fn sqlite_result_tabs_keep_only_the_latest_runs_and_copy_the_selected_preview(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let (fixture, cx) = open_items(cx);
    let page = fixture.page.clone();
    page.update_in(cx, |page, window, cx| page.new_sql(window, cx));
    let run = |cx: &mut gpui::VisualTestContext, sql: &str| {
        page.update_in(cx, |page, window, cx| {
            let field = page.active_sql().unwrap();
            field.update(cx, |field, cx| field.set_text(sql, cx));
            window.focus(&field.focus_handle(cx));
        });
        cx.simulate_keystrokes(&keys("mod-enter"));
        cx.run_until_parked();
    };
    let visible = |cx: &gpui::VisualTestContext| {
        page.read_with(cx, |page, _| {
            let state = &page.tabs.active().unwrap().state;
            let group = state.results.as_ref().unwrap().selection(true);
            (group.count, group.active, state.rows_output().unwrap().snapshot.preview.rows[0][0].clone())
        })
    };
    for n in 1..=9 {
        run(cx, &format!("SELECT {n} AS n"));
    }
    assert_eq!(visible(cx), (8, 7, Cell::Integer(9)));
    cx.simulate_resize(gpui::size(px(660.), px(620.)));
    cx.run_until_parked();
    let strip = cx.debug_bounds("sql-results-selector").unwrap();
    let active = cx.debug_bounds("sql-result-tab-7").unwrap();
    assert!(strip.contains(&active.center()), "active tab {active:?} must stay in {strip:?}");
    click(cx, "sql-result-tab-7");
    cx.simulate_keystrokes("home");
    cx.run_until_parked();
    assert_eq!(visible(cx), (8, 0, Cell::Integer(2)));
    click(cx, "sqlite-copy-preview");
    assert!(cx.read_from_clipboard().and_then(|entry| entry.text()).unwrap().contains("\"2\""));
    assert_eq!(page.read_with(cx, |page, cx| page.active_sql().unwrap().read(cx).text().to_owned()), "SELECT 9 AS n");
    click(cx, "sql-result-close");
    assert_eq!(visible(cx), (7, 0, Cell::Integer(3)));
    click(cx, "sql-result-next");
    assert_eq!(visible(cx), (7, 1, Cell::Integer(4)));
    run(cx, "SELECT no_such_column FROM items");
    assert_eq!(visible(cx), (7, 1, Cell::Integer(4)));
    run(cx, "SELECT 10 AS n");
    assert_eq!(visible(cx), (8, 7, Cell::Integer(10)));
    let document = page.read_with(cx, |page, _| page.tabs.active().unwrap().id);
    let has_tabs = |cx: &mut gpui::VisualTestContext| {
        let tree = fixture.workbench.update_in(cx, |wb, window, cx| wb.a11y_snapshot(window, cx)).to_tree();
        tree.nodes.iter().any(|(_, node)| node.role() == accesskit::Role::TabList && node.label() == Some("Query results"))
    };
    assert!(has_tabs(cx));
    page.update_in(cx, |page, window, cx| page.new_sql(window, cx));
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.tabs.active().unwrap().state.results.is_none()));
    assert!(!has_tabs(cx));
    page.update(cx, |page, cx| page.select_tab(document, cx));
    cx.run_until_parked();
    assert_eq!(visible(cx), (8, 7, Cell::Integer(10)));
    assert!(has_tabs(cx));
}

#[gpui::test]
fn sqlite_results_show_how_long_the_query_took(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let (fixture, cx) = open_items(cx);
    let page = fixture.page.clone();
    assert_eq!(page.read_with(cx, |page, _| page.tabs.active().unwrap().state.output.as_ref().unwrap().elapsed), None, "table pages are not timed");
    page.update_in(cx, |page, window, cx| page.new_sql(window, cx));
    page.update_in(cx, |page, window, cx| {
        let editor = page.active_sql().expect("active SQLite editor");
        editor.update(cx, |field, cx| field.set_text("SELECT id FROM items", cx));
        window.focus(&editor.focus_handle(cx));
    });
    cx.simulate_keystrokes(&keys("mod-enter"));
    cx.run_until_parked();
    let elapsed = page.read_with(cx, |page, _| page.tabs.active().unwrap().state.rows_output().unwrap().elapsed);
    assert!(elapsed.is_some(), "a query result keeps its run time");
    let label = grid::elapsed_label(elapsed.unwrap());
    let shown = cx.update(|window, app| crate::a11y_controls::snapshot(window, app).into_iter().any(|node| node.label == format!("3 rows · {label}")));
    assert!(shown, "the row count announces the run time");
}

#[test]
fn elapsed_time_reads_naturally_at_every_scale() {
    let _english = crate::i18n::LangGuard::set("en");
    let label = |millis| grid::elapsed_label(std::time::Duration::from_millis(millis));
    assert_eq!(label(0), "0 ms");
    assert_eq!(label(999), "999 ms");
    assert_eq!(label(1_250), "1.2 s");
    assert_eq!(label(59_999), "60.0 s");
    assert_eq!(label(61_000), "1 min 1 s");
}

#[test]
fn grid_values_are_styled_by_kind() {
    use grid::{ValueStyle, value_style};
    assert_eq!(value_style(&Cell::Null), ValueStyle::Null);
    assert_eq!(value_style(&Cell::Integer(1)), ValueStyle::Number);
    assert_eq!(value_style(&Cell::Real(1.5)), ValueStyle::Number);
    assert_eq!(value_style(&Cell::Text { value: "NULL".into(), complete: true }), ValueStyle::Text, "the text NULL is not a NULL");
}

#[gpui::test]
fn a_stale_catalog_row_renders_empty_instead_of_panicking(cx: &mut gpui::TestAppContext) {
    let (fixture, cx) = open_items(cx);
    fixture.page.update_in(cx, |page, _, cx| {
        page.matches.push(usize::MAX);
        let p = *palette(cx);
        let _ = page.relation_row(page.matches.len() - 1, false, &p, cx);
        let _ = page.relation_row(page.matches.len() + 5, false, &p, cx);
        page.matches.pop();
    });
}
