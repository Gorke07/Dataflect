use super::*;
use std::path::PathBuf;

const SOURCE: &str = "dataflect_writer@127.0.0.1:11433 migration_source";
const TARGET: &str = "dataflect_writer@127.0.0.1:11433 migration_target";
const STATEMENTS: [&str; 4] = [
    "ALTER TABLE [mdst].[orders] ADD [note] nvarchar(40) NULL;",
    "ALTER TABLE [mdst].[orders] ADD [amount] decimal(10,2) NULL;",
    "ALTER TABLE [mdst].[orders] ADD [at] datetime2(3) NULL;",
    "ALTER TABLE [mdst].[orders] ADD [tag] varbinary(16) NULL;",
];

#[gpui::test]
#[ignore = "requires the isolated SQL Server migration test companion"]
fn sqlserver_schema_migration_reviews_and_applies_in_one_transaction(cx: &mut gpui::TestAppContext) {
    let fixture = PathBuf::from(std::env::var_os("DATAFLECT_TEST_SQLSERVER_MIGRATION").expect("isolated SQL Server migration fixture"));
    assert_eq!(std::env::var_os("DATAFLECT_STATE_DIR").map(PathBuf::from), Some(fixture.join("state")));
    assert!(matches!(audit::transport::Config::read(), Ok(None)), "the isolated migration fixture requires an unenrolled audit scope");
    let ca = read_ca(&fixture.join("ca.pem")).unwrap();
    let profile = |name, address| Profile::new(name, Endpoint::parse_for(Engine::SqlServer, address).unwrap(), Some(ca.clone()), Environment::Staging).unwrap();
    let source = profile("SQL Server source", SOURCE);
    let target = profile("SQL Server target", TARGET);
    let store = Store::open_default().unwrap();
    store.save(&source).unwrap();
    store.save(&target).unwrap();
    let policy = policy::Policy::read_paths(&fixture.join("policy.json"), None);
    assert!(policy.allows_sqlserver_row_write(&target.endpoint, target.environment));
    let _policy_guard = store.test_sqlserver_row_policy(policy.clone());

    let _language = crate::i18n::LangGuard::set("en");
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(900.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| {
        page.connect_postgres(source.endpoint.clone(), source.ca.clone(), Some(source.clone()), "source password".into(), window, cx);
    });
    cx.run_until_parked();
    page.update(cx, |page, cx| {
        page.postgres.policy = policy.clone();
        cx.notify();
    });
    cx.run_until_parked();

    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let enter = |cx: &mut gpui::VisualTestContext| {
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    };
    let submit = |cx: &mut gpui::VisualTestContext, text: &str| {
        page.update_in(cx, |page, _, cx| {
            let picker = &page.postgres.picker.as_ref().expect("the comparison picker is open").picker;
            picker.update(cx, |picker, cx| picker.set_query(text.into(), cx));
        });
        cx.run_until_parked();
        enter(cx);
    };
    let labels = |cx: &mut gpui::VisualTestContext| {
        let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
        tree.nodes.iter().filter_map(|(_, node)| node.label().map(str::to_owned)).collect::<Vec<_>>()
    };

    // SQL Server reaches the schema comparison from the ER diagram.
    click(cx, "database-schema-diagram");
    cx.simulate_input("orders");
    cx.run_until_parked();
    let mut focused = false;
    for _ in 0..12 {
        let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
        if tree.nodes.iter().any(|(id, node)| *id == tree.focus && node.role() == accesskit::Role::Button && node.label() == Some("Compare table schema…")) {
            focused = true;
            break;
        }
        cx.simulate_keystrokes("tab");
        cx.run_until_parked();
    }
    if !focused {
        let notice = page.read_with(cx, |page, _| page.postgres.notice.as_ref().map(|notice| notice.label().to_owned()));
        panic!("the SQL Server table comparison must be keyboard reachable from the ER search: {notice:?} {:?}", labels(cx));
    }
    enter(cx);
    enter(cx);
    submit(cx, "target password");
    submit(cx, "mdst");

    let expected = STATEMENTS.join("\n");
    page.read_with(cx, |page, _| {
        let report =
            page.postgres.schema_report.as_ref().unwrap_or_else(|| panic!("comparison did not open: {:?}", page.postgres.notice.as_ref().map(Notice::label)));
        assert!(report.source.contains("msrc") && report.target.contains("mdst"));
        let migration = report.migration.as_ref().expect("SQL Server migration preview");
        assert!(migration.preview.manual.is_empty(), "{:?}", migration.preview.manual);
        assert_eq!(migration.sql.as_ref(), expected);
        assert!(migration.can_apply);
        assert!(report.apply.as_ref().is_some_and(|flow| flow.eligible(&page.postgres.policy)));
    });
    click(cx, "postgres-preview-migration");
    assert!(labels(cx).iter().any(|label| label == "Applying runs all planned SQL Server changes in one transaction."));
    click(cx, "postgres-review-migration");
    assert!(cx.debug_bounds("postgres-reviewed-migration-script").is_some());
    let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    assert_eq!(tree.nodes.iter().find(|(_, node)| node.label() == Some("Reviewed SQL")).and_then(|(_, node)| node.value()), Some(expected.as_str()));
    assert!(labels(cx).iter().any(|label| label == "The target tables are locked while the transaction applies the changes."));
    assert!(!fixture.join("applied").exists(), "the review must not apply anything");

    click(cx, "postgres-apply-migration");
    assert!(cx.debug_bounds("postgres-migration-apply-outcome").is_some());
    assert!(labels(cx).iter().any(|label| label == "4 schema changes applied."), "{:?}", labels(cx));
    assert!(cx.debug_bounds("postgres-migration-group-0").is_none(), "one transaction has no per-table progress");
    click(cx, "postgres-migration-compare-again");
    page.read_with(cx, |page, _| {
        let report = page.postgres.schema_report.as_ref().expect("compared again");
        assert!(report.view == ReportView::Differences);
        assert!(report.comparison.differences.is_empty(), "{:?}", report.comparison.differences);
        assert!(report.migration.as_ref().is_some_and(|migration| migration.preview.statements.is_empty()));
    });
    let outcomes = audit::recent().unwrap().into_iter().map(|entry| (entry.engine, entry.operation, entry.outcome)).collect::<Vec<_>>();
    assert_eq!(outcomes, [(Engine::SqlServer, audit::Operation::Migration, audit::Outcome::Applied)]);
}

#[test]
fn sqlserver_mock_companion_exercises_schema_migration() {
    use std::{fs, process::Command};

    if !matches!(audit::transport::Config::read(), Ok(None)) {
        eprintln!("Skipping the mock SQL Server migration test because this machine has audit enrollment.");
        return;
    }
    const TEST: &str =
        "workbench::database_glue::postgres::schema_compare::sqlserver_schema_apply_tests::sqlserver_schema_migration_reviews_and_applies_in_one_transaction";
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
has '"engine":"sqlserver"'
has '"user":"dataflect_writer"'
if [ "$2" = native-migration-apply ]; then
    has '"read_only":false'
else
    has '"read_only":true'
fi
case "$2" in
  verify-profile) printf '{"profile_verified":true}\n' ;;
  objects) printf '{"objects":[{"schema":"msrc","name":"orders","kind":"table"}]}\n' ;;
  sql-catalog) printf '{"sql_catalog":{"tables":[{"schema":"msrc","name":"orders","columns":["id","name","note","amount","at","tag"]}],"truncated":false}}\n' ;;
  native-schema-names) printf '{"schema_names":["mdst","msrc"]}\n' ;;
  native-schema-snapshot)
    case "$request" in
      *'"database":"migration_source"'*) has '"schema_name":"msrc"'; /bin/cat "$directory/source.json" ;;
      *'"database":"migration_target"'*)
        has '"schema_name":"mdst"'
        if [ -f "$directory/applied" ]; then /bin/cat "$directory/target-after.json"; else /bin/cat "$directory/target.json"; fi ;;
      *) exit 1 ;;
    esac ;;
  native-migration-review|native-migration-apply)
    has '"database":"migration_target"'
    has '"native_migration":{"source":{"engine":"sqlserver"'
    has '"database":"migration_source"'
    has '"source_schema":"msrc","target_schema":"mdst","environment":"staging","steps":[{"table":"orders","column":"note","add_type":"sqlserver_nvarchar","data_type":"nvarchar(40)",'
    has '{"table":"orders","column":"amount","add_type":"sqlserver_decimal","data_type":"decimal(10,2)",'
    has '{"table":"orders","column":"at","add_type":"sqlserver_datetime2","data_type":"datetime2(3)",'
    has '{"table":"orders","column":"tag","add_type":"sqlserver_varbinary","data_type":"varbinary(16)",'
    case "$request" in *'"add_default"'*|*'"sql":'*) exit 1 ;; esac
    [ ! -f "$directory/applied" ] || exit 1
    if [ "$2" = native-migration-review ]; then
        case "$request" in *'"digest"'*) exit 1 ;; esac
        /bin/cat "$directory/review.json"
    else
        has '"digest":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"'
        : > "$directory/applied"
        printf '{"native_migration":{"applied":4}}\n'
    fi ;;
  *) exit 1 ;;
esac
printf '%s\n' "$2" >> "$directory/operations"
"#,
    );
    let write = |name, value: &serde_json::Value| fs::write(fixture.path().join(name), serde_json::to_vec(value).unwrap()).unwrap();
    write(
        "policy.json",
        &serde_json::json!({
            "version": 2, "allowed_write_environments": ["staging"], "endpoints": [
                {"engine":"sqlserver", "host":"127.0.0.1", "port":11433, "database":"migration_source", "environment":"staging"},
                {"engine":"sqlserver", "host":"127.0.0.1", "port":11433, "database":"migration_target", "environment":"staging"}
            ]
        }),
    );
    // The captured snapshot is the source; the target is the same schema under another name, before and after the
    // four trailing columns of `orders` are added.
    let source: serde_json::Value = serde_json::from_str(include_str!("testdata/sqlserver_schema_snapshot.json")).unwrap();
    let target = |columns: Option<usize>| {
        let mut snapshot = source.clone();
        snapshot["schema_name"] = serde_json::json!("mdst");
        for table in snapshot["tables"].as_array_mut().unwrap() {
            table["object"]["schema"] = serde_json::json!("mdst");
            for key in table["foreign_keys"].as_array_mut().unwrap() {
                if key["target_schema"] == "msrc" {
                    key["target_schema"] = serde_json::json!("mdst");
                }
            }
            if let Some(columns) = columns.filter(|_| table["object"]["name"] == "orders") {
                table["columns"].as_array_mut().unwrap().truncate(columns);
                table["migration_append"]["columns"].as_array_mut().unwrap().truncate(columns);
            }
        }
        serde_json::json!({ "snapshot": snapshot })
    };
    write("source.json", &serde_json::json!({ "snapshot": source }));
    write("target.json", &target(Some(2)));
    write("target-after.json", &target(None));
    write("review.json", &serde_json::json!({"native_migration": {"digest": "a".repeat(64), "statements": STATEMENTS}}));
    fs::write(fixture.path().join("ca.pem"), "-----BEGIN CERTIFICATE-----\nQUJD\n-----END CERTIFICATE-----\n").unwrap();
    let child = Command::new(executable)
        .args(["--exact", TEST, "--ignored", "--test-threads=1", "--nocapture"])
        .env("DATAFLECT_STATE_DIR", fixture.path().join("state"))
        .env("DATAFLECT_CONFIG_DIR", fixture.path().join("config"))
        .env("DATAFLECT_TEST_SQLSERVER_MIGRATION", fixture.path())
        .env_remove("DATAFLECT_TEST_AUDIT_WRITE_CONTROL")
        .output()
        .expect("run isolated GPUI migration test");
    assert!(
        child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
        "isolated GPUI migration test failed ({})\n{}\n{}",
        child.status,
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    assert!(fixture.path().join("applied").is_file());
    let operations = fs::read_to_string(fixture.path().join("operations")).unwrap();
    let operations = operations.lines().collect::<Vec<_>>();
    let position = |name: &str| operations.iter().position(|operation| *operation == name).unwrap_or_else(|| panic!("{name} missing: {operations:?}"));
    for name in ["native-migration-review", "native-migration-apply"] {
        assert_eq!(operations.iter().filter(|operation| **operation == name).count(), 1, "{operations:?}");
    }
    assert!(position("native-migration-review") < position("native-migration-apply"));
}
