use super::*;
use gpui::VisualTestContext;

/// A Redis connection through the desktop: connect, open a hash key, read its structure with Redis's own description,
/// run a console command and have a write refused, and find every SQL, write, recovery, comparison, session and
/// relationship path absent.
#[gpui::test]
#[ignore = "requires the isolated Redis test companion"]
fn redis_desktop_opens_a_hash_and_runs_a_console_command(cx: &mut gpui::TestAppContext) {
    let fixture = |name| std::env::var(format!("DATAFLECT_TEST_NATIVE_REDIS_{name}")).expect("Redis fixture variable");
    for name in ["DATAFLECT_STATE_DIR", "DATAFLECT_CONFIG_DIR"] {
        assert!(std::env::var_os(name).is_some_and(|path| PathBuf::from(path).is_absolute()), "fixture requires an isolated absolute {name}");
    }
    let address = format!("reader@127.0.0.1:{} 0", fixture("PORT"));
    let endpoint = Endpoint::parse_for(Engine::Redis, &address).expect("fixture endpoint");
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
            assert!(cx.debug_bounds(selector).is_none(), "{selector} must be absent for Redis");
        }
    };

    page.update_in(cx, |page, window, cx| page.prompt_postgres_address(Engine::Redis, window, cx));
    cx.run_until_parked();
    choose(cx, &address);
    assert_eq!(choices(cx), ["Use system trust store", "Choose a PEM CA certificate…"]);
    choose(cx, "Choose a PEM CA certificate");
    cx.simulate_path_selection(Some(vec![fixture("CA").into()]));
    cx.run_until_parked();
    choose(cx, &fixture("PASSWORD"));
    page.read_with(cx, |page, cx| {
        let session = page.postgres.session.as_ref().expect("Redis TLS connection");
        assert_eq!(session.endpoint, endpoint);
        assert_eq!(session.catalog.relations.len(), 6);
        assert!(session.catalog.relations.iter().any(|key| key.schema == "0" && key.name == "user:1" && key.kind == "hash"));
        assert!(session.catalog.relations.iter().any(|key| key.schema == "3" && key.name == "other"));
        assert!(!page.can_back_up_server());
        assert!(!page.can_restore_server());
        assert!(!page.can_open_session_activity(cx));
        assert!(!page.can_start_postgres_import(cx));
        assert!(!page.can_compare_remote_data(cx));
        assert!(page.postgres.schema_diagram_owner().is_none());
        assert_eq!(page.postgres.write_access_label(), "Read-only");
    });

    click(cx, "database-open-object");
    assert!(choices(cx).iter().any(|label| label == "0.user:1"), "{:?}", choices(cx));
    choose(cx, "0.user:1");
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().expect("Redis session");
        assert!(session.data_active());
        let preview = session.data.preview.as_ref().expect("the hash's fields");
        assert_eq!(preview.columns, ["field", "value"]);
        assert_eq!(preview.rows.len(), 2);
        assert!(!page.postgres_edit_allowed());
    });
    // A key's value is paged as the server holds it: no search, sort, filter or edit.
    absent(cx, &["postgres-edit-data", "postgres-browse-search", "postgres-browse-sort", "postgres-browse-filter", "postgres-filter-column-0"]);
    assert!(cx.debug_bounds("postgres-page-next").is_some());
    click(cx, "postgres-data-actions");
    assert_eq!(choices(cx), ["Export…"]);
    choose(cx, "Export");
    assert!(labels(cx).iter().any(|label| label.contains("Export the whole key")), "the export names the key: {:?}", labels(cx));
    choose(cx, "CSV");
    assert!(cx.did_prompt_for_new_path(), "export did not request a destination");
    let exports = tempfile::tempdir().expect("export folder");
    let path = exports.path().join("hash.csv");
    cx.simulate_new_path_selection(|_| Some(path.clone()));
    cx.run_until_parked();
    assert_eq!(std::fs::read_to_string(&path).expect("published Redis CSV"), "field,value\nname,Ada\nlang,şema\n");

    click(cx, "postgres-structure-view");
    assert!(cx.debug_bounds("postgres-structure").is_some());
    page.read_with(cx, |page, _| {
        let snapshot = page.postgres.session.as_ref().unwrap().data.structure.snapshot.as_ref().expect("Redis structure");
        let details = snapshot.redis.as_ref().expect("Redis's description");
        assert_eq!((details.redis_type.as_str(), details.length), ("hash", Some(2)));
    });
    cx.simulate_resize(gpui::size(px(1100.), px(2000.)));
    cx.run_until_parked();
    let structure = labels(cx);
    assert!(structure.iter().any(|label| label.starts_with("Key type · hash")), "{structure:?}");
    assert!(structure.iter().any(|label| label.starts_with("Encoding · listpack")), "{structure:?}");
    assert!(structure.iter().any(|label| label.starts_with("Time to live · Does not expire")), "{structure:?}");
    assert!(structure.iter().any(|label| label.starts_with("Length · 2 elements")), "{structure:?}");
    assert!(!structure.iter().any(|label| label.contains("NOT NULL")), "{structure:?}");
    absent(
        cx,
        &["postgres-er-diagram", "postgres-structure-constraints", "postgres-structure-indexes", "postgres-compare-structure", "database-compare-schemas"],
    );
    cx.simulate_resize(gpui::size(px(1100.), px(820.)));
    cx.run_until_parked();
    click(cx, "postgres-data-view");

    click(cx, "postgres-document-1");
    // A console, not a SQL editor: no plan, check, script or reviewed write.
    absent(cx, &["postgres-explain", "postgres-check-sql", "postgres-run-script", "postgres-sql-write-review"]);
    assert!(labels(cx).iter().any(|label| label.starts_with("Run command")), "{:?}", labels(cx));
    let set_line = |cx: &mut VisualTestContext, line: &str| {
        page.update_in(cx, |page, window, cx| {
            let field = &page.postgres.session.as_ref().unwrap().sql.field;
            field.update(cx, |field, cx| field.set_text(line, cx));
            window.focus(&field.focus_handle(cx));
        });
        cx.run_until_parked();
    };
    set_line(cx, "  HGETALL user:1\n");
    click(cx, "postgres-run");
    page.read_with(cx, |page, _| {
        let sql = &page.postgres.session.as_ref().unwrap().sql;
        assert!(!sql.has_error_for_test());
        let (mode, result) = sql.preview_for_test().expect("console rows");
        assert_eq!(mode, SqlMode::Run);
        assert_eq!(result.columns, ["key", "value"]);
        assert_eq!(result.rows.len(), 2);
    });
    // The console's rows export by running the same command again, as the companion received it.
    click(cx, "postgres-export");
    choose(cx, "JSON Lines");
    let path = exports.path().join("console.jsonl");
    cx.simulate_new_path_selection(|_| Some(path.clone()));
    cx.run_until_parked();
    assert_eq!(std::fs::read_to_string(&path).expect("published console rows"), "{\"key\":\"name\",\"value\":\"Ada\"}\n");
    set_line(cx, "SET user:1 x");
    click(cx, "postgres-run");
    page.read_with(cx, |page, _| assert!(page.postgres.session.as_ref().unwrap().sql.has_error_for_test(), "a write is refused"));
    assert!(labels(cx).iter().any(|label| label.starts_with("Dataflect runs only Redis commands that read")), "{:?}", labels(cx));
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        let suggestions: Vec<_> = session.completion.suggestions("hge", 3, false).into_iter().map(|item| item.insertion).collect();
        assert_eq!(suggestions, ["HGET", "HGETALL"]);
        assert!(session.completion.suggestions("SELECT * FROM us", 16, true).is_empty(), "no SQL completion");
    });
}

#[cfg(unix)]
#[test]
fn redis_mock_companion_exercises_native_desktop_workflow() {
    use super::super::driver::redis::captured;
    use std::fs;
    use std::process::Command;

    const TEST: &str = "workbench::database_glue::postgres::tests::redis::redis_desktop_opens_a_hash_and_runs_a_console_command";
    // The companion answers only Redis's read operations, each with the real companion's reply; any other request,
    // including a SQL catalog, a plan or a browse rule, fails the run.
    let (fixture, staged_test) = super::sqlserver::stage_sqlserver_mock(
        r#"#!/bin/sh
set -eu
[ "$#" -eq 2 ] && [ "$1" = '--native-protocol=32' ] || exit 1
printf 'dataflect-database-driver native-protocol=32\n'
request=$(/bin/cat)
case "$request" in *'"engine":"redis","host":"127.0.0.1","port":6379,"database":"0","user":"reader"'*'"read_only":true'*) ;; *) exit 1 ;; esac
case "$request" in *'"ssh_'*|*'"client_'*|*'"filters":[{'*|*'"sorts":[{'*|*'"search":"'*) exit 1 ;; esac
directory=${0%/*}
case "$2" in
  verify-profile) printf '{"profile_verified":true}\n' ;;
  objects) /bin/cat "$directory/objects.json" ;;
  open-object)
    case "$request" in *'"object":{"schema":"0","name":"user:1","kind":"hash"}'*) /bin/cat "$directory/open-hash.json" ;; *) exit 1 ;; esac ;;
  relation-structure)
    case "$request" in *'"object":{"schema":"0","name":"user:1","kind":"hash"}'*) /bin/cat "$directory/structure-hash.json" ;; *) exit 1 ;; esac ;;
  native-export-csv)
    case "$request" in *'"sql"'*|*'"browse"'*) exit 1 ;; esac
    case "$request" in *'"object":{"schema":"0","name":"user:1","kind":"hash"}'*) /bin/cat "$directory/hash-csv.frame" ;; *) exit 1 ;; esac ;;
  native-export-jsonl)
    case "$request" in *'"object"'*|*'"browse"'*|*'"parameters"'*) exit 1 ;; esac
    case "$request" in *'"sql":"HGETALL user:1"'*) /bin/cat "$directory/console-jsonl.frame" ;; *) exit 1 ;; esac ;;
  query)
    case "$request" in *'"sql_span"'*|*'"sql_cursor"'*|*'"parameters"'*) exit 1 ;; esac
    case "$request" in
      *'"sql":"HGETALL user:1"'*) /bin/cat "$directory/query.json" ;;
      *'"sql":"SET user:1 x"'*) /bin/cat "$directory/refused.json" ;;
      *) exit 1 ;;
    esac ;;
  *) exit 1 ;;
esac
printf '%s\n' "$2" >> "$directory/operations"
"#,
    );
    for (file, reply) in [
        ("objects.json", captured::OBJECTS),
        ("open-hash.json", captured::OPEN_HASH),
        ("structure-hash.json", captured::STRUCTURE_HASH),
        ("query.json", captured::QUERY_HASH),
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
    fs::write(fixture.path().join("hash-csv.frame"), frame("field,value\nname,Ada\nlang,şema\n".as_bytes(), 2)).unwrap();
    fs::write(fixture.path().join("console-jsonl.frame"), frame(b"{\"key\":\"name\",\"value\":\"Ada\"}\n", 1)).unwrap();
    let certificate = fixture.path().join("ca.pem");
    fs::write(&certificate, "-----BEGIN CERTIFICATE-----\nQUJD\n-----END CERTIFICATE-----\n").unwrap();
    let child = Command::new(staged_test)
        .args(["--exact", TEST, "--ignored", "--test-threads=1", "--nocapture"])
        .env("DATAFLECT_STATE_DIR", fixture.path().join("state"))
        .env("DATAFLECT_CONFIG_DIR", fixture.path().join("config"))
        .env("DATAFLECT_TEST_NATIVE_REDIS_PORT", "6379")
        .env("DATAFLECT_TEST_NATIVE_REDIS_PASSWORD", "synthetic-fixture-password")
        .env("DATAFLECT_TEST_NATIVE_REDIS_CA", certificate)
        .output()
        .expect("run isolated GPUI test");
    assert!(
        child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
        "isolated GPUI test failed ({})\n{}\n{}",
        child.status,
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    // No SQL catalog, plan or relationships were asked for.
    assert_eq!(
        fs::read_to_string(fixture.path().join("operations")).unwrap(),
        "verify-profile\nobjects\nopen-object\nnative-export-csv\nrelation-structure\nquery\nnative-export-jsonl\nquery\n"
    );
}
