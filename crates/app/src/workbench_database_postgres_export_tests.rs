use super::*;
use driver::{BrowseFilter, BrowseSort};
use serde_json::{Value, json};

#[gpui::test]
fn native_workspace_exports_filtered_rows_and_last_sql(cx: &mut gpui::TestAppContext) {
    let Ok(engine) = std::env::var("DATAFLECT_TEST_NATIVE_EXPORT_ENGINE") else {
        crate::test_sshd::skip_missing("native-server-export-fixture");
        return;
    };
    let (engine, prefix) = match engine.as_str() {
        "postgres" => (Engine::Postgres, "DATAFLECT_TEST_NATIVE_POSTGRES"),
        "mysql" => (Engine::Mysql, "DATAFLECT_TEST_NATIVE_MYSQL"),
        other => panic!("unexpected export fixture engine {other}"),
    };
    let fixture = |suffix| std::env::var(format!("{prefix}{suffix}")).unwrap();
    let endpoint = Endpoint::parse_for(engine, &fixture("")).unwrap();
    let ca = read_ca(Path::new(&fixture("_CA"))).unwrap();
    let root = PathBuf::from(std::env::var_os("DATAFLECT_TEST_NATIVE_EXPORT_ROOT").unwrap());
    assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some(), "use the scratch fixture state directory");
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| page.connect_postgres(endpoint, Some(ca), None, fixture("_PASSWORD"), window, cx));
    cx.run_until_parked();

    let click = |cx: &mut gpui::VisualTestContext, id: &'static str| {
        let center = cx.debug_bounds(id).unwrap_or_else(|| panic!("{id} is not available")).center();
        cx.simulate_click(center, gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let pick_destination = |cx: &mut gpui::VisualTestContext, format: &str| {
        if page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().data_active()) {
            click(cx, "postgres-data-actions");
            cx.simulate_input("Export");
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
        } else {
            click(cx, "postgres-export");
        }
        cx.simulate_input(format);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(cx.did_prompt_for_new_path(), "choosing {format} did not request a target file");
    };
    let export = |cx: &mut gpui::VisualTestContext, format: &str, name: &str| {
        pick_destination(cx, format);
        let path = root.join(name);
        cx.simulate_new_path_selection(|_| Some(path.clone()));
        cx.run_until_parked();
        path
    };
    let note = |cx: &gpui::VisualTestContext| page.read_with(cx, |page, _| page.postgres.notice.as_ref().map(|notice| notice.label().to_owned()));
    let browse = BrowseRequest {
        search: Some("%_".into()),
        filters: [("group_name", "bLuE")].into_iter().map(|(column, value)| BrowseFilter { column: column.into(), value: value.into() }).collect(),
        sorts: [("priority", true), ("weight", false), ("id", false)]
            .into_iter()
            .map(|(column, descending)| BrowseSort { column: column.into(), descending })
            .collect(),
        page: 1,
        ..BrowseRequest::default()
    };
    let load = |cx: &mut gpui::VisualTestContext, suffix, kind: &str| {
        let name = fixture(suffix);
        let (schema, name) = name.split_once('.').unwrap();
        let relation = RemoteRelation { schema: schema.into(), name: name.into(), kind: kind.into() };
        page.update_in(cx, |page, window, cx| page.open_postgres_relation(relation, window, cx));
        cx.run_until_parked();
        let (connection, tab) = page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().data_identity());
        page.update_in(cx, |page, window, cx| page.request_postgres_browse(connection, tab, browse.clone(), window, cx));
        cx.run_until_parked();
        page.read_with(cx, |page, _| {
            let (request, preview) = page.active_postgres_browse(connection, tab).unwrap();
            assert_eq!(request, &browse);
            assert_eq!(preview.rows.len(), 11);
        });
        (connection, tab)
    };

    let (connection, tab) = load(cx, "_EXPORT_RELATION", "table");
    pick_destination(cx, "JSON Lines");
    cx.simulate_new_path_selection(|_| None);
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| !page.choosing_file && !page.postgres.running()));

    let jsonl = export(cx, "JSON Lines", "table").with_extension("jsonl");
    let contents = std::fs::read_to_string(jsonl).unwrap_or_else(|error| panic!("export failed: {error} {:?}", note(cx)));
    let json_rows = |contents: &str| contents.lines().map(|line| serde_json::from_str::<Value>(line).unwrap()).collect::<Vec<_>>();
    let records = json_rows(&contents);
    assert_eq!(records.len(), 61);
    let order = |row: &Value| (-row["priority"].as_i64().unwrap(), row["weight"].as_i64().unwrap(), row["id"].as_i64().unwrap());
    assert!(records.windows(2).all(|pair| order(&pair[0]) < order(&pair[1])));
    let row = |id| records.iter().find(|row| row["id"] == json!(id)).unwrap();
    assert_eq!(row(1)["payload"], json!({"$binary": "AP+A"}));
    assert_eq!(row(2)["label"], Value::Null);
    assert_eq!(row(3)["label"], "");
    assert_eq!(row(3)["payload"], json!({"$binary": ""}));
    assert!(contents.contains("1234567890123456789012345.12345678901234567890"));
    assert_eq!(note(cx).as_deref(), Some("Exported 61 rows."));
    assert!(page.read_with(cx, |page, _| page.active_postgres_browse(connection, tab).is_some_and(|(request, _)| request == &browse)));

    // A source error after writing some temporary output cannot publish a partial file.
    let unsupported = export(cx, "CSV", "binary.csv");
    assert!(!unsupported.exists());
    assert!(page.read_with(cx, |page, _| page.postgres.notice.as_ref().is_some_and(Notice::is_error)));

    let (connection, tab) = load(cx, "_EXPORT_CSV_RELATION", "view");
    let csv = export(cx, "CSV", "filtered.csv");
    let csv = std::fs::read_to_string(csv).unwrap_or_else(|error| panic!("export failed: {error} {:?}", note(cx)));
    assert!(csv.starts_with("id,group_name,marker,priority,weight,label,amount"));
    assert!(csv.contains(",\\N,") && csv.contains(",\\E,") && csv.contains(",'=1+1,"));
    assert_eq!(note(cx).as_deref(), Some("Exported 61 rows."));

    let empty =
        BrowseRequest { filters: vec![BrowseFilter { column: "marker".into(), value: "__dataflect_no_matching_row__".into() }], page: 0, ..browse.clone() };
    page.update_in(cx, |page, window, cx| page.request_postgres_browse(connection, tab, empty.clone(), window, cx));
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| {
        page.active_postgres_browse(connection, tab).is_some_and(|(request, preview)| request == &empty && preview.rows.is_empty() && !preview.more_rows)
    }));
    assert!(cx.debug_bounds("postgres-preview-status").is_some(), "empty filtered Data has a status");
    click(cx, "postgres-data-actions");
    assert_eq!(page.read_with(cx, |page, cx| page.postgres.picker.as_ref().unwrap().picker.read(cx).labels()), ["Export…"]);
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();

    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    cx.run_until_parked();
    click(cx, "postgres-document-1");
    page.update_in(cx, |page, _, cx| {
        let field = &page.postgres.session.as_ref().unwrap().sql.field;
        field.update(cx, |field, cx| field.set_text("SELECT 123 AS original_value", cx));
    });
    cx.run_until_parked();
    click(cx, "postgres-run");
    page.update_in(cx, |page, _, cx| {
        let field = &page.postgres.session.as_ref().unwrap().sql.field;
        field.update(cx, |field, cx| field.set_text("SELECT 999 AS unsaved_draft", cx));
    });
    cx.run_until_parked();
    let query = export(cx, "JSON Lines", "query.jsonl");
    assert_eq!(json_rows(&std::fs::read_to_string(&query).unwrap()), [json!({"original_value": 123})]);
    std::fs::write(&query, "existing file").unwrap();
    export(cx, "JSON Lines", "query.jsonl");
    assert_eq!(std::fs::read(&query).unwrap(), b"existing file");
    assert!(page.read_with(cx, |page, cx| {
        page.postgres.session.as_ref().unwrap().sql.field.read(cx).text() == "SELECT 999 AS unsaved_draft"
            && matches!(page.postgres.notice, Some(Notice::ExportDestinationExists))
    }));

    let cancelled = root.join("cancelled.jsonl");
    page.update_in(cx, |page, window, cx| {
        let intent = Intent::snapshot(page.postgres.session.as_ref().unwrap()).unwrap();
        page.start_postgres_export(intent, ExportFormat::JsonLines, cancelled.clone(), None, window, cx);
        assert!(page.postgres.exporting() && page.postgres.can_cancel());
        page.open_postgres_probe(window, cx);
        assert!(page.postgres.exporting() && !page.postgres.can_cancel());
    });
    cx.run_until_parked();
    assert_eq!(note(cx).as_deref(), Some("Export cancelled."));
    assert!(!cancelled.exists());
    assert_eq!(std::fs::read(&query).unwrap(), b"existing file");
    assert!(!std::fs::read_dir(&root).unwrap().any(|entry| entry.unwrap().file_name().to_string_lossy().starts_with(".dataflect-export")));

    let retried = export(cx, "JSON Lines", "cancelled.jsonl");
    assert_eq!(retried, cancelled);
    assert_eq!(json_rows(&std::fs::read_to_string(retried).unwrap()), [json!({"original_value": 123})]);
    assert_eq!(note(cx).as_deref(), Some("Exported 1 row."));
    assert_eq!(std::fs::read(query).unwrap(), b"existing file");
}
