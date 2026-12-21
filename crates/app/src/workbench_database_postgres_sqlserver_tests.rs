use super::*;
use gpui::VisualTestContext;

#[gpui::test]
#[ignore = "requires a disposable SQL Server fixture or the isolated test companion"]
fn sqlserver_desktop_connects_and_browses_read_only(cx: &mut gpui::TestAppContext) {
    let fixture = |name| std::env::var(format!("DATAFLECT_TEST_NATIVE_SQLSERVER_{name}")).expect("disposable SQL Server fixture variable");
    for name in ["DATAFLECT_STATE_DIR", "DATAFLECT_CONFIG_DIR"] {
        assert!(std::env::var_os(name).is_some_and(|path| PathBuf::from(path).is_absolute()), "fixture requires an isolated absolute {name}");
    }
    let port = fixture("PORT").parse::<u16>().expect("fixture port");
    assert_ne!(port, 0);
    let address = format!("dataflect_reader@127.0.0.1:{port} dataflect_fixture");
    let endpoint = Endpoint::parse_for(Engine::SqlServer, &address).expect("fixture endpoint");
    let _english = crate::i18n::LangGuard::set("en");
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(900.), px(780.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });

    let click = |cx: &mut VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let choose = |cx: &mut VisualTestContext, value: &str| {
        cx.simulate_input(value);
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    };
    let exports = tempfile::tempdir().expect("disposable SQL Server export folder");
    let select_export_path = |cx: &mut VisualTestContext, filename: &str| {
        assert!(cx.did_prompt_for_new_path(), "export did not request a destination");
        let path = exports.path().join(filename);
        cx.simulate_new_path_selection(|_| Some(path.clone()));
        cx.run_until_parked();
        path
    };
    let save_export = |cx: &mut VisualTestContext, format: &str, filename: &str| {
        choose(cx, format);
        select_export_path(cx, filename)
    };
    let choices = |cx: &mut VisualTestContext| {
        page.update_in(cx, |page, window, cx| {
            let picker = page.a11y_picker().expect("picker");
            picker.read(cx).a11y_view(30, window).rows.into_iter().map(|(label, _)| label).collect::<Vec<_>>()
        })
    };

    page.update_in(cx, |page, window, cx| page.prompt_postgres_address(Engine::SqlServer, window, cx));
    cx.run_until_parked();
    choose(cx, &address);
    assert_eq!(choices(cx), ["Use system trust store", "Choose a PEM CA certificate…"]);
    choose(cx, "Choose a PEM CA certificate");
    cx.simulate_path_selection(Some(vec![fixture("CA").into()]));
    cx.run_until_parked();
    choose(cx, &fixture("PASSWORD"));
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().expect("SQL Server TLS connection");
        assert_eq!(session.endpoint, endpoint);
        assert!(session.catalog.relations.iter().any(|item| item.schema == "fixture" && item.name == "events"));
        assert!(!session.catalog.relations.iter().any(|item| item.schema == "dbo" && item.name == "ungranted"));
        assert!(!page.can_back_up_server());
        assert!(!page.can_restore_server());
    });

    click(cx, "database-open-object");
    choose(cx, "fixture.events");
    let assert_page = |cx: &mut VisualTestContext, page_number, first, length, more_rows, label: &str| {
        assert!(cx.debug_bounds("postgres-grid").is_some());
        page.read_with(cx, |page, _| {
            let session = page.postgres.session.as_ref().expect("SQL Server session");
            assert!(session.data_active());
            assert!(session.data.selected.as_ref().is_some_and(|item| item.schema == "fixture" && item.name == "events"));
            assert_eq!(session.data.browse.request.page, page_number);
            let preview = session.data.preview.as_ref().expect("SQL Server row preview");
            assert_eq!(preview.columns, ["id", "label", "score"]);
            assert_eq!(preview.rows.len(), length);
            assert_eq!(preview.more_rows, more_rows);
            assert_eq!(preview.rows[0][0], Cell::Text { value: first, complete: true });
            assert_eq!(preview.rows[0][1], Cell::Text { value: label.into(), complete: true });
        });
    };
    assert_page(cx, 0, "1".into(), 50, true, "çağrı");
    click(cx, "postgres-page-next");
    assert_page(cx, 1, "51".into(), 11, false, "event");
    click(cx, "postgres-data-actions");
    assert_eq!(choices(cx), ["Export…", "Compare data…"]);
    choose(cx, "Export");
    let table = save_export(cx, "CSV", "events.csv");
    let csv = std::fs::read_to_string(table).expect("published SQL Server table CSV");
    assert_eq!(csv.lines().next(), Some("id,label,score"));
    assert_eq!(csv.lines().count(), 62, "export from page 2 includes the header and all rows");
    assert!(csv.lines().any(|row| row.starts_with("1,çağrı,")));
    assert!(csv.lines().any(|row| row.starts_with("61,event,")));
    assert_page(cx, 1, "51".into(), 11, false, "event");
    click(cx, "postgres-page-previous");
    assert_page(cx, 0, "1".into(), 50, true, "çağrı");

    click(cx, "postgres-structure-view");
    assert!(cx.debug_bounds("postgres-structure").is_some());
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().expect("SQL Server session");
        assert!(session.structure_active());
        let snapshot = session.data.structure.snapshot.as_ref().expect("SQL Server table structure");
        assert_eq!(Some(&snapshot.relation), session.data.selected.as_ref());
        assert_eq!(
            snapshot.columns.iter().map(|column| (column.name.as_str(), column.data_type.as_str(), column.primary_key, column.nullable)).collect::<Vec<_>>(),
            [("id", "int", 1, false), ("label", "nvarchar(64)", 0, false), ("score", "decimal(18,4)", 0, false),]
        );
    });
    let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    for label in ["id · int · Primary key 1 · NOT NULL", "label · nvarchar(64) · NOT NULL", "score · decimal(18,4) · NOT NULL"] {
        assert!(tree.nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Label && node.label() == Some(label)), "visible structure row: {label}");
    }
    for selector in ["database-compare-schemas", "postgres-apply-migration"] {
        assert!(cx.debug_bounds(selector).is_none(), "{selector} must be absent in the SQL Server structure view");
    }
    click(cx, "postgres-data-view");
    assert_page(cx, 0, "1".into(), 50, true, "çağrı");

    cx.simulate_resize(gpui::size(px(1280.), px(1320.)));
    cx.run_until_parked();
    click(cx, "database-open-object");
    choose(cx, "fixture.er_focal");
    click(cx, "postgres-structure-view");
    click(cx, "postgres-er-diagram");
    assert!(cx.debug_bounds("database-er-diagram").is_some());
    page.read_with(cx, |page, _| {
        let structure = &page.postgres.session.as_ref().expect("SQL Server session").data.structure;
        assert_eq!(structure.snapshot.as_ref().expect("focal structure").relation.name, "er_focal");
        let graph = structure.visible_diagram().expect("visible SQL Server ER diagram");
        assert!(graph.limited());
        assert_eq!(graph.edges().len(), 3, "only three verified incident relationships are visible");
        let edge = |name: &str| graph.edges().iter().find(|edge| edge.name.as_deref() == Some(name)).expect("expected SQL Server relationship");
        let parent = edge("fk_er_focal_parent");
        assert_eq!((parent.from.schema.as_str(), parent.from.name.as_str()), ("fixture", "er_focal"));
        assert_eq!((parent.to.schema.as_str(), parent.to.name.as_str()), ("er.links", "parent]table"));
        assert_eq!(parent.columns, [("parent_tenant".into(), Some("tenant_id".into())), ("parent_id".into(), Some("id".into()))]);
        assert_eq!(parent.on_update, "CASCADE");
        let child = edge("fk_er_child_focal");
        assert_eq!((child.from.schema.as_str(), child.from.name.as_str()), ("er.links", "child_table"));
        assert_eq!(child.to, parent.from);
        assert_eq!(child.columns, [("focal_tenant".into(), Some("tenant_id".into())), ("focal_id".into(), Some("id".into()))]);
        assert_eq!(child.on_delete, "CASCADE");
        let previous = edge("fk_er_focal_self");
        assert_eq!(previous.from, previous.to);
        assert_eq!(previous.columns, [("previous_tenant".into(), Some("tenant_id".into())), ("previous_id".into(), Some("id".into()))]);
    });
    let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    assert!(tree.nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Group && node.label() == Some("ER diagram")));
    for label in [
        r#"Outbound foreign key · "fk_er_focal_parent" · "fixture"."er_focal" → "er.links"."parent]table""#,
        r#"Inbound foreign key · "fk_er_child_focal" · "er.links"."child_table" → "fixture"."er_focal""#,
        r#"Self-reference · "fk_er_focal_self" · "fixture"."er_focal" → "fixture"."er_focal""#,
        r#""parent_tenant" → "tenant_id""#,
    ] {
        assert!(
            tree.nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Label && node.label() == Some(label)),
            "missing accessible relationship {label}; visible labels: {:?}",
            tree.nodes.iter().filter_map(|(_, node)| node.label()).collect::<Vec<_>>()
        );
    }
    assert!(tree.nodes.iter().all(|(_, node)| node.label().is_none_or(|label| {
        !label.starts_with("Compare structure")
            && !label.starts_with("Apply migration")
            && (!(label.contains("foreign key ·") || label.starts_with("Self-reference ·"))
                || ["private_parent", "private_child", "partial_parent"].iter().all(|hidden| !label.contains(*hidden)))
    })));
    page.update_in(cx, |page, window, _| page.postgres.session.as_ref().unwrap().data.structure.focus_diagram_action(window));
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| {
        let structure = &page.postgres.session.as_ref().unwrap().data.structure;
        structure.visible_diagram().is_none() && structure.snapshot.as_ref().is_some_and(|snapshot| snapshot.relation.name == "er_focal")
    }));
    let structure_tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    assert!(!structure_tree.nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Group && node.label() == Some("ER diagram")));

    click(cx, "database-open-object");
    choose(cx, "fixture.compare_source");
    click(cx, "postgres-structure-view");
    let source = page.read_with(cx, |page, _| {
        let data = &page.postgres.session.as_ref().unwrap().data;
        assert_eq!(data.selected.as_ref().unwrap().name, "compare_source");
        data.structure.snapshot.as_ref().expect("source column metadata").clone()
    });
    let assert_source_retained = |cx: &mut VisualTestContext| {
        page.read_with(cx, |page, _| {
            let session = page.postgres.session.as_ref().unwrap();
            assert!(session.structure_active());
            assert_eq!(session.data.selected.as_ref(), Some(&source.relation));
            assert_eq!(session.data.structure.snapshot.as_ref(), Some(&source));
            assert!(session.data.structure.comparison.is_none());
        });
        let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
        assert!(!tree.nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Group && node.label() == Some("Structure comparison")));
    };
    let source_tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    assert!(source_tree.nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Button && node.label() == Some("Compare columns…")));
    click(cx, "postgres-compare-structure");
    let targets = choices(cx);
    assert!(targets.iter().any(|target| target == "fixture.compare_target"));
    assert!(!targets.iter().any(|target| matches!(target.as_str(), "fixture.compare_source" | "fixture.public_events")));
    choose(cx, "fixture.compare_target");
    assert!(cx.debug_bounds("postgres-structure-comparison").is_some());
    page.read_with(cx, |page, _| {
        let data = &page.postgres.session.as_ref().unwrap().data;
        assert_eq!(data.selected.as_ref(), Some(&source.relation));
        assert_eq!(data.structure.comparison.as_ref().expect("SQL Server column comparison").difference_count(), 3);
    });
    let comparison_tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    assert!(comparison_tree.nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Status && node.label() == Some("3 differences")));
    for label in ["Column · amount · Changed", "Column · old_value · Only in source", "Column · new_value · Only in target"] {
        assert!(
            comparison_tree.nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Heading && node.label() == Some(label)),
            "column difference: {label}"
        );
    }
    for label in [
        "Compares column order, types, nullability, primary-key positions, identity and generated flags, and expressions.",
        "Source · fixture.compare_source",
        "Target · fixture.compare_target",
        "Source · 2. int\nNOT NULL",
        "Target · 2. bigint\nNULL",
    ] {
        assert!(
            comparison_tree.nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Label && node.label() == Some(label)),
            "column comparison label: {label}"
        );
    }
    assert!(cx.debug_bounds("database-compare-schemas").is_none());
    assert!(cx.debug_bounds("postgres-apply-migration").is_none());
    click(cx, "postgres-back-to-structure");
    assert_source_retained(cx);
    click(cx, "postgres-compare-structure");
    choose(cx, "fixture.column_scope");
    assert_source_retained(cx);
    assert!(page.read_with(cx, |page, _| {
        page.postgres.notice.as_ref().is_some_and(|notice| notice.label() == "Column comparison requires complete column metadata for both tables.")
    }));
    click(cx, "postgres-compare-structure");
    if choices(cx).iter().any(|target| target == "fixture.compare_denied") {
        choose(cx, "fixture.compare_denied");
        assert_source_retained(cx);
        assert!(page.read_with(cx, |page, _| page.postgres.notice.as_ref().is_some_and(Notice::is_error)));
    } else {
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
    }

    cx.simulate_resize(gpui::size(px(900.), px(780.)));
    cx.run_until_parked();

    assert!(cx.debug_bounds("postgres-edit-data").is_none());
    click(cx, "postgres-document-1");
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().expect("SQL Server session");
        assert!(session.sql_active());
        // The list is capped at a dozen entries, in name order: the fixture database holds more tables than that, so the prefix
        // names the table and not only its schema.
        let input = "SELECT * FROM fixture.ev";
        let suggestions = session.completion.suggestions(input, input.len(), true);
        assert!(
            suggestions.iter().any(|item| item.insertion == "[fixture].[events]"),
            "the completion catalog offers {:?}",
            suggestions.iter().map(|item| item.insertion.as_str()).collect::<Vec<_>>()
        );
        for projection in ["SELECT la", "SELECT TOP 1 la", "SELECT TOP (1) la"] {
            let input = format!("{projection} FROM [fixture].[events]");
            let suggestions = session.completion.suggestions(&input, projection.len(), true);
            assert!(suggestions.iter().any(|item| item.insertion == "[label]" && &input[item.start..item.end] == "la"));
        }
        let projection = "SELECT TOP (1) e.la";
        let input = format!("{projection} FROM [fixture].[events] AS e");
        let suggestions = session.completion.suggestions(&input, projection.len(), true);
        assert!(suggestions.iter().any(|item| item.insertion == "[label]" && &input[item.start..item.end] == "la"));
    });
    assert!(cx.debug_bounds("postgres-explain").is_some());
    for selector in ["postgres-run-script", "postgres-sql-write-review"] {
        assert!(cx.debug_bounds(selector).is_none(), "{selector} must be absent for SQL Server");
    }
    let set_sql = |cx: &mut VisualTestContext, statement: &str| {
        page.update_in(cx, |page, window, cx| {
            let field = &page.postgres.session.as_ref().unwrap().sql.field;
            field.update(cx, |field, cx| field.set_text(statement, cx));
            window.focus(&field.focus_handle(cx));
        });
        cx.run_until_parked();
    };
    for (draft, keyword, expected) in [
        ("SELECT id FROM fixture.events ORDER BY id of", "OFFSET", "SELECT id FROM fixture.events ORDER BY id OFFSET "),
        ("SELECT id FROM fixture.events ORDER BY id OFFSET {{skip}} ROWS fe", "FETCH", "SELECT id FROM fixture.events ORDER BY id OFFSET {{skip}} ROWS FETCH "),
    ] {
        set_sql(cx, draft);
        cx.simulate_keystrokes("end ctrl-space");
        cx.run_until_parked();
        assert!(cx.debug_bounds("code-completion-item-0").is_some(), "SQL Server {keyword} completion is painted");
        let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
        let (option_id, _) = tree
            .nodes
            .iter()
            .find(|(_, node)| node.role() == accesskit::Role::ListBoxOption && node.label() == Some(keyword) && node.is_selected() == Some(true))
            .expect("selected SQL Server keyword exposed to assistive technology");
        let (_, field) = tree.nodes.iter().find(|(id, _)| *id == tree.focus).expect("SQL editor retains focus");
        assert_eq!(field.active_descendant(), Some(*option_id));
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
        page.read_with(cx, |page, cx| {
            let field = page.postgres.session.as_ref().unwrap().sql.field.read(cx);
            assert_eq!(field.text(), expected);
        });
        let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
        assert!(tree.nodes.iter().all(|(_, node)| node.role() != accesskit::Role::ListBox || node.label() != Some("SQL suggestions")));
    }
    let enter_parameters = |cx: &mut VisualTestContext, [kind, integer, floor, label]: [&'static str; 4]| {
        click(cx, kind);
        click(cx, integer);
        click(cx, floor);
        cx.simulate_input("1");
        click(cx, label);
        cx.simulate_input("çağ%");
        cx.run_until_parked();
    };
    let statement = "SELECT TOP (1) e.[id], e.[label] FROM [fixture].[events] AS e WHERE (e.[id] >= {{floor}} AND e.[label] LIKE {{label}}) OR (e.[id] = 0 AND e.[label] LIKE {{label}}) ORDER BY e.[id];";
    set_sql(cx, statement);
    let original_tab = page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().sql.tab_id);
    let name = "Events by floor and label";
    click(cx, "database-saved-queries");
    choose(cx, "Save SQL draft");
    choose(cx, name);
    assert!(page.read_with(cx, |page, _| page.saved_query_notice == Some(t("Saved SQL query."))));

    set_sql(cx, "SELECT [id] FROM [fixture].[events] WHERE [id] = 61;");
    click(cx, "database-saved-queries");
    choose(cx, "Open saved query");
    choose(cx, name);
    page.update_in(cx, |page, window, cx| {
        let session = page.postgres.session.as_ref().expect("SQL Server session");
        assert!(session.sql_active());
        assert_ne!(session.sql.tab_id, original_tab);
        assert_eq!(session.sql.field.read(cx).text(), statement);
        assert!(session.sql.field.focus_handle(cx).is_focused(window));
        assert!(session.sql.preview_for_test().is_none());
        assert!(session.history.entries().is_empty());
    });
    assert!(cx.debug_bounds("postgres-sql-parameters").is_none(), "reopening a saved draft must not run it");
    click(cx, "postgres-run");
    assert!(cx.debug_bounds("postgres-sql-parameters").is_some());
    assert!(page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().sql.preview_for_test().is_none()));
    enter_parameters(
        cx,
        ["postgres-sql-parameter-kind-0", "postgres-sql-parameter-kind-0-integer", "postgres-sql-parameter-value-0", "postgres-sql-parameter-value-1"],
    );
    click(cx, "postgres-sql-parameters-run");
    assert!(cx.debug_bounds("postgres-sql-grid").is_some());
    let result = page.read_with(cx, |page, _| {
        let (mode, preview) = page.postgres.session.as_ref().unwrap().sql.preview_for_test().expect("SQL Server SELECT preview");
        assert_eq!(mode, SqlMode::Run);
        assert_eq!(preview.columns, ["id", "label"]);
        let cell = |value: &str| Cell::Text { value: value.into(), complete: true };
        assert_eq!(preview.rows, [vec![cell("1"), cell("çağrı")]]);
        preview.clone()
    });
    set_sql(cx, "UPDATE [fixture].[events] SET [label] = N'unexpected' WHERE [id] = 99999;");
    click(cx, "postgres-run");
    assert!(cx.debug_bounds("postgres-sql-error").is_some());
    let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    assert!(tree.nodes.iter().any(|(_, node)| {
        node.role() == accesskit::Role::Status
            && node.label() == Some("Use one SELECT from a schema-qualified table. Combine WHERE conditions with AND or OR, and use parentheses to group them.")
    }));
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        assert_eq!(session.sql.preview_for_test(), Some((SqlMode::Run, &result)));
        assert_eq!(session.history.entries(), [statement]);
        assert_eq!(session.sql.query_for_export().unwrap().1, ["floor", "label"]);
    });

    let save_bound_export = |cx: &mut VisualTestContext, filename: &str| {
        click(cx, "postgres-export");
        choose(cx, "JSON Lines");
        assert!(!cx.did_prompt_for_new_path(), "parameter review happens before choosing the export file");
        assert!(cx.debug_bounds("export-sql-parameters").is_some());
        enter_parameters(
            cx,
            ["export-sql-parameter-kind-0", "export-sql-parameter-kind-0-integer", "export-sql-parameter-value-0", "export-sql-parameter-value-1"],
        );
        click(cx, "export-sql-parameters-run");
        select_export_path(cx, filename)
    };
    let query = save_bound_export(cx, "query.jsonl");
    let jsonl = std::fs::read_to_string(query).expect("published SQL Server query JSON Lines");
    let rows = jsonl.lines().map(|line| serde_json::from_str::<serde_json::Value>(line).expect("query JSON Lines row")).collect::<Vec<_>>();
    assert_eq!(rows, [serde_json::json!({"id": 1, "label": "çağrı"})]);
    if std::env::var("DATAFLECT_TEST_NATIVE_SQLSERVER_INCOMPLETE_EXPORT").as_deref() == Ok("1") {
        let incomplete = save_bound_export(cx, "incomplete.jsonl");
        assert!(!incomplete.exists(), "a missing stream footer cannot publish even a complete-looking record");
        assert!(page.read_with(cx, |page, _| page.postgres.notice.as_ref().is_some_and(Notice::is_error)));
        assert_eq!(std::fs::read_dir(exports.path()).unwrap().count(), 2, "the temporary export was removed");
    }
    let scope = page.read_with(cx, |page, _| page.postgres.saved_query_owner().expect("saved query owner").scope().expect("SQL Server query scope"));
    let saved = saved_queries_store::Store::open_default().unwrap().list(&scope).unwrap();
    assert_eq!(saved.iter().map(|saved| (saved.name.as_str(), saved.sql.as_str())).collect::<Vec<_>>(), [(name, statement)]);

    if let Some(fixture) = std::env::var_os("DATAFLECT_TEST_NATIVE_SQLSERVER_CANCEL_FIXTURE").map(PathBuf::from) {
        use super::super::super::tests::wait_for_off_thread_sql;

        let slow = "SELECT [id] FROM [fixture].[events] WHERE [id] = 17;";
        let replacement = "SELECT [id] FROM [fixture].[events] WHERE [id] = 21;";
        let status = |cx: &mut VisualTestContext, label| {
            let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
            assert!(
                tree.nodes.iter().any(|(id, node)| {
                    node.role() == accesskit::Role::Status && node.label() == Some(label) && node.live() == Some(accesskit::Live::Polite) && *id != tree.focus
                }),
                "missing accessible SQL status {label}"
            );
        };
        set_sql(cx, slow);
        page.update(cx, |page, _| page.run_sql_off_executor_for_test = true);
        cx.executor().allow_parking();
        click(cx, "postgres-run");
        wait_for_off_thread_sql(cx, |_| fixture.join("slow-query-started").is_file());
        status(cx, "Running query…");
        assert!(page.read_with(cx, |page, _| page.postgres.running_sql()));
        page.read_with(cx, |page, _| {
            let session = page.postgres.session.as_ref().unwrap();
            assert_eq!(session.sql.preview_for_test(), Some((SqlMode::Run, &result)));
            assert_eq!(session.history.entries(), [statement]);
        });
        let editor = cx.debug_bounds("postgres-sql-editor").expect("SQL editor");
        let cancel = cx.debug_bounds("postgres-cancel-probe").expect("in-editor Cancel query control");
        assert!(editor.contains(&cancel.center()));
        click(cx, "postgres-cancel-probe");
        wait_for_off_thread_sql(cx, |cx| !page.read_with(cx, |page, _| page.postgres.running()));
        cx.executor().forbid_parking();
        page.update(cx, |page, _| page.run_sql_off_executor_for_test = false);

        assert!(fixture.join("slow-query-returned").is_file(), "the cancelled child must send a successful late reply");
        status(cx, "Query cancelled.");
        assert!(cx.debug_bounds("postgres-sql-grid").is_some());
        page.read_with(cx, |page, _| {
            let session = page.postgres.session.as_ref().unwrap();
            assert_eq!(session.sql.preview_for_test(), Some((SqlMode::Run, &result)));
            assert_eq!(session.history.entries(), [statement]);
            assert_eq!(session.sql.query_for_export().unwrap().1, ["floor", "label"]);
        });
        set_sql(cx, replacement);
        click(cx, "postgres-run");
        page.read_with(cx, |page, _| {
            let session = page.postgres.session.as_ref().unwrap();
            let (mode, preview) = session.sql.preview_for_test().expect("replacement query result");
            assert_eq!(mode, SqlMode::Run);
            assert_eq!(preview.columns, ["id"]);
            assert_eq!(preview.rows, [vec![Cell::Text { value: "21".into(), complete: true }]]);
            assert_eq!(session.history.entries(), [replacement, statement]);
            assert!(page.postgres.notice.is_none());
        });
    }

    set_sql(cx, "SELECT id FROM fixture.temporal_predicates WHERE calendar_day = '2024-02-29' AND observed_at >= {{instant}} ORDER BY id;");
    click(cx, "postgres-run");
    assert!(cx.debug_bounds("postgres-sql-parameters").is_some());
    click(cx, "postgres-sql-parameter-value-0");
    cx.simulate_input("2024-02-29T12:34:56.1234568");
    cx.run_until_parked();
    click(cx, "postgres-sql-parameters-run");
    page.read_with(cx, |page, _| {
        let sql = &page.postgres.session.as_ref().unwrap().sql;
        let (mode, preview) = sql.preview_for_test().expect("SQL Server temporal filter result");
        assert_eq!(mode, SqlMode::Run);
        assert_eq!(preview.columns, ["id"]);
        assert_eq!(preview.rows, [vec![Cell::Text { value: "3".into(), complete: true }]]);
        assert_eq!(sql.query_for_export().unwrap().1, ["instant"]);
    });
    click(cx, "postgres-export");
    choose(cx, "JSON Lines");
    assert!(cx.debug_bounds("export-sql-parameters").is_some());
    click(cx, "export-sql-parameter-value-0");
    cx.simulate_input("2024-02-29T12:34:56.1234568");
    cx.run_until_parked();
    click(cx, "export-sql-parameters-run");
    let path = select_export_path(cx, "temporal.jsonl");
    let contents = std::fs::read_to_string(path).expect("published SQL Server temporal query");
    let rows = contents.lines().map(|row| serde_json::from_str::<serde_json::Value>(row).unwrap()).collect::<Vec<_>>();
    assert_eq!(rows, [serde_json::json!({"id": 3})]);

    let enter_membership = |cx: &mut VisualTestContext, [kind, integer, value, null]: [&'static str; 4]| {
        click(cx, kind);
        click(cx, integer);
        click(cx, value);
        cx.simulate_input("-7");
        cx.run_until_parked();
        click(cx, null);
    };
    set_sql(cx, "SELECT id FROM fixture.predicates WHERE amount IN ({{wanted}}, 0, {{unknown}}) ORDER BY id;");
    click(cx, "postgres-run");
    assert!(cx.debug_bounds("postgres-sql-parameters").is_some());
    enter_membership(
        cx,
        ["postgres-sql-parameter-kind-0", "postgres-sql-parameter-kind-0-integer", "postgres-sql-parameter-value-0", "postgres-sql-parameter-null-1"],
    );
    click(cx, "postgres-sql-parameters-run");
    page.read_with(cx, |page, _| {
        let sql = &page.postgres.session.as_ref().unwrap().sql;
        let (mode, preview) = sql.preview_for_test().expect("SQL Server membership result");
        assert_eq!(mode, SqlMode::Run);
        assert_eq!(preview.columns, ["id"]);
        let cell = |value: &str| Cell::Text { value: value.into(), complete: true };
        assert_eq!(preview.rows, [vec![cell("2")], vec![cell("3")]]);
        assert_eq!(sql.query_for_export().unwrap().1, ["wanted", "unknown"]);
    });
    click(cx, "postgres-export");
    choose(cx, "CSV");
    assert!(cx.debug_bounds("export-sql-parameters").is_some());
    enter_membership(cx, ["export-sql-parameter-kind-0", "export-sql-parameter-kind-0-integer", "export-sql-parameter-value-0", "export-sql-parameter-null-1"]);
    click(cx, "export-sql-parameters-run");
    let path = select_export_path(cx, "membership.csv");
    let contents = std::fs::read_to_string(path).expect("published SQL Server membership query");
    assert_eq!(contents.lines().collect::<Vec<_>>(), ["id", "2", "3"]);

    let enter_count_parameter = |cx: &mut VisualTestContext, [kind, integer, value]: [&'static str; 3]| {
        click(cx, kind);
        click(cx, integer);
        click(cx, value);
        cx.simulate_input("-7");
        cx.run_until_parked();
    };
    set_sql(cx, "SELECT COUNT(*) AS total, COUNT(DISTINCT p.label) AS labels FROM fixture.predicates AS p WHERE p.amount IN ({{entry}}, 2, NULL);");
    click(cx, "postgres-run");
    assert!(cx.debug_bounds("postgres-sql-parameters").is_some());
    enter_count_parameter(cx, ["postgres-sql-parameter-kind-0", "postgres-sql-parameter-kind-0-integer", "postgres-sql-parameter-value-0"]);
    click(cx, "postgres-sql-parameters-run");
    page.read_with(cx, |page, _| {
        let sql = &page.postgres.session.as_ref().unwrap().sql;
        let (mode, preview) = sql.preview_for_test().expect("SQL Server count result");
        assert_eq!(mode, SqlMode::Run);
        assert_eq!(preview.columns, ["total", "labels"]);
        let cell = |value: &str| Cell::Text { value: value.into(), complete: true };
        assert_eq!(preview.rows, [vec![cell("2"), cell("1")]]);
        assert_eq!(sql.query_for_export().unwrap().1, ["entry"]);
    });
    click(cx, "postgres-export");
    choose(cx, "JSON Lines");
    assert!(cx.debug_bounds("export-sql-parameters").is_some());
    enter_count_parameter(cx, ["export-sql-parameter-kind-0", "export-sql-parameter-kind-0-integer", "export-sql-parameter-value-0"]);
    click(cx, "export-sql-parameters-run");
    let path = select_export_path(cx, "counts.jsonl");
    let contents = std::fs::read_to_string(path).expect("published SQL Server count query");
    let rows = contents.lines().map(|row| serde_json::from_str::<serde_json::Value>(row).unwrap()).collect::<Vec<_>>();
    assert_eq!(rows, [serde_json::json!({"total": 2, "labels": 1})]);

    set_sql(
        cx,
        "SELECT TOP (3) p.amount, COUNT(*) AS total, COUNT_BIG(DISTINCT p.label) AS named FROM fixture.parameter_rows AS p WHERE p.amount >= {{entry}} OR p.amount IS NULL GROUP BY p.amount ORDER BY total DESC;",
    );
    click(cx, "postgres-run");
    enter_count_parameter(cx, ["postgres-sql-parameter-kind-0", "postgres-sql-parameter-kind-0-integer", "postgres-sql-parameter-value-0"]);
    click(cx, "postgres-sql-parameters-run");
    page.read_with(cx, |page, _| {
        let sql = &page.postgres.session.as_ref().unwrap().sql;
        let (mode, preview) = sql.preview_for_test().expect("SQL Server grouped count result");
        assert_eq!(mode, SqlMode::Run);
        assert_eq!(preview.columns, ["amount", "total", "named"]);
        let cell = |value: &str| Cell::Text { value: value.into(), complete: true };
        assert_eq!(preview.rows, [vec![cell("-7"), cell("3"), cell("2")], vec![Cell::Null, cell("1"), cell("0")], vec![cell("0"), cell("1"), cell("1")]]);
        assert_eq!(sql.query_for_export().unwrap().1, ["entry"]);
    });
    click(cx, "postgres-export");
    choose(cx, "JSON Lines");
    enter_count_parameter(cx, ["export-sql-parameter-kind-0", "export-sql-parameter-kind-0-integer", "export-sql-parameter-value-0"]);
    click(cx, "export-sql-parameters-run");
    let path = select_export_path(cx, "grouped-counts.jsonl");
    let contents = std::fs::read_to_string(path).expect("published SQL Server grouped count query");
    let rows = contents.lines().map(|row| serde_json::from_str::<serde_json::Value>(row).unwrap()).collect::<Vec<_>>();
    assert_eq!(
        rows,
        [
            serde_json::json!({"amount": -7, "total": 3, "named": 2}),
            serde_json::json!({"amount": null, "total": 1, "named": 0}),
            serde_json::json!({"amount": 0, "total": 1, "named": 1}),
        ]
    );

    let paged_range = "SELECT id FROM fixture.predicates WHERE amount NOT BETWEEN {{lower}} AND {{upper}} ORDER BY id DESC OFFSET {{skip}} ROWS FETCH NEXT {{take}} ROWS ONLY;";
    let enter_range_page = |cx: &mut VisualTestContext, null: &'static str, integers: [(&'static str, &'static str); 3], skip: &str| {
        click(cx, null);
        for (((kind, value), input), index) in integers.into_iter().zip(["2", skip, "1"]).zip(1..=3) {
            click(cx, kind);
            cx.simulate_keystrokes("down enter");
            cx.run_until_parked();
            click(cx, value);
            cx.simulate_input(input);
            if index == 2 {
                let position = cx.debug_bounds(value).expect("offset field is painted").center();
                cx.simulate_event(gpui::ScrollWheelEvent { position, delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-120.))), ..Default::default() });
            }
            cx.run_until_parked();
        }
    };
    let assert_range_preview = |cx: &mut VisualTestContext| {
        page.read_with(cx, |page, _| {
            let session = page.postgres.session.as_ref().unwrap();
            let (mode, preview) = session.sql.preview_for_test().expect("SQL Server paged range result");
            assert_eq!(mode, SqlMode::Run);
            assert_eq!(preview.columns, ["id"]);
            assert_eq!(preview.rows, [vec![Cell::Text { value: "4".into(), complete: true }]]);
            assert!(!preview.more_rows);
            let (sql, names, _) = session.sql.query_for_export().unwrap();
            assert_eq!(sql, paged_range);
            assert_eq!(names, ["lower", "upper", "skip", "take"]);
            assert_eq!(session.history.entries().first().map(String::as_str), Some(paged_range));
        });
    };
    set_sql(cx, paged_range);
    click(cx, "postgres-run");
    assert!(cx.debug_bounds("postgres-sql-parameters").is_some());
    enter_range_page(
        cx,
        "postgres-sql-parameter-null-0",
        [
            ("postgres-sql-parameter-kind-1", "postgres-sql-parameter-value-1"),
            ("postgres-sql-parameter-kind-2", "postgres-sql-parameter-value-2"),
            ("postgres-sql-parameter-kind-3", "postgres-sql-parameter-value-3"),
        ],
        "1",
    );
    click(cx, "postgres-sql-parameters-run");
    assert_range_preview(cx);
    click(cx, "postgres-export");
    choose(cx, "CSV");
    assert!(cx.debug_bounds("export-sql-parameters").is_some());
    assert!(!cx.did_prompt_for_new_path(), "bound export requires fresh values before choosing a file");
    enter_range_page(
        cx,
        "export-sql-parameter-null-0",
        [
            ("export-sql-parameter-kind-1", "export-sql-parameter-value-1"),
            ("export-sql-parameter-kind-2", "export-sql-parameter-value-2"),
            ("export-sql-parameter-kind-3", "export-sql-parameter-value-3"),
        ],
        "0",
    );
    click(cx, "export-sql-parameters-run");
    let path = select_export_path(cx, "paged-range.csv");
    let contents = std::fs::read_to_string(path).expect("published SQL Server paged range query");
    assert_eq!(contents.lines().collect::<Vec<_>>(), ["id", "5"]);
    assert_range_preview(cx);

    set_sql(cx, "SELECT id FROM fixture.events WHERE id = {{plan_id}};");
    click(cx, "postgres-explain");
    assert!(cx.debug_bounds("postgres-sql-parameters").is_some());
    click(cx, "postgres-sql-parameter-kind-0");
    click(cx, "postgres-sql-parameter-kind-0-integer");
    click(cx, "postgres-sql-parameter-value-0");
    cx.simulate_input("1");
    cx.run_until_parked();
    click(cx, "postgres-sql-parameters-run");
    let operator = page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        let (mode, preview) = session.sql.preview_for_test().expect("SQL Server estimated plan");
        assert_eq!(mode, SqlMode::Explain);
        assert_eq!(preview.columns, ["Node", "Parent", "Physical operator", "Logical operator", "Estimated rows", "Estimated subtree cost"]);
        assert_eq!(session.history.entries().first().map(String::as_str), Some(paged_range));
        assert!(session.sql.query_for_export().is_none());
        match preview.rows.first().and_then(|row| row.get(2)) {
            Some(Cell::Text { value, complete: true }) if !value.is_empty() => value.clone(),
            _ => panic!("SQL Server explain did not return a physical operator"),
        }
    });
    assert!(cx.debug_bounds("database-plan-tree").is_some(), "Explain paints a dedicated SQL Server operator outline");
    let snapshot = |cx: &mut VisualTestContext| workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    let tree = snapshot(cx);
    assert!(
        !tree.nodes.iter().any(|(_, node)| { node.role() == accesskit::Role::Cell && node.label().is_some_and(|label| label.starts_with("id: ")) }),
        "Explain replaces the previous data rows"
    );
    assert!(
        tree.nodes.iter().any(|(_, node)| node.role() == accesskit::Role::TreeItem && node.label().is_some_and(|label| label.contains(&operator))),
        "the estimated physical operator is exposed to assistive technology"
    );
    if std::env::var_os("DATAFLECT_TEST_NATIVE_SQLSERVER_CANCEL_FIXTURE").is_some() {
        for width in [900., 660.] {
            cx.simulate_resize(gpui::size(px(width), px(780.)));
            cx.run_until_parked();
            let outline = cx.debug_bounds("database-plan-tree").expect("the operator outline remains painted");
            let labels = ["database-plan-label-0", "database-plan-label-4", "database-plan-label-2", "database-plan-label-9"]
                .map(|selector| cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted at {width}px")));
            let [root, child, grandchild, sibling] = labels.map(|bounds| bounds.origin.x);
            assert!(root < child && child < grandchild && child == sibling, "operator indentation reflects the tree at {width}px");
            assert!(
                labels.iter().all(|bounds| bounds.origin.x >= outline.origin.x
                    && bounds.size.width > px(0.)
                    && bounds.origin.x + bounds.size.width <= outline.origin.x + outline.size.width),
                "operator labels stay within the outline at {width}px"
            );
            let row_bounds = ["database-plan-step-0", "database-plan-step-4", "database-plan-step-2", "database-plan-step-9"]
                .map(|selector| cx.debug_bounds(selector).expect("plan operator row"));
            assert!(
                row_bounds.iter().all(|row| row.origin.x == row_bounds[0].origin.x
                    && row.size.width == row_bounds[0].size.width
                    && row.size.width >= outline.size.width - px(4.)),
                "each row fills the outline and keeps its estimates aligned at {width}px"
            );
            let tree = snapshot(cx);
            for (operator, rows, cost) in
                [("Nested Loops", "41.875", "0.75"), ("Filter", "21.375", "0.31"), ("Clustered Index Seek", "5.25", "0.125"), ("Table Scan", "17.125", "0.20")]
            {
                assert!(
                    tree.nodes.iter().any(|(_, node)| {
                        node.role() == accesskit::Role::TreeItem
                            && node.label().is_some_and(|label| label.contains(operator))
                            && [rows, cost]
                                .into_iter()
                                .all(|value| [node.label(), node.description(), node.value()].into_iter().flatten().any(|text| text.contains(value)))
                    }),
                    "{operator} and both estimates are exposed at {width}px"
                );
            }
        }
        cx.simulate_resize(gpui::size(px(900.), px(780.)));
        cx.run_until_parked();
    }

    click(cx, "postgres-probe");
    assert!(!choices(cx).iter().any(|label| label.starts_with("Back up ") || label.starts_with("Restore ")));
}

#[cfg(unix)]
#[gpui::test]
#[ignore = "requires the isolated SQL Server write test companion"]
fn sqlserver_reviewed_cell_edit_requires_confirmation(cx: &mut gpui::TestAppContext) {
    let fixture = PathBuf::from(std::env::var_os("DATAFLECT_TEST_SQLSERVER_REVIEWED_CELL").expect("isolated SQL Server edit fixture"));
    assert_eq!(std::env::var_os("DATAFLECT_STATE_DIR").map(PathBuf::from), Some(fixture.join("state")));
    let endpoint = Endpoint::parse_for(Engine::SqlServer, "dataflect_writer@127.0.0.1:11433 dataflect_fixture").unwrap();
    let certificate = read_ca(&fixture.join("ca.pem")).unwrap();
    let profile = Profile::new("SQL Server edit fixture", endpoint, Some(certificate), Environment::Staging).unwrap();
    let policy = policy::Policy::read_paths(&fixture.join("policy.json"), None);
    let relation = driver::RemoteRelation { schema: "fixture".into(), name: "editable".into(), kind: "table".into() };
    let case = if fixture.join("text-mode").is_file() {
        SqlServerEditCase::Text
    } else if fixture.join("decimal-mode").is_file() {
        SqlServerEditCase::Decimal
    } else if fixture.join("batch-mode").is_file() {
        SqlServerEditCase::Batch
    } else {
        SqlServerEditCase::Integer
    };
    run_sqlserver_edit_workflow(cx, profile, "synthetic-fixture-password".into(), relation, case, SqlServerEditEvidence::Mock { directory: &fixture, policy });
}

#[cfg(unix)]
#[gpui::test]
#[ignore = "requires the disposable live SQL Server 2022 server and protected machine policy namespace"]
fn sqlserver_desktop_applies_live_reviewed_cell_edit(cx: &mut gpui::TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Fixture {
        port: u16,
        password: String,
        ca: PathBuf,
        #[serde(default)]
        text: bool,
        #[serde(default)]
        decimal: bool,
        #[serde(default)]
        batch: bool,
    }

    let file = PathBuf::from(std::env::var_os("DATAFLECT_TEST_SQLSERVER_LIVE_EDIT_FIXTURE").expect("private SQL Server desktop fixture file"));
    assert!(file.is_absolute());
    assert!(std::env::var_os("DATAFLECT_TEST_AUDIT_WRITE_CONTROL").is_none());
    let metadata = std::fs::symlink_metadata(&file).expect("SQL Server desktop fixture metadata");
    assert!(metadata.is_file() && metadata.permissions().mode() & 0o777 == 0o600 && metadata.len() <= 4096);
    let directory = file.parent().expect("SQL Server desktop fixture directory");
    assert_eq!(std::env::var_os("DATAFLECT_STATE_DIR").map(PathBuf::from), Some(directory.join("state")));
    assert_eq!(std::env::var_os("DATAFLECT_CONFIG_DIR").map(PathBuf::from), Some(directory.join("config")));
    let file = std::fs::read(file).expect("read private SQL Server desktop fixture");
    let fixture: Fixture = serde_json::from_slice(&file).expect("decode private SQL Server desktop fixture");
    assert!(fixture.port > 0 && fixture.ca.is_absolute());
    let endpoint = Endpoint::parse_for(Engine::SqlServer, &format!("dataflect_writer@127.0.0.1:{} dataflect_fixture", fixture.port)).unwrap();
    let certificate = read_ca(&fixture.ca).expect("read disposable SQL Server fixture CA");
    let profile = Profile::new("Live SQL Server edit fixture", endpoint, Some(certificate), Environment::Staging).unwrap();
    assert!(
        policy::Policy::read().allows_sqlserver_row_write(&profile.endpoint, profile.environment),
        "protected machine policy did not authorize the fixture"
    );
    let (name, case) = match (fixture.text, fixture.decimal, fixture.batch) {
        (false, false, false) => ("desktop_editable", SqlServerEditCase::Integer),
        (true, false, false) => ("desktop_text_editable", SqlServerEditCase::Text),
        (false, true, false) => ("desktop_decimal_editable", SqlServerEditCase::Decimal),
        (false, false, true) => ("desktop_batch_editable", SqlServerEditCase::Batch),
        _ => panic!("the desktop fixture must select one edit case"),
    };
    let relation = driver::RemoteRelation { schema: "fixture".into(), name: name.into(), kind: "table".into() };
    run_sqlserver_edit_workflow(cx, profile, fixture.password, relation, case, SqlServerEditEvidence::Live);
}

#[cfg(unix)]
#[derive(Clone, Copy)]
enum SqlServerEditCase {
    Integer,
    Text,
    Decimal,
    Batch,
}

#[cfg(unix)]
const BATCH_TEXT: [&str; 3] = ["başlangıç ", "İzmir 🚀  ", "untouched"];
#[cfg(unix)]
const BATCH_AMOUNT: [&str; 3] = ["123456789012345678901234567890.12345678", "-123456789012345678901234567890.00000001", "20.00000000"];

#[cfg(unix)]
struct EditCaseFixture {
    column: &'static str,
    data_type: &'static str,
    before: &'static str,
    after: &'static str,
    neighbor: &'static str,
    required: Option<[&'static str; 4]>,
    invalid: Option<&'static str>,
}

#[cfg(unix)]
impl SqlServerEditCase {
    fn fixture(self) -> EditCaseFixture {
        match self {
            Self::Integer | Self::Batch => {
                EditCaseFixture { column: "quantity", data_type: "int", before: "10", after: "11", neighbor: "20", required: None, invalid: None }
            }
            Self::Text => EditCaseFixture {
                column: "caption",
                data_type: "nvarchar(12)",
                before: "başlangıç ",
                after: "İzmir 🚀  ",
                neighbor: "untouched",
                required: Some(["required_caption", "nvarchar(12)", "required", "neighbor"]),
                invalid: Some("12345678901🚀"),
            },
            Self::Decimal => EditCaseFixture {
                column: "amount",
                data_type: "decimal(38,8)",
                before: "123456789012345678901234567890.12345678",
                after: "-123456789012345678901234567890.00000001",
                neighbor: "20.00000000",
                required: Some(["required_amount", "numeric(9,2)", "10.00", "20.00"]),
                invalid: Some("-123456789012345678901234567890.000000010"),
            },
        }
    }
}

#[cfg(unix)]
enum SqlServerEditEvidence<'a> {
    Mock { directory: &'a Path, policy: policy::Policy },
    Live,
}

#[cfg(unix)]
fn run_sqlserver_edit_workflow(
    cx: &mut gpui::TestAppContext,
    profile: Profile,
    password: String,
    relation: driver::RemoteRelation,
    case: SqlServerEditCase,
    evidence: SqlServerEditEvidence<'_>,
) {
    let _english = crate::i18n::LangGuard::set("en");
    assert!(matches!(audit::transport::Config::read(), Ok(None)), "the isolated write fixture requires an unenrolled audit scope");
    let store = profiles::Store::open_default().unwrap();
    store.save(&profile).unwrap();
    let mock = match &evidence {
        SqlServerEditEvidence::Mock { directory, policy } => Some((*directory, policy)),
        SqlServerEditEvidence::Live => None,
    };
    let _policy_guard = mock.map(|(_, policy)| {
        assert!(policy.allows_sqlserver_row_write(&profile.endpoint, profile.environment));
        store.test_sqlserver_row_policy(policy.clone())
    });
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(900.), px(780.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| {
        page.connect_postgres(profile.endpoint.clone(), profile.ca.clone(), Some(profile.clone()), password.clone(), window, cx)
    });
    cx.run_until_parked();

    let click = |cx: &mut VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let keys = |cx: &mut VisualTestContext, keys: &str| {
        cx.simulate_keystrokes(keys);
        cx.run_until_parked();
    };
    let choose = |cx: &mut VisualTestContext, item: &str| {
        cx.simulate_input(item);
        cx.run_until_parked();
        keys(cx, "enter");
    };
    let preview_rows = |cx: &mut VisualTestContext| {
        page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().data.preview.as_ref().expect("editable SQL Server table").rows.clone())
    };
    let has_review = |cx: &mut VisualTestContext| page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().data.edit.reviewed.is_some());
    let read_rows = || {
        driver::open_object(profile.endpoint.clone(), password.clone(), profile.ca.as_deref(), &relation, &QueryCancellation::default())
            .expect("fresh read-only connection to the live SQL Server fixture")
            .rows
    };
    let operations = |directory: &Path| std::fs::read_to_string(directory.join("operations")).unwrap();

    click(cx, "database-open-object");
    choose(cx, &format!("{}.{}", relation.schema, relation.name));
    if let Some((_, policy)) = mock {
        page.update(cx, |page, cx| {
            page.postgres.policy = policy.clone();
            cx.notify();
        });
        cx.run_until_parked();
    }
    let initial = preview_rows(cx);
    let cell = |value: &str| Cell::Text { value: value.into(), complete: true };
    let EditCaseFixture { column, before, after, neighbor, required, invalid, .. } = case.fixture();
    let is_batch = matches!(case, SqlServerEditCase::Batch);
    let rowversion_index = if is_batch { 5 } else { 2 + usize::from(required.is_some()) };
    let editable_columns = if is_batch {
        vec!["quantity", "caption", "amount", "protected_quantity"]
    } else {
        std::iter::once(column).chain(required.map(|[name, ..]| name)).collect::<Vec<_>>()
    };
    assert_eq!(initial[0][0..2], [cell("1"), cell(before)]);
    assert!(matches!(&initial[0][rowversion_index], Cell::Blob { length: 8, prefix } if prefix.len() == 8));
    if mock.is_none() {
        assert_eq!(read_rows(), initial);
        assert_eq!(initial.len(), 2);
        assert_eq!(initial[1][0..2], [cell("2"), cell(neighbor)]);
    }
    assert!(audit::recent().unwrap().is_empty());

    click(cx, "postgres-edit-data");
    assert!(page.read_with(cx, |page, _| page.postgres.editing_armed()));
    if let Some((directory, _)) = mock {
        assert!(operations(directory).lines().any(|op| op == "relation-structure"));
    }
    for selector in ["postgres-insert-row", "postgres-delete-row"] {
        assert!(cx.debug_bounds(selector).is_none(), "SQL Server unexpectedly offers {selector}");
    }
    click(cx, "postgres-edit-cell");
    keys(cx, "enter");
    let options_in_panel = |cx: &mut VisualTestContext| {
        assert!(page.read_with(cx, |page, _| page.a11y_picker().is_none()));
        let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
        let tree = snapshot.to_tree();
        let (_, panel) = tree.nodes.iter().find(|(_, node)| node.role() == accesskit::Role::ListBox).expect("native edit choices");
        panel
            .children()
            .iter()
            .filter_map(|id| tree.nodes.iter().find(|(node, _)| node == id).and_then(|(_, node)| node.label().map(str::to_owned)))
            .collect::<Vec<_>>()
    };
    let select_option = |cx: &mut VisualTestContext, value: &str| {
        let keys_for_label = value.chars().map(|ch| ch.to_string()).collect::<Vec<_>>().join(" ");
        keys(cx, &format!("{keys_for_label} enter"));
    };
    let options = options_in_panel(cx);
    assert_eq!(options.iter().map(String::as_str).collect::<Vec<_>>(), editable_columns, "only supported non-key columns can be edited");
    if let Some([name, ..]) = required {
        select_option(cx, name);
        assert!(cx.debug_bounds("postgres-stage-null").is_none(), "a required value cannot be replaced by NULL");
        click(cx, "postgres-cancel-edit-cell");
        click(cx, "postgres-edit-cell");
        keys(cx, "enter");
        select_option(cx, column);
        click(cx, "postgres-stage-null");
        assert!(cx.debug_bounds("postgres-review-edit").is_some(), "a nullable value can stage NULL");
        assert!(!has_review(cx));
        click(cx, "postgres-discard-edit");
        click(cx, "postgres-edit-cell");
        keys(cx, "enter");
        select_option(cx, column);
        keys(cx, if cfg!(target_os = "macos") { "cmd-a" } else { "ctrl-a" });
        cx.simulate_input(invalid.expect("width or scale rejection value"));
        cx.run_until_parked();
        click(cx, "postgres-stage-cell");
        assert!(cx.debug_bounds("postgres-stage-cell").is_some(), "a value outside width or scale cannot be staged");
    } else {
        select_option(cx, column);
        assert!(cx.debug_bounds("postgres-stage-null").is_none(), "SQL Server integer edits cannot set NULL");
    }
    keys(cx, if cfg!(target_os = "macos") { "cmd-a" } else { "ctrl-a" });
    cx.simulate_input(after);
    cx.run_until_parked();
    click(cx, "postgres-stage-cell");
    assert!(
        page.read_with(cx, |page, _| {
            let edit = &page.postgres.session.as_ref().unwrap().data.edit;
            matches!(&edit.drafts[..], [super::super::workspace::edit_ui::Draft::SqlServerUpdate { draft, .. }] if match case {
                SqlServerEditCase::Integer | SqlServerEditCase::Batch => draft.integer_values() == Some((10, 11)),
                SqlServerEditCase::Text => draft.text_values() == Some((Some(before), Some(after))),
                SqlServerEditCase::Decimal => draft.decimal_values() == Some((Some(before), Some(after))),
            })
        }),
        "the staged edit must match the entered value"
    );
    if is_batch {
        for (column, value) in [("caption", BATCH_TEXT[1]), ("amount", BATCH_AMOUNT[1])] {
            click(cx, "postgres-edit-cell");
            let rows = options_in_panel(cx);
            assert_eq!(rows, ["Row 1"], "staged SQL Server edits bind the row picker to a single row");
            keys(cx, "enter");
            let options = options_in_panel(cx);
            assert!(options.iter().all(|name| name != "quantity"), "staged columns cannot be selected twice");
            select_option(cx, column);
            keys(cx, if cfg!(target_os = "macos") { "cmd-a" } else { "ctrl-a" });
            cx.simulate_input(value);
            cx.run_until_parked();
            click(cx, "postgres-stage-cell");
        }
    }
    click(cx, "postgres-review-edit");
    assert!(has_review(cx), "review failed with {:?}", page.read_with(cx, |page, _| page.postgres.notice.as_ref().map(|notice| notice.label().to_owned())),);
    assert_eq!(preview_rows(cx), initial, "review leaves the loaded rows untouched");
    let reviewed_count = page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().data.edit.reviewed.as_ref().unwrap().count());
    assert_eq!(reviewed_count, if is_batch { 3 } else { 1 });
    if let Some((directory, _)) = mock {
        assert!(operations(directory).ends_with("native-sqlserver-row-review\n"));
        assert!(!directory.join("applied").exists(), "review must never dispatch Apply");
    } else {
        assert_eq!(read_rows(), initial, "review changed a live SQL Server row");
    }
    click(cx, "postgres-apply-edit");
    assert!(page.read_with(cx, |page, _| page.postgres.picker.is_none() && matches!(page.postgres.notice, Some(Notice::EditApplied))));
    let updated = preview_rows(cx);
    assert_eq!(updated[0][0..2], [cell("1"), cell(after)]);
    if is_batch {
        assert_eq!(updated[0][2..5], [cell(BATCH_TEXT[1]), cell(BATCH_AMOUNT[1]), cell("99")]);
    } else {
        assert_eq!(updated[0][2..rowversion_index], initial[0][2..rowversion_index]);
    }
    assert!(matches!(&updated[0][rowversion_index], Cell::Blob { length: 8, prefix } if prefix.len() == 8));
    assert_ne!(updated[0][rowversion_index], initial[0][rowversion_index], "refresh uses the new rowversion");
    assert_eq!(updated[1..], initial[1..], "other rows are unchanged");
    assert!(!has_review(cx));
    if let Some((directory, _)) = mock {
        assert!(directory.join("applied").is_file());
        assert_eq!(operations(directory).lines().filter(|op| *op == "native-sqlserver-row-apply").count(), 1);
    } else {
        assert_eq!(read_rows(), updated, "the refreshed grid must match a fresh database read");
    }
    let audit = audit::recent().expect("isolated durable audit journal");
    assert_eq!(audit.len(), 1, "review and cancelled confirmation must never create an audit attempt");
    assert_eq!(
        (audit[0].engine, audit[0].environment, audit[0].operation, audit[0].outcome),
        (Engine::SqlServer, Environment::Staging, audit::Operation::RowEdit, audit::Outcome::Applied)
    );
}

#[cfg(unix)]
pub(in super::super) fn stage_sqlserver_mock(script: &str) -> (tempfile::TempDir, PathBuf) {
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;

    let executable = std::env::current_exe().expect("app test executable");
    let fixture = tempfile::tempdir_in(executable.parent().expect("test executable parent")).expect("isolated companion fixture on test executable volume");
    let staged_test = fixture.path().join("dataflect-tests");
    fs::copy(executable, &staged_test).expect("stage a private executable beside the mock companion");
    let driver = fixture.path().join("dataflect-database-driver");
    fs::write(&driver, script).unwrap();
    fs::set_permissions(&driver, fs::Permissions::from_mode(0o700)).unwrap();
    (fixture, staged_test)
}

#[cfg(unix)]
const RETRY_FIXTURE: &str = "DATAFLECT_TEST_SQLSERVER_RETRY_FIXTURE";
#[cfg(unix)]
const RETRY_TRUSTED_CA: &str = "-----BEGIN CERTIFICATE-----\nQUJD\n-----END CERTIFICATE-----\n";
#[cfg(unix)]
const RETRY_UNTRUSTED_CA: &str = "-----BEGIN CERTIFICATE-----\nREVG\n-----END CERTIFICATE-----\n";

#[cfg(unix)]
#[test]
fn sqlserver_mock_companion_exercises_ad_hoc_connection_retry() {
    use std::{fs, process::Command};

    const TEST: &str = "workbench::database_glue::postgres::tests::sqlserver::sqlserver_ad_hoc_connection_retries_the_relevant_field";
    let (fixture, executable) = stage_sqlserver_mock(
        r#"#!/bin/sh
set -eu
[ "$#" -eq 2 ] && [ "$1" = '--native-protocol=32' ] || exit 1
printf 'dataflect-database-driver native-protocol=32\n'
request=$(/bin/cat)
directory=${0%/*}
require_field() {
    case "$request" in *"$1"*) ;; *) exit 1 ;; esac
}
report() {
    printf '%s\n' "$1" >> "$directory/retry-operations"
}
refuse() {
    report "$1"
    printf '{"native_read_issue":{"code":"%s"}}\n' "$1"
}
require_field '"engine":"sqlserver","host":"127.0.0.1","port":11433,"database":"retry_fixture","user":"retry_reader","password":'
require_field '"read_only":true'
trusted='"ca_certificate_pem":"-----BEGIN CERTIFICATE-----\nQUJD\n-----END CERTIFICATE-----\n"'
case "$2" in
    verify-profile)
        case "$request" in
            *'"password":"fixture-tls-attempt"'*)
                require_field '"ca_certificate_pem":"-----BEGIN CERTIFICATE-----\nREVG\n-----END CERTIFICATE-----\n"'
                refuse tls_failed ;;
            *'"password":"fixture-bad-password"'*) require_field "$trusted"; refuse authentication_failed ;;
            *'"password":"fixture-permission-denied"'*) require_field "$trusted"; refuse permission_denied ;;
            *'"password":"fixture-correct-password"'*)
                require_field "$trusted"
                report verify-profile
                printf '{"profile_verified":true}\n' ;;
            *) exit 1 ;;
        esac ;;
    objects|sql-catalog)
        require_field "$trusted"
        require_field '"password":"fixture-correct-password"'
        report "$2"
        if [ "$2" = objects ]; then
            printf '{"objects":[{"schema":"fixture","name":"events","kind":"table"}],"more_objects":false}\n'
        else
            printf '{"sql_catalog":{"tables":[{"schema":"fixture","name":"events","columns":["id"]}],"truncated":false}}\n'
        fi ;;
    *) exit 1 ;;
esac
"#,
    );
    let directory = fixture.path().canonicalize().unwrap();
    fs::write(directory.join("trusted.pem"), RETRY_TRUSTED_CA).unwrap();
    fs::write(directory.join("untrusted.pem"), RETRY_UNTRUSTED_CA).unwrap();
    let child = Command::new(executable)
        .args(["--exact", TEST, "--ignored", "--test-threads=1"])
        .env(RETRY_FIXTURE, &directory)
        .env("DATAFLECT_STATE_DIR", directory.join("state"))
        .env("DATAFLECT_CONFIG_DIR", directory.join("config"))
        .output()
        .expect("run isolated SQL Server retry test");
    let report = String::from_utf8_lossy(&child.stdout);
    assert!(
        child.status.success() && report.lines().any(|line| line == format!("test {TEST} ... ok")),
        "isolated SQL Server retry test failed\n{report}\n{}",
        String::from_utf8_lossy(&child.stderr)
    );
    assert_eq!(
        fs::read_to_string(directory.join("retry-operations")).unwrap(),
        "permission_denied\ntls_failed\nauthentication_failed\nverify-profile\nobjects\nsql-catalog\n",
    );
}

#[cfg(unix)]
#[gpui::test]
#[ignore = "run through the isolated SQL Server connection retry companion"]
fn sqlserver_ad_hoc_connection_retries_the_relevant_field(cx: &mut gpui::TestAppContext) {
    let directory = PathBuf::from(std::env::var_os(RETRY_FIXTURE).expect("isolated SQL Server retry fixture"));
    assert_eq!(std::env::current_exe().unwrap().canonicalize().unwrap().parent(), Some(directory.as_path()));
    assert_eq!(std::env::var_os("DATAFLECT_STATE_DIR").map(PathBuf::from), Some(directory.join("state")));
    assert_eq!(std::env::var_os("DATAFLECT_CONFIG_DIR").map(PathBuf::from), Some(directory.join("config")));
    let _english = crate::i18n::LangGuard::set("en");
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(900.), px(780.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });

    let address = "retry_reader@127.0.0.1:11433 retry_fixture";
    let choose = |cx: &mut VisualTestContext, value: &str| {
        cx.simulate_input(value);
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    };
    // The menu's "New SQL Server connection…" opens the connection form; the
    // ad hoc retry path under test starts from the address prompt.
    let start = |cx: &mut VisualTestContext| {
        page.update_in(cx, |page, window, cx| page.prompt_postgres_address(Engine::SqlServer, window, cx));
        cx.run_until_parked();
        choose(cx, address);
    };
    let expect_picker = |cx: &mut VisualTestContext, placeholder: &str| {
        page.update_in(cx, |page, window, cx| {
            let picker = page.postgres.active_picker().expect("expected a SQL Server retry picker").read(cx);
            assert_eq!(picker.a11y_view(2, window).placeholder, placeholder);
            assert!(picker.query().is_empty(), "{placeholder} must start empty");
            assert!(page.postgres.session.is_none());
        });
    };
    let select_ca = |cx: &mut VisualTestContext, filename: Option<&str>| {
        choose(cx, "Choose a PEM CA certificate");
        cx.simulate_path_selection(filename.map(|filename| vec![directory.join(filename)]));
        cx.run_until_parked();
    };
    let expect_notice = |cx: &mut VisualTestContext, expected: &str| {
        page.read_with(cx, |page, _| {
            assert_eq!(page.postgres.notice.as_ref().map(Notice::label), Some(expected));
            assert!(!page.postgres.running());
        });
    };

    start(cx);
    expect_picker(cx, "Database connection security");
    select_ca(cx, Some("trusted.pem"));
    choose(cx, "fixture-permission-denied");
    expect_notice(cx, "The database account does not have permission to open this database.");
    page.read_with(cx, |page, _| {
        assert!(page.postgres.active_picker().is_none());
        assert!(page.postgres.session.is_none());
    });

    start(cx);
    select_ca(cx, Some("trusted.pem"));
    expect_picker(cx, "Database password");
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    page.update_in(cx, |page, window, _| {
        assert!(page.postgres.active_picker().is_none());
        assert!(page.toolbar_focus[ToolbarAction::ProbePostgres as usize].is_focused(window));
    });

    start(cx);
    select_ca(cx, Some("untrusted.pem"));
    expect_picker(cx, "Database password");
    choose(cx, "fixture-tls-attempt");
    expect_notice(cx, "Could not establish verified database TLS. Check the server name and trusted CA.");
    expect_picker(cx, "Database connection security");
    select_ca(cx, None);
    expect_picker(cx, "Database connection security");
    select_ca(cx, Some("trusted.pem"));
    expect_picker(cx, "Database password");
    choose(cx, "fixture-bad-password");
    let authentication_error = "The database rejected the credentials. Check the username and password.";
    expect_notice(cx, authentication_error);
    expect_picker(cx, "Database password");
    let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    let (id, status) = tree
        .nodes
        .iter()
        .find(|(_, node)| node.role() == accesskit::Role::Status && node.label() == Some(authentication_error))
        .expect("the retry exposes the authentication error as a status");
    assert_eq!(status.live(), Some(accesskit::Live::Polite));
    assert!(status.is_live_atomic());
    assert_ne!(*id, tree.focus);
    choose(cx, "fixture-correct-password");

    page.read_with(cx, |page, _| {
        assert!(page.postgres.active_picker().is_none());
        assert!(page.postgres.notice.is_none());
        let session = page.postgres.session.as_ref().expect("connected after retry");
        assert_eq!(session.endpoint, Endpoint::parse_for(Engine::SqlServer, address).unwrap());
        assert_eq!(session.ca.as_deref(), Some(RETRY_TRUSTED_CA));
        assert!(session.profile.is_none(), "an ad hoc retry must not save credentials or a profile");
        assert!(session.catalog.relations.iter().any(|relation| relation.schema == "fixture" && relation.name == "events"));
    });
    assert!(profiles::Store::open_default().unwrap().load().unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn sqlserver_mock_companion_exercises_native_desktop_workflow() {
    use std::fmt::Write as _;
    use std::fs;
    use std::process::Command;

    const TEST: &str = "workbench::database_glue::postgres::tests::sqlserver::sqlserver_desktop_connects_and_browses_read_only";
    let (fixture, staged_test) = stage_sqlserver_mock(
        r#"#!/bin/sh
set -eu
[ "$#" -eq 2 ] && [ "$1" = '--native-protocol=32' ] || exit 1
printf 'dataflect-database-driver native-protocol=32\n'
request=$(/bin/cat)
case "$request" in *'"engine":"sqlserver"'*'"read_only":true'*) ;; *) exit 1 ;; esac
directory=${0%/*}
temporal_sql="\"sql\":\"SELECT id FROM fixture.temporal_predicates WHERE calendar_day = '2024-02-29' AND observed_at >= {{instant}} ORDER BY id;\""
temporal_binding='"parameters":{"instant":{"kind":"text","text":"2024-02-29T12:34:56.1234568"}}'
membership_sql='"sql":"SELECT id FROM fixture.predicates WHERE amount IN ({{wanted}}, 0, {{unknown}}) ORDER BY id;"'
membership_binding='"parameters":{"unknown":{"kind":"null"},"wanted":{"kind":"integer","text":"-7"}}'
count_sql='"sql":"SELECT COUNT(*) AS total, COUNT(DISTINCT p.label) AS labels FROM fixture.predicates AS p WHERE p.amount IN ({{entry}}, 2, NULL);"'
count_binding='"parameters":{"entry":{"kind":"integer","text":"-7"}}'
grouped_count_sql='"sql":"SELECT TOP (3) p.amount, COUNT(*) AS total, COUNT_BIG(DISTINCT p.label) AS named FROM fixture.parameter_rows AS p WHERE p.amount >= {{entry}} OR p.amount IS NULL GROUP BY p.amount ORDER BY total DESC;"'
paged_range_sql='"sql":"SELECT id FROM fixture.predicates WHERE amount NOT BETWEEN {{lower}} AND {{upper}} ORDER BY id DESC OFFSET {{skip}} ROWS FETCH NEXT {{take}} ROWS ONLY;"'
paged_range_preview='"parameters":{"lower":{"kind":"null"},"skip":{"kind":"integer","text":"1"},"take":{"kind":"integer","text":"1"},"upper":{"kind":"integer","text":"2"}}'
paged_range_export='"parameters":{"lower":{"kind":"null"},"skip":{"kind":"integer","text":"0"},"take":{"kind":"integer","text":"1"},"upper":{"kind":"integer","text":"2"}}'
case "$2" in
  verify-profile) printf '{"profile_verified":true}\n' ;;
  objects) /bin/cat "$directory/objects.json" ;;
  sql-catalog) printf '{"sql_catalog":{"tables":[{"schema":"fixture","name":"events","columns":["id","label","score"]}],"truncated":false}}\n' ;;
  open-object)
    case "$request" in
      *'"schema":"fixture","name":"er_focal","kind":"table"'*) /bin/cat "$directory/er-preview.json" ;;
      *'"schema":"fixture","name":"compare_source","kind":"table"'*) /bin/cat "$directory/compare-preview.json" ;;
      *'"schema":"fixture","name":"events","kind":"table"'*)
        case "$request" in *'"page":1'*) /bin/cat "$directory/page1.json" ;; *) /bin/cat "$directory/page0.json" ;; esac ;;
      *) exit 1 ;;
    esac ;;
  relation-structure)
    case "$request" in
      *'"schema":"fixture","name":"er_focal","kind":"table"'*) /bin/cat "$directory/er-structure.json" ;;
      *'"schema":"fixture","name":"events","kind":"table"'*) /bin/cat "$directory/structure.json" ;;
      *'"schema":"fixture","name":"compare_source","kind":"table"'*) /bin/cat "$directory/compare-source.json" ;;
      *'"schema":"fixture","name":"compare_target","kind":"table"'*) /bin/cat "$directory/compare-target.json" ;;
      *'"schema":"fixture","name":"column_scope","kind":"table"'*) /bin/cat "$directory/compare-incomplete.json" ;;
      *'"schema":"fixture","name":"compare_denied","kind":"table"'*) printf '{"native_read_issue":{"code":"permission_denied"}}\n' ;;
      *) exit 1 ;;
    esac ;;
  object-relationships)
    case "$request" in *'"schema":"fixture","name":"er_focal","kind":"table"'*) ;; *) exit 1 ;; esac
    /bin/cat "$directory/relationships.json" ;;
  explain)
    case "$request" in *'"sql_span"'*|*'"sql_cursor"'*) exit 1 ;; esac
    case "$request" in
      *'"sql":"SELECT id FROM fixture.events WHERE id = {{plan_id}};"'*)
        case "$request" in
          *'"parameters":{"plan_id":{"kind":"integer","text":"1"}}'*) /bin/cat "$directory/plan.json" ;;
          *'"parameters"'*) exit 1 ;;
          *) printf '{"required_parameters":["plan_id"]}\n' ;;
        esac ;;
      *) exit 1 ;;
    esac ;;
  query)
    case "$request" in *'"sql_span"'*|*'"sql_cursor"'*) exit 1 ;; esac
    case "$request" in
      *'"sql":"SELECT TOP (1) e.[id], e.[label] FROM [fixture].[events] AS e WHERE (e.[id] >= {{floor}} AND e.[label] LIKE {{label}}) OR (e.[id] = 0 AND e.[label] LIKE {{label}}) ORDER BY e.[id];"'*)
        case "$request" in
          *'"parameters":{"floor":{"kind":"integer","text":"1"},"label":{"kind":"text","text":"çağ%"}}'*) /bin/cat "$directory/query.json" ;;
          *'"parameters"'*) exit 1 ;;
          *) printf '{"required_parameters":["floor","label"]}\n' ;;
        esac ;;
      *"\"sql\":\"UPDATE [fixture].[events] SET [label] = N'unexpected' WHERE [id] = 99999;\""*)
        printf '{"native_read_issue":{"code":"syntax_error"}}\n' ;;
      *"$temporal_sql"*)
        case "$request" in
          *"$temporal_binding"*) printf '%s\n' '{"grid":{"columns":["id"],"rows":[[{"kind":"text","text":"3"}]],"more_rows":false,"hidden_columns":0}}' ;;
          *'"parameters"'*) exit 1 ;;
          *) printf '{"required_parameters":["instant"]}\n' ;;
        esac ;;
      *"$membership_sql"*)
        case "$request" in
          *"$membership_binding"*) printf '%s\n' '{"grid":{"columns":["id"],"rows":[[{"kind":"text","text":"2"}],[{"kind":"text","text":"3"}]],"more_rows":false,"hidden_columns":0}}' ;;
          *'"parameters"'*) exit 1 ;;
          *) printf '{"required_parameters":["wanted","unknown"]}\n' ;;
        esac ;;
      *"$count_sql"*)
        case "$request" in
          *"$count_binding"*) printf '%s\n' '{"grid":{"columns":["total","labels"],"rows":[[{"kind":"text","text":"2"},{"kind":"text","text":"1"}]],"more_rows":false,"hidden_columns":0}}' ;;
          *'"parameters"'*) exit 1 ;;
          *) printf '{"required_parameters":["entry"]}\n' ;;
        esac ;;
      *"$grouped_count_sql"*)
        case "$request" in
          *"$count_binding"*) /bin/cat "$directory/grouped-count.json" ;;
          *'"parameters"'*) exit 1 ;;
          *) printf '{"required_parameters":["entry"]}\n' ;;
        esac ;;
      *"$paged_range_sql"*)
        case "$request" in
          *"$paged_range_preview"*) printf '%s\n' '{"grid":{"columns":["id"],"rows":[[{"kind":"text","text":"4"}]],"more_rows":false,"hidden_columns":0}}' ;;
          *'"parameters"'*) exit 1 ;;
          *) printf '{"required_parameters":["lower","upper","skip","take"]}\n' ;;
        esac ;;
      *'"sql":"SELECT [id] FROM [fixture].[events] WHERE [id] = 17;"'*)
        trap '
          printf "%s\n" "{\"grid\":{\"columns\":[\"id\"],\"rows\":[[{\"kind\":\"text\",\"text\":\"17\"}]],\"more_rows\":false,\"hidden_columns\":0}}"
          printf "%s\n" query:late-success >> "$directory/operations"
          : > "$directory/slow-query-returned"
          exit 0
        ' TERM
        printf '%s\n' query:pending >> "$directory/operations"
        : > "$directory/slow-query-started"
        tick=0
        while [ "$tick" -lt 500 ]; do
          /bin/sleep 0.02
          tick=$((tick + 1))
        done
        exit 1 ;;
      *'"sql":"SELECT [id] FROM [fixture].[events] WHERE [id] = 21;"'*)
        printf '%s\n' '{"grid":{"columns":["id"],"rows":[[{"kind":"text","text":"21"}]],"more_rows":false,"hidden_columns":0}}'
        printf '%s\n' query:replacement >> "$directory/operations"
        exit 0 ;;
      *) exit 1 ;;
    esac ;;
  native-export-csv)
    case "$request" in
      *"$paged_range_sql"*"$paged_range_export"*) /bin/cat "$directory/paged-range-csv.frame"
        printf '%s\n' "$2" >> "$directory/operations"
        exit 0 ;;
      *"$membership_sql"*"$membership_binding"*) /bin/cat "$directory/membership-csv.frame"
        printf '%s\n' "$2" >> "$directory/operations"
        exit 0 ;;
    esac
    case "$request" in *'"page":1'*|*'"sql"'*) exit 1 ;; esac
    case "$request" in *'"schema":"fixture","name":"events","kind":"table"'*) ;; *) exit 1 ;; esac
    /bin/cat "$directory/table-csv.frame" ;;
  native-export-jsonl)
    case "$request" in *'"object"'*) exit 1 ;; esac
    case "$request" in
      *"$count_sql"*"$count_binding"*) /bin/cat "$directory/count-jsonl.frame"
        printf '%s\n' "$2" >> "$directory/operations"
        exit 0 ;;
      *"$grouped_count_sql"*"$count_binding"*) /bin/cat "$directory/grouped-count-jsonl.frame"
        printf '%s\n' "$2" >> "$directory/operations"
        exit 0 ;;
      *"$temporal_sql"*"$temporal_binding"*) /bin/cat "$directory/temporal-jsonl.frame"
        printf '%s\n' "$2" >> "$directory/operations"
        exit 0 ;;
    esac
    case "$request" in *'"sql":"SELECT TOP (1) e.[id], e.[label] FROM [fixture].[events] AS e WHERE (e.[id] >= {{floor}} AND e.[label] LIKE {{label}}) OR (e.[id] = 0 AND e.[label] LIKE {{label}}) ORDER BY e.[id];"'*) ;; *) exit 1 ;; esac
    case "$request" in *'"parameters":{"floor":{"kind":"integer","text":"1"},"label":{"kind":"text","text":"çağ%"}}'*) ;; *) exit 1 ;; esac
    /bin/cat "$directory/query-jsonl.chunk"
    if [ ! -f "$directory/query-exported" ]; then
      /bin/cat "$directory/query-jsonl.footer"
      : > "$directory/query-exported"
    fi ;;
  *) exit 1 ;;
esac
printf '%s\n' "$2" >> "$directory/operations"
"#,
    );
    let objects = ["events", "er_focal", "compare_source", "compare_target", "column_scope", "compare_denied", "public_events"]
        .into_iter()
        .map(|name| serde_json::json!({"schema":"fixture", "name": name, "kind": if name == "public_events" { "view" } else { "table" }}))
        .collect::<Vec<_>>();
    fs::write(fixture.path().join("objects.json"), serde_json::to_vec(&serde_json::json!({"objects": objects})).unwrap()).unwrap();
    for (page, range) in [(0, 1..=50), (1, 51..=61)] {
        let text = |value: String| serde_json::json!({"kind": "text", "text": value});
        let rows: Vec<_> = range.map(|id| [text(id.to_string()), text(if id == 1 { "çağrı".into() } else { "event".into() }), text("1.0000".into())]).collect();
        let reply = serde_json::json!({"grid": {"columns": ["id", "label", "score"], "rows": rows, "more_rows": page == 0, "hidden_columns": 0}});
        fs::write(fixture.path().join(format!("page{page}.json")), serde_json::to_vec(&reply).unwrap()).unwrap();
    }
    let metadata = serde_json::json!({"structure": {
        "relation": {"schema": "fixture", "name": "events", "kind": "table"},
        "columns": [
            {"name": "id", "data_type": "int", "nullable": false, "primary_key": 1, "identity": false, "generated": false},
            {"name": "label", "data_type": "nvarchar(64)", "nullable": false, "primary_key": 0, "identity": false, "generated": false},
            {"name": "score", "data_type": "decimal(18,4)", "nullable": false, "primary_key": 0, "identity": false, "generated": false}
        ],
        "constraints": [{"name": "PK_events", "kind": "Primary key", "definition": {"text": "PRIMARY KEY ([id])", "truncated": false}}],
        "indexes": [{"name": "PK_events", "kind": "Primary", "method": "clustered", "position": 1, "key_part": {"text": "[id]", "truncated": false}, "details": "Ascending"}],
        "columns_truncated": false, "constraints_truncated": false, "indexes_truncated": false
    }});
    fs::write(fixture.path().join("structure.json"), serde_json::to_vec(&metadata).unwrap()).unwrap();
    let er_table = |schema: &str, name: &str, keys| serde_json::json!({"object":{"schema":schema,"name":name,"kind":"table"},"columns":[],"facets":{},"foreign_keys":keys});
    let er_key = |name: &str, target_schema: &str, target_name: &str, columns: [&str; 2], on_update: &str, on_delete: &str| {
        serde_json::json!({
            "name": name, "target_schema": target_schema, "target_name": target_name,
            "columns":[{"from":columns[0],"to":"tenant_id"},{"from":columns[1],"to":"id"}],
            "on_update":on_update,"on_delete":on_delete,"match":"NONE"
        })
    };
    let er_relationships = serde_json::json!({"snapshot": {
        "engine": "sqlserver", "relationships_limited": true, "tables": [
            er_table("fixture", "er_focal", vec![
                er_key("fk_er_focal_parent", "er.links", "parent]table", ["parent_tenant", "parent_id"], "CASCADE", "NO ACTION"),
                er_key("fk_er_focal_self", "fixture", "er_focal", ["previous_tenant", "previous_id"], "NO ACTION", "NO ACTION")
            ]),
            er_table("er.links", "parent]table", vec![]),
            er_table("er.links", "child_table", vec![
                er_key("fk_er_child_focal", "fixture", "er_focal", ["focal_tenant", "focal_id"], "NO ACTION", "CASCADE")
            ])
        ]
    }});
    fs::write(fixture.path().join("relationships.json"), serde_json::to_vec(&er_relationships).unwrap()).unwrap();
    let er_columns = ["id", "tenant_id", "parent_id", "parent_tenant", "previous_id", "previous_tenant", "private_ref", "partial_id", "partial_tenant"];
    let er_preview = serde_json::json!({"grid": {"columns": er_columns, "rows": [], "more_rows": false, "hidden_columns": 0}});
    fs::write(fixture.path().join("er-preview.json"), serde_json::to_vec(&er_preview).unwrap()).unwrap();
    let er_columns = er_columns
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let primary_key = [2, 1].get(index).copied().unwrap_or(0);
            serde_json::json!({
                "name": name, "data_type":"int", "nullable":index > 1, "primary_key":primary_key, "identity":false, "generated":false
            })
        })
        .collect::<Vec<_>>();
    let er_structure = serde_json::json!({"structure": {
        "relation":{"schema":"fixture","name":"er_focal","kind":"table"},
        "columns": er_columns, "constraints": [], "indexes": [], "columns_truncated":false,"constraints_truncated":true,"indexes_truncated":false
    }});
    fs::write(fixture.path().join("er-structure.json"), serde_json::to_vec(&er_structure).unwrap()).unwrap();
    let compare_preview = serde_json::json!({"grid": {
        "columns": ["id", "amount", "old_value"], "rows": [], "more_rows": false, "hidden_columns": 0
    }});
    fs::write(fixture.path().join("compare-preview.json"), serde_json::to_vec(&compare_preview).unwrap()).unwrap();
    let id_column = ("id", "int", false);
    for (file, name, columns, truncated) in [
        ("compare-source.json", "compare_source", [id_column, ("amount", "int", false), ("old_value", "nvarchar(32)", true)].as_slice(), false),
        ("compare-target.json", "compare_target", [id_column, ("amount", "bigint", true), ("new_value", "nvarchar(32)", true)].as_slice(), false),
        ("compare-incomplete.json", "column_scope", [id_column].as_slice(), true),
    ] {
        let columns = columns
            .iter()
            .map(|(name, data_type, nullable)| {
                serde_json::json!({
                    "name": name, "data_type": data_type, "nullable": nullable, "primary_key": 0, "identity": false, "generated": false
                })
            })
            .collect::<Vec<_>>();
        let receipt = serde_json::json!({"structure": {
            "relation":{"schema":"fixture","name":name,"kind":"table"},
            "columns": columns, "constraints": [], "indexes": [],
            "columns_truncated":truncated,"constraints_truncated":name != "compare_source","indexes_truncated":false
        }});
        fs::write(fixture.path().join(file), serde_json::to_vec(&receipt).unwrap()).unwrap();
    }
    let query = serde_json::json!({"grid": {
        "columns": ["id", "label"],
        "rows": [[{"kind": "text", "text": "1"}, {"kind": "text", "text": "çağrı"}]],
        "more_rows": false,
        "hidden_columns": 0
    }});
    fs::write(fixture.path().join("query.json"), serde_json::to_vec(&query).unwrap()).unwrap();
    let operator_row = |node: &str, parent: Option<&str>, physical: &str, logical: &str, rows: &str, cost: &str| {
        let text = |value: &str| serde_json::json!({"kind":"text","text":value});
        [text(node), parent.map_or_else(|| serde_json::json!({"kind":"null","text":""}), text), text(physical), text(logical), text(rows), text(cost)]
    };
    let plan = serde_json::json!({"grid": {
        "columns": ["Node", "Parent", "Physical operator", "Logical operator", "Estimated rows", "Estimated subtree cost"],
        "rows": [
            operator_row("0", None, "Nested Loops", "Inner Join", "41.875", "0.75"),
            operator_row("4", Some("0"), "Filter", "Filter", "21.375", "0.31"),
            operator_row("2", Some("4"), "Clustered Index Seek", "Clustered Index Seek", "5.25", "0.125"),
            operator_row("9", Some("0"), "Table Scan", "Table Scan", "17.125", "0.20"),
        ],
        "more_rows": false, "hidden_columns": 0
    }});
    fs::write(fixture.path().join("plan.json"), serde_json::to_vec(&plan).unwrap()).unwrap();
    let chunk = |payload: &[u8]| {
        let mut frame = b"CYDBEXP1".to_vec();
        frame.extend(u32::try_from(payload.len()).unwrap().to_be_bytes());
        frame.extend(payload);
        frame
    };
    let footer = |rows: u32| [0_u32.to_be_bytes(), rows.to_be_bytes()].concat();
    let mut table = String::from("id,label,score\n");
    for id in 1..=61 {
        let label = if id == 1 { "çağrı" } else { "event" };
        writeln!(table, "{id},{label},1.0000").unwrap();
    }
    let mut csv = chunk(table.as_bytes());
    csv.extend(footer(61));
    fs::write(fixture.path().join("table-csv.frame"), csv).unwrap();
    fs::write(fixture.path().join("query-jsonl.chunk"), chunk("{\"id\":1,\"label\":\"çağrı\"}\n".as_bytes())).unwrap();
    fs::write(fixture.path().join("query-jsonl.footer"), footer(1)).unwrap();
    let mut temporal = chunk(b"{\"id\":3}\n");
    temporal.extend(footer(1));
    fs::write(fixture.path().join("temporal-jsonl.frame"), temporal).unwrap();
    let mut membership = chunk(b"id\n2\n3\n");
    membership.extend(footer(2));
    fs::write(fixture.path().join("membership-csv.frame"), membership).unwrap();
    let mut paged_range = chunk(b"id\n5\n");
    paged_range.extend(footer(1));
    fs::write(fixture.path().join("paged-range-csv.frame"), paged_range).unwrap();
    let mut counts = chunk(b"{\"total\":2,\"labels\":1}\n");
    counts.extend(footer(1));
    fs::write(fixture.path().join("count-jsonl.frame"), counts).unwrap();
    let mut grouped = chunk(b"{\"amount\":-7,\"total\":3,\"named\":2}\n{\"amount\":null,\"total\":1,\"named\":0}\n{\"amount\":0,\"total\":1,\"named\":1}\n");
    grouped.extend(footer(3));
    fs::write(fixture.path().join("grouped-count-jsonl.frame"), grouped).unwrap();
    let cell = |value: &str| serde_json::json!({"kind":"text","text":value});
    let grouped_rows = serde_json::json!({"grid": {"columns": ["amount", "total", "named"],
        "rows": [[cell("-7"),cell("3"),cell("2")], [{"kind":"null","text":""},cell("1"),cell("0")], [cell("0"),cell("1"),cell("1")]],
        "more_rows": false, "hidden_columns": 0,
    }});
    fs::write(fixture.path().join("grouped-count.json"), serde_json::to_vec(&grouped_rows).unwrap()).unwrap();
    let certificate = fixture.path().join("ca.pem");
    fs::write(&certificate, "-----BEGIN CERTIFICATE-----\nQUJD\n-----END CERTIFICATE-----\n").unwrap();
    let child = Command::new(staged_test)
        .args(["--exact", TEST, "--ignored", "--test-threads=1", "--nocapture"])
        .env("DATAFLECT_STATE_DIR", fixture.path().join("state"))
        .env("DATAFLECT_CONFIG_DIR", fixture.path().join("config"))
        .env("DATAFLECT_TEST_NATIVE_SQLSERVER_PORT", "11433")
        .env("DATAFLECT_TEST_NATIVE_SQLSERVER_PASSWORD", "synthetic-fixture-password")
        .env("DATAFLECT_TEST_NATIVE_SQLSERVER_CA", certificate)
        .env("DATAFLECT_TEST_NATIVE_SQLSERVER_INCOMPLETE_EXPORT", "1")
        .env("DATAFLECT_TEST_NATIVE_SQLSERVER_CANCEL_FIXTURE", fixture.path())
        .output()
        .expect("run isolated GPUI test");
    assert!(
        child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
        "isolated GPUI test failed ({})\n{}\n{}",
        child.status,
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    assert_eq!(
        fs::read_to_string(fixture.path().join("operations")).unwrap(),
        concat!(
            "verify-profile\nobjects\nsql-catalog\nopen-object\nopen-object\nnative-export-csv\nopen-object\nrelation-structure\n",
            "open-object\nrelation-structure\nobject-relationships\n",
            "open-object\nrelation-structure\n",
            "relation-structure\nrelation-structure\n",
            "relation-structure\nrelation-structure\n",
            "relation-structure\nrelation-structure\n",
            "query\nquery\nquery\nnative-export-jsonl\nnative-export-jsonl\nquery:pending\nquery:late-success\nquery:replacement\n",
            "query\nquery\nnative-export-jsonl\n",
            "query\nquery\nnative-export-csv\n",
            "query\nquery\nnative-export-jsonl\n",
            "query\nquery\nnative-export-jsonl\n",
            "query\nquery\nnative-export-csv\n",
            "explain\nexplain\n"
        ),
    );
}

#[cfg(unix)]
#[test]
fn sqlserver_mock_companion_exercises_reviewed_cell_desktop_workflow() {
    if !matches!(audit::transport::Config::read(), Ok(None)) {
        eprintln!("Skipping the mock SQL Server write test because this machine has audit enrollment.");
        return;
    }
    for case in [SqlServerEditCase::Integer, SqlServerEditCase::Text, SqlServerEditCase::Decimal, SqlServerEditCase::Batch] {
        run_sqlserver_mock_edit_case(case);
    }
}

#[cfg(unix)]
fn run_sqlserver_mock_edit_case(case: SqlServerEditCase) {
    use std::{fs, process::Command};

    const TEST: &str = "workbench::database_glue::postgres::tests::sqlserver::sqlserver_reviewed_cell_edit_requires_confirmation";
    let (fixture, executable) = stage_sqlserver_mock(
        r#"#!/bin/sh
set -eu
[ "$#" -eq 2 ] && [ "$1" = '--native-protocol=32' ] || exit 1
printf 'dataflect-database-driver native-protocol=32\n'
request=$(/bin/cat)
directory=${0%/*}
has() {
    case "$request" in *"$1"*) ;; *) exit 1 ;; esac
}
has '"engine":"sqlserver"'
has '"user":"dataflect_writer"'
if [ "$2" = native-sqlserver-row-apply ]; then
    has '"read_only":false'
else
    has '"read_only":true'
fi
case "$2" in
  verify-profile) printf '{"profile_verified":true}\n' ;;
  objects) printf '{"objects":[{"schema":"fixture","name":"editable","kind":"table"}]}\n' ;;
  sql-catalog) /bin/cat "$directory/catalog.json" ;;
  open-object)
    has '"schema":"fixture","name":"editable","kind":"table"'
    if [ -f "$directory/applied" ]; then
        /bin/cat "$directory/row-after.json"
    else
        /bin/cat "$directory/row-before.json"
    fi ;;
  relation-structure)
    has '"schema":"fixture","name":"editable","kind":"table"'
    /bin/cat "$directory/structure.json" ;;
  native-sqlserver-row-review|native-sqlserver-row-apply)
    has '"schema":"fixture","name":"editable","kind":"table"'
    has '"native_sqlserver_edit":{'
    has '"environment":"staging"'
    has '"key_column":"id"'
    has '"rowversion_column":"rv"'
    has '"key":"1"'
    if [ -f "$directory/text-mode" ]; then
        has '"column":"caption"'
        has '"text_values":{"before":"başlangıç ","after":"İzmir 🚀  "}'
    elif [ -f "$directory/decimal-mode" ]; then
        has '"column":"amount"'
        has '"decimal_values":{"before":"123456789012345678901234567890.12345678","after":"-123456789012345678901234567890.00000001"}'
    elif [ -f "$directory/batch-mode" ]; then
        has '"changes":[{"column":"quantity","before":"10","after":"11"},{"column":"caption","text_values":{"before":"başlangıç ","after":"İzmir 🚀  "}},{"column":"amount","decimal_values":{"before":"123456789012345678901234567890.12345678","after":"-123456789012345678901234567890.00000001"}}]'
    else
        has '"column":"quantity"'
        has '"before":"10"'
        has '"after":"11"'
        case "$request" in *'"text_values"'*) exit 1 ;; esac
    fi
    has '"rowversion":"000000000000002a"'
    [ ! -f "$directory/applied" ] || exit 1
    if [ "$2" = native-sqlserver-row-review ]; then
        case "$request" in *'"digest"'*) exit 1 ;; esac
        /bin/cat "$directory/review.json"
    else
        has '"digest":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"'
        : > "$directory/applied"
        printf '{"native_sqlserver_edit":{"applied":true}}\n'
    fi ;;
  *) exit 1 ;;
esac
printf '%s\n' "$2" >> "$directory/operations"
"#,
    );
    let write = |name, value| fs::write(fixture.path().join(name), serde_json::to_vec(&value).unwrap()).unwrap();
    write(
        "policy.json",
        serde_json::json!({
            "version": 2, "allowed_write_environments": ["staging"], "endpoints": [
                {"engine":"sqlserver", "host":"127.0.0.1", "port":11433, "database":"dataflect_fixture", "environment":"staging"}
            ]
        }),
    );
    let mode = match case {
        SqlServerEditCase::Text => Some("text-mode"),
        SqlServerEditCase::Decimal => Some("decimal-mode"),
        SqlServerEditCase::Batch => Some("batch-mode"),
        SqlServerEditCase::Integer => None,
    };
    if let Some(mode) = mode {
        fs::write(fixture.path().join(mode), b"").unwrap();
    }
    let EditCaseFixture { column, data_type, before, after, neighbor, required, .. } = case.fixture();
    let is_batch = matches!(case, SqlServerEditCase::Batch);
    let column_names = if is_batch {
        vec!["id", "quantity", "caption", "amount", "protected_quantity", "rv"]
    } else {
        ["id", column].into_iter().chain(required.map(|[name, ..]| name)).chain(["rv"]).collect::<Vec<_>>()
    };
    write("catalog.json", serde_json::json!({"sql_catalog":{"tables":[{"schema":"fixture","name":"editable","columns":column_names}],"truncated":false}}));
    let cell = |text: &str| serde_json::json!({"kind":"text","text":text});
    let row = |id, value, required_value, rowversion| {
        let mut cells = vec![cell(id), cell(value)];
        if let Some(required_value) = required_value {
            cells.push(cell(required_value));
        }
        if is_batch {
            let state = if id == "2" { 2 } else { usize::from(value == after) };
            cells.extend([cell(BATCH_TEXT[state]), cell(BATCH_AMOUNT[state]), cell(if id == "2" { "100" } else { "99" })]);
        }
        cells.push(serde_json::json!({"kind":"blob","text":rowversion}));
        cells
    };
    for (file, value, rowversion) in [("row-before.json", before, "000000000000002a"), ("row-after.json", after, "000000000000002b")] {
        write(
            file,
            serde_json::json!({"grid":{
                "columns": column_names, "rows": [row("1", value, required.map(|[_, _, value, _]| value), rowversion),
                    row("2", neighbor, required.map(|[_, _, _, value]| value), "0000000000000029")],
                "more_rows": false, "hidden_columns": 0
            }}),
        );
    }
    let relation = serde_json::json!({"schema": "fixture", "name": "editable", "kind": "table"});
    let index = serde_json::json!({
        "name": "PK_editable", "kind": "Primary", "method": "clustered", "position": 1,
        "key_part": {"text": "[id]", "truncated": false}, "details": "Ascending"
    });
    let mut columns = vec![
        serde_json::json!({"name":"id", "data_type":"int", "nullable":false, "primary_key":1, "identity":false, "generated":false}),
        serde_json::json!({"name":column, "data_type":data_type, "nullable":true, "primary_key":0, "identity":false, "generated":false}),
    ];
    if let Some([column, data_type, ..]) = required {
        columns.push(serde_json::json!({"name":column, "data_type":data_type, "nullable":false, "primary_key":0, "identity":false,"generated":false}));
    }
    if is_batch {
        for (column, data_type, nullable) in [("caption", "nvarchar(12)", true), ("amount", "decimal(38,8)", true), ("protected_quantity", "int", false)] {
            columns.push(serde_json::json!({"name":column, "data_type":data_type, "nullable":nullable, "primary_key":0, "identity":false, "generated":false}));
        }
    }
    columns.push(serde_json::json!({"name":"rv", "data_type":"rowversion", "nullable":false, "primary_key":0, "identity":false, "generated":false}));
    write(
        "structure.json",
        serde_json::json!({"structure":{
            "relation": relation,
            "columns": columns,
            "constraints": [{"name":"PK_editable","kind":"Primary key","definition":{"text":"PRIMARY KEY ([id])","truncated":false}}],
            "indexes": [index], "columns_truncated": false, "constraints_truncated": false, "indexes_truncated": false
        }}),
    );
    let output_value = match case {
        SqlServerEditCase::Text => "CONVERT(varbinary(8000),INSERTED.[caption])",
        SqlServerEditCase::Decimal => "CONVERT(varchar(82),INSERTED.[amount])",
        SqlServerEditCase::Batch => "INSERTED.[quantity],CONVERT(varbinary(8000),INSERTED.[caption]),CONVERT(varchar(82),INSERTED.[amount])",
        SqlServerEditCase::Integer => "INSERTED.[quantity]",
    };
    let assignments = if is_batch { "[quantity]=@value0,[caption]=@value1,[amount]=@value2".to_owned() } else { format!("[{column}]=@value") };
    write(
        "review.json",
        serde_json::json!({"native_sqlserver_edit":{
            "digest": "a".repeat(64),
            "statement": format!("UPDATE [fixture].[editable] SET {assignments} OUTPUT INSERTED.[id],{output_value},INSERTED.[rv] WHERE [id]=@key AND [rv]=@rowversion")
        }}),
    );
    fs::write(fixture.path().join("ca.pem"), "-----BEGIN CERTIFICATE-----\nQUJD\n-----END CERTIFICATE-----\n").unwrap();
    let child = Command::new(executable)
        .args(["--exact", TEST, "--ignored", "--test-threads=1", "--nocapture"])
        .env("DATAFLECT_STATE_DIR", fixture.path().join("state"))
        .env("DATAFLECT_CONFIG_DIR", fixture.path().join("config"))
        .env("DATAFLECT_TEST_SQLSERVER_REVIEWED_CELL", fixture.path())
        .env_remove("DATAFLECT_TEST_AUDIT_WRITE_CONTROL")
        .output()
        .expect("run isolated GPUI edit test");
    assert!(
        child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
        "isolated GPUI edit test failed ({})\n{}\n{}",
        child.status,
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    assert_eq!(
        fs::read_to_string(fixture.path().join("operations")).unwrap(),
        "verify-profile\nobjects\nsql-catalog\nopen-object\nrelation-structure\nnative-sqlserver-row-review\nnative-sqlserver-row-apply\nopen-object\n"
    );
}
