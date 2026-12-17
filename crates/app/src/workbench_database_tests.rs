use super::*;

/// Run long queries outside the test executor so the UI can still dispatch cancellation.
pub(super) fn spawn_sql_worker<T: Send + 'static>(run: impl FnOnce() -> T + Send + 'static, cx: &App) -> gpui::Task<T> {
    let (send, receive) = futures::channel::oneshot::channel();
    std::thread::spawn(move || {
        if send.send(run()).is_err() {
            crate::diagnostics::log::debug("database", format_args!("SQL test ended before its worker returned"));
        }
    });
    cx.background_spawn(async move { receive.await.expect("SQL read test worker completed") })
}

fn set_sqlite_grid_column_width(workbench: &Entity<Workbench>, cx: &mut gpui::VisualTestContext, column: &str, width: f64) {
    let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
    let tree = snapshot.to_tree();
    let (id, node) = tree
        .nodes
        .iter()
        .find(|(_, node)| node.role() == accesskit::Role::Splitter && node.label().is_some_and(|label| label.ends_with(column)))
        .expect("visible column resize handle");
    assert!(node.supports_action(accesskit::Action::SetValue));
    let request = accesskit::ActionRequest {
        action: accesskit::Action::SetValue,
        target_tree: accesskit::TreeId::ROOT,
        target_node: *id,
        data: Some(accesskit::ActionData::NumericValue(width)),
    };
    workbench.update_in(cx, |workbench, window, cx| workbench.a11y_action_for_test(&request, &snapshot, window, cx));
    cx.run_until_parked();
}

fn first_sqlite_grid_cell_width(cx: &mut gpui::VisualTestContext) -> gpui::Pixels {
    cx.debug_bounds("sqlite-cell-0-0").expect("first SQLite result cell").size.width
}

fn sqlite_grid_pin_state(cx: &mut gpui::VisualTestContext) -> Option<bool> {
    cx.update(|window, app| {
        crate::a11y_controls::snapshot(window, app)
            .iter()
            .find(|control| control.role == accesskit::Role::Button && control.label == "Pin first column")
            .and_then(|control| control.toggled)
    })
}

#[path = "workbench_database_grid_fit_tests.rs"]
mod grid_fit;
#[path = "workbench_database_preview_tests.rs"]
mod preview;
#[path = "workbench_database_quality_tests.rs"]
mod quality;


#[gpui::test]
fn native_sqlite_split_keeps_turkish_actions_on_one_row_and_editor_visible(cx: &mut gpui::TestAppContext) {
    let _turkish = crate::i18n::LangGuard::set("tr");
    let fixture = tempfile::tempdir().unwrap();
    let path = fixture.path().join("inventory.sqlite");
    rusqlite::Connection::open(&path).unwrap().execute_batch("CREATE TABLE inventory(id INTEGER);").unwrap();
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.chrome.panel = Some(Panel::Explorer);
        window.dispatch_action(Box::new(OpenDatabaseManager), cx);
        window.dispatch_action(Box::new(ShowExplorer), cx);
    });
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| page.load(path, window, cx));
    cx.run_until_parked();
    let field_key = page.read_with(cx, |page, _| format!("database-sql-{}", page.active_sql().unwrap().entity_id()));
    page.update(cx, |page, cx| page.active_sql().unwrap().update(cx, |field, cx| field.set_text_at_end("SELECT 42", cx)));
    let paint = |cx: &mut gpui::VisualTestContext| {
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear());
        cx.run_until_parked();
    };
    let control = |cx: &mut gpui::VisualTestContext, key: &str| {
        workbench.update_in(cx, |_, window, cx| crate::a11y_controls::bounds_of(cx, window, "Database Manager", key))
    };
    let click = |cx: &mut gpui::VisualTestContext, key: &'static str| {
        let target = cx.debug_bounds(key).unwrap().center();
        cx.simulate_click(target, gpui::Modifiers::none());
        paint(cx);
    };
    for width in [660., 900.] {
        cx.simulate_resize(gpui::size(px(width), px(780.)));
        paint(cx);
        click(cx, "sqlite-results-sash");
        cx.simulate_keystrokes("home");
        paint(cx);
        let pane = cx.debug_bounds("sqlite-sql-editor").unwrap();
        let toolbar = cx.debug_bounds("sqlite-sql-actions").unwrap();
        let editor = control(cx, &field_key).unwrap();
        let viewport = cx.debug_bounds("extension-code-viewport").unwrap();
        assert!(
            editor.size.height >= px(crate::input::DATABASE_SQL_MIN_VIEW_HEIGHT),
            "SQL text height at {width} px: {editor:?} viewport={viewport:?} pane={pane:?} toolbar={toolbar:?}"
        );
        assert_eq!(editor.size.height, viewport.size.height);
        assert!(editor.bottom() <= toolbar.top() && toolbar.bottom() <= pane.bottom());
        assert_eq!(toolbar.size.height, px(26.));
        for key in ["sqlite-run", "sqlite-run-script", "sqlite-explain", "sqlite-check-sql", "sqlite-sql-actions-menu"] {
            let bounds = cx.debug_bounds(key).unwrap();
            let visible = control(cx, key).unwrap_or_else(|| panic!("missing action {key} at {width} px"));
            // The accessibility child sits inside the button's one-pixel border.
            assert!(
                visible.size.width >= bounds.size.width - px(2.) && visible.size.height >= bounds.size.height - px(2.),
                "clipped action {key} at {width} px"
            );
        }
    }
    click(cx, "sqlite-run");
    page.read_with(cx, |page, _| {
        assert_eq!(page.tabs.active().unwrap().state.rows_output().unwrap().snapshot.preview.rows, [vec![Cell::Integer(42)]]);
    });
}

#[gpui::test]
fn native_sqlite_reveals_active_document_in_an_overflowing_tab_strip(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let fixture = tempfile::tempdir().unwrap();
    let path = fixture.path().join("inventory.sqlite");
    let db = rusqlite::Connection::open(&path).unwrap();
    for index in 0..8 {
        db.execute_batch(&format!("CREATE TABLE inventory_distribution_summary_{index:02}(id INTEGER PRIMARY KEY);")).unwrap();
    }
    drop(db);

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.chrome.panel = Some(Panel::Explorer);
        window.dispatch_action(Box::new(OpenDatabaseManager), cx);
        window.dispatch_action(Box::new(ShowExplorer), cx);
    });
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| page.load(path, window, cx));
    cx.run_until_parked();
    let sql_one = page.read_with(cx, |page, _| page.tabs.active().unwrap().id);
    for index in 0..8 {
        page.update_in(cx, |page, window, cx| page.open_relation(index, window, cx));
        cx.run_until_parked();
    }
    let (last, previous) = page.read_with(cx, |page, _| (page.tabs.tabs()[8].id, page.tabs.tabs()[7].id));
    let tab_bounds = |cx: &mut gpui::VisualTestContext, id| {
        workbench.update_in(cx, |_, window, cx| crate::a11y_controls::bounds_of(cx, window, "Database Manager", &format!("sqlite-tab-{id}")))
    };
    let assert_revealed = |cx: &mut gpui::VisualTestContext, active, minimum_width| {
        assert_eq!(page.read_with(cx, |page, _| page.tabs.active().unwrap().id), active);
        let tab = tab_bounds(cx, active).unwrap_or_else(|| panic!("active SQLite tab {active} should be visible and reachable"));
        let add = cx.debug_bounds("sqlite-new-sql").expect("new SQL button remains visible");
        let strip = cx.debug_bounds("sqlite-tab-strip").unwrap();
        let close = workbench.update_in(cx, |_, window, cx| crate::a11y_controls::bounds_of(cx, window, "Database Manager", &format!("sqlite-close-{active}")));
        assert!(tab.size.width >= px(minimum_width), "active tab must not be clipped");
        assert!(close.is_some_and(|close| close.size.width >= px(17.)), "closed tab clipped id={active:?}, strip={strip:?} tab={tab:?} close={close:?}");
        assert!(tab.left() >= strip.left() && tab.right() <= add.left() && add.right() <= strip.right());
    };
    assert_revealed(cx, last, 155.);
    assert!(tab_bounds(cx, sql_one).is_none(), "the initial SQL tab should overflow the narrow strip");

    page.update_in(cx, |page, window, _| window.focus(&page.tab_focus));
    for (key, id, width) in [("home", sql_one, 50.), ("left", last, 155.), ("right", sql_one, 50.), ("end", last, 155.), ("delete", previous, 155.)] {
        cx.simulate_keystrokes(key);
        cx.run_until_parked();
        assert_revealed(cx, id, width);
    }
    let add = cx.debug_bounds("sqlite-new-sql").unwrap();
    cx.simulate_click(add.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    let sql_two = page.read_with(cx, |page, _| {
        let tab = page.tabs.active().unwrap();
        assert_eq!(tab.state.sql.as_ref().unwrap().number, 2);
        tab.id
    });
    assert_revealed(cx, sql_two, 50.);
    assert!(page.update_in(cx, |page, window, cx| page.active_sql().unwrap().focus_handle(cx).is_focused(window)));
    cx.simulate_resize(gpui::size(px(900.), px(780.)));
    page.update_in(cx, |page, window, _| window.focus(&page.tab_focus));
    cx.simulate_keystrokes("end");
    cx.run_until_parked();
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    cx.run_until_parked();
    assert_revealed(cx, sql_two, 50.);
}

#[gpui::test]
fn native_sqlite_empty_sql_result_keeps_columns_export_and_grid(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let fixture = tempfile::tempdir().unwrap();
    let path = fixture.path().join("empty-result.sqlite");
    rusqlite::Connection::open(&path).unwrap().execute_batch("CREATE TABLE sample(id INTEGER); INSERT INTO sample VALUES (42)").unwrap();
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| page.load(path, window, cx));
    cx.run_until_parked();
    let run = |cx: &mut gpui::VisualTestContext, sql: &str| {
        page.update_in(cx, |page, window, cx| {
            page.active_sql().unwrap().update(cx, |field, cx| field.set_text(sql, cx));
            page.run_sql(window, cx);
        });
        cx.run_until_parked();
    };
    let status = |cx: &mut gpui::VisualTestContext, label: &str| {
        let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
        let tree = snapshot.to_tree();
        tree.nodes
            .iter()
            // A query's count is followed by its run time ("1 row · 3 ms"), which differs on every run.
            .find(|(_, node)| {
                node.role() == accesskit::Role::Status && node.label().is_some_and(|text| text == label || text.starts_with(&format!("{label} · ")))
            })
            .map(|(id, node)| (*id, node.live(), node.is_live_atomic(), tree.focus == *id))
    };
    let count = |cx: &mut gpui::VisualTestContext, selector, label| {
        assert!(cx.debug_bounds(selector).is_some(), "{selector} should be painted");
        let (id, live, atomic, focused) = status(cx, label).expect("the result count should be an accessible status");
        assert_eq!((live, atomic, focused), (Some(accesskit::Live::Polite), true, false));
        id
    };
    let empty_label = "The query returned no rows.";
    assert!(status(cx, empty_label).is_none(), "the initial editor has not run a query");
    run(cx, "SELECT id AS sample_value FROM sample WHERE 0");
    assert!(status(cx, empty_label).is_some());
    let rows_id = count(cx, "sqlite-row-count", "0 rows");
    let grid = cx.debug_bounds("sqlite-grid-scroll").expect("the empty result retains its grid");
    let empty = cx.debug_bounds("sql-result-empty").expect("the empty state is drawn");
    assert!(grid.contains(&empty.center()) && empty.top() > grid.top());
    page.read_with(cx, |page, _| {
        let preview = &page.tabs.active().unwrap().state.displayed_output().unwrap().snapshot.preview;
        assert_eq!(preview.columns, ["sample_value"]);
        assert!(preview.rows.is_empty());
        assert!(page.export_intent().is_some());
    });
    run(cx, "SELECT id AS sample_value FROM sample");
    assert!(status(cx, empty_label).is_none());
    assert!(cx.debug_bounds("sqlite-cell-0-0").is_some());
    assert_eq!(count(cx, "sqlite-row-count", "1 row"), rows_id);

    page.update_in(cx, |page, window, cx| page.execute_sql(QueryMode::Plan, window, cx));
    cx.run_until_parked();
    let plan_id = count(cx, "sqlite-plan-row-count", "1 row");
    assert_ne!(plan_id, rows_id);
    assert!(cx.debug_bounds("database-plan-tree").is_some());
    let toggle_plan = |cx: &mut gpui::VisualTestContext| {
        let toggle = cx.debug_bounds("database-plan-mode").expect("visual/raw plan control");
        cx.simulate_click(toggle.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    toggle_plan(cx);
    assert!(cx.debug_bounds("sqlite-plan-grid").is_some());
    assert_eq!(count(cx, "sqlite-plan-row-count", "1 row"), plan_id);
    toggle_plan(cx);
    assert!(cx.debug_bounds("database-plan-tree").is_some());

    page.update_in(cx, |page, window, cx| {
        page.active_sql().unwrap().update(cx, |field, cx| {
            field.set_text("WITH selected AS MATERIALIZED (SELECT id FROM sample) SELECT id FROM selected", cx);
        });
        page.execute_sql(QueryMode::Plan, window, cx);
    });
    cx.run_until_parked();
    let plan_items = |cx: &mut gpui::VisualTestContext| {
        let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
        snapshot
            .to_tree()
            .nodes
            .into_iter()
            .filter(|(_, node)| node.role() == accesskit::Role::TreeItem)
            .filter_map(|(_, node)| Some((node.label()?.to_owned(), node.is_selected(), node.is_expanded())))
            .collect::<Vec<_>>()
    };
    let tree = cx.debug_bounds("database-plan-tree").expect("plan tree is painted");
    cx.simulate_click(gpui::point(tree.left() + px(46.), tree.top() + px(14.)), gpui::Modifiers::none());
    cx.simulate_keystrokes("left");
    cx.run_until_parked();
    let items = plan_items(cx);
    assert!(items.iter().any(|(name, selected, expanded)| name == "MATERIALIZE selected" && *selected == Some(true) && *expanded == Some(false)));
    assert!(!items.iter().any(|(name, _, _)| name == "SCAN sample"));
    cx.simulate_keystrokes("right down");
    cx.run_until_parked();
    assert!(plan_items(cx).iter().any(|(name, selected, _)| name == "SCAN sample" && *selected == Some(true)));
    run(cx, &dense_preview_query());
    assert_eq!(count(cx, "sqlite-row-count", "200 rows shown · more available · 8 more columns"), rows_id);

    page.update_in(cx, |page, window, cx| page.open_relation(0, window, cx));
    cx.run_until_parked();
    let table_id = count(cx, "sqlite-table-row-count", "1 row");
    assert_ne!(table_id, rows_id);
    assert_ne!(table_id, plan_id);

    let _turkish = crate::i18n::LangGuard::set("tr");
    page.update_in(cx, |page, window, cx| page.new_sql(window, cx));
    run(cx, &dense_preview_query());
    count(cx, "sqlite-row-count", "200 satır gösteriliyor · devamı var · 8 sütun daha");
}

#[gpui::test]
fn native_sqlite_binds_parameters_to_the_selected_document_and_file(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let fixture = tempfile::tempdir().unwrap();
    let path = fixture.path().join("parameters.sqlite");
    rusqlite::Connection::open(&path).unwrap().execute_batch("CREATE TABLE sample(code TEXT UNIQUE); INSERT INTO sample VALUES ('O''Reilly; two')").unwrap();
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| page.load(path.clone(), window, cx));
    cx.run_until_parked();
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let draft = |cx: &mut gpui::VisualTestContext, sql: &str| {
        page.update_in(cx, |page, window, cx| {
            let field = page.active_sql().unwrap();
            field.update(cx, |field, cx| field.set_text_at_end(sql, cx));
            window.focus(&field.focus_handle(cx));
        });
        cx.run_until_parked();
    };
    let has_prompt = |cx: &gpui::VisualTestContext| page.read_with(cx, |page, _| page.tabs.active().unwrap().state.sql.as_ref().unwrap().parameters.is_some());
    let status_visible = |cx: &mut gpui::VisualTestContext, message: &str| {
        let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
        snapshot.to_tree().nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Status && node.label() == Some(message))
    };
    let home_run = if cfg!(target_os = "macos") { "home cmd-enter" } else { "home ctrl-enter" };
    let first = "SELECT {{code}} AS supplied, code AS stored, {{maybe}} AS optional FROM sample WHERE code = {{code}};";
    let script = format!("{first}\nSELECT 200 AS wrong_statement;");
    draft(cx, &script);
    cx.simulate_keystrokes(home_run);
    cx.run_until_parked();
    assert!(has_prompt(cx));

    cx.write_to_clipboard(gpui::ClipboardItem::new_string("a\tb".into()));
    cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-v" } else { "ctrl-v" });
    cx.run_until_parked();
    let invalid = "SQL parameter values must be single-line text without tabs or control characters.";
    assert!(status_visible(cx, invalid));
    cx.simulate_input("O'Reilly; two");
    assert!(!status_visible(cx, invalid));
    click(cx, "sqlite-sql-parameter-null-1");
    click(cx, "sqlite-sql-parameters-run");
    page.read_with(cx, |page, cx| {
        let state = &page.tabs.active().unwrap().state;
        let output = state.displayed_output().unwrap();
        assert_eq!(output.statement.as_deref(), Some(first));
        assert_eq!(output.snapshot.preview.columns, ["supplied", "stored", "optional"]);
        let text = Cell::Text { value: "O'Reilly; two".into(), complete: true };
        assert_eq!(output.snapshot.preview.rows, [vec![text.clone(), text, Cell::Null]]);
        assert_eq!(output.parameters, ["code", "maybe"]);
        assert!(page.export_intent().is_some());
        assert_eq!(page.history.entries(), [first]);
        assert_eq!(page.active_sql().unwrap().read(cx).text(), script);
    });

    let export_parameters = |cx: &mut gpui::VisualTestContext, format: &str| {
        click(cx, "sqlite-export");
        cx.simulate_input(format);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(page.read_with(cx, |page, _| page.export_parameters.is_some()));
        assert!(!cx.did_prompt_for_new_path());
    };
    let full_query = "WITH RECURSIVE tally(n) AS (VALUES(1) UNION ALL SELECT n + 1 FROM tally WHERE n < 251) SELECT n AS row_id, {{tag}} AS label, {{missing}} AS missing FROM tally ORDER BY n;";
    draft(cx, full_query);
    click(cx, "sqlite-run");
    cx.simulate_input("preview only");
    click(cx, "sqlite-sql-parameter-null-1");
    click(cx, "sqlite-sql-parameters-run");
    page.read_with(cx, |page, _| {
        let preview = &page.tabs.active().unwrap().state.displayed_output().unwrap().snapshot.preview;
        assert!(preview.more_rows);
    });

    let output = fixture.path().join("bound.jsonl");
    export_parameters(cx, "JSON Lines");
    cx.simulate_input("fresh export; 'value'");
    click(cx, "export-sql-parameter-null-1");
    click(cx, "export-sql-parameters-run");
    assert!(cx.did_prompt_for_new_path());
    cx.simulate_new_path_selection(|_| Some(output.clone()));
    cx.run_until_parked();
    let contents = std::fs::read_to_string(output).unwrap();
    let rows = contents.lines().map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap()).collect::<Vec<_>>();
    assert_eq!(rows.len(), 251);
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(*row, serde_json::json!({"row_id": index + 1, "label": "fresh export; 'value'", "missing": null}));
    }

    export_parameters(cx, "CSV");
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.export_parameters.is_none()));
    assert!(!cx.did_prompt_for_new_path());
    assert!(!std::fs::read_dir(fixture.path()).unwrap().any(|entry| entry.unwrap().file_name().to_string_lossy().starts_with(".dataflect-export")));

    export_parameters(cx, "JSON Lines");
    cx.simulate_input("discard on module disable");
    click(cx, "export-sql-parameters-run");
    assert!(cx.did_prompt_for_new_path());
    cx.update(|_, cx| cx.update_global::<Settings, _>(|settings, _| settings.database_enabled = false));
    cx.run_until_parked();
    cx.update(|_, cx| cx.update_global::<Settings, _>(|settings, _| settings.database_enabled = true));
    cx.run_until_parked();
    let abandoned = fixture.path().join("module-disabled.jsonl");
    cx.simulate_new_path_selection(|_| Some(abandoned.clone()));
    cx.run_until_parked();
    assert!(!abandoned.exists(), "the save reply cannot revive values from a disabled module");

    let plan = "SELECT code FROM sample WHERE code = {{code}};";
    draft(cx, plan);
    click(cx, "sqlite-explain");
    assert!(has_prompt(cx));
    cx.simulate_input("no matching rows");
    click(cx, "sqlite-sql-parameters-run");
    page.read_with(cx, |page, _| {
        let state = &page.tabs.active().unwrap().state;
        let output = &state.shown_plan().unwrap().output;
        assert!(
            output.snapshot.preview.rows.iter().flatten().any(|cell| { matches!(cell, Cell::Text { value, .. } if value.contains("USING COVERING INDEX")) })
        );
        assert_eq!(page.history.entries(), [full_query, first]);
    });

    draft(cx, &script);
    cx.simulate_keystrokes(home_run);
    cx.run_until_parked();
    assert!(has_prompt(cx));
    cx.simulate_input("discarded");
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(!has_prompt(cx));
    page.read_with(cx, |page, _| assert!(page.tabs.active().unwrap().state.showing_plan));

    cx.simulate_keystrokes(home_run);
    cx.run_until_parked();
    assert!(has_prompt(cx));
    page.update_in(cx, |page, window, cx| window.focus(&page.active_sql().unwrap().focus_handle(cx)));
    cx.simulate_keystrokes("end");
    click(cx, "sqlite-sql-parameters-run");
    assert!(!has_prompt(cx));
    assert!(status_visible(cx, "SQL changed. Run it again to review its parameters."));

    cx.simulate_keystrokes(home_run);
    cx.run_until_parked();
    assert!(has_prompt(cx));
    cx.simulate_input("discarded when disabled");
    cx.update(|_, cx| cx.update_global::<Settings, _>(|settings, _| settings.database_enabled = false));
    cx.run_until_parked();
    assert!(!has_prompt(cx));
    cx.update(|_, cx| cx.update_global::<Settings, _>(|settings, _| settings.database_enabled = true));
    cx.run_until_parked();
    assert!(!has_prompt(cx));
    draft(cx, &script);
    cx.simulate_keystrokes(home_run);
    cx.run_until_parked();
    assert!(has_prompt(cx));
    std::fs::rename(&path, fixture.path().join("replaced.sqlite")).unwrap();
    rusqlite::Connection::open(&path).unwrap().execute_batch("CREATE TABLE sample(code TEXT)").unwrap();
    click(cx, "sqlite-sql-parameters-run");
    assert!(!has_prompt(cx));
    assert!(status_visible(cx, "The SQLite file changed. Open it again."));
    page.read_with(cx, |page, _| {
        assert!(page.tabs.active().unwrap().state.showing_plan);
        assert_eq!(page.history.entries(), [full_query, first]);
    });
}

#[gpui::test]
fn native_sqlite_browse_rejects_replacement_of_the_open_database(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let fixture = tempfile::tempdir().unwrap();
    let path = fixture.path().join("inventory.sqlite");
    let create = |id| {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection.execute_batch("CREATE TABLE inventory(id INTEGER PRIMARY KEY);").unwrap();
        connection.execute("INSERT INTO inventory VALUES (?)", [id]).unwrap();
    };
    create(42i64);

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };

    page.update_in(cx, |page, window, cx| page.load(path.clone(), window, cx));
    cx.run_until_parked();
    click(cx, "sqlite-relation-0");
    let rendered = |cx: &mut gpui::VisualTestContext| {
        page.read_with(cx, |page, _| {
            let state = &page.tabs.active().unwrap().state;
            let output = state.rows_output().unwrap();
            (output.revision, output.snapshot.preview.rows.clone(), state.error.clone())
        })
    };
    assert_eq!(rendered(cx).1, [vec![Cell::Integer(42)]]);

    rusqlite::Connection::open(&path).unwrap().execute("UPDATE inventory SET id=43", []).unwrap();
    click(cx, "sqlite-browse-refresh");
    let (revision, rows, error) = rendered(cx);
    assert_eq!(rows, [vec![Cell::Integer(43)]]);
    assert_eq!(error, None);

    std::fs::rename(&path, fixture.path().join("original.sqlite")).unwrap();
    create(99);
    click(cx, "sqlite-browse-refresh");
    let (rejected_revision, rejected_rows, error) = rendered(cx);
    assert_eq!(rejected_revision, revision, "the replacement must not publish a new preview revision");
    assert_eq!(rejected_rows, rows);
    assert_eq!(error.as_deref(), Some("The SQLite file changed. Open it again."));

    page.update_in(cx, |page, window, cx| page.load(path.clone(), window, cx));
    cx.run_until_parked();
    click(cx, "sqlite-relation-0");
    let (_, rows, error) = rendered(cx);
    assert_eq!(rows, [vec![Cell::Integer(99)]]);
    assert_eq!(error, None);
}

#[gpui::test]
fn native_sqlite_binds_typed_parameters_for_run_and_export(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let folder = tempfile::tempdir().unwrap();
    let path = folder.path().join("typed.sqlite");
    rusqlite::Connection::open(&path).unwrap().execute_batch("CREATE TABLE sample(id INTEGER)").unwrap();
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| page.load(path, window, cx));
    cx.run_until_parked();
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let counts = "SELECT typeof({{whole}}) AS whole_type, {{whole}} AS whole_value, typeof({{fraction}}) AS fraction_type, {{fraction}} AS fraction_value, typeof({{flag}}) AS flag_type, {{flag}} AS flag_value";
    page.update_in(cx, |page, window, cx| {
        page.active_sql().unwrap().update(cx, |field, cx| field.set_text(counts, cx));
        page.run_sql(window, cx);
    });
    cx.run_until_parked();
    click(cx, "sqlite-sql-parameter-kind-0");
    cx.simulate_keystrokes("right enter");
    cx.run_until_parked();
    click(cx, "sqlite-sql-parameter-value-0");
    cx.simulate_input("9223372036854775808");
    let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
    assert!(
        snapshot
            .to_tree()
            .nodes
            .iter()
            .any(|(_, node)| { node.role() == accesskit::Role::Button && node.label() == Some("Run with parameters") && node.is_disabled() })
    );
    let select_all = if cfg!(target_os = "macos") { "cmd-a" } else { "ctrl-a" };
    cx.simulate_keystrokes(select_all);
    cx.simulate_input("-9223372036854775808");
    click(cx, "sqlite-sql-parameter-kind-1");
    click(cx, "sqlite-sql-parameter-kind-1-real");
    click(cx, "sqlite-sql-parameter-value-1");
    cx.simulate_input("0.125");
    click(cx, "sqlite-sql-parameter-kind-2");
    click(cx, "sqlite-sql-parameter-kind-2-boolean");
    click(cx, "sqlite-sql-parameter-value-2");
    cx.simulate_input("true");
    click(cx, "sqlite-sql-parameters-run");
    page.read_with(cx, |page, _| {
        let result = page.tabs.active().unwrap().state.displayed_output().unwrap();
        let text = |value: &str| Cell::Text { value: value.into(), complete: true };
        assert_eq!(
            result.snapshot.preview.rows,
            [vec![text("integer"), Cell::Integer(i64::MIN), text("real"), Cell::Real(0.125), text("integer"), Cell::Integer(1)]]
        );
        assert_eq!(page.history.entries(), [counts]);
    });

    click(cx, "sqlite-export");
    cx.simulate_input("JSON Lines");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    for (type_button, choice, field, value) in [
        ("export-sql-parameter-kind-0", "export-sql-parameter-kind-0-integer", "export-sql-parameter-value-0", "9223372036854775807"),
        ("export-sql-parameter-kind-1", "export-sql-parameter-kind-1-real", "export-sql-parameter-value-1", "-0.125"),
        ("export-sql-parameter-kind-2", "export-sql-parameter-kind-2-boolean", "export-sql-parameter-value-2", "false"),
    ] {
        click(cx, type_button);
        click(cx, choice);
        click(cx, field);
        cx.simulate_input(value);
    }
    click(cx, "export-sql-parameters-run");
    assert!(cx.did_prompt_for_new_path());
    let output = folder.path().join("typed.jsonl");
    cx.simulate_new_path_selection(|_| Some(output.clone()));
    cx.run_until_parked();
    let result: serde_json::Value = serde_json::from_str(std::fs::read_to_string(output).unwrap().trim()).unwrap();
    assert_eq!(
        result,
        serde_json::json!({
            "whole_type": "integer", "whole_value": i64::MAX,
            "fraction_type": "real", "fraction_value": -0.125,
            "flag_type": "integer", "flag_value": 0,
        })
    );
}

#[gpui::test]
fn native_sqlite_runs_read_only_scripts_and_keeps_independent_results(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let fixture = tempfile::tempdir().unwrap();
    let path = fixture.path().join("script.sqlite");
    let database = rusqlite::Connection::open(&path).unwrap();
    database.execute_batch("CREATE TABLE sample(id INTEGER NOT NULL); INSERT INTO sample VALUES (42)").unwrap();
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| page.load(path, window, cx));
    cx.run_until_parked();
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let draft = |cx: &mut gpui::VisualTestContext, source: &str| {
        page.update_in(cx, |page, window, cx| {
            let field = page.active_sql().expect("active SQLite SQL editor");
            field.update(cx, |field, cx| field.set_text(source, cx));
            window.focus(&field.focus_handle(cx));
        });
        cx.run_until_parked();
    };
    let result = |cx: &gpui::VisualTestContext| {
        page.read_with(cx, |page, _| {
            let state = &page.tabs.active().unwrap().state;
            let script = state.results.as_ref().unwrap().selection(true);
            let output = state.displayed_output().unwrap();
            (script.active, script.count, output.snapshot.preview.rows.clone(), output.revision, output.cell)
        })
    };
    let script_status = |cx: &mut gpui::VisualTestContext, label: &str| {
        let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
        let Some((id, status)) = tree.nodes.iter().find(|(_, node)| node.role() == accesskit::Role::Status && node.label() == Some(label)) else {
            return false;
        };
        assert_eq!(status.live(), Some(accesskit::Live::Polite));
        assert!(status.is_live_atomic());
        assert_ne!(*id, tree.focus);
        true
    };
    draft(cx, "SELECT id AS first_value FROM sample; SELECT 84 AS second_value; SELECT 126 AS final_value;");
    click(cx, "sqlite-run-script");
    let (initial, count, rows, first, _) = result(cx);
    assert_eq!((initial, count, rows), (0, 3, vec![vec![Cell::Integer(42)]]));
    page.read_with(cx, |page, _| {
        let script = page.tabs.active().unwrap().state.results.as_ref().unwrap();
        let statements = script.iter().rev().map(|result| result.output.statement.as_ref().unwrap()).collect::<Vec<_>>();
        assert_eq!(page.history.entries().iter().collect::<Vec<_>>(), statements);
    });
    let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
    let tree = snapshot.to_tree();
    assert!(tree.nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Status && node.label() == Some("Result 1 of 3")));
    assert!(tree.nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Button && node.label() == Some("Previous result") && node.is_disabled()));
    let strip = cx.debug_bounds("sql-results-selector").unwrap();
    let third = cx.debug_bounds("sql-result-tab-2").unwrap();
    assert!(third.right() <= strip.right() - px(52.), "third tab {third:?} must fit in {strip:?}");
    click(cx, "sql-result-tab-2");
    assert_eq!(result(cx).2, vec![vec![Cell::Integer(126)]]);
    click(cx, "sql-result-tab-0");
    assert_eq!(result(cx).2, vec![vec![Cell::Integer(42)]]);
    assert_eq!(first_sqlite_grid_cell_width(cx), px(COLUMN_WIDTH));
    set_sqlite_grid_column_width(&workbench, cx, "first_value", 236.);
    assert_eq!(first_sqlite_grid_cell_width(cx), px(236.));
    click(cx, "sqlite-run-script");
    assert_ne!(result(cx).3, first);
    assert_eq!(first_sqlite_grid_cell_width(cx), px(236.), "rerunning a script keeps widths for each matching result shape");
    click(cx, "sqlite-cell-0-0");
    click(cx, "sql-result-next");
    let (active, count, rows, second, cell) = result(cx);
    assert_eq!((active, count, rows, cell), (1, 3, vec![vec![Cell::Integer(84)]], None));
    assert_ne!(second, first);
    assert_eq!(first_sqlite_grid_cell_width(cx), px(COLUMN_WIDTH), "each script result starts with its own column widths");
    cx.simulate_keystrokes("right");
    cx.run_until_parked();
    assert_eq!(result(cx).2, vec![vec![Cell::Integer(126)]]);
    for _ in 0..2 {
        cx.simulate_keystrokes("left");
        cx.run_until_parked();
    }
    assert_eq!(result(cx).4, Some(cells::CellPosition::default()), "each result keeps its own cell selection");
    assert_eq!(first_sqlite_grid_cell_width(cx), px(236.), "returning to a script result restores its width");

    click(cx, "sql-result-next");
    let previous = result(cx);
    click(cx, "sqlite-copy-preview");
    assert!(cx.read_from_clipboard().and_then(|item| item.text()).is_some_and(|text| text.contains("\"second_value\"\r\n\"84\"")));
    let history = page.read_with(cx, |page, _| page.history.entries().to_vec());
    draft(cx, "SELECT 1000; INSERT INTO sample(id) VALUES (999);");
    page.update_in(cx, |page, window, cx| page.run_sql_script(window, cx));
    cx.update(|window, cx| window.draw(cx).clear());
    assert!(script_status(cx, "Processing SQL script…"));
    assert!(!script_status(cx, "Running SQL script…"));
    assert!(!script_status(cx, "Running SQL…"));
    assert!(page.update_in(cx, |page, window, cx| page.active_sql().unwrap().focus_handle(cx).is_focused(window)));
    cx.run_until_parked();
    assert!(script_status(cx, "Statement 2 is unsupported in a read-only script."));
    assert!(!script_status(cx, "Processing SQL script…"));
    assert!(!script_status(cx, "Running SQL script…"));
    assert_eq!(result(cx), previous, "a rejected statement preserves the exact selected previous result");
    assert_eq!(page.read_with(cx, |page, _| page.history.entries().to_vec()), history);
    assert_eq!(database.query_row("SELECT id FROM sample", [], |row| row.get::<_, i64>(0)).unwrap(), 42);
    assert_eq!(database.query_row("SELECT COUNT(*) FROM sample", [], |row| row.get::<_, i64>(0)).unwrap(), 1);

    let slow_script = "SELECT 1000; WITH RECURSIVE counter(n) AS \
                       (VALUES(1) UNION ALL SELECT n+1 FROM counter WHERE n<1000000000) SELECT max(n) FROM counter;";
    draft(cx, slow_script);
    page.update(cx, |page, _| page.run_sql_off_executor_for_test = true);
    cx.executor().allow_parking();
    click(cx, "sqlite-run-script");
    wait_for_off_thread_sql(cx, |cx| script_status(&mut cx.clone(), "Running SQL script…"));
    assert!(!script_status(cx, "Processing SQL script…"));
    assert!(page.read_with(cx, |page, _| page.busy && page.query_cancel.is_some()));
    click(cx, "sqlite-cancel-query");
    wait_for_off_thread_sql(cx, |cx| page.read_with(cx, |page, _| !page.busy && page.query_cancel.is_none()));
    cx.executor().forbid_parking();
    assert_eq!(result(cx), previous, "cancelling the later statement publishes no incomplete results");
    page.read_with(cx, |page, cx| {
        assert_eq!(page.info.as_deref(), Some("Query cancelled."));
        assert_eq!(page.active_sql().unwrap().read(cx).text(), slow_script);
    });
}

#[gpui::test]
fn native_sqlite_script_binds_one_form_and_reprompts_for_the_exported_statement(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let fixture = tempfile::tempdir().unwrap();
    let path = fixture.path().join("bound-script.sqlite");
    rusqlite::Connection::open(&path).unwrap().execute_batch("CREATE TABLE sample(id INTEGER)").unwrap();
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| page.load(path, window, cx));
    cx.run_until_parked();
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let first = "SELECT {{shared}} AS previous, {{shared}} AS repeated;";
    let second = "SELECT {{latest}} AS latest, {{shared}} AS shared;";
    let script = format!("{first}\n{second}");
    page.update_in(cx, |page, _, cx| page.active_sql().unwrap().update(cx, |field, cx| field.set_text(&script, cx)));
    cx.run_until_parked();
    click(cx, "sqlite-run-script");
    let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
    assert!(snapshot.to_tree().nodes.iter().any(|(_, node)| { node.role() == accesskit::Role::Button && node.label() == Some("Run script with parameters") }));
    assert!(cx.debug_bounds("sqlite-sql-parameter-value-2").is_none());
    for (field, value) in [("sqlite-sql-parameter-value-0", "O'Reilly; SELECT 99"), ("sqlite-sql-parameter-value-1", "latest value")] {
        click(cx, field);
        cx.simulate_input(value);
    }
    click(cx, "sqlite-sql-parameters-run");
    page.read_with(cx, |page, cx| {
        let results: Vec<_> = page.tabs.active().unwrap().state.results.as_ref().unwrap().iter().collect();
        let text = |value: &str| Cell::Text { value: value.into(), complete: true };
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].output.parameters, ["shared"]);
        assert_eq!(results[0].output.snapshot.preview.rows, [vec![text("O'Reilly; SELECT 99"), text("O'Reilly; SELECT 99")]]);
        assert_eq!(results[1].output.parameters, ["latest", "shared"]);
        assert_eq!(results[1].output.snapshot.preview.rows, [vec![text("latest value"), text("O'Reilly; SELECT 99")]]);
        assert_eq!(page.history.entries(), [second, first]);
        assert_eq!(page.active_sql().unwrap().read(cx).text(), script);
    });

    click(cx, "sqlite-export");
    cx.simulate_input("JSON Lines");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(cx.debug_bounds("export-sql-parameter-value-1").is_none());
    click(cx, "export-sql-parameter-value-0");
    cx.simulate_input("fresh export input");
    click(cx, "export-sql-parameters-run");
    assert!(cx.did_prompt_for_new_path());
    let output = fixture.path().join("bound-script.jsonl");
    cx.simulate_new_path_selection(|_| Some(output.clone()));
    cx.run_until_parked();
    let result: serde_json::Value = serde_json::from_str(std::fs::read_to_string(output).unwrap().trim()).unwrap();
    assert_eq!(result, serde_json::json!({"previous": "fresh export input", "repeated": "fresh export input"}));
}
#[gpui::test]
fn native_sqlite_follows_a_composite_foreign_key_from_the_row_inspector(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("related.sqlite");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE parents (tenant INTEGER, code TEXT COLLATE NOCASE, name TEXT, PRIMARY KEY (tenant, code));
             CREATE TABLE children (id INTEGER PRIMARY KEY, tenant INTEGER, code TEXT, FOREIGN KEY (tenant, code) REFERENCES parents);
             INSERT INTO parents VALUES (1, 'A%_', 'wrong tenant'), (2, 'A%_', 'matched parent');
             INSERT INTO children VALUES (1, 2, 'a%_');",
        )
        .unwrap();
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let center = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted")).center();
        cx.simulate_click(center, gpui::Modifiers::none());
        cx.run_until_parked();
    };
    click(cx, "sqlite-open");
    cx.simulate_path_selection(Some(vec![path]));
    cx.run_until_parked();
    click(cx, "database-open-object");
    cx.simulate_input("main.children");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    click(cx, "sqlite-inspect-row");
    click(cx, "database-row-follow");
    assert_eq!(page.read_with(cx, |page, cx| page.a11y_picker().unwrap().read(cx).labels()), ["\"main\".\"parents\" · \"tenant\", \"code\""]);
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        let state = &page.tabs.active().unwrap().state;
        assert!(state.error.is_none(), "{:?}", state.error);
        let output = state.rows_output().expect("related record result");
        assert_eq!(
            output.snapshot.preview.rows,
            [vec![Cell::Integer(2), Cell::Text { value: "A%_".into(), complete: true }, Cell::Text { value: "matched parent".into(), complete: true },]]
        );
        assert_eq!(output.parameters, ["key_1", "key_2"]);
    });
    click(cx, "database-schema-diagram");
    assert!(cx.debug_bounds("database-schema-er").is_some());
    cx.simulate_input("children");
    cx.run_until_parked();
    let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    assert!(tree.nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Button && node.label() == Some(r#"→ "main"."parents""#)));
    click(cx, "database-er-link-1");
    let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    assert!(tree.nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Heading && node.label() == Some("\"main\".\"parents\"")));
    assert!(tree.nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Button && node.label() == Some(r#"← "main"."children""#)));
    click(cx, "database-schema-er-open-data");
    page.read_with(cx, |page, _| {
        assert!(page.schema_diagram.is_none());
        let tab = page.tabs.active().unwrap();
        assert!(matches!(&tab.kind, tabs::TabKind::Data(relation) if relation.name == "parents"));
        assert_eq!(tab.state.rows_output().unwrap().snapshot.preview.rows.len(), 2);
    });
}

#[gpui::test]
fn native_sqlite_compact_catalog_follows_visible_rows_and_keeps_keyboard_focus(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let scratch = tempfile::tempdir().expect("disposable SQLite catalog");
    let path = scratch.path().join("compact.sqlite");
    let connection = rusqlite::Connection::open(&path).unwrap();
    for index in 0..24 {
        connection.execute_batch(&format!("CREATE TABLE item_{index:02}(id INTEGER PRIMARY KEY); INSERT INTO item_{index:02} VALUES ({index});")).unwrap();
    }
    connection.execute_batch("CREATE TABLE target_only(id INTEGER PRIMARY KEY); INSERT INTO target_only VALUES (42);").unwrap();

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.chrome.panel = None;
        window.dispatch_action(Box::new(OpenDatabaseManager), cx);
    });
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let layout = |cx: &mut gpui::VisualTestContext| {
        let catalog = cx.debug_bounds("sqlite-catalog").expect("compact catalog");
        let tabs = cx.debug_bounds("sqlite-tab-strip").expect("document tabs");
        let grid = cx.debug_bounds("sqlite-grid-scroll").expect("data grid");
        assert!(catalog.right() <= tabs.left() + px(1.), "the compact catalog overlaps the document tabs");
        (catalog.size.height, grid.size.height)
    };
    let search_focused = |cx: &mut gpui::VisualTestContext| page.update_in(cx, |page, window, cx| page.filter.focus_handle(cx).is_focused(window));
    let search = |cx: &mut gpui::VisualTestContext, query: &str, expected: usize| {
        assert!(search_focused(cx), "the catalog search must keep keyboard focus");
        cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-a" } else { "ctrl-a" });
        cx.simulate_input(query);
        cx.run_until_parked();
        assert_eq!(page.read_with(cx, |page, _| page.matches.len()), expected);
        assert!(search_focused(cx), "changing catalog height must keep keyboard focus");
    };

    click(cx, "sqlite-open");
    cx.simulate_path_selection(Some(vec![path]));
    cx.run_until_parked();
    click(cx, "sqlite-relation-0");
    let (many_height, many_grid) = layout(cx);

    page.update_in(cx, |page, window, cx| window.focus(&page.filter.focus_handle(cx)));
    search(cx, "item_", 24);
    assert_eq!(layout(cx).0, many_height, "the large catalog must stop growing");
    cx.simulate_keystrokes("tab");
    cx.run_until_parked();
    assert!(page.update_in(cx, |page, window, _| page.catalog_focus.is_focused(window)), "Tab should reach the result list");
    for _ in 0..23 {
        cx.simulate_keystrokes("down");
    }
    cx.run_until_parked();
    let last = cx.debug_bounds("sqlite-relation-23").expect("arrow navigation should scroll the last matching table into view");
    assert!(last.bottom() <= cx.debug_bounds("sqlite-catalog").unwrap().bottom() + px(1.));
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| matches!(&page.tabs.active().unwrap().kind, TabKind::Data(relation) if relation.name == "item_23")));

    cx.simulate_keystrokes("shift-tab");
    cx.run_until_parked();
    search(cx, "main.\"target_only\"", 1);
    let (one_height, one_grid) = layout(cx);
    assert_eq!(one_height, many_height, "filtering keeps the sidebar stable");
    assert_eq!(one_grid, many_grid, "filtering must not move the grid");
    search(cx, "no_matching_object", 0);
    let (empty_height, empty_grid) = layout(cx);
    assert!(empty_height <= one_height, "the empty message should fit in one row");
    assert!(empty_grid >= one_grid);
    let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
    assert!(snapshot.to_tree().nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Status && node.label() == Some("No matching tables or views")));

    cx.simulate_keystrokes("shift-tab shift-tab shift-tab shift-tab enter");
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| !page.catalog_visible()), "Shift+Tab should reach the disclosure even when there are no matches");
    cx.simulate_keystrokes("space tab tab tab tab");
    cx.run_until_parked();
    search(cx, "target_only", 1);
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        let tab = page.tabs.active().expect("opened data tab");
        assert!(matches!(&tab.kind, TabKind::Data(relation) if relation.name == "target_only"));
        assert_eq!(tab.state.rows_output().unwrap().snapshot.preview.rows, [vec![Cell::Integer(42)]]);
    });
}

#[gpui::test]
fn native_database_object_finder_follows_sqlite_schema_refresh_and_connection(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let scratch = tempfile::tempdir().expect("disposable SQLite catalogs");
    let first = scratch.path().join("first.sqlite");
    let second = scratch.path().join("second.sqlite");
    let source = rusqlite::Connection::open(&first).unwrap();
    source.execute_batch(r#"CREATE TABLE "Original object"(value TEXT); INSERT INTO "Original object" VALUES ('first');"#).unwrap();
    rusqlite::Connection::open(&second)
        .unwrap()
        .execute_batch(r#"CREATE TABLE "Other connection"(value TEXT); INSERT INTO "Other connection" VALUES ('second');"#)
        .unwrap();

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let open = |cx: &mut gpui::VisualTestContext, path: &Path| {
        click(cx, "sqlite-open");
        cx.simulate_path_selection(Some(vec![path.to_owned()]));
        cx.run_until_parked();
    };
    let search = |cx: &mut gpui::VisualTestContext, query: &str| {
        cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-shift-o" } else { "ctrl-shift-o" });
        cx.run_until_parked();
        cx.simulate_input(query);
        cx.run_until_parked();
        let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
        assert!(snapshot.nodes.iter().any(|(_, node)| node.role() == accesskit::Role::ListBox && node.label() == Some("Open database object")));
        snapshot
            .nodes
            .iter()
            .filter(|(_, node)| node.role() == accesskit::Role::ListBoxOption)
            .filter_map(|(_, node)| node.label().map(str::to_owned))
            .collect::<Vec<_>>()
    };
    let verify_active = |cx: &gpui::VisualTestContext, name: &str, value: &str| {
        page.read_with(cx, |page, _| {
            let tab = page.tabs.active().expect("active data tab");
            assert!(matches!(&tab.kind, TabKind::Data(relation) if relation.name == name));
            let output = tab.state.output.as_ref().expect("selected table preview");
            assert_eq!(output.snapshot.preview.columns, ["value"]);
            assert_eq!(output.snapshot.preview.rows, [vec![Cell::Text { value: value.into(), complete: true }]]);
        });
    };
    let press = |cx: &mut gpui::VisualTestContext, key: &str| {
        cx.simulate_keystrokes(key);
        cx.run_until_parked();
    };

    open(cx, &first);
    let prior_sql = "SELECT 'retained' AS state";
    let sql_id = page.update_in(cx, |page, window, cx| {
        let editor = page.active_sql().expect("initial SQL editor");
        editor.update(cx, |field, cx| field.set_text(prior_sql, cx));
        window.focus(&editor.focus_handle(cx));
        page.tabs.active().unwrap().id
    });
    press(cx, if cfg!(target_os = "macos") { "cmd-enter" } else { "ctrl-enter" });
    assert_eq!(search(cx, "Original object"), [r#"main."Original object""#]);
    press(cx, "enter");
    verify_active(cx, "Original object", "first");
    let grid = cx.debug_bounds("sqlite-grid-scroll").expect("table preview");
    let tabs = cx.debug_bounds("sqlite-tab-strip").expect("SQL and data tabs");
    assert!(search(cx, "Other connection").is_empty());
    assert!(cx.debug_bounds("database-picker-popup").is_some());
    assert_eq!(cx.debug_bounds("sqlite-grid-scroll"), Some(grid));
    assert_eq!(cx.debug_bounds("sqlite-tab-strip"), Some(tabs));
    cx.simulate_click(gpui::point(grid.right() - px(12.), grid.bottom() - px(12.)), gpui::Modifiers::none());
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.a11y_picker().is_none()));
    verify_active(cx, "Original object", "first");

    source.execute_batch(r#"ALTER TABLE "Original object" RENAME TO "Updated.object"; CREATE TABLE fresh_catalog (value_new INTEGER);"#).unwrap();
    assert!(search(cx, "Updated.object").is_empty(), "the finder initially uses the existing catalog");
    press(cx, "escape");
    click(cx, "sqlite-refresh-schema");
    assert_eq!(search(cx, "Updated.object"), [r#"main."Updated.object""#]);
    press(cx, "enter");
    verify_active(cx, "Updated.object", "first");
    assert!(search(cx, "Original object").is_empty());
    press(cx, "escape");

    let completion_suffix = " FROM fresh_catalog AS latest";
    page.update_in(cx, |page, window, cx| {
        page.select_tab(sql_id, cx);
        let tab = page.tabs.active().expect("original SQL tab");
        let editor = page.active_sql().expect("original SQL editor");
        assert_eq!(editor.read(cx).text(), prior_sql);
        let output = tab.state.rows_output().expect("SQL result retained after schema refresh");
        assert_eq!(output.snapshot.preview.rows, [vec![Cell::Text { value: "retained".into(), complete: true }]]);
        editor.update(cx, |field, cx| field.set_text(&format!("SELECT latest.va{completion_suffix}"), cx));
        window.focus(&editor.focus_handle(cx));
    });
    press(cx, &format!("end{}", " left".repeat(completion_suffix.len())));
    press(cx, "ctrl-space tab");
    assert!(page.read_with(cx, |page, cx| { page.active_sql().unwrap().read(cx).text() == format!(r#"SELECT latest."value_new"{completion_suffix}"#) }));

    open(cx, &second);
    assert!(search(cx, "Updated.object").is_empty());
    press(cx, "escape");
    assert_eq!(search(cx, "Other connection"), [r#"main."Other connection""#]);
    press(cx, "enter");
    verify_active(cx, "Other connection", "second");
}

pub(super) fn wait_for_off_thread_sql(cx: &gpui::VisualTestContext, finished: impl Fn(&gpui::VisualTestContext) -> bool) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    loop {
        cx.run_until_parked();
        if finished(cx) {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "SQL worker did not settle after cancellation");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

pub(super) fn dense_preview_query() -> String {
    let values = (0..40).map(|column| format!("n * 1000 + {column} AS sample_{column:02}")).collect::<Vec<_>>().join(", ");
    format!("WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM seq WHERE n < 260) SELECT {values} FROM seq ORDER BY n")
}

pub(super) fn assert_dense_preview(preview: &database::Preview, sqlite: bool) {
    assert_eq!((preview.columns.len(), preview.rows.len(), preview.hidden_columns, preview.more_rows), (32, 200, 8, true));
    assert_eq!((&*preview.columns[0], &*preview.columns[31]), ("sample_00", "sample_31"));
    let expected = |value: i64| if sqlite { Cell::Integer(value) } else { Cell::Text { value: value.to_string(), complete: true } };
    assert_eq!(preview.rows[0][0], expected(1000));
    assert_eq!(preview.rows[199][31], expected(200031));
}

pub(super) fn exercise_dense_grid(cx: &mut gpui::VisualTestContext, engine: &str) {
    macro_rules! row {
        ($prefix:literal, $row:literal, $($column:literal),*) => {
            [$(concat!($prefix, "-cell-", $row, "-", $column)),*]
        };
    }
    macro_rules! endpoints {
        ($prefix:literal) => {
            [
                row!($prefix, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31),
                row!($prefix, 199, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31),
            ]
        };
    }
    let local = engine == "sqlite";
    let (grid, [first_row, last_row]) = if local { ("sqlite-grid-scroll", endpoints!("sqlite")) } else { ("postgres-sql-grid", endpoints!("postgres")) };
    let viewport = |cx: &mut gpui::VisualTestContext| cx.debug_bounds(grid).expect("the dense grid has a viewport");
    let navigate = |cx: &mut gpui::VisualTestContext, key: &str, steps: usize| {
        let keys = format!("{key} ").repeat(steps);
        cx.simulate_keystrokes(keys.trim_end());
        cx.run_until_parked();
    };
    let materialized = |cx: &mut gpui::VisualTestContext, selectors: &[&'static str], edge: usize| {
        // In GPUI test support a debug selector can retain older coordinates.
        // Count only wrappers positioned in the current row and column geometry.
        let anchor = cx.debug_bounds(selectors[edge]).expect("visible edge cell");
        let grid = viewport(cx);
        assert!(grid.contains(&anchor.center()), "edge cell must actually be visible in the current viewport");
        let row_origin = anchor.left() - px(edge as f32 * COLUMN_WIDTH);
        selectors
            .iter()
            .enumerate()
            .filter_map(|(index, selector)| {
                let bounds = cx.debug_bounds(selector)?;
                let left = row_origin + px(index as f32 * COLUMN_WIDTH);
                ((bounds.left() - left).abs() <= px(1.) && (bounds.top() - anchor.top()).abs() <= px(1.)).then_some(index)
            })
            .collect::<Vec<_>>()
    };
    for (width, height) in [(660., 780.), (1280., 780.), (1920., 1080.), (3840., 2160.)] {
        cx.simulate_resize(gpui::size(px(width), px(height)));
        cx.run_until_parked();
        let budget = (f32::from(viewport(cx).size.width) / COLUMN_WIDTH).ceil() as usize + 3;
        let left = materialized(cx, &first_row, 0);
        assert!((1..=budget).contains(&left.len()), "{engine} left edge materialized {left:?}, viewport budget {budget}");
        let first = cx.debug_bounds(first_row[0]).expect("initial first cell materialized");
        assert!(!left.contains(&31), "rightmost column must remain unmaterialized before scrolling");
        cx.simulate_click(first.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        navigate(cx, "right", 31);
        let right = materialized(cx, &first_row, 31);
        assert!((1..=budget).contains(&right.len()), "{engine} right edge materialized {right:?}, viewport budget {budget}");
        assert!(!right.contains(&0), "first column must be absent at the right edge");
        navigate(cx, "down", 199);
        let bottom = materialized(cx, &last_row, 31);
        assert!((1..=budget).contains(&bottom.len()), "{engine} bottom row materialized {bottom:?}, viewport budget {budget}");
        let marker = cx.update(|window, app| {
            crate::a11y_controls::snapshot(window, app).iter().any(|cell| {
                cell.role == accesskit::Role::Cell
                    && if local { cell.label == "Row 200, sample_31" && cell.value.as_deref() == Some("200031") } else { cell.label == "sample_31: 200031" }
            })
        });
        assert!(marker, "the far viewport shows the exact far-column value and identity");
        println!(
            "{engine} {width:.0}px: source 260×40, preview 200×32; body cells/materialized row: left {}, right {}, bottom {}, budget {budget}, baseline 32 (renderer source)",
            left.len(),
            right.len(),
            bottom.len(),
        );
        navigate(cx, "up", 199);
        navigate(cx, "left", 31);
    }
}

#[gpui::test]
fn native_sqlite_cancellation_retains_result_and_drafts_belong_to_their_file(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let fixture = tempfile::tempdir().unwrap();
    let source = fixture.path().join("source.sqlite");
    let other = fixture.path().join("other.sqlite");
    let malformed = fixture.path().join("malformed.sqlite");
    for (path, value) in [(&source, 42), (&other, 73)] {
        rusqlite::Connection::open(path)
            .unwrap()
            .execute_batch(&format!("CREATE TABLE inventory(value INTEGER); INSERT INTO inventory VALUES ({value});"))
            .unwrap();
    }
    std::fs::write(&malformed, b"not a valid SQLite database").unwrap();

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let position = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted")).center();
        cx.simulate_click(position, gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let open = |cx: &mut gpui::VisualTestContext, path: Option<&Path>| {
        click(cx, "sqlite-open");
        cx.simulate_path_selection(path.map(|path| vec![path.to_path_buf()]));
        cx.run_until_parked();
    };
    let set_sql = |cx: &mut gpui::VisualTestContext, text: &str| {
        page.update_in(cx, |page, window, cx| {
            let editor = page.active_sql().expect("active SQLite editor");
            editor.update(cx, |field, cx| field.set_text(text, cx));
            window.focus(&editor.focus_handle(cx));
        });
        cx.run_until_parked();
    };
    let sql_state = |cx: &gpui::VisualTestContext| {
        page.read_with(cx, |page, cx| {
            let tab = page.tabs.active().expect("active SQL tab");
            let editor = page.active_sql().expect("active SQLite editor");
            let output = tab.state.rows_output().map(|output| (output.statement.clone(), output.snapshot.preview.clone()));
            (editor.read(cx).text().to_owned(), output)
        })
    };
    let query_status = |cx: &mut gpui::VisualTestContext, label: &str| {
        let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
        let (status_id, status) = tree
            .nodes
            .iter()
            .find(|(_, node)| node.role() == accesskit::Role::Status && node.label() == Some(label))
            .unwrap_or_else(|| panic!("missing SQL status {label}"));
        assert_eq!(status.live(), Some(accesskit::Live::Polite));
        assert!(status.is_live_atomic());
        assert!(
            tree.nodes.iter().any(|(id, node)| { *id == tree.focus && node.role() == accesskit::Role::TextInput && node.label() == Some("SQL statement") })
        );
        (*status_id, tree.focus)
    };
    let submit = if cfg!(target_os = "macos") { "cmd-enter" } else { "ctrl-enter" };
    let previous = dense_preview_query();
    let slow = "WITH RECURSIVE counter(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM counter WHERE n<1000000000) SELECT max(n) FROM counter";
    open(cx, Some(&source));
    set_sql(cx, &previous);
    cx.simulate_keystrokes(submit);
    let (draft, original_result) = sql_state(cx);
    assert_eq!(draft, previous);
    assert_dense_preview(&original_result.as_ref().expect("initial query result").1, true);
    exercise_dense_grid(cx, "sqlite");
    assert_eq!(sqlite_grid_pin_state(cx), Some(false));
    let pin = cx.debug_bounds("database-pin-first-column").expect("SQL result pin").center();
    cx.simulate_click(pin, gpui::Modifiers::none());
    cx.run_until_parked();
    assert_eq!(sqlite_grid_pin_state(cx), Some(true));
    let first = cx.debug_bounds("sqlite-cell-0-0").expect("first SQL result cell");
    cx.simulate_click(first.center(), gpui::Modifiers::none());
    cx.simulate_keystrokes("end");
    cx.run_until_parked();
    let fixed = cx.debug_bounds("sqlite-cell-0-0").expect("pinned first cell at far right");
    let far = cx.debug_bounds("sqlite-cell-0-31").expect("far-right result cell");
    let grid = cx.debug_bounds("sqlite-grid-scroll").expect("SQL result grid");
    assert_eq!(fixed.left(), first.left());
    assert!(grid.contains(&fixed.center()) && grid.contains(&far.center()));
    assert!(fixed.right() <= far.left());
    cx.simulate_keystrokes("home");
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("sqlite-cell-0-31").unwrap().left(), far.left(), "selecting the pinned cell does not reset horizontal scroll");
    assert_eq!(
        cx.update(|window, app| crate::a11y_controls::snapshot(window, app)
            .iter()
            .filter(|cell| cell.role == accesskit::Role::Cell && cell.label == "Row 1, sample_00")
            .count()),
        1,
    );

    set_sql(cx, slow);
    page.update(cx, |page, _| page.run_sql_off_executor_for_test = true);
    cx.executor().allow_parking();
    cx.simulate_keystrokes(submit);
    std::thread::sleep(std::time::Duration::from_millis(100));
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.busy && page.query_cancel.is_some()));
    let running_status = query_status(cx, "Running SQL…");
    let editor = cx.debug_bounds("sqlite-sql-editor").expect("SQL editor");
    let cancel = cx.debug_bounds("sqlite-cancel-query").expect("query cancellation");
    assert!(editor.contains(&cancel.center()), "cancel must appear inside the SQL workspace");
    cx.simulate_keystrokes("tab");
    cx.run_until_parked();
    assert!(page.update_in(cx, |page, window, _| page.toolbar_focus[ToolbarAction::Cancel as usize].is_focused(window)));
    cx.simulate_keystrokes("enter");
    wait_for_off_thread_sql(cx, |cx| page.read_with(cx, |page, _| !page.busy && page.query_cancel.is_none()));
    cx.executor().forbid_parking();
    page.update(cx, |page, _| page.run_sql_off_executor_for_test = false);
    assert_eq!(sql_state(cx), (slow.to_owned(), original_result.clone()));
    assert!(page.read_with(cx, |page, _| page.info.as_deref() == Some("Query cancelled.")));
    assert!(page.update_in(cx, |page, window, cx| page.active_sql().unwrap().focus_handle(cx).is_focused(window)));

    assert_eq!(query_status(cx, "Query cancelled."), running_status);

    let rejected = "SELECT 84; DELETE FROM inventory;";
    set_sql(cx, rejected);
    page.update_in(cx, |page, window, cx| page.run_sql_script(window, cx));
    cx.run_until_parked();
    assert_eq!(query_status(cx, "Statement 2 is unsupported in a read-only script."), running_status);
    assert_eq!(sql_state(cx), (rejected.to_owned(), original_result.clone()));
    set_sql(cx, slow);

    open(cx, None);
    assert_eq!(sql_state(cx), (slow.to_owned(), original_result.clone()));
    open(cx, Some(&malformed));
    assert!(page.read_with(cx, |page, _| page.error.is_some()));
    assert_eq!(sql_state(cx), (slow.to_owned(), original_result));

    click(cx, "sqlite-new-sql");
    let source_two = "-- source second unsaved draft\nSELECT 170";
    set_sql(cx, source_two);
    open(cx, Some(&other));
    assert_eq!(sql_state(cx), (String::new(), None));
    set_sql(cx, "SELECT value FROM inventory");
    cx.simulate_keystrokes(submit);
    assert_eq!(sql_state(cx).1.expect("other file result").1.rows, [vec![Cell::Integer(73)]]);
    let other_draft = "-- other SQLite file draft\nSELECT 173";
    set_sql(cx, other_draft);

    open(cx, Some(&source));
    assert_eq!(sql_state(cx), (source_two.to_owned(), None), "restore the active unsaved tab and no stale result");
    let first = page.read_with(cx, |page, _| page.tabs.tabs().iter().find(|tab| tab.kind == TabKind::Sql).expect("first restored SQL tab").id);
    page.update(cx, |page, cx| page.select_tab(first, cx));
    cx.run_until_parked();
    assert_eq!(sql_state(cx), (slow.to_owned(), None));

    open(cx, Some(&other));
    assert_eq!(sql_state(cx), (other_draft.to_owned(), None));
}

#[gpui::test]
fn native_database_completion_follows_the_selected_sqlite_schema(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let root = crate::qa_workbench_tests::fresh("native-database-completion");
    let first = root.join("inventory.sqlite");
    let second = root.join("suppliers.sqlite");
    rusqlite::Connection::open(&first)
        .unwrap()
        .execute_batch("CREATE TABLE inventory (quantity INTEGER, quote INTEGER, sku TEXT, status TEXT, stock INTEGER);")
        .unwrap();
    rusqlite::Connection::open(&second).unwrap().execute_batch("CREATE TABLE suppliers (contact TEXT);").unwrap();

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| page.load(first, window, cx));
    cx.run_until_parked();

    let request_completion = |cx: &mut gpui::VisualTestContext, prefix: &str, suffix: &str| {
        page.update_in(cx, |page, window, cx| {
            page.active_sql().unwrap().update(cx, |field, cx| field.set_text(&format!("{prefix}{suffix}"), cx));
            window.focus(&page.active_sql().unwrap().focus_handle(cx));
        });
        cx.simulate_keystrokes(&format!("end {}", "left ".repeat(suffix.len()).trim_end()));
        cx.simulate_keystrokes("ctrl-space");
        cx.run_until_parked();
    };
    let complete = |cx: &mut gpui::VisualTestContext, prefix: &str, suffix: &str| {
        request_completion(cx, prefix, suffix);
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        page.read_with(cx, |page, cx| page.active_sql().unwrap().read(cx).text().replace('"', ""))
    };
    assert_eq!(complete(cx, "SELECT * FROM inv", ""), "SELECT * FROM inventory");
    let null_predicate = "SELECT * FROM inventory WHERE quantity=NULL";
    assert_eq!(complete(cx, null_predicate, ""), "SELECT * FROM inventory WHERE quantity IS NULL");
    page.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(crate::input::FieldUndo), cx));
    cx.run_until_parked();
    assert_eq!(page.read_with(cx, |page, cx| page.active_sql().unwrap().read(cx).text().to_owned()), null_predicate);
    assert_eq!(complete(cx, "SELECT i.quant", " FROM inventory AS i"), "SELECT i.quantity FROM inventory AS i");
    assert_eq!(complete(cx, "SELECT strf", ""), "SELECT STRFTIME(");
    assert_eq!(complete(cx, "SELECT strf", "lime('%Y', '2026-01-01')"), "SELECT STRFTIME('%Y', '2026-01-01')");

    let snapshot = |cx: &mut gpui::VisualTestContext| workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
    request_completion(cx, "SELECT i.zzzz", " FROM inventory AS i");
    let no_results = snapshot(cx).to_tree();
    let (editor_id, editor) =
        no_results.nodes.iter().find(|(_, node)| node.role() == accesskit::Role::TextInput && node.label() == Some("SQL statement")).unwrap();
    assert_eq!(*editor_id, no_results.focus);
    assert!(editor.controls().is_empty());
    assert_eq!(editor.description(), Some("Ctrl+Space for SQL suggestions"));
    let (status_id, status) = no_results
        .nodes
        .iter()
        .find(|(_, node)| node.role() == accesskit::Role::Status && node.label() == Some("No SQL suggestions here."))
        .expect("an explicit completion request reports an empty result");
    assert_eq!(status.live(), Some(accesskit::Live::Polite));
    assert!(status.is_live_atomic());
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    let dismissed = snapshot(cx).to_tree();
    assert_eq!(dismissed.focus, *editor_id);
    assert!(!dismissed.nodes.iter().any(|(id, _)| id == status_id));
    assert_eq!(page.read_with(cx, |page, cx| page.active_sql().unwrap().read(cx).text().to_owned()), "SELECT i.zzzz FROM inventory AS i");

    let sql_suffix = " FROM inventory AS i";
    request_completion(cx, "SELECT i.qu", sql_suffix);
    let selected = |cx: &mut gpui::VisualTestContext, label: &str, navigating: bool| {
        let snapshot = snapshot(cx);
        let tree = snapshot.to_tree();
        let (editor_id, editor) =
            tree.nodes.iter().find(|(_, node)| node.role() == accesskit::Role::TextInput && node.label() == Some("SQL statement")).unwrap();
        let (list_id, list) = tree.nodes.iter().find(|(_, node)| node.role() == accesskit::Role::ListBox && node.label() == Some("SQL suggestions")).unwrap();
        assert_eq!(editor.controls(), [*list_id]);
        assert_eq!(tree.focus, *editor_id, "keyboard focus remains on the SQL editor");
        let options = list.children().iter().map(|id| tree.nodes.iter().find(|(node_id, _)| node_id == id).unwrap()).collect::<Vec<_>>();
        assert_eq!(options.iter().map(|(_, node)| node.label().unwrap()).collect::<Vec<_>>(), ["main.inventory.quantity", "main.inventory.quote"]);
        assert!(options.iter().all(|(_, node)| node.role() == accesskit::Role::ListBoxOption && node.supports_action(accesskit::Action::Click)));
        let (active, node) = options.iter().find(|(_, node)| node.label() == Some(label)).unwrap();
        assert_eq!(editor.active_descendant(), Some(*active));
        assert_eq!(node.is_selected(), Some(true));
        assert_eq!(options.iter().filter(|(_, node)| node.is_selected() == Some(true)).count(), 1);
        let status = tree.nodes.iter().find(|(_, node)| node.role() == accesskit::Role::Status && node.label() == Some(label));
        assert_eq!(status.is_some(), navigating, "completion should announce only after arrow navigation");
        let status_id = status.map(|(id, status)| {
            assert_eq!(status.live(), Some(accesskit::Live::Polite));
            assert!(status.is_live_atomic());
            assert!(!status.supports_action(accesskit::Action::Focus));
            *id
        });
        (snapshot, *active, status_id)
    };
    let (opened, _, _) = selected(cx, "main.inventory.quantity", false);
    cx.simulate_keystrokes("down");
    cx.run_until_parked();
    let (_, _, status) = selected(cx, "main.inventory.quote", true);
    let status = status.unwrap();
    assert!(!opened.to_tree().nodes.iter().any(|(id, _)| *id == status));

    cx.simulate_keystrokes("up");
    cx.run_until_parked();
    assert_eq!(selected(cx, "main.inventory.quantity", true).2, Some(status));
    cx.simulate_keystrokes("down");
    cx.run_until_parked();
    let (last, target, announced) = selected(cx, "main.inventory.quote", true);
    assert_eq!(announced, Some(status));
    let request = accesskit::ActionRequest { action: accesskit::Action::Click, target_tree: accesskit::TreeId::ROOT, target_node: target, data: None };
    let accept = |cx: &mut gpui::VisualTestContext| {
        workbench.update_in(cx, |workbench, window, cx| workbench.a11y_action_for_test(&request, &last, window, cx));
        cx.run_until_parked();
    };
    accept(cx);
    assert!(page.read_with(cx, |page, cx| {
        page.active_sql().unwrap().read(cx).text() == r#"SELECT i."quote" FROM inventory AS i"# && page.tabs.active().unwrap().state.rows_output().is_none()
    }));
    let suggestions_hidden =
        |cx: &mut gpui::VisualTestContext| snapshot(cx).to_tree().nodes.iter().all(|(id, node)| *id != status && node.label() != Some("SQL suggestions"));
    assert!(suggestions_hidden(cx));

    request_completion(cx, "SELECT i.st", sql_suffix);
    accept(cx);
    assert!(page.read_with(cx, |page, cx| page.active_sql().unwrap().read(cx).text() == "SELECT i.st FROM inventory AS i"));
    assert!(!suggestions_hidden(cx));
    assert!(!snapshot(cx).to_tree().nodes.iter().any(|(id, _)| *id == status), "a fresh popup clears the previous announcement");
    cx.simulate_keystrokes("down");
    cx.run_until_parked();
    assert!(snapshot(cx).to_tree().nodes.iter().any(|(id, node)| *id == status && node.role() == accesskit::Role::Status));
    page.update_in(cx, |page, window, _| window.focus(&page.tab_focus));
    cx.run_until_parked();
    assert!(suggestions_hidden(cx));

    request_completion(cx, "SELECT i.quantity", sql_suffix);
    assert!(!suggestions_hidden(cx));
    let run_button = cx.debug_bounds("sqlite-run").unwrap().center();
    cx.simulate_click(run_button, gpui::Modifiers::none());
    cx.run_until_parked();
    assert!(suggestions_hidden(cx));
    assert!(page.read_with(cx, |page, _| page.tabs.active().unwrap().state.rows_output().is_some()));

    page.update_in(cx, |page, window, cx| page.load(second, window, cx));
    cx.run_until_parked();
    assert_eq!(complete(cx, "SELECT * FROM inv", "").trim_end(), "SELECT * FROM inv");
    assert_eq!(complete(cx, "SELECT * FROM sup", ""), "SELECT * FROM suppliers");
}

#[gpui::test]
fn native_database_inspects_original_text_and_blob_through_row_and_column_positions(cx: &mut gpui::TestAppContext) {
    let root = crate::qa_workbench_tests::fresh("native-database-cell-inspector");
    let path = root.join("snapshot.sqlite");
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection.execute_batch("CREATE TABLE inventory (label TEXT, packed BLOB, empty TEXT, missing TEXT);").unwrap();
    let text = "ürün adı\n".repeat(80);
    let bytes = vec![0xab_u8; 300];
    connection.execute("INSERT INTO inventory VALUES (?1, ?2, '', NULL)", rusqlite::params![&text, &bytes]).unwrap();

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| page.load(path, window, cx));
    cx.run_until_parked();
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let center = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not drawn")).center();
        cx.simulate_click(center, gpui::Modifiers::none());
        cx.run_until_parked();
    };
    click(cx, "sqlite-relation-0");
    let (data_tab, sql_tab) =
        page.read_with(cx, |page, _| (page.tabs.active().unwrap().id, page.tabs.tabs().iter().find(|tab| tab.kind == TabKind::Sql).unwrap().id));
    click(cx, "sqlite-cell-0-0");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    for (width, height) in [(1920., 1080.), (3840., 2160.)] {
        cx.simulate_resize(gpui::size(px(width), px(height)));
        cx.run_until_parked();
        let detail = cx.debug_bounds("sqlite-inspector").expect("cell details");
        let grid = cx.debug_bounds("sqlite-grid-scroll").expect("table");
        assert!(detail.size.height > px(220.) && detail.size.height <= px(420.));
        assert!(grid.bottom() <= detail.top() && grid.size.height > detail.size.height);
        eprintln!("{width}×{height}: cell detail height {:?}, table height {:?}", detail.size.height, grid.size.height);
    }
    click(cx, "sqlite-inspector-copy");
    assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(text.as_str()));

    let run = |cx: &mut gpui::VisualTestContext, draft: &str| {
        page.update_in(cx, |page, window, cx| {
            page.select_tab(sql_tab, cx);
            page.active_sql().unwrap().update(cx, |field, cx| field.set_text(draft, cx));
            page.run_sql(window, cx);
        });
        cx.run_until_parked();
    };
    run(cx, "SELECT label AS value, packed AS value, empty, missing FROM inventory");
    connection.execute("UPDATE inventory SET label = 'replace after the query', packed = X'00'", []).unwrap();
    click(cx, "sqlite-cell-0-0");
    cx.simulate_keystrokes("right enter");
    cx.run_until_parked();
    let old_key = page.read_with(cx, |page, _| {
        let tab = page.tabs.active().unwrap();
        let output = tab.state.displayed_output().unwrap();
        let inspected = output.inspection().unwrap();
        assert_eq!(inspected.column, 1);
        assert_eq!(inspected.exact, Some(database::ExactCell::Blob(&bytes)));
        cells::GridKey { tab: tab.id, revision: output.revision }
    });
    click(cx, "sqlite-inspector-copy");
    assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()), Some(format!("0x{}", "ab".repeat(300))));
    page.update_in(cx, |page, window, _| window.focus(&page.inspection_copy_focus));
    cx.run_until_parked();
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(!page.read_with(cx, |page, _| page.tabs.active().unwrap().state.displayed_output().unwrap().inspector_open));
    page.update(cx, |page, cx| page.select_tab(data_tab, cx));
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.tabs.active().unwrap().state.displayed_output().unwrap().inspector_open));

    run(cx, "SELECT 99");
    page.update_in(cx, |page, window, cx| page.select_cell(old_key, cells::CellPosition::default(), true, window, cx));
    assert!(page.read_with(cx, |page, _| page.tabs.active().unwrap().state.displayed_output().unwrap().inspection().is_none()));
}

#[gpui::test]
fn native_database_exports_the_complete_filtered_table_and_the_last_query(cx: &mut gpui::TestAppContext) {
    let root = crate::qa_workbench_tests::fresh("native-database-export");
    let path = root.join("inventory.sqlite");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE inventory (id INTEGER PRIMARY KEY, label TEXT);
             WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<215)
             INSERT INTO inventory SELECT n, CASE WHEN n>105 THEN 'Needle' ELSE 'Other' END FROM seq;",
        )
        .unwrap();
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| page.load(path, window, cx));
    cx.run_until_parked();
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let center = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not drawn")).center();
        cx.simulate_click(center, gpui::Modifiers::none());
        cx.run_until_parked();
    };
    click(cx, "sqlite-relation-0");
    click(cx, "sqlite-column-id");
    click(cx, "sqlite-column-id");
    click(cx, "sqlite-browse-filter");
    cx.simulate_input("label");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.simulate_input("needle");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    click(cx, "sqlite-page-next");
    click(cx, "sqlite-export");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(cx.did_prompt_for_new_path());
    let csv = root.join("matches.csv");
    cx.simulate_new_path_selection(|directory| {
        assert_eq!(directory, root);
        Some(csv.clone())
    });
    cx.run_until_parked();
    let bytes = std::fs::read_to_string(&csv).unwrap_or_else(|error| {
        let failure = page.read_with(cx, |page, _| page.error.clone());
        panic!("expected a complete CSV file: {error}, {failure:?}");
    });
    assert_eq!(bytes.lines().count(), 111);
    assert!(bytes.lines().nth(1).unwrap().contains("215"));
    assert!(bytes.lines().last().unwrap().contains("106"));

    click(cx, "sqlite-export");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.simulate_new_path_selection(|_| Some(csv.clone()));
    cx.run_until_parked();
    assert_eq!(std::fs::read_to_string(&csv).unwrap(), bytes);
    assert!(page.read_with(cx, |page, _| page.error.as_deref().is_some_and(|error| error.contains("already exists"))));

    let sql_tab = page.read_with(cx, |page, _| page.tabs.tabs().iter().find(|tab| tab.kind == TabKind::Sql).unwrap().id);
    page.update_in(cx, |page, window, cx| {
        page.select_tab(sql_tab, cx);
        page.active_sql().unwrap().update(cx, |field, cx| field.set_text("SELECT id, label FROM inventory WHERE id < 3 ORDER BY id", cx));
        page.run_sql(window, cx);
    });
    cx.run_until_parked();
    page.update(cx, |page, cx| page.active_sql().unwrap().update(cx, |field, cx| field.set_text("SELECT 999;", cx)));
    click(cx, "sqlite-export");
    cx.simulate_input("JSON Lines");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(cx.did_prompt_for_new_path());
    let jsonl = root.join("query.jsonl");
    cx.simulate_new_path_selection(|_| Some(jsonl.clone()));
    cx.run_until_parked();
    let records = std::fs::read_to_string(jsonl).unwrap().lines().map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap()).collect::<Vec<_>>();
    assert_eq!(records, [serde_json::json!({"id":1,"label":"Other"}), serde_json::json!({"id":2,"label":"Other"})]);
    assert_eq!(page.read_with(cx, |page, cx| page.active_sql().unwrap().read(cx).text().to_owned()), "SELECT 999;");

    click(cx, "sqlite-export");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.simulate_new_path_selection(|_| None);
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| !page.busy && !page.choosing_file && page.error.is_none()));
}

#[gpui::test]
fn native_database_formats_explains_and_restores_sql_history(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let root = crate::qa_workbench_tests::fresh("native-database-sql-tools");
    let path = root.join("inventory.sqlite");
    rusqlite::Connection::open(&path).unwrap().execute_batch("CREATE TABLE inventory (quantity INTEGER); INSERT INTO inventory VALUES(42);").unwrap();
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| page.load(path, window, cx));
    cx.run_until_parked();
    let original = "select quantity from inventory where quantity=42;";
    let (original_tab, field) = page.read_with(cx, |page, _| (page.tabs.active().unwrap().id, page.active_sql().unwrap().clone()));
    field.update(cx, |field, cx| field.set_text(original, cx));
    cx.run_until_parked();
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let center = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not drawn")).center();
        cx.simulate_click(center, gpui::Modifiers::none());
        cx.run_until_parked();
    };
    click(cx, "sqlite-sql-actions-menu");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(field.read_with(cx, |field, _| field.text().contains('\n')));
    cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-z" } else { "ctrl-z" });
    assert_eq!(field.read_with(cx, |field, _| field.text().to_owned()), original);

    click(cx, "sqlite-run");
    click(cx, "sqlite-explain");
    assert_eq!(sqlite_grid_pin_state(cx), None, "query plans have fixed column geometry");
    page.read_with(cx, |page, _| {
        let state = &page.tabs.active().unwrap().state;
        assert_eq!(page.history.entries(), [original]);
        let plan = &state.shown_plan().unwrap().output.snapshot.preview;
        assert!(plan.columns.iter().any(|column| column == "detail"));
        assert!(plan.rows.iter().flatten().any(|cell| matches!(cell, Cell::Text { value, .. } if value.contains("inventory"))));
        assert_eq!(state.rows_output().unwrap().snapshot.preview.rows, [vec![Cell::Integer(42)]]);
    });
    click(cx, "sqlite-switch-output");
    assert!(page.read_with(cx, |page, _| page.tabs.active().unwrap().state.shown_plan().is_none()));

    field.update(cx, |field, cx| field.set_text("select 123;", cx));
    cx.run_until_parked();
    click(cx, "sqlite-sql-actions-menu");
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    page.read_with(cx, |page, cx| {
        assert_ne!(page.tabs.active().unwrap().id, original_tab);
        assert_eq!(page.active_sql().unwrap().read(cx).text(), original);
        assert!(page.tabs.active().unwrap().state.rows_output().is_none());
    });
    assert_eq!(field.read_with(cx, |field, _| field.text().to_owned()), "select 123;");
}

#[gpui::test]
fn native_database_pages_filters_sorts_and_copies_the_current_preview(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let root = crate::qa_workbench_tests::fresh("native-database-pages");
    let path = root.join("inventory.sqlite");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE inventory (id INTEGER PRIMARY KEY, label TEXT);
             WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<215)
             INSERT INTO inventory SELECT n, CASE WHEN n>210 THEN 'Needle' ELSE 'Other' END FROM seq;",
        )
        .unwrap();
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    cx.run_until_parked();
    let landing = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    for label in ["Connections", "Tables and views"] {
        assert!(landing.nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Heading && node.label() == Some(label)));
    }
    page.update_in(cx, |page, window, cx| page.load(path.clone(), window, cx));
    cx.run_until_parked();
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let center = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not drawn")).center();
        cx.simulate_click(center, gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let page_contents = |cx: &gpui::VisualTestContext| {
        page.read_with(cx, |page, _| {
            let state = &page.tabs.active().unwrap().state;
            let rows = &state.rows_output().unwrap().snapshot.preview.rows;
            (state.browse.page, rows.first().map(|row| row[0].clone()), rows.len())
        })
    };
    click(cx, "sqlite-relation-0");
    assert_eq!(page_contents(cx), (0, Some(Cell::Integer(1)), 100));
    let rail = cx.debug_bounds("database-connection-tree").expect("connections are visible above the catalog");
    let relation = cx.debug_bounds("sqlite-relation-0").unwrap();
    let grid = cx.debug_bounds("sqlite-grid-scroll").unwrap();
    let footer = cx.debug_bounds("sqlite-table-row-count").unwrap();
    assert!(rail.bottom() <= relation.top() && relation.right() <= grid.left());
    assert!(footer.top() >= grid.bottom());
    assert_eq!(first_sqlite_grid_cell_width(cx), px(COLUMN_WIDTH));
    click(cx, "database-column-width-0");
    cx.simulate_keystrokes("right");
    cx.run_until_parked();
    assert_eq!(first_sqlite_grid_cell_width(cx), px(COLUMN_WIDTH + 16.));
    assert!(page.read_with(cx, |page, _| page.tabs.active().unwrap().state.browse.sorts.is_empty()), "resizing the header does not sort");
    cx.simulate_keystrokes("home");
    cx.run_until_parked();
    assert_eq!(first_sqlite_grid_cell_width(cx), px(COLUMN_WIDTH));
    set_sqlite_grid_column_width(&workbench, cx, "id", 236.);
    assert_eq!(first_sqlite_grid_cell_width(cx), px(236.));
    assert_eq!(cx.debug_bounds("sqlite-column-id").unwrap().size.width, px(236.));
    assert_eq!(sqlite_grid_pin_state(cx), Some(false));
    click(cx, "database-pin-first-column");
    assert_eq!(sqlite_grid_pin_state(cx), Some(true));
    click(cx, "sqlite-page-next");
    assert_eq!(page_contents(cx), (1, Some(Cell::Integer(101)), 100));
    assert_eq!(first_sqlite_grid_cell_width(cx), px(236.));
    assert_eq!(sqlite_grid_pin_state(cx), Some(true));
    click(cx, "sqlite-column-id");
    click(cx, "sqlite-column-id");
    assert_eq!(page_contents(cx), (0, Some(Cell::Integer(215)), 100));

    click(cx, "sqlite-browse-filter");
    cx.simulate_input("label");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.simulate_input("NEEDLE");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(page_contents(cx), (0, Some(Cell::Integer(215)), 5));
    assert_eq!(first_sqlite_grid_cell_width(cx), px(236.));
    assert_eq!(sqlite_grid_pin_state(cx), Some(true));
    click(cx, "sqlite-copy-preview");
    let copied = cx.read_from_clipboard().and_then(|item| item.text()).unwrap();
    assert_eq!(copied.lines().count(), 6);
    assert!(copied.starts_with("\"id\",\"label\"\r\n\"215\",\"Needle\""));
    click(cx, "sqlite-clear-filter");
    assert_eq!(page_contents(cx), (0, Some(Cell::Integer(215)), 100));
    click(cx, "sqlite-browse-filter");
    cx.simulate_input("label");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.simulate_input("Other");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    click(cx, "sqlite-page-next");
    assert_eq!(page_contents(cx), (1, Some(Cell::Integer(110)), 100));
    let (data_tab, saved_browse) = page.read_with(cx, |page, _| {
        let tab = page.tabs.active().unwrap();
        (tab.id, tab.state.browse.clone())
    });

    let sql_tab = page.read_with(cx, |page, _| page.tabs.tabs().iter().find(|tab| tab.kind == TabKind::Sql).unwrap().id);
    let draft = "SELECT 999;\nSELECT 32;";
    page.update_in(cx, |page, window, cx| {
        page.select_tab(sql_tab, cx);
        let field = page.active_sql().unwrap();
        field.update(cx, |field, cx| field.set_text(draft, cx));
        window.focus(&field.focus_handle(cx));
    });
    cx.simulate_keystrokes(&format!("end{}", " shift-left".repeat("SELECT 32;".len())));
    assert_eq!(
        page.read_with(cx, |page, cx| {
            let field = page.active_sql().unwrap().read(cx);
            field.partial_code_selection().map(|range| field.text()[range].to_owned())
        })
        .as_deref(),
        Some("SELECT 32;")
    );
    cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-enter" } else { "ctrl-enter" });
    cx.run_until_parked();
    assert_eq!(page_contents(cx), (0, Some(Cell::Integer(32)), 1));
    assert_eq!(first_sqlite_grid_cell_width(cx), px(COLUMN_WIDTH));
    assert_eq!(sqlite_grid_pin_state(cx), None, "a one-column result needs no pin control");
    assert_eq!(page.read_with(cx, |page, cx| page.active_sql().unwrap().read(cx).text().to_owned()), draft);
    for (value, width) in [(32, COLUMN_WIDTH), (64, 228.)] {
        page.update_in(cx, |page, _, cx| {
            page.active_sql().unwrap().update(cx, |field, cx| field.set_text(&format!("SELECT {value} AS amount;"), cx));
        });
        click(cx, "sqlite-run");
        assert_eq!(page_contents(cx), (0, Some(Cell::Integer(value)), 1));
        assert_eq!(first_sqlite_grid_cell_width(cx), px(width));
        set_sqlite_grid_column_width(&workbench, cx, "amount", 228.);
    }

    rusqlite::Connection::open(&path).unwrap().execute_batch("ALTER TABLE inventory ADD COLUMN flag INTEGER").unwrap();
    page.update_in(cx, |page, window, cx| page.refresh_database_schema(window, cx));
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.tabs.get(data_tab).unwrap().state.output.is_none()));
    page.update_in(cx, |page, window, cx| page.close_tab(sql_tab, window, cx));
    cx.run_until_parked();
    assert_eq!(page_contents(cx), (1, Some(Cell::Integer(110)), 100));
    assert_eq!(first_sqlite_grid_cell_width(cx), px(COLUMN_WIDTH), "a changed column inventory resets table widths");
    assert_eq!(sqlite_grid_pin_state(cx), Some(false), "a pin applies to the saved column inventory");
    page.read_with(cx, |page, _| {
        let tab = page.tabs.active().unwrap();
        assert_eq!(tab.id, data_tab);
        assert_eq!(tab.state.browse, saved_browse);
        assert_eq!(tab.state.output.as_ref().unwrap().snapshot.preview.columns, ["id", "label", "flag"]);
    });
}

#[gpui::test]
fn database_connection_menu_stays_beside_sidebar_and_leaves_the_table_fixed(cx: &mut gpui::TestAppContext) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("demo.sqlite");
    rusqlite::Connection::open(&path).unwrap().execute_batch("CREATE TABLE sample (id INTEGER); INSERT INTO sample VALUES (1);").unwrap();
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| page.load(path, window, cx));
    cx.run_until_parked();
    page.update_in(cx, |page, window, cx| page.open_relation(0, window, cx));
    cx.run_until_parked();

    let grid = cx.debug_bounds("sqlite-grid-scroll").expect("table grid");
    let tabs = cx.debug_bounds("sqlite-tab-strip").expect("table tabs");
    let sidebar = cx.debug_bounds("database-connection-tree").expect("connection sidebar");
    let trigger = cx.debug_bounds("postgres-probe").expect("connection actions");
    assert!(sidebar.contains(&trigger.center()));

    cx.simulate_click(trigger.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    let menu = cx.debug_bounds("database-picker-popup").expect("connection menu");
    assert!(
        menu.left() >= trigger.right() && (menu.top() - trigger.top()).abs() <= px(2.),
        "the menu opens beside the sidebar action: menu {menu:?}, trigger {trigger:?}",
    );
    assert_eq!(cx.debug_bounds("sqlite-grid-scroll"), Some(grid));
    assert_eq!(cx.debug_bounds("sqlite-tab-strip"), Some(tabs));
    page.update_in(cx, |page, window, cx| {
        let view = page.a11y_picker().unwrap().read(cx).a11y_view(20, window);
        assert!(view.input.is_none(), "the action menu starts with the commands visible");
    });

    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.a11y_picker().is_none()));
    assert!(page.update_in(cx, |page, window, _| page.toolbar_focus[ToolbarAction::ProbePostgres as usize].is_focused(window)));
    cx.simulate_keystrokes("space");
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.a11y_picker().is_some()));
    cx.simulate_click(gpui::point(grid.right() - px(15.), grid.bottom() - px(15.)), gpui::Modifiers::none());
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.a11y_picker().is_none()));
    assert_eq!(cx.debug_bounds("sqlite-grid-scroll"), Some(grid));
}

#[gpui::test]
fn native_sqlite_combines_browse_filters_and_ordered_sorts_across_tabs(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let scratch = tempfile::tempdir().expect("disposable browse fixture");
    let path = scratch.path().join("inventory.sqlite");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE inventory (id INTEGER PRIMARY KEY, label TEXT, region TEXT, bucket INTEGER);
             WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<520)
             INSERT INTO inventory SELECT n, CASE WHEN n%4 IN (1,2) THEN 'listed' ELSE 'hidden' END,
                CASE WHEN n%4 IN (1,3) THEN 'east' ELSE 'west' END, n%3 FROM seq;
             CREATE TABLE vendors (id INTEGER PRIMARY KEY);
             INSERT INTO vendors VALUES (1);",
        )
        .unwrap();

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let center = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not drawn")).center();
        cx.simulate_click(center, gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let choose = |cx: &mut gpui::VisualTestContext, value: &str| {
        cx.simulate_input(value);
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    };
    let browse = |cx: &gpui::VisualTestContext| {
        page.read_with(cx, |page, _| {
            let tab = page.tabs.active().unwrap();
            let output = tab.state.output.as_ref().expect("browse preview");
            let ids = output
                .snapshot
                .preview
                .rows
                .iter()
                .map(|row| match row.first() {
                    Some(Cell::Integer(id)) => *id,
                    other => panic!("expected integer row identifier, got {other:?}"),
                })
                .collect::<Vec<_>>();
            (tab.id, tab.state.browse.clone(), output.cell, ids)
        })
    };

    page.update_in(cx, |page, window, cx| page.load(path, window, cx));
    cx.run_until_parked();
    click(cx, "sqlite-relation-0");
    click(cx, "sqlite-filter-column-label");
    let inline = cx.debug_bounds("database-column-filter").expect("column filter stays inside the data tab");
    assert!(inline.bottom() <= cx.debug_bounds("sqlite-column-label").expect("column header").top());
    choose(cx, "listed");
    page.read_with(cx, |page, cx| {
        assert_eq!(page.a11y_picker().map(|picker| picker.read(cx).query()), None, "applying the filter dismisses its editor");
        let filters = &page.tabs.active().unwrap().state.browse.filters;
        assert_eq!(filters.iter().map(|filter| filter.value.as_str()).collect::<Vec<_>>(), ["listed"]);
    });
    click(cx, "sqlite-filter-column-region");
    choose(cx, "east");

    click(cx, "sqlite-browse-sort");
    choose(cx, "bucket");
    choose(cx, "Ascending");
    click(cx, "sqlite-browse-sort");
    choose(cx, "Add sort column");
    choose(cx, "id");
    choose(cx, "Descending");

    let mut expected: Vec<i64> = (1..=520).step_by(4).collect();
    expected.sort_unstable_by_key(|id| (id % 3, std::cmp::Reverse(*id)));
    let (_, first, _, first_ids) = browse(cx);
    assert_eq!(first_ids, expected[..100], "both filters and both ordered sort keys apply before pagination");
    assert_eq!(
        first.filters.iter().map(|filter| (filter.column.as_str(), filter.value.as_str())).collect::<Vec<_>>(),
        [("label", "listed"), ("region", "east")]
    );
    assert_eq!(
        first.sorts.iter().map(|sort| (sort.column.as_str(), sort.direction)).collect::<Vec<_>>(),
        [("bucket", database::SortDirection::Ascending), ("id", database::SortDirection::Descending)]
    );

    click(cx, "sqlite-page-next");
    page.update_in(cx, |page, window, _| window.focus(&page.grid_focus));
    cx.simulate_keystrokes("right right down");
    cx.run_until_parked();
    let saved = browse(cx);
    assert_eq!(saved.1.page, 1);
    assert_eq!(saved.2, Some(cells::CellPosition { row: 1, column: 1 }));
    assert_eq!(saved.3, expected[100..]);

    click(cx, "sqlite-relation-1");
    assert_eq!(browse(cx).3, [1], "a second table opens with its own data and browse state");
    assert!(browse(cx).1.filters.is_empty());
    click(cx, "sqlite-relation-0");
    assert_eq!(browse(cx), saved, "returning to the first table preserves the browse state");

    page.update_in(cx, |page, window, _| window.focus(&page.tab_focus));
    cx.simulate_keystrokes("left");
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.active_sql().is_some()));
    cx.simulate_keystrokes("right");
    cx.run_until_parked();
    assert_eq!(browse(cx), saved, "returning from SQL preserves both lists, page, selected cell, and rows");

    click(cx, "sqlite-column-id");
    let (_, promoted, _, promoted_ids) = browse(cx);
    assert_eq!(promoted.page, 0);
    assert_eq!(promoted.filters, first.filters);
    assert_eq!(promoted.sorts, [first.sorts[1].clone(), first.sorts[0].clone()]);
    let expected_new_order: Vec<_> = (1..=520).rev().filter(|id| id % 4 == 1).take(100).collect();
    assert_eq!(promoted_ids, expected_new_order, "promoting a secondary sort retains its direction");

    click(cx, "sqlite-filter-column-region");
    cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-a backspace enter" } else { "ctrl-a backspace enter" });
    cx.run_until_parked();
    assert_eq!(browse(cx).1.filters, [first.filters[0].clone()], "clearing one column preserves the other filter");
    click(cx, "sqlite-clear-filter");
    let (_, cleared, _, unfiltered_ids) = browse(cx);
    assert!(cleared.filters.is_empty());
    assert_eq!(cleared.sorts, promoted.sorts);
    assert_eq!(unfiltered_ids, (421..=520).rev().collect::<Vec<_>>());
}

#[gpui::test]
fn native_database_page_browses_sqlite_and_preserves_results_after_a_failed_query(cx: &mut gpui::TestAppContext) {
    let root = crate::qa_workbench_tests::fresh("native-database");
    let path = root.join("inventory.sqlite");
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection.execute_batch("CREATE TABLE inventory (quantity INTEGER); INSERT INTO inventory VALUES (42);").unwrap();

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.tabs.open_error = Some(("inventory.sqlite".into(), "Could not open as text.".into()));
        window.dispatch_action(Box::new(OpenDatabaseManager), cx);
    });
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) if workbench.tabs.page_active => page,
        _ => panic!("the native database command did not open its editor tab"),
    });
    assert!(cx.debug_bounds("native-database").is_some());
    page.update_in(cx, |page, window, cx| page.load(path, window, cx));
    cx.run_until_parked();
    page.update(cx, |page, cx| page.filter.update(cx, |field, cx| field.set_text("VENT", cx)));
    cx.run_until_parked();
    let row = cx.debug_bounds("sqlite-relation-0").expect("the filtered database table is drawn");
    cx.simulate_click(row.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    assert_eq!(
        page.read_with(cx, |page, _| page.tabs.active().unwrap().state.rows_output().map(|output| output.snapshot.preview.rows.clone())),
        Some(vec![vec![Cell::Integer(42)]])
    );

    let (data_tab, sql_tab) =
        page.read_with(cx, |page, _| (page.tabs.active().unwrap().id, page.tabs.tabs().iter().find(|tab| tab.kind == TabKind::Sql).unwrap().id));
    page.update(cx, |page, cx| page.select_tab(sql_tab, cx));
    cx.run_until_parked();
    let sash = cx.debug_bounds("sqlite-results-sash").expect("SQL has an adjustable divider");
    let initial_height = cx.debug_bounds("sqlite-sql-editor").unwrap().size.height;
    let handle = sash.center();
    cx.simulate_mouse_down(handle, MouseButton::Left, gpui::Modifiers::none());
    cx.simulate_mouse_move(handle + gpui::point(px(0.), px(26.)), Some(MouseButton::Left), gpui::Modifiers::none());
    cx.simulate_mouse_up(handle + gpui::point(px(0.), px(26.)), MouseButton::Left, gpui::Modifiers::none());
    cx.run_until_parked();
    assert!(cx.debug_bounds("sqlite-sql-editor").unwrap().size.height > initial_height);
    let dragged_height = cx.debug_bounds("sqlite-sql-editor").unwrap().size.height;
    cx.simulate_keystrokes("up");
    cx.run_until_parked();
    assert!(cx.debug_bounds("sqlite-sql-editor").unwrap().size.height < dragged_height);

    let query = |cx: &mut gpui::VisualTestContext, sql: &str| {
        page.update_in(cx, |page, window, cx| {
            page.active_sql().unwrap().update(cx, |field, cx| field.set_text(sql, cx));
            window.focus(&page.active_sql().unwrap().focus_handle(cx));
        });
        cx.simulate_keystrokes("cmd-enter");
        cx.run_until_parked();
    };
    query(cx, "SELECT quantity * 2 FROM inventory;");
    assert_eq!(
        page.read_with(cx, |page, _| page.tabs.active().unwrap().state.rows_output().map(|output| output.snapshot.preview.rows.clone())),
        Some(vec![vec![Cell::Integer(84)]])
    );
    page.update_in(cx, |page, window, cx| {
        page.active_sql().unwrap().update(cx, |field, cx| field.set_text("SELECT 999;", cx));
        page.run_sql(window, cx);
        page.cancel_operation(cx);
    });
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        assert_eq!(page.info.as_deref(), Some(t("Query cancelled.")));
        assert_eq!(page.tabs.active().unwrap().state.rows_output().unwrap().snapshot.preview.rows, [vec![Cell::Integer(84)]]);
    });
    query(cx, "UPDATE inventory SET quantity = 0 RETURNING quantity;");
    page.read_with(cx, |page, _| {
        assert!(page.tabs.active().unwrap().state.error.is_some(), "the rejected write must be reported");
        assert_eq!(page.tabs.active().unwrap().state.rows_output().unwrap().snapshot.preview.rows, [vec![Cell::Integer(84)]]);
    });
    page.update(cx, |page, cx| page.select_tab(data_tab, cx));
    assert_eq!(page.read_with(cx, |page, _| page.tabs.active().unwrap().state.rows_output().unwrap().snapshot.preview.rows.clone()), [vec![Cell::Integer(42)]]);
    page.update(cx, |page, cx| page.select_tab(sql_tab, cx));
    assert!(page.read_with(cx, |page, cx| page.active_sql().unwrap().read(cx).text().starts_with("UPDATE inventory")));
    let quantity = connection.query_row("SELECT quantity FROM inventory", [], |row| row.get::<_, i64>(0)).unwrap();
    assert_eq!(quantity, 42);
    cx.simulate_resize(gpui::size(px(620.), px(700.)));
    cx.run_until_parked();
    assert!(cx.debug_bounds("sqlite-grid-scroll").is_some());
    let catalog = cx.debug_bounds("sqlite-catalog").unwrap();
    let tabs = cx.debug_bounds("sqlite-tab-strip").unwrap();
    assert!(catalog.right() <= tabs.left() + px(1.));

    let add_sql = cx.debug_bounds("sqlite-new-sql").unwrap().center();
    cx.simulate_click(add_sql, gpui::Modifiers::none());
    cx.run_until_parked();
    let second_sql = page.read_with(cx, |page, cx| {
        assert!(page.active_sql().unwrap().read(cx).text().is_empty());
        page.tabs.active().unwrap().id
    });
    let columns = vec!["x"; 14].join(", ");
    query(cx, &format!("WITH RECURSIVE numbers(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM numbers WHERE x<120) SELECT {columns} FROM numbers"));
    page.update(cx, |page, cx| {
        let tab = page.tabs.active().unwrap();
        tab.state.grid_x.set_offset(gpui::point(px(-130.), px(0.)));
        tab.state.grid_y.0.borrow().base_handle.set_offset(gpui::point(px(0.), px(-180.)));
        cx.notify();
    });
    cx.run_until_parked();
    let offset = |cx: &gpui::VisualTestContext| {
        page.read_with(cx, |page, _| {
            let tab = page.tabs.active().unwrap();
            (tab.state.grid_x.offset().x, tab.state.grid_y.0.borrow().base_handle.offset().y)
        })
    };
    let before = offset(cx);
    assert!(before.0 < px(0.) && before.1 < px(0.), "{before:?}");
    page.update(cx, |page, cx| page.select_tab(sql_tab, cx));
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, cx| page.active_sql().unwrap().read(cx).text().starts_with("UPDATE inventory")));
    page.update(cx, |page, cx| page.select_tab(second_sql, cx));
    cx.run_until_parked();
    assert_eq!(offset(cx), before);
}

#[gpui::test]
fn native_database_backs_up_and_restores_sqlite_into_a_new_file(cx: &mut gpui::TestAppContext) {
    if std::env::var_os("DATAFLECT_STATE_DIR").is_none() {
        crate::test_sshd::skip_missing("native-recovery-schedule-fixture");
        return;
    }
    let _english = crate::i18n::LangGuard::set("en");
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("inventory.sqlite");
    let backup = root.path().join("backup.sqlite");
    let restored = root.path().join("restored.sqlite");
    let connection = rusqlite::Connection::open(&source).unwrap();
    connection
        .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE inventory(id INTEGER PRIMARY KEY, sku TEXT UNIQUE); INSERT INTO inventory VALUES (7,'İstanbul');")
        .unwrap();

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(660.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| page.load(source.clone(), window, cx));
    cx.run_until_parked();

    let pick = |cx: &mut gpui::VisualTestContext, query: &str| {
        cx.simulate_input(query);
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    };
    let open_recovery = |cx: &mut gpui::VisualTestContext| {
        let bounds = cx.debug_bounds("postgres-probe").expect("connections menu appears");
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        pick(cx, "SQLite backup and restore");
    };
    open_recovery(cx);
    pick(cx, "Back up the open SQLite database");
    assert!(cx.did_prompt_for_new_path());
    cx.simulate_new_path_selection(|_| Some(backup.clone()));
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.info.as_deref() == Some("Verified SQLite backup saved to backup.sqlite.")));
    let backup_ready = std::time::Instant::now();
    let archive_bytes = backup.metadata().unwrap().len();

    connection.execute("UPDATE inventory SET sku='new live value'", []).unwrap();
    open_recovery(cx);
    pick(cx, "Restore a SQLite backup");
    cx.simulate_path_selection(Some(vec![backup.clone()]));
    cx.run_until_parked();
    assert!(cx.did_prompt_for_new_path());
    let restore_started = std::time::Instant::now();
    let backup_age = restore_started.duration_since(backup_ready);
    cx.simulate_new_path_selection(|_| Some(restored.clone()));
    cx.run_until_parked();
    let restore_complete = restore_started.elapsed();
    let restored = rusqlite::Connection::open_with_flags(restored, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    assert_eq!(restored.query_row("SELECT sku FROM inventory WHERE id=7", [], |row| row.get::<_, String>(0)).unwrap(), "İstanbul");
    let schema = |connection: &rusqlite::Connection| {
        connection.query_row("SELECT sql FROM sqlite_schema WHERE name='inventory' AND type='table'", [], |row| row.get::<_, String>(0)).unwrap()
    };
    assert_eq!(schema(&restored), schema(&connection));
    assert_eq!(restored.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0)).unwrap(), "ok");
    let restore_verified = restore_started.elapsed();
    assert!(page.read_with(cx, |page, _| page.info.as_deref().is_some_and(|status| status.contains("restored.sqlite"))));
    let runs = recovery_jobs_store::Store::open_default().unwrap().snapshot(recovery_jobs_store::now().unwrap()).unwrap().runs;
    let runs: Vec<_> = runs.into_iter().filter(|run| run.source == recovery_jobs_store::RunSource::SQLite).take(2).collect();
    assert!(matches!(
        runs.as_slice(),
        [
            recovery_jobs_store::Run { operation: recovery_jobs_store::Operation::Restore, outcome: recovery_jobs_store::Outcome::Succeeded, job_id: None, .. },
            recovery_jobs_store::Run { operation: recovery_jobs_store::Operation::Backup, outcome: recovery_jobs_store::Outcome::Succeeded, job_id: None, .. }
        ]
    ));

    let restore_attempt = |cx: &mut gpui::VisualTestContext, archive: &Path, destination: &Path, expected: &str| {
        open_recovery(cx);
        pick(cx, "Restore a SQLite backup");
        cx.simulate_path_selection(Some(vec![archive.to_owned()]));
        cx.run_until_parked();
        assert!(cx.did_prompt_for_new_path());
        cx.simulate_new_path_selection(|_| Some(destination.to_owned()));
        cx.run_until_parked();
        page.read_with(cx, |page, _| {
            assert_eq!(page.error.as_deref(), Some(expected));
            assert!(page.info.is_none());
            assert!(!page.busy && !page.choosing_file && page.sqlite_recovery_work.is_none());
        });
    };
    let occupied = root.path().join("occupied.sqlite");
    rusqlite::Connection::open(&occupied).unwrap().execute_batch("CREATE TABLE sentinel(label TEXT); INSERT INTO sentinel VALUES ('before restore');").unwrap();
    let occupied_bytes = std::fs::read(&occupied).unwrap();
    restore_attempt(cx, &backup, &occupied, "The destination or a SQLite journal already exists. Choose a new filename.");
    assert_eq!(std::fs::read(&occupied).unwrap(), occupied_bytes);

    // This archive opens and passes page integrity checks. Refusal must happen
    // during foreign-key verification of the staged database, before publication.
    let invalid = root.path().join("orphaned.sqlite");
    let invalid_archive = rusqlite::Connection::open(&invalid).unwrap();
    invalid_archive
        .execute_batch("PRAGMA foreign_keys=OFF; CREATE TABLE parent(id INTEGER PRIMARY KEY); CREATE TABLE child(id REFERENCES parent(id)); INSERT INTO child VALUES (99);")
        .unwrap();
    assert_eq!(invalid_archive.query_row("PRAGMA integrity_check", [], |row| row.get::<_, String>(0)).unwrap(), "ok");
    drop(invalid_archive);
    let forbidden = root.path().join("must-not-publish.sqlite");
    let directory_entries = || {
        let mut names = std::fs::read_dir(root.path()).unwrap().map(|entry| entry.unwrap().file_name()).collect::<Vec<_>>();
        names.sort_unstable();
        names
    };
    let before = directory_entries();
    restore_attempt(cx, &invalid, &forbidden, "The SQLite copy failed integrity or foreign key verification.");
    assert_eq!(directory_entries(), before, "the rejected restore must leave no destination, sidecars, or staging files");
    assert_eq!(connection.query_row("SELECT sku FROM inventory WHERE id=7", [], |row| row.get::<_, String>(0)).unwrap(), "new live value");
    assert_eq!(restored.query_row("SELECT sku FROM inventory WHERE id=7", [], |row| row.get::<_, String>(0)).unwrap(), "İstanbul");
    let history = recovery_jobs_store::Store::open_default().unwrap().snapshot(recovery_jobs_store::now().unwrap()).unwrap();
    let rejected = history.runs.iter().filter(|run| run.source == recovery_jobs_store::RunSource::SQLite).take(2).collect::<Vec<_>>();
    assert_eq!(rejected.len(), 2);
    assert!(
        rejected
            .iter()
            .all(|run| run.operation == recovery_jobs_store::Operation::Restore && run.outcome == recovery_jobs_store::Outcome::Failed && run.job_id.is_none())
    );

    drop(connection);
    let changed_source = "The SQLite recovery source changed. Reopen the database or select the backup again.";
    for (operation, selected, sentinel) in
        [(recovery_jobs_store::Operation::Backup, &source, "new live value"), (recovery_jobs_store::Operation::Restore, &backup, "İstanbul")]
    {
        open_recovery(cx);
        match operation {
            recovery_jobs_store::Operation::Backup => pick(cx, "Back up the open SQLite database"),
            recovery_jobs_store::Operation::Restore => {
                pick(cx, "Restore a SQLite backup");
                cx.simulate_path_selection(Some(vec![selected.clone()]));
                cx.run_until_parked();
            }
        }
        assert!(cx.did_prompt_for_new_path());

        let original = selected.with_extension("original");
        std::fs::rename(selected, &original).unwrap();
        rusqlite::Connection::open(selected)
            .unwrap()
            .execute_batch("CREATE TABLE inventory(id INTEGER PRIMARY KEY, sku TEXT UNIQUE); INSERT INTO inventory VALUES (7,'replacement');")
            .unwrap();
        let destination = selected.with_extension("must-not-publish");
        let before = directory_entries();
        cx.simulate_new_path_selection(|_| Some(destination.clone()));
        cx.run_until_parked();
        assert_eq!(directory_entries(), before, "source replacement must not create output or staging files");
        page.read_with(cx, |page, _| {
            assert_eq!(page.error.as_deref(), Some(changed_source));
            assert!(page.info.is_none() && !page.busy && !page.choosing_file && page.sqlite_recovery_work.is_none());
        });
        let sku = |path: &Path| {
            rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap()
                .query_row("SELECT sku FROM inventory WHERE id=7", [], |row| row.get::<_, String>(0))
                .unwrap()
        };
        assert_eq!(sku(selected), "replacement");
        assert_eq!(sku(&original), sentinel);
        let history = recovery_jobs_store::Store::open_default().unwrap().snapshot(recovery_jobs_store::now().unwrap()).unwrap();
        assert!(matches!(
            history.runs.first(),
            Some(run) if run.source == recovery_jobs_store::RunSource::SQLite
                && run.operation == operation && run.outcome == recovery_jobs_store::Outcome::Failed && run.job_id.is_none()
        ));
    }
    report_recovery_sample("sqlite", rusqlite::version(), archive_bytes, backup_age, restore_complete, restore_verified);
}

pub(super) fn report_recovery_sample(
    engine: &str,
    server_version: &str,
    archive_bytes: u64,
    backup_age: std::time::Duration,
    restore_complete: std::time::Duration,
    restore_verified: std::time::Duration,
) {
    let sample = serde_json::json!({
        "engine": engine,
        "server_version": server_version,
        "archive_bytes": archive_bytes,
        "verified_backup_age_ms": backup_age.as_millis(),
        "restore_complete_ms": restore_complete.as_millis(),
        "restore_verified_ms": restore_verified.as_millis(),
    });
    println!("RECOVERY_SAMPLE {sample}");
}
