use super::*;
use gpui::{Modifiers, VisualTestContext};

pub(in crate::workbench::database_glue) fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
    cx.simulate_click(bounds.center(), Modifiers::none());
    cx.run_until_parked();
}

pub(in crate::workbench::database_glue) fn check_selection(
    page: &Entity<DatabasePage>,
    field: &Entity<TextField>,
    button: &'static str,
    cx: &mut VisualTestContext,
) {
    let draft = "SELECT 42;\nSELECT 'ö🌊' FRM bad_token";
    let start = draft.find('\n').unwrap() + 1;
    let expected = draft.find("bad_token").unwrap();
    page.update_in(cx, |_, window, cx| {
        field.update(cx, |field, cx| {
            field.set_text_at_end(draft, cx);
            field.move_to(start, cx);
        });
        window.focus(&field.focus_handle(cx));
    });
    cx.simulate_keystrokes("shift-end");
    cx.run_until_parked();
    assert_eq!(field.read_with(cx, |field, _| field.code_selection_or_cursor()), start..draft.len());
    click(cx, button);
    page.read_with(cx, |page, cx| {
        let check = page.sql_check.as_ref().unwrap();
        assert_eq!(check.position, Some(expected), "{}", check.message);
        assert!(check.message.starts_with("Line 2, column 17."), "{}", check.message);
        assert_eq!(field.read(cx).code_selection_or_cursor(), start..draft.len());
    });
    assert!(cx.update(|window, app| {
        crate::a11y_controls::snapshot(window, app).iter().any(|node| node.role == accesskit::Role::Status && node.label.starts_with("Line 2, column 17."))
    }));
    page.update_in(cx, |page, window, _| window.focus(&page.sql_check.as_ref().unwrap().go));
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(field.read_with(cx, |field, _| field.code_selection_or_cursor()), expected..expected);
    page.update_in(cx, |_, window, cx| {
        field.update(cx, |field, cx| field.move_to(1, cx));
        window.focus(&field.focus_handle(cx));
    });
    click(cx, button);
    page.read_with(cx, |page, cx| {
        assert_eq!(page.sql_check.as_ref().unwrap().message, "SQL prepared successfully from line 1, column 1.");
        assert_eq!(field.read(cx).text(), draft);
    });
    click(cx, "database-sql-check-dismiss");
    assert!(page.read_with(cx, |page, _| page.sql_check.is_none()));

    field.update(cx, |field, cx| field.set_text_at_end("SELECT CAST({{customer}} AS INTEGER)", cx));
    cx.run_until_parked();
    click(cx, button);
    assert_eq!(page.read_with(cx, |page, _| page.sql_check.as_ref().unwrap().message.clone()), "SQL prepared successfully from line 1, column 1.");
    page.update_in(cx, |_, window, cx| window.focus(&field.focus_handle(cx)));
    cx.simulate_input(" ");
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.sql_check.is_none()), "editing must invalidate the previous check");
}

#[gpui::test]
fn native_sqlite_checks_selected_sql_without_running_it(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("check.sqlite");
    rusqlite::Connection::open(&path).unwrap().execute_batch("CREATE TABLE items(id INTEGER)").unwrap();
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(850.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    click(cx, "sqlite-open");
    cx.simulate_path_selection(Some(vec![path]));
    cx.run_until_parked();
    click(cx, "sqlite-new-sql");
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("missing database manager"),
    });
    let field = page.read_with(cx, |page, _| page.active_sql().unwrap().clone());
    field.update(cx, |field, cx| field.set_text_at_end("SELECT 7", cx));
    cx.run_until_parked();
    click(cx, "sqlite-run");
    check_selection(&page, &field, "sqlite-check-sql", cx);
    page.read_with(cx, |page, _| {
        assert_eq!(page.history.entries(), ["SELECT 7"]);
        assert_eq!(page.tabs.active().unwrap().state.rows_output().unwrap().snapshot.preview.rows, [vec![Cell::Integer(7)]]);
    });
}
