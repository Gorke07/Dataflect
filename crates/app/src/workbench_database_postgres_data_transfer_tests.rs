use super::*;
use driver::DisplayValue;

#[gpui::test]
fn native_workspace_reviews_and_transfers_selected_table_rows(cx: &mut gpui::TestAppContext) {
    let Ok(relation) = std::env::var("DATAFLECT_TEST_COMPARISON_TRANSFER_RELATION") else {
        crate::test_sshd::skip_missing("native-data-transfer-fixture");
        return;
    };
    assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some(), "use a disposable state directory for this test");
    let env = |name: &str| std::env::var(format!("DATAFLECT_TEST_COMPARISON_{name}")).expect("transfer fixture variable");
    let engine = match env("ENGINE").as_str() {
        "postgres" => Engine::Postgres,
        "mysql" => Engine::Mysql,
        _ => panic!("unexpected data transfer fixture engine"),
    };
    let delete_fixture = std::env::var_os("DATAFLECT_TEST_COMPARISON_TRANSFER_DELETE").is_some();
    let deletion_supported = std::env::var("DATAFLECT_TEST_COMPARISON_FLAVOR").as_deref() != Ok("mariadb");
    let deletion_unverified = "Target-only rows are kept because safe deletion could not be verified.";
    assert!(!delete_fixture || deletion_supported, "the fixture cannot select deletes on this server");
    let _english = crate::i18n::LangGuard::set("en");
    let fixture = |side: &str, name: &str, environment| {
        let endpoint = Endpoint::parse_for(engine, &env(side)).expect("fixture endpoint");
        let ca = read_ca(Path::new(&env(&format!("{side}_CA")))).expect("fixture CA");
        Profile::new(name, endpoint, Some(ca), environment).expect("fixture profile")
    };
    let source = fixture("SOURCE", "Transfer origin", Environment::Staging);
    let staging = fixture("TARGET", "Transfer staging destination", Environment::Staging);
    let production = fixture("TARGET", "Transfer production destination", Environment::Production);
    let target_password = env("TARGET_PASSWORD");
    let store = Store::open_default().expect("fixture profile store");
    for profile in [&source, &staging, &production] {
        store.save(profile).expect("save fixture profile");
    }

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| {
        page.connect_postgres(source.endpoint.clone(), source.ca.clone(), Some(source.clone()), env("SOURCE_PASSWORD"), window, cx);
    });
    cx.run_until_parked();

    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let has_label = |cx: &mut gpui::VisualTestContext, role, label: &str| {
        let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
        snapshot.to_tree().nodes.iter().any(|(_, node)| node.role() == role && node.label() == Some(label))
    };
    let enter = |cx: &mut gpui::VisualTestContext| {
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    };
    let open = |cx: &mut gpui::VisualTestContext, table: &str| {
        page.update_in(cx, |page, window, cx| {
            let filter = page.postgres.session.as_ref().expect("source connection").catalog_filter();
            filter.update(cx, |field, cx| field.set_text(table, cx));
            window.focus(&filter.focus_handle(cx));
        });
        cx.run_until_parked();
        enter(cx);
        page.read_with(cx, |page, _| {
            let session = page.postgres.session.as_ref().expect("source connection");
            assert_eq!(session.data.selected.as_ref().expect("selected source table").name, table);
        });
    };
    let compare = |cx: &mut gpui::VisualTestContext, target: &Profile, table: &str| {
        click(cx, "postgres-data-actions");
        cx.simulate_input("Compare data");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        for value in [target.name.as_str(), target_password.as_str(), table] {
            page.update_in(cx, |page, _, cx| {
                let picker = &page.postgres.picker.as_ref().expect("comparison picker").picker;
                picker.update(cx, |picker, cx| picker.set_query(value.into(), cx));
            });
            cx.run_until_parked();
            enter(cx);
        }
        assert!(cx.debug_bounds("postgres-data-comparison").is_some());
    };
    let select_row = |cx: &mut gpui::VisualTestContext, tenant: &str, row: &str, kind: DifferenceKind| {
        let index = page.read_with(cx, |page, _| {
            let report = page.postgres.data_report.as_ref().expect("comparison report");
            report
                .comparison
                .differences
                .iter()
                .position(|difference| {
                    difference.kind == kind && difference.key == [tenant, row].map(|value| DisplayValue::Text { value: value.to_owned(), truncated: false })
                })
                .expect("requested primary key difference")
        });
        let selectors = ["postgres-data-row-0", "postgres-data-row-1", "postgres-data-row-2", "postgres-data-row-3", "postgres-data-row-4"];
        click(cx, selectors[index]);
        page.read_with(cx, |page, _| {
            assert_eq!(page.postgres.data_report.as_ref().expect("comparison report").selected, Some(index));
        });
        index
    };

    open(cx, &relation);
    compare(cx, &production, &relation);
    select_row(cx, "2", "1", DifferenceKind::SourceOnly);
    page.read_with(cx, |page, _| {
        assert!(page.postgres.data_report.as_ref().expect("production comparison").transfer.is_none());
    });
    click(cx, "postgres-data-comparison-close");

    compare(cx, &staging, &relation);
    assert_eq!(has_label(cx, accesskit::Role::Status, deletion_unverified), !deletion_supported);
    let target_only = select_row(cx, "2", "2", DifferenceKind::TargetOnly);
    assert_eq!(has_label(cx, accesskit::Role::Button, "Select target row to delete"), deletion_supported);
    cx.simulate_keystrokes("space");
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        let report = page.postgres.data_report.as_ref().expect("staging comparison");
        assert_eq!(report.comparison.differences[target_only].can_transfer(), deletion_supported);
        let selected = &report.transfer.as_ref().expect("staging transfer").selected;
        assert_eq!(selected.contains(&target_only), deletion_supported);
    });
    assert_eq!(has_label(cx, accesskit::Role::Button, "Keep target row"), deletion_supported);
    if deletion_supported {
        click(cx, "postgres-data-transfer-select");
        assert!(has_label(cx, accesskit::Role::Button, "Select target row to delete"));
        page.read_with(cx, |page, _| {
            let report = page.postgres.data_report.as_ref().expect("staging comparison");
            assert!(!report.transfer.as_ref().expect("staging transfer").selected.contains(&target_only));
        });
    }
    if delete_fixture {
        click(cx, "postgres-data-transfer-select");
    }
    let insert = select_row(cx, "2", "1", DifferenceKind::SourceOnly);
    click(cx, "postgres-data-transfer-select");
    let update = select_row(cx, "1", "3", DifferenceKind::Changed);
    click(cx, "postgres-data-transfer-select");
    page.read_with(cx, |page, _| {
        let report = page.postgres.data_report.as_ref().expect("comparison report");
        let transfer = report.transfer.as_ref().expect("staging transfer");
        assert!(transfer.selecting(), "apply requires explicit review");
        let plan = report.comparison.transfer_plan(&transfer.selected.iter().copied().collect::<Vec<_>>()).expect("review exact selected rows");
        assert_eq!((plan.inserted(), plan.updated(), plan.deleted()), (1, 1, usize::from(delete_fixture)));
    });

    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    cx.run_until_parked();
    // The workspace switches to the compact layout on the next frame
    // after measuring its width. Use the control's current clipped bounds.
    workbench.update_in(cx, |_, window, _| window.refresh());
    cx.run_until_parked();
    let review = workbench.update_in(cx, |_, window, cx| {
        crate::a11y_controls::bounds_of(cx, window, "Database Manager", "postgres-data-transfer-review")
            .expect("the review button must be visible in the compact workspace")
    });
    cx.simulate_click(review.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    assert!(
        page.read_with(cx, |page, _| {
            page.postgres.data_report.as_ref().and_then(|report| report.transfer.as_ref()).is_some_and(transfer::Transfer::reviewing)
        }),
        "clicking the visible compact Review action should open the review"
    );
    assert!(cx.debug_bounds("postgres-data-transfer").is_some());
    assert!(cx.debug_bounds("postgres-data-transfer-apply").is_some());
    assert!(cx.debug_bounds("postgres-data-transfer-back").is_some());
    cx.simulate_resize(gpui::size(px(660.), px(1100.)));
    cx.run_until_parked();
    let review_tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    let expected_counts = if delete_fixture { "1 insert · 1 update · 1 delete" } else { "1 insert · 1 update · 0 deletes" };
    assert!(review_tree.nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Status && node.label() == Some(expected_counts)));
    let statements = review_tree
        .nodes
        .iter()
        .filter_map(|(_, node)| (node.role() == accesskit::Role::Document && node.label() == Some("Reviewed SQL")).then(|| node.value()).flatten())
        .collect::<Vec<_>>();
    assert_eq!(statements.len(), 2 + usize::from(delete_fixture));
    assert!(statements.iter().all(|statement| statement.contains(&relation) && !statement.contains("source only")));
    assert!(statements.iter().any(|statement| statement.starts_with("UPDATE ")));
    assert!(statements.iter().any(|statement| statement.starts_with("INSERT INTO ")));
    if delete_fixture {
        assert!(has_label(cx, accesskit::Role::Button, "Apply and delete 1 target row"));
        assert!(statements.iter().any(|statement| statement.starts_with("DELETE FROM ")));
    }
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    cx.run_until_parked();
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        let report = page.postgres.data_report.as_ref().expect("comparison report");
        let transfer = report.transfer.as_ref().expect("staging transfer");
        assert!(transfer.selecting());
        assert_eq!(transfer.selected.len(), 2 + usize::from(delete_fixture));
        assert!(transfer.selected.contains(&update) && transfer.selected.contains(&insert));
        assert_eq!(transfer.selected.contains(&target_only), delete_fixture);
        assert_eq!((report.comparison.source_only, report.comparison.target_only, report.comparison.changed), (1, 1, 3));
    });

    click(cx, "postgres-data-transfer-review");
    click(cx, "postgres-data-transfer-apply");
    assert!(cx.debug_bounds("postgres-data-transfer-result").is_some());
    if delete_fixture {
        assert!(has_label(cx, accesskit::Role::Status, "Transfer complete · 1 inserted · 1 updated · 1 deleted"));
    }

    click(cx, "postgres-data-transfer-refresh");
    page.read_with(cx, |page, _| {
        let report = page.postgres.data_report.as_ref().expect("refreshed comparison");
        let comparison = &report.comparison;
        assert_eq!((comparison.source_only, comparison.target_only, comparison.changed, comparison.unchanged), (0, usize::from(!delete_fixture), 2, 4));
        assert!(report.transfer.as_ref().expect("transfer restored for remaining differences").selecting());
    });
    click(cx, "postgres-data-comparison-close");

    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    cx.run_until_parked();
    compare(cx, &staging, &relation);
    select_row(cx, "1", "4", DifferenceKind::Changed);
    click(cx, "postgres-data-transfer-select");
    click(cx, "postgres-data-transfer-review");
    store.remove(&staging).expect("remove the profile after review");
    click(cx, "postgres-data-transfer-apply");
    assert!(cx.debug_bounds("postgres-data-transfer-result").is_some());
    store.save(&staging).expect("restore the fixture profile to check the target");
    click(cx, "postgres-data-transfer-refresh");
    page.read_with(cx, |page, _| {
        let comparison = &page.postgres.data_report.as_ref().expect("comparison after profile changed").comparison;
        assert_eq!((comparison.source_only, comparison.target_only, comparison.changed, comparison.unchanged), (0, usize::from(!delete_fixture), 2, 4));
    });
    click(cx, "postgres-data-comparison-close");

    if delete_fixture {
        let mutate = std::env::var_os("DATAFLECT_TEST_COMPARISON_TRANSFER_MUTATE").expect("disposable test mutation helper");
        let conflict = "A selected row no longer matches the review or conflicts with the target. The transfer was rolled back.";
        let mut cases = vec![
            ("TRANSFER_SOURCE_STALE", "reappear-source", conflict, (1, 0, 3, 3)),
            ("TRANSFER_TARGET_STALE", "drift-target-delete", conflict, (1, 1, 3, 2)),
        ];
        let cascade_fixture = "TRANSFER_DELETE_CASCADE";
        if engine == Engine::Mysql {
            cases.push((cascade_fixture, "add-delete-cascade", "The target table has an incoming foreign key. Selected rows were not deleted.", (1, 1, 3, 2)));
        }
        for (fixture, mutation, expected, counts) in cases {
            let table = env(fixture);
            open(cx, &table);
            compare(cx, &staging, &table);
            assert!(!has_label(cx, accesskit::Role::Status, deletion_unverified));
            for (tenant, row, kind) in [("2", "1", DifferenceKind::SourceOnly), ("2", "2", DifferenceKind::TargetOnly)] {
                select_row(cx, tenant, row, kind);
                click(cx, "postgres-data-transfer-select");
            }
            click(cx, "postgres-data-transfer-review");
            assert!(has_label(cx, accesskit::Role::Button, "Apply and delete 1 target row"));
            assert!(std::process::Command::new(&mutate).arg(mutation).status().expect("change disposable comparison fixture").success());
            click(cx, "postgres-data-transfer-apply");
            assert!(has_label(cx, accesskit::Role::Status, expected), "{table} must report {expected}");
            click(cx, "postgres-data-transfer-refresh");
            page.read_with(cx, |page, _| {
                let comparison = &page.postgres.data_report.as_ref().expect("fresh comparison after rejected delete").comparison;
                assert_eq!((comparison.source_only, comparison.target_only, comparison.changed, comparison.unchanged), counts);
            });
            if fixture == cascade_fixture {
                assert!(has_label(cx, accesskit::Role::Status, deletion_unverified));
                select_row(cx, "2", "2", DifferenceKind::TargetOnly);
                assert!(!has_label(cx, accesskit::Role::Button, "Select target row to delete"));
            }
            click(cx, "postgres-data-comparison-close");
        }
        if engine == Engine::Postgres {
            let table = env(cascade_fixture);
            open(cx, &table);
            compare(cx, &staging, &table);
            assert!(has_label(cx, accesskit::Role::Status, deletion_unverified));
            select_row(cx, "2", "2", DifferenceKind::TargetOnly);
            assert!(!has_label(cx, accesskit::Role::Button, "Select target row to delete"));
            click(cx, "postgres-data-comparison-close");
        }
    } else if let Some(mutate) = std::env::var_os("DATAFLECT_TEST_COMPARISON_TRANSFER_MUTATE") {
        let table = env("TRANSFER_TARGET_STALE");
        open(cx, &table);
        compare(cx, &staging, &table);
        for (tenant, row, kind) in [("2", "1", DifferenceKind::SourceOnly), ("1", "3", DifferenceKind::Changed)] {
            select_row(cx, tenant, row, kind);
            click(cx, "postgres-data-transfer-select");
        }
        click(cx, "postgres-data-transfer-review");
        assert!(std::process::Command::new(mutate).arg("update-target").status().expect("change the disposable target row").success());
        click(cx, "postgres-data-transfer-apply");
        click(cx, "postgres-data-transfer-refresh");
        page.read_with(cx, |page, _| {
            let comparison = &page.postgres.data_report.as_ref().expect("refreshed comparison after conflict").comparison;
            assert_eq!((comparison.source_only, comparison.target_only, comparison.changed, comparison.unchanged), (1, 1, 3, 2));
            assert!(
                comparison
                    .differences
                    .iter()
                    .flat_map(|row| &row.cells)
                    .any(|cell| { cell.target == Some(DisplayValue::Text { value: "raced target".into(), truncated: false }) })
            );
        });
        click(cx, "postgres-data-comparison-close");
    }

    for profile in [&source, &staging, &production] {
        store.remove(profile).expect("remove fixture profile");
    }
}

#[test]
fn sql_server_transfer_refusals_name_what_the_tables_need() {
    let _english = crate::i18n::LangGuard::set("en");
    let message = |engine, issue| transfer::Outcome::Rejected(issue).message(Some(engine));
    for (issue, sqlserver, other) in [
        (
            driver::DataTransferIssue::UnsupportedTarget,
            "SQL Server cannot transfer rows into this table. It needs a primary key and no triggers, foreign keys, check constraints, rowversion or computed columns, and the selected rows must not change a key or identity column.",
            "The target table does not support transactional row transfer.",
        ),
        (
            driver::DataTransferIssue::TargetUnavailable,
            "The target table could not be written. Check that the login may insert, update and delete its rows, holds VIEW DEFINITION in the database and SELECT on sys.sql_expression_dependencies, holds ALTER on a table with an identity column, and that the table is not locked.",
            "The target table could not be written. Check its permissions.",
        ),
        (
            driver::DataTransferIssue::Incompatible,
            "The table structure changed, or a column differs between the tables. SQL Server transfers need the same column names with the same declared types, lengths, precision, scale and collations.",
            "The table structure changed or is incompatible with this transfer.",
        ),
    ] {
        assert_eq!(message(Engine::SqlServer, issue), sqlserver);
        for engine in [Engine::Postgres, Engine::Mysql] {
            assert_eq!(message(engine, issue), other);
        }
    }
}
