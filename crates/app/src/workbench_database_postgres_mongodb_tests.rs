use super::*;
use gpui::VisualTestContext;

/// A MongoDB connection through the desktop: connect, open a collection of heterogeneous documents, filter it with a
/// JSON filter document, read its structure with MongoDB's own description, run a console command and its plan,
/// have a write refused, and find every SQL, write, recovery, comparison, session and relationship path absent.
#[gpui::test]
#[ignore = "requires the isolated MongoDB test companion"]
fn mongodb_desktop_opens_a_collection_and_runs_a_console_command(cx: &mut gpui::TestAppContext) {
    let fixture = |name| std::env::var(format!("DATAFLECT_TEST_NATIVE_MONGODB_{name}")).expect("MongoDB fixture variable");
    for name in ["DATAFLECT_STATE_DIR", "DATAFLECT_CONFIG_DIR"] {
        assert!(std::env::var_os(name).is_some_and(|path| PathBuf::from(path).is_absolute()), "fixture requires an isolated absolute {name}");
    }
    let address = format!("reader@127.0.0.1:{} admin", fixture("PORT"));
    let endpoint = Endpoint::parse_for(Engine::MongoDb, &address).expect("fixture endpoint");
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
            assert!(cx.debug_bounds(selector).is_none(), "{selector} must be absent for MongoDB");
        }
    };

    page.update_in(cx, |page, window, cx| page.prompt_postgres_address(Engine::MongoDb, window, cx));
    cx.run_until_parked();
    choose(cx, &address);
    assert_eq!(choices(cx), ["Use system trust store", "Choose a PEM CA certificate…"]);
    choose(cx, "Choose a PEM CA certificate");
    cx.simulate_path_selection(Some(vec![fixture("CA").into()]));
    cx.run_until_parked();
    choose(cx, &fixture("PASSWORD"));
    page.read_with(cx, |page, cx| {
        let session = page.postgres.session.as_ref().expect("MongoDB TLS connection");
        assert_eq!(session.endpoint, endpoint);
        assert_eq!(session.catalog.relations.len(), 10);
        assert!(session.catalog.relations.iter().any(|object| object.schema == "app" && object.name == "metrics" && object.kind == "time series"));
        assert!(!page.can_back_up_server());
        assert!(!page.can_restore_server());
        assert!(!page.can_open_session_activity(cx));
        assert!(!page.can_start_postgres_import(cx));
        assert!(!page.can_compare_remote_data(cx));
        assert!(page.postgres.schema_diagram_owner().is_none());
        assert_eq!(page.postgres.write_access_label(), "Read-only");
    });

    // A collection larger than a page continues after the last `_id` of the page before.
    click(cx, "database-open-object");
    choose(cx, "app.big");
    page.read_with(cx, |page, _| {
        let preview = page.postgres.session.as_ref().unwrap().data.preview.as_ref().expect("the first page");
        assert_eq!((preview.columns.len(), preview.rows.len(), preview.more_rows), (3, 50, true));
    });
    click(cx, "postgres-page-next");
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        assert_eq!(session.data.browse.request.page, 1);
        let preview = session.data.preview.as_ref().expect("the second page");
        assert_eq!(preview.rows[0][0], Cell::Text { value: "51".into(), complete: true });
    });

    click(cx, "database-open-object");
    assert!(choices(cx).iter().any(|label| label == "app.people"), "{:?}", choices(cx));
    choose(cx, "app.people");
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().expect("MongoDB session");
        assert!(session.data_active());
        let preview = session.data.preview.as_ref().expect("the collection's documents");
        assert_eq!(preview.columns, ["_id", "name", "age", "tags", "address", "email", "active"]);
        assert_eq!(preview.rows.len(), 4);
        assert_eq!(preview.rows[2][1], Cell::Null, "a field a document lacks is empty");
        assert!(!page.postgres_edit_allowed());
    });
    // Documents filter by a JSON filter document and sort by field; they are not edited and have no column filters.
    absent(cx, &["postgres-edit-data", "postgres-browse-filter", "postgres-filter-column-0"]);
    assert!(cx.debug_bounds("postgres-browse-sort").is_some());
    assert!(labels(cx).iter().any(|label| label.starts_with("JSON filter…")), "{:?}", labels(cx));
    click(cx, "postgres-browse-search");
    cx.simulate_input("[1]");
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    // An array is no filter: the picker stays open and says what a filter is.
    page.update_in(cx, |page, window, cx| {
        let picker = page.a11y_picker().expect("filter picker");
        let message = picker.read(cx).a11y_view(1, window).message.unwrap_or_default();
        assert!(message.starts_with("Enter one JSON object"), "{message}");
        picker.update(cx, |picker, cx| picker.set_query(String::new(), cx));
        window.refresh();
    });
    choose(cx, r#"{"age": {"$gte": 30}}"#);
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        assert_eq!(session.data.browse.request.search.as_deref(), Some(r#"{"age": {"$gte": 30}}"#));
        assert!(session.data.preview.is_some());
    });
    assert!(labels(cx).iter().any(|label| label.starts_with("Clear JSON filter")), "{:?}", labels(cx));
    click(cx, "postgres-data-actions");
    assert_eq!(choices(cx), ["Export…"]);
    choose(cx, "Export");
    assert!(labels(cx).iter().any(|label| label.contains("Export all matching documents")), "the export names the filter: {:?}", labels(cx));
    choose(cx, "CSV");
    assert!(cx.did_prompt_for_new_path(), "export did not request a destination");
    let exports = tempfile::tempdir().expect("export folder");
    let path = exports.path().join("people.csv");
    cx.simulate_new_path_selection(|_| Some(path.clone()));
    cx.run_until_parked();
    assert_eq!(std::fs::read_to_string(&path).expect("published MongoDB CSV"), "_id,name,age\n1,Ada,36\n2,Grace,85\n");

    click(cx, "postgres-structure-view");
    assert!(cx.debug_bounds("postgres-structure").is_some());
    page.read_with(cx, |page, _| {
        let snapshot = page.postgres.session.as_ref().unwrap().data.structure.snapshot.as_ref().expect("MongoDB structure");
        let details = snapshot.mongodb.as_ref().expect("MongoDB's description");
        assert_eq!((details.collection_type.as_str(), details.estimated_count, details.fields.len()), ("collection", Some(4), 7));
    });
    cx.simulate_resize(gpui::size(px(1100.), px(2400.)));
    cx.run_until_parked();
    let structure = labels(cx);
    assert!(structure.iter().any(|label| label.starts_with("Collection type · Collection")), "{structure:?}");
    assert!(structure.iter().any(|label| label.starts_with("Estimated count · 4 documents")), "{structure:?}");
    assert!(structure.iter().any(|label| label.starts_with("Fields sampled from · 4 documents")), "{structure:?}");
    assert!(structure.iter().any(|label| label.starts_with("age · int ×2, null ×1 · In 3 of 4 sampled documents")), "{structure:?}");
    assert!(!structure.iter().any(|label| label.contains("NOT NULL")), "{structure:?}");
    // A collection's indexes are shown, each key with its direction.
    assert!(structure.iter().any(|label| label.starts_with("age_name · Index · btree")), "{structure:?}");
    absent(
        cx,
        &["postgres-er-diagram", "postgres-structure-constraints", "postgres-compare-structure", "database-compare-schemas", "postgres-structure-definition"],
    );
    cx.simulate_resize(gpui::size(px(1100.), px(820.)));
    cx.run_until_parked();
    click(cx, "postgres-data-view");

    click(cx, "postgres-document-1");
    // A console, not a SQL editor: a plan, but no check, script or reviewed write.
    absent(cx, &["postgres-check-sql", "postgres-run-script", "postgres-sql-write-review"]);
    assert!(labels(cx).iter().any(|label| label.starts_with("Run command")), "{:?}", labels(cx));
    let set_line = |cx: &mut VisualTestContext, line: &str| {
        page.update_in(cx, |page, window, cx| {
            let field = &page.postgres.session.as_ref().unwrap().sql.field;
            field.update(cx, |field, cx| field.set_text(line, cx));
            window.focus(&field.focus_handle(cx));
        });
        cx.run_until_parked();
    };
    set_line(cx, "  db.people.countDocuments({})\n");
    click(cx, "postgres-run");
    page.read_with(cx, |page, _| {
        let sql = &page.postgres.session.as_ref().unwrap().sql;
        assert!(!sql.has_error_for_test());
        let (mode, result) = sql.preview_for_test().expect("console rows");
        assert_eq!(mode, SqlMode::Run);
        assert_eq!(result.columns, ["count"]);
        assert_eq!(result.rows.len(), 1);
    });
    // The console's rows export by running the same command again, as the companion received it.
    click(cx, "postgres-export");
    choose(cx, "JSON Lines");
    let path = exports.path().join("console.jsonl");
    cx.simulate_new_path_selection(|_| Some(path.clone()));
    cx.run_until_parked();
    assert_eq!(std::fs::read_to_string(&path).expect("published console rows"), "{\"count\":4}\n");
    set_line(cx, "db.people.find({})");
    click(cx, "postgres-explain");
    page.read_with(cx, |page, _| {
        let sql = &page.postgres.session.as_ref().unwrap().sql;
        assert!(!sql.has_error_for_test());
        let (mode, result) = sql.preview_for_test().expect("plan rows");
        assert_eq!(mode, SqlMode::Explain);
        assert_eq!(result.columns, ["plan"]);
    });
    set_line(cx, "db.people.drop()");
    click(cx, "postgres-run");
    page.read_with(cx, |page, _| assert!(page.postgres.session.as_ref().unwrap().sql.has_error_for_test(), "a write is refused"));
    assert!(labels(cx).iter().any(|label| label.starts_with("Dataflect runs only MongoDB reads")), "{:?}", labels(cx));
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        let suggestions: Vec<_> = session.completion.suggestions("db.people.agg", 13, false).into_iter().map(|item| item.insertion).collect();
        assert_eq!(suggestions, ["aggregate"]);
        assert!(session.completion.suggestions("SELECT * FROM us", 16, true).is_empty(), "no SQL completion");
    });
}

#[cfg(unix)]
#[test]
fn mongodb_mock_companion_exercises_native_desktop_workflow() {
    use super::super::driver::mongodb::captured;
    use std::fs;
    use std::process::Command;

    const TEST: &str = "workbench::database_glue::postgres::tests::mongodb::mongodb_desktop_opens_a_collection_and_runs_a_console_command";
    // The companion answers only MongoDB's read operations, each with the real companion's reply; any other request,
    // including a SQL catalog, a column filter or a sort, fails the run.
    let (fixture, staged_test) = super::sqlserver::stage_sqlserver_mock(
        r#"#!/bin/sh
set -eu
[ "$#" -eq 2 ] && [ "$1" = '--native-protocol=32' ] || exit 1
printf 'dataflect-database-driver native-protocol=32\n'
request=$(/bin/cat)
case "$request" in *'"engine":"mongodb","host":"127.0.0.1","port":27017,"database":"admin","user":"reader"'*'"read_only":true'*) ;; *) exit 1 ;; esac
case "$request" in *'"ssh_'*|*'"client_'*|*'"filters":[{'*|*'"sorts":[{'*) exit 1 ;; esac
directory=${0%/*}
people='"object":{"schema":"app","name":"people","kind":"collection"}'
big='"object":{"schema":"app","name":"big","kind":"collection"}'
case "$2" in
  verify-profile) printf '{"profile_verified":true}\n' ;;
  objects) /bin/cat "$directory/objects.json" ;;
  open-object)
    case "$request" in
      *"$people"*) /bin/cat "$directory/open-people.json" ;;
      *"$big"*'"page":1,"after":{"time":"{\"$numberInt\":\"50\"}","skip":0}'*) /bin/cat "$directory/open-big-1.json" ;;
      *"$big"*'"after"'*) exit 1 ;;
      *"$big"*) /bin/cat "$directory/open-big-0.json" ;;
      *) exit 1 ;;
    esac ;;
  relation-structure)
    case "$request" in *"$people"*) /bin/cat "$directory/structure-people.json" ;; *) exit 1 ;; esac ;;
  native-export-csv)
    case "$request" in *'"sql"'*) exit 1 ;; esac
    case "$request" in *"$people"*) ;; *) exit 1 ;; esac
    case "$request" in *'"search":"{\"age\": {\"$gte\": 30}}"'*) /bin/cat "$directory/people-csv.frame" ;; *) exit 1 ;; esac ;;
  native-export-jsonl)
    case "$request" in *'"object"'*|*'"browse"'*|*'"parameters"'*) exit 1 ;; esac
    case "$request" in *'"sql":"db.people.countDocuments({})"'*) /bin/cat "$directory/console-jsonl.frame" ;; *) exit 1 ;; esac ;;
  query)
    case "$request" in *'"sql_span"'*|*'"sql_cursor"'*|*'"parameters"'*) exit 1 ;; esac
    case "$request" in
      *'"sql":"db.people.countDocuments({})"'*) /bin/cat "$directory/count.json" ;;
      *'"sql":"db.people.drop()"'*) /bin/cat "$directory/refused.json" ;;
      *) exit 1 ;;
    esac ;;
  explain)
    case "$request" in *'"sql":"db.people.find({})"'*) /bin/cat "$directory/explain.json" ;; *) exit 1 ;; esac ;;
  *) exit 1 ;;
esac
printf '%s\n' "$2" >> "$directory/operations"
"#,
    );
    for (file, reply) in [
        ("objects.json", captured::OBJECTS),
        ("open-people.json", captured::OPEN_PEOPLE),
        ("open-big-0.json", captured::OPEN_BIG_0),
        ("open-big-1.json", captured::OPEN_BIG_1),
        ("structure-people.json", captured::STRUCTURE_PEOPLE),
        ("count.json", captured::QUERY_COUNT),
        ("explain.json", captured::EXPLAIN),
        ("refused.json", captured::REFUSED),
    ] {
        fs::write(fixture.path().join(file), format!("{reply}\n")).unwrap();
    }
    // The companion streams an export as `CYDBEXP1` frames: a length-prefixed chunk, then a zero length and the row
    // count.
    let frame = |rows: &[u8], count: u32| {
        let mut frame = b"CYDBEXP1".to_vec();
        frame.extend(u32::try_from(rows.len()).unwrap().to_be_bytes());
        frame.extend(rows);
        frame.extend([0_u32.to_be_bytes(), count.to_be_bytes()].concat());
        frame
    };
    fs::write(fixture.path().join("people-csv.frame"), frame(b"_id,name,age\n1,Ada,36\n2,Grace,85\n", 2)).unwrap();
    fs::write(fixture.path().join("console-jsonl.frame"), frame(b"{\"count\":4}\n", 1)).unwrap();
    let certificate = fixture.path().join("ca.pem");
    fs::write(&certificate, "-----BEGIN CERTIFICATE-----\nQUJD\n-----END CERTIFICATE-----\n").unwrap();
    let child = Command::new(staged_test)
        .args(["--exact", TEST, "--ignored", "--test-threads=1", "--nocapture"])
        .env("DATAFLECT_STATE_DIR", fixture.path().join("state"))
        .env("DATAFLECT_CONFIG_DIR", fixture.path().join("config"))
        .env("DATAFLECT_TEST_NATIVE_MONGODB_PORT", "27017")
        .env("DATAFLECT_TEST_NATIVE_MONGODB_PASSWORD", "synthetic-fixture-password")
        .env("DATAFLECT_TEST_NATIVE_MONGODB_CA", certificate)
        .output()
        .expect("run isolated GPUI test");
    assert!(
        child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
        "isolated GPUI test failed ({})\n{}\n{}",
        child.status,
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    // No SQL catalog, plan of the grid or relationships were asked for.
    assert_eq!(
        fs::read_to_string(fixture.path().join("operations")).unwrap(),
        "verify-profile\nobjects\nopen-object\nopen-object\nopen-object\nopen-object\nnative-export-csv\nrelation-structure\nquery\nnative-export-jsonl\nexplain\nquery\n"
    );
}
