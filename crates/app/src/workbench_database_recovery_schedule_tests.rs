use super::*;
use crate::workbench::database_glue::recovery_jobs_store as jobs;
use jobs::{Cadence, JobSpec, Operation, Outcome, RunSource, Source, Store};
use rusqlite::{Connection, OpenFlags};

const READY: &str = "DATAFLECT_TEST_RECOVERY_SCHEDULE";
const FIXTURE_MISSING: &str = "native-recovery-schedule-fixture";

#[gpui::test]
fn scheduled_backup_failure_survives_reopening_in_recovery_history(cx: &mut gpui::TestAppContext) {
    if std::env::var_os(READY).is_none() || std::env::var_os("DATAFLECT_CONFIG_DIR").is_none() {
        crate::test_sshd::skip_missing(FIXTURE_MISSING);
        return;
    }
    assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some());
    let _english = crate::i18n::LangGuard::set("en");
    let files = tempfile::tempdir().unwrap();
    let root = files.path().canonicalize().unwrap();
    let source = root.join("private-source-name.sqlite");
    let folder = root.join("private-folder-name");
    Connection::open(&source).unwrap().execute_batch("CREATE TABLE customer(private_value TEXT)").unwrap();
    std::fs::create_dir(&folder).unwrap();
    let now = jobs::now().unwrap();
    let job = Store::open_default()
        .unwrap()
        .create(JobSpec { source: Source::SQLite(source), folder: folder.clone(), cadence: Cadence::Daily, enabled: true }, now - 86_400)
        .unwrap();
    std::fs::remove_dir(&folder).unwrap();
    if let Some(cli) = std::env::var_os("DATAFLECT_TEST_RECOVERY_CLI") {
        let result = std::process::Command::new(cli).arg("--run-database-backups").output().unwrap();
        assert_eq!(result.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&result.stderr);
        assert!(stderr.contains("The backup destination folder is missing or unavailable."), "{stderr}");
        assert!(!stderr.contains("private-"));
    } else {
        assert!(super::recovery_headless::run_due().is_err());
    }
    let snapshot = Store::open_default().unwrap().snapshot(now).unwrap();
    let run = snapshot.job_runs(&job.id).next().unwrap();
    assert_eq!(run.failure, Some(jobs::BackupFailure::DestinationUnavailable));
    let serialized = serde_json::to_string(run).unwrap();
    assert!(!serialized.contains("private-"));
    assert!(serialized.contains("destination_unavailable"));

    // Start the UI after the one-shot runner has finished. The normal menu loads the durable catalog.
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    let center = cx.debug_bounds("postgres-probe").unwrap().center();
    cx.simulate_click(center, gpui::Modifiers::none());
    cx.run_until_parked();
    for label in ["Recovery jobs", "Recovery run history", "Backup · Failed"] {
        cx.simulate_input(label);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    }
    let details = page.update_in(cx, |page, window, cx| page.postgres.picker.as_ref().unwrap().picker.read(cx).a11y_view(12, window).message.unwrap());
    assert!(details.contains("Failed stage: Prepare or write backup destination"), "{details}");
    assert!(details.contains("Failure reason: The backup destination folder is missing or unavailable."));
    assert!(!details.contains("private-"));
}

#[gpui::test]
fn bound_sqlite_schedule_rejects_replacement_in_both_runners_and_can_be_reselected(cx: &mut gpui::TestAppContext) {
    if std::env::var_os(READY).is_none() || std::env::var_os("DATAFLECT_CONFIG_DIR").is_none() {
        crate::test_sshd::skip_missing(FIXTURE_MISSING);
        return;
    }
    assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some(), "use disposable app state");
    let fixture = tempfile::tempdir().unwrap();
    let folder = fixture.path().canonicalize().unwrap();
    let source = folder.join("source.sqlite");
    let relocated = folder.join("original.sqlite");
    let backups = folder.join("backups");
    std::fs::create_dir(&backups).unwrap();
    let create = |path: &Path, value| {
        let connection = Connection::open(path).unwrap();
        connection.execute_batch("CREATE TABLE evidence(value INTEGER NOT NULL);").unwrap();
        connection.execute("INSERT INTO evidence VALUES(?1)", [value]).unwrap();
    };
    let select = |path: &Path| {
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap()
            .query_row("SELECT value FROM evidence", [], |row| row.get::<_, i64>(0))
            .unwrap()
    };
    let bound = || {
        let (identity, _) = super::super::recovery_jobs::sqlite_source_identity(&source).unwrap();
        Source::SQLiteBound { path: source.clone(), identity }
    };
    create(&source, 42_i64);
    let store = Store::open_default().unwrap();
    let now = jobs::now().unwrap();
    let spec = JobSpec { source: bound(), folder: backups.clone(), cadence: Cadence::Daily, enabled: true };
    let job = store.create(spec, now - 86_400).unwrap();
    // Ordinary writes to the selected file still belong to the same schedule.
    Connection::open(&source).unwrap().execute("UPDATE evidence SET value=43", []).unwrap();
    super::recovery_headless::run_due().expect("headless runner backs up the bound source");
    let snapshot = || store.snapshot(jobs::now().unwrap()).unwrap();
    let first = snapshot();
    assert_eq!(first.runs[0].outcome, Outcome::Succeeded);
    let archive = |run: &jobs::Run| backups.join(format!("dataflect-backup-{}-{}.sqlite", job.id, run.id));
    let retained = archive(&first.runs[0]);
    assert_eq!(select(&retained), 43);

    std::fs::rename(&source, &relocated).unwrap();
    create(&source, 99_i64);
    let queue = || store.queue(&snapshot().jobs[0], jobs::now().unwrap()).unwrap();
    queue();
    assert!(super::recovery_headless::run_due().is_err(), "headless runner refuses the unapproved file");
    assert_eq!(snapshot().runs[0].outcome, Outcome::Failed);
    assert_eq!(snapshot().runs[0].failure, Some(jobs::BackupFailure::SourceChanged));
    assert_eq!(std::fs::read_dir(&backups).unwrap().count(), 1);

    queue();
    let (_workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.update(|_, cx| recovery_runner::start(cx));
    cx.run_until_parked();
    let failed = snapshot();
    assert_eq!(failed.runs.len(), 3);
    assert_eq!(failed.runs[0].outcome, Outcome::Failed);
    assert_eq!(failed.runs[0].failure, Some(jobs::BackupFailure::SourceChanged));
    assert_eq!(failed.runs[2], first.runs[0]);
    assert_eq!(std::fs::read_dir(&backups).unwrap().count(), 1, "the foreground runner must not publish a file either");

    let spec = JobSpec { source: bound(), ..failed.jobs[0].spec.clone() };
    let reselected = store.update(&failed.jobs[0], spec, jobs::now().unwrap()).unwrap();
    assert_eq!(reselected.id, job.id);
    queue();
    cx.executor().advance_clock(std::time::Duration::from_secs(31));
    cx.run_until_parked();
    let last = snapshot();
    assert_eq!(last.runs[0].outcome, Outcome::Succeeded);
    assert_eq!(last.runs[0].job_id.as_deref(), Some(job.id.as_str()));
    assert_eq!(select(&archive(&last.runs[0])), 99);
    assert_eq!(select(&retained), 43);
    assert_eq!(select(&relocated), 43);
}

#[gpui::test]
fn recovery_jobs_keep_prior_success_visible_after_a_failed_attempt(cx: &mut gpui::TestAppContext) {
    let _english = crate::i18n::LangGuard::set("en");
    let fixture = tempfile::tempdir().expect("disposable recovery files");
    let folder = fixture.path().canonicalize().expect("absolute fixture directory");
    let source = folder.join("recovery-source.sqlite");
    let job_id = format!("{:032x}", 1);
    let other_job_id = format!("{:032x}", 2);
    let success_id = format!("{:032x}", 3);
    let failure_id = format!("{:032x}", 4);
    let artifact_name = format!("dataflect-backup-{job_id}-{success_id}.sqlite");
    let successful_at = 1_700_000_000;
    let failed_at = successful_at + 120;

    Connection::open(&source)
        .expect("open disposable SQLite source")
        .execute_batch("CREATE TABLE sample (value TEXT); INSERT INTO sample VALUES ('copied');")
        .expect("seed archive fixture");
    database::sqlite_recovery_copy(&source, &folder.join(&artifact_name), &QueryCancellation::default()).expect("publish a real prior backup");
    std::fs::remove_file(&source).expect("make the disposable source unavailable after its last success");

    let run = |id: &str, job_id: Option<&str>, started_at, operation, outcome| jobs::Run {
        id: id.to_owned(),
        job_id: job_id.map(str::to_owned),
        source: RunSource::SQLite,
        operation,
        started_at,
        finished_at: Some(started_at),
        failure: None,
        outcome,
    };
    let job = |id: &str, path: &Path| {
        serde_json::json!({
            "id": id,
            "spec": JobSpec { source: Source::SQLite(path.to_path_buf()), folder: folder.clone(), cadence: Cadence::Daily, enabled: true },
            "next_due": failed_at + 86_400,
            "revision": 1,
        })
    };
    let snapshot = serde_json::from_value::<jobs::Snapshot>(serde_json::json!({
        "version": 1,
        "jobs": [job(&job_id, &source), job(&other_job_id, &folder.join("other-source.sqlite"))],
        "runs": [
            run(&format!("{:032x}", 6), None, failed_at + 240, Operation::Restore, Outcome::Succeeded),
            run(&format!("{:032x}", 5), Some(&other_job_id), failed_at + 120, Operation::Backup, Outcome::Cancelled),
            run(&failure_id, Some(&job_id), failed_at, Operation::Backup, Outcome::Failed),
            run(&success_id, Some(&job_id), successful_at, Operation::Backup, Outcome::Succeeded),
        ],
    }))
    .expect("valid recovery snapshot");

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    let show_root = |cx: &mut gpui::VisualTestContext| {
        page.update_in(cx, |page, window, cx| page.show_recovery_jobs_for_test(snapshot.clone(), window, cx));
        cx.run_until_parked();
    };
    let picker = |cx: &mut gpui::VisualTestContext| {
        page.update_in(cx, |page, window, cx| page.postgres.picker.as_ref().expect("recovery picker").picker.read(cx).a11y_view(20, window))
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
    let time = |seconds: u64| format!("{} UTC", crate::compare_logic::utc_text(i64::try_from(seconds * 1_000).unwrap()));
    let last_attempt = format!("Last attempt {} · Failed", time(failed_at));
    let last_success = format!("Last successful backup {}", time(successful_at));
    let backup_file = format!("Backup file {artifact_name}");
    let assert_job_details = |cx: &mut gpui::VisualTestContext| {
        let detail = picker(cx);
        assert_eq!(detail.placeholder, "Recovery job");
        let message = detail.message.expect("job summary");
        assert!(message.lines().any(|line| line == last_attempt));
        assert!(message.lines().any(|line| line == last_success));
        assert!(message.lines().any(|line| line == backup_file));
    };
    let assert_scoped_history = |cx: &mut gpui::VisualTestContext| {
        let view = picker(cx);
        assert_eq!(view.placeholder, "Job run history");
        assert_eq!(view.rows.iter().map(|(label, _)| label.as_str()).collect::<Vec<_>>(), ["Back to recovery job", "Backup · Failed", "Backup · Succeeded"]);
    };

    show_root(cx);
    let summary = picker(cx);
    let detail = summary.rows.iter().find(|(label, _)| label == "recovery-source.sqlite").and_then(|(_, detail)| detail.as_ref()).expect("job status");
    assert!(detail.contains(&last_attempt));
    choose(cx, "recovery-source.sqlite");
    assert_job_details(cx);
    choose(cx, "Job run history…");
    assert_scoped_history(cx);
    choose(cx, "Backup · Succeeded");
    let successful_run = picker(cx);
    assert_eq!(successful_run.placeholder, "Recovery run");
    let message = successful_run.message.expect("successful run detail");
    assert!(message.lines().any(|line| line == backup_file));
    assert!(!message.contains(&*folder.to_string_lossy()), "run detail shows only the artifact basename");
    choose(cx, "Back to job run history");
    assert_scoped_history(cx);
    choose(cx, "Backup · Failed");
    let failed_run = picker(cx);
    let message = failed_run.message.expect("failed run detail");
    assert!(!message.contains("Backup file"));
    assert!(message.contains("No failure reason was recorded for this run."));
    choose(cx, "Back to job run history");
    choose(cx, "Back to recovery job");
    assert_job_details(cx);

    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    show_root(cx);
    choose(cx, "Recovery run history…");
    let global = picker(cx);
    assert_eq!(global.placeholder, "Recovery run history");
    assert!(global.rows.iter().any(|(label, _)| label == "Restore · Succeeded"));
    assert!(global.rows.iter().any(|(label, _)| label == "Backup · Cancelled"));
}

#[gpui::test]
fn recovery_scheduler_publishes_verified_sqlite_without_opening_database_manager(cx: &mut gpui::TestAppContext) {
    if std::env::var_os(READY).is_none() {
        crate::test_sshd::skip_missing(FIXTURE_MISSING);
        return;
    }
    assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some(), "use disposable app state");
    let fixture = tempfile::tempdir().expect("disposable SQLite schedule files");
    let directory = fixture.path().canonicalize().expect("normalized fixture directory");
    let source = directory.join("source.sqlite");
    let backup_folder = directory.join("backups");
    std::fs::create_dir(&backup_folder).expect("create backup folder");
    let original = Connection::open(&source).expect("open fixture SQLite");
    original
        .execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE audit_probe(id INTEGER PRIMARY KEY, note TEXT NOT NULL, payload BLOB NOT NULL);
             INSERT INTO audit_probe VALUES(1,'çağrı 🌊',X'00FF80');
             INSERT INTO audit_probe VALUES(2,'東京',X'');",
        )
        .expect("write committed WAL rows");

    let now = jobs::now().expect("system clock");
    let historic = now.checked_sub(3 * 24 * 60 * 60).expect("clock past fixture schedule");
    let store = Store::open_default().expect("open scheduler storage");
    let mut spec = JobSpec { source: Source::SQLite(source), folder: backup_folder.clone(), cadence: Cadence::Daily, enabled: false };
    let paused = store.create(spec.clone(), historic).expect("save paused job");

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.update(|_, app| recovery_runner::start(app));
    cx.run_until_parked();
    let assert_closed = |cx: &gpui::VisualTestContext| {
        assert!(workbench.read_with(cx, |workbench, _| !matches!(workbench.tabs.page.as_ref(), Some(Page::Database(_)))));
    };
    let runs_for = |id: &str| {
        Store::open_default()
            .expect("reopen scheduler store")
            .snapshot(jobs::now().expect("system clock"))
            .expect("load persisted history")
            .runs
            .into_iter()
            .filter(|run| run.job_id.as_deref() == Some(id))
            .collect::<Vec<_>>()
    };
    assert_closed(cx);
    assert!(runs_for(&paused.id).is_empty(), "paused schedules must not be claimed");
    assert_eq!(std::fs::read_dir(&backup_folder).expect("inspect backup directory").count(), 0);

    spec.enabled = true;
    let resumed = store.update(&paused, spec, historic).expect("resume the scheduled job");
    assert!(resumed.next_due <= now, "resumed fixture job is due");
    cx.executor().advance_clock(std::time::Duration::from_secs(31));
    cx.run_until_parked();
    assert_closed(cx);

    let runs = runs_for(&resumed.id);
    let [written] = runs.as_slice() else { panic!("expected exactly one scheduled run for the resumed job") };
    assert_eq!(written.outcome, Outcome::Succeeded);
    assert_eq!(workbench.read_with(cx, |workbench, _| workbench.notice_text()).as_deref(), Some("Scheduled database backup completed."));
    assert_eq!(written.operation, Operation::Backup);
    assert!(matches!(written.source, RunSource::SQLite));
    assert!(written.finished_at.is_some_and(|finished| finished >= written.started_at));
    let newest = Store::open_default().expect("reopen store").snapshot(jobs::now().expect("system clock")).expect("history").runs;
    assert_eq!(newest.first().expect("newest durable completed run").id, written.id);

    let archive = backup_folder.join(format!("dataflect-backup-{}-{}.sqlite", resumed.id, written.id));
    assert!(archive.is_file(), "success is committed only after the archive is published");
    assert_eq!(std::fs::read_dir(&backup_folder).expect("inspect published artifacts").count(), 1);
    let archive = Connection::open_with_flags(archive, OpenFlags::SQLITE_OPEN_READ_ONLY).expect("published SQLite backup");
    let check: String = archive.query_row("PRAGMA quick_check", [], |row| row.get(0)).expect("verify published backup");
    assert_eq!(check, "ok");
    let mut query = archive.prepare("SELECT note,hex(payload) FROM audit_probe ORDER BY id").expect("prepare archive read");
    let records = query
        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
        .expect("read published rows")
        .collect::<rusqlite::Result<Vec<_>>>()
        .expect("read independent SQLite copy");
    assert_eq!(records, [("çağrı 🌊".into(), "00FF80".into()), ("東京".into(), "".into())]);
    drop(query);
    drop(archive);

    // A second store handle acts as another app instance. Holding the
    // original run lease prevents both overlap and false interruption.
    let contending = Store::open_default().expect("second scheduler instance");
    let second_source = directory.join("interrupted.sqlite");
    Connection::open(&second_source).expect("second SQLite source");
    let contender = store
        .create(JobSpec { source: Source::SQLite(second_source), folder: backup_folder.clone(), cadence: Cadence::Daily, enabled: true }, historic)
        .expect("second job");
    let claimed = store.claim_due(now).expect("claim due job").expect("second job due");
    assert_eq!(claimed.job.id, contender.id);
    let in_progress = claimed.lease.id().to_owned();
    assert!(contending.claim_due(now).expect("check for due jobs in second instance").is_none());
    let Err(blocked) = contending.start_manual(RunSource::SQLite, Operation::Backup, now) else {
        panic!("live lease must block the second app");
    };
    assert_eq!(blocked.kind(), std::io::ErrorKind::WouldBlock);
    assert_eq!(runs_for(&contender.id)[0].outcome, Outcome::Running);
    drop(claimed.lease);
    let interrupted = runs_for(&contender.id);
    assert_eq!(interrupted.len(), 1);
    assert_eq!(interrupted[0].id, in_progress);
    assert_eq!(interrupted[0].outcome, Outcome::Interrupted);
    assert!(interrupted[0].finished_at.is_some());
    assert!(contending.claim_due(now).expect("interrupted interval is consumed").is_none());
    contending
        .start_manual(RunSource::SQLite, Operation::Backup, now)
        .expect("abandoned lease releases the lock")
        .finish(Outcome::Cancelled, now)
        .expect("finish second app test claim");
    assert_eq!(std::fs::read_dir(&backup_folder).expect("check for duplicate output").count(), 1);
}

#[gpui::test]
fn recovery_scheduler_does_not_back_up_a_server_without_vault_credentials(cx: &mut gpui::TestAppContext) {
    if std::env::var_os(READY).is_none() {
        crate::test_sshd::skip_missing(FIXTURE_MISSING);
        return;
    }
    let Some((engine, prefix)) = server_fixture() else {
        crate::test_sshd::skip_missing("native-recovery-server-schedule-fixture");
        return;
    };
    assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some(), "use disposable app state");
    let fixture = |name| std::env::var(format!("{prefix}{name}")).expect("disposable TLS server fixture");
    let endpoint = Endpoint::parse_for(engine, &fixture("SOURCE")).expect("fixture endpoint");
    let ca = read_ca(Path::new(&fixture("CA"))).expect("fixture CA");
    driver::verify(endpoint.clone(), fixture("SOURCE_PASSWORD"), Some(&ca), &QueryCancellation::default()).expect("fixture is reachable with verified TLS");
    let profile = Profile::new("Scheduled TLS fixture", endpoint, Some(ca), Environment::Unclassified).expect("saved server connection");
    let profiles = profiles::Store::open_default().expect("profile catalog");
    profiles.save(&profile).expect("persist non-secret metadata only");

    let folder = tempfile::tempdir().expect("disposable destination");
    let path = folder.path().canonicalize().expect("normalized fixture directory");
    let store = Store::open_default().expect("scheduler storage");
    let now = jobs::now().expect("system clock");
    let historic = now.checked_sub(3 * 24 * 60 * 60).expect("clock past fixture schedule");
    let source = recovery_runner::job_source(&profile).expect("eligible saved TLS backup source");
    let job = store.create(JobSpec { source, folder: path, cadence: Cadence::Daily, enabled: true }, historic).expect("save due job");

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.update(|_, app| recovery_runner::start(app));
    cx.run_until_parked();
    assert!(workbench.read_with(cx, |workbench, _| !matches!(workbench.tabs.page.as_ref(), Some(Page::Database(_)))));
    let history = Store::open_default().expect("reopen store").snapshot(jobs::now().expect("system clock")).expect("history");
    let run = history.runs.iter().find(|run| run.job_id.as_deref() == Some(job.id.as_str())).expect("durable missing credential outcome");
    assert_eq!(run.outcome, Outcome::Failed);
    assert_eq!(run.failure, Some(jobs::BackupFailure::CredentialUnavailable));
    assert_eq!(run.source, RunSource::Server(engine.recovery_engine().unwrap()));
    assert_eq!(std::fs::read_dir(folder.path()).expect("inspect server backup folder").count(), 0);
    profiles.remove(&profile).expect("remove disposable fixture profile");
}

fn server_fixture() -> Option<(Engine, &'static str)> {
    [(Engine::Postgres, "DATAFLECT_TEST_NATIVE_PG_RECOVERY_"), (Engine::Mysql, "DATAFLECT_TEST_NATIVE_MYSQL_RECOVERY_")]
        .into_iter()
        .find(|(_, prefix)| std::env::var_os(format!("{prefix}SOURCE")).is_some())
}

#[gpui::test]
fn recovery_scheduler_publishes_a_saved_server_backup_without_opening_database_manager(cx: &mut gpui::TestAppContext) {
    use std::io::Read as _;

    if std::env::var_os(READY).is_none() {
        crate::test_sshd::skip_missing(FIXTURE_MISSING);
        return;
    }
    let Some((engine, prefix)) = server_fixture() else {
        crate::test_sshd::skip_missing("native-recovery-server-schedule-fixture");
        return;
    };
    assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some(), "use disposable app state");
    let fixture = |name| std::env::var(format!("{prefix}{name}")).expect("disposable TLS fixture");
    let endpoint = Endpoint::parse_for(engine, &fixture("SOURCE")).expect("fixture endpoint");
    let ca = read_ca(Path::new(&fixture("CA"))).expect("fixture CA");
    let profile = Profile::new("Verified scheduled server fixture", endpoint, Some(ca), Environment::Unclassified).expect("saved direct connection");
    let profiles = profiles::Store::open_default().expect("disposable profile catalog");
    profiles.save(&profile).expect("persist non-secret profile metadata");
    let account = profile.endpoint.user.clone();
    let credential_key = profiles.credential_key(&profile);
    let password = fixture("SOURCE_PASSWORD").into_bytes();

    let folder = tempfile::tempdir().expect("disposable backup folder");
    let path = folder.path().canonicalize().expect("normalized fixture directory");
    let store = Store::open_default().expect("scheduler storage");
    let historic = jobs::now().expect("system clock").checked_sub(3 * 24 * 60 * 60).expect("clock past fixture schedule");
    let source = recovery_runner::job_source(&profile).expect("eligible saved TLS backup source");
    let spec = JobSpec { source, folder: path.clone(), cadence: Cadence::Daily, enabled: true };
    let job = store.create(spec.clone(), historic).expect("save due backup for approved endpoint");

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.update(|_, app| {
        app.set_global(recovery_runner::TestCredential { key: credential_key, account, password });
        recovery_runner::start(app);
    });
    cx.run_until_parked();
    let assert_closed = |cx: &gpui::VisualTestContext| {
        assert!(workbench.read_with(cx, |workbench, _| !matches!(workbench.tabs.page.as_ref(), Some(Page::Database(_)))));
    };
    let run_for = |id: &str| {
        let history = Store::open_default().expect("reopen store").snapshot(jobs::now().expect("system clock")).expect("durable history");
        history.runs.into_iter().find(|run| run.job_id.as_deref() == Some(id)).expect("durable server backup result")
    };

    assert_closed(cx);
    let run = run_for(&job.id);
    assert_eq!(run.outcome, Outcome::Succeeded);
    assert_eq!(run.operation, Operation::Backup);
    assert_eq!(run.source, RunSource::Server(engine.recovery_engine().unwrap()));
    assert!(run.finished_at.is_some_and(|finished| finished >= run.started_at));
    let (suffix, expected_magic) = match engine {
        Engine::Postgres => ("dump", b"PGDMP".as_slice()),
        Engine::Mysql => ("cydb", b"CYMYSQL1".as_slice()),
        Engine::SqlServer | Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => {
            panic!("{engine:?} is outside the recovery fixture")
        }
    };
    let artifact = path.join(format!("dataflect-backup-{}-{}.{suffix}", job.id, run.id));
    let mut archive = std::fs::File::open(&artifact).expect("success implies published archive");
    let mut magic = vec![0; expected_magic.len()];
    archive.read_exact(&mut magic).expect("read actual archive signature");
    assert_eq!(magic, expected_magic);
    assert!(archive.metadata().expect("published archive metadata").len() > expected_magic.len() as u64);

    // The same saved ID and credential are insufficient if the approved
    // TLS trust changes. Keep the saved connection usable independently.
    let mut changed = profile.clone();
    changed.ca = Some(format!("\n{}", profile.ca.as_deref().expect("fixture trust")));
    driver::verify(changed.endpoint.clone(), fixture("SOURCE_PASSWORD"), changed.ca.as_deref(), &QueryCancellation::default())
        .expect("changed trust formatting still verifies the fixture connection");
    profiles.remove(&profile).expect("replace the approved profile snapshot");
    profiles.save(&changed).expect("persist changed trust under the same profile ID");
    assert_eq!(profiles.credential_key(&changed), profiles.credential_key(&profile));
    let stale_job = store.create(spec, historic).expect("queue the old approved scope");
    cx.executor().advance_clock(std::time::Duration::from_secs(31));
    cx.run_until_parked();
    assert_closed(cx);
    assert_eq!(run_for(&stale_job.id).outcome, Outcome::Failed);
    assert_eq!(run_for(&stale_job.id).failure, Some(jobs::BackupFailure::ProfileUnavailable));
    let artifacts = std::fs::read_dir(&path)
        .expect("inspect published archives after profile drift")
        .map(|entry| entry.expect("read directory entry").path())
        .collect::<Vec<_>>();
    assert_eq!(artifacts, [artifact], "the stale profile did not publish another archive");
    profiles.remove(&changed).expect("remove disposable fixture profile");
}
