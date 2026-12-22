use super::*;

#[path = "workbench_database_postgres_sqlserver_tests.rs"]
pub(super) mod sqlserver;

#[path = "workbench_database_postgres_cockroach_tests.rs"]
mod cockroach;

#[path = "workbench_database_postgres_clickhouse_tests.rs"]
mod clickhouse;

#[path = "workbench_database_postgres_duckdb_tests.rs"]
mod duckdb;

#[path = "workbench_database_postgres_redis_tests.rs"]
mod redis;

#[path = "workbench_database_postgres_mongodb_tests.rs"]
mod mongodb;

#[test]
fn postgres_connection_test_parses_hosts_without_accepting_dsn_options() {
    let endpoint = Endpoint::parse("me@example.org@db.example.com inventory").unwrap();
    assert_eq!(
        (endpoint.user.as_str(), endpoint.host.as_str(), endpoint.port, endpoint.database.as_str()),
        ("me@example.org", "db.example.com", 5432, "inventory")
    );

    let endpoint = Endpoint::parse("me@[2001:db8::12]:5540 records").unwrap();
    assert_eq!((endpoint.host.as_str(), endpoint.port), ("2001:db8::12", 5540));
    assert_eq!(Endpoint::parse_for(Engine::Mysql, "alice@[2001:db8::12] records").unwrap().port, 3306);
    for address in [
        "me@host:0 db",
        "me@db.example.com db sslmode=disable",
        "me@db/other db",
        "me@host?sslmode=disable db",
        "me@[host]:5432 db",
        "postgres://me:password@host db",
    ] {
        assert!(Endpoint::parse(address).is_none(), "{address}");
    }
}

#[gpui::test]
fn saved_query_scope_isolates_ad_hoc_tls_client_identities(cx: &mut gpui::TestAppContext) {
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| {
        let endpoint = Endpoint::parse("reader@db.example fixture").unwrap();
        let first = endpoint.clone().with_client_identity(client_identity::Identity::new("cert A".into(), "key A".into()).unwrap()).unwrap();
        let second = endpoint.clone().with_client_identity(client_identity::Identity::new("cert B".into(), "key B".into()).unwrap()).unwrap();
        let profile = profiles::Profile::new("Fixture", first.clone().without_client_identity(), None, Environment::Unclassified).unwrap();
        let profile_key = format!("profile/{}", profile.id());
        let mut scope = |endpoint, password: &str, profile| {
            let catalog = driver::RemoteCatalog { relations: Vec::new(), more: false, timescale: Vec::new() };
            page.postgres.session = Some(workspace::Session::new(endpoint, Some("fixture CA".into()), password.into(), catalog, profile, window, cx));
            match page.postgres.saved_query_owner().unwrap() {
                SavedQueryOwner::Remote { scope_key, .. } => scope_key,
                _ => panic!("expected a remote saved query scope"),
            }
        };
        let plain = scope(endpoint.clone(), "fixture password", None);
        assert_eq!(plain, "endpoint/9088250f05b1df28b935973a694de143e8fac7bf480a7ef9f3a0c02d5721a71b");
        let ssh = scope(endpoint.with_ssh_bastion(Some("fixture-bastion")).unwrap(), "fixture password", None);
        assert_eq!(ssh, "endpoint/35f7b4f4bbabbc587ded0df1d6988c16bb29a4e274bb05545732ca4a0aff36cc");
        let first_key = scope(first.clone(), "fixture password", None);
        assert_ne!(first_key, plain);
        assert_ne!(first_key, scope(second, "fixture password", None));
        assert_ne!(first_key, "endpoint/e6ff8d35133df5a044dba34198b61524f3e04992a61540dd485a81acf083b4d1");
        assert_eq!(first_key, scope(first.clone(), "updated password", None));
        assert_eq!(profile_key, scope(first, "fixture password", Some(profile)));
    });
}

#[gpui::test]
fn saved_sql_server_queries_follow_the_connection_scope_and_saved_profile_id(cx: &mut gpui::TestAppContext) {
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| {
        let endpoint = |engine, database| Endpoint::from_parts(engine, "reader", "db.example", 1433, database).unwrap();
        let sql_server = endpoint(Engine::SqlServer, "Warehouse");
        let ca = "-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----";
        let rotated_ca = "-----BEGIN CERTIFICATE-----\nBAUG\n-----END CERTIFICATE-----";
        let mut connect = |endpoint, ca: Option<&str>, password: &str, profile| {
            let catalog = driver::RemoteCatalog { relations: Vec::new(), more: false, timescale: Vec::new() };
            page.postgres.session = Some(workspace::Session::new(endpoint, ca.map(str::to_owned), password.into(), catalog, profile, window, cx));
            page.postgres.saved_query_owner().expect("remote saved query owner")
        };
        let ad_hoc = connect(sql_server.clone(), Some(ca), "fixture password", None);
        for engine in [Engine::Postgres, Engine::Mysql] {
            assert!(ad_hoc.scope().unwrap() != connect(endpoint(engine, "Warehouse"), Some(ca), "fixture password", None).scope().unwrap());
        }
        assert!(ad_hoc.scope().unwrap() != connect(endpoint(Engine::SqlServer, "warehouse"), Some(ca), "fixture password", None).scope().unwrap());
        assert!(ad_hoc.scope().unwrap() != connect(sql_server.clone(), Some(rotated_ca), "fixture password", None).scope().unwrap());
        assert!(ad_hoc.scope().unwrap() != connect(sql_server.clone(), None, "fixture password", None).scope().unwrap());
        assert!(ad_hoc.scope().unwrap() == connect(sql_server.clone(), Some(ca), "rotated password", None).scope().unwrap());

        let profile = profiles::Profile::new("Warehouse", sql_server.clone(), Some(ca.into()), Environment::Staging).unwrap();
        let saved = connect(sql_server.clone(), Some(ca), "fixture password", Some(profile.clone()));
        assert!(saved.scope().unwrap() != ad_hoc.scope().unwrap());
        let mut rotated_profile = profile.clone();
        rotated_profile.ca = Some(rotated_ca.into());
        assert_eq!(rotated_profile.id(), profile.id());
        let reconnected = connect(sql_server.clone(), Some(rotated_ca), "rotated password", Some(rotated_profile));
        assert!(saved.scope().unwrap() == reconnected.scope().unwrap(), "reconnecting under the same profile keeps its saved SQL");
        assert!(saved != reconnected, "a picker opened before reconnect must still be stale");
        let recreated = profiles::Profile::new("Warehouse", sql_server.clone(), Some(ca.into()), Environment::Staging).unwrap();
        assert!(saved.scope().unwrap() != connect(sql_server, Some(ca), "fixture password", Some(recreated)).scope().unwrap());
    });
}

#[gpui::test]
fn native_server_compact_catalog_tracks_expansion_and_search(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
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
    page.update_in(cx, |page, window, cx| {
        let relations =
            (0..24).map(|index| driver::RemoteRelation { schema: "warehouse".into(), name: format!("item_{index:02}"), kind: "table".into() }).collect();
        let endpoint = Endpoint::parse("reader@127.0.0.1 compact_fixture").unwrap();
        let catalog = driver::RemoteCatalog { relations, more: false, timescale: Vec::new() };
        page.postgres.session = Some(workspace::Session::new(endpoint, None, String::new(), catalog, None, window, cx));
        cx.notify();
    });
    cx.run_until_parked();
    let height = |cx: &mut gpui::VisualTestContext| {
        let catalog = cx.debug_bounds("postgres-catalog").expect("compact catalog");
        let new_sql = cx.debug_bounds("postgres-new-sql").expect("new tab button");
        assert!(catalog.right() <= new_sql.left() + px(1.), "the compact catalog overlaps document controls");
        catalog.size.height
    };
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let center = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}")).center();
        cx.simulate_click(center, gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let grouped = height(cx);
    click(cx, "postgres-schema-0");
    let expanded = height(cx);
    assert_eq!(expanded, grouped, "expanding a group keeps the full-height sidebar stable");
    assert!(cx.debug_bounds("postgres-relation-0").is_some());
    cx.simulate_keystrokes("left");
    cx.run_until_parked();
    assert_eq!(height(cx), grouped, "the focused group should collapse on Left");
    cx.simulate_keystrokes("right");
    cx.run_until_parked();
    assert_eq!(height(cx), expanded);
    page.update_in(cx, |page, window, cx| window.focus(&page.postgres.session.as_ref().unwrap().catalog_filter().focus_handle(cx)));
    let search = |cx: &mut gpui::VisualTestContext, query: &str| {
        cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-a" } else { "ctrl-a" });
        cx.simulate_input(query);
        cx.run_until_parked();
        assert!(
            page.update_in(cx, |page, window, cx| page.postgres.session.as_ref().unwrap().catalog_filter().focus_handle(cx).is_focused(window)),
            "the search field should retain focus while the catalog resizes"
        );
    };
    search(cx, "item_");
    assert_eq!(height(cx), expanded, "search leaves the document area unchanged");
    search(cx, r#""warehouse"."item_23""#);
    assert_eq!(height(cx), grouped, "one search match uses the space of a collapsed group");
    assert!(cx.debug_bounds("postgres-relation-23").is_some());
    search(cx, "no_matching_object");
    assert!(height(cx) <= grouped);
    assert!(cx.debug_bounds("postgres-catalog-empty").is_some());
    let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
    assert!(snapshot.to_tree().nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Status && node.label() == Some("No matching tables or views")));
}

#[gpui::test]
fn native_database_preview_server_keyboard_smoke(cx: &mut gpui::TestAppContext) {
    let Ok(flavor) = std::env::var("DATAFLECT_TEST_DATABASE_PREVIEW") else {
        crate::test_sshd::skip_missing("native-database-preview-fixture");
        return;
    };
    let _english = crate::i18n::LangGuard::set("en");
    assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some(), "use disposable application state");
    let (engine, scope, environment) = match flavor.as_str() {
        "postgres" => (Engine::Postgres, "recovery_lab", "DATAFLECT_TEST_NATIVE_PG_RECOVERY_"),
        "mysql" | "mariadb" => (Engine::Mysql, "recoverysource", "DATAFLECT_TEST_NATIVE_MYSQL_RECOVERY_"),
        _ => panic!("unexpected server preview fixture"),
    };
    let fixture = |name| std::env::var(format!("{environment}{name}")).expect("disposable TLS fixture variable");
    let address = fixture("SOURCE");
    let endpoint = Endpoint::parse_for(engine, &address).expect("fixture endpoint");
    assert_eq!(endpoint.host, "127.0.0.1");
    assert_eq!(endpoint.user, "recovery_reader");
    assert_eq!(endpoint.database, if engine == Engine::Postgres { "recovery_source" } else { "recoverysource" });
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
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
    let ca = read_ca(Path::new(&fixture("CA"))).expect("fixture CA");
    let login = |cx: &mut gpui::VisualTestContext, password: &str| {
        page.update_in(cx, |page, window, cx| page.connect_postgres(endpoint.clone(), Some(ca.clone()), None, password.to_owned(), window, cx));
        cx.run_until_parked();
    };
    let status_visible = |cx: &mut gpui::VisualTestContext, message: &str| {
        let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
        snapshot.to_tree().nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Status && node.label() == Some(message))
    };
    login(cx, "deliberately-wrong-disposable-fixture-password");
    assert!(page.read_with(cx, |page, _| page.postgres.session.is_none()));
    assert!(status_visible(cx, "The database rejected the credentials. Check the username and password."));
    login(cx, &fixture("SOURCE_PASSWORD"));
    assert!(page.read_with(cx, |page, _| page.postgres.session.as_ref().is_some_and(|session| session.endpoint == endpoint)));
    let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
    assert!(snapshot.to_tree().nodes.iter().any(|(_, node)| node.label().is_some_and(|label| label.contains("Read-only until saved"))));

    let quote = if engine == Engine::Postgres { '"' } else { '`' };
    let suffix = format!(" FROM {scope}.accounts AS sample ORDER BY tenant_id, account_id");
    let draft = format!("SELECT sample.co{suffix}");
    let statement = format!("SELECT sample.{quote}code{quote}{suffix}");
    let cell = |value: &str| Cell::Text { value: value.into(), complete: true };
    let mut data_selector: Option<&'static str> = None;
    let finder_shortcut = if cfg!(target_os = "macos") { "cmd-shift-o" } else { "ctrl-shift-o" };
    for (width, height) in [(660., 780.), (900., 600.), (1280., 800.), (1920., 1080.), (3840., 2160.)] {
        cx.simulate_resize(gpui::size(px(width), px(height)));
        cx.run_until_parked();
        cx.simulate_keystrokes(finder_shortcut);
        cx.run_until_parked();
        choose(cx, &format!("{scope}.accounts"));
        let (identity, table_id, before) = page.read_with(cx, |page, _| {
            let session = page.postgres.session.as_ref().expect("live server session");
            assert!(session.data_active() && session.data.selected.as_ref().is_some_and(|table| table.schema == scope && table.name == "accounts"));
            (session.data_identity().0, session.data.id, session.data.browse.request.clone())
        });
        let data_selector = *data_selector.get_or_insert_with(|| Box::leak(format!("postgres-document-{table_id}").into_boxed_str()));
        assert!(cx.debug_bounds("postgres-grid").is_some());
        if width >= 1920. {
            click(cx, "postgres-inspect-row");
            click(cx, "database-row-json");
            let panel = cx.debug_bounds("database-row-inspector").expect("row details");
            let grid = cx.debug_bounds("postgres-grid").expect("table next to details");
            assert!(panel.size.width > px(400.) && panel.size.width <= px(600.));
            assert!(grid.right() <= panel.left() + px(1.) && grid.size.width >= panel.size.width * 2., "grid {grid:?}, panel {panel:?}");
            eprintln!("{width}×{height}: row detail width {:?}, table width {:?}", panel.size.width, grid.size.width);
            click(cx, "database-row-close");
        }
        let resized_table_width = (width == 1280.).then(|| {
            let before = cx.debug_bounds("postgres-cell-0-0").unwrap().size.width;
            click(cx, "database-column-width-0");
            cx.simulate_keystrokes("right");
            cx.run_until_parked();
            let resized = cx.debug_bounds("postgres-cell-0-0").unwrap().size.width;
            assert!(resized > before);
            assert_eq!(cx.debug_bounds("postgres-browse-column-0").unwrap().size.width, resized);
            resized
        });
        if width == 660. {
            let grid = cx.debug_bounds("postgres-grid").expect("table grid");
            click(cx, "database-toggle-catalog");
            assert!(cx.debug_bounds("postgres-grid").expect("table grid without the catalog").size.width > grid.size.width);
            cx.simulate_keystrokes("space");
            cx.run_until_parked();
            assert_eq!(cx.debug_bounds("postgres-grid"), Some(grid));
        }
        if !before.filters.is_empty() {
            click(cx, "postgres-browse-filter");
            choose(cx, "Clear all filters");
        }
        let column = page.read_with(cx, |page, _| {
            let (_, preview) = page.active_postgres_browse(identity, table_id).unwrap();
            preview.columns.iter().position(|column| column == "code").expect("code column")
        });
        let selector: &'static str = Box::leak(format!("postgres-filter-column-{column}").into_boxed_str());
        if width == 660. {
            // Reach the last column without having to hide the catalog.
            click(cx, "postgres-cell-0-0");
            cx.simulate_keystrokes("right");
            cx.run_until_parked();
        }
        let grid = cx.debug_bounds("postgres-grid").unwrap();
        let button = cx.debug_bounds(selector).unwrap();
        assert!(button.left() >= grid.left() && button.right() <= grid.right(), "filter {column} at {width}: {button:?}, grid {grid:?}");
        click(cx, selector);
        let inline = cx.debug_bounds("database-column-filter").expect("filter editor stays in the table workspace");
        assert!(inline.bottom() <= cx.debug_bounds("postgres-grid").unwrap().top());
        choose(cx, "ALP");
        cx.simulate_event(gpui::KeyUpEvent { keystroke: gpui::Keystroke::parse("enter").expect("valid test key") });
        cx.run_until_parked();
        assert!(page.read_with(cx, |page, _| page.postgres.picker.is_none()), "releasing Enter must not reopen the filter picker");
        let filtered = page.read_with(cx, |page, _| {
            let (request, preview) = page.active_postgres_browse(identity, table_id).expect("filtered accounts table");
            assert_eq!(request.filters.as_slice(), [driver::BrowseFilter { column: "code".into(), value: "ALP".into() }]);
            let code = preview.columns.iter().position(|column| column == "code").expect("code column");
            assert_eq!(preview.rows.len(), 1);
            assert_eq!(preview.rows[0][code], cell("alpha"));
            (request.clone(), preview.clone())
        });

        click(cx, "postgres-document-1");
        page.update_in(cx, |page, window, cx| {
            let field = &page.postgres.session.as_ref().expect("live server session").sql.field;
            field.update(cx, |field, cx| field.set_text(&draft, cx));
            window.focus(&field.focus_handle(cx));
        });
        cx.simulate_keystrokes(&format!("end{}", " left".repeat(suffix.len())));
        cx.simulate_keystrokes("ctrl-space");
        if width == 900. {
            cx.run_until_parked();
            let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
            let (list_id, list) =
                tree.nodes.iter().find(|(_, node)| node.role() == accesskit::Role::ListBox && node.label() == Some("SQL suggestions")).unwrap();
            let (_, field) = tree.nodes.iter().find(|(id, _)| *id == tree.focus).expect("SQL editor holds keyboard focus");
            assert_eq!(field.role(), accesskit::Role::TextInput);
            assert_eq!(field.controls(), [*list_id]);
            let label = format!("{scope}.accounts.code");
            let (option_id, option) = tree.nodes.iter().find(|(id, node)| list.children().contains(id) && node.label() == Some(label.as_str())).unwrap();
            assert_eq!(option.role(), accesskit::Role::ListBoxOption);
            assert_eq!(option.is_selected(), Some(true));
            assert_eq!(field.active_descendant(), Some(*option_id));
        }
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        if width == 900. {
            let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
            assert!(tree.nodes.iter().all(|(_, node)| node.role() != accesskit::Role::ListBox || node.label() != Some("SQL suggestions")));
        }
        assert!(page.read_with(cx, |page, cx| page.postgres.session.as_ref().unwrap().sql.field.read(cx).text() == statement));
        cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-enter" } else { "ctrl-enter" });
        cx.run_until_parked();
        page.read_with(cx, |page, _| {
            let (mode, preview) = page.postgres.session.as_ref().unwrap().sql.preview_for_test().expect("query result");
            assert_eq!(mode, SqlMode::Run);
            assert_eq!(preview.columns, ["code"]);
            assert_eq!(preview.rows, ["alpha", "beta", "gamma"].map(|value| vec![cell(value)]));
        });
        assert!(cx.debug_bounds("postgres-sql-grid").is_some());
        if width >= 1920. {
            let catalog = cx.debug_bounds("postgres-catalog").expect("catalog");
            let editor = cx.debug_bounds("postgres-sql-editor-pane").expect("SQL editor");
            let results = cx.debug_bounds("postgres-sql-grid").expect("result grid");
            assert!(catalog.size.width > px(250.) && catalog.size.width <= px(360.));
            assert!(editor.size.height >= px(if height == 1080. { 230. } else { 500. }));
            assert!(catalog.right() <= editor.left() && editor.bottom() <= results.top());
            eprintln!("{width}×{height}: catalog {:?}, editor {:?}, result grid {:?}", catalog.size, editor.size, results.size);
        }
        if width == 1280. {
            let before = cx.debug_bounds("postgres-cell-0-0").unwrap().size.width;
            click(cx, "database-column-width-0");
            cx.simulate_keystrokes("right");
            cx.run_until_parked();
            let resized = cx.debug_bounds("postgres-cell-0-0").unwrap().size.width;
            assert!(resized > before);
            click(cx, "postgres-run");
            assert_eq!(cx.debug_bounds("postgres-cell-0-0").unwrap().size.width, resized);
        }
        if width == 660. {
            let selected = "SELECT 'picked' AS selected_scope;";
            let other = format!("{selected} SELECT 'ignored' AS different_scope;");
            page.update_in(cx, |page, window, cx| {
                let field = &page.postgres.session.as_ref().unwrap().sql.field;
                field.update(cx, |field, cx| field.set_text_at_end(&other, cx));
                window.focus(&field.focus_handle(cx));
            });
            cx.simulate_keystrokes(&format!("home {}", "shift-right ".repeat(selected.len()).trim_end()));
            cx.run_until_parked();
            for (selector, label, expected_mode) in
                [("postgres-run", "Run selection", SqlMode::Run), ("postgres-explain", "Explain selection", SqlMode::Explain)]
            {
                let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
                assert!(tree.nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Button && node.label() == Some(label)));
                click(cx, selector);
                page.read_with(cx, |page, cx| {
                    let sql = &page.postgres.session.as_ref().unwrap().sql;
                    let field = sql.field.read(cx);
                    assert_eq!(field.text().get(field.code_selection_or_cursor()), Some(selected), "{label} keeps the exact SQL selection");
                    let (mode, result) = sql.preview_for_test().expect("successful SQL output");
                    assert_eq!(mode, expected_mode);
                    assert!(!sql.has_error_for_test());
                    if mode == SqlMode::Run {
                        assert_eq!(sql.export_statement(), Some(selected));
                        assert_eq!(result.rows, [vec![cell("picked")]]);
                    }
                });
                if expected_mode == SqlMode::Explain {
                    let plan = cx.debug_bounds("database-plan-tree").expect("live explain opens the visual plan");
                    let details = cx.debug_bounds("database-plan-step-details").expect("the selected plan step has details");
                    assert!(plan.contains(&details.center()));
                    click(cx, "database-plan-mode");
                    assert!(cx.debug_bounds("postgres-sql-grid").is_some());
                    click(cx, "database-plan-mode");
                    assert!(cx.debug_bounds("database-plan-tree").is_some());
                }
            }
        }

        click(cx, data_selector);
        if let Some(resized) = resized_table_width {
            assert_eq!(cx.debug_bounds("postgres-cell-0-0").unwrap().size.width, resized);
        }
        assert_eq!(
            page.read_with(cx, |page, _| page.active_postgres_browse(identity, table_id).map(|(request, preview)| (request.clone(), preview.clone()))),
            Some(filtered),
            "browse state after returning at {width} px"
        );
    }
    let connection = page.read_with(cx, |page, _| page.postgres.session.as_ref().expect("live connection before refresh").connection_id());
    let refreshed_name = format!("{scope}.finder_refreshed");
    cx.simulate_keystrokes(finder_shortcut);
    cx.run_until_parked();
    cx.simulate_input(&refreshed_name);
    cx.run_until_parked();
    page.update_in(cx, |page, window, cx| {
        let picker = page.postgres.picker.as_ref().expect("finder open before refresh").picker.read(cx).a11y_view(8, window);
        assert_eq!(picker.placeholder, "Open database object");
        assert_eq!(picker.rows_total, 0, "the initial catalog does not contain the new fixture table");
    });
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    let helper = std::env::var_os("DATAFLECT_TEST_DATABASE_PREVIEW_MUTATE").expect("use the disposable preview fixture runner");
    assert!(std::process::Command::new(helper).arg("--add-finder-fixture-object").status().expect("create a table on the isolated fixture server").success());
    click(cx, "postgres-refresh-schema");
    cx.simulate_keystrokes(finder_shortcut);
    cx.run_until_parked();
    choose(cx, &refreshed_name);
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().expect("same live connection");
        assert_eq!(session.endpoint, endpoint);
        assert_eq!(session.connection_id(), connection);
        assert!(session.data.selected.as_ref().is_some_and(|table| table.schema == scope && table.name == "finder_refreshed"));
        let preview = session.data.preview.as_ref().expect("new table preview");
        assert_eq!(preview.columns, ["value"]);
        assert_eq!(preview.rows, [vec![cell("47")]]);
    });
    click(cx, "postgres-document-1");
    let suffix = format!(" FROM {scope}.finder_refreshed AS latest");
    page.update_in(cx, |page, window, cx| {
        let sql = &page.postgres.session.as_ref().expect("same live connection").sql;
        assert_eq!(sql.field.read(cx).text(), statement);
        let (mode, preview) = sql.preview_for_test().expect("SQL result retained after schema refresh");
        assert_eq!(mode, SqlMode::Run);
        assert_eq!(preview.rows, ["alpha", "beta", "gamma"].map(|value| vec![cell(value)]));
        sql.field.update(cx, |field, cx| field.set_text(&format!("SELECT latest.va{suffix}"), cx));
        window.focus(&sql.field.focus_handle(cx));
    });
    cx.simulate_keystrokes(&format!("end{}", " left".repeat(suffix.len())));
    cx.simulate_keystrokes("ctrl-space tab");
    cx.run_until_parked();
    page.read_with(cx, |page, cx| {
        let sql = &page.postgres.session.as_ref().unwrap().sql;
        assert_eq!(sql.field.read(cx).text(), format!("SELECT latest.{quote}value{quote}{suffix}"));
    });

    let correlation = format!(
        "SELECT sample.code FROM {scope}.accounts AS sample WHERE EXISTS (SELECT 1 FROM {scope}.accounts AS inner_sample WHERE inner_sample.code = sample.co)"
    );
    let set_draft = |cx: &mut gpui::VisualTestContext, text: &str| {
        page.update_in(cx, |page, window, cx| {
            let field = &page.postgres.session.as_ref().unwrap().sql.field;
            field.update(cx, |field, cx| field.set_text_at_end(text, cx));
            window.focus(&field.focus_handle(cx));
        });
        cx.run_until_parked();
    };
    set_draft(cx, &correlation);
    cx.simulate_keystrokes("left ctrl-space tab");
    cx.run_until_parked();
    page.read_with(cx, |page, cx| {
        let field = &page.postgres.session.as_ref().unwrap().sql.field;
        assert_eq!(field.read(cx).text(), correlation.replace(" = sample.co)", &format!(" = sample.{quote}code{quote})")));
    });

    let first = "SELECT 'first;row' AS picked_value;";
    let second = "SELECT 'second' AS remaining_value;";
    let script = format!("{first}\n{second}");
    let submit = if cfg!(target_os = "macos") { "cmd-enter" } else { "ctrl-enter" };
    set_draft(cx, &script);
    cx.simulate_keystrokes(&format!("home {submit}"));
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        let sql = &page.postgres.session.as_ref().unwrap().sql;
        assert_eq!(sql.preview_for_test().unwrap().1.rows, [vec![cell("first;row")]]);
        assert_eq!(sql.export_statement(), Some(first));
    });
    cx.simulate_keystrokes("end");
    cx.run_until_parked();
    click(cx, "postgres-run");
    page.read_with(cx, |page, cx| {
        let session = page.postgres.session.as_ref().unwrap();
        assert_eq!(session.sql.preview_for_test().unwrap().1.rows, [vec![cell("second")]]);
        assert_eq!(session.sql.export_statement(), Some(second));
        assert_eq!(session.history.entries()[..2], [second, first]);
        assert_eq!(session.sql.field.read(cx).text(), script);
    });

    cx.simulate_keystrokes("shift-home");
    cx.run_until_parked();
    click(cx, "postgres-run-script");
    page.read_with(cx, |page, _| {
        let sql = &page.postgres.session.as_ref().unwrap().sql;
        assert_eq!(sql.preview_for_test().unwrap().1.rows, [vec![cell("first;row")]]);
        assert_eq!(sql.export_statement(), Some(first));
    });
    click(cx, "sql-result-next");
    page.read_with(cx, |page, _| {
        let sql = &page.postgres.session.as_ref().unwrap().sql;
        assert_eq!(sql.preview_for_test().unwrap().1.rows, [vec![cell("second")]]);
        assert_eq!(sql.export_statement(), Some(second));
    });
    set_draft(cx, &format!("SELECT 'new value' AS picked_value;\nUPDATE {scope}.accounts SET code = 'rejected';"));
    page.update_in(cx, |page, window, cx| page.execute_postgres_script(window, cx));
    cx.update(|window, cx| window.draw(cx).clear());
    let pending = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    let (status_id, status) = pending
        .nodes
        .iter()
        .find(|(_, node)| node.role() == accesskit::Role::Status && node.label() == Some("Processing SQL script…"))
        .expect("pending SQL script status");
    assert_eq!(status.live(), Some(accesskit::Live::Polite));
    assert!(status.is_live_atomic());
    assert_ne!(*status_id, pending.focus);
    assert!(!status_visible(cx, "Running SQL script…"));
    assert!(page.update_in(cx, |page, window, cx| { page.postgres.session.as_ref().unwrap().sql.field.focus_handle(cx).is_focused(window) }));
    cx.run_until_parked();
    assert!(status_visible(cx, "Statement 2 is unsupported in a read-only script."));
    assert!(!status_visible(cx, "Processing SQL script…"));
    assert!(!status_visible(cx, "Running SQL script…"));
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        assert_eq!(session.sql.preview_for_test().unwrap().1.rows, [vec![cell("second")]]);
        assert_eq!(session.sql.export_statement(), Some(second));
        assert_eq!(session.history.entries()[..2], [second, first]);
    });
    click(cx, "sql-result-previous");
    page.read_with(cx, |page, _| {
        let sql = &page.postgres.session.as_ref().unwrap().sql;
        assert_eq!(sql.preview_for_test().unwrap().1.rows, [vec![cell("first;row")]]);
        assert_eq!(sql.export_statement(), Some(first));
    });

    let restricted = if engine == Engine::Postgres { "pg_catalog.pg_authid" } else { "mysql.user" };
    let denied = format!("SELECT 1 AS denied_value FROM {restricted} LIMIT 1;");
    set_draft(cx, &denied);
    click(cx, "postgres-run");
    assert!(status_visible(cx, "The database account does not have permission to run this statement."));
    set_draft(cx, &format!("SELECT 3 AS unreleased;\n{denied}"));
    click(cx, "postgres-run-script");
    assert!(status_visible(cx, "The database account does not have permission to run statement 2."));
    set_draft(cx, "SELECT 1 FROM;");
    click(cx, "postgres-run");
    assert!(status_visible(cx, "The server reported a SQL syntax error. Review the statement."));
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        assert_eq!(session.sql.preview_for_test().unwrap().1.rows, [vec![cell("first;row")]]);
        assert_eq!(session.history.entries()[..2], [second, first]);
    });

    let empty = "SELECT 1 AS empty_value WHERE 1=0;";
    set_draft(cx, &format!("{empty}\nSELECT 2 AS visible_value;"));
    click(cx, "postgres-run-script");
    assert!(status_visible(cx, "The query returned no rows."));
    assert!(!status_visible(cx, "The database account does not have permission to run statement 2."));
    page.read_with(cx, |page, _| {
        let sql = &page.postgres.session.as_ref().unwrap().sql;
        let preview = sql.preview_for_test().unwrap().1;
        assert_eq!(preview.columns, ["empty_value"]);
        assert!(preview.rows.is_empty());
        assert_eq!(sql.export_statement(), Some(empty));
    });
    click(cx, "sql-result-next");
    assert!(!status_visible(cx, "The query returned no rows."));

    let cast_text = if engine == Engine::Postgres { "TEXT" } else { "CHAR" };
    let parameterized = format!(
        "SELECT CAST({{{{value}}}} AS {cast_text}) AS matched_one, CAST({{{{value}}}} AS {cast_text}) AS matched_two, CAST({{{{optional}}}} AS {cast_text}) AS missing_value;"
    );
    let draft = format!("{parameterized}\nSELECT 98 AS wrong_statement;");
    set_draft(cx, &draft);
    cx.simulate_keystrokes(&format!("home {submit}"));
    cx.run_until_parked();
    assert!(cx.debug_bounds("postgres-sql-parameters").is_some());
    cx.write_to_clipboard(gpui::ClipboardItem::new_string("value with\na second line".into()));
    cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-v" } else { "ctrl-v" });
    cx.run_until_parked();
    let invalid = "SQL parameter values must be single-line text without tabs or control characters.";
    assert!(status_visible(cx, invalid));
    cx.simulate_input("O'Reilly; two");
    assert!(!status_visible(cx, invalid));
    click(cx, "postgres-sql-parameter-null-1");
    click(cx, "postgres-sql-parameters-run");
    page.read_with(cx, |page, cx| {
        let session = page.postgres.session.as_ref().unwrap();
        let sql = &session.sql;
        assert!(!sql.has_error_for_test());
        let (mode, preview) = sql.preview_for_test().unwrap();
        assert_eq!(mode, SqlMode::Run);
        assert_eq!(preview.columns, ["matched_one", "matched_two", "missing_value"]);
        assert_eq!(preview.rows, [vec![cell("O'Reilly; two"), cell("O'Reilly; two"), database::Cell::Null]]);
        assert_eq!(sql.export_statement(), Some(parameterized.as_str()));
        assert_eq!(sql.query_for_export().unwrap().1, ["value", "optional"]);
        assert_eq!(session.history.entries()[0], parameterized);
        assert_eq!(sql.field.read(cx).text(), draft);
    });

    click(cx, "postgres-export");
    cx.simulate_input("JSON Lines");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.export_parameters.is_some()));
    assert!(!cx.did_prompt_for_new_path());
    cx.simulate_input("rebound; 'text'");
    click(cx, "export-sql-parameter-null-1");
    click(cx, "export-sql-parameters-run");
    assert!(cx.did_prompt_for_new_path());
    let export = tempfile::tempdir().unwrap();
    let target = export.path().join("query.jsonl");
    cx.simulate_new_path_selection(|_| Some(target.clone()));
    cx.run_until_parked();
    let result: serde_json::Value = serde_json::from_str(std::fs::read_to_string(target).unwrap().trim()).unwrap();
    assert_eq!(result, serde_json::json!({"matched_one": "rebound; 'text'", "matched_two": "rebound; 'text'", "missing_value": null}));
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        assert_eq!(session.history.entries()[0], parameterized);
        assert_eq!(session.sql.preview_for_test().unwrap().1.rows[0][0], cell("O'Reilly; two"));
    });

    set_draft(cx, &draft);
    cx.simulate_keystrokes("home");
    click(cx, "postgres-explain");
    assert!(cx.debug_bounds("postgres-sql-parameters").is_some());
    cx.simulate_input("EXPLAIN value");
    click(cx, "postgres-sql-parameter-null-1");
    click(cx, "postgres-sql-parameters-run");
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        let (mode, preview) = session.sql.preview_for_test().unwrap();
        assert_eq!(mode, SqlMode::Explain);
        assert!(!preview.rows.is_empty());
        assert_eq!(session.history.entries()[0], parameterized);
    });

    set_draft(cx, &draft);
    cx.simulate_keystrokes(&format!("home {submit}"));
    cx.run_until_parked();
    assert!(cx.debug_bounds("postgres-sql-parameters").is_some());
    page.update_in(cx, |page, window, cx| {
        let field = &page.postgres.session.as_ref().unwrap().sql.field;
        window.focus(&field.focus_handle(cx));
    });
    cx.simulate_keystrokes("end");
    click(cx, "postgres-sql-parameters-run");
    assert!(status_visible(cx, "SQL changed. Run it again to review its parameters."));
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        assert!(!session.sql.has_parameter_prompt_for_test());
        assert_eq!(session.sql.preview_for_test().unwrap().0, SqlMode::Explain);
        assert_eq!(session.history.entries()[0], parameterized);
    });

    set_draft(cx, &draft);
    cx.simulate_keystrokes(&format!("home {submit}"));
    cx.run_until_parked();
    assert!(cx.debug_bounds("postgres-sql-parameters").is_some());
    cx.simulate_input("discarded parameter value");
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    page.read_with(cx, |page, cx| {
        let session = page.postgres.session.as_ref().unwrap();
        assert!(!session.sql.has_parameter_prompt_for_test());
        assert_eq!(session.sql.field.read(cx).text(), draft);
        assert_eq!(session.history.entries()[0], parameterized);
    });

    let typed = "SELECT {{whole}} AS whole_value, {{fraction}} AS fraction_value, {{flag}} AS flag_value";
    set_draft(cx, typed);
    click(cx, "postgres-run");
    for (type_button, choice, field, value) in [
        ("postgres-sql-parameter-kind-0", "postgres-sql-parameter-kind-0-integer", "postgres-sql-parameter-value-0", "-9223372036854775808"),
        ("postgres-sql-parameter-kind-1", "postgres-sql-parameter-kind-1-real", "postgres-sql-parameter-value-1", "0.125"),
        ("postgres-sql-parameter-kind-2", "postgres-sql-parameter-kind-2-boolean", "postgres-sql-parameter-value-2", "true"),
    ] {
        click(cx, type_button);
        click(cx, choice);
        click(cx, field);
        cx.simulate_input(value);
    }
    click(cx, "postgres-sql-parameters-run");
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        let sql = &session.sql;
        assert!(!sql.has_error_for_test());
        let (mode, preview) = sql.preview_for_test().unwrap();
        assert_eq!(mode, SqlMode::Run);
        assert_eq!(preview.columns, ["whole_value", "fraction_value", "flag_value"]);
        assert_eq!(preview.rows, [vec![cell("-9223372036854775808"), cell("0.125"), cell(if engine == Engine::Postgres { "true" } else { "1" })]]);
        assert_eq!(session.history.entries()[0], typed);
    });

    click(cx, "postgres-export");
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
    let typed_target = export.path().join("typed.jsonl");
    cx.simulate_new_path_selection(|_| Some(typed_target.clone()));
    cx.run_until_parked();
    let result: serde_json::Value = serde_json::from_str(std::fs::read_to_string(typed_target).unwrap().trim()).unwrap();
    let flag = if engine == Engine::Postgres { serde_json::json!(false) } else { serde_json::json!(0) };
    assert_eq!(result, serde_json::json!({"whole_value": i64::MAX, "fraction_value": -0.125, "flag_value": flag}));

    let bound_first = format!("SELECT CAST({{{{shared}}}} AS {cast_text}) AS script_value;");
    let bound_second = format!("SELECT CAST({{{{optional}}}} AS {cast_text}) AS missing_value, CAST({{{{shared}}}} AS {cast_text}) AS shared_value;");
    let bound_draft = format!("{bound_first}\n{bound_second}");
    set_draft(cx, &bound_draft);
    click(cx, "postgres-run-script");
    assert!(cx.debug_bounds("postgres-sql-parameters").is_some());
    cx.simulate_input("discarded script value");
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    page.read_with(cx, |page, cx| {
        let session = page.postgres.session.as_ref().unwrap();
        assert!(!session.sql.has_parameter_prompt_for_test());
        assert_eq!(session.sql.export_statement(), Some(typed));
        assert_eq!(session.history.entries()[0], typed);
        assert_eq!(session.sql.field.read(cx).text(), bound_draft);
    });
    click(cx, "postgres-run-script");
    cx.simulate_input("bound; 'script'");
    click(cx, "postgres-sql-parameter-null-1");
    click(cx, "postgres-sql-parameters-run");
    page.read_with(cx, |page, cx| {
        let session = page.postgres.session.as_ref().unwrap();
        let sql = &session.sql;
        assert!(!sql.has_parameter_prompt_for_test());
        assert_eq!(sql.preview_for_test().unwrap().1.rows, [vec![cell("bound; 'script'")]]);
        assert_eq!(sql.query_for_export().map(|(statement, _, _)| statement), Some(bound_first.as_str()));
        assert_eq!(sql.query_for_export().unwrap().1, ["shared"]);
        assert_eq!(session.history.entries()[..2], [bound_second.as_str(), bound_first.as_str()]);
        assert_eq!(sql.field.read(cx).text(), bound_draft);
    });
    click(cx, "sql-result-next");
    page.read_with(cx, |page, _| {
        let sql = &page.postgres.session.as_ref().unwrap().sql;
        assert_eq!(sql.preview_for_test().unwrap().1.rows, [vec![database::Cell::Null, cell("bound; 'script'")]]);
        assert_eq!(sql.export_statement(), Some(bound_second.as_str()));
        assert_eq!(sql.query_for_export().unwrap().1, ["optional", "shared"]);
    });

    click(cx, "postgres-export");
    cx.simulate_input("JSON Lines");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.export_parameters.is_some()));
    click(cx, "export-sql-parameter-null-0");
    click(cx, "export-sql-parameter-value-1");
    cx.simulate_input("freshly rebound");
    click(cx, "export-sql-parameters-run");
    assert!(cx.did_prompt_for_new_path());
    let script_target = export.path().join("script-result.jsonl");
    cx.simulate_new_path_selection(|_| Some(script_target.clone()));
    cx.run_until_parked();
    let result: serde_json::Value = serde_json::from_str(std::fs::read_to_string(script_target).unwrap().trim()).unwrap();
    assert_eq!(result, serde_json::json!({"missing_value": null, "shared_value": "freshly rebound"}));
}

#[gpui::test]
fn native_server_sql_cancellation_retains_result_and_drafts_belong_to_saved_profiles(cx: &mut gpui::TestAppContext) {
    let Ok(flavor) = std::env::var("DATAFLECT_TEST_DATABASE_PREVIEW") else {
        crate::test_sshd::skip_missing("native-database-preview-fixture");
        return;
    };
    let _english = crate::i18n::LangGuard::set("en");
    assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some(), "use disposable application state");
    let (engine, environment, slow) = match flavor.as_str() {
        "postgres" => (Engine::Postgres, "DATAFLECT_TEST_NATIVE_PG_RECOVERY_", "SELECT 991 AS dataflect_preview_slow FROM pg_catalog.pg_sleep(15)"),
        "mysql" | "mariadb" => (Engine::Mysql, "DATAFLECT_TEST_NATIVE_MYSQL_RECOVERY_", "SELECT SLEEP(15) AS dataflect_preview_slow"),
        _ => panic!("unexpected server preview fixture"),
    };
    let fixture = |name: &str| std::env::var(format!("{environment}{name}")).expect("disposable TLS fixture variable");
    let source_endpoint = Endpoint::parse_for(engine, &fixture("SOURCE")).expect("source endpoint");
    let (target_endpoint, target_password) = if engine == Engine::Postgres {
        (Endpoint::parse_for(engine, &fixture("TARGET")).expect("target endpoint"), fixture("TARGET_PASSWORD"))
    } else {
        let maintenance = fixture("MAINTENANCE_OCCUPIED");
        let (address, _) = maintenance.split_once(' ').expect("fixture maintenance address");
        (
            Endpoint::parse_for(engine, &format!("{address} {}", fixture("OCCUPIED"))).expect("separate target database"),
            fixture("MAINTENANCE_OCCUPIED_PASSWORD"),
        )
    };
    assert_eq!(source_endpoint.host, "127.0.0.1");
    assert_eq!(target_endpoint.host, "127.0.0.1");
    assert_ne!(source_endpoint.database, target_endpoint.database);
    let ca = read_ca(Path::new(&fixture("CA"))).expect("fixture CA");
    let source = Profile::new("Draft origin", source_endpoint, Some(ca.clone()), Environment::Unclassified).expect("saved source profile");
    let target = Profile::new("Draft target", target_endpoint, Some(ca), Environment::Unclassified).expect("saved target profile");
    let store = profiles::Store::open_default().expect("disposable profile store");
    store.save(&source).expect("save source fixture");
    store.save(&target).expect("save target fixture");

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
    let choose = |cx: &mut gpui::VisualTestContext, value: &str| {
        cx.simulate_input(value);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    };
    let connect = |cx: &mut gpui::VisualTestContext, profile: &Profile, password: &str| {
        click(cx, "postgres-probe");
        choose(cx, &profile.name);
        choose(cx, password);
        assert!(page.read_with(cx, |page, _| page.postgres.session.as_ref().is_some_and(|session| session.profile.as_ref() == Some(profile))));
    };
    let set_sql = |cx: &mut gpui::VisualTestContext, draft: &str| {
        page.update_in(cx, |page, window, cx| {
            let field = &page.postgres.session.as_ref().expect("live connection").sql.field;
            field.update(cx, |field, cx| field.set_text(draft, cx));
            window.focus(&field.focus_handle(cx));
        });
        cx.run_until_parked();
    };
    let sql_state = |cx: &gpui::VisualTestContext| {
        page.read_with(cx, |page, cx| {
            let session = page.postgres.session.as_ref().expect("live connection");
            assert!(session.sql_active(), "expected the active SQL tab");
            let sql = &session.sql;
            (sql.field.read(cx).text().to_owned(), sql.preview_for_test().map(|(mode, result)| (mode, result.clone())))
        })
    };
    let source_password = fixture("SOURCE_PASSWORD");
    let submit = if cfg!(target_os = "macos") { "cmd-enter" } else { "ctrl-enter" };
    connect(cx, &source, &source_password);
    click(cx, "postgres-document-1");
    let previous = super::super::tests::dense_preview_query();
    set_sql(cx, &previous);
    cx.simulate_keystrokes(submit);
    let original = sql_state(cx).1.expect("old source result");
    assert_eq!(original.0, SqlMode::Run);
    super::super::tests::assert_dense_preview(&original.1, false);
    super::super::tests::exercise_dense_grid(cx, &flavor);

    click(cx, "postgres-new-sql");
    let source_two = "-- source second unsaved draft\nSELECT 170";
    set_sql(cx, source_two);
    click(cx, "postgres-document-1");
    set_sql(cx, slow);
    page.update(cx, |page, _| page.run_sql_off_executor_for_test = true);
    cx.executor().allow_parking();
    cx.simulate_keystrokes(submit);
    let helper = std::env::var_os("DATAFLECT_TEST_DATABASE_PREVIEW_MUTATE").expect("use the disposable preview fixture runner");
    assert!(
        std::process::Command::new(helper).arg("--wait-preview-query").status().expect("observe the running query at the scratch server").success(),
        "the actual server should report the SQL as in flight before cancellation"
    );
    assert!(page.read_with(cx, |page, _| page.postgres.running_sql()));
    click(cx, "postgres-document-2");
    assert_eq!(sql_state(cx), (source_two.to_owned(), None));
    let editor = cx.debug_bounds("postgres-sql-editor").expect("SQL editor");
    let cancel = cx.debug_bounds("postgres-cancel-probe").expect("query cancellation");
    assert!(editor.contains(&cancel.center()), "cancel must remain inside the SQL workspace on another SQL tab");
    page.update_in(cx, |page, window, cx| window.focus(&page.postgres.session.as_ref().unwrap().sql.field.focus_handle(cx)));
    cx.run_until_parked();
    cx.simulate_keystrokes("tab");
    cx.run_until_parked();
    assert!(page.update_in(cx, |page, window, _| page.toolbar_focus[ToolbarAction::CancelServerQuery as usize].is_focused(window)));
    cx.simulate_keystrokes("enter");
    super::super::tests::wait_for_off_thread_sql(cx, |cx| page.read_with(cx, |page, _| !page.postgres.running()));
    cx.executor().forbid_parking();
    page.update(cx, |page, _| page.run_sql_off_executor_for_test = false);
    assert_eq!(sql_state(cx), (source_two.to_owned(), None));
    assert!(page.update_in(cx, |page, window, cx| { page.postgres.session.as_ref().unwrap().sql.field.focus_handle(cx).is_focused(window) }));
    click(cx, "postgres-document-1");
    assert_eq!(sql_state(cx), (slow.to_owned(), Some(original)));
    assert!(page.read_with(cx, |page, _| page.postgres.notice.as_ref().is_some_and(|notice| notice.label() == "Query cancelled.")));

    let previous = sql_state(cx).1;
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    cx.run_until_parked();
    click(cx, "database-open-object");
    let schema = if engine == Engine::Postgres { "recovery_lab" } else { "recoverysource" };
    choose(cx, &format!("{schema}.accounts"));
    let data_tab = page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        assert!(session.data_active() && session.data.preview.is_some());
        session.data.id
    });
    if page.read_with(cx, |page, _| page.catalog_visible()) {
        click(cx, "database-toggle-catalog");
    }
    let data_selector: &'static str = Box::leak(format!("postgres-document-{data_tab}").into_boxed_str());
    click(cx, "postgres-document-1");
    let slow_script = format!("SELECT 44 AS completed_first;\n{slow};");
    set_sql(cx, &slow_script);
    page.update(cx, |page, _| page.run_sql_off_executor_for_test = true);
    cx.executor().allow_parking();
    click(cx, "postgres-run-script");
    let helper = std::env::var_os("DATAFLECT_TEST_DATABASE_PREVIEW_MUTATE").unwrap();
    assert!(std::process::Command::new(helper).arg("--wait-preview-query").status().unwrap().success());
    super::super::tests::wait_for_off_thread_sql(cx, |cx| {
        let tree = workbench.update_in(&mut cx.clone(), |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
        let Some((id, status)) = tree.nodes.iter().find(|(_, node)| node.role() == accesskit::Role::Status && node.label() == Some("Running SQL script…"))
        else {
            return false;
        };
        assert_eq!(status.live(), Some(accesskit::Live::Polite));
        assert!(status.is_live_atomic());
        assert_ne!(*id, tree.focus);
        assert!(tree.nodes.iter().all(|(_, node)| node.label() != Some("Processing SQL script…")));
        true
    });
    assert!(page.read_with(cx, |page, _| page.postgres.running_sql()));
    assert_eq!(sql_state(cx), (slow_script.clone(), previous.clone()));
    click(cx, data_selector);
    assert!(page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().data_active() && !page.catalog_visible()));
    page.update_in(cx, |page, window, _| window.focus(&page.toolbar_focus[ToolbarAction::CancelServerQuery as usize]));
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    super::super::tests::wait_for_off_thread_sql(cx, |cx| page.read_with(cx, |page, _| !page.postgres.running()));
    cx.executor().forbid_parking();
    page.update(cx, |page, _| page.run_sql_off_executor_for_test = false);
    let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    let (_, focused) = tree.nodes.iter().find(|(id, _)| *id == tree.focus).expect("focused Data tab after cancellation");
    assert_eq!(focused.role(), accesskit::Role::Tab);
    assert_eq!(focused.label(), Some(format!("{schema}.accounts").as_str()));
    click(cx, "postgres-document-1");
    assert_eq!(sql_state(cx), (slow_script.clone(), previous));
    assert!(page.read_with(cx, |page, _| page.postgres.notice.as_ref().is_some_and(|notice| notice.label() == "Query cancelled.")));

    click(cx, "postgres-document-2");
    connect(cx, &target, &target_password);
    click(cx, "postgres-document-1");
    assert_eq!(sql_state(cx), (String::new(), None));
    set_sql(cx, "SELECT 73 AS target_only");
    cx.simulate_keystrokes(submit);
    assert_eq!(sql_state(cx).1.expect("target result").1.columns, ["target_only"]);
    let target_draft = "-- target unsaved draft\nSELECT 173";
    set_sql(cx, target_draft);

    click(cx, "postgres-disconnect");
    connect(cx, &source, &source_password);
    assert_eq!(sql_state(cx), (source_two.to_owned(), None));
    click(cx, "postgres-document-1");
    assert_eq!(sql_state(cx), (slow_script, None));
    connect(cx, &target, &target_password);
    assert_eq!(sql_state(cx), (target_draft.to_owned(), None));
    store.remove(&source).expect("remove scratch profile");
    store.remove(&target).expect("remove scratch profile");
}

#[gpui::test]
fn native_mysql_workspace_browses_and_queries_live_tls(cx: &mut gpui::TestAppContext) {
    let (Ok(address), Some(ca_path), Ok(table), Ok(view)) = (
        std::env::var("DATAFLECT_TEST_NATIVE_MYSQL"),
        std::env::var_os("DATAFLECT_TEST_NATIVE_MYSQL_CA"),
        std::env::var("DATAFLECT_TEST_NATIVE_MYSQL_RELATION"),
        std::env::var("DATAFLECT_TEST_NATIVE_MYSQL_VIEW"),
    ) else {
        crate::test_sshd::skip_missing("native-mysql-tls-fixture");
        return;
    };
    let endpoint = Endpoint::parse_for(Engine::Mysql, &address).expect("valid MySQL fixture");
    let ca = read_ca(Path::new(&ca_path)).expect("valid fixture CA");
    let password = std::env::var("DATAFLECT_TEST_NATIVE_MYSQL_PASSWORD").expect("fixture password");
    let table_name = table.split_once('.').unwrap().1;
    let view_name = view.split_once('.').unwrap().1;
    let profile = Profile::new("Read-only MySQL fixture", endpoint.clone(), Some(ca.clone()), Environment::Production).unwrap();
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
    cx.run_until_parked();
    click(cx, "postgres-probe");
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    page.update_in(cx, |page, _, cx| {
        page.postgres.picker.as_ref().unwrap().picker.update(cx, |picker, cx| picker.set_query(address.clone(), cx));
    });
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.postgres.picker.is_some() && page.postgres.notice.is_none()));
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    page.update_in(cx, |page, window, cx| page.connect_postgres(endpoint, Some(ca), Some(profile), password, window, cx));
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().endpoint.engine == Engine::Mysql));
    assert!(cx.debug_bounds("postgres-structure-view").is_none());
    let open_relation = |cx: &mut gpui::VisualTestContext, name: &str| {
        page.update_in(cx, |page, window, cx| {
            let filter = page.postgres.session.as_ref().unwrap().catalog_filter();
            filter.update(cx, |field, cx| field.set_text(name, cx));
            window.focus(&filter.focus_handle(cx));
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    };
    open_relation(cx, table_name);
    assert!(page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        session.data.selected.as_ref().is_some_and(|relation| relation.name == table_name)
            && session.data.preview.as_ref().is_some_and(|preview| preview.rows.len() == 2)
            && !page.postgres_edit_allowed()
    }));
    assert!(cx.debug_bounds("postgres-edit-data").is_none());

    click(cx, "postgres-document-1");
    let set_sql = |cx: &mut gpui::VisualTestContext, statement: &str| {
        page.update_in(cx, |page, window, cx| {
            let field = &page.postgres.session.as_ref().unwrap().sql.field;
            field.update(cx, |field, cx| field.set_text(statement, cx));
            window.focus(&field.focus_handle(cx));
        });
        cx.run_until_parked();
    };
    let suffix = format!(" FROM `{table_name}` AS sample ORDER BY id");
    set_sql(cx, &format!("SELECT sample.quan{suffix}"));
    cx.simulate_keystrokes(&format!("end {}", "left ".repeat(suffix.len()).trim_end()));
    cx.simulate_keystrokes("ctrl-space tab");
    cx.run_until_parked();
    assert!(
        page.read_with(cx, |page, cx| { page.postgres.session.as_ref().unwrap().sql.field.read(cx).text() == format!("SELECT sample.`quantity`{suffix}") })
    );
    click(cx, "postgres-run");
    let result = page.read_with(cx, |page, _| {
        let (mode, preview) = page.postgres.session.as_ref().unwrap().sql.preview_for_test().unwrap();
        let cell = |value: &str| Cell::Text { value: value.into(), complete: true };
        assert_eq!(mode, SqlMode::Run);
        assert_eq!(preview.columns, ["quantity"]);
        assert_eq!(preview.rows, [vec![cell("2")], vec![cell("3")]]);
        preview.clone()
    });
    let executed = format!("SELECT sample.`quantity`{suffix}");
    set_sql(cx, &format!("DELETE FROM `{table_name}` WHERE id = 1"));
    click(cx, "postgres-run");
    assert!(page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        let sql = &session.sql;
        sql.has_error_for_test() && sql.preview_for_test() == Some((SqlMode::Run, &result)) && session.history.entries() == [executed.as_str()]
    }));
    set_sql(cx, &format!("SELECT * FROM `{table_name}`"));
    click(cx, "postgres-explain");
    assert!(page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        let sql = &session.sql;
        sql.preview_for_test().is_some_and(|(mode, preview)| mode == SqlMode::Explain && !preview.rows.is_empty())
            && session.history.entries() == [executed.as_str()]
    }));
    click(cx, "postgres-query-history");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()), Some(executed));
    open_relation(cx, view_name);
    assert!(page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        session.data_active() && session.data.selected.as_ref().is_some_and(|relation| relation.kind == "view" && relation.name == view_name)
    }));

    click(cx, "postgres-structure-view");
    assert!(page.read_with(cx, |page, _| {
        let snapshot = page.postgres.session.as_ref().unwrap().data.structure.snapshot.as_ref().unwrap();
        snapshot.relation.name == view_name && snapshot.is_complete() && snapshot.definition.is_some()
    }));
    click(cx, "postgres-copy-definition");
    assert!(cx.read_from_clipboard().and_then(|item| item.text()).unwrap().contains(table_name));
    click(cx, "postgres-document-1");
    assert!(page.read_with(cx, |page, cx| {
        let editor = &page.postgres.session.as_ref().unwrap().sql;
        editor.field.read(cx).text() == format!("SELECT * FROM `{table_name}`") && editor.preview_for_test().is_some_and(|(mode, _)| mode == SqlMode::Explain)
    }));
    click(cx, "postgres-document-3");

    if let (Ok(child), Ok(parent)) =
        (std::env::var("DATAFLECT_TEST_NATIVE_MYSQL_STRUCTURE_RELATION"), std::env::var("DATAFLECT_TEST_NATIVE_MYSQL_STRUCTURE_PARENT"))
    {
        let child = child.split_once('.').unwrap().1;
        let parent = parent.split_once('.').unwrap().1;
        open_relation(cx, child);
        page.read_with(cx, |page, _| {
            let snapshot = page.postgres.session.as_ref().unwrap().data.structure.snapshot.as_ref().unwrap();
            assert_eq!(snapshot.relation.name, child);
            assert!(snapshot.is_complete());
            assert_eq!(
                snapshot.columns.iter().filter(|column| column.primary_key != 0).map(|column| (column.name.as_str(), column.primary_key)).collect::<Vec<_>>(),
                [("tenant_id", 1), ("line_id", 2)]
            );
            assert!(snapshot.columns.iter().any(|column| column.name == "total" && column.generated && column.default.is_some()));
            assert!(snapshot.constraints.iter().any(|constraint| {
                constraint.name == "order_lines_order_fk" && constraint.definition.text.to_ascii_uppercase().contains("ON UPDATE CASCADE")
            }));
            assert!(snapshot.indexes.iter().any(|index| index.name == "order_lines_generated_idx"));
        });
        click(cx, "postgres-compare-structure");
        page.update_in(cx, |page, _, cx| {
            page.postgres.picker.as_ref().unwrap().picker.update(cx, |picker, cx| picker.set_query(parent.into(), cx));
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(cx.debug_bounds("postgres-structure-comparison").is_some());
        assert!(page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().data.structure.comparison.as_ref().unwrap().difference_count() > 0));
        cx.simulate_resize(gpui::size(px(650.), px(760.)));
        cx.run_until_parked();
        assert!(cx.debug_bounds("postgres-structure-comparison").is_some());
        click(cx, "postgres-back-to-structure");
        assert!(cx.debug_bounds("postgres-structure").is_some());
    } else {
        crate::test_sshd::skip_missing("native-mysql-structure-fixture");
    }
    click(cx, "postgres-disconnect");
    assert!(page.read_with(cx, |page, _| !page.postgres.connected()));
}

#[gpui::test]
fn native_server_document_tabs_preserve_live_browse_and_sql(cx: &mut gpui::TestAppContext) {
    let fixtures = [(Engine::Mysql, "DATAFLECT_TEST_NATIVE_MYSQL"), (Engine::Postgres, "DATAFLECT_TEST_NATIVE_POSTGRES")];
    let Some((engine, address, ca_path, password, relation)) = fixtures.into_iter().find_map(|(engine, prefix)| {
        Some((
            engine,
            std::env::var(prefix).ok()?,
            std::env::var_os(format!("{prefix}_CA"))?,
            std::env::var(format!("{prefix}_PASSWORD")).unwrap_or_default(),
            std::env::var(format!("{prefix}_BROWSE_RELATION")).ok()?,
        ))
    }) else {
        crate::test_sshd::skip_missing("native-server-browse-fixture");
        return;
    };
    let (schema, name) = relation.split_once('.').unwrap();
    let target = driver::RemoteRelation { schema: schema.into(), name: name.into(), kind: "table".into() };
    let endpoint = Endpoint::parse_for(engine, &address).unwrap();
    let ca = read_ca(Path::new(&ca_path)).unwrap();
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
    page.update_in(cx, |page, window, cx| page.connect_postgres(endpoint, Some(ca), None, password, window, cx));
    cx.run_until_parked();
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    cx.run_until_parked();
    click(cx, "postgres-catalog-search");
    cx.simulate_input(name);
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().data.selected.as_ref() == Some(&target)));
    let (identity, data_id) = page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().data_identity());
    click(cx, "postgres-browse-columns");
    page.update_in(cx, |page, _, cx| page.a11y_picker().unwrap().update(cx, |picker, cx| picker.a11y_choose(0, true, cx)));
    click(cx, "picker-apply");
    let visible_columns = |cx: &gpui::VisualTestContext| {
        page.read_with(cx, |page, _| {
            let data = &page.postgres.session.as_ref().unwrap().data;
            data.data_widths.visible(&data.preview.as_ref().unwrap().columns)
        })
    };
    assert!(!visible_columns(cx).contains(&0));
    let mut request = driver::BrowseRequest {
        search: Some("%_".into()),
        filters: [("group_name", "bLuE")].into_iter().map(|(column, value)| driver::BrowseFilter { column: column.into(), value: value.into() }).collect(),
        sorts: [("priority", true), ("weight", false)]
            .into_iter()
            .map(|(column, descending)| driver::BrowseSort { column: column.into(), descending })
            .collect(),
        page: 0,
        ..driver::BrowseRequest::default()
    };
    page.update_in(cx, |page, window, cx| page.request_postgres_browse(identity, data_id, request.clone(), window, cx));
    cx.run_until_parked();
    click(cx, "postgres-page-next");
    request.page = 1;
    let second_page = page.read_with(cx, |page, _| {
        let (applied, preview) = page.active_postgres_browse(identity, data_id).unwrap();
        assert_eq!(applied, &request);
        assert_eq!(preview.rows.len(), 11);
        assert!(!preview.more_rows);
        preview.clone()
    });
    assert!(!visible_columns(cx).contains(&0), "the same columns stay hidden across pages");
    click(cx, "postgres-browse-columns");
    page.update_in(cx, |page, _, cx| page.a11y_picker().unwrap().update(cx, |picker, cx| picker.a11y_choose(0, true, cx)));
    click(cx, "picker-apply");
    assert!(visible_columns(cx).contains(&0));
    let another = page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().catalog.relations.iter().find(|item| **item != target).cloned());
    let other_data_id = another.map(|another| {
        page.update_in(cx, |page, window, cx| page.open_postgres_relation(another, window, cx));
        cx.run_until_parked();
        assert!(page.read_with(cx, |page, _| page.active_postgres_browse(identity, data_id).is_none()));
        page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().data.id)
    });
    let select_first_tab = |cx: &mut gpui::VisualTestContext, from| {
        click(cx, Box::leak(format!("postgres-document-{from}").into_boxed_str()));
        cx.simulate_keystrokes("home");
        cx.run_until_parked();
        assert!(page.read_with(cx, |page, _| { page.postgres.session.as_ref().is_some_and(|session| session.sql_active() && session.sql.tab_id == 1) }));
    };
    let current_data = page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().data.id);
    select_first_tab(cx, current_data);
    let run = |cx: &mut gpui::VisualTestContext, sql: &str| {
        page.update_in(cx, |page, window, cx| {
            let field = &page.postgres.session.as_ref().unwrap().sql.field;
            field.update(cx, |field, cx| field.set_text(sql, cx));
            window.focus(&field.focus_handle(cx));
        });
        cx.run_until_parked();
        cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-enter" } else { "ctrl-enter" });
        cx.run_until_parked();
    };
    run(cx, "SELECT 123 AS first");
    click(cx, "postgres-new-sql");
    let next_id = page.read_with(cx, |page, cx| {
        let sql = &page.postgres.session.as_ref().unwrap().sql;
        assert!(sql.field.read(cx).text().is_empty());
        assert!(sql.preview_for_test().is_none());
        sql.tab_id
    });
    run(cx, "SELECT 456 AS second");
    assert!(
        page.read_with(cx, |page, _| {
            page.postgres.session.as_ref().unwrap().sql.preview_for_test().is_some_and(|(_, result)| result.columns == ["second"])
        })
    );
    let latest_tab = Box::leak(format!("postgres-document-{next_id}").into_boxed_str());
    select_first_tab(cx, next_id);
    page.read_with(cx, |page, cx| {
        let session = page.postgres.session.as_ref().unwrap();
        assert_eq!(session.sql.field.read(cx).text(), "SELECT 123 AS first");
        assert_eq!(session.sql.preview_for_test().unwrap().1.columns, ["first"]);
        assert_eq!(session.history.entries(), ["SELECT 456 AS second", "SELECT 123 AS first"]);
    });
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    cx.run_until_parked();
    click(cx, Box::leak(format!("postgres-document-{data_id}").into_boxed_str()));
    assert_eq!(
        page.read_with(cx, |page, _| page.active_postgres_browse(identity, data_id).map(|(state, preview)| (state.clone(), preview.clone()))),
        Some((request.clone(), second_page.clone()))
    );
    click(cx, latest_tab);
    assert!(page.read_with(cx, |page, cx| page.postgres.session.as_ref().unwrap().sql.field.read(cx).text() == "SELECT 456 AS second"));
    click(cx, Box::leak(format!("postgres-close-document-{next_id}").into_boxed_str()));
    assert!(page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().sql.tab_id == 1));

    if std::env::var_os("DATAFLECT_STATE_DIR").is_some() {
        let enter = |cx: &mut gpui::VisualTestContext| {
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
        };
        click(cx, "database-saved-queries");
        enter(cx);
        page.update_in(cx, |page, _, cx| {
            page.postgres.picker.as_ref().unwrap().picker.update(cx, |picker, cx| picker.set_query("First result".into(), cx));
        });
        enter(cx);
        assert!(page.read_with(cx, |page, _| page.saved_query_notice == Some(t("Saved SQL query."))));
        click(cx, Box::leak(format!("postgres-document-{data_id}").into_boxed_str()));
        click(cx, "database-saved-queries");
        enter(cx);
        enter(cx);
        assert!(page.read_with(cx, |page, cx| {
            let session = page.postgres.session.as_ref().unwrap();
            session.sql_active()
                && session.sql.tab_id != 1
                && session.sql.field.read(cx).text() == "SELECT 123 AS first"
                && session.sql.preview_for_test().is_none()
        }));
        click(cx, "postgres-document-1");
        assert!(page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().sql.preview_for_test().is_some()));
    }
    if let Some(other_data_id) = other_data_id {
        click(cx, Box::leak(format!("postgres-document-{other_data_id}").into_boxed_str()));
        page.update(cx, |page, _| page.postgres.session.as_mut().unwrap().invalidate_written_table(&target));
        click(cx, Box::leak(format!("postgres-close-document-{other_data_id}").into_boxed_str()));
        assert_eq!(
            page.read_with(cx, |page, _| page.active_postgres_browse(identity, data_id).map(|(state, preview)| (state.clone(), preview.clone()))),
            Some((request, second_page))
        );
    }
    click(cx, Box::leak(format!("postgres-document-{data_id}").into_boxed_str()));
    click(cx, "postgres-data-actions");
    cx.simulate_input("Open as SQL");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    page.update_in(cx, |page, _, cx| page.a11y_picker().unwrap().update(cx, |picker, cx| picker.a11y_apply(cx)));
    cx.run_until_parked();
    page.read_with(cx, |page, cx| {
        let session = page.postgres.session.as_ref().unwrap();
        assert!(session.sql_active());
        assert!(session.sql.field.read(cx).text().contains("{{row_search}}"));
        assert!(!session.sql.preview_for_test().expect("the generated SELECT returned a preview").1.rows.is_empty());
    });
    click(cx, "database-schema-diagram");
    assert!(cx.debug_bounds("database-schema-er").is_some());
    assert!(cx.debug_bounds("database-schema-er-open-data").is_some());
    cx.simulate_input(name);
    cx.run_until_parked();
    click(cx, "database-schema-er-open-data");
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        assert!(session.data_active());
        assert_eq!(session.data_identity(), (identity, data_id));
        assert_eq!(session.data.selected.as_ref(), Some(&target));
        assert!(page.schema_diagram.is_none());
    });
    click(cx, "database-notebook");
    click(cx, "notebook-input-1");
    cx.simulate_input("SELECT 27 AS notebook_value");
    cx.run_until_parked();
    click(cx, "notebook-cell-primary-1");
    assert!(cx.debug_bounds("notebook-results-1").is_some());
    click(cx, "database-notebook-close");
}

#[gpui::test]
fn postgres_connection_test_validates_the_address_and_keeps_passwords_masked(cx: &mut gpui::TestAppContext) {
    if !driver::available() {
        crate::test_sshd::skip_missing("dataflect-database-driver");
        return;
    }
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    cx.run_until_parked();
    let button = cx.debug_bounds("postgres-probe").expect("connection button is painted");
    cx.simulate_click(button.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.postgres.picker.is_some()));
    page.update_in(cx, |page, window, cx| page.prompt_postgres_address(Engine::Postgres, window, cx));
    cx.run_until_parked();
    let type_input = |input: &str, cx: &mut gpui::VisualTestContext| {
        let picker = page.read_with(cx, |page, _| page.postgres.picker.as_ref().unwrap().picker.clone());
        picker.update(cx, |picker, cx| picker.set_query(input.into(), cx));
        cx.run_until_parked();
        picker
    };
    type_input("localhost", cx);
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| matches!(page.postgres.notice, Some(Notice::InvalidAddress))));
    type_input("developer@127.0.0.1 app", cx);
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    let password = type_input("fixture-secret", cx);
    assert_eq!(password.read_with(cx, |picker, _| picker.shown_query()), "•".repeat(14));
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.postgres.picker.is_none() && !page.postgres.running()));
}

#[test]
fn postgres_operation_completion_cannot_replace_a_newer_session() {
    let mut state = PostgresPreview::default();
    let (old, old_token) = state.start_work(WorkKind::Reading);
    let (next, next_token) = state.start_work(WorkKind::Connecting);
    assert!(old_token.is_cancelled());
    assert!(!next_token.is_cancelled());
    assert!(!state.finish_work(old));
    assert!(state.finish_work(next));
}

#[gpui::test]
fn native_server_sql_status_announces_operation_state_and_plan_identity(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    workbench.update_in(cx, |workbench, window, cx| {
        workbench.chrome.panel = None;
        window.dispatch_action(Box::new(OpenDatabaseManager), cx);
    });
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    let work = page.update_in(cx, |page, window, cx| {
        let endpoint = Endpoint::parse("reader@127.0.0.1 accessibility_fixture").unwrap();
        let catalog = driver::RemoteCatalog { relations: Vec::new(), more: false, timescale: Vec::new() };
        let mut session = workspace::Session::new(endpoint, None, String::new(), catalog, None, window, cx);
        assert!(session.open_sql(window, cx));
        session.sql.field.update(cx, |field, cx| field.set_text("SELECT 1", cx));
        page.postgres.session = Some(session);
        let (id, _) = page.postgres.start_work(WorkKind::Sql(SqlMode::Run));
        cx.notify();
        id
    });
    let tree = |cx: &mut gpui::VisualTestContext| workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    let live = |cx: &mut gpui::VisualTestContext, label: &str| {
        let tree = tree(cx);
        let (id, node) = tree
            .nodes
            .iter()
            .find(|(_, node)| node.role() == accesskit::Role::Status && node.label() == Some(label))
            .unwrap_or_else(|| panic!("missing accessible SQL status {label}"));
        assert_eq!(node.live(), Some(accesskit::Live::Polite));
        assert!(node.is_live_atomic());
        assert_ne!(tree.focus, *id);
        *id
    };
    cx.run_until_parked();
    assert!(cx.debug_bounds("postgres-probe-status").is_some());
    let operation = live(cx, "Running query…");
    let cancel = cx.debug_bounds("postgres-cancel-probe").expect("painted query cancellation control");
    cx.simulate_click(cancel.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    assert_eq!(live(cx, "Cancelling query…"), operation);

    page.update(cx, |page, cx| {
        assert!(page.postgres.finish_work(work));
        page.postgres.notice = Some(Notice::QueryCancelled);
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(live(cx, "Query cancelled."), operation);

    let preview = |column: &str, value: &str| Preview {
        columns: vec![column.into()],
        rows: vec![vec![Cell::Text { value: value.into(), complete: true }]],
        more_rows: false,
        hidden_columns: 0,
    };
    page.update(cx, |page, cx| {
        page.postgres.notice = None;
        let sql = &mut page.postgres.session.as_mut().unwrap().sql;
        sql.set_result(SqlMode::Run, preview("answer", "1"), "SELECT 1".into(), Vec::new());
        sql.set_error(driver::ReadIssue::PermissionDenied.label().into());
        cx.notify();
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("postgres-sql-error").is_some());
    assert_ne!(live(cx, "The database account does not have permission to run this statement."), operation);
    let rows = live(cx, "1 row");
    assert!(tree(cx).nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Heading && node.label() == Some("Results")));

    page.update(cx, |page, cx| {
        page.postgres.session.as_mut().unwrap().sql.set_result(SqlMode::Explain, preview("QUERY PLAN", "Result"), "SELECT 1".into(), Vec::new());
        cx.notify();
    });
    cx.run_until_parked();
    assert_ne!(live(cx, "Query plan · 1 row"), rows);
    assert!(tree(cx).nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Heading && node.label() == Some("Query plan")));
    assert!(
        !tree(cx).nodes.iter().any(|(_, node)| node.label() == Some("The database account does not have permission to run this statement.")),
        "a new plan clears the previous SQL error"
    );
}

#[gpui::test]
fn postgres_workspace_browses_and_queries_a_live_tls_database(cx: &mut gpui::TestAppContext) {
    let (Ok(address), Some(ca_path)) = (std::env::var("DATAFLECT_TEST_NATIVE_POSTGRES"), std::env::var_os("DATAFLECT_TEST_NATIVE_POSTGRES_CA")) else {
        crate::test_sshd::skip_missing("native-postgres-tls-fixture");
        return;
    };
    assert!(driver::available(), "native PostgreSQL driver must be adjacent to the test binary");
    let endpoint = Endpoint::parse(&address).expect("valid fixture address");
    let ca = read_ca(Path::new(&ca_path)).expect("valid fixture CA");
    let password = std::env::var("DATAFLECT_TEST_NATIVE_POSTGRES_PASSWORD").unwrap_or_default();
    let columns = driver::sql_catalog(endpoint.clone(), password.clone(), Some(&ca), None, &QueryCancellation::default()).unwrap();
    let (known_table, known_column) = columns
        .tables
        .iter()
        .find_map(|table| {
            table
                .columns
                .iter()
                .find(|column| column.bytes().all(|ch| ch == b'_' || ch.is_ascii_lowercase()) && !column.is_empty())
                .map(|column| (table, column))
        })
        .expect("the fixture has a selectable column with a simple identifier");
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| page.connect_postgres(endpoint, Some(ca), None, password, window, cx));
    cx.run_until_parked();
    assert!(cx.debug_bounds("postgres-workspace").is_some());
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    click(cx, "postgres-schema-0");
    click(cx, "postgres-relation-0");
    assert!(page.read_with(cx, |page, _| {
        page.postgres.session.as_ref().and_then(|session| session.data.preview.as_ref()).is_some_and(|preview| !preview.columns.is_empty())
    }));

    click(cx, "postgres-document-1");
    assert!(cx.debug_bounds("postgres-sql-editor").is_some());
    let set_sql = |cx: &mut gpui::VisualTestContext, statement: &str| {
        page.update_in(cx, |page, window, cx| {
            let field = &page.postgres.session.as_ref().unwrap().sql.field;
            field.update(cx, |field, cx| field.set_text(statement, cx));
            window.focus(&field.focus_handle(cx));
        });
        cx.run_until_parked();
    };
    let quote = |identifier: &str| format!("\"{}\"", identifier.replace('"', "\"\""));
    let suffix = format!(" FROM {}.{} AS sample", quote(&known_table.schema), quote(&known_table.name));
    let draft = format!("SELECT sample.{known_column}{suffix}");
    set_sql(cx, &draft);
    cx.simulate_keystrokes(&format!("end {}", "left ".repeat(suffix.chars().count()).trim_end()));
    cx.simulate_keystrokes("ctrl-space tab");
    cx.run_until_parked();
    let completed = format!("SELECT sample.{}{suffix}", quote(known_column));
    assert!(page.read_with(cx, |page, cx| page.postgres.session.as_ref().unwrap().sql.field.read(cx).text() == completed));

    let selected = "SELECT 42 AS answer";
    let multiple = format!("{selected}; SELECT 99 AS unselected");
    set_sql(cx, &multiple);
    let submit = if cfg!(target_os = "macos") { "cmd-enter" } else { "ctrl-enter" };
    cx.simulate_keystrokes(&format!("home {}{submit}", "shift-right ".repeat(selected.len())));
    cx.run_until_parked();
    let query_output = page.read_with(cx, |page, _| {
        let (mode, preview) = page.postgres.session.as_ref().unwrap().sql.preview_for_test().unwrap();
        assert_eq!(mode, SqlMode::Run);
        assert_eq!(preview.columns, ["answer"]);
        assert_eq!(preview.rows, [vec![Cell::Text { value: "42".into(), complete: true }]]);
        preview.clone()
    });

    cx.simulate_resize(gpui::size(px(640.), px(720.)));
    cx.run_until_parked();
    click(cx, "postgres-document-2");
    cx.simulate_keystrokes("left enter");
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, cx| {
        let session = page.postgres.session.as_ref().unwrap();
        session.sql_active() && session.sql.field.read(cx).text() == multiple && session.sql.preview_for_test() == Some((SqlMode::Run, &query_output))
    }));
    set_sql(cx, "SELECT missing_column_from_dataflect_fixture");
    click(cx, "postgres-run");
    assert!(page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        let sql = &session.sql;
        sql.has_error_for_test() && sql.preview_for_test() == Some((SqlMode::Run, &query_output))
    }));

    set_sql(cx, "SELECT pg_sleep(5)");
    page.update_in(cx, |page, window, cx| {
        page.execute_postgres_sql(SqlMode::Run, window, cx);
        assert!(page.postgres.running_sql());
        page.open_postgres_probe(window, cx);
    });
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| {
        matches!(page.postgres.notice, Some(Notice::Failed(driver::ProbeError::Cancelled)))
            && page.postgres.session.as_ref().unwrap().sql.preview_for_test() == Some((SqlMode::Run, &query_output))
    }));

    set_sql(cx, selected);
    click(cx, "postgres-explain");
    assert!(page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        let sql = &session.sql;
        sql.preview_for_test().is_some_and(|(mode, preview)| mode == SqlMode::Explain && preview.columns == ["QUERY PLAN"] && !preview.rows.is_empty())
            && !sql.has_error_for_test()
    }));
    click(cx, "postgres-disconnect");
    assert!(page.read_with(cx, |page, _| !page.postgres.connected()));
}

#[gpui::test]
fn postgres_workspace_inspects_and_compares_live_structure(cx: &mut gpui::TestAppContext) {
    let (Ok(address), Some(ca_path), Ok(table), Ok(view), Ok(target)) = (
        std::env::var("DATAFLECT_TEST_NATIVE_POSTGRES"),
        std::env::var_os("DATAFLECT_TEST_NATIVE_POSTGRES_CA"),
        std::env::var("DATAFLECT_TEST_NATIVE_POSTGRES_STRUCTURE_RELATION"),
        std::env::var("DATAFLECT_TEST_NATIVE_POSTGRES_STRUCTURE_VIEW"),
        std::env::var("DATAFLECT_TEST_NATIVE_POSTGRES_STRUCTURE_PARENT"),
    ) else {
        crate::test_sshd::skip_missing("native-postgres-structure-fixture");
        return;
    };
    let relation = |address: &str, kind: &str| {
        let (schema, name) = address.split_once('.').unwrap();
        driver::RemoteRelation { schema: schema.into(), name: name.into(), kind: kind.into() }
    };
    let table = relation(&table, "table");
    let view = relation(&view, "view");
    let endpoint = Endpoint::parse(&address).unwrap();
    let ca = read_ca(Path::new(&ca_path)).unwrap();
    let password = std::env::var("DATAFLECT_TEST_NATIVE_POSTGRES_PASSWORD").unwrap_or_default();
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| page.connect_postgres(endpoint, Some(ca), None, password, window, cx));
    cx.run_until_parked();
    page.update_in(cx, |page, window, cx| page.open_postgres_relation(table.clone(), window, cx));
    cx.run_until_parked();
    let click = |cx: &mut gpui::VisualTestContext, key: &'static str| {
        let bounds = cx.debug_bounds(key).unwrap_or_else(|| panic!("{key} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    click(cx, "postgres-structure-view");
    assert!(cx.debug_bounds("postgres-structure").is_some());
    page.read_with(cx, |page, _| {
        let snapshot = page.postgres.session.as_ref().unwrap().data.structure.snapshot.as_ref().unwrap();
        assert!(snapshot.is_complete());
        assert_eq!(snapshot.relation, table);
        let pk = snapshot.columns.iter().filter(|column| column.primary_key != 0).map(|column| (column.name.as_str(), column.primary_key)).collect::<Vec<_>>();
        assert_eq!(pk, [("tenant_id", 1), ("line_id", 2)]);
        assert!(snapshot.columns.iter().any(|column| column.name == "total" && column.generated));
        assert!(
            snapshot.constraints.iter().any(|constraint| constraint.name == "order_lines_order_fk" && constraint.definition.text.contains("ON UPDATE CASCADE"))
        );
        assert!(
            snapshot
                .indexes
                .iter()
                .any(|index| index.name == "order_lines_sku_search" && index.predicate.as_ref().is_some_and(|text| text.text.contains("note IS NOT NULL")))
        );
    });

    click(cx, "postgres-compare-structure");
    let name = target.split_once('.').unwrap().1;
    page.update_in(cx, |page, _, cx| {
        page.postgres.picker.as_ref().unwrap().picker.update(cx, |picker, cx| picker.set_query(name.into(), cx));
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(cx.debug_bounds("postgres-structure-comparison").is_some());
    assert!(page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().data.structure.comparison.as_ref().unwrap().difference_count() > 0));
    click(cx, "postgres-back-to-structure");

    page.update_in(cx, |page, window, cx| {
        let filter = page.postgres.session.as_ref().unwrap().catalog_filter();
        filter.update(cx, |field, cx| field.set_text(&view.name, cx));
        window.focus(&filter.focus_handle(cx));
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    let definition = page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        assert_eq!(session.data.selected.as_ref(), Some(&view));
        assert!(session.structure_active());
        assert!(session.data.preview.is_none());
        let snapshot = session.data.structure.snapshot.as_ref().unwrap();
        assert_eq!(snapshot.relation, view);
        snapshot.definition.as_ref().unwrap().text.clone()
    });
    assert!(definition.trim_start().starts_with("SELECT"));
    click(cx, "postgres-copy-definition");
    assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()), Some(definition));
    click(cx, "postgres-data-view");
    assert!(page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        session.data_active() && session.data.preview.as_ref().is_some_and(|preview| !preview.rows.is_empty())
    }));
}

#[gpui::test]
fn native_mysql_workspace_reviews_and_applies_live_row_edits(cx: &mut gpui::TestAppContext) {
    let (Ok(address), Some(ca_path), Ok(target), Ok(empty)) = (
        std::env::var("DATAFLECT_TEST_NATIVE_MYSQL"),
        std::env::var_os("DATAFLECT_TEST_NATIVE_MYSQL_CA"),
        std::env::var("DATAFLECT_TEST_NATIVE_MYSQL_WRITE_RELATION"),
        std::env::var("DATAFLECT_TEST_NATIVE_MYSQL_WRITE_EMPTY_RELATION"),
    ) else {
        crate::test_sshd::skip_missing("native-mysql-write-fixture");
        return;
    };
    assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some(), "use a disposable state directory for this test");
    let table = |qualified: &str| {
        let (schema, name) = qualified.split_once('.').unwrap();
        driver::RemoteRelation { schema: schema.into(), name: name.into(), kind: "table".into() }
    };
    let relation = table(&target);
    let endpoint = Endpoint::parse_for(Engine::Mysql, &address).unwrap();
    let ca = read_ca(Path::new(&ca_path)).unwrap();
    let password = std::env::var("DATAFLECT_TEST_NATIVE_MYSQL_PASSWORD").unwrap();
    assert_eq!(
        driver::check_row_edits(endpoint.clone(), password.clone(), Some(&ca), driver::WriteEnvironment::Development, &relation, &QueryCancellation::default()),
        Ok(true)
    );
    let development = Profile::new("Temporary MySQL reviewed-edit fixture", endpoint.clone(), Some(ca.clone()), Environment::Development).unwrap();
    let production = Profile::new("Temporary MySQL read-only fixture", endpoint.clone(), Some(ca.clone()), Environment::Production).unwrap();
    let store = profiles::Store::open_default().unwrap();
    store.save(&development).unwrap();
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
    let keys = |cx: &mut gpui::VisualTestContext, keys: &str| {
        cx.simulate_keystrokes(keys);
        cx.run_until_parked();
    };
    let open = |cx: &mut gpui::VisualTestContext, table: driver::RemoteRelation| {
        page.update_in(cx, |page, window, cx| page.open_postgres_relation(table, window, cx));
        cx.run_until_parked();
    };
    for profile in [production, development.clone()] {
        let production = profile.environment == Environment::Production;
        page.update_in(cx, |page, window, cx| page.connect_postgres(endpoint.clone(), Some(ca.clone()), Some(profile), password.clone(), window, cx));
        cx.run_until_parked();
        open(cx, relation.clone());
        assert_eq!(cx.debug_bounds("postgres-edit-data").is_none(), production);
    }

    click(cx, "postgres-edit-data");
    page.read_with(cx, |page, _| {
        assert!(
            page.postgres.picker.is_none() && page.postgres.editing_armed(),
            "table eligibility did not enable staging directly: {:?}",
            page.postgres.notice.as_ref().map(Notice::label)
        );
    });
    click(cx, "postgres-edit-cell");
    keys(cx, "enter");
    keys(cx, "l a b e l enter");
    keys(cx, "u p d a t e d");
    click(cx, "postgres-stage-cell");
    click(cx, "postgres-delete-row");
    keys(cx, "enter");
    click(cx, "postgres-insert-row");
    click(cx, "postgres-stage-insert");
    click(cx, "postgres-review-edit");
    assert!(page.read_with(cx, |page, _| {
        let edit = &page.postgres.session.as_ref().unwrap().data.edit;
        edit.reviewed.as_ref().is_some_and(|review| review.count() == 3) && edit.drafts.len() == 3
    }));
    let query_rows = |table: &driver::RemoteRelation| {
        let preview = driver::open_object(endpoint.clone(), password.clone(), Some(&ca), table, &QueryCancellation::default()).unwrap();
        preview.rows.iter().map(|row| row[..3].to_vec()).collect::<Vec<_>>()
    };
    let expected_row =
        |id: &str, label: &str, note: &str| [id, label, note].into_iter().map(|value| Cell::Text { value: value.into(), complete: true }).collect::<Vec<_>>();
    assert_eq!(query_rows(&relation), [expected_row("1", "first", "one"), expected_row("2", "second", "two"), expected_row("3", "third", "three")]);
    click(cx, "postgres-apply-edit");
    assert!(page.read_with(cx, |page, _| matches!(page.postgres.notice, Some(Notice::EditApplied)) && !page.postgres.navigation_blocked()));
    assert_eq!(
        query_rows(&relation),
        [expected_row("1", "updated", "one"), expected_row("3", "third", "three"), expected_row("4", "default label", "default note")]
    );

    let empty = table(&empty);
    open(cx, empty.clone());
    assert!(page.read_with(cx, |page, _| !page.postgres.editing_armed()));
    click(cx, "postgres-edit-data");
    click(cx, "postgres-insert-row");
    click(cx, "postgres-stage-insert");
    click(cx, "postgres-review-edit");
    click(cx, "postgres-apply-edit");
    assert_eq!(query_rows(&empty), [expected_row("1", "default label", "default note")]);

    if let Ok(trigger) = std::env::var("DATAFLECT_TEST_NATIVE_MYSQL_WRITE_TRIGGER_RELATION") {
        open(cx, table(&trigger));
        click(cx, "postgres-edit-data");
        assert!(page.read_with(cx, |page, _| {
            matches!(page.postgres.notice, Some(Notice::MysqlEditTableUnsupported)) && page.postgres.picker.is_none() && !page.postgres.editing_armed()
        }));
    }
    if let Ok(keyless) = std::env::var("DATAFLECT_TEST_NATIVE_MYSQL_WRITE_NOPK_RELATION") {
        let keyless = table(&keyless);
        open(cx, keyless.clone());
        click(cx, "postgres-edit-data");
        assert!(page.read_with(cx, |page, _| { page.postgres.editing_armed() && !page.postgres.session.as_ref().unwrap().data.edit.has_verified_primary_key }));
        click(cx, "postgres-edit-cell");
        click(cx, "postgres-delete-row");
        assert!(page.read_with(cx, |page, _| page.postgres.picker.is_none()));
        click(cx, "postgres-insert-row");
        click(cx, "postgres-stage-insert");
        click(cx, "postgres-review-edit");
        click(cx, "postgres-apply-edit");
        assert!(page.read_with(cx, |page, _| {
            let session = page.postgres.session.as_ref().unwrap();
            matches!(page.postgres.notice, Some(Notice::EditApplied)) && session.data.preview.as_ref().unwrap().rows.len() == 2
        }));
    }
    store.remove(&development).unwrap();
}

#[gpui::test]
fn postgres_workspace_reviews_and_applies_live_cell_edits(cx: &mut gpui::TestAppContext) {
    let (Ok(address), Some(ca_path), Ok(target)) = (
        std::env::var("DATAFLECT_TEST_NATIVE_POSTGRES"),
        std::env::var_os("DATAFLECT_TEST_NATIVE_POSTGRES_CA"),
        std::env::var("DATAFLECT_TEST_NATIVE_POSTGRES_EDIT_RELATION"),
    ) else {
        crate::test_sshd::skip_missing("native-postgres-edit-fixture");
        return;
    };
    assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some(), "use a disposable state directory for this test");
    let (schema, table) = target.split_once('.').expect("schema and table in the temporary fixture");
    let relation = driver::RemoteRelation { schema: schema.into(), name: table.into(), kind: "table".into() };
    let endpoint = Endpoint::parse(&address).expect("valid fixture address");
    let ca = read_ca(Path::new(&ca_path)).expect("valid fixture CA");
    let password = std::env::var("DATAFLECT_TEST_NATIVE_POSTGRES_PASSWORD").unwrap_or_default();
    let production = Profile::new("Temporary read-only fixture", endpoint.clone(), Some(ca.clone()), Environment::Production).unwrap();
    let development = Profile::new("Temporary reviewed-edit fixture", endpoint.clone(), Some(ca.clone()), Environment::Development).unwrap();
    let store = profiles::Store::open_default().unwrap();
    store.save(&development).unwrap();
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    let open_relation = |cx: &mut gpui::VisualTestContext, relation: &driver::RemoteRelation| {
        page.update_in(cx, |page, window, cx| page.open_postgres_relation(relation.clone(), window, cx));
        cx.run_until_parked();
    };
    let connect = |cx: &mut gpui::VisualTestContext, profile: Profile| {
        page.update_in(cx, |page, window, cx| {
            page.connect_postgres(endpoint.clone(), Some(ca.clone()), Some(profile), password.clone(), window, cx);
        });
        cx.run_until_parked();
        open_relation(cx, &relation);
    };
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let keys = |cx: &mut gpui::VisualTestContext, keys: &str| {
        cx.simulate_keystrokes(keys);
        cx.run_until_parked();
    };
    cx.run_until_parked();
    assert!(cx.debug_bounds("database-saved-connection-0").is_some());
    connect(cx, production);
    page.update_in(cx, |page, window, cx| page.begin_postgres_edit(window, cx));
    assert!(!page.read_with(cx, |page, _| page.postgres.editing_armed() || page.postgres.picker.is_some()));
    connect(cx, development.clone());
    assert!(!page.read_with(cx, |page, _| page.postgres.editing_armed()));
    click(cx, "postgres-edit-data");
    assert!(page.read_with(cx, |page, _| page.postgres.editing_armed()));

    click(cx, "postgres-edit-cell");
    keys(cx, "enter");
    keys(cx, "down enter");
    keys(cx, "u p d a t e d");
    click(cx, "postgres-stage-cell");
    click(cx, "postgres-edit-cell");
    keys(cx, "down enter");
    keys(cx, "down enter");
    click(cx, "postgres-stage-null");
    page.update_in(cx, |page, window, _| {
        window.focus(&page.toolbar_focus[ToolbarAction::ExportRemote as usize]);
    });
    keys(cx, "enter");
    assert!(page.read_with(cx, |page, _| { page.postgres.picker.is_none() && page.postgres.session.as_ref().unwrap().data.edit.drafts.len() == 2 }));
    click(cx, "postgres-review-edit");
    assert!(page.read_with(cx, |page, _| {
        let edit = &page.postgres.session.as_ref().unwrap().data.edit;
        edit.drafts.len() == 2 && edit.reviewed.as_ref().is_some_and(|review| review.count() == 2)
    }));
    click(cx, "postgres-new-sql");
    assert!(page.read_with(cx, |page, _| page.postgres.navigation_blocked() && page.postgres.session.as_ref().unwrap().sql_active()));
    page.update_in(cx, |page, window, cx| page.disconnect_postgres(window, cx));
    click(cx, "postgres-document-2");
    assert!(page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().data.edit.reviewed.is_some()));

    let original = driver::open_object(endpoint.clone(), password.clone(), Some(&ca), &relation, &QueryCancellation::default()).unwrap();
    let cell = |value: &str| Cell::Text { value: value.into(), complete: true };
    assert_eq!(original.rows, [vec![cell("1"), cell("first")], vec![cell("2"), cell("second")]]);
    click(cx, "postgres-apply-edit");
    assert!(page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        !session.data.edit.has_pending()
            && matches!(page.postgres.notice, Some(Notice::EditApplied))
            && session.data.preview.as_ref().unwrap().rows == [vec![cell("1"), cell("updated")], vec![cell("2"), Cell::Null]]
    }));
    if let (Ok(mixed), Ok(empty)) =
        (std::env::var("DATAFLECT_TEST_NATIVE_POSTGRES_INSERT_DELETE_RELATION"), std::env::var("DATAFLECT_TEST_NATIVE_POSTGRES_EMPTY_RELATION"))
    {
        let parse_table = |value: &str| {
            let (schema, name) = value.split_once('.').expect("fixture has an exact table name");
            driver::RemoteRelation { schema: schema.into(), name: name.into(), kind: "table".into() }
        };
        let mixed = parse_table(&mixed);
        open_relation(cx, &mixed);
        click(cx, "postgres-delete-row");
        keys(cx, "down enter");
        click(cx, "postgres-edit-cell");
        keys(cx, "enter");
        keys(cx, "down enter");
        keys(cx, "u p d a t e d");
        click(cx, "postgres-stage-cell");
        click(cx, "postgres-insert-row");
        click(cx, "postgres-insert-column");
        keys(cx, "n o t e enter");
        click(cx, "postgres-stage-null");
        click(cx, "postgres-stage-insert");
        click(cx, "postgres-review-edit");
        let reviewed = page.read_with(cx, |page, _| {
            let review = page.postgres.session.as_ref().unwrap().data.edit.reviewed.as_ref().expect("mixed batch is reviewed");
            (0..review.count()).map(|index| review.statement(index).unwrap().1.split_whitespace().next().unwrap().to_owned()).collect::<Vec<_>>()
        });
        assert_eq!(reviewed, ["DELETE", "UPDATE", "INSERT"]);
        let original = driver::open_object(endpoint.clone(), password.clone(), Some(&ca), &mixed, &QueryCancellation::default()).unwrap();
        assert_eq!(original.rows[0], [cell("1"), cell("first"), cell("one")]);
        assert_eq!(original.rows[1], [cell("2"), cell("second"), cell("two")]);

        click(cx, "postgres-apply-edit");
        assert!(page.read_with(cx, |page, _| {
            let session = page.postgres.session.as_ref().unwrap();
            !session.data.edit.has_pending()
                && matches!(page.postgres.notice, Some(Notice::EditApplied))
                && session.data.preview.as_ref().unwrap().rows
                    == [
                        vec![cell("1"), cell("updated"), cell("one")],
                        vec![cell("3"), cell("third"), cell("three")],
                        vec![cell("4"), cell("default label"), Cell::Null],
                    ]
        }));

        open_relation(cx, &parse_table(&empty));
        assert!(page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().data.preview.as_ref().unwrap().rows.is_empty()));
        click(cx, "postgres-insert-row");
        click(cx, "postgres-stage-insert");
        click(cx, "postgres-review-edit");
        click(cx, "postgres-apply-edit");
        assert!(page.read_with(cx, |page, _| {
            let session = page.postgres.session.as_ref().unwrap();
            matches!(page.postgres.notice, Some(Notice::EditApplied))
                && session.data.preview.as_ref().unwrap().rows == [vec![cell("1"), cell("default label"), cell("default note")]]
        }));

        click(cx, "postgres-insert-row");
        click(cx, "postgres-stage-insert");
        click(cx, "postgres-review-edit");
        page.update_in(cx, |page, _, cx| {
            let session = page.postgres.session.as_mut().unwrap();
            assert!(session.data.edit.reviewed.is_some());
            session.data.edit.armed = false;
            session.data.edit.outcome_unknown = true;
            session.data.edit.unknown_preview = session.data.preview.clone();
            cx.notify();
        });
        cx.run_until_parked();
        click(cx, "postgres-reload-after-edit");
        assert!(page.read_with(cx, |page, _| {
            let session = page.postgres.session.as_ref().unwrap();
            session.data.edit.outcome_unknown
                && session.data.edit.unknown_reloaded
                && session.data.edit.reviewed.is_some()
                && session.data.edit.unknown_preview.as_ref() == session.data.preview.as_ref()
                && page.postgres.navigation_blocked()
        }));
        click(cx, "postgres-clear-reconciled-edits");
        assert!(page.read_with(cx, |page, _| !page.postgres.navigation_blocked() && !page.postgres.editing_armed()));
    } else {
        crate::test_sshd::skip_missing("native-postgres-mixed-fixture");
    }
    store.remove(&development).unwrap();
}

#[gpui::test]
fn native_sql_completion_is_dismissed_on_blur_and_uses_the_new_connection(cx: &mut gpui::TestAppContext) {
    const DRAFT: &str = r#"SELECT "OrderAlias"."Gross.Tail" FROM "Sales Region"."Order""Detail" AS "OrderAlias""#;
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |_, window, _| window.activate_window());
    cx.run_until_parked();
    assert!(cx.update(|window, _| window.is_window_active()));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    let open_session = |cx: &mut gpui::VisualTestContext, database: &str, column: &str| {
        let identity = page.update_in(cx, |page, window, cx| {
            let endpoint = Endpoint::parse(&format!("reader@127.0.0.1 {database}")).unwrap();
            let relation = driver::RemoteRelation { schema: "Sales Region".into(), name: "Order\"Detail".into(), kind: "table".into() };
            let catalog = driver::RemoteCatalog { relations: vec![relation.clone()], more: false, timescale: Vec::new() };
            let mut session = workspace::Session::new(endpoint, None, String::new(), catalog, None, window, cx);
            let matcher = PostgresCompletion::new(
                &[PostgresCompletionRelation { schema: relation.schema, name: relation.name, columns: vec![column.into()], unqualified_visible: false }],
                false,
            );
            session.set_completion(Arc::new(matcher), cx);
            let identity = session.connection_id();
            page.postgres.session = Some(session);
            page.open_remote_saved_query(DRAFT, window, cx);
            identity
        });
        cx.run_until_parked();
        let tail = &DRAFT[DRAFT.find("Tail").unwrap()..];
        cx.simulate_keystrokes(&format!("end {}", "left ".repeat(tail.chars().count()).trim_end()));
        cx.run_until_parked();
        identity
    };
    let show_popup = |cx: &mut gpui::VisualTestContext| {
        cx.simulate_keystrokes("ctrl-space");
        cx.run_until_parked();
        cx.debug_bounds("code-completion-item-0").expect("native completion is visible")
    };
    // Programmatic focus changes can coalesce between simulated frames. Each
    // focus transition below must reach GPUI's rendered focus path.
    let paint = |cx: &mut gpui::VisualTestContext| {
        cx.update(|window, cx| window.draw(cx).clear());
        // Focus listeners run after drawing and can invalidate the child view.
        cx.run_until_parked();
        cx.update(|window, cx| window.draw(cx).clear());
    };
    let popup_candidates = |cx: &mut gpui::VisualTestContext| {
        page.read_with(cx, |page, cx| page.postgres.session.as_ref().unwrap().sql.field.read(cx).completion_count_for_test())
    };
    let popup_accepts_tab = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.is_action_available(&crate::input::FieldCompleteTab, cx));

    let source = open_session(cx, "source_catalog", "Gross.Source");
    show_popup(cx);
    assert_eq!(popup_candidates(cx), 1);
    assert!(popup_accepts_tab(cx));
    page.update_in(cx, |page, window, cx| {
        let session = page.postgres.session.as_ref().unwrap();
        window.focus(&session.catalog_filter().focus_handle(cx));
        cx.notify();
    });
    cx.run_until_parked();
    paint(cx);
    assert_eq!(popup_candidates(cx), 0, "blur must discard the native completion state");
    page.update_in(cx, |page, window, cx| {
        window.focus(&page.postgres.session.as_ref().unwrap().sql.field.focus_handle(cx));
        cx.notify();
    });
    cx.run_until_parked();
    paint(cx);
    assert_eq!(popup_candidates(cx), 0, "focus return must keep completion dismissed");
    assert!(!popup_accepts_tab(cx));

    show_popup(cx);
    cx.deactivate_window();
    assert!(!cx.update(|window, _| window.is_window_active()));
    paint(cx);
    assert_eq!(popup_candidates(cx), 0, "window deactivation must discard the native completion state");
    workbench.update_in(cx, |_, window, _| window.activate_window());
    cx.run_until_parked();
    paint(cx);
    assert_eq!(popup_candidates(cx), 0, "window reactivation must keep completion dismissed");
    assert!(!popup_accepts_tab(cx));

    show_popup(cx);
    page.update_in(cx, |page, window, cx| page.disconnect_postgres(window, cx));
    cx.run_until_parked();
    paint(cx);
    assert!(page.read_with(cx, |page, _| page.postgres.session.is_none()));
    assert!(!popup_accepts_tab(cx));

    assert_ne!(open_session(cx, "target_catalog", "Gross.Target"), source);
    assert_eq!(popup_candidates(cx), 0);
    assert!(!popup_accepts_tab(cx));
    let candidate = show_popup(cx);
    assert_eq!(popup_candidates(cx), 1, "only the active connection's candidate is available");
    cx.simulate_click(candidate.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    assert!(
        page.read_with(cx, |page, cx| { page.postgres.session.as_ref().unwrap().sql.field.read(cx).text() == DRAFT.replace("Gross.Tail", "Gross.Target") })
    );
}

#[gpui::test]
fn native_postgres_checks_selected_sql_without_running_it(cx: &mut gpui::TestAppContext) {
    use super::super::sql_check::tests::{check_selection, click};
    let Ok(address) = std::env::var("DATAFLECT_TEST_NATIVE_PG_RECOVERY_SOURCE") else {
        crate::test_sshd::skip_missing("native-database-preview-fixture");
        return;
    };
    let _english = crate::i18n::LangGuard::set("en");
    assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some());
    let fixture = |name| std::env::var(format!("DATAFLECT_TEST_NATIVE_PG_RECOVERY_{name}")).unwrap();
    let endpoint = Endpoint::parse_for(Engine::Postgres, &address).unwrap();
    let ca = read_ca(Path::new(&fixture("CA"))).unwrap();
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(850.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("missing database manager"),
    });
    page.update_in(cx, |page, window, cx| page.connect_postgres(endpoint, Some(ca), None, fixture("SOURCE_PASSWORD"), window, cx));
    cx.run_until_parked();
    click(cx, "postgres-new-sql");
    let field = page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().sql.field.clone());
    field.update(cx, |field, cx| field.set_text_at_end("SELECT 7", cx));
    cx.run_until_parked();
    click(cx, "postgres-run");
    check_selection(&page, &field, "postgres-check-sql", cx);
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        assert_eq!(session.history.entries(), ["SELECT 7"]);
        assert_eq!(session.sql.preview_for_test().unwrap().1.rows, [vec![Cell::Text { value: "7".into(), complete: true }]]);
    });
}

/// Pinned before jump hosts existed: saved queries of a connection without a profile keep these scopes.
#[test]
fn endpoint_scope_keys_keep_their_digests() {
    let direct = Endpoint::from_parts(Engine::Postgres, "reader", "db.example", 5432, "sales").unwrap();
    assert_eq!(endpoint_scope_key(&direct, None), "endpoint/73c6281318e3e9a5c4e59b699d6aa8234e663634164038c7fd9feed8a419bfeb");
    let routed = direct.clone().with_ssh_bastion(Some("edge")).unwrap();
    assert_eq!(endpoint_scope_key(&routed, Some("CA")), "endpoint/d456dba9779b7d26d6fb084ab999211348fc7ef9ffa18452dded63f166585680");
    let structured = Endpoint::from_parts(Engine::Mysql, "a b", "db.example", 3306, "shop").unwrap().with_ssh_bastion(Some("edge")).unwrap();
    assert_eq!(endpoint_scope_key(&structured, None), "endpoint/a96873b4b25e3ba6745d59763104115a37f4e32fd74f9ef0b1259e60020ad53b");
}

#[test]
fn jump_hosts_change_the_endpoint_scope_key_in_order() {
    let routed = Endpoint::from_parts(Engine::Postgres, "reader", "db.example", 5432, "sales").unwrap().with_ssh_bastion(Some("edge")).unwrap();
    let chain = |names: &[&str]| routed.clone().with_ssh_jumps(&names.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>()).unwrap();
    let one = endpoint_scope_key(&chain(&["a", "b"]), None);
    assert_ne!(one, endpoint_scope_key(&routed, None));
    assert_ne!(one, endpoint_scope_key(&chain(&["b", "a"]), None));
    assert_ne!(one, endpoint_scope_key(&chain(&["a"]), None));
    assert_eq!(one, endpoint_scope_key(&chain(&["a", "b"]), None));
}
