use super::*;

#[gpui::test]
fn native_sql_editor_previews_and_confirms_single_data_changes(cx: &mut gpui::TestAppContext) {
    let Ok(engine) = std::env::var("DATAFLECT_TEST_NATIVE_SQL_WRITE_ENGINE") else {
        crate::test_sshd::skip_missing("native-sql-write-fixture");
        return;
    };
    assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some(), "use a disposable state directory for this test");
    let engine = match engine.as_str() {
        "postgres" => Engine::Postgres,
        "mysql" => Engine::Mysql,
        _ => panic!("unexpected reviewed SQL fixture engine"),
    };
    let fixture = |name: &str| std::env::var(format!("DATAFLECT_TEST_NATIVE_SQL_WRITE_{name}")).expect("reviewed SQL fixture variable");
    let endpoint = Endpoint::parse_for(engine, &fixture("ADDRESS")).expect("fixture endpoint");
    let ca = read_ca(Path::new(&fixture("CA"))).expect("fixture CA");
    let password = fixture("PASSWORD");
    let reader = Endpoint::parse_for(engine, &fixture("READER")).expect("read-only fixture endpoint");
    let reader_password = fixture("READER_PASSWORD");
    let relation = fixture("RELATION");
    let staging = Profile::new("SQL fixture staging", endpoint.clone(), Some(ca.clone()), Environment::Staging).expect("staging profile");
    let production = Profile::new("SQL fixture production", endpoint.clone(), Some(ca.clone()), Environment::Production).expect("production profile");
    let store = profiles::Store::open_default().expect("fixture profile store");
    store.save(&staging).expect("save staging profile");
    store.save(&production).expect("save production profile");

    let labels = || {
        let query = format!("SELECT label FROM {relation} ORDER BY id");
        let output = driver::query(reader.clone(), reader_password.clone(), Some(&ca), &query, &QueryCancellation::default()).expect("read real server rows");
        output
            .rows
            .into_iter()
            .map(|mut row| match row.pop() {
                Some(Cell::Text { value, complete: true }) => value,
                entry => panic!("expected complete label, received {entry:?}"),
            })
            .collect::<Vec<_>>()
    };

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
    let connect = |cx: &mut gpui::VisualTestContext, profile: Option<&Profile>| {
        page.update_in(cx, |page, window, cx| {
            page.connect_postgres(endpoint.clone(), Some(ca.clone()), profile.cloned(), password.clone(), window, cx);
        });
        cx.run_until_parked();
        click(cx, "postgres-document-1");
        page.read_with(cx, |page, _| {
            let session = page.postgres.session.as_ref().expect("fixture connection");
            assert_eq!(session.profile.as_ref(), profile);
            assert!(session.sql_active());
        });
    };
    let set_sql = |cx: &mut gpui::VisualTestContext, statement: &str| {
        page.update_in(cx, |page, window, cx| {
            let field = &page.postgres.session.as_ref().expect("fixture connection").sql.field;
            field.update(cx, |field, cx| field.set_text(statement, cx));
            window.focus(&field.focus_handle(cx));
        });
        cx.run_until_parked();
    };

    let update = format!("UPDATE {relation} SET label = 'reviewed' WHERE id = 1;");
    for profile in [None, Some(&production)] {
        connect(cx, profile);
        set_sql(cx, &update);
        assert!(cx.debug_bounds("postgres-sql-write-review").is_none());
        click(cx, "postgres-run");
        page.read_with(cx, |page, _| {
            let editor = &page.postgres.session.as_ref().expect("fixture connection").sql;
            assert!(editor.has_error_for_test());
            assert!(editor.write_review_for_test().is_none());
        });
        assert_eq!(labels(), ["first", "second"]);
    }

    connect(cx, Some(&staging));
    set_sql(cx, &update);
    click(cx, "postgres-run");
    assert!(page.read_with(cx, |page, _| page.postgres.session.as_ref().expect("staging connection").sql.has_error_for_test()));
    assert_eq!(labels(), ["first", "second"]);

    let unwanted = format!("UPDATE {relation} SET label = 'must not run' WHERE id = 2;");
    let draft = format!("{update} {unwanted}");
    let review_selection = |cx: &mut gpui::VisualTestContext, step: &str| {
        assert!(
            page.read_with(cx, |page, _| {
                let editor = &page.postgres.session.as_ref().expect("staging connection").sql;
                matches!(editor.write.stage, Stage::Editing)
            }),
            "{step}: older write panel is still active"
        );
        set_sql(cx, &draft);
        cx.simulate_keystrokes(&format!("home {}", "shift-right ".repeat(update.len()).trim_end()));
        cx.run_until_parked();
        page.read_with(cx, |page, cx| {
            let field = page.postgres.session.as_ref().expect("staging connection").sql.field.read(cx);
            assert_eq!(field.partial_code_selection().and_then(|range| field.text().get(range)), Some(update.as_str()));
        });
        click(cx, "postgres-sql-write-review");
        assert!(cx.debug_bounds("postgres-sql-write-panel").is_some());
        page.read_with(cx, |page, _| {
            let editor = &page.postgres.session.as_ref().expect("staging connection").sql;
            let plan = editor.write_review_for_test().unwrap_or_else(|| panic!("{step}: reviewed selection missing; editor status is {:?}", editor.error));
            assert_eq!(plan.sql(), update);
            assert_eq!(plan.action, driver::SqlWriteAction::Update);
            assert_eq!(plan.matched_rows, 1);
        });
    };
    let result_message = |cx: &gpui::VisualTestContext| {
        page.read_with(cx, |page, _| page.postgres.session.as_ref().expect("staging connection").sql.write_result_for_test().map(str::to_owned))
    };

    review_selection(cx, "review before Escape");
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    cx.run_until_parked();
    assert_eq!(labels(), ["first", "second"], "review alone must never execute the statement");
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    page.read_with(cx, |page, cx| {
        let editor = &page.postgres.session.as_ref().expect("staging connection").sql;
        assert_eq!(editor.field.read(cx).text(), draft);
        assert!(editor.write_review_for_test().is_none());
    });

    review_selection(cx, "review for stale document");
    page.update_in(cx, |page, _, cx| {
        // Change the backing document without dismissing the mounted review.
        let field = &page.postgres.session.as_ref().expect("staging connection").sql.field;
        field.update(cx, |field, cx| field.set_text(&unwanted, cx));
    });
    cx.run_until_parked();
    click(cx, "postgres-sql-write-confirm");
    assert_eq!(labels(), ["first", "second"], "a stale review cannot write either version");
    assert_eq!(result_message(cx).as_deref(), Some("The SQL changed. Review the current statement before applying."));
    click(cx, "postgres-sql-write-back");

    review_selection(cx, "review for confirmed write");
    click(cx, "postgres-sql-write-confirm");
    assert_eq!(labels(), ["reviewed", "second"], "apply runs only the reviewed selection");
    assert_eq!(result_message(cx).as_deref(), Some("1 row affected."));
    assert!(cx.debug_bounds("postgres-sql-write-result").is_some());
    click(cx, "postgres-sql-write-back");

    set_sql(cx, &unwanted);
    click(cx, "postgres-sql-write-review");
    assert!(page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().sql.write_review_for_test().is_some()));
    store.remove(&staging).expect("remove the connection after review");
    click(cx, "postgres-sql-write-confirm");
    assert_eq!(labels(), ["reviewed", "second"], "a removed connection cannot apply the SQL review");
    assert!(result_message(cx).is_some_and(|message| message.contains("saved connection could not be verified")));
    store.save(&staging).expect("restore fixture profile for constraint check");
    click(cx, "postgres-sql-write-back");

    set_sql(cx, &format!("UPDATE {relation} SET label = 'blocked' WHERE amount IS NULL;"));
    click(cx, "postgres-sql-write-review");
    page.read_with(cx, |page, _| {
        let editor = &page.postgres.session.as_ref().expect("staging connection").sql;
        assert_eq!(editor.write_review_for_test().expect("reviewed two-row update").matched_rows, 2);
    });
    click(cx, "postgres-sql-write-confirm");
    assert_eq!(labels(), ["reviewed", "second"], "CHECK violation must roll the full statement back");
    assert!(result_message(cx).is_some_and(|message| message.contains("rolled back")));
    click(cx, "postgres-sql-write-back");

    let bound = format!("UPDATE {relation} SET label = {{{{label}}}} WHERE id = {{{{id}}}};");
    let value = "  O'Reilly\u{2003}  ";
    let open_parameters = |cx: &mut gpui::VisualTestContext| {
        set_sql(cx, &bound);
        click(cx, "postgres-sql-write-review");
        assert!(cx.debug_bounds("postgres-sql-write-parameters").is_some());
        assert_eq!(labels(), ["reviewed", "second"], "discovery must not change any rows");
    };
    open_parameters(cx);
    cx.simulate_input("discarded");
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(page.update_in(cx, |page, window, cx| {
        let sql = &page.postgres.session.as_ref().unwrap().sql;
        matches!(sql.write.stage, Stage::Editing) && sql.field.focus_handle(cx).is_focused(window)
    }));
    assert_eq!(labels(), ["reviewed", "second"]);

    open_parameters(cx);
    cx.simulate_input("stale");
    page.update_in(cx, |page, _, cx| {
        let field = &page.postgres.session.as_ref().expect("staging connection").sql.field;
        field.update(cx, |field, cx| field.set_text(&unwanted, cx));
    });
    cx.run_until_parked();
    click(cx, "postgres-sql-write-parameters-run");
    assert!(page.read_with(cx, |page, _| {
        let sql = &page.postgres.session.as_ref().unwrap().sql;
        sql.has_error_for_test() && sql.write_review_for_test().is_none()
    }));
    assert_eq!(labels(), ["reviewed", "second"]);

    open_parameters(cx);
    cx.simulate_input(value);
    click(cx, "postgres-sql-write-parameter-kind-1");
    click(cx, "postgres-sql-write-parameter-kind-1-integer");
    click(cx, "postgres-sql-write-parameter-value-1");
    cx.simulate_input("2");
    click(cx, "postgres-sql-write-parameters-run");
    assert_eq!(labels(), ["reviewed", "second"], "reviewing exact bound values must remain read-only");
    page.read_with(cx, |page, _| {
        let sql = &page.postgres.session.as_ref().expect("staging connection").sql;
        let plan = sql.write_review_for_test().expect("reviewed parameters");
        assert_eq!(plan.sql(), bound);
        assert_eq!(plan.matched_rows, 1);
        let bindings = plan.bindings().expect("frozen bindings");
        assert_eq!(bindings.names, ["label", "id"]);
        assert_eq!(bindings.values["label"], database::SqlParameter::Text(value.into()));
        assert_eq!(bindings.values["id"], database::SqlParameter::Integer(2));
    });
    let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
    assert!(snapshot.to_tree().nodes.iter().any(|(_, node)| {
        node.role() == accesskit::Role::Document
            && node.label() == Some("Bound parameters")
            && node.value() == Some("label · Text · \"  O'Reilly\\u{2003}  \"\nid · Integer · 2")
    }));
    cx.simulate_keystrokes("tab");
    cx.run_until_parked();
    assert!(page.update_in(cx, |page, window, _| page.postgres.session.as_ref().unwrap().sql.write.confirm.is_focused(window)));
    cx.simulate_keystrokes("tab");
    cx.run_until_parked();
    assert!(page.update_in(cx, |page, window, _| page.postgres.session.as_ref().unwrap().sql.write.text.is_focused(window)));
    click(cx, "postgres-sql-write-confirm");
    assert_eq!(result_message(cx).as_deref(), Some("1 row affected."));
    assert_eq!(labels(), ["reviewed", value], "confirmation must apply the exact reviewed values");

    store.remove(&staging).expect("remove staging fixture profile");
    store.remove(&production).expect("remove production fixture profile");
}
