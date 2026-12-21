use super::*;

#[gpui::test]
fn native_workspace_maps_previews_and_commits_server_imports(cx: &mut gpui::TestAppContext) {
    let Ok(engine) = std::env::var("DATAFLECT_TEST_NATIVE_IMPORT_ENGINE") else {
        crate::test_sshd::skip_missing("native-server-import-fixture");
        return;
    };
    let (engine, prefix) = match engine.as_str() {
        "postgres" => (Engine::Postgres, "DATAFLECT_TEST_NATIVE_POSTGRES"),
        "mysql" => (Engine::Mysql, "DATAFLECT_TEST_NATIVE_MYSQL"),
        other => panic!("unexpected native import fixture engine {other}"),
    };
    assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some(), "use the scratch fixture state directory");
    let fixture = |suffix| std::env::var(format!("{prefix}{suffix}")).unwrap();
    let endpoint = Endpoint::parse_for(engine, &fixture("")).unwrap();
    let password = fixture("_PASSWORD");
    let ca = read_ca(Path::new(&fixture("_CA"))).unwrap();
    let name = fixture("_IMPORT_RELATION");
    let (schema, table) = name.split_once('.').unwrap();
    let relation = RemoteRelation { schema: schema.into(), name: table.into(), kind: "table".into() };
    let folder = PathBuf::from(std::env::var_os("DATAFLECT_TEST_NATIVE_IMPORT_ROOT").unwrap());
    let profile = Profile::new("Disposable import target", endpoint.clone(), Some(ca.clone()), Environment::Staging).unwrap();
    let store = profiles::Store::open_default().unwrap();
    store.save(&profile).unwrap();

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| {
        page.connect_postgres(endpoint.clone(), Some(ca.clone()), Some(profile.clone()), password.clone(), window, cx);
    });
    cx.run_until_parked();
    page.update_in(cx, |page, window, cx| page.open_postgres_relation(relation.clone(), window, cx));
    cx.run_until_parked();

    let click = |cx: &mut gpui::VisualTestContext, id: &'static str| {
        let center = cx.debug_bounds(id).unwrap_or_else(|| panic!("{id} is not available")).center();
        cx.simulate_click(center, gpui::Modifiers::none());
        cx.run_until_parked();
    };
    click(cx, "postgres-data-actions");
    let mut expected = vec!["Export…", "Import…"];
    if engine == Engine::Postgres {
        expected.push("Transfer from SQLite…");
    }
    expected.push("Compare data…");
    assert_eq!(page.read_with(cx, |page, cx| page.postgres.picker.as_ref().unwrap().picker.read(cx).labels()), expected);
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    let notice = |cx: &gpui::VisualTestContext| page.read_with(cx, |page, _| page.postgres.notice.as_ref().map(|entry| entry.label().to_owned()));
    let read = |query: &str| driver::query(endpoint.clone(), password.clone(), Some(&ca), query, &QueryCancellation::default()).unwrap().rows;
    let ids = || read(&format!("SELECT id FROM {name} ORDER BY id")).iter().map(|row| cell_text(&row[0])).collect::<Vec<_>>();
    let choose_file = |cx: &mut gpui::VisualTestContext, path: PathBuf| {
        page.update_in(cx, |page, window, cx| {
            assert!(page.can_start_postgres_import(cx));
            let target = Target::from_session(page.postgres.session.as_ref().unwrap()).unwrap();
            // The GPUI test platform provides no Open dialog. Exercise the
            // same file-selection callback continuation with the fixture path.
            page.inspect_postgres_import(target, path, window, cx);
        });
        cx.run_until_parked();
        assert!(page.read_with(cx, |page, _| page.postgres.import.is_some()), "{:?}", notice(cx));
    };
    let map_columns = |cx: &mut gpui::VisualTestContext| {
        let columns = page.read_with(cx, |page, _| page.postgres.import.as_ref().unwrap().form.source_fields.clone());
        for (index, column) in columns.iter().enumerate() {
            let id = Box::leak(format!("postgres-import-map-{index}").into_boxed_str());
            let destination = match column.as_str() {
                "incoming_id" => "id",
                "caption" => "label",
                "maybe_note" => "note",
                "exact_value" => "amount",
                "binary_value" => "payload",
                "unique_key" => "code",
                other => panic!("unknown fixture column {other}"),
            };
            click(cx, id);
            cx.simulate_input(destination);
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
        }
        assert!(page.read_with(cx, |page, _| page.postgres.import.as_ref().unwrap().form.can_review()));
    };
    let start_review = |cx: &mut gpui::VisualTestContext| {
        click(cx, "postgres-import-review");
        assert!(
            page.read_with(cx, |page, _| {
                matches!(page.postgres.import.as_ref().map(|flow| &flow.phase), Some(Phase::Reviewed(review)) if review.rows() == 2)
            }),
            "{:?}",
            notice(cx)
        );
        assert!(cx.debug_bounds("postgres-import-sample").is_some());
    };
    let confirm = |cx: &mut gpui::VisualTestContext| {
        click(cx, "postgres-import-apply");
        cx.simulate_keystrokes("down enter");
        cx.run_until_parked();
    };
    assert_eq!(ids(), ["1"]);
    let captured_file = folder.join("reviewed.csv");
    std::fs::copy(folder.join("mapped.csv"), &captured_file).unwrap();
    choose_file(cx, captured_file.clone());
    map_columns(cx);
    start_review(cx);
    assert_eq!(ids(), ["1"]);
    std::fs::write(captured_file, "changed after preview").unwrap();

    let mut production = profile.clone();
    production.environment = Environment::Production;
    store.remove(&profile).unwrap();
    store.save(&production).unwrap();
    confirm(cx);
    assert_eq!(ids(), ["1"]);
    assert!(page.read_with(cx, |page, _| matches!(page.postgres.notice, Some(Notice::ProfileWriteChanged))));
    store.remove(&production).unwrap();
    store.save(&profile).unwrap();
    confirm(cx);
    assert_eq!(notice(cx).as_deref(), Some("Imported 2 rows."));
    assert_eq!(ids(), ["1", "2", "3"]);
    let rows = read(&format!("SELECT note, flag FROM {name} WHERE id IN (2,3) ORDER BY id"));
    assert_eq!(rows[0][0], Cell::Null);
    assert_eq!(cell_text(&rows[1][0]), "");
    assert_eq!(cell_text(&rows[0][1]), "server default");

    choose_file(cx, folder.join("mapped.jsonl"));
    map_columns(cx);
    start_review(cx);
    confirm(cx);
    assert_eq!(notice(cx).as_deref(), Some("Imported 2 rows."));
    assert_eq!(ids(), ["1", "2", "3", "4", "5"]);
    let typed = read(&format!("SELECT amount, payload FROM {name} WHERE id = 4"));
    assert_eq!(cell_text(&typed[0][0]), "1234567890123456789012345.12345678901234567890");
    assert!(matches!(&typed[0][1], Cell::Blob { prefix, length: 3 } if prefix == &[0, 255, 128]));

    choose_file(cx, folder.join("late-duplicate.csv"));
    map_columns(cx);
    start_review(cx);
    confirm(cx);
    assert!(notice(cx).is_some_and(|message| message.contains("rolled back") && message.contains("2")));
    assert_eq!(ids(), ["1", "2", "3", "4", "5"]);
    click(cx, "postgres-import-close");
    assert!(page.read_with(cx, |page, _| page.postgres.import.is_none()));
}

#[gpui::test]
fn native_workspace_transfers_sqlite_table_to_postgres_and_detects_existing_copy(cx: &mut gpui::TestAppContext) {
    let Ok(address) = std::env::var("DATAFLECT_TEST_SQLITE_TRANSFER_TARGET") else {
        crate::test_sshd::skip_missing("native-sqlite-postgres-transfer-fixture");
        return;
    };
    let _english = crate::i18n::LangGuard::set("en");
    assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some(), "use disposable state and an empty fixture target");
    let endpoint = Endpoint::parse_for(Engine::Postgres, &address).unwrap();
    let password = std::env::var("DATAFLECT_TEST_SQLITE_TRANSFER_PASSWORD").unwrap();
    let ca = read_ca(Path::new(&std::env::var("DATAFLECT_TEST_SQLITE_TRANSFER_CA").unwrap())).unwrap();
    let relation = RemoteRelation { schema: "public".into(), name: "sqlite_transfer_target".into(), kind: "table".into() };
    let profile = Profile::new("SQLite transfer test target", endpoint.clone(), Some(ca.clone()), Environment::Staging).unwrap();
    profiles::Store::open_default().unwrap().save(&profile).unwrap();
    let fixture = tempfile::tempdir().unwrap();
    let path = fixture.path().join("transfer.sqlite");
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(
            "CREATE TABLE items(id INTEGER, [local label] TEXT, cost REAL, payload BLOB);
         INSERT INTO items VALUES (1,'İstanbul',2.5,x'00ff'), (2,NULL,0,x'');
         CREATE VIEW visible_items AS SELECT * FROM items;",
        )
        .unwrap();

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| page.connect_postgres(endpoint.clone(), Some(ca.clone()), Some(profile), password.clone(), window, cx));
    cx.run_until_parked();
    page.update_in(cx, |page, window, cx| page.open_postgres_relation(relation, window, cx));
    cx.run_until_parked();

    let click = |cx: &mut gpui::VisualTestContext, id: &'static str| {
        let point = cx.debug_bounds(id).unwrap_or_else(|| panic!("missing {id}")).center();
        cx.simulate_click(point, gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let notice = |cx: &gpui::VisualTestContext| page.read_with(cx, |page, _| page.postgres.notice.as_ref().map(|n| n.label().to_owned()));
    let read = || {
        driver::query(
            endpoint.clone(),
            password.clone(),
            Some(&ca),
            "SELECT id, name, cost, payload FROM public.sqlite_transfer_target ORDER BY id",
            &QueryCancellation::default(),
        )
        .unwrap()
        .rows
    };
    assert!(read().is_empty());
    let begin_review = |cx: &mut gpui::VisualTestContext, renamed: bool| {
        click(cx, "postgres-data-actions");
        cx.simulate_input("Transfer from SQLite");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.simulate_path_selection(Some(vec![path.clone()]));
        cx.run_until_parked();
        assert_eq!(page.read_with(cx, |page, cx| page.postgres.picker.as_ref().unwrap().picker.read(cx).labels()), ["items"]);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(
            page.read_with(cx, |page, _| page.postgres.import.as_ref().is_some_and(|flow| flow
                .source_types
                .as_ref()
                .is_some_and(|types| types["cost"] == "REAL")
                && flow.form.selected().count() == if renamed { 3 } else { 4 })),
            "{:?}",
            notice(cx)
        );
        if renamed {
            assert!(!page.read_with(cx, |page, _| page.postgres.import.as_ref().unwrap().form.can_review()));
            let index =
                page.read_with(cx, |page, _| page.postgres.import.as_ref().unwrap().form.source_fields.iter().position(|s| s == "local label").unwrap());
            let selector = format!("postgres-import-map-{index}");
            let bounds = cx.debug_bounds(Box::leak(selector.into_boxed_str())).expect("source column mapping button");
            cx.simulate_click(bounds.center(), gpui::Modifiers::none());
            cx.run_until_parked();
            assert_eq!(page.read_with(cx, |page, cx| page.postgres.picker.as_ref().unwrap().picker.read(cx).labels()), ["name"]);
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            assert!(page.read_with(cx, |page, _| page.postgres.import.as_ref().unwrap().form.selected().any(|pair| pair == ("local label", "name"))));
        }
        cx.update(|window, cx| window.draw(cx).clear());
        let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
        assert!(
            tree.nodes
                .iter()
                .any(|(_, node)| node.label().is_some_and(|label| label.contains("public.sqlite_transfer_target") && label.contains("transfer.sqlite")))
        );
        assert!(tree.nodes.iter().any(|(_, node)| node.label().is_some_and(|label| label.eq_ignore_ascii_case("cost (real) → cost (double precision)"))));
        click(cx, "postgres-import-review");
        cx.update(|window, cx| window.draw(cx).clear());
    };
    begin_review(cx, true);
    assert!(cx.debug_bounds("postgres-import-sample").is_some(), "{:?}", notice(cx));
    assert!(read().is_empty(), "preview must leave the target empty");
    click(cx, "postgres-import-apply");
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    let rows = read();
    assert_eq!(rows.len(), 2, "{:?}", notice(cx));
    assert_eq!(cell_text(&rows[0][1]), "İstanbul");
    assert_eq!(cell_text(&rows[0][2]), "2.5");
    assert!(matches!(&rows[0][3], Cell::Blob { prefix, length: 2 } if prefix == &[0, 255]));
    assert_eq!(rows[1][1], Cell::Null);
    rusqlite::Connection::open(&path).unwrap().execute_batch(r#"ALTER TABLE items RENAME COLUMN "local label" TO name"#).unwrap();
    begin_review(cx, false);
    assert!(page.read_with(cx, |page, _| matches!(&page.postgres.import.as_ref().unwrap().phase, Phase::Reviewed(review) if review.already_matches())));
    let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    assert!(tree.nodes.iter().any(|(_, node)| node.label() == Some("The destination already matches the source. No rows will change.")));
    assert!(tree.nodes.iter().all(|(_, node)| node.label() != Some("Import rows…")));
    click(cx, "postgres-import-close");
    assert_eq!(read(), rows);
    rusqlite::Connection::open(&path).unwrap().execute("UPDATE items SET name = 'changed' WHERE id = 1", []).unwrap();
    begin_review(cx, false);
    assert!(notice(cx).is_some_and(|message| message.contains("destination contains different rows")));
    assert_eq!(read(), rows);
}

#[test]
fn sql_server_import_refusals_name_what_the_table_needs() {
    let _english = crate::i18n::LangGuard::set("en");
    let label = |engine| issue_notice(engine, ImportIssue { code: ImportIssueCode::TargetUnavailable, row: None, field: None }).label().to_owned();
    assert_eq!(
        label(Engine::SqlServer),
        "SQL Server cannot import into this table now. Check that the login may insert into it and the table is not locked, and that it has a primary key, no triggers or foreign keys, and a NULL, default or generated value for every column the file does not fill."
    );
    for engine in [Engine::Postgres, Engine::Mysql] {
        assert_eq!(label(engine), "The destination cannot accept this import. Check the table and permissions.");
    }
}

#[cfg(unix)]
#[gpui::test]
#[ignore = "requires the isolated SQL Server import test companion"]
fn sqlserver_import_reviews_and_applies_a_csv_file(cx: &mut gpui::TestAppContext) {
    let fixture = PathBuf::from(std::env::var_os("DATAFLECT_TEST_SQLSERVER_IMPORT").expect("isolated SQL Server import fixture"));
    assert_eq!(std::env::var_os("DATAFLECT_STATE_DIR").map(PathBuf::from), Some(fixture.join("state")));
    assert!(matches!(audit::transport::Config::read(), Ok(None)), "the isolated import fixture requires an unenrolled audit scope");
    let _english = crate::i18n::LangGuard::set("en");
    let endpoint = Endpoint::parse_for(Engine::SqlServer, "dataflect_writer@127.0.0.1:11433 import_fixture").unwrap();
    let ca = read_ca(&fixture.join("ca.pem")).unwrap();
    let profile = Profile::new("SQL Server import fixture", endpoint.clone(), Some(ca.clone()), Environment::Staging).unwrap();
    let store = profiles::Store::open_default().unwrap();
    store.save(&profile).unwrap();
    let policy = policy::Policy::read_paths(&fixture.join("policy.json"), None);
    assert!(policy.allows_sqlserver_row_write(&profile.endpoint, profile.environment));
    let _policy_guard = store.test_sqlserver_row_policy(policy.clone());
    let relation = RemoteRelation { schema: "fixture".into(), name: "items".into(), kind: "table".into() };

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(900.), px(780.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| {
        page.connect_postgres(endpoint.clone(), Some(ca.clone()), Some(profile.clone()), "fixture password".into(), window, cx)
    });
    cx.run_until_parked();
    page.update_in(cx, |page, window, cx| page.open_postgres_relation(relation.clone(), window, cx));
    cx.run_until_parked();
    // Without the exact managed rule, SQL Server offers no import.
    assert!(
        page.read_with(cx, |page, cx| page.postgres.session.as_ref().is_some_and(|session| session.data.preview.is_some())
            && !page.can_start_postgres_import(cx))
    );
    page.update(cx, |page, cx| {
        page.postgres.policy = policy.clone();
        cx.notify();
    });
    cx.run_until_parked();

    let click = |cx: &mut gpui::VisualTestContext, id: &'static str| {
        let center = cx.debug_bounds(id).unwrap_or_else(|| panic!("{id} is not available")).center();
        cx.simulate_click(center, gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let notice = |cx: &gpui::VisualTestContext| page.read_with(cx, |page, _| page.postgres.notice.as_ref().map(|entry| entry.label().to_owned()));
    click(cx, "postgres-data-actions");
    // A SQLite copy stays PostgreSQL's; a table compares from two snapshots.
    assert_eq!(page.read_with(cx, |page, cx| page.postgres.picker.as_ref().unwrap().picker.read(cx).labels()), ["Export…", "Import…", "Compare data…"]);
    cx.simulate_input("Import");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    cx.simulate_path_selection(Some(vec![fixture.join("items.csv")]));
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        let flow =
            page.postgres.import.as_ref().unwrap_or_else(|| panic!("the inspection did not open: {:?}", page.postgres.notice.as_ref().map(Notice::label)));
        assert_eq!(flow.form.source_fields, ["id", "caption", "amount", "active"]);
        assert!(flow.form.can_review(), "same-named destination columns are mapped");
    });
    click(cx, "postgres-import-review");
    assert!(
        page.read_with(cx, |page, _| matches!(page.postgres.import.as_ref().map(|flow| &flow.phase), Some(Phase::Reviewed(review)) if review.rows() == 2)),
        "{:?}",
        notice(cx)
    );
    assert!(cx.debug_bounds("postgres-import-sample").is_some());
    assert!(!fixture.join("applied").exists(), "the review must not write");
    click(cx, "postgres-import-apply");
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    assert_eq!(notice(cx).as_deref(), Some("Imported 2 rows."));
    page.read_with(cx, |page, _| {
        assert!(page.postgres.import.is_none());
        assert_eq!(page.postgres.session.as_ref().unwrap().data.preview.as_ref().unwrap().rows.len(), 3, "the table is read again after the import");
    });
    let outcomes = audit::recent().unwrap().into_iter().map(|entry| (entry.engine, entry.operation, entry.outcome)).collect::<Vec<_>>();
    assert_eq!(outcomes, [(Engine::SqlServer, audit::Operation::Import, audit::Outcome::Applied)]);
}

#[cfg(unix)]
#[test]
fn sqlserver_mock_companion_exercises_csv_import() {
    use std::{fs, process::Command};

    if !matches!(audit::transport::Config::read(), Ok(None)) {
        eprintln!("Skipping the mock SQL Server import test because this machine has audit enrollment.");
        return;
    }
    const TEST: &str = "workbench::database_glue::postgres::remote_import::tests::sqlserver_import_reviews_and_applies_a_csv_file";
    let (fixture, executable) = crate::workbench::database_glue::postgres::tests::sqlserver::stage_sqlserver_mock(
        r#"#!/bin/sh
set -eu
[ "$#" -eq 2 ] && [ "$1" = '--native-protocol=32' ] || exit 1
printf 'dataflect-database-driver native-protocol=32\n'
request=$(/bin/cat)
directory=${0%/*}
has() {
    case "$request" in *"$1"*) ;; *) exit 1 ;; esac
}
lacks() {
    case "$request" in *"$1"*) exit 1 ;; *) ;; esac
}
has '"engine":"sqlserver"'
has '"database":"import_fixture","user":"dataflect_writer"'
if [ "$2" = native-import-apply ]; then
    has '"read_only":false'
else
    has '"read_only":true'
fi
mapping='"mapping":[{"source":"id","target":"id"},{"source":"caption","target":"caption"},{"source":"amount","target":"amount"},{"source":"active","target":"active"}]'
case "$2" in
  verify-profile) printf '{"profile_verified":true}\n' ;;
  objects) printf '{"objects":[{"schema":"fixture","name":"items","kind":"table"}]}\n' ;;
  sql-catalog) printf '{"sql_catalog":{"tables":[{"schema":"fixture","name":"items","columns":["id","caption","amount","active"]}],"truncated":false}}\n' ;;
  open-object|relation-structure)
    has '"object":{"schema":"fixture","name":"items","kind":"table"}'
    if [ "$2" = relation-structure ]; then /bin/cat "$directory/structure.json"
    elif [ -f "$directory/applied" ]; then /bin/cat "$directory/grid-after.json"
    else /bin/cat "$directory/grid-before.json"; fi ;;
  native-import-inspect|native-import-preview|native-import-apply)
    has '"object":{"schema":"fixture","name":"items","kind":"table"}'
    has "\"native_import\":{\"format\":\"csv\",\"contents\":\"$(/bin/cat "$directory/contents.b64")\",\"environment\":\"staging\""
    lacks '"source_types"'
    [ ! -f "$directory/applied" ] || exit 1
    case "$2" in
      native-import-inspect) lacks '"mapping"'; lacks '"digest"'; /bin/cat "$directory/inspect.json" ;;
      native-import-preview) has "$mapping"; lacks '"digest"'; /bin/cat "$directory/preview.json" ;;
      *)
        has "$mapping"
        has '"digest":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"'
        : > "$directory/applied"
        printf '{"native_import":{"rows":2,"source_fields":[],"target_fields":[]}}\n' ;;
    esac ;;
  *) exit 1 ;;
esac
printf '%s\n' "$2" >> "$directory/operations"
"#,
    );
    let write = |name, value: serde_json::Value| fs::write(fixture.path().join(name), serde_json::to_vec(&value).unwrap()).unwrap();
    write(
        "policy.json",
        serde_json::json!({
            "version": 2, "allowed_write_environments": ["staging"], "endpoints": [
                {"engine":"sqlserver", "host":"127.0.0.1", "port":11433, "database":"import_fixture", "environment":"staging"}
            ]
        }),
    );
    let csv = "id,caption,amount,active\n2,İzmir,12.50,true\n3,,0,false\n";
    fs::write(fixture.path().join("items.csv"), csv).unwrap();
    fs::write(fixture.path().join("contents.b64"), crate::texttools::base64_encode(csv)).unwrap();
    let text = |value: &str| serde_json::json!({"kind":"text","text":value});
    let grid = |rows: &[[&str; 4]]| {
        serde_json::json!({"grid":{
            "columns": ["id", "caption", "amount", "active"],
            "rows": rows.iter().map(|row| row.iter().map(|value| text(value)).collect::<Vec<_>>()).collect::<Vec<_>>(),
            "more_rows": false, "hidden_columns": 0
        }})
    };
    write("grid-before.json", grid(&[["1", "a", "1.00", "1"]]));
    write("grid-after.json", grid(&[["1", "a", "1.00", "1"], ["2", "İzmir", "12.50", "1"], ["3", "", "0.00", "0"]]));
    let columns = [("id", "int", false, 1), ("caption", "nvarchar(40)", true, 0), ("amount", "decimal(10,2)", true, 0), ("active", "bit", true, 0)]
        .map(|(name, data_type, nullable, primary_key)| {
            serde_json::json!({"name":name, "data_type":data_type, "nullable":nullable, "primary_key":primary_key, "identity":false, "generated":false})
        });
    write(
        "structure.json",
        serde_json::json!({"structure":{
            "relation": {"schema":"fixture", "name":"items", "kind":"table"},
            "columns": columns,
            "constraints": [{"name":"PK_items","kind":"Primary key","definition":{"text":"PRIMARY KEY ([id])","truncated":false}}],
            "indexes": [], "columns_truncated": false, "constraints_truncated": false, "indexes_truncated": false
        }}),
    );
    let fields = serde_json::json!([
        {"name":"id", "data_type":"int", "required":true},
        {"name":"caption", "data_type":"nvarchar(40)", "required":false},
        {"name":"amount", "data_type":"decimal(10,2)", "required":false},
        {"name":"active", "data_type":"bit", "required":false}
    ]);
    let sources = serde_json::json!(["id", "caption", "amount", "active"]);
    write("inspect.json", serde_json::json!({"native_import":{"rows":2, "source_fields":sources, "target_fields":fields}}));
    write(
        "preview.json",
        serde_json::json!({"native_import":{
            "rows": 2, "source_fields": sources, "target_fields": fields,
            "preview": {
                "columns": ["id", "caption", "amount", "active"],
                "rows": [
                    [{"kind":"number","text":"2"}, {"kind":"text","text":"İzmir"}, {"kind":"number","text":"12.50"}, {"kind":"boolean","text":"true"}],
                    [{"kind":"number","text":"3"}, {"kind":"null","text":""}, {"kind":"number","text":"0"}, {"kind":"boolean","text":"false"}]
                ],
                "more_rows": false, "hidden_columns": 0
            },
            "digest": "a".repeat(64)
        }}),
    );
    fs::write(fixture.path().join("ca.pem"), "-----BEGIN CERTIFICATE-----\nQUJD\n-----END CERTIFICATE-----\n").unwrap();
    let child = Command::new(executable)
        .args(["--exact", TEST, "--ignored", "--test-threads=1", "--nocapture"])
        .env("DATAFLECT_STATE_DIR", fixture.path().join("state"))
        .env("DATAFLECT_CONFIG_DIR", fixture.path().join("config"))
        .env("DATAFLECT_TEST_SQLSERVER_IMPORT", fixture.path())
        .env_remove("DATAFLECT_TEST_AUDIT_WRITE_CONTROL")
        .output()
        .expect("run isolated GPUI import test");
    assert!(
        child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
        "isolated GPUI import test failed ({})\n{}\n{}",
        child.status,
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    assert!(fixture.path().join("applied").is_file());
    let operations = fs::read_to_string(fixture.path().join("operations")).unwrap();
    let imports = operations.lines().filter(|operation| operation.starts_with("native-import-")).collect::<Vec<_>>();
    assert_eq!(imports, ["native-import-inspect", "native-import-preview", "native-import-apply"], "{operations}");
    assert!(operations.ends_with("native-import-apply\nopen-object\n"), "the table is read again after the import: {operations}");
}
