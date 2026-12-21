use super::*;
use crate::workbench::database_glue::postgres::driver::DisplayValue;

#[test]
fn table_data_page_limit_stays_reduced_after_a_wide_page() {
    let mut limit = driver::MAX_DATA_SCAN_ROWS;
    let mut attempts = Vec::new();
    let width = adaptive_page(&mut limit, |attempt| {
        attempts.push(attempt);
        if attempt > 128 { Err(DataScanError::Issue(DataScanIssue::Limit)) } else { Ok(attempt) }
    })
    .unwrap();
    assert_eq!(attempts, [1024, 512, 256, 128]);
    assert_eq!(width, 128);
    assert_eq!(adaptive_page(&mut limit, Ok), Ok(128));
    assert_eq!(adaptive_page::<()>(&mut limit, |_| Err(driver::ProbeError::Cancelled.into())), Err(driver::ProbeError::Cancelled.into()));
    assert_eq!(limit, 128);

    let mut limit = 1;
    assert_eq!(adaptive_page::<()>(&mut limit, |_| Err(DataScanError::Issue(DataScanIssue::Limit))), Err(DataScanError::Issue(DataScanIssue::Limit)));
}

#[test]
fn table_data_page_falls_back_once_after_a_deadline_but_honors_cancel() {
    for error in [DataScanError::Driver(driver::ProbeError::TimedOut), DataScanError::Issue(DataScanIssue::Cancelled)] {
        let mut limit = driver::MAX_DATA_SCAN_ROWS;
        let mut samples = Vec::new();
        let mut deadline = Some(error);
        let size = adaptive_page(&mut limit, |size| {
            samples.push(size);
            deadline.take().map_or(Ok(size), Err)
        })
        .unwrap();
        assert_eq!(size, 128);
        assert_eq!(samples, [1024, 128]);
        assert_eq!(adaptive_page::<()>(&mut limit, |_| Err(driver::ProbeError::TimedOut.into())), Err(driver::ProbeError::TimedOut.into()));
    }
    let mut limit = driver::MAX_DATA_SCAN_ROWS;
    assert_eq!(adaptive_page::<()>(&mut limit, |_| Err(driver::ProbeError::Cancelled.into())), Err(driver::ProbeError::Cancelled.into()));
    assert_eq!(limit, driver::MAX_DATA_SCAN_ROWS);
}
use std::{
    process::{Child, Command},
    time::{Duration, Instant},
};

#[gpui::test]
fn native_workspace_compares_large_table_pages_across_saved_endpoints(cx: &mut gpui::TestAppContext) {
    let Ok(flavor) = std::env::var("DATAFLECT_TEST_NATIVE_LARGE_COMPARE") else {
        crate::test_sshd::skip_missing("native-large-data-compare-fixture");
        return;
    };
    let write = std::env::var_os("DATAFLECT_TEST_NATIVE_LARGE_COMPARE_WRITE").is_some();
    let recovery = std::env::var("DATAFLECT_TEST_NATIVE_LARGE_COMPARE_RECOVERY").unwrap_or_default();
    let multi = std::env::var("DATAFLECT_TEST_NATIVE_LARGE_COMPARE_MULTI").unwrap_or_default();
    let restarting = matches!(recovery.as_str(), "verified" | "unverified") || multi.starts_with("resume-") || multi == "hold-list-lock";
    assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some(), "use a disposable state directory");
    let engine = match flavor.as_str() {
        "postgres" => Engine::Postgres,
        "mysql" | "mariadb" => Engine::Mysql,
        _ => panic!("unexpected large comparison fixture engine"),
    };
    let unsigned_keys = std::env::var_os("DATAFLECT_TEST_NATIVE_LARGE_COMPARE_UNSIGNED_KEYS").is_some();
    let uuid_keys = std::env::var_os("DATAFLECT_TEST_NATIVE_LARGE_COMPARE_UUID_KEYS").is_some();
    let uint64_keys = std::env::var_os("DATAFLECT_TEST_NATIVE_LARGE_COMPARE_UINT64_KEYS").is_some();
    assert!(!(unsigned_keys || uint64_keys) || engine == Engine::Mysql);
    assert!(!uuid_keys || engine == Engine::Postgres);
    let fixture_tie = if unsigned_keys { i64::from(u32::MAX) } else { 0 };
    const UUID_TIE: &str = "fedcba98-7654-3210-89ab-cdef01234567";
    let (fixture_key, fixture_tie_display) = if uuid_keys {
        (driver::KeyPart::Uuid { uuid: uuid::Uuid::parse_str(UUID_TIE).unwrap() }, UUID_TIE.to_owned())
    } else if uint64_keys {
        (driver::KeyPart::Unsigned { unsigned: u64::MAX }, "18446744073709551615".to_owned())
    } else {
        (driver::KeyPart::Integer(fixture_tie), fixture_tie.to_string())
    };
    let ca_path = std::env::var_os("DATAFLECT_TEST_NATIVE_LARGE_COMPARE_CA").expect("fixture CA");
    let ca = read_ca(Path::new(&ca_path)).expect("read fixture CA");
    let profile = |side, label, environment| {
        let key = format!("DATAFLECT_TEST_NATIVE_LARGE_COMPARE_{side}");
        let endpoint = Endpoint::parse_for(engine, &std::env::var(&key).unwrap()).unwrap();
        let profile = Profile::new(label, endpoint, Some(ca.clone()), environment).unwrap();
        (profile, std::env::var(format!("{key}_PASSWORD")).unwrap())
    };
    let (source, source_password) = profile("SOURCE", "Large source", Environment::Production);
    let (target, target_password) = profile("TARGET", "Large target", if write { Environment::Staging } else { Environment::Production });
    let store = Store::open_default().unwrap();
    let (source, target) = if restarting {
        let saved = store.load().unwrap();
        let exact = |profile: &Profile| {
            saved.iter().find(|entry| entry.name == profile.name && entry.endpoint == profile.endpoint).expect("profile from prior test process").clone()
        };
        (exact(&source), exact(&target))
    } else {
        store.save(&source).unwrap();
        store.save(&target).unwrap();
        (source, target)
    };
    let target_table = RemoteRelation {
        schema: if engine == Engine::Postgres { "public".to_owned() } else { target.endpoint.database.clone() },
        name: "large_rows".to_owned(),
        kind: "table".to_owned(),
    };
    let journal = crate::workbench::database_glue::transfer_journal::Store::open_default().unwrap();
    let scope = reconciliation::scope(&target.endpoint, &target_table);
    let pending = || journal.pending(&scope).unwrap();
    if multi == "hold-list-lock" {
        hold_fixture_transfer_job(&journal, &scope);
        return;
    }
    if (uuid_keys || uint64_keys) && !restarting {
        let source_table = RemoteRelation {
            schema: if engine == Engine::Postgres { "public".into() } else { source.endpoint.database.clone() },
            name: "large_rows".into(),
            kind: "table".into(),
        };
        let probe = |cursor: Option<&driver::DataScanCursor>| {
            driver::data_scan(&source.endpoint, &source_password, source.ca.as_deref(), &source_table, 1, cursor, &QueryCancellation::default())
                .expect("ordered page of mixed integer and typed keys")
        };
        let sentinel_keys = if uuid_keys {
            vec![driver::KeyPart::Uuid { uuid: uuid::Uuid::nil() }, driver::KeyPart::Uuid { uuid: uuid::Uuid::from_bytes([255; 16]) }]
        } else {
            [1_u64 << 63, u64::MAX - 1, u64::MAX].map(|unsigned| driver::KeyPart::Unsigned { unsigned }).to_vec()
        };
        let mut cursor = None;
        for sentinel in sentinel_keys {
            let page = probe(cursor.as_ref());
            assert_eq!(page.rows[0].key, [driver::KeyPart::Integer(-1), sentinel]);
            cursor = Some(page.next_cursor().expect("same signed key continues in a later page"));
        }
        let after_sentinels = probe(cursor.as_ref());
        assert_eq!(after_sentinels.rows[0].key.first(), Some(&driver::KeyPart::Integer(3)));
        assert_eq!(after_sentinels.rows[0].key.get(1), Some(&fixture_key));
    }
    let assert_digest_only_journal = || {
        if uuid_keys || uint64_keys {
            let catalog = std::fs::read_to_string(transfer_fixture_state().join("database-transfer/pending.json")).unwrap();
            let examples = if uuid_keys {
                [UUID_TIE, "00000000-0000-0000-0000-000000000000", "ffffffff-ffff-ffff-ffff-ffffffffffff"]
            } else {
                ["9223372036854775808", "18446744073709551614", "18446744073709551615"]
            };
            for raw in examples {
                assert!(!catalog.contains(raw), "recovery persists no raw typed keys");
            }
        }
    };

    let _language = crate::i18n::LangGuard::set("en");
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    let click = |cx: &mut gpui::VisualTestContext, selector| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let pick = |cx: &mut gpui::VisualTestContext, value: &str, secret: bool| {
        page.update_in(cx, |page, _, cx| {
            let picker = &page.postgres.picker.as_ref().expect("database picker open").picker;
            picker.update(cx, |picker, cx| {
                picker.set_query(value.into(), cx);
                if secret {
                    assert!(picker.shown_query() == "•".repeat(value.chars().count()), "the password picker must mask its input");
                }
            });
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    };
    if multi == "resume-continue" {
        cx.run_until_parked();
        assert!(page.read_with(cx, |page, _| page.postgres.session.is_none()));
        let saved_job = journal.job(&scope).unwrap().expect("saved job from first process");
        assert_eq!(saved_job.completed, 1);
        let mut legacy_spec = saved_job.spec.clone();
        legacy_spec.scope = "e".repeat(64);
        legacy_spec.metadata = None;
        let legacy = journal.start_job(legacy_spec).expect("persist metadata-less fixture job");

        let picker = |cx: &mut gpui::VisualTestContext| {
            page.update_in(cx, |page, window, cx| page.postgres.picker.as_ref().expect("transfer job picker").picker.read(cx).a11y_view(24, window))
        };
        let close_picker = |cx: &mut gpui::VisualTestContext| {
            if page.read_with(cx, |page, _| page.postgres.picker.is_some()) {
                cx.simulate_keystrokes("escape");
                cx.run_until_parked();
            }
        };
        let show_jobs = |cx: &mut gpui::VisualTestContext| {
            click(cx, "postgres-probe");
            pick(cx, "Transfer jobs", false);
            let list = picker(cx);
            assert_eq!(list.placeholder, "Transfer jobs");
            list
        };
        let rows_contain = |picker: &crate::picker::PickerA11y, label: &str| picker.rows.iter().any(|row| row.0 == label);
        let source_schema = if engine == Engine::Postgres { "public" } else { &source.endpoint.database };
        let route = format!("Large source · {source_schema}.large_rows → Large target · {}.large_rows", target_table.schema);
        let list = show_jobs(cx);
        assert!(rows_contain(&list, &route));
        assert!(rows_contain(&list, "Previous transfer job · eeeeeeeeeeee"));
        pick(cx, "Previous transfer job", false);
        let details = picker(cx);
        assert_eq!(details.placeholder, "Transfer job details");
        assert!(!rows_contain(&details, "Open saved transfer"));
        pick(cx, "Review job removal", false);
        let removal = picker(cx);
        assert_eq!(removal.placeholder, "Discard transfer job?");
        let selected = removal.selected.expect("safe default action");
        assert_eq!(removal.rows[selected].0, "Keep transfer job");
        pick(cx, "Remove transfer record", false);
        assert!(journal.job(&legacy.spec.scope).unwrap().is_none());
        assert_eq!(journal.job(&scope).unwrap(), Some(saved_job.clone()));
        assert!(page.read_with(cx, |page, _| page.postgres.session.is_none()));
        close_picker(cx);

        let held = FixtureTransferJobLock::spawn();
        assert!(journal.job_is_running(&scope).unwrap());
        let list = show_jobs(cx);
        assert!(list.rows.iter().any(|(label, detail)| label == &route && detail.as_deref().is_some_and(|text| text.contains("Transfer record in use"))));
        pick(cx, "Large source", false);
        let locked = picker(cx);
        assert_eq!(locked.placeholder, "Transfer job details");
        assert!(!rows_contain(&locked, "Open saved transfer"));
        assert!(!rows_contain(&locked, "Review job removal…"));
        assert!(page.read_with(cx, |page, _| page.postgres.session.is_none()));
        close_picker(cx);
        held.release();
        assert!(!journal.job_is_running(&scope).unwrap());

        show_jobs(cx);
        pick(cx, "Large source", false);
        assert!(rows_contain(&picker(cx), "Open saved transfer"));
        pick(cx, "Open saved transfer", false);
        let source_prompt = picker(cx);
        assert_eq!(source_prompt.placeholder, "Database password");
        assert!(rows_contain(&source_prompt, "Connect"));
        assert!(source_prompt.query.is_empty(), "source password prompt must start empty");
        pick(cx, &source_password, true);
        let assert_target_prompt = |cx: &mut gpui::VisualTestContext| {
            let target_prompt = picker(cx);
            assert_eq!(target_prompt.placeholder, "Password for Large target");
            assert!(rows_contain(&target_prompt, "Open transfer job"));
            assert!(target_prompt.query.is_empty(), "target password prompt must start empty");
        };
        assert_target_prompt(cx);
        pick(cx, "not-the-fixture-password", true);
        assert_target_prompt(cx);
        assert_eq!(journal.job(&scope).unwrap(), Some(saved_job));
        assert!(pending().is_none());
        assert!(page.read_with(cx, |page, _| page.postgres.data_report.is_none()));
        pick(cx, &target_password, true);
        page.read_with(cx, |page, _| {
            let session = page.postgres.session.as_ref().expect("saved source reconnected");
            assert_eq!(session.endpoint, source.endpoint);
            assert_eq!(session.data.selected.as_ref().expect("saved source table opened").name, "large_rows");
        });
    } else {
        page.update_in(cx, |page, window, cx| {
            page.connect_postgres(source.endpoint.clone(), source.ca.clone(), Some(source), source_password, window, cx);
        });
        cx.run_until_parked();
        page.update_in(cx, |page, window, cx| {
            let filter = page.postgres.session.as_ref().unwrap().catalog_filter();
            filter.update(cx, |filter, cx| filter.set_text("large_rows", cx));
            window.focus(&filter.focus_handle(cx));
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();

        click(cx, "postgres-data-actions");
        cx.simulate_input("Compare data");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        pick(cx, "Large target", false);
        pick(cx, &target_password, true);
        pick(cx, "large_rows", false);
    }

    if matches!(multi.as_str(), "prepare" | "run") {
        page.read_with(cx, |page, _| {
            let report = page.postgres.data_report.as_ref().expect("initial large comparison");
            assert_large_comparison(&report.comparison, (26, 1, 26, 9951));
            assert!(report.comparison.job_candidates().expect("reviewable composite keys").rows.iter().all(|row| row.key.get(1) == Some(&fixture_key)));
        });
        click(cx, "postgres-data-job-review");
        assert!(cx.debug_bounds("postgres-data-job-start").is_some());
        assert!(journal.job(&scope).unwrap().is_none(), "review alone creates no job or group checkpoint");
        if multi == "run" {
            click(cx, "postgres-data-job-start");
            let job = journal.job(&scope).unwrap().expect("completed database transfer job");
            assert_eq!((job.completed, job.spec.groups.len()), (2, 2));
            assert!(pending().is_none());
            assert_digest_only_journal();
            let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
            assert!(snapshot.nodes.iter().any(|(_, node)| node.label() == Some("Transfer job complete")));
            return;
        }
        let strategy = std::env::var("DATAFLECT_TEST_NATIVE_LARGE_COMPARE_MULTI_MODE").expect("multi-group fixture strategy");
        let prior_job = page.read_with(cx, |page, _| {
            let report = page.postgres.data_report.as_ref().expect("initial large comparison");
            prepare_large_transfer_job(report, &journal, &scope, &target_table, strategy != "continue")
        });
        assert_eq!(journal.job(&scope).unwrap(), Some(prior_job));
        assert_eq!(pending().is_some(), strategy != "continue");
        assert_digest_only_journal();
        return;
    }
    if restarting && !multi.is_empty() {
        assert!(cx.debug_bounds("postgres-data-job-status").is_some());
        let completed = || journal.job(&scope).unwrap().expect("job from first process").completed;
        assert_eq!(completed(), if multi == "resume-applied" { 2 } else { 1 });
        assert_eq!(pending().is_some(), matches!(multi.as_str(), "resume-mixed" | "resume-schema-drift"));
        let can_continue = matches!(multi.as_str(), "resume-pending" | "resume-continue");
        assert_eq!(cx.debug_bounds("postgres-data-job-continue").is_some(), can_continue);
        let expected_status = match multi.as_str() {
            "resume-applied" => "Every group has a saved checkpoint.",
            "resume-mixed" | "resume-schema-drift" => "Dataflect could not confirm the current group. Compare again to check the target.",
            "resume-pending" | "resume-continue" => "The remaining groups match the saved review. Continue to apply them.",
            "resume-source-drift" => {
                "Dataflect could not verify the remaining rows against the saved review. Check the connections or discard the job and compare again."
            }
            _ => panic!("unknown multi-group fixture phase"),
        };
        let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
        assert!(snapshot.nodes.iter().any(|(_, node)| node.label() == Some(expected_status)), "missing job status {expected_status:?}");
        if matches!(multi.as_str(), "resume-pending" | "resume-source-drift" | "resume-continue") {
            page.read_with(cx, |page, _| {
                let report = page.postgres.data_report.as_ref().expect("reopened data job");
                assert_large_comparison(&report.comparison, (1, 1, 1, 10001));
            });
        }
        if multi == "resume-continue" {
            click(cx, "postgres-data-job-continue");
            assert_eq!(completed(), 2);
            assert!(pending().is_none());
            assert_digest_only_journal();
            let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
            assert!(snapshot.nodes.iter().any(|(_, node)| node.label() == Some("Transfer job complete")));
        }
        return;
    }

    if recovery == "verified" {
        assert!(pending().is_none());
        page.read_with(cx, |page, _| {
            let result = &page.postgres.data_report.as_ref().expect("fresh comparison").comparison;
            assert_eq!((result.source_only, result.target_only, result.changed, result.unchanged), (0, 1, 0, 10003));
            assert_eq!(page.postgres.notice.as_ref().map(Notice::label), Some("The target contains the expected rows from the previous transfer."));
        });
        return;
    }
    if recovery == "unverified" {
        assert!(pending().is_some());
        assert!(cx.debug_bounds("postgres-data-transfer-result").is_some());
        let status = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
        assert!(
            status.nodes.iter().any(|(_, node)| { node.label() == Some("The previous transfer still needs verification. Compare again to check the target.") })
        );
        click(cx, "postgres-data-transfer-acknowledge");
        click(cx, "postgres-data-transfer-keep-pending");
        assert!(pending().is_some());
        click(cx, "postgres-data-transfer-acknowledge");
        click(cx, "postgres-data-transfer-clear-pending");
        assert!(pending().is_none());
        page.read_with(cx, |page, _| {
            let result = &page.postgres.data_report.as_ref().expect("fresh comparison").comparison;
            assert_eq!((result.source_only, result.target_only, result.changed, result.unchanged), (1, 1, 1, 10001));
        });
        return;
    }

    let workspace = cx.debug_bounds("postgres-workspace").expect("workspace bounds");
    let comparison = cx.debug_bounds("postgres-data-comparison").expect("comparison bounds");
    assert_eq!(comparison.size, workspace.size);
    let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    assert!(snapshot.nodes.iter().any(|(_, node)| node.role() == accesskit::Role::Button && node.label() == Some("Back to table")));
    page.read_with(cx, |page, _| {
        let report = page.postgres.data_report.as_ref().unwrap_or_else(|| panic!("report missing: {:?}", page.postgres.notice.as_ref().map(Notice::label)));
        let result = &report.comparison;
        assert!(result.paged);
        assert_eq!(report.transfer.is_some(), write);
        assert_eq!((result.source_only, result.target_only, result.changed, result.unchanged), (1, 1, 1, 10001));
        let ids = if write { ["10001", "10002", "10004"] } else { ["3", "5", "10004"] };
        let tie = DisplayValue::Text { value: fixture_tie_display.clone(), truncated: false };
        for id in ids {
            assert!(result.differences.iter().any(|difference| difference.key[0] == DisplayValue::Text { value: id.to_owned(), truncated: false }
                && difference.key.get(1) == Some(&tie)
                && (id != "10004" || !difference.can_transfer())));
        }
    });
    if write {
        click(cx, "postgres-data-filter-source");
        click(cx, "postgres-data-transfer-select");
        click(cx, "postgres-data-filter-changed");
        click(cx, "postgres-data-transfer-select");
        if recovery == "prepare" {
            page.read_with(cx, |page, _| {
                let report = page.postgres.data_report.as_ref().expect("paged comparison");
                let transfer = report.transfer.as_ref().expect("staging transfer");
                let plan = report.comparison.transfer_plan(&transfer.selected.iter().copied().collect::<Vec<_>>()).expect("review exact keys");
                drop(reconciliation::begin(&target, &target_table, &plan).expect("save recovery record"));
            });
            assert!(pending().is_some());
            assert_digest_only_journal();
            return;
        }
        page.read_with(cx, |page, _| {
            let report = page.postgres.data_report.as_ref().expect("paged comparison");
            let transfer = report.transfer.as_ref().expect("staging transfer");
            assert!(transfer.selecting());
            let plan = report.comparison.transfer_plan(&transfer.selected.iter().copied().collect::<Vec<_>>()).expect("review exact keys");
            assert_eq!((plan.inserted(), plan.updated(), plan.deleted()), (1, 1, 0));
        });
        click(cx, "postgres-data-transfer-review");
        assert!(cx.debug_bounds("postgres-data-transfer-apply").is_some());
        let review = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
        for label in [format!("Insert · id = 10001 · tie = {fixture_tie_display}"), format!("Update · id = 10002 · tie = {fixture_tie_display}")] {
            assert!(review.nodes.iter().any(|(_, node)| node.role() == accesskit::Role::ListItem && node.label() == Some(label.as_str())));
        }
        click(cx, "postgres-data-transfer-apply");
        assert!(pending().is_none(), "confirmed transfer releases the recovery record");
        assert_digest_only_journal();
        let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
        assert!(snapshot.nodes.iter().any(|(_, node)| node.label() == Some("Transfer complete · 1 inserted · 1 updated")));
        let history = audit::recent().expect("read transfer outcome");
        assert!(history.iter().any(|item| item.operation == audit::Operation::Transfer && item.outcome == audit::Outcome::Applied));
        click(cx, "postgres-data-transfer-refresh");
        page.read_with(cx, |page, _| {
            let report = page.postgres.data_report.as_ref().expect("fresh comparison");
            let result = &report.comparison;
            assert_eq!((result.source_only, result.target_only, result.changed, result.unchanged), (0, 1, 0, 10003));
            assert!(result.paged && report.transfer.is_none());
        });
    }
    click(cx, "postgres-data-comparison-close");
    assert!(page.read_with(cx, |page, _| page.postgres.data_report.is_none() && page.postgres.session.as_ref().unwrap().data.preview.is_some()));
}

const TRANSFER_LOCK_DIR: &str = "DATAFLECT_TEST_NATIVE_LARGE_COMPARE_LOCK_DIR";
const TRANSFER_LOCK_TIMEOUT: Duration = Duration::from_secs(15);

fn transfer_fixture_state() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var_os("DATAFLECT_STATE_DIR").expect("disposable fixture state"))
        .canonicalize()
        .expect("resolve the disposable fixture state")
}

struct FixtureTransferJobLock {
    child: Child,
    signals: tempfile::TempDir,
}

impl FixtureTransferJobLock {
    fn spawn() -> Self {
        let signals = tempfile::Builder::new().prefix("transfer-job-lock-").tempdir_in(transfer_fixture_state()).expect("private transfer lock signals");
        let (_, module) = module_path!().split_once("::").expect("compiled test module path");
        let test = format!("{module}::native_workspace_compares_large_table_pages_across_saved_endpoints");
        let child = Command::new(std::env::current_exe().expect("current test binary"))
            .args(["--exact", &test, "--nocapture"])
            .env("DATAFLECT_TEST_NATIVE_LARGE_COMPARE_MULTI", "hold-list-lock")
            .env(TRANSFER_LOCK_DIR, signals.path())
            .spawn()
            .expect("start independent transfer lock holder");
        let mut guard = Self { child, signals };
        let deadline = Instant::now() + TRANSFER_LOCK_TIMEOUT;
        while !guard.signals.path().join("ready").is_file() {
            assert!(guard.child.try_wait().expect("read lock holder status").is_none(), "lock holder exited before claiming the job");
            assert!(Instant::now() < deadline, "lock holder did not signal ready");
            std::thread::sleep(Duration::from_millis(10));
        }
        guard
    }

    fn release(mut self) {
        std::fs::write(self.signals.path().join("release"), []).expect("release the independent transfer lock");
        let deadline = Instant::now() + TRANSFER_LOCK_TIMEOUT;
        loop {
            if let Some(status) = self.child.try_wait().expect("read lock holder status") {
                assert!(status.success() && self.signals.path().join("done").is_file(), "lock holder did not finish the handshake");
                break;
            }
            assert!(Instant::now() < deadline, "lock holder did not exit after release");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for FixtureTransferJobLock {
    fn drop(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn hold_fixture_transfer_job(journal: &crate::workbench::database_glue::transfer_journal::Store, scope: &str) {
    let signals = std::path::PathBuf::from(std::env::var_os(TRANSFER_LOCK_DIR).expect("private fixture lock signals"))
        .canonicalize()
        .expect("resolve fixture lock signals");
    let state = transfer_fixture_state();
    assert_eq!(signals.parent(), Some(state.as_path()));
    assert!(signals.file_name().unwrap().to_string_lossy().starts_with("transfer-job-lock-"));
    let job = journal.job(scope).unwrap().expect("saved job from first process");
    assert_eq!(job.completed, 1);
    let lease = journal.claim_job(&job).expect("claim job in another process");
    std::fs::write(signals.join("ready"), []).expect("signal claimed transfer job");
    let deadline = Instant::now() + TRANSFER_LOCK_TIMEOUT;
    while !signals.join("release").is_file() {
        assert!(Instant::now() < deadline, "release signal never arrived");
        std::thread::sleep(Duration::from_millis(10));
    }
    drop(lease);
    std::fs::write(signals.join("done"), []).expect("signal released transfer job");
}

fn assert_large_comparison(comparison: &Comparison, expected: (usize, usize, usize, usize)) {
    assert!(comparison.paged);
    assert_eq!((comparison.source_only, comparison.target_only, comparison.changed, comparison.unchanged), expected);
}

fn prepare_large_transfer_job(
    report: &Report,
    journal: &crate::workbench::database_glue::transfer_journal::Store,
    scope: &str,
    target: &RemoteRelation,
    leave_in_flight: bool,
) -> crate::workbench::database_glue::transfer_journal::Job {
    let pair = report.transfer.as_ref().and_then(transfer::Transfer::pair).expect("saved endpoint pair");
    let Intent::Data { relation: source, .. } = &pair.target.intent else { panic!("expected a source table comparison") };
    let prepared = jobs::prepare(&report.comparison, pair, source, target, None).expect("two reviewable groups");
    assert!(prepared.spec.metadata.is_some());
    assert_eq!(prepared.spec.groups.len(), 2);
    assert_eq!((prepared.spec.groups[0].inserted, prepared.spec.groups[0].updated), (25, 25));
    assert_eq!((prepared.spec.groups[1].inserted, prepared.spec.groups[1].updated), (1, 1));
    let job = journal.start_job(prepared.spec).expect("persist reviewed groups");
    let mut lease = journal.claim_job(&job).expect("claim fixture job");
    let checkpoint =
        jobs::apply_group(&mut lease, pair, target, scope, &job.spec.groups[0], &prepared.plans[0], &QueryCancellation::default()).unwrap_or_else(|stop| {
            match stop {
                jobs::Stop::Failed(detail) => panic!("first group failed: {detail}"),
                _ => panic!("first group did not reach the durable checkpoint"),
            }
        });
    assert_eq!(checkpoint.completed, 1);
    if leave_in_flight {
        let batch = reconciliation::batch(scope.to_owned(), &prepared.plans[1]).expect("exact second group");
        lease.stage_group(batch, &job.spec.groups[1].digest).expect("persist in-flight second group without sending it");
    }
    checkpoint
}

#[gpui::test]
fn native_workspace_compares_complete_table_data_across_saved_endpoints(cx: &mut gpui::TestAppContext) {
    let Ok(flavor) = std::env::var("DATAFLECT_TEST_COMPARISON_ENGINE") else {
        crate::test_sshd::skip_missing("native-data-comparison-fixture");
        return;
    };
    let Ok(relation) = std::env::var("DATAFLECT_TEST_COMPARISON_DATA_RELATION") else {
        crate::test_sshd::skip_missing("native-data-comparison-fixture");
        return;
    };
    assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some(), "use a disposable state directory for this test");
    let engine = match flavor.as_str() {
        "postgres" => Engine::Postgres,
        "mysql" | "mariadb" => Engine::Mysql,
        _ => panic!("unexpected data comparison fixture engine"),
    };
    let env = |name: &str| std::env::var(format!("DATAFLECT_TEST_COMPARISON_{name}")).unwrap();
    let fixture = |side: &str, title: &str, environment| {
        let endpoint = Endpoint::parse_for(engine, &env(side)).unwrap();
        let ca = read_ca(Path::new(&env(&format!("{side}_CA")))).unwrap();
        let profile = Profile::new(title, endpoint, Some(ca), environment).unwrap();
        (profile, env(&format!("{side}_PASSWORD")), env(&format!("{side}_SCHEMA")))
    };
    let (source, source_password, source_schema) = fixture("SOURCE", "Data comparison source", Environment::Staging);
    let (target, target_password, target_schema) = fixture("TARGET", "Data comparison target", Environment::Production);
    let store = Store::open_default().unwrap();
    store.save(&source).unwrap();
    store.save(&target).unwrap();

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| {
        page.connect_postgres(source.endpoint.clone(), source.ca.clone(), Some(source.clone()), source_password, window, cx);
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
    let type_pick = |cx: &mut gpui::VisualTestContext, value: &str| {
        page.update_in(cx, |page, _, cx| {
            let picker = &page.postgres.picker.as_ref().expect("comparison picker open").picker;
            picker.update(cx, |picker, cx| picker.set_query(value.into(), cx));
        });
        cx.run_until_parked();
    };
    let open = |cx: &mut gpui::VisualTestContext, name: &str| {
        page.update_in(cx, |page, window, cx| {
            let filter = page.postgres.session.as_ref().unwrap().catalog_filter();
            filter.update(cx, |field, cx| field.set_text(name, cx));
            window.focus(&filter.focus_handle(cx));
        });
        cx.run_until_parked();
        enter(cx);
        page.read_with(cx, |page, _| {
            let session = page.postgres.session.as_ref().unwrap();
            assert_eq!(session.data.selected.as_ref().unwrap().name, name);
        });
    };
    let choose_profile = |cx: &mut gpui::VisualTestContext| {
        click(cx, "postgres-data-actions");
        cx.simulate_input("Compare data");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        type_pick(cx, "Data comparison target");
        enter(cx);
        type_pick(cx, &target_password);
        assert!(page.read_with(cx, |page, cx| {
            page.postgres.picker.as_ref().unwrap().picker.read(cx).shown_query() == "•".repeat(target_password.chars().count())
        }));
        enter(cx);
    };
    let compare = |cx: &mut gpui::VisualTestContext, table: &str| {
        choose_profile(cx);
        type_pick(cx, table);
        enter(cx);
    };

    open(cx, &relation);
    let (identity, preview) = page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        (session.data_identity(), session.data.preview.clone().unwrap())
    });
    compare(cx, &relation);
    assert!(cx.debug_bounds("postgres-data-comparison").is_some());
    page.read_with(cx, |page, _| {
        let report =
            page.postgres.data_report.as_ref().unwrap_or_else(|| panic!("comparison did not open: {:?}", page.postgres.notice.as_ref().map(Notice::label)));
        assert!(report.source.contains(&source_schema) && report.source.contains("Data comparison source"));
        assert!(report.target.contains(&target_schema) && report.target.contains("Data comparison target"));
        let result = &report.comparison;
        assert_eq!(result.key_columns, ["tenant_id", "row_id"]);
        assert_eq!((result.source_only, result.target_only, result.changed, result.unchanged, result.omitted), (1, 1, 3, 2, 0));

        let value = |text: &str, truncated: bool| DisplayValue::Text { value: text.to_owned(), truncated };
        let find = |tenant: &str, id: &str| result.differences.iter().find(|row| row.key == [value(tenant, false), value(id, false)]).unwrap();
        assert_eq!(find("2", "1").kind, DifferenceKind::SourceOnly);
        assert_eq!(find("2", "2").kind, DifferenceKind::TargetOnly);
        let null_empty = &find("1", "2").cells[0];
        assert_eq!(null_empty.column, "note");
        assert_eq!(null_empty.source, Some(DisplayValue::Null));
        assert_eq!(null_empty.target, Some(value("", false)));
        let tail = &find("1", "3").cells[0];
        assert_eq!(tail.column, "label");
        assert_eq!(tail.source, tail.target);
        assert!(matches!(tail.source, Some(DisplayValue::Text { truncated: true, .. })));
        let exact_change = &find("1", "4").cells;
        let payload = exact_change.iter().find(|cell| cell.column == "payload").unwrap();
        assert_eq!(payload.source, Some(DisplayValue::Blob { hex: "00ff80".into(), truncated: false }));
        assert_eq!(payload.target, Some(DisplayValue::Blob { hex: "00ff81".into(), truncated: false }));
        let amount = exact_change.iter().find(|cell| cell.column == "amount").unwrap();
        assert_eq!(amount.source, Some(value("1234567890123456789012345.12345678901234567890", false)));
        assert_eq!(amount.target, Some(value("1234567890123456789012345.12345678901234567891", false)));
    });

    cx.simulate_keystrokes("home down");
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.postgres.data_report.as_ref().unwrap().selected == Some(1)));

    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    cx.run_until_parked();
    for (selector, filter, rows) in [
        ("postgres-data-filter-source", Some(DifferenceKind::SourceOnly), 1),
        ("postgres-data-filter-target", Some(DifferenceKind::TargetOnly), 1),
        ("postgres-data-filter-changed", Some(DifferenceKind::Changed), 3),
        ("postgres-data-filter-all", None, 5),
    ] {
        click(cx, selector);
        page.read_with(cx, |page, _| {
            let report = page.postgres.data_report.as_ref().unwrap();
            assert_eq!(report.filter, filter);
            assert_eq!(report.visible_rows().count(), rows);
        });
    }
    click(cx, "postgres-data-comparison-close");
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().unwrap();
        assert!(page.postgres.data_report.is_none());
        assert_eq!(session.data_identity(), identity);
        assert_eq!(session.data.preview.as_ref(), Some(&preview));
    });
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    cx.run_until_parked();

    choose_profile(cx);
    type_pick(cx, &env("DATA_HIDDEN"));
    enter(cx);
    assert!(page.read_with(cx, |page, _| page.postgres.picker.is_some() && page.postgres.data_report.is_none()));
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();

    for (name, expected) in
        [("DATA_NO_KEY", "complete primary key"), ("DATA_SHAPE_MISMATCH", "different types"), ("DATA_KEY_MISMATCH", "different primary keys")]
    {
        let selection = env(name);
        open(cx, &selection);
        compare(cx, &selection);
        page.read_with(cx, |page, _| {
            assert!(page.postgres.data_report.is_none() && page.postgres.picker.is_none());
            let notice = page.postgres.notice.as_ref().map(Notice::label).expect("rejection visible");
            assert!(notice.contains(expected), "{notice}");
            assert_eq!(page.postgres.session.as_ref().unwrap().data.selected.as_ref().unwrap().name, selection);
        });
    }

    click(cx, "postgres-data-actions");
    cx.simulate_input("Compare data");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    type_pick(cx, "Data comparison target");
    store.remove(&target).unwrap();
    enter(cx);
    assert!(page.read_with(cx, |page, _| {
        matches!(page.postgres.notice, Some(Notice::SchemaCompareProfileChanged)) && page.postgres.picker.is_none() && page.postgres.data_report.is_none()
    }));
    store.remove(&source).unwrap();
}

#[cfg(unix)]
const SQLSERVER_COMPARE_FIXTURE: &str = "DATAFLECT_TEST_SQLSERVER_DATA_COMPARE";

/// A SQL Server comparison reads two complete snapshots through the real request builder and wire gate, and transfers the
/// selected rows under the exact managed rule SQL Server writes need: a review that announces an identity insert, then
/// an apply. A table beyond the snapshot limits is read in key-ordered scan pages.
#[cfg(unix)]
#[gpui::test]
#[ignore = "requires the isolated SQL Server data comparison test companion"]
fn sqlserver_compares_snapshots_and_scanned_pages(cx: &mut gpui::TestAppContext) {
    let fixture = std::path::PathBuf::from(std::env::var_os(SQLSERVER_COMPARE_FIXTURE).expect("isolated SQL Server comparison fixture"));
    assert_eq!(std::env::var_os("DATAFLECT_STATE_DIR").map(std::path::PathBuf::from), Some(fixture.join("state")));
    let _english = crate::i18n::LangGuard::set("en");
    let ca = read_ca(&fixture.join("ca.pem")).unwrap();
    let profile = |name, address| {
        let endpoint = Endpoint::parse_for(Engine::SqlServer, address).unwrap();
        Profile::new(name, endpoint, Some(ca.clone()), Environment::Staging).unwrap()
    };
    let source = profile("SQL Server compare source", "reader@127.0.0.1:11433 source_db");
    let target = profile("SQL Server compare target", "reader@127.0.0.1:11433 target_db");
    let store = Store::open_default().unwrap();
    store.save(&source).unwrap();
    store.save(&target).unwrap();
    let policy = policy::Policy::read_paths(&fixture.join("policy.json"), None);
    assert!(policy.allows_sqlserver_row_write(&target.endpoint, target.environment));
    assert!(!policy.allows_sqlserver_row_write(&source.endpoint, source.environment));
    let _policy_guard = store.test_sqlserver_row_policy(policy.clone());
    let relation = RemoteRelation { schema: "dbo".into(), name: "items".into(), kind: "table".into() };

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| {
        page.connect_postgres(source.endpoint.clone(), source.ca.clone(), Some(source.clone()), "source password".into(), window, cx);
    });
    cx.run_until_parked();
    page.update_in(cx, |page, window, cx| page.open_postgres_relation(relation.clone(), window, cx));
    cx.run_until_parked();

    let enter = |cx: &mut gpui::VisualTestContext| {
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    };
    let type_pick = |cx: &mut gpui::VisualTestContext, value: &str| {
        page.update_in(cx, |page, _, cx| {
            let picker = &page.postgres.picker.as_ref().expect("comparison picker open").picker;
            picker.update(cx, |picker, cx| picker.set_query(value.into(), cx));
        });
        cx.run_until_parked();
    };
    let compare = |cx: &mut gpui::VisualTestContext, table: &str| {
        let bounds = cx.debug_bounds("postgres-data-actions").expect("data actions are painted");
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        let labels = page.read_with(cx, |page, cx| page.postgres.picker.as_ref().unwrap().picker.read(cx).labels());
        assert!(labels.iter().any(|label| label == "Compare data…"), "{labels:?}");
        cx.simulate_input("Compare data");
        enter(cx);
        type_pick(cx, "SQL Server compare target");
        enter(cx);
        type_pick(cx, "target password");
        enter(cx);
        type_pick(cx, table);
        enter(cx);
    };

    compare(cx, "items");
    page.read_with(cx, |page, _| {
        let report =
            page.postgres.data_report.as_ref().unwrap_or_else(|| panic!("comparison did not open: {:?}", page.postgres.notice.as_ref().map(Notice::label)));
        let result = &report.comparison;
        assert!(!result.paged);
        assert_eq!(result.key_columns, ["id"]);
        assert_eq!((result.source_only, result.target_only, result.changed, result.unchanged, result.omitted), (1, 1, 1, 1, 0));
        let value = |text: &str| DisplayValue::Text { value: text.to_owned(), truncated: false };
        let find = |id: &str| result.differences.iter().find(|row| row.key == [value(id)]).unwrap();
        assert_eq!((find("2").kind, find("3").kind, find("1").kind), (DifferenceKind::SourceOnly, DifferenceKind::TargetOnly, DifferenceKind::Changed));
        assert_eq!(find("1").cells[0].source, Some(value("İzmir")));
        assert_eq!(find("1").cells[0].target, Some(value("Izmir")));
        // The source-only and the changed row may be transferred to the staging target; the target-only row is kept,
        // as the snapshot offered no deletion.
        let transfer = report.transfer.as_ref().expect("a transfer is offered to the staging target");
        assert!((find("2").can_transfer(), find("1").can_transfer(), find("3").can_transfer()) == (true, true, false));
        // Without the exact managed rule SQL Server writes need, no row may be reviewed.
        assert!(!transfer.write_allowed(&page.postgres.policy));
    });
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let has_label = |cx: &mut gpui::VisualTestContext, role, label: &str| {
        let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
        snapshot.to_tree().nodes.iter().any(|(_, node)| node.role() == role && node.label() == Some(label))
    };
    let select = |cx: &mut gpui::VisualTestContext, id: &str| {
        let index = page.read_with(cx, |page, _| {
            let value = DisplayValue::Text { value: id.to_owned(), truncated: false };
            page.postgres.data_report.as_ref().unwrap().comparison.differences.iter().position(|row| row.key == [value.clone()]).unwrap()
        });
        click(cx, ["postgres-data-row-0", "postgres-data-row-1", "postgres-data-row-2"][index]);
        click(cx, "postgres-data-transfer-select");
    };
    // Without the policy no row can be selected: the comparison says the policy blocks writes instead.
    assert!(cx.debug_bounds("postgres-data-transfer-select").is_none());
    page.update(cx, |page, cx| {
        page.postgres.policy = policy.clone();
        cx.notify();
    });
    cx.run_until_parked();
    select(cx, "2");
    select(cx, "1");
    click(cx, "postgres-data-transfer-review");
    assert!(
        page.read_with(cx, |page, _| page.postgres.data_report.as_ref().and_then(|report| report.transfer.as_ref()).is_some_and(transfer::Transfer::reviewing)),
        "the review did not open: {:?}",
        page.read_with(cx, |page, _| page.postgres.notice.as_ref().map(|notice| notice.label().to_owned()))
    );
    assert!(has_label(cx, accesskit::Role::Status, "1 insert · 1 update · 0 deletes"));
    assert!(has_label(
        cx,
        accesskit::Role::Status,
        "The target table's identity counter may advance to the inserted keys, even if the transfer is rolled back."
    ));
    assert!(!fixture.join("applied").exists(), "the review must not write");
    click(cx, "postgres-data-transfer-apply");
    assert!(has_label(cx, accesskit::Role::Status, "Transfer complete · 1 inserted · 1 updated"));
    assert!(fixture.join("applied").is_file());
    let outcomes = audit::recent().unwrap().into_iter().map(|entry| (entry.engine, entry.operation, entry.outcome)).collect::<Vec<_>>();
    assert_eq!(outcomes, [(Engine::SqlServer, audit::Operation::Transfer, audit::Outcome::Applied)]);
    click(cx, "postgres-data-comparison-close");

    compare(cx, "big");
    page.read_with(cx, |page, _| {
        let report = page
            .postgres
            .data_report
            .as_ref()
            .unwrap_or_else(|| panic!("paged comparison did not open: {:?}", page.postgres.notice.as_ref().map(Notice::label)));
        let result = &report.comparison;
        assert!(result.paged);
        assert_eq!((result.source_only, result.target_only, result.changed, result.unchanged), (2, 1, 1, 0));
        // These pages carry no layout revision, so nothing proves a transfer of their rows.
        assert!(report.transfer.is_none());
        assert!(result.differences.iter().all(|row| !row.can_transfer()));
    });
    store.remove(&target).unwrap();
    store.remove(&source).unwrap();
}

#[cfg(unix)]
#[test]
fn sqlserver_mock_companion_exercises_data_comparison() {
    use std::fs;

    if !matches!(audit::transport::Config::read(), Ok(None)) {
        eprintln!("Skipping the mock SQL Server comparison test because this machine has audit enrollment.");
        return;
    }
    const TEST: &str = "workbench::database_glue::postgres::schema_compare::data::tests::sqlserver_compares_snapshots_and_scanned_pages";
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
printf '%s\n' "$2" >> "$directory/operations"
has '"engine":"sqlserver"'
if [ "$2" = native-data-transfer ]; then
    # The target connection, read-only for the review and writable for the apply; the source is read through its own
    # read-only connection. Both name the reviewed layouts and revisions of the two snapshots.
    has '"database":"target_db","user":"reader","password":"target password","read_only":'
    has '"object":{"schema":"dbo","name":"items","kind":"table"}'
    has '"native_data_transfer":{"source":{"engine":"sqlserver","host":"127.0.0.1","port":11433,"database":"source_db","user":"reader","password":"source password","read_only":true'
    has '"environment":"staging","source_layout":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","target_layout":"9999999999999999999999999999999999999999999999999999999999999999"'
    has '{"key":["2222222222222222222222222222222222222222222222222222222222222222"],"source_revision":"eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee"}'
    has '{"key":["1111111111111111111111111111111111111111111111111111111111111111"],"source_revision":"cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc","target_revision":"6666666666666666666666666666666666666666666666666666666666666666"}'
    lacks '"3333333333333333333333333333333333333333333333333333333333333333"'
    [ ! -f "$directory/applied" ] || exit 1
    case "$request" in
      *'"review":true'*)
        has '"password":"target password","read_only":true'
        : > "$directory/reviewed"
        /bin/cat "$directory/transfer-review.json" ;;
      *)
        has '"password":"target password","read_only":false'
        [ -f "$directory/reviewed" ] || exit 1
        : > "$directory/applied"
        printf '{"native_data_transfer":{"rows":2,"identity_insert":true}}\n' ;;
    esac
    exit 0
fi
has '"read_only":true'
case "$request" in
  *'"database":"source_db"'*) side=source; has '"password":"source password"' ;;
  *'"database":"target_db"'*) side=target; has '"password":"target password"' ;;
  *) exit 1 ;;
esac
case "$2" in
  verify-profile) printf '{"profile_verified":true}\n' ;;
  objects) printf '{"objects":[{"schema":"dbo","name":"items","kind":"table"},{"schema":"dbo","name":"big","kind":"table"}]}\n' ;;
  sql-catalog) printf '{"sql_catalog":{"tables":[{"schema":"dbo","name":"items","columns":["id","name"]}],"truncated":false}}\n' ;;
  open-object|relation-structure)
    has '"object":{"schema":"dbo","name":"items","kind":"table"}'
    /bin/cat "$directory/$2.json" ;;
  native-data-snapshot)
    lacks '"native_data_scan"'
    lacks '"native_data_probe"'
    lacks '"browse"'
    case "$request" in
      *'"object":{"schema":"dbo","name":"items","kind":"table"}'*) /bin/cat "$directory/snapshot-$side.json" ;;
      *'"object":{"schema":"dbo","name":"big","kind":"table"}'*) printf '{"native_data_issue":{"code":"limit"}}\n' ;;
      *) exit 1 ;;
    esac ;;
  native-data-scan)
    lacks '"native_data_probe"'
    lacks '"native_data_snapshot"'
    lacks '"browse"'
    case "$request" in
      *'"object":{"schema":"dbo","name":"big","kind":"table"}'*) /bin/cat "$directory/scan-$side-big.json" ;;
      *'"object":{"schema":"dbo","name":"items","kind":"table"}'*) /bin/cat "$directory/scan-$side-items.json" ;;
      *) exit 1 ;;
    esac ;;
  *) exit 1 ;;
esac
"#,
    );
    let write = |name: &str, value: serde_json::Value| fs::write(fixture.path().join(name), serde_json::to_vec(&value).unwrap()).unwrap();
    let text = |value: &str| serde_json::json!({"kind":"text","text":value});
    write(
        "open-object.json",
        serde_json::json!({"grid":{"columns":["id","name"],"rows":[[text("1"), text("İzmir")], [text("2"), text("iki")]],"more_rows":false,"hidden_columns":0}}),
    );
    let columns = [("id", "int", false, 1), ("name", "nvarchar(40)", true, 0)].map(|(name, data_type, nullable, primary_key)| {
        serde_json::json!({"name":name, "data_type":data_type, "nullable":nullable, "primary_key":primary_key, "identity":false, "generated":false})
    });
    write(
        "relation-structure.json",
        serde_json::json!({"structure":{
            "relation": {"schema":"dbo", "name":"items", "kind":"table"},
            "columns": columns,
            "constraints": [{"name":"PK_items","kind":"Primary key","definition":{"text":"PRIMARY KEY ([id])","truncated":false}}],
            "indexes": [], "columns_truncated": false, "constraints_truncated": false, "indexes_truncated": false
        }}),
    );
    // Digests as the driver writes them: the key is the digest of its key cell.
    let digest = |seed: char| seed.to_string().repeat(64);
    let row = |id: &str, key: char, name: &str, value: char, revision: char| {
        serde_json::json!({
            "revision": digest(revision),
            "key": [digest(key)],
            "cells": [{"digest": digest(key), "display": text(id)}, {"digest": digest(value), "display": text(name)}]
        })
    };
    let snapshot = |layout: char, rows: Vec<serde_json::Value>| {
        serde_json::json!({"native_data_snapshot":{
            "layout_revision": digest(layout),
            "columns": [
                {"name":"id","data_type":"int","kind":"integer","primary_key":1},
                {"name":"name","data_type":"nvarchar(40)","kind":"text","primary_key":0}
            ],
            "rows": rows,
            "deletion_supported": false
        }})
    };
    write("snapshot-source.json", snapshot('a', vec![row("1", '1', "İzmir", 'b', 'c'), row("2", '2', "iki", 'd', 'e'), row("4", '4', "dört", 'f', '0')]));
    write("snapshot-target.json", snapshot('9', vec![row("1", '1', "Izmir", '5', '6'), row("3", '3', "üç", '7', '8'), row("4", '4', "dört", 'f', '0')]));
    // The pages of the paged comparison: the source is `items` (its revisions are the snapshot's), the target `big`. Each
    // is one page keyed by its integer id, with no layout, as no transfer is offered.
    let page = |rows: &[(i64, char)]| {
        serde_json::json!({"native_data_scan":{
            "columns": [
                {"name":"id","data_type":"int","kind":"integer","primary_key":1},
                {"name":"name","data_type":"nvarchar(40)","kind":"text","primary_key":0}
            ],
            "shape": digest('e'),
            "through": rows.last().map(|(id, _)| vec![*id]),
            "has_more": false,
            "rows": rows.iter().map(|(id, revision)| serde_json::json!({"key":[id], "revision": digest(*revision)})).collect::<Vec<_>>()
        }})
    };
    write("scan-source-items.json", page(&[(1, 'c'), (2, 'e'), (4, '0')]));
    write("scan-target-big.json", page(&[(2, 'c'), (3, 'd')]));
    // The review of the source-only row 2 and the changed row 1, in the order of the comparison's rows.
    write(
        "transfer-review.json",
        serde_json::json!({"native_data_transfer":{
            "rows": 2,
            "statements": [
                "UPDATE [dbo].[items] SET [name]=CONVERT(nvarchar(40),@p1) WHERE [id]=CONVERT(int,@k1)",
                "INSERT INTO [dbo].[items] ([id],[name]) VALUES (CONVERT(int,@p1),CONVERT(nvarchar(40),@p2))"
            ],
            "identity_insert": true
        }}),
    );
    write(
        "policy.json",
        serde_json::json!({
            "version": 2, "allowed_write_environments": ["staging"], "endpoints": [
                {"engine":"sqlserver", "host":"127.0.0.1", "port":11433, "database":"target_db", "environment":"staging"}
            ]
        }),
    );
    fs::write(fixture.path().join("ca.pem"), "-----BEGIN CERTIFICATE-----\nQUJD\n-----END CERTIFICATE-----\n").unwrap();
    let child = Command::new(executable)
        .args(["--exact", TEST, "--ignored", "--test-threads=1", "--nocapture"])
        .env("DATAFLECT_STATE_DIR", fixture.path().join("state"))
        .env("DATAFLECT_CONFIG_DIR", fixture.path().join("config"))
        .env(SQLSERVER_COMPARE_FIXTURE, fixture.path())
        .env_remove("DATAFLECT_TEST_AUDIT_WRITE_CONTROL")
        .output()
        .expect("run isolated GPUI comparison test");
    assert!(
        child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
        "isolated GPUI comparison test failed ({})\n{}\n{}",
        child.status,
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    let operations = fs::read_to_string(fixture.path().join("operations")).unwrap();
    assert_eq!(operations.lines().filter(|operation| *operation == "native-data-snapshot").count(), 4, "{operations}");
    // The selected rows are reviewed, then applied, once each; the big table is read in one page per side and nothing
    // probes.
    assert_eq!(operations.lines().filter(|operation| *operation == "native-data-transfer").count(), 2, "{operations}");
    assert!(fixture.path().join("applied").is_file());
    assert_eq!(operations.lines().filter(|operation| *operation == "native-data-scan").count(), 2, "{operations}");
    assert!(!operations.lines().any(|operation| operation == "native-data-probe"), "{operations}");
}

#[cfg(unix)]
const SQLSERVER_JOB_FIXTURE: &str = "DATAFLECT_TEST_SQLSERVER_TRANSFER_JOB";

/// A paged SQL Server comparison prepares a transfer job of two groups, recorded under the SQL Server scope of the target
/// table. The first process applies the first group and is interrupted with the second group staged but not sent; the
/// second process reopens the comparison, proves the staged group was not applied, and continues the job to its end.
#[cfg(unix)]
#[gpui::test]
#[ignore = "requires the isolated SQL Server transfer job test companion"]
fn sqlserver_transfer_job_resumes_after_an_interrupted_group(cx: &mut gpui::TestAppContext) {
    use crate::workbench::database_glue::transfer_journal::Store as Journal;

    let fixture = std::path::PathBuf::from(std::env::var_os(SQLSERVER_JOB_FIXTURE).expect("isolated SQL Server transfer job fixture"));
    assert_eq!(std::env::var_os("DATAFLECT_STATE_DIR").map(std::path::PathBuf::from), Some(fixture.join("state")));
    let resuming = std::fs::read_to_string(fixture.join("phase")).unwrap().trim() == "resume";
    let _english = crate::i18n::LangGuard::set("en");
    let ca = read_ca(&fixture.join("ca.pem")).unwrap();
    let profile = |name, address| {
        let endpoint = Endpoint::parse_for(Engine::SqlServer, address).unwrap();
        Profile::new(name, endpoint, Some(ca.clone()), Environment::Staging).unwrap()
    };
    let store = Store::open_default().unwrap();
    let (source, target) = if resuming {
        let saved = store.load().unwrap();
        let find = |name: &str| saved.iter().find(|profile| profile.name == name).expect("profile from the first process").clone();
        (find("SQL Server job source"), find("SQL Server job target"))
    } else {
        let source = profile("SQL Server job source", "reader@127.0.0.1:11433 source_db");
        let target = profile("SQL Server job target", "reader@127.0.0.1:11433 target_db");
        store.save(&source).unwrap();
        store.save(&target).unwrap();
        (source, target)
    };
    let policy = policy::Policy::read_paths(&fixture.join("policy.json"), None);
    assert!(policy.allows_sqlserver_row_write(&target.endpoint, target.environment));
    let _policy_guard = store.test_sqlserver_row_policy(policy.clone());
    let table = RemoteRelation { schema: "dbo".into(), name: "big".into(), kind: "table".into() };
    // The job is kept under the target table's SQL Server scope, which names the database: the same table of another
    // database on the server is another scope.
    let journal = Journal::open_default().unwrap();
    let scope = reconciliation::scope(&target.endpoint, &table);
    let other_database = Endpoint::parse_for(Engine::SqlServer, "reader@127.0.0.1:11433 source_db").unwrap();
    assert_ne!(scope, reconciliation::scope(&other_database, &table));
    let pending = || journal.pending(&scope).unwrap();

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
        Some(Page::Database(page)) => page,
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| {
        page.postgres.policy = policy.clone();
        page.connect_postgres(source.endpoint.clone(), source.ca.clone(), Some(source.clone()), "source password".into(), window, cx);
    });
    cx.run_until_parked();
    page.update_in(cx, |page, window, cx| page.open_postgres_relation(table.clone(), window, cx));
    cx.run_until_parked();
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let pick = |cx: &mut gpui::VisualTestContext, value: &str| {
        page.update_in(cx, |page, _, cx| {
            let picker = &page.postgres.picker.as_ref().expect("comparison picker open").picker;
            picker.update(cx, |picker, cx| picker.set_query(value.into(), cx));
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    };
    let has_label = |cx: &mut gpui::VisualTestContext, label: &str| {
        let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
        snapshot.to_tree().nodes.iter().any(|(_, node)| node.label() == Some(label))
    };
    click(cx, "postgres-data-actions");
    cx.simulate_input("Compare data");
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    pick(cx, "SQL Server job target");
    pick(cx, "target password");
    pick(cx, "big");

    if !resuming {
        assert!(journal.job(&scope).unwrap().is_none());
        page.read_with(cx, |page, _| {
            let report =
                page.postgres.data_report.as_ref().unwrap_or_else(|| panic!("comparison did not open: {:?}", page.postgres.notice.as_ref().map(Notice::label)));
            assert_large_comparison(&report.comparison, (55, 0, 0, 5));
            assert_eq!(report.comparison.job_candidates().expect("reviewable integer keys").rows.len(), 55);
        });
        click(cx, "postgres-data-job-review");
        assert!(cx.debug_bounds("postgres-data-job-start").is_some());
        assert!(journal.job(&scope).unwrap().is_none(), "review alone creates no job or group checkpoint");
        // The first group is applied through the real job runner, then the process stops with the second group staged:
        // as a crash after the journal saved the group and before the driver was asked to write it.
        let job = page.read_with(cx, |page, _| {
            let report = page.postgres.data_report.as_ref().expect("paged comparison");
            let pair = report.transfer.as_ref().and_then(transfer::Transfer::pair).expect("saved endpoint pair");
            let prepared = jobs::prepare(&report.comparison, pair, &table, &table, None).expect("two reviewable groups");
            assert_eq!(prepared.spec.scope, scope);
            let groups = prepared.spec.groups.iter().map(|group| (group.inserted, group.updated)).collect::<Vec<_>>();
            assert_eq!(groups, [(50, 0), (5, 0)]);
            let job = journal.start_job(prepared.spec).expect("persist reviewed groups");
            let mut lease = journal.claim_job(&job).expect("claim the job");
            let checkpoint = jobs::apply_group(&mut lease, pair, &table, &scope, &job.spec.groups[0], &prepared.plans[0], &QueryCancellation::default())
                .unwrap_or_else(|_| panic!("the first group did not reach its checkpoint"));
            let batch = reconciliation::batch(scope.clone(), &prepared.plans[1]).expect("exact second group");
            lease.stage_group(batch, &job.spec.groups[1].digest).expect("stage the second group without sending it");
            checkpoint
        });
        assert_eq!(job.completed, 1);
        // Staging the second group records a new attempt, which may fall in a later second than the checkpoint's.
        let mut stored = journal.job(&scope).unwrap().expect("the job is saved");
        assert!(stored.last_attempt_at >= job.last_attempt_at, "an attempt time never moves back");
        stored.last_attempt_at = job.last_attempt_at;
        assert_eq!(stored, job);
        assert!(pending().is_some(), "the staged group is pending until it is verified");
        let listed = journal.jobs().unwrap();
        assert!(listed.iter().any(|record| record.job.spec.scope == scope), "the job is listed under the SQL Server scope");
        assert!(fixture.join("applied-1").is_file() && !fixture.join("applied-2").exists());
        return;
    }

    // Reopened: the staged group's rows are absent from the target, as before it, so it is cleared as not applied and the
    // remaining group is offered again.
    assert!(cx.debug_bounds("postgres-data-job-status").is_some());
    let completed = || journal.job(&scope).unwrap().expect("job from the first process").completed;
    assert_eq!(completed(), 1);
    assert!(pending().is_none(), "the staged group was proved not applied");
    assert!(has_label(cx, "The remaining groups match the saved review. Continue to apply them."));
    page.read_with(cx, |page, _| {
        let report = page.postgres.data_report.as_ref().expect("reopened transfer job");
        assert_large_comparison(&report.comparison, (5, 0, 0, 55));
    });
    assert!(!fixture.join("applied-2").exists());
    click(cx, "postgres-data-job-continue");
    assert_eq!(completed(), 2);
    assert!(pending().is_none());
    assert!(fixture.join("applied-2").is_file());
    assert!(has_label(cx, "Transfer job complete"));
    let outcomes = audit::recent().unwrap().into_iter().map(|entry| (entry.engine, entry.operation, entry.outcome)).collect::<Vec<_>>();
    assert_eq!(outcomes, [(Engine::SqlServer, audit::Operation::Transfer, audit::Outcome::Applied); 2]);
}

#[cfg(unix)]
#[test]
fn sqlserver_mock_companion_exercises_transfer_jobs() {
    use std::{fs, process::Command};

    if !matches!(audit::transport::Config::read(), Ok(None)) {
        eprintln!("Skipping the mock SQL Server transfer job test because this machine has audit enrollment.");
        return;
    }
    const TEST: &str = "workbench::database_glue::postgres::schema_compare::data::tests::sqlserver_transfer_job_resumes_after_an_interrupted_group";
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
printf '%s\n' "$2" >> "$directory/operations"
has '"engine":"sqlserver"'
if [ "$2" = native-data-transfer ]; then
    # A job group is applied without a review, through the writable target connection; the source is read through its
    # own read-only connection, and the rows are the group's integer keys with their reviewed revisions.
    has '"database":"target_db","user":"reader","password":"target password","read_only":false'
    has '"object":{"schema":"dbo","name":"big","kind":"table"}'
    has '"native_data_transfer":{"source":{"engine":"sqlserver","host":"127.0.0.1","port":11433,"database":"source_db","user":"reader","password":"source password","read_only":true'
    has '"environment":"staging","source_layout":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","target_layout":"9999999999999999999999999999999999999999999999999999999999999999"'
    lacks '"review":true'
    lacks '"target_revision"'
    case "$request" in
      *'"rows":[{"signed_key":[6],'*) group=1; rows=50 ;;
      *'"rows":[{"signed_key":[56],'*) group=2; rows=5 ;;
      *) exit 1 ;;
    esac
    [ ! -f "$directory/applied-$group" ] || exit 1
    : > "$directory/applied-$group"
    printf '{"native_data_transfer":{"rows":%s}}\n' "$rows"
    exit 0
fi
has '"read_only":true'
case "$request" in
  *'"database":"source_db"'*) side=source; has '"password":"source password"' ;;
  *'"database":"target_db"'*) side=target; has '"password":"target password"' ;;
  *) exit 1 ;;
esac
state=0
[ ! -f "$directory/applied-1" ] || state=1
[ ! -f "$directory/applied-2" ] || state=2
case "$2" in
  verify-profile) printf '{"profile_verified":true}\n' ;;
  objects) printf '{"objects":[{"schema":"dbo","name":"big","kind":"table"}]}\n' ;;
  sql-catalog) printf '{"sql_catalog":{"tables":[{"schema":"dbo","name":"big","columns":["id","name"]}],"truncated":false}}\n' ;;
  open-object|relation-structure)
    has '"object":{"schema":"dbo","name":"big","kind":"table"}'
    /bin/cat "$directory/$2.json" ;;
  native-data-snapshot)
    has '"object":{"schema":"dbo","name":"big","kind":"table"}'
    printf '{"native_data_issue":{"code":"limit"}}\n' ;;
  native-data-scan)
    has '"object":{"schema":"dbo","name":"big","kind":"table"}'
    if [ "$side" = source ]; then /bin/cat "$directory/scan-source.json"; else /bin/cat "$directory/scan-target-$state.json"; fi ;;
  native-data-probe)
    [ "$side" = target ] || exit 1
    has '"object":{"schema":"dbo","name":"big","kind":"table"}'
    has '"native_data_probe":{"layout_revision":"9999999999999999999999999999999999999999999999999999999999999999","keys":[[56],[57],[58],[59],[60]]}'
    if [ "$state" = 2 ]; then /bin/cat "$directory/probe-after.json"; else printf '{"native_data_probe":{"revisions":[null,null,null,null,null]}}\n'; fi ;;
  *) exit 1 ;;
esac
"#,
    );
    let write = |name: &str, value: serde_json::Value| fs::write(fixture.path().join(name), serde_json::to_vec(&value).unwrap()).unwrap();
    let text = |value: &str| serde_json::json!({"kind":"text","text":value});
    write("open-object.json", serde_json::json!({"grid":{"columns":["id","name"],"rows":[[text("1"), text("eins")]],"more_rows":false,"hidden_columns":0}}));
    let columns = [("id", "int", false, 1), ("name", "nvarchar(40)", true, 0)].map(|(name, data_type, nullable, primary_key)| {
        serde_json::json!({"name":name, "data_type":data_type, "nullable":nullable, "primary_key":primary_key, "identity":false, "generated":false})
    });
    write(
        "relation-structure.json",
        serde_json::json!({"structure":{
            "relation": {"schema":"dbo", "name":"big", "kind":"table"},
            "columns": columns,
            "constraints": [{"name":"PK_big","kind":"Primary key","definition":{"text":"PRIMARY KEY ([id])","truncated":false}}],
            "indexes": [], "columns_truncated": false, "constraints_truncated": false, "indexes_truncated": false
        }}),
    );
    // Each row's revision is the same on both sides once it is copied; the target holds rows 1 to 5 at first, rows 1 to 55
    // after the first group and rows 1 to 60 after the second.
    let revision = |id: i64| format!("{:064x}", 0x1000 + id);
    let page = |layout: char, last: i64| {
        serde_json::json!({"native_data_scan":{
            "columns": [
                {"name":"id","data_type":"int","kind":"integer","primary_key":1},
                {"name":"name","data_type":"nvarchar(40)","kind":"text","primary_key":0}
            ],
            "layout_revision": layout.to_string().repeat(64),
            "shape": "e".repeat(64),
            "through": [last],
            "has_more": false,
            "rows": (1..=last).map(|id| serde_json::json!({"key":[id], "revision": revision(id)})).collect::<Vec<_>>()
        }})
    };
    write("scan-source.json", page('a', 60));
    for (state, last) in [(0, 5), (1, 55), (2, 60)] {
        write(&format!("scan-target-{state}.json"), page('9', last));
    }
    write("probe-after.json", serde_json::json!({"native_data_probe":{"revisions": (56..=60).map(revision).collect::<Vec<_>>()}}));
    write(
        "policy.json",
        serde_json::json!({
            "version": 2, "allowed_write_environments": ["staging"], "endpoints": [
                {"engine":"sqlserver", "host":"127.0.0.1", "port":11433, "database":"target_db", "environment":"staging"}
            ]
        }),
    );
    fs::write(fixture.path().join("ca.pem"), "-----BEGIN CERTIFICATE-----\nQUJD\n-----END CERTIFICATE-----\n").unwrap();
    for phase in ["prepare", "resume"] {
        fs::write(fixture.path().join("phase"), phase).unwrap();
        let child = Command::new(&executable)
            .args(["--exact", TEST, "--ignored", "--test-threads=1", "--nocapture"])
            .env("DATAFLECT_STATE_DIR", fixture.path().join("state"))
            .env("DATAFLECT_CONFIG_DIR", fixture.path().join("config"))
            .env(SQLSERVER_JOB_FIXTURE, fixture.path())
            .env_remove("DATAFLECT_TEST_AUDIT_WRITE_CONTROL")
            .output()
            .expect("run isolated GPUI transfer job test");
        assert!(
            child.status.success() && String::from_utf8_lossy(&child.stdout).contains("1 passed"),
            "isolated GPUI transfer job test failed in its {phase} phase ({})\n{}\n{}",
            child.status,
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
    }
    assert!(fixture.path().join("applied-1").is_file() && fixture.path().join("applied-2").is_file());
    let operations = fs::read_to_string(fixture.path().join("operations")).unwrap();
    // Each group is written once; the reopened job probes the staged group's keys before it continues.
    assert_eq!(operations.lines().filter(|operation| *operation == "native-data-transfer").count(), 2, "{operations}");
    assert_eq!(operations.lines().filter(|operation| *operation == "native-data-probe").count(), 1, "{operations}");
}
