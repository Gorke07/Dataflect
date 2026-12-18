use accesskit::{Action, ActionData, ActionRequest, Role, TreeId};

use super::*;

#[gpui::test]
fn native_server_sql_divider_resizes_by_mouse_keyboard_and_accessibility_per_document(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| {
        let endpoint = Endpoint::parse("reader@127.0.0.1 fixture").unwrap();
        let catalog = driver::RemoteCatalog { relations: Vec::new(), more: false, timescale: Vec::new() };
        page.postgres.session =
            Some(crate::workbench::database_glue::postgres::workspace::Session::new(endpoint, None, String::new(), catalog, None, window, cx));
        page.open_remote_saved_query("SELECT 42", window, cx);
        let editor = &mut page.postgres.session.as_mut().unwrap().sql;
        assert_eq!(editor.tab_id, 2, "fixture document identity");
        editor.set_result(
            SqlMode::Run,
            Preview { columns: vec!["value".into()], rows: vec![vec![database::Cell::Integer(42)]], more_rows: false, hidden_columns: 0 },
            "SELECT 42".into(),
            Vec::new(),
        );
    });
    let paint = |cx: &mut gpui::VisualTestContext| {
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear());
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear());
    };
    let height = |cx: &mut gpui::VisualTestContext| cx.debug_bounds("postgres-sql-editor-pane").expect("SQL editor pane").size.height;
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).expect("visible workspace control");
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        paint(cx);
    };
    paint(cx);
    let initial_height = height(cx);
    let sash = cx.debug_bounds(SASH).expect("native SQL results divider");
    let drag_end = sash.center() + gpui::point(px(0.), px(48.));
    cx.simulate_mouse_down(sash.center(), MouseButton::Left, gpui::Modifiers::none());
    cx.simulate_mouse_move(drag_end, Some(MouseButton::Left), gpui::Modifiers::none());
    cx.simulate_mouse_up(drag_end, MouseButton::Left, gpui::Modifiers::none());
    paint(cx);
    assert_eq!(height(cx), initial_height + px(48.));
    cx.simulate_keystrokes("up");
    paint(cx);
    assert_eq!(height(cx), initial_height + px(32.));

    let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
    let tree = snapshot.to_tree();
    let (node_id, node) = tree.nodes.iter().find(|(_, node)| node.role() == Role::Splitter && node.label() == Some("Resize SQL results")).unwrap();
    assert!(node.supports_action(Action::SetValue));
    assert_eq!(node.numeric_value(), Some(f64::from(height(cx) / px(1.))));
    let requested = node.numeric_value().unwrap() + node.numeric_value_step().unwrap();
    workbench.update_in(cx, |workbench, window, cx| {
        let request =
            ActionRequest { action: Action::SetValue, target_node: *node_id, target_tree: TreeId::ROOT, data: Some(ActionData::NumericValue(requested)) };
        workbench.a11y_action_for_test(&request, &snapshot, window, cx);
    });
    paint(cx);
    let first_height = height(cx);
    assert_eq!(first_height, initial_height + px(48.));

    click(cx, "postgres-new-sql");
    assert_eq!(height(cx), initial_height, "the next SQL document starts at its own default height");
    click(cx, SASH);
    cx.simulate_keystrokes("home");
    paint(cx);
    let second_height = height(cx);
    assert!(second_height < initial_height);
    click(cx, "postgres-document-2");
    assert_eq!(height(cx), first_height);
    page.read_with(cx, |page, cx| {
        let editor = &page.postgres.session.as_ref().unwrap().sql;
        assert_eq!(editor.field.read(cx).text(), "SELECT 42");
        assert_eq!(editor.preview_for_test().unwrap().1.rows, [vec![database::Cell::Integer(42)]]);
    });
    click(cx, "postgres-document-3");
    assert_eq!(height(cx), second_height);

    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    paint(cx);
    assert!(cx.debug_bounds(SASH).is_some());
    click(cx, "postgres-document-2");
    assert!(cx.debug_bounds("postgres-sql-grid").is_some(), "compact view retains the result grid");
    assert!(height(cx) <= first_height);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    paint(cx);
    assert_eq!(height(cx), first_height, "viewport constraints do not replace the document preference");

    let _turkish = crate::i18n::LangGuard::set("tr");
    workbench.update(cx, |workbench, cx| {
        workbench.chrome.panel = Some(crate::workbench::Panel::Explorer);
        cx.notify();
    });
    page.update(cx, |page, cx| {
        page.postgres.session.as_mut().unwrap().history.record("SELECT 42");
        cx.notify();
    });
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    paint(cx);
    click(cx, SASH);
    cx.simulate_keystrokes("home");
    paint(cx);
    let minimum = height(cx);
    let toolbar = cx.debug_bounds("postgres-sql-actions").unwrap();
    let viewport = cx.debug_bounds("extension-code-viewport").unwrap();
    assert!(viewport.size.height >= px(crate::input::DATABASE_SQL_MIN_VIEW_HEIGHT));
    assert!(viewport.bottom() <= toolbar.top() && toolbar.bottom() <= cx.debug_bounds(SASH).unwrap().top());
    let buttons = ["postgres-run", "postgres-run-script", "postgres-explain", "postgres-query-history"];
    let first_row = cx.debug_bounds("postgres-run").unwrap().top();
    assert!(buttons.iter().all(|key| cx.debug_bounds(key).unwrap().top() == first_row));
    for key in buttons {
        let bounds = cx.debug_bounds(key).unwrap();
        let visible = workbench
            .update_in(cx, |_, window, cx| crate::a11y_controls::bounds_of(cx, window, "Database Manager", key))
            .unwrap_or_else(|| panic!("missing action {key}"));
        assert!(visible.size.width >= bounds.size.width - px(2.) && visible.size.height >= bounds.size.height - px(2.), "clipped action {key}");
    }
    cx.simulate_keystrokes("down");
    paint(cx);
    assert!(height(cx) > minimum);
    let sash = cx.debug_bounds(SASH).unwrap().center();
    cx.simulate_mouse_down(sash, MouseButton::Left, gpui::Modifiers::none());
    cx.simulate_mouse_move(sash - gpui::point(px(0.), px(80.)), Some(MouseButton::Left), gpui::Modifiers::none());
    cx.simulate_mouse_up(sash - gpui::point(px(0.), px(80.)), MouseButton::Left, gpui::Modifiers::none());
    paint(cx);
    assert_eq!(height(cx), minimum, "pointer and Home use the same measured minimum");
    click(cx, "postgres-query-history");
    assert!(page.read_with(cx, |page, _| page.a11y_picker().is_some()));
}
