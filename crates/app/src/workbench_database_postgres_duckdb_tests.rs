use super::*;
use gpui::VisualTestContext;

fn open_database_page(cx: &mut gpui::TestAppContext) -> (Entity<DatabasePage>, &mut VisualTestContext) {
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    (page, cx)
}

fn choose(cx: &mut VisualTestContext, value: &str) {
    cx.simulate_input(value);
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
}

fn file_unavailable() -> Notice {
    Notice::Failed(driver::ProbeError::ReadIssue(driver::ReadIssue::FileUnavailable))
}

/// Only a regular file is a DuckDB endpoint, named by its canonical path; a link to one, a folder and a relative path
/// are not.
#[cfg(unix)]
#[test]
fn duckdb_file_choice_names_only_a_regular_file_by_its_canonical_path() {
    let directory = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(directory.path()).unwrap();
    let file = root.join("shop.duckdb");
    std::fs::write(&file, b"fixture").unwrap();
    let endpoint = duckdb_file::duckdb_endpoint(&file).expect("a regular file opens");
    assert_eq!(endpoint.path(), file.to_str());
    assert!(endpoint.validated());
    // The path is made canonical: a `..` on the way is resolved, not passed on.
    std::fs::create_dir(root.join("nested")).unwrap();
    let indirect = root.join("nested").join("..").join("shop.duckdb");
    assert_eq!(duckdb_file::duckdb_endpoint(&indirect).unwrap().path(), file.to_str());
    let link = root.join("link.duckdb");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    assert!(duckdb_file::duckdb_endpoint(&link).is_none(), "a link is refused even when it leads to a regular file");
    assert!(duckdb_file::duckdb_endpoint(&root.join("nested")).is_none(), "a folder is refused");
    assert!(duckdb_file::duckdb_endpoint(&root.join("missing.duckdb")).is_none());
    assert!(duckdb_file::duckdb_endpoint(Path::new("shop.duckdb")).is_none(), "a relative path is refused");
}

/// Choosing DuckDB as the engine opens a file prompt rather than the server form; a link, a folder or a relative path
/// chosen there is refused with the file notice, and nothing asks for a password or TLS trust.
#[cfg(unix)]
#[gpui::test]
fn duckdb_engine_choice_prompts_for_a_file_and_refuses_links_and_folders(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let (page, cx) = open_database_page(cx);
    let directory = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(directory.path()).unwrap();
    let file = root.join("shop.duckdb");
    std::fs::write(&file, b"fixture").unwrap();
    let link = root.join("link.duckdb");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    let folder = root.join("folder.duckdb");
    std::fs::create_dir(&folder).unwrap();

    for chosen in [link, folder, PathBuf::from("relative.duckdb")] {
        page.update_in(cx, |page, window, cx| page.prompt_database_engine(window, cx));
        cx.run_until_parked();
        choose(cx, "DuckDB");
        page.read_with(cx, |page, _| {
            assert!(page.choosing_file, "choosing DuckDB asks for a file");
            assert!(!page.postgres.connection_form_is_open(), "DuckDB has no server form");
            assert!(page.postgres.picker.is_none());
        });
        cx.simulate_path_selection(Some(vec![chosen.clone()]));
        cx.run_until_parked();
        page.read_with(cx, |page, _| {
            assert!(!page.choosing_file);
            assert!(page.postgres.session.is_none(), "{chosen:?} must not connect");
            assert!(!page.postgres.running());
            assert_eq!(page.postgres.notice.as_ref().map(Notice::label), Some(file_unavailable().label()), "{chosen:?}");
            assert!(page.postgres.picker.is_none(), "no password or trust prompt follows");
        });
    }
    // Dismissing the prompt changes nothing.
    page.update_in(cx, |page, window, cx| page.open_database_connection_form(Engine::DuckDb, window, cx));
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.choosing_file));
    cx.simulate_path_selection(None);
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        assert!(!page.choosing_file && page.postgres.session.is_none() && !page.postgres.connection_form_is_open());
    });
}

/// A DuckDB session names its file, says it reads it locally and read-only, offers no save, write, recovery,
/// comparison, session or relationship path, and keeps the saved SQL of each file apart.
#[gpui::test]
fn duckdb_session_is_a_local_read_only_file(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let (page, cx) = open_database_page(cx);
    cx.simulate_resize(gpui::size(px(1100.), px(820.)));
    let scope = page.update_in(cx, |page, window, cx| {
        let mut connect = |path: &str| {
            let relations = vec![driver::RemoteRelation { schema: "main".into(), name: "items".into(), kind: "table".into() }];
            let catalog = driver::RemoteCatalog { relations, more: false, timescale: Vec::new() };
            let endpoint = Endpoint::duckdb(Path::new(path)).unwrap();
            page.postgres.session = Some(workspace::Session::new(endpoint, None, String::new(), catalog, None, window, cx));
            match page.postgres.saved_query_owner().unwrap() {
                SavedQueryOwner::Remote { scope_key, .. } => scope_key,
                _ => panic!("expected a remote saved query scope"),
            }
        };
        let other = connect("/data/other.duckdb");
        let scope = connect("/data/shop.duckdb");
        assert_ne!(scope, other, "two files keep their saved SQL apart");
        assert_eq!(scope, connect("/data/shop.duckdb"));
        cx.notify();
        scope
    });
    assert!(scope.starts_with("endpoint/"));
    cx.run_until_parked();
    page.read_with(cx, |page, cx| {
        let postgres = &page.postgres;
        assert_eq!(postgres.connection_label(), Some("shop.duckdb"));
        assert_eq!(postgres.connection_path(), Some("/data/shop.duckdb"));
        assert_eq!(postgres.engine_label(), Some("DuckDB"));
        assert_eq!(postgres.connection_security(), Some(("Local file", "Opened read-only".to_owned())));
        assert_eq!(postgres.write_access_label(), "Read-only");
        assert!(!postgres.unsaved() && !postgres.can_save(), "a DuckDB file is never saved");
        assert!(!postgres.reviewed_writes_available());
        assert!(postgres.ssh_label().is_none());
        assert!(postgres.schema_diagram_owner().is_none());
        assert!(postgres.design_scope().is_none());
        assert!(!page.can_back_up_server());
        assert!(!page.can_restore_server());
        assert!(!page.can_open_session_activity(cx));
        assert!(!page.can_start_postgres_import(cx));
        assert!(!page.can_start_sqlite_transfer(cx));
        assert!(!page.can_compare_remote_data(cx));
        assert!(!page.postgres_edit_allowed());
        // Scripts, the compare button and schema snapshots (which schema comparison and migration both start from)
        // are offered only for engines that support them; DuckDB is not one.
        assert!(!Engine::DuckDb.supports_full_workspace());
        assert!(!driver::supports_schema_snapshot(Engine::DuckDb));
        assert!(!page.can_compare_diagram_table("main", "items", cx));
        assert!(!page.can_open_schema_diagram(cx));
    });
    // A comparison asked for anyway, from the menu or a shortcut, starts nothing.
    page.update_in(cx, |page, window, cx| page.pick_database_comparison(window, cx));
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        assert!(page.postgres.picker.is_none() && !page.postgres.running() && !page.postgres.comparison_open());
    });
    // The server connection form never opens for DuckDB: asking for it chooses a file instead.
    page.update_in(cx, |page, window, cx| page.open_database_connection_form(Engine::DuckDb, window, cx));
    cx.run_until_parked();
    page.read_with(cx, |page, _| assert!(page.postgres.connection_form.is_none() && page.choosing_file));
    cx.simulate_path_selection(None);
    cx.run_until_parked();
    page.read_with(cx, |page, _| assert!(!page.choosing_file));
    assert!(cx.debug_bounds("postgres-save-profile").is_none(), "no save button for a file");
    assert!(cx.debug_bounds("database-connection-security").is_some());
    // Saving is refused even when asked for directly.
    page.update_in(cx, |page, window, cx| page.prompt_save_postgres(window, cx));
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.postgres.picker.is_none()));
}

/// A DuckDB file through the desktop: choose it, connect, browse a table of every type and then a plain table, export
/// that one, read its structure, run and explain a query, and find every save, write, recovery, comparison, session,
/// relationship and SSH path absent.
#[gpui::test]
#[ignore = "requires the isolated DuckDB test companion"]
fn duckdb_desktop_opens_a_file_and_browses_read_only(cx: &mut gpui::TestAppContext) {
    use super::super::driver::duckdb::captured;

    let fixture = |name| std::env::var(format!("DATAFLECT_TEST_NATIVE_DUCKDB_{name}")).expect("DuckDB fixture variable");
    for name in ["DATAFLECT_STATE_DIR", "DATAFLECT_CONFIG_DIR"] {
        assert!(std::env::var_os(name).is_some_and(|path| PathBuf::from(path).is_absolute()), "fixture requires an isolated absolute {name}");
    }
    let file = PathBuf::from(fixture("FILE"));
    let endpoint = Endpoint::duckdb(&file).expect("fixture endpoint");
    let _english = crate::i18n::LangGuard::set("en");
    let (page, cx) = open_database_page(cx);
    cx.simulate_resize(gpui::size(px(1100.), px(820.)));
    let click = |cx: &mut VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let choices = |cx: &mut VisualTestContext| {
        page.update_in(cx, |page, window, cx| {
            let picker = page.a11y_picker().expect("picker");
            picker.read(cx).a11y_view(30, window).rows.into_iter().map(|(label, _)| label).collect::<Vec<_>>()
        })
    };
    let absent = |cx: &mut VisualTestContext, selectors: &[&'static str]| {
        for selector in selectors {
            assert!(cx.debug_bounds(selector).is_none(), "{selector} must be absent for DuckDB");
        }
    };

    // The connections menu offers the file, read-only.
    page.update_in(cx, |page, window, cx| page.open_postgres_probe(window, cx));
    cx.run_until_parked();
    assert!(choices(cx).iter().any(|label| label == "Open DuckDB file…"), "{:?}", choices(cx));
    choose(cx, "Open DuckDB file");
    assert!(page.read_with(cx, |page, _| page.choosing_file));
    cx.simulate_path_selection(Some(vec![file.clone()]));
    cx.run_until_parked();
    page.read_with(cx, |page, cx| {
        assert!(page.postgres.picker.is_none(), "no password or trust prompt");
        let session = page.postgres.session.as_ref().expect("DuckDB connection");
        assert_eq!(session.endpoint, endpoint);
        assert!(session.password.is_empty() && session.ca.is_none() && session.profile.is_none());
        assert!(session.catalog.relations.iter().any(|item| item.schema == "main" && item.name == "item_names" && item.kind == "view"));
        assert_eq!(page.postgres.connection_label(), Some("shop.duckdb"));
        assert_eq!(page.postgres.write_access_label(), "Read-only");
        assert!(!page.can_back_up_server());
        assert!(!page.can_restore_server());
        assert!(!page.can_open_session_activity(cx));
        assert!(!page.can_start_postgres_import(cx));
        assert!(!page.can_compare_remote_data(cx));
        assert!(page.postgres.schema_diagram_owner().is_none());
    });
    absent(cx, &["postgres-save-profile"]);

    // Every DuckDB type the companion renders reaches the grid: extreme values, then zero, an empty blob, NaN,
    // infinities and a null.
    click(cx, "database-open-object");
    choose(cx, "main.kinds");
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().expect("DuckDB session");
        assert!(session.data_active());
        let preview = session.data.preview.as_ref().expect("DuckDB rows");
        assert_eq!(preview.columns.len(), 27);
        assert_eq!(preview.rows.len(), 2);
        assert_eq!(preview.rows[1][16], database::Cell::Blob { prefix: Vec::new(), length: 0 });
        assert_eq!(preview.rows[1][26], database::Cell::Null);
        assert!(!page.postgres_edit_allowed());
    });
    click(cx, "database-open-object");
    choose(cx, "main.items");
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().expect("DuckDB session");
        let preview = session.data.preview.as_ref().expect("DuckDB rows");
        assert_eq!(preview.columns, ["id", "name", "price", "twice"]);
        assert_eq!(preview.rows.len(), 3);
        assert!(!page.postgres_edit_allowed());
    });
    absent(cx, &["postgres-edit-data"]);
    // Rows copy as text, never as SQL INSERT statements DuckDB would read back differently.
    page.update(cx, |page, cx| {
        assert!(page.copy_grid_rows(copy_rows::Format::Tsv, cx));
        assert!(!page.copy_grid_rows(copy_rows::Format::SqlInsert, cx));
    });
    click(cx, "postgres-data-actions");
    assert_eq!(choices(cx), ["Export…"]);
    choose(cx, "Export");
    choose(cx, "CSV");
    assert!(cx.did_prompt_for_new_path(), "export did not request a destination");
    let exports = tempfile::tempdir().expect("export folder");
    let path = exports.path().join("items.csv");
    cx.simulate_new_path_selection(|_| Some(path.clone()));
    cx.run_until_parked();
    assert_eq!(std::fs::read_to_string(&path).expect("published DuckDB CSV"), captured::ITEMS_CSV);

    click(cx, "postgres-structure-view");
    assert!(cx.debug_bounds("postgres-structure").is_some());
    page.read_with(cx, |page, _| {
        let snapshot = page.postgres.session.as_ref().unwrap().data.structure.snapshot.as_ref().expect("DuckDB structure");
        assert!(snapshot.columns.iter().any(|column| column.name == "twice" && column.generated));
        assert!(snapshot.indexes.iter().all(|index| index.method == "ART"));
    });
    // No foreign keys to draw, nothing to compare or migrate.
    absent(cx, &["postgres-er-diagram", "postgres-compare-structure", "database-compare-schemas", "postgres-apply-migration"]);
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
    set_sql(cx, "SELECT id, name FROM items ORDER BY id");
    click(cx, "postgres-run");
    page.read_with(cx, |page, _| {
        let (mode, result) = page.postgres.session.as_ref().unwrap().sql.preview_for_test().expect("query rows");
        assert_eq!(mode, SqlMode::Run);
        assert_eq!(result.columns, ["id", "name"]);
        assert_eq!(result.rows.len(), 3);
    });
    set_sql(cx, "SELECT * FROM items WHERE id = 1");
    click(cx, "postgres-explain");
    page.read_with(cx, |page, _| {
        let (mode, result) = page.postgres.session.as_ref().unwrap().sql.preview_for_test().expect("plan rows");
        assert_eq!(mode, SqlMode::Explain);
        assert_eq!(result.columns, ["explain"], "DuckDB's plan shows as its text rows");
        assert_eq!(result.rows.len(), 16);
    });
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        // Relations of `main` are offered by their name and inserted qualified, as PostgreSQL's are.
        for (input, expected) in [("SELECT * FROM ite", r#""main"."items""#), ("SELECT * FROM other.it", r#""other"."items""#)] {
            let suggestions = session.completion.suggestions(input, input.len(), true);
            assert!(
                suggestions.iter().any(|item| item.insertion == expected),
                "{input}: the completion catalog offers {:?}",
                suggestions.iter().map(|item| item.insertion.as_str()).collect::<Vec<_>>()
            );
        }
    });
}

#[cfg(unix)]
#[test]
fn duckdb_mock_companion_exercises_native_desktop_workflow() {
    use super::super::driver::duckdb::captured;
    use std::fs;
    use std::process::Command;

    const TEST: &str = "workbench::database_glue::postgres::tests::duckdb::duckdb_desktop_opens_a_file_and_browses_read_only";
    // The companion answers only DuckDB's read operations for exactly this file, each with the companion's reply; any
    // other request, or a source with any other key, fails the run.
    let staged = tempfile::tempdir().unwrap();
    let file = fs::canonicalize(staged.path()).unwrap().join("shop.duckdb");
    fs::write(&file, b"DUCK fixture").unwrap();
    let source = format!(r#""source":{{"engine":"duckdb","path":"{}","read_only":true}}"#, file.to_str().unwrap());
    assert!(!source.contains('\''), "the fixture path must fit a single-quoted shell pattern");
    let script = format!(
        r#"#!/bin/sh
set -eu
[ "$#" -eq 2 ] && [ "$1" = '--native-protocol=32' ] || exit 1
printf 'dataflect-database-driver native-protocol=32\n'
request=$(/bin/cat)
case "$request" in *'{source}'*) ;; *) exit 1 ;; esac
case "$request" in *'"password"'*|*'"host"'*|*'"ssh_'*|*'"client_'*|*'"ca_certificate_pem"'*) exit 1 ;; esac
directory=${{0%/*}}
case "$2" in
  verify-profile) printf '{{"profile_verified":true}}\n' ;;
  objects) /bin/cat "$directory/objects.json" ;;
  sql-catalog) /bin/cat "$directory/sql-catalog.json" ;;
  open-object)
    case "$request" in
      *'"schema":"main","name":"kinds","kind":"table"'*) /bin/cat "$directory/open-kinds.json" ;;
      *'"schema":"main","name":"items","kind":"table"'*) /bin/cat "$directory/open-items.json" ;;
      *) exit 1 ;;
    esac ;;
  relation-structure)
    case "$request" in *'"schema":"main","name":"items","kind":"table"'*) /bin/cat "$directory/structure-items.json" ;; *) exit 1 ;; esac ;;
  native-export-csv)
    case "$request" in *'"sql"'*|*'"browse"'*) exit 1 ;; esac
    case "$request" in *'"schema":"main","name":"items","kind":"table"'*) /bin/cat "$directory/items-csv.frame" ;; *) exit 1 ;; esac ;;
  query)
    case "$request" in *'"sql_span"'*|*'"sql_cursor"'*) exit 1 ;; esac
    case "$request" in *'"sql":"SELECT id, name FROM items ORDER BY id"'*) /bin/cat "$directory/query.json" ;; *) exit 1 ;; esac ;;
  explain)
    case "$request" in *'"sql_span"'*|*'"sql_cursor"'*) exit 1 ;; esac
    case "$request" in *'"sql":"SELECT * FROM items WHERE id = 1"'*) /bin/cat "$directory/explain.json" ;; *) exit 1 ;; esac ;;
  *) exit 1 ;;
esac
printf '%s\n' "$2" >> "$directory/operations"
"#
    );
    let (fixture, staged_test) = super::sqlserver::stage_sqlserver_mock(&script);
    for (name, reply) in [
        ("objects.json", captured::OBJECTS),
        ("sql-catalog.json", captured::SQL_CATALOG),
        ("open-kinds.json", captured::OPEN_KINDS),
        ("open-items.json", captured::OPEN_ITEMS),
        ("structure-items.json", captured::STRUCTURE_ITEMS),
        ("query.json", captured::QUERY),
        ("explain.json", captured::EXPLAIN),
    ] {
        fs::write(fixture.path().join(name), format!("{reply}\n")).unwrap();
    }
    let rows = captured::ITEMS_CSV.as_bytes();
    let mut frame = b"CYDBEXP1".to_vec();
    frame.extend(u32::try_from(rows.len()).unwrap().to_be_bytes());
    frame.extend(rows);
    frame.extend([0_u32.to_be_bytes(), 3_u32.to_be_bytes()].concat());
    fs::write(fixture.path().join("items-csv.frame"), frame).unwrap();
    let child = Command::new(staged_test)
        .args(["--exact", TEST, "--ignored", "--test-threads=1", "--nocapture"])
        .env("DATAFLECT_STATE_DIR", fixture.path().join("state"))
        .env("DATAFLECT_CONFIG_DIR", fixture.path().join("config"))
        .env("DATAFLECT_TEST_NATIVE_DUCKDB_FILE", &file)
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
        "verify-profile\nobjects\nsql-catalog\nopen-object\nopen-object\nnative-export-csv\nrelation-structure\nquery\nexplain\n",
    );
}
