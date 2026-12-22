use super::*;
use gpui::VisualTestContext;

/// A ClickHouse connection through the desktop: connect, browse a table, export it, read its structure with
/// ClickHouse's engine and keys, run and explain a query, and find every write, recovery, comparison, session and
/// relationship path absent.
#[gpui::test]
#[ignore = "requires the isolated ClickHouse test companion"]
fn clickhouse_desktop_connects_and_browses_read_only(cx: &mut gpui::TestAppContext) {
    let fixture = |name| std::env::var(format!("DATAFLECT_TEST_NATIVE_CLICKHOUSE_{name}")).expect("ClickHouse fixture variable");
    for name in ["DATAFLECT_STATE_DIR", "DATAFLECT_CONFIG_DIR"] {
        assert!(std::env::var_os(name).is_some_and(|path| PathBuf::from(path).is_absolute()), "fixture requires an isolated absolute {name}");
    }
    let address = format!("app@127.0.0.1:{} app", fixture("PORT"));
    let endpoint = Endpoint::parse_for(Engine::ClickHouse, &address).expect("fixture endpoint");
    let _english = crate::i18n::LangGuard::set("en");
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1100.), px(820.)));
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
    let choices = |cx: &mut VisualTestContext| {
        page.update_in(cx, |page, window, cx| {
            let picker = page.a11y_picker().expect("picker");
            picker.read(cx).a11y_view(30, window).rows.into_iter().map(|(label, _)| label).collect::<Vec<_>>()
        })
    };
    let labels = |cx: &mut VisualTestContext| {
        let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
        tree.nodes.iter().filter_map(|(_, node)| node.label().map(str::to_owned)).collect::<Vec<_>>()
    };
    let absent = |cx: &mut VisualTestContext, selectors: &[&'static str]| {
        for selector in selectors {
            assert!(cx.debug_bounds(selector).is_none(), "{selector} must be absent for ClickHouse");
        }
    };

    page.update_in(cx, |page, window, cx| page.prompt_postgres_address(Engine::ClickHouse, window, cx));
    cx.run_until_parked();
    choose(cx, &address);
    assert_eq!(choices(cx), ["Use system trust store", "Choose a PEM CA certificate…"]);
    choose(cx, "Choose a PEM CA certificate");
    cx.simulate_path_selection(Some(vec![fixture("CA").into()]));
    cx.run_until_parked();
    choose(cx, &fixture("PASSWORD"));
    page.read_with(cx, |page, cx| {
        let session = page.postgres.session.as_ref().expect("ClickHouse TLS connection");
        assert_eq!(session.endpoint, endpoint);
        assert!(session.catalog.relations.iter().any(|item| item.name == "item_dict" && item.kind == "dictionary"));
        assert!(session.catalog.relations.iter().any(|item| item.name == "item_mv" && item.kind == "materialized view"));
        assert!(!page.can_back_up_server());
        assert!(!page.can_restore_server());
        assert!(!page.can_open_session_activity(cx));
        assert!(!page.can_start_postgres_import(cx));
        assert!(!page.can_compare_remote_data(cx));
        assert!(page.postgres.schema_diagram_owner().is_none());
        assert_eq!(page.postgres.write_access_label(), "Read-only");
    });

    click(cx, "database-open-object");
    choose(cx, "app.items");
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().expect("ClickHouse session");
        assert!(session.data_active());
        let preview = session.data.preview.as_ref().expect("ClickHouse rows");
        assert_eq!(preview.columns.len(), 21, "MATERIALIZED and ALIAS columns never show");
        assert_eq!(preview.rows.len(), 2);
        assert!(!page.postgres_edit_allowed());
    });
    absent(cx, &["postgres-edit-data"]);
    click(cx, "postgres-data-actions");
    assert_eq!(choices(cx), ["Export…"]);
    choose(cx, "Export");
    choose(cx, "CSV");
    assert!(cx.did_prompt_for_new_path(), "export did not request a destination");
    let exports = tempfile::tempdir().expect("export folder");
    let path = exports.path().join("plain.csv");
    cx.simulate_new_path_selection(|_| Some(path.clone()));
    cx.run_until_parked();
    assert_eq!(std::fs::read_to_string(&path).expect("published ClickHouse CSV"), "id,name\n1,bir\n");

    click(cx, "postgres-structure-view");
    assert!(cx.debug_bounds("postgres-structure").is_some());
    page.read_with(cx, |page, _| {
        let snapshot = page.postgres.session.as_ref().unwrap().data.structure.snapshot.as_ref().expect("ClickHouse structure");
        let hidden: Vec<_> = snapshot.columns.iter().filter(|column| column.hidden).map(|column| column.name.as_str()).collect();
        assert_eq!(hidden, ["twice", "next"]);
        assert_eq!(snapshot.clickhouse.as_ref().map(|details| details.engine.as_str()), Some("MergeTree"));
    });
    // Tall enough for every section of the report to be painted.
    cx.simulate_resize(gpui::size(px(1100.), px(4000.)));
    cx.run_until_parked();
    let structure = labels(cx);
    assert!(structure.iter().any(|label| label.starts_with("twice · UInt64") && label.contains("Hidden")), "MATERIALIZED columns are marked: {structure:?}");
    assert!(structure.iter().any(|label| label.starts_with("Table engine · MergeTree")), "{structure:?}");
    assert!(structure.iter().any(|label| label.starts_with("Partition key · toYYYYMM(day)")), "{structure:?}");
    assert!(structure.iter().any(|label| label.starts_with("ratio · Compression codec · CODEC(Gorilla(8), ZSTD(1))")), "{structure:?}");
    // No foreign keys to draw, no constraints read, nothing to compare.
    absent(
        cx,
        &["postgres-er-diagram", "postgres-structure-constraints", "postgres-compare-structure", "database-compare-schemas", "postgres-apply-migration"],
    );
    cx.simulate_resize(gpui::size(px(1100.), px(820.)));
    cx.run_until_parked();
    click(cx, "postgres-data-view");

    click(cx, "postgres-document-1");
    absent(cx, &["postgres-run-script", "postgres-sql-write-review", "postgres-check-sql"]);
    assert!(cx.debug_bounds("postgres-explain").is_some());
    let set_sql = |cx: &mut VisualTestContext, statement: &str| {
        page.update_in(cx, |page, window, cx| {
            let field = &page.postgres.session.as_ref().unwrap().sql.field;
            field.update(cx, |field, cx| field.set_text(statement, cx));
            window.focus(&field.focus_handle(cx));
        });
        cx.run_until_parked();
    };
    set_sql(cx, "SELECT id, name FROM plain ORDER BY id");
    click(cx, "postgres-run");
    page.read_with(cx, |page, _| {
        let (mode, result) = page.postgres.session.as_ref().unwrap().sql.preview_for_test().expect("query rows");
        assert_eq!(mode, SqlMode::Run);
        assert_eq!(result.columns, ["id", "name"]);
        assert_eq!(result.rows.len(), 3);
    });
    click(cx, "postgres-explain");
    page.read_with(cx, |page, _| {
        let (mode, result) = page.postgres.session.as_ref().unwrap().sql.preview_for_test().expect("plan rows");
        assert_eq!(mode, SqlMode::Explain);
        assert_eq!(result.columns, ["explain"], "ClickHouse's plan shows as its text rows");
    });
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        let input = "SELECT * FROM pla";
        let suggestions = session.completion.suggestions(input, input.len(), true);
        assert!(
            suggestions.iter().any(|item| item.insertion == "`plain`"),
            "the completion catalog offers {:?}",
            suggestions.iter().map(|item| item.insertion.as_str()).collect::<Vec<_>>()
        );
    });
}

#[cfg(unix)]
#[test]
fn clickhouse_mock_companion_exercises_native_desktop_workflow() {
    use super::super::driver::clickhouse::captured;
    use std::fs;
    use std::process::Command;

    const TEST: &str = "workbench::database_glue::postgres::tests::clickhouse::clickhouse_desktop_connects_and_browses_read_only";
    // The companion answers only ClickHouse's read operations, each with the real companion's reply; any other
    // request fails the run.
    let (fixture, staged_test) = super::sqlserver::stage_sqlserver_mock(
        r#"#!/bin/sh
set -eu
[ "$#" -eq 2 ] && [ "$1" = '--native-protocol=32' ] || exit 1
printf 'dataflect-database-driver native-protocol=32\n'
request=$(/bin/cat)
case "$request" in *'"engine":"clickhouse","host":"127.0.0.1","port":8443,"database":"app","user":"app"'*'"read_only":true'*) ;; *) exit 1 ;; esac
case "$request" in *'"ssh_'*|*'"client_'*) exit 1 ;; esac
directory=${0%/*}
case "$2" in
  verify-profile) printf '{"profile_verified":true}\n' ;;
  objects) /bin/cat "$directory/objects.json" ;;
  sql-catalog) /bin/cat "$directory/sql-catalog.json" ;;
  open-object)
    case "$request" in *'"schema":"app","name":"items","kind":"table"'*) /bin/cat "$directory/open-items.json" ;; *) exit 1 ;; esac ;;
  relation-structure)
    case "$request" in *'"schema":"app","name":"items","kind":"table"'*) /bin/cat "$directory/structure-items.json" ;; *) exit 1 ;; esac ;;
  native-export-csv)
    case "$request" in *'"sql"'*|*'"browse"'*) exit 1 ;; esac
    case "$request" in *'"schema":"app","name":"items","kind":"table"'*) /bin/cat "$directory/items-csv.frame" ;; *) exit 1 ;; esac ;;
  query)
    case "$request" in *'"sql_span"'*|*'"sql_cursor"'*) exit 1 ;; esac
    case "$request" in *'"sql":"SELECT id, name FROM plain ORDER BY id"'*) /bin/cat "$directory/query.json" ;; *) exit 1 ;; esac ;;
  explain)
    case "$request" in *'"sql_span"'*|*'"sql_cursor"'*) exit 1 ;; esac
    case "$request" in *'"sql":"SELECT id, name FROM plain ORDER BY id"'*) /bin/cat "$directory/explain.json" ;; *) exit 1 ;; esac ;;
  *) exit 1 ;;
esac
printf '%s\n' "$2" >> "$directory/operations"
"#,
    );
    for (file, reply) in [
        ("objects.json", captured::OBJECTS),
        ("sql-catalog.json", captured::SQL_CATALOG),
        ("open-items.json", captured::OPEN_ITEMS),
        ("structure-items.json", captured::STRUCTURE_ITEMS),
        ("query.json", captured::QUERY),
        ("explain.json", captured::EXPLAIN),
    ] {
        fs::write(fixture.path().join(file), format!("{reply}\n")).unwrap();
    }
    let rows = b"id,name\n1,bir\n";
    let mut frame = b"CYDBEXP1".to_vec();
    frame.extend(u32::try_from(rows.len()).unwrap().to_be_bytes());
    frame.extend(rows);
    frame.extend([0_u32.to_be_bytes(), 1_u32.to_be_bytes()].concat());
    fs::write(fixture.path().join("items-csv.frame"), frame).unwrap();
    let certificate = fixture.path().join("ca.pem");
    fs::write(&certificate, "-----BEGIN CERTIFICATE-----\nQUJD\n-----END CERTIFICATE-----\n").unwrap();
    let child = Command::new(staged_test)
        .args(["--exact", TEST, "--ignored", "--test-threads=1", "--nocapture"])
        .env("DATAFLECT_STATE_DIR", fixture.path().join("state"))
        .env("DATAFLECT_CONFIG_DIR", fixture.path().join("config"))
        .env("DATAFLECT_TEST_NATIVE_CLICKHOUSE_PORT", "8443")
        .env("DATAFLECT_TEST_NATIVE_CLICKHOUSE_PASSWORD", "synthetic-fixture-password")
        .env("DATAFLECT_TEST_NATIVE_CLICKHOUSE_CA", certificate)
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
        "verify-profile\nobjects\nsql-catalog\nopen-object\nnative-export-csv\nrelation-structure\nquery\nexplain\n",
    );
}
