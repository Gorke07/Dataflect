use super::*;

#[gpui::test]
fn native_database_preview_sqlite_keyboard_smoke(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let scratch = tempfile::tempdir().expect("disposable preview directory");
    let path = scratch.path().join("preview.sqlite");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE accounts(id INTEGER PRIMARY KEY, code TEXT); INSERT INTO accounts VALUES (1,'alpha'),(2,'beta'),(3,'gamma');
                        CREATE VIEW account_codes AS SELECT code FROM accounts;",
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
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let choose = |cx: &mut gpui::VisualTestContext, value: &str| {
        cx.simulate_input(value);
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    };
    let catalog_disclosure = |cx: &mut gpui::VisualTestContext| {
        let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
        let (_, node) =
            snapshot.to_tree().nodes.into_iter().find(|(_, node)| node.role() == accesskit::Role::Button && node.label() == Some("Tables and views"))?;
        let expanded = node.is_expanded()?;
        assert_eq!(node.description(), Some(if expanded { "Hide tables and views" } else { "Show tables and views" }));
        Some(expanded)
    };
    let select_tab = |cx: &mut gpui::VisualTestContext, label: &str| {
        let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
        let node = snapshot
            .to_tree()
            .nodes
            .into_iter()
            .find_map(|(id, node)| (node.role() == accesskit::Role::Tab && node.label() == Some(label)).then_some(id))
            .expect("visible database tab");
        let request = accesskit::ActionRequest { action: accesskit::Action::Click, target_tree: accesskit::TreeId::ROOT, target_node: node, data: None };
        workbench.update_in(cx, |workbench, window, cx| workbench.a11y_action_for_test(&request, &snapshot, window, cx));
        cx.run_until_parked();
    };
    click(cx, "sqlite-open");
    cx.simulate_path_selection(Some(vec![path]));
    cx.run_until_parked();
    cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-shift-o" } else { "ctrl-shift-o" });
    cx.run_until_parked();
    page.update_in(cx, |page, window, cx| {
        let finder = page.a11y_picker().expect("object finder open").read(cx).a11y_view(8, window);
        assert!(finder.bounds.is_some_and(|bounds| bounds.width() >= 300.), "finder should fit a qualified name");
    });
    choose(cx, "main.accounts");
    click(cx, "sqlite-browse-columns");
    cx.simulate_input("code");
    cx.run_until_parked();
    page.update_in(cx, |page, window, cx| {
        page.a11y_picker().unwrap().update(cx, |picker, cx| {
            assert_eq!(picker.labels()[0], "code");
            picker.a11y_choose(0, true, cx);
            assert!(!picker.a11y_view(2, window).checked.unwrap()[0]);
            picker.a11y_apply(cx);
        });
    });
    cx.run_until_parked();
    assert_eq!(
        page.read_with(cx, |page, _| {
            let state = &page.tabs.active().unwrap().state;
            state.table_column_widths.visible(&state.output.as_ref().unwrap().snapshot.preview.columns)
        }),
        [0]
    );
    cx.run_until_parked();
    assert!(cx.debug_bounds("sqlite-cell-0-0").is_some());
    page.update_in(cx, |page, window, _| window.focus(&page.grid_focus));
    cx.simulate_keystrokes("right right");
    cx.run_until_parked();
    assert_eq!(page.read_with(cx, |page, _| page.tabs.active().unwrap().state.output.as_ref().unwrap().cell.unwrap().column), 0);
    click(cx, "sqlite-browse-search");
    choose(cx, "ETA");
    assert!(page.read_with(cx, |page, _| {
        let tab = page.tabs.active().unwrap();
        tab.state.browse.search.as_deref() == Some("ETA")
            && tab.state.output.as_ref().unwrap().snapshot.preview.rows[0][0] == Cell::Integer(2)
            && tab.state.output.as_ref().unwrap().snapshot.preview.rows.len() == 1
    }));
    click(cx, "sqlite-browse-search");
    cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-a backspace enter" } else { "ctrl-a backspace enter" });
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.tabs.active().unwrap().state.browse.search.is_none()));
    click(cx, "sqlite-browse-columns");
    cx.simulate_input("code");
    cx.run_until_parked();
    page.update_in(cx, |page, _, cx| {
        page.a11y_picker().unwrap().update(cx, |picker, cx| {
            picker.a11y_choose(0, true, cx);
            picker.a11y_apply(cx);
        });
    });
    cx.run_until_parked();
    cx.run_until_parked();
    assert!(cx.debug_bounds("sqlite-cell-0-1").is_some());
    click(cx, "sqlite-inspect-row");
    assert!(cx.debug_bounds("database-row-inspector").is_some());
    let inspected = |cx: &mut gpui::VisualTestContext| {
        workbench.update_in(cx, |workbench, window, cx| {
            let tree = workbench.a11y_snapshot(window, cx).to_tree();
            tree.nodes
                .iter()
                .filter(|(_, node)| node.description() == Some("Shown in row inspector"))
                .filter_map(|(_, node)| node.label().map(str::to_owned))
                .collect::<Vec<_>>()
        })
    };
    assert_eq!(inspected(cx), ["Select row 1"]);
    click(cx, "sqlite-cell-1-1");
    assert_eq!(inspected(cx), ["Select row 2"]);
    click(cx, "sqlite-cell-0-1");
    assert_eq!(inspected(cx), ["Select row 1"]);
    click(cx, "database-row-json");
    click(cx, "database-row-copy");
    page.update_in(cx, |_, _, cx| {
        let clipboard = cx.read_from_clipboard().unwrap().text().unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&clipboard).unwrap(), serde_json::json!({"id": 1, "code": "alpha"}));
    });
    click(cx, "database-row-close");
    assert!(inspected(cx).is_empty());
    assert!(page.read_with(cx, |page, _| page.tabs.active().unwrap().state.output.as_ref().unwrap().row_inspector.is_none()));
    click(cx, "sqlite-browse-filter");
    choose(cx, "code");
    choose(cx, "ALP");
    let release = |cx: &mut gpui::VisualTestContext, key| {
        cx.simulate_event(gpui::KeyUpEvent { keystroke: gpui::Keystroke::parse(key).expect("valid test key") });
        cx.run_until_parked();
    };
    release(cx, "enter");
    assert!(page.read_with(cx, |page, _| page.a11y_picker().is_none()), "releasing Enter must not reopen the filter picker");
    page.update_in(cx, |page, window, _| window.focus(&page.grid_focus));
    cx.simulate_keystrokes("right right");
    cx.run_until_parked();

    let suffix = " FROM accounts AS sample ORDER BY id";
    let cell = |value: &str| Cell::Text { value: value.into(), complete: true };
    for (width, height) in [(660., 780.), (900., 600.), (1280., 800.), (1920., 1080.), (3840., 2160.)] {
        cx.simulate_resize(gpui::size(px(width), px(height)));
        cx.run_until_parked();
        if width == 660. {
            assert_eq!(catalog_disclosure(cx), Some(true));
            let grid = cx.debug_bounds("sqlite-grid-scroll").expect("table grid");
            click(cx, "database-toggle-catalog");
            assert_eq!(catalog_disclosure(cx), Some(false));
            let expanded_grid = cx.debug_bounds("sqlite-grid-scroll").expect("table grid without the catalog");
            assert!(expanded_grid.size.width > grid.size.width);
            cx.simulate_keystrokes("space");
            release(cx, "space");
            assert_eq!(catalog_disclosure(cx), Some(true), "Space should open the catalog from its toggle");
            // New connection, connection actions and the connection splitter precede the search field.
            cx.simulate_keystrokes("tab tab tab tab");
            cx.run_until_parked();
            assert!(page.update_in(cx, |page, window, cx| page.filter.focus_handle(cx).is_focused(window)), "Tab should reach the object search field");
            cx.simulate_keystrokes("shift-tab shift-tab shift-tab shift-tab enter");
            release(cx, "enter");
            assert_eq!(catalog_disclosure(cx), Some(false), "Shift+Tab and Enter should close the catalog from its search field");
            click(cx, "database-toggle-catalog");
        } else {
            assert_eq!(catalog_disclosure(cx), Some(true));
            assert!(cx.debug_bounds("sqlite-catalog").is_some());
        }
        if width >= 1920. {
            click(cx, "sqlite-inspect-row");
            click(cx, "database-row-json");
            let panel = cx.debug_bounds("database-row-inspector").expect("row details");
            let grid = cx.debug_bounds("sqlite-grid-scroll").expect("table next to details");
            assert!(panel.size.width > px(400.) && panel.size.width <= px(600.));
            assert!(grid.right() <= panel.left() + px(1.) && grid.size.width >= panel.size.width * 2., "grid {grid:?}, panel {panel:?}");
            eprintln!("{width}×{height}: row detail width {:?}, table width {:?}", panel.size.width, grid.size.width);
            click(cx, "database-row-close");
        }
        let filter_summary = cx.debug_bounds("sqlite-browse-summary").expect("filter summary");
        assert!(filter_summary.size.height <= px(60.), "filter and its clear button must leave space for rows at {width} px");
        let filtered = page.read_with(cx, |page, _| {
            let tab = page.tabs.active().expect("data tab");
            assert!(matches!(&tab.kind, TabKind::Data(relation) if relation.name == "accounts"));
            let output = tab.state.output.as_ref().expect("filtered preview");
            assert_eq!(output.snapshot.preview.rows, [vec![Cell::Integer(1), cell("alpha")]], "filtered preview at {width} px");
            assert_eq!(output.cell, Some(cells::CellPosition { row: 0, column: 1 }), "keyboard selection at {width} px");
            (tab.id, tab.state.browse.clone(), output.cell)
        });

        select_tab(cx, "SQL 1");
        page.update_in(cx, |page, window, cx| {
            let field = page.active_sql().expect("SQL editor");
            field.update(cx, |field, cx| field.set_text(&format!("SELECT sample.co{suffix}"), cx));
            window.focus(&field.focus_handle(cx));
        });
        cx.simulate_keystrokes(&format!("end{}", " left".repeat(suffix.len())));
        cx.simulate_keystrokes("ctrl-space tab");
        cx.run_until_parked();
        assert!(page.read_with(cx, |page, cx| page.active_sql().unwrap().read(cx).text().replace('"', "") == format!("SELECT sample.code{suffix}")));
        cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-enter" } else { "ctrl-enter" });
        cx.run_until_parked();
        page.read_with(cx, |page, _| {
            let output = page.tabs.active().unwrap().state.rows_output().expect("query result");
            assert_eq!(output.snapshot.preview.columns, ["code"]);
            assert_eq!(output.snapshot.preview.rows, ["alpha", "beta", "gamma"].map(|value| vec![cell(value)]));
        });
        assert!(cx.debug_bounds("sqlite-grid-scroll").is_some());
        if width >= 1920. {
            let catalog = cx.debug_bounds("sqlite-catalog").expect("catalog");
            let editor = cx.debug_bounds("sqlite-sql-editor").expect("SQL editor");
            let results = cx.debug_bounds("sqlite-grid-scroll").expect("result grid");
            assert!(catalog.size.width > px(250.) && catalog.size.width <= px(360.));
            assert!(editor.size.height >= px(if height == 1080. { 230. } else { 500. }));
            assert!(catalog.right() <= editor.left() && editor.bottom() <= results.top());
            eprintln!("{width}×{height}: catalog {:?}, editor {:?}, result grid {:?}", catalog.size, editor.size, results.size);
        }
        if width == 660. {
            let selected = "SELECT 'picked' AS selected_scope;";
            let other = format!("{selected} SELECT 'ignored' AS different_scope;");
            page.update_in(cx, |page, window, cx| {
                let field = page.active_sql().unwrap();
                field.update(cx, |field, cx| field.set_text_at_end(&other, cx));
                window.focus(&field.focus_handle(cx));
            });
            cx.simulate_keystrokes(&format!("home {}", "shift-right ".repeat(selected.len()).trim_end()));
            cx.run_until_parked();
            for (selector, label) in [("sqlite-run", "Run selection"), ("sqlite-explain", "Explain selection")] {
                let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
                assert!(tree.nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Button && node.label() == Some(label)));
                click(cx, selector);
                page.read_with(cx, |page, cx| {
                    let field = page.active_sql().unwrap().read(cx);
                    assert_eq!(field.text().get(field.code_selection_or_cursor()), Some(selected), "{label} keeps the exact SQL selection");
                    let state = &page.tabs.active().unwrap().state;
                    assert!(state.error.is_none());
                    if selector == "sqlite-run" {
                        let output = state.rows_output().unwrap();
                        assert_eq!(output.statement.as_deref(), Some(selected));
                        assert_eq!(output.snapshot.preview.rows, [vec![cell("picked")]]);
                    } else {
                        assert!(state.shown_plan().is_some());
                    }
                });
            }
        }

        select_tab(cx, "accounts");
        assert_eq!(
            page.read_with(cx, |page, _| {
                let tab = page.tabs.active().expect("returned data tab");
                (tab.id, tab.state.browse.clone(), tab.state.rows_output().unwrap().cell)
            }),
            filtered,
            "browse and selected cell after returning at {width} px"
        );
    }

    select_tab(cx, "SQL 1");
    let set_draft = |cx: &mut gpui::VisualTestContext, text: &str| {
        page.update_in(cx, |page, window, cx| {
            let field = page.active_sql().unwrap();
            field.update(cx, |field, cx| field.set_text_at_end(text, cx));
            window.focus(&field.focus_handle(cx));
        });
        cx.run_until_parked();
    };
    let correlation = "SELECT sample.code FROM accounts AS sample WHERE EXISTS (SELECT 1 FROM accounts AS i WHERE i.code = sample.co)";
    set_draft(cx, correlation);
    cx.simulate_keystrokes("left ctrl-space tab");
    cx.run_until_parked();
    assert_eq!(
        page.read_with(cx, |page, cx| page.active_sql().unwrap().read(cx).text().replace('"', "")),
        correlation.replace(" = sample.co)", " = sample.code)")
    );
    let first = "SELECT 'first;row' AS first_value;";
    let second = "SELECT 'second' AS second_value;";
    let script = format!("{first}\n{second}");
    set_draft(cx, &script);
    let submit = if cfg!(target_os = "macos") { "cmd-enter" } else { "ctrl-enter" };
    cx.simulate_keystrokes(&format!("home {submit}"));
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        let output = page.tabs.active().unwrap().state.rows_output().unwrap();
        assert_eq!(output.snapshot.preview.rows, [vec![cell("first;row")]]);
        assert_eq!(output.statement.as_deref(), Some(first));
    });
    cx.simulate_keystrokes(&format!("end {submit}"));
    cx.run_until_parked();
    page.read_with(cx, |page, cx| {
        let output = page.tabs.active().unwrap().state.rows_output().unwrap();
        assert_eq!(output.snapshot.preview.rows, [vec![cell("second")]]);
        assert_eq!(output.statement.as_deref(), Some(second));
        assert_eq!(page.history.entries()[..2], [second, first]);
        assert_eq!(page.active_sql().unwrap().read(cx).text(), script);
    });
    cx.simulate_keystrokes(&format!("{} {submit}", if cfg!(target_os = "macos") { "cmd-a" } else { "ctrl-a" }));
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        let state = &page.tabs.active().unwrap().state;
        assert!(state.error.is_some(), "an explicit selection containing two statements is rejected");
        assert_eq!(state.rows_output().unwrap().statement.as_deref(), Some(second));
    });

    cx.simulate_resize(gpui::size(px(900.), px(780.)));
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.chrome.panel = Some(Panel::Explorer);
        workbench.chrome.sidebar_w = 260.;
        window.dispatch_action(Box::new(ShowExplorer), cx);
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(catalog_disclosure(cx), Some(true), "the File Explorer can make the workspace narrow inside a wider window");
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    cx.run_until_parked();
    select_tab(cx, "accounts");
    let grid_center = cx.debug_bounds("sqlite-grid-scroll").unwrap().center();
    cx.simulate_mouse_down(grid_center, gpui::MouseButton::Right, gpui::Modifiers::none());
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, cx| page.a11y_picker().is_some_and(|picker| picker.read(cx).is_action_menu())));
    cx.simulate_input("Open as SQL");
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    page.update_in(cx, |page, _, cx| {
        page.a11y_picker().unwrap().update(cx, |picker, cx| {
            picker.a11y_choose(0, true, cx);
            picker.a11y_apply(cx);
        });
    });
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        let state = &page.tabs.active().unwrap().state;
        assert!(state.error.is_none(), "{:?}", state.error);
        let output = state.rows_output().unwrap();
        assert_eq!(output.snapshot.preview.columns, ["code"]);
        assert_eq!(output.snapshot.preview.rows, [vec![cell("alpha")]]);
        assert_eq!(output.parameters, ["filter_1"]);
    });
    cx.simulate_resize(gpui::size(px(1600.), px(900.)));
    cx.run_until_parked();
    click(cx, "database-design-table");
    cx.simulate_input("drafted table");
    click(cx, "table-designer-column-name-0");
    cx.simulate_input("order id");
    click(cx, "designer-column-type-0");
    click(cx, "designer-type-choice-1");
    click(cx, "designer-column-key-0");
    click(cx, "table-designer-add");
    cx.simulate_input("label");
    click(cx, "designer-column-default-1");
    cx.simulate_input("fixture's label");
    click(cx, "designer-column-unique-1");
    click(cx, "designer-column-up-1");
    click(cx, "table-designer-copy");
    let ddl = page.update_in(cx, |_, _, cx| cx.read_from_clipboard().unwrap().text().unwrap());
    assert!(ddl.contains("PRIMARY KEY (\"order id\")"));
    assert!(ddl.find("\"label\"").unwrap() < ddl.find("\"order id\"").unwrap());
    let connection = rusqlite::Connection::open_in_memory().unwrap();
    connection.execute_batch(&ddl).unwrap();
    connection.execute("INSERT INTO \"drafted table\" (\"order id\") VALUES (7)", []).unwrap();
    assert_eq!(connection.query_row("SELECT label FROM \"drafted table\"", [], |row| row.get::<_, String>(0)).unwrap(), "fixture's label");
    assert!(connection.execute("INSERT INTO \"drafted table\" VALUES ('another label', 7)", []).is_err(), "primary key");
    assert!(connection.execute("INSERT INTO \"drafted table\" (\"order id\") VALUES (8)", []).is_err(), "unique default");
    let split_name = cx.debug_bounds("table-designer-name").unwrap();
    let split_preview = cx.debug_bounds("table-designer-ddl").unwrap();
    assert!(split_name.right() < split_preview.left(), "{split_name:?} should be left of {split_preview:?}");
    cx.simulate_resize(gpui::size(px(950.), px(800.)));
    cx.run_until_parked();
    let stacked_name = cx.debug_bounds("table-designer-name").unwrap();
    let stacked_preview = cx.debug_bounds("table-designer-ddl").unwrap();
    assert!(stacked_name.bottom() < stacked_preview.top());
    assert!((stacked_name.left() - stacked_preview.left()).abs() < px(2.));
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    cx.run_until_parked();
    click(cx, "table-designer-close");
    click(cx, "database-open-object");
    choose(cx, "main.account_codes");
    click(cx, "database-analyze-result");
    assert!(cx.debug_bounds("database-result-analysis").is_some());
    click(cx, "database-analysis-compare");
    let comparison = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
    let target = comparison
        .to_tree()
        .nodes
        .into_iter()
        .find_map(|(id, node)| (node.role() == accesskit::Role::Button && node.label() == Some("SQL 2")).then_some(id))
        .expect("the generated SELECT is available for comparison");
    let request = accesskit::ActionRequest { action: accesskit::Action::Click, target_tree: accesskit::TreeId::ROOT, target_node: target, data: None };
    workbench.update_in(cx, |workbench, window, cx| workbench.a11y_action_for_test(&request, &comparison, window, cx));
    cx.run_until_parked();
    assert!(cx.debug_bounds("database-comparison-counts").is_some());
    click(cx, "database-analysis-close");
    click(cx, "database-notebook");
    cx.simulate_input("# Account notes");
    click(cx, "notebook-cell-primary-0");
    click(cx, "notebook-input-1");
    cx.simulate_input("SELECT code FROM account_codes WHERE code = 'beta'");
    cx.run_until_parked();
    click(cx, "notebook-cell-primary-1");
    assert!(cx.debug_bounds("notebook-results-1").is_some());
    click(cx, "database-notebook-save");
    let notebook_path = scratch.path().join("accounts.sqlbook");
    cx.simulate_new_path_selection(|_| Some(notebook_path.clone()));
    cx.run_until_parked();
    let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&notebook_path).unwrap()).unwrap();
    assert_eq!(saved["cells"][0]["source"], "# Account notes");
    assert_eq!(saved["cells"][1]["source"], "SELECT code FROM account_codes WHERE code = 'beta'");
    click(cx, "database-notebook-open");
    cx.simulate_path_selection(Some(vec![notebook_path]));
    cx.run_until_parked();
    click(cx, "notebook-cell-primary-1");
    assert!(cx.debug_bounds("notebook-results-1").is_some());
    click(cx, "database-notebook-close");
}
