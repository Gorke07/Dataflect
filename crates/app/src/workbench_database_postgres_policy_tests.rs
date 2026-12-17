use super::*;

#[gpui::test]
fn native_managed_policy_keeps_reads_and_blocks_disallowed_write_actions(cx: &mut gpui::TestAppContext) {
    if std::env::var_os("DATAFLECT_TEST_NATIVE_DB_POLICY").is_none() {
        crate::test_sshd::skip_missing("native-database-policy-fixture");
        return;
    }
    assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some(), "use disposable application state");
    let policy = PathBuf::from(std::env::var_os("DATAFLECT_DATABASE_POLICY").expect("disposable supplemental policy"));
    assert!(policy.is_absolute());
    let fixture = |name: &str| std::env::var(format!("DATAFLECT_TEST_NATIVE_SQL_WRITE_{name}")).expect("managed policy TLS fixture variable");
    let compare = |name: &str| std::env::var(format!("DATAFLECT_TEST_COMPARISON_{name}")).expect("managed policy comparison fixture variable");
    let engine = match fixture("ENGINE").as_str() {
        "postgres" => Engine::Postgres,
        "mysql" => Engine::Mysql,
        _ => panic!("unexpected managed policy fixture engine"),
    };
    let endpoint = Endpoint::parse_for(engine, &fixture("ADDRESS")).expect("writable fixture endpoint");
    let ca = read_ca(Path::new(&fixture("CA"))).expect("fixture CA");
    let password = fixture("PASSWORD");
    let table = fixture("RELATION");
    let (schema, name) = table.split_once('.').expect("qualified fixture table");
    let relation = driver::RemoteRelation { schema: schema.into(), name: name.into(), kind: "table".into() };
    let source = Profile::new(
        "Policy source",
        Endpoint::parse_for(engine, &compare("SOURCE")).expect("comparison source endpoint"),
        Some(read_ca(Path::new(&compare("SOURCE_CA"))).expect("source CA")),
        Environment::Unclassified,
    )
    .expect("source profile");
    let staging = Profile::new("Policy staging", endpoint.clone(), Some(ca.clone()), Environment::Staging).expect("staging profile");
    let development = Profile::new("Policy development", endpoint, Some(ca), Environment::Development).expect("development profile");
    let reader = Endpoint::parse_for(engine, &fixture("READER")).expect("read-only fixture endpoint");
    let read_sql = format!("SELECT label FROM {table} WHERE id = 1");
    let verify = || {
        let preview = driver::query(reader.clone(), fixture("READER_PASSWORD"), development.ca.as_deref(), &read_sql, &QueryCancellation::default())
            .expect("read fixture");
        assert_eq!(preview.rows, [vec![Cell::Text { value: "first".into(), complete: true }]]);
    };
    let store = profiles::Store::open_default().expect("disposable profile store");
    for profile in [&source, &development, &staging] {
        store.save(profile).expect("save fixture profile");
    }

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(820.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let connect = |cx: &mut gpui::VisualTestContext, profile: &Profile, secret: &str| {
        page.update_in(cx, |page, window, cx| {
            page.connect_postgres(profile.endpoint.clone(), profile.ca.clone(), Some(profile.clone()), secret.to_owned(), window, cx);
        });
        cx.run_until_parked();
        page.read_with(cx, |page, _| assert_eq!(page.postgres.session.as_ref().expect("fixture session").profile.as_ref(), Some(profile)));
    };
    let open = |cx: &mut gpui::VisualTestContext, relation: &driver::RemoteRelation| {
        page.update_in(cx, |page, window, cx| page.open_postgres_relation(relation.clone(), window, cx));
        cx.run_until_parked();
        page.read_with(cx, |page, _| {
            let data = &page.postgres.session.as_ref().expect("fixture session").data;
            assert_eq!(data.selected.as_ref(), Some(relation));
            assert!(data.preview.as_ref().is_some_and(|preview| !preview.rows.is_empty()));
        });
    };
    let set_sql = |cx: &mut gpui::VisualTestContext, sql: &str| {
        let field = page.read_with(cx, |page, _| {
            let session = page.postgres.session.as_ref().expect("fixture session");
            assert!(session.sql_active());
            session.sql.field.clone()
        });
        field.update(cx, |field, cx| field.set_text(sql, cx));
        cx.run_until_parked();
    };
    let update = format!("UPDATE {table} SET label = 'managed policy fixture change' WHERE id = 1");

    connect(cx, &staging, &password);
    open(cx, &relation);
    page.read_with(cx, |page, cx| {
        assert!(!page.postgres_edit_allowed(), "Staging row edits are policy-blocked");
        assert!(!page.can_start_postgres_import(cx), "Staging imports are policy-blocked");
        assert_eq!(page.postgres.managed_policy_block_label(), Some("Writes blocked by managed policy"));
    });
    assert!(cx.debug_bounds("postgres-edit-data").is_none());
    click(cx, "postgres-data-actions");
    assert_eq!(page.read_with(cx, |page, cx| page.postgres.picker.as_ref().unwrap().picker.read(cx).labels()), ["Export…", "Compare data…"]);
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    click(cx, "postgres-document-1");
    set_sql(cx, &read_sql);
    click(cx, "postgres-run");
    page.read_with(cx, |page, _| {
        let sql = &page.postgres.session.as_ref().expect("fixture session").sql;
        assert_eq!(sql.preview_for_test().expect("policy allows normal SQL reads").1.rows, [vec![Cell::Text { value: "first".into(), complete: true }]]);
    });
    set_sql(cx, &update);
    assert!(cx.debug_bounds("postgres-sql-write-review").is_none(), "Staging SQL write review is policy-blocked");
    verify();

    connect(cx, &source, &compare("SOURCE_PASSWORD"));
    let from = driver::RemoteRelation { schema: compare("SOURCE_SCHEMA"), name: "transfer_rows".into(), kind: "table".into() };
    open(cx, &from);
    for (destination, allowed) in [(&staging, false), (&development, true)] {
        click(cx, "postgres-data-actions");
        cx.simulate_input("Compare data");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        for value in [destination.name.as_str(), password.as_str(), from.name.as_str()] {
            page.update_in(cx, |page, _, cx| {
                let picker = &page.postgres.picker.as_ref().expect("comparison picker").picker;
                picker.update(cx, |picker, cx| picker.set_query(value.into(), cx));
            });
            cx.run_until_parked();
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
        }
        page.read_with(cx, |page, _| assert!(page.postgres.data_report.is_some(), "comparison remains read-only"));
        assert_eq!(cx.debug_bounds("postgres-data-transfer-review").is_some(), allowed);
        click(cx, "postgres-data-comparison-close");
    }

    connect(cx, &development, &password);
    open(cx, &relation);
    page.read_with(cx, |page, cx| {
        assert!(page.postgres_edit_allowed(), "Development remains eligible for reviewed row edits");
        assert!(page.can_start_postgres_import(cx), "Development remains eligible for reviewed imports");
    });
    click(cx, "postgres-document-1");
    set_sql(cx, &update);
    click(cx, "postgres-sql-write-review");
    page.read_with(cx, |page, _| {
        let sql = &page.postgres.session.as_ref().expect("fixture session").sql;
        assert_eq!(sql.write_review_for_test().expect("eligible Development SQL review").matched_rows, 1);
    });
    verify();

    std::fs::write(&policy, br#"{"version":1,"allowed_write_environments":[]}"#).expect("restrict the disposable supplemental policy");
    click(cx, "postgres-sql-write-confirm");
    verify();
    page.read_with(cx, |page, _| {
        let sql = &page.postgres.session.as_ref().expect("fixture session").sql;
        match sql.write_result_for_test() {
            Some(message) => assert!(message.to_lowercase().contains("policy"), "{message}"),
            None => assert!(sql.write_review_for_test().is_some(), "the revoked review did not apply"),
        }
    });
    page.update_in(cx, |page, _, cx| page.refresh_database_policy(cx));
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        assert_eq!(page.postgres.managed_policy_block_label(), Some("Writes blocked by managed policy"));
        assert!(!page.postgres.reviewed_writes_available());
    });

    for profile in [&source, &development, &staging] {
        store.remove(profile).expect("remove disposable fixture profile");
    }
}

#[gpui::test]
fn native_managed_endpoint_classification_overrides_imported_development_profile(cx: &mut gpui::TestAppContext) {
    if std::env::var_os("DATAFLECT_TEST_NATIVE_DB_POLICY").is_none() {
        crate::test_sshd::skip_missing("native-database-policy-fixture");
        return;
    }
    use serde_json::json;

    assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some(), "use disposable application state");
    let policy = PathBuf::from(std::env::var_os("DATAFLECT_DATABASE_POLICY").expect("disposable supplemental policy"));
    assert!(policy.is_absolute());
    let fixture = |name: &str| std::env::var(format!("DATAFLECT_TEST_COMPARISON_{name}")).expect("endpoint policy fixture variable");
    let engine = match fixture("ENGINE").as_str() {
        "postgres" => Engine::Postgres,
        "mysql" => Engine::Mysql,
        _ => panic!("unexpected endpoint policy fixture engine"),
    };
    let endpoint = Endpoint::parse_for(engine, &fixture("TARGET")).expect("target endpoint");
    let password = fixture("TARGET_PASSWORD");
    let ca_path = PathBuf::from(fixture("TARGET_CA"));
    let source = Profile::new(
        "Unlisted Development source",
        Endpoint::parse_for(engine, &fixture("SOURCE")).expect("source endpoint"),
        Some(read_ca(Path::new(&fixture("SOURCE_CA"))).expect("source CA")),
        Environment::Development,
    )
    .expect("source fixture profile");
    let set_policy = |environment| {
        let document = json!({
            "version": 2,
            "allowed_write_environments": ["development", "staging"],
            "endpoints": [{
                "engine": endpoint.engine,
                "host": endpoint.host,
                "port": endpoint.port,
                "database": endpoint.database,
                "environment": environment,
            }],
        });
        std::fs::write(&policy, serde_json::to_vec(&document).expect("serialize endpoint policy")).expect("install disposable policy");
    };
    set_policy("production");
    let store = profiles::Store::open_default().expect("disposable profile store");
    store.save(&source).expect("save source profile");

    let files = tempfile::tempdir().expect("temporary template");
    let template_path = files.path().join("endpoint-fixture.dataflect-connection.json");
    std::fs::write(
        &template_path,
        serde_json::to_vec(&json!({
            "version": 1, "name": "Portable Development claim", "engine": endpoint.engine,
            "host": endpoint.host, "port": endpoint.port, "database": endpoint.database,
            "user": endpoint.user, "environment": "development"
        }))
        .expect("serialize portable template"),
    )
    .expect("fixture template");

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(820.)));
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
    let choose = |cx: &mut gpui::VisualTestContext, value: &str| {
        page.update_in(cx, |page, _, cx| {
            let picker = &page.postgres.picker.as_ref().expect("fixture picker").picker;
            picker.update(cx, |picker, cx| picker.set_query(value.into(), cx));
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    };
    click(cx, "postgres-probe");
    choose(cx, "Import connection template");
    cx.simulate_path_selection(Some(vec![template_path]));
    cx.run_until_parked();
    choose(cx, "Choose a PEM CA certificate");
    cx.simulate_path_selection(Some(vec![ca_path]));
    cx.run_until_parked();
    choose(cx, "Imported Development claim");
    choose(cx, "Development");
    let target = store
        .load()
        .expect("load imported profiles")
        .into_iter()
        .find(|profile| profile.name == "Imported Development claim")
        .expect("the connection template imported");
    assert_eq!(target.endpoint, endpoint);
    assert_eq!(target.environment, Environment::Development, "the template and local operator both select Development");

    let connect = |cx: &mut gpui::VisualTestContext, profile: &Profile, secret: &str| {
        page.update_in(cx, |page, window, cx| {
            page.connect_postgres(profile.endpoint.clone(), profile.ca.clone(), Some(profile.clone()), secret.to_owned(), window, cx);
        });
        cx.run_until_parked();
        page.read_with(cx, |page, _| assert_eq!(page.postgres.session.as_ref().expect("TLS session").profile.as_ref(), Some(profile)));
    };
    let open = |cx: &mut gpui::VisualTestContext, schema: &str, name: &str| {
        let relation = driver::RemoteRelation { schema: schema.into(), name: name.into(), kind: "table".into() };
        page.update_in(cx, |page, window, cx| page.open_postgres_relation(relation.clone(), window, cx));
        cx.run_until_parked();
        page.read_with(cx, |page, _| {
            let data = &page.postgres.session.as_ref().expect("TLS session").data;
            assert_eq!(data.selected.as_ref(), Some(&relation));
            assert!(data.preview.as_ref().is_some_and(|preview| !preview.rows.is_empty()), "reads remain available");
        });
    };
    let compare = |cx: &mut gpui::VisualTestContext, writable: bool| {
        connect(cx, &source, &fixture("SOURCE_PASSWORD"));
        open(cx, &fixture("SOURCE_SCHEMA"), "transfer_rows");
        assert!(
            page.read_with(cx, |page, cx| {
                !page.postgres.reviewed_writes_available()
                    && !page.postgres_edit_allowed()
                    && !page.can_start_postgres_import(cx)
                    && page.postgres.effective_environment() == Environment::Unclassified
                    && page.postgres.managed_policy_block_label() == Some("Endpoint unlisted by managed policy")
            }),
            "the unlisted endpoint is read-only even though it is saved as Development"
        );
        click(cx, "postgres-data-actions");
        cx.simulate_input("Compare data");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        for value in [target.name.as_str(), password.as_str(), "transfer_rows"] {
            choose(cx, value);
        }
        assert!(page.read_with(cx, |page, _| page.postgres.data_report.is_some()), "comparison stays available");
        assert_eq!(cx.debug_bounds("postgres-data-transfer-review").is_some(), writable);
        click(cx, "postgres-data-comparison-close");
    };

    compare(cx, false);
    connect(cx, &target, &password);
    open(cx, &fixture("TARGET_SCHEMA"), "sql_write_rows");
    page.read_with(cx, |page, cx| {
        assert!(!page.postgres.reviewed_writes_available(), "central classification overrides the imported label");
        assert!(!page.postgres_edit_allowed() && !page.can_start_postgres_import(cx));
        assert_eq!(page.postgres.effective_environment(), Environment::Production);
        assert_eq!(page.postgres.managed_policy_block_label(), Some("Profile environment differs from managed policy"));
    });

    set_policy("development");
    page.update_in(cx, |page, _, cx| page.refresh_database_policy(cx));
    cx.run_until_parked();
    page.read_with(cx, |page, cx| {
        assert!(page.postgres.reviewed_writes_available(), "an exact central Development rule allows the matching local label");
        assert!(page.postgres_edit_allowed() && page.can_start_postgres_import(cx));
        assert!(page.postgres.managed_policy_block_label().is_none());
        assert_eq!(page.postgres.effective_environment(), Environment::Development);
    });

    click(cx, "postgres-document-1");
    let statement = format!("UPDATE {}.sql_write_rows SET label = 'classified' WHERE id = 1", fixture("TARGET_SCHEMA"));
    let field = page.read_with(cx, |page, _| page.postgres.session.as_ref().expect("TLS session").sql.field.clone());
    field.update(cx, |field, cx| field.set_text(&statement, cx));
    cx.run_until_parked();
    click(cx, "postgres-sql-write-review");
    page.read_with(cx, |page, _| {
        let editor = &page.postgres.session.as_ref().expect("TLS session").sql;
        assert_eq!(editor.write_review_for_test().expect("exact matching policy allows review").matched_rows, 1);
    });
    click(cx, "postgres-sql-write-confirm");
    page.read_with(cx, |page, _| {
        let editor = &page.postgres.session.as_ref().expect("TLS session").sql;
        assert_eq!(editor.write_result_for_test(), Some("1 row affected."));
    });
    click(cx, "postgres-sql-write-back");
    compare(cx, true);

    store.remove(&source).expect("remove source profile");
    store.remove(&target).expect("remove target profile");
}
