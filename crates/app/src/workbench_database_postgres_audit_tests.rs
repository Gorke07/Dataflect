use super::*;
use audit::{Operation, Outcome};

#[gpui::test]
fn native_write_audit_filters_and_exports_exact_jsonl(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let directory = tempfile::tempdir().expect("temporary audit export destination");
    let record = |id: u64, operation, outcome, environment, engine| {
        serde_json::json!({
            "version": 1,
            "id": format!("{id:032x}"),
            "operation": operation,
            "outcome": outcome,
            "engine": engine,
            "environment": environment,
            "endpoint_fingerprint": format!("{:064x}", id + 20),
            "started_at_ms": id + 1_700_000_000_000,
            "finished_at_ms": id + 1_700_000_000_001,
        })
    };
    let expected = [record(5, "sql_write", "applied", "development", "mysql"), record(2, "sql_write", "applied", "development", "postgres")];
    let entries = [
        record(6, "sql_write", "applied", "staging", "postgres"),
        expected[0].clone(),
        record(4, "row_edit", "applied", "development", "postgres"),
        record(3, "sql_write", "rejected", "development", "postgres"),
        expected[1].clone(),
    ]
    .into_iter()
    .map(|value| serde_json::from_value::<audit::Entry>(value).expect("valid audit fixture record"))
    .collect::<Vec<_>>();
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    let history = |cx: &mut gpui::VisualTestContext| {
        page.update_in(cx, |page, window, cx| page.postgres.picker.as_ref().expect("audit picker").picker.read(cx).a11y_view(24, window))
    };
    let choose = |cx: &mut gpui::VisualTestContext, label: &str| {
        let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx));
        let node = snapshot
            .to_tree()
            .nodes
            .into_iter()
            .find_map(|(id, node)| (node.role() == accesskit::Role::ListBoxOption && node.label() == Some(label)).then_some(id))
            .unwrap_or_else(|| panic!("{label:?} missing from the workbench accessibility tree"));
        let request = accesskit::ActionRequest { action: accesskit::Action::Click, target_tree: accesskit::TreeId::ROOT, target_node: node, data: None };
        workbench.update_in(cx, |workbench, window, cx| workbench.a11y_action_for_test(&request, &snapshot, window, cx));
        cx.run_until_parked();
    };
    page.update_in(cx, |page, window, cx| page.show_audit_entries_for_test(entries, window, cx));
    cx.run_until_parked();

    const EXPORT: &str = "Export matching events as JSON Lines…";
    // The three excluded records fail exactly one of these filters.
    for (filter, value) in [("Operation", "SQL write"), ("Outcome", "Applied"), ("Environment", "Development")] {
        choose(cx, "Filter audit events…");
        choose(cx, filter);
        choose(cx, value);
    }
    let filtered = history(cx);
    assert_eq!(filtered.placeholder, "Database write audit history");
    assert_eq!(filtered.rows.iter().filter(|(label, _)| label == "SQL write · Applied").count(), 2);
    assert!(!filtered.rows.iter().any(|(label, _)| matches!(label.as_str(), "Row edit · Applied" | "SQL write · Rejected")));

    let export = |cx: &mut gpui::VisualTestContext, path: Option<&Path>| {
        choose(cx, EXPORT);
        assert!(cx.did_prompt_for_new_path(), "audit export should ask for a destination");
        cx.simulate_new_path_selection(|_| path.map(Path::to_path_buf));
        cx.run_until_parked();
    };
    export(cx, None);
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0, "cancelling leaves no export or staged file");
    let occupied = directory.path().join("existing.jsonl");
    std::fs::write(&occupied, "keep, exact\n").expect("occupied fixture path");
    export(cx, Some(&occupied));
    assert_eq!(std::fs::read_to_string(&occupied).unwrap(), "keep, exact\n");

    let destination = directory.path().join("filtered.jsonl");
    export(cx, Some(&destination));
    let jsonl = std::fs::read_to_string(&destination).expect("filtered export was published");
    assert!(jsonl.ends_with('\n'));
    let actual = jsonl.lines().map(|line| serde_json::from_str::<serde_json::Value>(line).expect("each line is a JSON audit record")).collect::<Vec<_>>();
    assert_eq!(actual, expected, "export keeps row order and only the permitted audit fields");
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2, "no staged file remains after export");

    choose(cx, "Filter audit events…");
    choose(cx, "Operation");
    choose(cx, "Database restore");
    let empty = history(cx);
    assert_eq!(empty.message.as_deref(), Some("No audit events match these filters."));
    assert!(!empty.rows.iter().any(|(label, _)| label == EXPORT));
    choose(cx, "Filter audit events…");
    choose(cx, "Clear filters");
    assert_eq!(history(cx).rows.len(), 7, "clearing filters restores all five entries and the two history actions");
    cx.simulate_input("Rejected");
    cx.run_until_parked();
    let searched = directory.path().join("searched.jsonl");
    export(cx, Some(&searched));
    let jsonl = std::fs::read_to_string(searched).expect("search-filtered export was published");
    assert_eq!(jsonl.lines().count(), 1);
    assert_eq!(serde_json::from_str::<serde_json::Value>(&jsonl).unwrap(), record(3, "sql_write", "rejected", "development", "postgres"));
}

#[gpui::test]
fn native_reviewed_sql_requires_managed_collector_before_live_write(cx: &mut gpui::TestAppContext) {
    use audit_enrollment::{Status, check_receiver};
    let Some(control) = std::env::var_os("DATAFLECT_TEST_AUDIT_WRITE_CONTROL").map(PathBuf::from) else {
        crate::test_sshd::skip_missing("native-managed-audit-write-fixture");
        return;
    };
    assert!(control.is_absolute(), "use an absolute disposable receiver control path");
    let _english = crate::i18n::LangGuard::set("en");
    let collector = audit_delivery::live_write_fixture().expect("disposable TLS collector");
    let fixture = |suffix: &str| std::env::var(format!("DATAFLECT_TEST_NATIVE_SQL_WRITE_{suffix}")).expect("PostgreSQL write fixture variable");
    assert_eq!(fixture("ENGINE"), "postgres");
    let endpoint = Endpoint::parse_for(Engine::Postgres, &fixture("ADDRESS")).expect("fixture writer endpoint");
    let reader = Endpoint::parse_for(Engine::Postgres, &fixture("READER")).expect("fixture reader endpoint");
    assert_eq!(endpoint.host, "127.0.0.1");
    assert_eq!(reader.host, "127.0.0.1");
    let relation = fixture("RELATION");
    assert_eq!(relation, "cmp_target.sql_write_rows");
    let ca = read_ca(Path::new(&fixture("CA"))).expect("fixture PostgreSQL CA");
    let profile = Profile::new("Managed audit SQL fixture", endpoint, Some(ca), Environment::Development).expect("fixture Development profile");
    profiles::Store::open_default().unwrap().save(&profile).unwrap();
    let reader_password = fixture("READER_PASSWORD");
    let verify_rows = |expected: &[&str]| {
        let preview = driver::query(
            reader.clone(),
            reader_password.clone(),
            profile.ca.as_deref(),
            &format!("SELECT label FROM {relation} ORDER BY id"),
            &QueryCancellation::default(),
        )
        .expect("read committed fixture rows from the independent PostgreSQL login");
        let wanted: Vec<_> = expected.iter().map(|&value| vec![Cell::Text { value: value.into(), complete: true }]).collect();
        assert_eq!(preview.rows, wanted);
    };
    let collector_control = |action| {
        assert!(std::process::Command::new(&control).arg(action).status().expect("control the disposable collector").success());
    };
    assert_eq!(check_receiver(&collector), Status::Verified);
    assert_eq!(collector.head().unwrap().sequence, 0);
    assert_eq!(collector.heartbeat().unwrap().sequence, 0, "heartbeat must not start or advance the audit chain");
    assert!(audit::recent().unwrap().is_empty());
    verify_rows(&["first", "second"]);

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1240.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| {
        page.connect_postgres(profile.endpoint.clone(), profile.ca.clone(), Some(profile.clone()), fixture("PASSWORD"), window, cx);
    });
    cx.run_until_parked();
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    click(cx, "postgres-document-1");
    let review_statement = |cx: &mut gpui::VisualTestContext, statement: &str| {
        let editor = page.read_with(cx, |page, _| page.postgres.session.as_ref().expect("connected SQL writer").sql.field.clone());
        editor.update(cx, |editor, cx| editor.set_text(statement, cx));
        cx.run_until_parked();
        click(cx, "postgres-sql-write-review");
        assert!(page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().sql.write_review_for_test().is_some()));
    };
    let review = |cx: &mut gpui::VisualTestContext, label: &str| {
        review_statement(cx, &format!("UPDATE {relation} SET label = '{label}' WHERE id = 1"));
    };
    let result_message =
        |cx: &gpui::VisualTestContext| page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().sql.write_result_for_test().map(str::to_owned));

    review(cx, "collector-untrusted-ca-forbidden");
    collector_control("use-untrusted-ca");
    let untrusted = audit_delivery::live_write_fixture().expect("valid document with an unrelated collector CA");
    assert_eq!(check_receiver(&untrusted), Status::CollectorUnverified);
    assert_eq!(collector.head().unwrap().sequence, 0, "the trusted connection still reaches the same collector");
    click(cx, "postgres-sql-write-confirm");
    assert_eq!(result_message(cx).as_deref(), Some(Notice::AuditDeliveryUnavailable.label()));
    verify_rows(&["first", "second"]);
    assert!(audit::recent().unwrap().is_empty(), "the TLS failure preceded the dispatch and its Started event");
    assert_eq!(collector.head().unwrap().sequence, 0);
    click(cx, "postgres-sql-write-back");
    collector_control("restore-ca");

    review(cx, "collector-online");
    assert_eq!(collector.head().unwrap().sequence, 0, "review alone must not publish a write attempt");
    verify_rows(&["first", "second"]);
    click(cx, "postgres-sql-write-confirm");
    assert_eq!(result_message(cx).as_deref(), Some("1 row affected."));
    assert_eq!(collector.head().unwrap().sequence, 2);
    verify_rows(&["collector-online", "second"]);
    click(cx, "postgres-sql-write-back");

    review(cx, "collector-offline-forbidden");
    collector_control("stop");
    assert_eq!(check_receiver(&collector), Status::CollectorUnverified);
    assert!(collector.head().is_err(), "the receiver must actually be offline before Confirm");
    click(cx, "postgres-sql-write-confirm");
    assert_eq!(result_message(cx).as_deref(), Some(Notice::AuditDeliveryUnavailable.label()));
    verify_rows(&["collector-online", "second"]);
    assert_eq!(audit::recent().unwrap().len(), 1, "the failed checkpoint read preceded the dispatch and its Started event");
    click(cx, "postgres-sql-write-back");

    collector_control("start");
    assert_eq!(collector.head().unwrap().sequence, 2, "restart reopens the same durable receiver");
    collector_control("rotate");
    assert_eq!(check_receiver(&collector), Status::CollectorUnverified);
    assert!(collector.head().is_err(), "the running collector has revoked the old token");
    let rotated = audit_delivery::live_write_fixture().expect("rotated fixture credential");
    assert_eq!(check_receiver(&rotated), Status::Verified);
    assert_eq!(rotated.heartbeat().unwrap().sequence, 2, "the new token retains the existing chain");
    review(cx, "collector-recovered");
    click(cx, "postgres-sql-write-confirm");
    assert_eq!(result_message(cx).as_deref(), Some("1 row affected."));
    assert_eq!(rotated.head().unwrap().sequence, 4);
    let previous_rows = ["collector-recovered", "second"];
    verify_rows(&previous_rows);
    click(cx, "postgres-sql-write-back");

    let batch = || audit::delivery(rotated.installation(), &rotated.binding()).unwrap().batch().unwrap();
    let recover_in_fresh_process = || {
        let (_, module) = module_path!().split_once("::").expect("audit test module");
        let name = format!("{module}::native_managed_audit_history_recovers_lost_ack_in_fresh_process");
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name, "--ignored", "--nocapture"])
            .output()
            .expect("reopen the local journal in a fresh GUI test process");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && stdout.contains("test result: ok. 1 passed;"), "{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
    };

    review(cx, "collector-missing-start-forbidden");
    collector_control("lose-started-ack");
    click(cx, "postgres-sql-write-confirm");
    assert_eq!(result_message(cx).as_deref(), Some(Notice::AuditDeliveryUnavailable.label()));
    verify_rows(&previous_rows);
    let started = batch();
    assert_eq!(started.acknowledged.sequence, 4);
    assert_eq!(started.pending.iter().map(|event| event.sequence).collect::<Vec<_>>(), [5, 6]);
    assert_eq!(rotated.head().unwrap(), started.pending[0].head(), "the Started event committed even though its reply was lost");
    let entries_after_start = audit::recent().unwrap();
    assert_eq!(entries_after_start.len(), 3);
    assert_eq!(entries_after_start.iter().filter(|entry| entry.outcome == Outcome::NotStarted).count(), 1);
    collector_control("reopen-delivery");
    recover_in_fresh_process();
    assert_eq!(audit::recent().unwrap(), entries_after_start);
    assert_eq!(batch().acknowledged, started.pending[1].head());
    assert!(batch().pending.is_empty());
    assert_eq!(rotated.head().unwrap().sequence, 6);
    verify_rows(&previous_rows);
    click(cx, "postgres-sql-write-back");

    review_statement(cx, &format!("INSERT INTO {relation} (id, label) VALUES (3, 'collector-missing-terminal')"));
    verify_rows(&previous_rows);
    collector_control("lose-applied-ack");
    click(cx, "postgres-sql-write-confirm");
    assert_eq!(result_message(cx).as_deref(), Some("1 row affected."));
    let applied_rows = ["collector-recovered", "second", "collector-missing-terminal"];
    verify_rows(&applied_rows);
    let applied = batch();
    assert_eq!(applied.acknowledged.sequence, 7);
    assert_eq!(applied.pending.iter().map(|event| event.sequence).collect::<Vec<_>>(), [8]);
    let terminal_head = rotated.head().unwrap();
    assert_eq!(terminal_head, applied.pending[0].head(), "the Applied event committed even though its reply was lost");
    let entries_after_apply = audit::recent().unwrap();
    assert_eq!(entries_after_apply.len(), 4);
    assert_eq!(entries_after_apply.iter().filter(|entry| entry.outcome == Outcome::Applied).count(), 3);
    collector_control("reopen-delivery");
    recover_in_fresh_process();
    assert_eq!(audit::recent().unwrap(), entries_after_apply);
    assert_eq!(batch().acknowledged, terminal_head);
    assert!(batch().pending.is_empty());
    assert_eq!(rotated.head().unwrap(), terminal_head, "history recovery acknowledged the same event without creating a new one");
    verify_rows(&applied_rows);
    click(cx, "postgres-sql-write-back");

    review(cx, "collector-offboarded-forbidden");
    collector_control("offboard");
    assert_eq!(check_receiver(&rotated), Status::CollectorUnverified);
    assert!(rotated.head().is_err(), "offboarding revoked the final credential");
    click(cx, "postgres-sql-write-confirm");
    assert_eq!(result_message(cx).as_deref(), Some(Notice::AuditDeliveryUnavailable.label()));
    verify_rows(&applied_rows);
    let entries = audit::recent().unwrap();
    assert_eq!(entries, entries_after_apply);
    assert!(entries.iter().all(|entry| entry.operation == Operation::SqlWrite));
}

#[gpui::test]
fn native_managed_audit_peer_can_apply_reviewed_sql(cx: &mut gpui::TestAppContext) {
    let Some(phase) = std::env::var_os("DATAFLECT_TEST_AUDIT_PEER_PHASE") else {
        crate::test_sshd::skip_missing("native-managed-audit-peer-fixture");
        return;
    };
    let (before_sequence, before_label, after_label) = match phase.to_str() {
        Some("before") => (0, "peer-initial", "peer-before"),
        Some("after") => (2, "peer-before", "peer-after"),
        _ => panic!("unexpected managed-audit peer phase"),
    };
    let state = PathBuf::from(std::env::var_os("DATAFLECT_STATE_DIR").expect("disposable peer state"));
    let config = PathBuf::from(std::env::var_os("DATAFLECT_CONFIG_DIR").expect("disposable peer config"));
    let root = PathBuf::from(std::env::var_os("DATAFLECT_TEST_NATIVE_PG_RECOVERY_SOCKET").expect("disposable PostgreSQL fixture"));
    assert!(root.is_absolute() && root.file_name().is_some_and(|name| name.to_string_lossy().starts_with("cydbr.")));
    assert_eq!(state, root.join("peer-state"));
    assert_eq!(config, root.join("peer-config"));

    let _english = crate::i18n::LangGuard::set("en");
    let collector = audit_delivery::live_write_fixture().expect("disposable peer TLS collector config");
    let head = collector.head().expect("authenticated peer head");
    assert_eq!(head.sequence, before_sequence);
    assert_eq!(collector.heartbeat().unwrap(), head, "heartbeat must leave the peer chain unchanged");
    let prior = audit::recent().unwrap();
    assert_eq!(prior.len(), before_sequence as usize / 2);
    assert!(prior.iter().all(|entry| entry.operation == Operation::SqlWrite && entry.outcome == Outcome::Applied));

    const RELATION: &str = "cmp_target.sql_write_peer_rows";
    const PROFILE: &str = "Managed audit peer SQL fixture";
    let fixture = |suffix: &str| std::env::var(format!("DATAFLECT_TEST_NATIVE_SQL_WRITE_{suffix}")).expect("PostgreSQL write fixture variable");
    assert_eq!(fixture("ENGINE"), "postgres");
    assert_eq!(fixture("RELATION"), RELATION);
    let endpoint = Endpoint::parse_for(Engine::Postgres, &fixture("ADDRESS")).expect("fixture peer writer endpoint");
    let reader = Endpoint::parse_for(Engine::Postgres, &fixture("READER")).expect("fixture peer reader endpoint");
    assert_eq!(endpoint.host, "127.0.0.1");
    assert_eq!(reader.host, endpoint.host);
    assert_eq!(reader.port, endpoint.port);
    assert_eq!(endpoint.database, "recovery_target");
    assert_eq!(reader.database, endpoint.database);
    assert_ne!(reader.user, endpoint.user);
    let ca = read_ca(Path::new(&fixture("CA"))).expect("fixture PostgreSQL CA");
    let store = profiles::Store::open_default().expect("disposable peer profile store");
    let saved = store.load().expect("load the isolated peer profile");
    let profile = if before_sequence == 0 {
        assert!(saved.is_empty());
        let profile = Profile::new(PROFILE, endpoint, Some(ca), Environment::Development).unwrap();
        store.save(&profile).unwrap();
        profile
    } else {
        let [profile] = saved.as_slice() else { panic!("expected only the existing peer profile") };
        assert_eq!(profile.name, PROFILE);
        assert_eq!(profile.endpoint, endpoint);
        assert_eq!(profile.ca.as_deref(), Some(ca.as_str()));
        assert!(profile.environment == Environment::Development);
        profile.clone()
    };
    let reader_password = fixture("READER_PASSWORD");
    let verify_row = |label: &str| {
        let rows = driver::query(
            reader.clone(),
            reader_password.clone(),
            profile.ca.as_deref(),
            &format!("SELECT label FROM {RELATION} WHERE id = 1"),
            &QueryCancellation::default(),
        )
        .expect("independent peer row read");
        assert_eq!(rows.rows, [vec![Cell::Text { value: label.into(), complete: true }]]);
    };
    verify_row(before_label);

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1240.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| {
        page.connect_postgres(profile.endpoint.clone(), profile.ca.clone(), Some(profile.clone()), fixture("PASSWORD"), window, cx);
    });
    cx.run_until_parked();
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    click(cx, "postgres-document-1");
    page.update(cx, |page, cx| {
        let sql = &page.postgres.session.as_ref().expect("connected peer writer").sql;
        sql.field.update(cx, |field, cx| field.set_text(&format!("UPDATE {RELATION} SET label = '{after_label}' WHERE id = 1"), cx));
    });
    cx.run_until_parked();
    click(cx, "postgres-sql-write-review");
    assert!(page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().sql.write_review_for_test().is_some()));
    verify_row(before_label);
    assert_eq!(collector.head().unwrap(), head, "review must leave the peer chain unchanged");
    assert_eq!(audit::recent().unwrap(), prior, "review alone must leave the local journal unchanged");
    click(cx, "postgres-sql-write-confirm");
    page.read_with(cx, |page, _| {
        assert_eq!(page.postgres.session.as_ref().unwrap().sql.write_result_for_test(), Some("1 row affected."));
    });
    verify_row(after_label);

    let applied = collector.head().unwrap();
    assert_eq!(applied.sequence, before_sequence + 2);
    let batch = audit::delivery(collector.installation(), &collector.binding()).unwrap().batch().unwrap();
    assert_eq!(batch.acknowledged, applied);
    assert!(batch.pending.is_empty());
    let entries = audit::recent().unwrap();
    assert_eq!(entries.len(), prior.len() + 1);
    assert_eq!(entries[0].operation, Operation::SqlWrite);
    assert_eq!(entries[0].outcome, Outcome::Applied);
    assert_eq!(&entries[1..], prior.as_slice(), "peer history must survive the process restart");
}

#[cfg(windows)]
#[gpui::test]
#[ignore = "requires the protected Windows machine audit fixture and its OS credential"]
fn native_windows_machine_audit_gates_reviewed_sql(cx: &mut gpui::TestAppContext) {
    use audit_enrollment::{Status, check_receiver};
    assert_eq!(std::env::var("GITHUB_ACTIONS").as_deref(), Ok("true"));
    assert_eq!(std::env::var("RUNNER_ENVIRONMENT").as_deref(), Ok("github-hosted"));
    for name in ["DATAFLECT_TEST_AUDIT_WRITE_CONTROL", "DATAFLECT_TEST_AUDIT_RECEIVER_CONFIG", "DATAFLECT_DATABASE_POLICY"] {
        assert!(std::env::var_os(name).is_none(), "machine audit acceptance cannot use {name}");
    }
    let state = PathBuf::from(std::env::var_os("DATAFLECT_STATE_DIR").expect("disposable state path"));
    assert!(state.is_absolute() && state.ends_with("reviewed-write/state") && state.is_dir());
    let _english = crate::i18n::LangGuard::set("en");
    let online = match std::env::var("DATAFLECT_TEST_WINDOWS_AUDIT_PHASE").as_deref() {
        Ok("offline") => false,
        Ok("online") => true,
        _ => panic!("expected an explicit Windows audit phase"),
    };
    let collector = audit::transport::Config::read().expect("protected machine enrollment").expect("configured enrollment");
    assert_eq!(check_receiver(&collector), if online { Status::Verified } else { Status::CollectorUnverified });
    let endpoint = Endpoint::parse_for(Engine::Postgres, &std::env::var("DATAFLECT_TEST_WINDOWS_AUDIT_ADDRESS").unwrap()).unwrap();
    assert_eq!(endpoint.host, "127.0.0.1");
    assert_eq!(endpoint.database, "recovery_target");
    assert_eq!(endpoint.user, "recovery_writer");
    let ca = read_ca(Path::new(&std::env::var_os("DATAFLECT_TEST_WINDOWS_AUDIT_CA").expect("disposable PostgreSQL CA"))).unwrap();
    let profile = Profile::new("Windows machine audit fixture", endpoint, Some(ca), Environment::Staging).unwrap();
    profiles::Store::open_default().unwrap().save(&profile).unwrap();
    assert!(audit::recent().unwrap().is_empty());
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1240.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| {
        let password = std::env::var("DATAFLECT_TEST_WINDOWS_AUDIT_PASSWORD").expect("disposable PostgreSQL password");
        page.connect_postgres(profile.endpoint.clone(), profile.ca.clone(), Some(profile.clone()), password, window, cx);
    });
    cx.run_until_parked();
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    click(cx, "postgres-document-1");
    let label = if online { "collector-online" } else { "collector-offline-forbidden" };
    page.update(cx, |page, cx| {
        let sql = &page.postgres.session.as_ref().expect("connected fixture writer").sql;
        sql.field.update(cx, |field, cx| field.set_text(&format!("UPDATE managed_audit_probe.items SET label = '{label}' WHERE id = 1"), cx));
    });
    cx.run_until_parked();
    click(cx, "postgres-sql-write-review");
    assert!(page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().sql.write_review_for_test().is_some()));
    assert!(audit::recent().unwrap().is_empty(), "review alone must leave the local journal unchanged");
    if online {
        assert_eq!(collector.head().unwrap().sequence, 0, "review alone must leave the collector chain unchanged");
    }
    click(cx, "postgres-sql-write-confirm");
    let expected = if online { "1 row affected." } else { Notice::AuditDeliveryUnavailable.label() };
    page.read_with(cx, |page, _| assert_eq!(page.postgres.session.as_ref().unwrap().sql.write_result_for_test(), Some(expected)));
    let entries = audit::recent().unwrap();
    if online {
        let [entry] = entries.as_slice() else { panic!("expected one managed SQL audit entry") };
        assert_eq!((entry.operation, entry.outcome), (Operation::SqlWrite, Outcome::Applied));
        let head = collector.head().expect("live collector head");
        assert_eq!(head.sequence, 2);
        let batch = audit::delivery(collector.installation(), &collector.binding()).unwrap().batch().unwrap();
        assert_eq!(batch.acknowledged, head);
        assert!(batch.pending.is_empty());
    } else {
        assert!(entries.is_empty(), "collector outage must precede the Started event");
    }
}

#[gpui::test]
#[ignore = "spawned by the disposable managed audit receipt-loss fixture"]
fn native_managed_audit_history_recovers_lost_ack_in_fresh_process(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    assert!(std::env::var_os("DATAFLECT_TEST_AUDIT_WRITE_CONTROL").is_some());
    let collector = audit_delivery::live_write_fixture().expect("disposable TLS collector");
    let batch = || audit::delivery(collector.installation(), &collector.binding()).unwrap().batch().unwrap();
    let before = batch();
    let expected = before.pending.last().expect("pending event from the prior process").head();
    let durable = audit::recent().unwrap();

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| {
        assert!(!page.postgres.connected(), "history retry uses no database session");
        page.open_database_audit(window, cx);
    });
    cx.run_until_parked();
    let history = page.update_in(cx, |page, window, cx| {
        assert!(!page.postgres.connected());
        page.postgres.picker.as_ref().expect("audit history picker").picker.read(cx).a11y_view(24, window)
    });
    assert_eq!(history.placeholder, "Database write audit history");
    assert!(history.message.as_deref().is_some_and(|message| message.contains("Central audit delivery is up to date.")));
    for (outcome, label) in [(Outcome::NotStarted, "SQL write · Not started"), (Outcome::Applied, "SQL write · Applied")] {
        let count = durable.iter().filter(|entry| entry.operation == Operation::SqlWrite && entry.outcome == outcome).count();
        assert!(count > 0);
        assert_eq!(history.rows.iter().filter(|(row, _)| row == label).count(), count);
    }
    assert_eq!(audit::recent().unwrap(), durable);
    assert_eq!(collector.head().unwrap(), expected);
    let after = batch();
    assert_eq!(after.acknowledged, expected);
    assert!(after.pending.is_empty());
}

#[gpui::test]
fn native_write_audit_preserves_outcomes_without_sql_or_credentials(cx: &mut gpui::TestAppContext) {
    if std::env::var_os("DATAFLECT_TEST_NATIVE_DB_POLICY").is_none() {
        crate::test_sshd::skip_missing("native-database-audit-fixture");
        return;
    }
    let state = PathBuf::from(std::env::var_os("DATAFLECT_STATE_DIR").expect("use disposable app state"));
    let policy = PathBuf::from(std::env::var_os("DATAFLECT_DATABASE_POLICY").expect("use a disposable supplemental policy"));
    assert!(policy.is_absolute());
    let fixture = |name: &str| std::env::var(format!("DATAFLECT_TEST_NATIVE_SQL_WRITE_{name}")).expect("audit TLS fixture variable");
    let engine = match fixture("ENGINE").as_str() {
        "postgres" => Engine::Postgres,
        "mysql" => Engine::Mysql,
        _ => panic!("unexpected audit fixture engine"),
    };
    let endpoint = Endpoint::parse_for(engine, &fixture("ADDRESS")).expect("writable fixture endpoint");
    let reader = Endpoint::parse_for(engine, &fixture("READER")).expect("read-only verifier endpoint");
    let password = fixture("PASSWORD");
    let reader_password = fixture("READER_PASSWORD");
    let ca = read_ca(Path::new(&fixture("CA"))).expect("fixture CA");
    let relation = fixture("RELATION");
    let profile = Profile::new("Audit fixture private profile", endpoint, Some(ca), Environment::Development).expect("saved Development profile");
    let store = profiles::Store::open_default().expect("disposable profile catalog");
    store.save(&profile).expect("save audit fixture profile");
    let load = || audit::recent().expect("read durable local audit history");
    assert!(load().is_empty(), "the test requires a fresh audit journal");

    let verify = |want: &str| {
        let query = format!("SELECT label FROM {relation} ORDER BY id");
        let preview = driver::query(reader.clone(), reader_password.clone(), profile.ca.as_deref(), &query, &QueryCancellation::default())
            .expect("read committed fixture values");
        assert_eq!(
            preview.rows,
            [want, "second"].map(|value| vec![Cell::Text { value: value.to_owned(), complete: true }]),
            "audit state must agree with the actual database outcome"
        );
    };

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1240.), px(800.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let choose = |cx: &mut gpui::VisualTestContext, value: &str| {
        page.update_in(cx, |page, _, cx| {
            let picker = &page.postgres.picker.as_ref().expect("audit picker").picker;
            picker.update(cx, |picker, cx| picker.set_query(value.into(), cx));
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    };
    let picker = |cx: &mut gpui::VisualTestContext| {
        page.update_in(cx, |page, window, cx| page.postgres.picker.as_ref().expect("audit picker").picker.read(cx).a11y_view(12, window))
    };
    page.update_in(cx, |page, window, cx| {
        page.connect_postgres(profile.endpoint.clone(), profile.ca.clone(), Some(profile.clone()), password.clone(), window, cx);
    });
    cx.run_until_parked();
    click(cx, "postgres-document-1");
    let set_sql = |cx: &mut gpui::VisualTestContext, statement: &str| {
        let field = page.read_with(cx, |page, _| page.postgres.session.as_ref().expect("fixture TLS session").sql.field.clone());
        field.update(cx, |field, cx| field.set_text(statement, cx));
        cx.run_until_parked();
    };
    let review = |cx: &mut gpui::VisualTestContext, statement: &str| {
        set_sql(cx, statement);
        click(cx, "postgres-sql-write-review");
        assert!(page.read_with(cx, |page, _| page.postgres.session.as_ref().expect("fixture TLS session").sql.write_review_for_test().is_some()));
    };
    let result_message = |cx: &gpui::VisualTestContext| {
        page.read_with(cx, |page, _| page.postgres.session.as_ref().expect("fixture TLS session").sql.write_result_for_test().map(str::to_owned))
    };
    let sensitive_read = "audit-private-read-marker";
    set_sql(cx, &format!("SELECT '{sensitive_read}' AS visible_value"));
    click(cx, "postgres-run");
    assert!(page.read_with(cx, |page, _| page.postgres.session.as_ref().expect("fixture TLS session").sql.preview_for_test().is_some()));
    assert!(load().is_empty(), "reads are not write audit activity");

    let sensitive_write = "audit-private-write-marker";
    review(cx, &format!("UPDATE {relation} SET label = '{sensitive_write}' WHERE id = 1"));
    assert!(load().is_empty(), "a review with no submitted apply is not a write attempt");
    click(cx, "postgres-sql-write-confirm");
    assert_eq!(result_message(cx).as_deref(), Some("1 row affected."));
    verify(sensitive_write);
    click(cx, "postgres-sql-write-back");

    review(cx, &format!("UPDATE {relation} SET label = 'blocked' WHERE amount IS NULL"));
    click(cx, "postgres-sql-write-confirm");
    assert!(result_message(cx).is_some_and(|message| message.contains("rolled back")));
    verify(sensitive_write);
    click(cx, "postgres-sql-write-back");

    let sensitive_denied = "audit-private-denied-marker";
    review(cx, &format!("UPDATE {relation} SET label = '{sensitive_denied}' WHERE id = 1"));
    // The cached page still offers Confirm. Fresh authorization must reject it.
    let initial_policy = std::fs::read(&policy).expect("read the disposable policy");
    std::fs::write(&policy, br#"{"version":1,"allowed_write_environments":[]}"#).expect("revoke writes in the disposable policy");
    click(cx, "postgres-sql-write-confirm");
    assert_eq!(result_message(cx).as_deref(), Some(Notice::Failed(driver::ProbeError::PolicyDenied).label()));
    verify(sensitive_write);
    click(cx, "postgres-sql-write-back");

    let recorded = load();
    assert_eq!(recorded.len(), 3);
    for outcome in [Outcome::Applied, Outcome::Rejected, Outcome::Denied] {
        assert_eq!(recorded.iter().filter(|entry| entry.outcome == outcome).count(), 1, "audit outcome {outcome:?}");
    }
    for entry in &recorded {
        assert_eq!(entry.operation, Operation::SqlWrite);
        assert_eq!(entry.engine, engine);
        assert_eq!(entry.environment, Environment::Development);
        assert!(entry.finished_at_ms.is_some_and(|finished| finished >= entry.started_at_ms));
        assert_eq!(entry.endpoint_fingerprint, recorded[0].endpoint_fingerprint);
    }

    let sanitized = |text: &str| {
        for private in [
            sensitive_read,
            sensitive_write,
            sensitive_denied,
            password.as_str(),
            reader_password.as_str(),
            relation.as_str(),
            profile.name.as_str(),
            "BEGIN CERTIFICATE",
        ] {
            assert!(!text.contains(private), "private fixture material appeared in audit output");
        }
    };
    let audit_directory = state.join("database-audit");
    let snapshot = audit_directory.join("sealed-v2.bin");
    let original = std::fs::read(&snapshot).expect("read the sealed audit snapshot");
    sanitized(&String::from_utf8_lossy(&original));

    page.update_in(cx, |page, window, cx| page.disconnect_postgres(window, cx));
    cx.run_until_parked();
    for iteration in 0..2 {
        click(cx, "postgres-probe");
        choose(cx, "Write audit history");
        let history = picker(cx);
        assert_eq!(history.placeholder, "Database write audit history");
        assert_eq!(history.rows.iter().filter(|(label, _)| label.starts_with("SQL write · ")).count(), 3);
        for expected in ["SQL write · Applied", "SQL write · Denied by policy", "SQL write · Rejected"] {
            assert!(history.rows.iter().any(|(label, _)| label == expected), "audit history should show {expected}");
        }
        for (label, detail) in &history.rows {
            sanitized(label);
            if let Some(detail) = detail {
                sanitized(detail);
            }
        }
        if iteration == 0 {
            let applied = history.rows.iter().position(|(label, _)| label == "SQL write · Applied").expect("applied attempt");
            page.update_in(cx, |page, _, cx| {
                let picker = &page.postgres.picker.as_ref().expect("audit picker").picker;
                picker.update(cx, |picker, cx| picker.a11y_choose(applied, true, cx));
            });
            cx.run_until_parked();
            let detail = picker(cx);
            assert_eq!(detail.placeholder, "Database audit entry");
            if let Some(message) = &detail.message {
                sanitized(message);
            }
            assert!(detail.rows.iter().any(|(label, _)| label == "Copy audit entry"));
            choose(cx, "Copy audit entry");
            let clipboard = cx.read_from_clipboard().and_then(|item| item.text()).expect("sanitized audit entry copied");
            assert!(!clipboard.is_empty());
            sanitized(&clipboard);
        }
        if page.read_with(cx, |page, _| page.postgres.picker.is_some()) {
            cx.simulate_keystrokes("escape");
            cx.run_until_parked();
        }
    }
    assert_eq!(load().iter().map(|entry| &entry.id).collect::<Vec<_>>(), recorded.iter().map(|entry| &entry.id).collect::<Vec<_>>());

    std::fs::write(&policy, initial_policy).expect("allow writes in the disposable policy");
    page.update_in(cx, |page, window, cx| {
        page.connect_postgres(profile.endpoint.clone(), profile.ca.clone(), Some(profile.clone()), password.clone(), window, cx);
    });
    cx.run_until_parked();
    click(cx, "postgres-document-1");
    review(cx, &format!("UPDATE {relation} SET label = '{sensitive_denied}' WHERE id = 1"));
    let mut changed = original.clone();
    let applied = b"\"outcome\":\"applied\"";
    let offset = changed.windows(applied.len()).position(|field| field == applied).expect("find the applied outcome");
    changed[offset..offset + applied.len()].copy_from_slice(b"\"outcome\":\"unknown\"");
    std::fs::write(&snapshot, &changed).expect("change an outcome without its authentication tag");
    click(cx, "postgres-sql-write-confirm");
    assert_eq!(result_message(cx).as_deref(), Some(Notice::AuditUnavailable.label()));
    verify(sensitive_write);
    assert_eq!(std::fs::read(&snapshot).expect("read the modified snapshot"), changed);
    std::fs::write(snapshot, original).expect("restore the disposable audit snapshot");
    assert_eq!(load().len(), 3);

    store.remove(&profile).expect("remove disposable fixture profile");
}
