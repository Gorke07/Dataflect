use super::*;

#[gpui::test]
fn native_sqlite_fits_columns_to_the_loaded_preview_with_mouse_keyboard_and_accessibility(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("column-fit.sqlite");
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE inventory(id INTEGER PRIMARY KEY, label TEXT);
             WITH RECURSIVE numbers(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM numbers WHERE n<85)
             INSERT INTO inventory SELECT n, 'short' FROM numbers;",
        )
        .unwrap();
    connection.execute("UPDATE inventory SET label=?1 WHERE id=85", ["üzüm 🚀 ".repeat(8)]).unwrap();
    drop(connection);
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(900.), px(780.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| page.load(path, window, cx));
    cx.run_until_parked();
    page.update_in(cx, |page, window, cx| page.open_relation(0, window, cx));
    cx.run_until_parked();

    let width = |cx: &mut gpui::VisualTestContext| cx.debug_bounds("sqlite-cell-0-1").unwrap().size.width;
    assert_eq!(width(cx), px(COLUMN_WIDTH));
    let divider = cx.debug_bounds("database-column-width-1").unwrap().center();
    cx.simulate_event(gpui::MouseDownEvent {
        position: divider,
        button: gpui::MouseButton::Left,
        modifiers: gpui::Modifiers::none(),
        click_count: 2,
        first_mouse: false,
    });
    cx.simulate_event(gpui::MouseUpEvent { position: divider, button: gpui::MouseButton::Left, modifiers: gpui::Modifiers::none(), click_count: 2 });
    cx.run_until_parked();
    let fitted = width(cx);
    assert!(fitted > px(240.) && fitted < px(640.), "the long row below the visible viewport contributes to the fit");
    assert_eq!(cx.debug_bounds("sqlite-column-label").unwrap().size.width, fitted);
    assert!(page.read_with(cx, |page, _| page.tabs.active().unwrap().state.browse.sorts.is_empty()));

    cx.simulate_keystrokes("home");
    cx.run_until_parked();
    assert_eq!(width(cx), px(COLUMN_WIDTH));
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(width(cx), fitted);
    cx.simulate_keystrokes("home");
    cx.run_until_parked();

    let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
    let tree = snapshot.to_tree();
    let (id, node) = tree
        .nodes
        .iter()
        .find(|(_, node)| node.role() == accesskit::Role::Splitter && node.label() == Some("Resize column label"))
        .expect("column divider is exposed");
    assert!(node.supports_action(accesskit::Action::Click) && node.supports_action(accesskit::Action::SetValue));
    let request = accesskit::ActionRequest { action: accesskit::Action::Click, target_tree: accesskit::TreeId::ROOT, target_node: *id, data: None };
    workbench.update_in(cx, |workbench, window, cx| workbench.a11y_action_for_test(&request, &snapshot, window, cx));
    cx.run_until_parked();
    assert_eq!(width(cx), fitted);
}
