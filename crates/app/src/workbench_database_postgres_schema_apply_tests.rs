use super::*;
use std::{path::PathBuf, process::Command};

fn verify_fixture(script: &Path, mode: &str) {
    let output = Command::new("bash").arg(script).arg(mode).output().expect("invoke the disposable PostgreSQL fixture");
    assert!(output.status.success(), "fixture check {mode} failed: {}", String::from_utf8_lossy(&output.stderr));
}

#[gpui::test]
fn native_workspace_reviews_and_applies_supported_postgres_schema_changes(cx: &mut gpui::TestAppContext) {
    let Some(fixture) = std::env::var_os("DATAFLECT_TEST_PG_SCHEMA_APPLY_FIXTURE").map(PathBuf::from) else {
        crate::test_sshd::skip_missing("native-postgres-schema-apply-fixture");
        return;
    };
    let policy_path = PathBuf::from(std::env::var_os("DATAFLECT_DATABASE_POLICY").expect("fixture policy"));
    let ca_path = PathBuf::from(std::env::var_os("DATAFLECT_TEST_NATIVE_PG_RECOVERY_CA").expect("fixture CA"));
    let ca = read_ca(&ca_path).unwrap();
    let read_profile = |side: &str, name: &str| {
        let key = format!("DATAFLECT_TEST_NATIVE_PG_RECOVERY_{side}");
        let endpoint = Endpoint::parse_for(Engine::Postgres, &std::env::var(&key).unwrap()).unwrap();
        let password = std::env::var(format!("{key}_PASSWORD")).unwrap();
        (Profile::new(name, endpoint, Some(ca.clone()), Environment::Staging).unwrap(), password)
    };
    verify_fixture(&fixture, "--verify-pending");
    let (source, source_password) = read_profile("SOURCE", "Source release");
    let (target, target_password) = read_profile("TARGET", "Target staging");
    let store = Store::open_default().unwrap();
    store.save(&source).unwrap();
    store.save(&target).unwrap();

    let _language = crate::i18n::LangGuard::set("en");
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(900.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| {
        page.connect_postgres(source.endpoint.clone(), source.ca.clone(), Some(source), source_password, window, cx);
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
    // Start on another table so that the comparison must follow the ER selection.
    page.update_in(cx, |page, window, cx| {
        page.open_postgres_relation(driver::RemoteRelation { schema: "cmp_source".into(), name: "quota".into(), kind: "table".into() }, window, cx);
    });
    cx.run_until_parked();
    click(cx, "database-schema-diagram");
    cx.simulate_input("items");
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
    assert!(focused, "schema comparison must be keyboard reachable from the ER search");
    enter(cx);
    enter(cx);
    submit(cx, &target_password);
    submit(cx, "cmp_target");
    page.read_with(cx, |page, _| {
        let report = page.postgres.schema_report.as_ref().expect("ER table comparison report");
        assert!(report.source.contains("cmp_source") && report.source.ends_with("items"));
        assert!(report.target.contains("cmp_target") && report.target.ends_with("items"));
        assert_eq!((report.comparison.source_objects, report.comparison.target_objects), (1, 1));
        assert!(report.comparison.differences.iter().any(|diff| diff.object == "items" && diff.name == "tag"));
        assert!(report.comparison.differences.iter().all(|diff| diff.object == "items"));
    });
    click(cx, "postgres-preview-migration");
    click(cx, "postgres-copy-migration-sql");
    let scoped_sql = "BEGIN;\n\nALTER TABLE ONLY \"cmp_target\".\"items\" ADD COLUMN \"tag\" pg_catalog.int4;\n\nCOMMIT;";
    assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(scoped_sql));
    click(cx, "postgres-review-migration");
    let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    assert_eq!(tree.nodes.iter().find(|(_, node)| node.label() == Some("Reviewed SQL")).and_then(|(_, node)| node.value()), Some(scoped_sql));
    verify_fixture(&fixture, "--verify-pending");
    click(cx, "postgres-close-schema-comparison");
    click(cx, "postgres-document-1");
    click(cx, "database-compare-schemas");
    enter(cx);
    submit(cx, &target_password);
    submit(cx, "cmp_source");
    submit(cx, "cmp_target");

    let expected = concat!(
        "BEGIN;\n\n",
        "ALTER TABLE ONLY \"cmp_target\".\"items\" ADD COLUMN \"tag\" pg_catalog.int4;\n",
        "ALTER TABLE ONLY \"cmp_target\".\"quota\" ADD COLUMN \"stride\" pg_catalog.int2 NOT NULL DEFAULT -7;\n\n",
        "COMMIT;"
    );
    let check_plan = |cx: &mut gpui::VisualTestContext, applied| {
        page.read_with(cx, |page, _| {
            let report = page
                .postgres
                .schema_report
                .as_ref()
                .unwrap_or_else(|| panic!("comparison did not open: {:?}", page.postgres.notice.as_ref().map(Notice::label)));
            assert!(report.source.contains("cmp_source") && report.target.contains("cmp_target"));
            assert!(report.comparison.source_complete && report.comparison.target_complete);
            let migration = report.migration.as_ref().expect("migration preview");
            assert!(migration.preview.manual.iter().any(|change| change.table == "manual_change"));
            if applied {
                assert!(migration.preview.statements.is_empty());
                assert!(report.comparison.differences.iter().all(|change| change.object != "items" && change.object != "quota"));
            } else {
                assert_eq!(migration.sql.as_ref(), expected);
            }
        });
    };
    let has_label = |cx: &mut gpui::VisualTestContext, predicate: &dyn Fn(&str) -> bool| {
        let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
        snapshot.to_tree().nodes.iter().any(|(_, node)| node.label().is_some_and(predicate))
    };
    let enter_review = |cx: &mut gpui::VisualTestContext| {
        click(cx, "postgres-review-migration");
        assert!(cx.debug_bounds("postgres-reviewed-migration-script").is_some());
        assert!(cx.debug_bounds("postgres-reviewed-migration-target").is_some());
        assert!(has_label(cx, &|label| label.contains("Target staging") && label.contains("cmp_target") && label.contains("127.0.0.1")));
        assert!(has_label(cx, &|label| label.contains("Reviewed SQL")));
        verify_fixture(&fixture, "--verify-pending");
    };
    let compare_again = |cx: &mut gpui::VisualTestContext| {
        click(cx, "postgres-migration-compare-again");
        assert!(page.read_with(cx, |page, _| page.postgres.schema_report.as_ref().is_some_and(|report| report.view == ReportView::Differences)));
    };

    check_plan(cx, false);
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    cx.run_until_parked();
    let workspace = cx.debug_bounds("postgres-workspace").expect("workspace bounds");
    let comparison = cx.debug_bounds("postgres-schema-comparison").expect("schema comparison bounds");
    assert_eq!(comparison.size, workspace.size, "the comparison uses the full work area");
    click(cx, "postgres-preview-migration");
    click(cx, "postgres-migration-table-1");
    let only_items = concat!("BEGIN;\n\n", "ALTER TABLE ONLY \"cmp_target\".\"items\" ADD COLUMN \"tag\" pg_catalog.int4;\n\n", "COMMIT;");
    page.read_with(cx, |page, _| {
        let migration = page.postgres.schema_report.as_ref().unwrap().migration.as_ref().unwrap();
        assert_eq!(migration.sql.as_ref(), only_items);
    });
    enter_review(cx);
    let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    assert_eq!(tree.nodes.iter().find(|(_, node)| node.label() == Some("Reviewed SQL")).and_then(|(_, node)| node.value()), Some(only_items),);
    click(cx, "postgres-back-to-migration-preview");
    click(cx, "postgres-migration-table-1");
    check_plan(cx, false);
    enter_review(cx);
    click(cx, "postgres-back-to-migration-preview");
    assert!(page.read_with(cx, |page, _| page.postgres.schema_report.as_ref().unwrap().view == ReportView::Migration));
    verify_fixture(&fixture, "--verify-pending");

    enter_review(cx);
    verify_fixture(&fixture, "--stale-target");
    click(cx, "postgres-apply-migration");
    assert!(cx.debug_bounds("postgres-migration-apply-outcome").is_some());
    assert!(has_label(cx, &|label| label.contains("The compared schema changed. Compare again before applying.")));
    verify_fixture(&fixture, "--verify-pending");
    verify_fixture(&fixture, "--repair-target");
    compare_again(cx);

    check_plan(cx, false);
    click(cx, "postgres-preview-migration");
    enter_review(cx);
    std::fs::write(&policy_path, r#"{"version":1,"allowed_write_environments":[]}"#).unwrap();
    click(cx, "postgres-apply-migration");
    assert!(has_label(cx, &|label| label == Notice::Failed(driver::ProbeError::PolicyDenied).label()));
    verify_fixture(&fixture, "--verify-pending");
    std::fs::write(&policy_path, r#"{"version":1,"allowed_write_environments":["staging"]}"#).unwrap();
    page.update_in(cx, |page, _, cx| page.refresh_database_policy(cx));
    cx.run_until_parked();
    compare_again(cx);

    check_plan(cx, false);
    click(cx, "postgres-preview-migration");
    enter_review(cx);
    click(cx, "postgres-apply-migration");
    assert!(cx.debug_bounds("postgres-migration-apply-outcome").is_some());
    assert!(has_label(cx, &|label| label == "2 schema changes applied."));
    verify_fixture(&fixture, "--verify-applied");
    compare_again(cx);
    check_plan(cx, true);
    let outcomes = audit::recent()
        .expect("migration attempts are recorded")
        .into_iter()
        .filter(|entry| entry.operation == audit::Operation::Migration)
        .map(|entry| entry.outcome)
        .collect::<Vec<_>>();
    assert_eq!(outcomes.len(), 3);
    for expected in [audit::Outcome::Rejected, audit::Outcome::Denied, audit::Outcome::Applied] {
        assert!(outcomes.contains(&expected), "missing migration audit outcome {expected:?}");
    }
}
