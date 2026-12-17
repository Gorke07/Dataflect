use super::*;
use std::path::PathBuf;
use std::process::Command;

const FIXTURE_PREFIX: &str = "DATAFLECT_TEST_NATIVE_MYSQL_SCHEMA_APPLY_";

fn verify_fixture(script: &Path, mode: &str) {
    let output = Command::new("bash").arg(script).arg(mode).output().expect("invoke the disposable MySQL-family fixture");
    assert!(output.status.success(), "fixture check {mode} failed: {}", String::from_utf8_lossy(&output.stderr));
}

#[gpui::test]
fn native_workspace_reviews_and_applies_mysql_family_schema_change(cx: &mut gpui::TestAppContext) {
    let Some(script) = std::env::var_os("DATAFLECT_TEST_NATIVE_MYSQL_SCHEMA_APPLY_SCRIPT").map(PathBuf::from) else {
        crate::test_sshd::skip_missing("native-mysql-schema-apply-fixture");
        return;
    };
    let multi = std::env::var_os("DATAFLECT_TEST_NATIVE_MYSQL_SCHEMA_APPLY_MULTI").is_some();
    let multi_table = std::env::var_os("DATAFLECT_TEST_NATIVE_MYSQL_SCHEMA_APPLY_MULTI_TABLE").is_some();
    let ca_path = PathBuf::from(std::env::var_os("DATAFLECT_TEST_NATIVE_MYSQL_SCHEMA_APPLY_CA").expect("fixture CA"));
    let ca = read_ca(&ca_path).expect("read disposable server CA");
    let read_profile = |side, name, environment| {
        let key = format!("{FIXTURE_PREFIX}{side}");
        let address = std::env::var(&key).expect("disposable server address");
        let endpoint = Endpoint::parse_for(Engine::Mysql, &address).expect("parse disposable server address");
        let password = std::env::var(format!("{key}_PASSWORD")).expect("disposable server password");
        (Profile::new(name, endpoint, Some(ca.clone()), environment).expect("create test profile"), password)
    };
    verify_fixture(&script, "--verify-pending");
    let (source, source_password) = read_profile("SOURCE", "Desired catalog", Environment::Unclassified);
    let (target, target_password) = read_profile("TARGET", "Target staging", Environment::Staging);
    let store = Store::open_default().expect("open disposable profile store");
    store.save(&source).expect("save test source profile");
    store.save(&target).expect("save test target profile");

    let _language = crate::i18n::LangGuard::set("en");
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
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
    if !multi && !multi_table {
        click(cx, "database-schema-diagram");
        cx.simulate_input("items");
        cx.run_until_parked();
        click(cx, "database-schema-er-compare");
        enter(cx);
        submit(cx, &target_password);
        submit(cx, "cmp_target");
        click(cx, "postgres-preview-migration");
        let scoped_sql = "ALTER TABLE `cmp_target`.`items` ADD COLUMN `tag` INT NULL DEFAULT NULL, ALGORITHM=INSTANT;";
        click(cx, "postgres-copy-migration-sql");
        assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(scoped_sql));
        page.read_with(cx, |page, _| {
            let report = page.postgres.schema_report.as_ref().expect("table comparison");
            assert_eq!((report.comparison.source_objects, report.comparison.target_objects), (1, 1));
            assert!(report.comparison.differences.iter().all(|change| change.object == "items"));
        });
        verify_fixture(&script, "--verify-pending");
        click(cx, "postgres-close-schema-comparison");
    }
    click(cx, "database-compare-schemas");
    enter(cx);
    submit(cx, &target_password);
    submit(cx, "cmp_source");
    submit(cx, "cmp_target");

    let snapshot = |cx: &mut gpui::VisualTestContext| workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    let expect_label = |cx: &mut gpui::VisualTestContext, expected: &str| {
        assert!(snapshot(cx).nodes.iter().any(|(_, node)| node.label() == Some(expected)), "missing label {expected:?}");
    };
    let expect_reviewed_sql = |cx: &mut gpui::VisualTestContext, expected: &str| {
        let review = snapshot(cx);
        let mut statements = review.nodes.iter().filter(|(_, node)| node.role() == accesskit::Role::Document && node.label() == Some("Reviewed SQL"));
        assert_eq!(statements.next().and_then(|(_, node)| node.value()), Some(expected));
        assert!(statements.next().is_none());
        assert!(review.nodes.iter().any(|(_, node)| node.label().is_some_and(|label| label.contains("Target staging") && label.contains("cmp_target"))));
    };
    let audit_outcomes = || {
        audit::recent()
            .expect("read migration audit")
            .into_iter()
            .filter(|entry| entry.operation == audit::Operation::Migration)
            .map(|entry| entry.outcome)
            .collect::<Vec<_>>()
    };
    if multi_table {
        const FIRST: &str = "ALTER TABLE `cmp_target`.`a_items` ADD COLUMN `tag` INT NULL DEFAULT NULL, ALGORITHM=INSTANT;";
        const SECOND: &str = concat!(
            "ALTER TABLE `cmp_target`.`b_items` ADD COLUMN `tag` INT NULL DEFAULT NULL, ",
            "ADD COLUMN `rank_hint` INT NULL DEFAULT NULL, ALGORITHM=INSTANT;"
        );
        const THIRD: &str = "ALTER TABLE `cmp_target`.`c_items` ADD COLUMN `tag` INT NULL DEFAULT NULL, ALGORITHM=INSTANT;";
        click(cx, "postgres-preview-migration");
        click(cx, "postgres-review-migration");
        expect_reviewed_sql(cx, &format!("{FIRST}\n{SECOND}\n{THIRD}"));
        verify_fixture(&script, "--verify-pending");
        assert!(audit_outcomes().is_empty(), "review does not dispatch or record an apply");

        // All statements are reviewed, then only the middle target changes.
        verify_fixture(&script, "--stale-target");
        click(cx, "postgres-apply-migration");
        let partial_labels = ["a_items · 1 change · Applied", "b_items · 2 changes · Stopped", "c_items · 1 change · Not attempted"];
        expect_label(cx, "1 of 3 tables applied.");
        for label in partial_labels {
            expect_label(cx, label);
        }
        verify_fixture(&script, "--verify-partial");
        let partial = audit_outcomes();
        assert_eq!(partial.len(), 2, "the later table was not dispatched");
        assert!(partial.contains(&audit::Outcome::Applied) && partial.contains(&audit::Outcome::Rejected));

        verify_fixture(&script, "--repair-target");
        click(cx, "postgres-migration-compare-again");
        assert!(snapshot(cx).nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Heading && node.label() == Some("Previous schema apply")));
        for label in partial_labels {
            expect_label(cx, label);
        }
        click(cx, "postgres-preview-migration");
        click(cx, "postgres-review-migration");
        expect_reviewed_sql(cx, &format!("{SECOND}\n{THIRD}"));
        assert_eq!(audit_outcomes(), partial, "fresh review still requires explicit apply");
        click(cx, "postgres-apply-migration");
        expect_label(cx, "3 schema changes applied.");
    } else {
        let expected = if multi {
            concat!(
                "ALTER TABLE `cmp_target`.`items` ADD COLUMN `tag` INT NULL DEFAULT NULL, ",
                "ADD COLUMN `rank_hint` INT NULL DEFAULT NULL, ALGORITHM=INSTANT;"
            )
        } else {
            "ALTER TABLE `cmp_target`.`items` ADD COLUMN `tag` INT NULL DEFAULT NULL, ALGORITHM=INSTANT;"
        };
        click(cx, "postgres-preview-migration");
        click(cx, "postgres-review-migration");
        expect_reviewed_sql(cx, expected);
        verify_fixture(&script, "--verify-pending");
        click(cx, "postgres-back-to-migration-preview");
        verify_fixture(&script, "--verify-pending");
        click(cx, "postgres-review-migration");
        verify_fixture(&script, "--stale-target");
        click(cx, "postgres-apply-migration");
        expect_label(cx, "The compared schema changed. Compare again before applying.");
        verify_fixture(&script, "--verify-pending");
        verify_fixture(&script, "--repair-target");
        click(cx, "postgres-migration-compare-again");
        click(cx, "postgres-preview-migration");
        click(cx, "postgres-review-migration");
        click(cx, "postgres-apply-migration");
        expect_label(cx, if multi { "2 schema changes applied." } else { "1 schema change applied." });
    }
    verify_fixture(&script, "--verify-applied");
    click(cx, "postgres-migration-compare-again");
    page.read_with(cx, |page, _| {
        let report = page.postgres.schema_report.as_ref().expect("fresh schema comparison");
        assert!(report.view == ReportView::Differences);
        let preview = &report.migration.as_ref().expect("manual changes remain reviewable").preview;
        assert!(preview.statements.is_empty());
        assert!(preview.manual.iter().any(|change| change.table == "manual_change"));
    });
    let outcomes = audit_outcomes();
    let applied = if multi_table { 3 } else { 1 };
    assert_eq!(outcomes.len(), applied + 1);
    assert_eq!(outcomes.iter().filter(|&&outcome| outcome == audit::Outcome::Applied).count(), applied);
    assert_eq!(outcomes.iter().filter(|&&outcome| outcome == audit::Outcome::Rejected).count(), 1);
}
