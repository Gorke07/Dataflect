//! Drive the Connections picker against an isolated companion and credential fixture.

#![cfg(unix)]

use super::super::recovery_jobs_store as jobs;
use super::*;
use gpui::VisualTestContext;
use profiles::Store;
use std::{
    fs,
    io::Write as _,
    os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _},
    process::{Command, Stdio},
};

const FIXTURE: &str = "DATAFLECT_TEST_SQLSERVER_SAVED_TLS";
const OLD_CA: &str = "-----BEGIN CERTIFICATE-----\nQUJD\n-----END CERTIFICATE-----\n";
const REPLACEMENT_CA: &str = "-----BEGIN CERTIFICATE-----\nREVG\n-----END CERTIFICATE-----\n";
const UNTRUSTED_CA: &str = "-----BEGIN CERTIFICATE-----\nR0hJ\n-----END CERTIFICATE-----\n";
const PASSWORD: &str = "tls-rotation-fixture-password";

#[test]
fn sqlserver_mock_saved_tls_rotation_verifies_before_saving() {
    run_saved_tls_rotation("sqlserver", true);
}

#[test]
fn saved_tls_rotation_preserves_postgres_and_mysql_recovery_jobs() {
    run_saved_tls_rotation("postgres", true);
    run_saved_tls_rotation("mysql", false);
}

fn run_saved_tls_rotation(engine: &str, system_trust: bool) {
    const TEST: &str = "workbench::database_glue::postgres::saved_tls_tests::saved_tls_rotation_pickers";
    let executable = std::env::current_exe().unwrap();
    let fixture = tempfile::tempdir_in(executable.parent().unwrap()).unwrap();
    let staged = fixture.path().join("dataflect-tests");
    fs::copy(executable, &staged).expect("stage isolated test beside mock driver");
    let companion = fixture.path().join("dataflect-database-driver");
    fs::write(
        &companion,
        r#"#!/bin/sh
set -eu
[ "$#" -eq 2 ] && [ "$1" = '--native-protocol=32' ] && [ "$2" = 'verify-profile' ] || exit 1
printf 'dataflect-database-driver native-protocol=32\n'
request=$(/bin/cat)
engine=$(/bin/cat "${0%/*}/engine")
case "$request" in
    *'"engine":"'"$engine"'","host":"127.0.0.1","port":11433,"database":"tls_fixture","user":"reader","password":"tls-rotation-fixture-password","read_only":true'*) ;;
    *) exit 1 ;;
esac
case "$request" in
    *'"ca_certificate_pem":"-----BEGIN CERTIFICATE-----\nR0hJ\n-----END CERTIFICATE-----\n"'*)
        printf 'untrusted\n' >> "${0%/*}/operations"
        printf '{"native_read_issue":{"code":"tls_failed"}}\n'
        ;;
    *'"ca_certificate_pem":"-----BEGIN CERTIFICATE-----\nREVG\n-----END CERTIFICATE-----\n"'*)
        printf 'replacement\n' >> "${0%/*}/operations"
        printf '{"profile_verified":true}\n'
        ;;
    *'"ca_certificate_pem":'*) exit 1 ;;
    *)
        printf 'system\n' >> "${0%/*}/operations"
        printf '{"profile_verified":true}\n'
        ;;
esac
"#,
    )
    .unwrap();
    fs::write(fixture.path().join("engine"), engine).unwrap();
    fs::set_permissions(&companion, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(fixture.path().join("untrusted.pem"), UNTRUSTED_CA).unwrap();
    fs::write(fixture.path().join("replacement.pem"), REPLACEMENT_CA).unwrap();

    let output = Command::new(staged)
        .args(["--exact", TEST, "--ignored", "--test-threads=1", "--nocapture"])
        .env(FIXTURE, fixture.path())
        .env("DATAFLECT_STATE_DIR", fixture.path().join("state"))
        .env("DATAFLECT_CONFIG_DIR", fixture.path().join("config"))
        .output()
        .expect("run isolated TLS rotation test");
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "isolated TLS rotation test failed ({})\n{}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let operations = if system_trust { "untrusted\nreplacement\nsystem\n" } else { "untrusted\nreplacement\n" };
    assert_eq!(fs::read_to_string(fixture.path().join("operations")).unwrap(), operations);
}

#[gpui::test]
#[ignore = "run through the isolated TLS rotation fixture"]
fn saved_tls_rotation_pickers(cx: &mut gpui::TestAppContext) {
    let fixture = PathBuf::from(std::env::var_os(FIXTURE).expect("isolated TLS rotation fixture"));
    for (variable, directory) in [("DATAFLECT_STATE_DIR", "state"), ("DATAFLECT_CONFIG_DIR", "config")] {
        assert_eq!(std::env::var_os(variable).map(PathBuf::from), Some(fixture.join(directory)));
    }
    let engine = match fs::read_to_string(fixture.join("engine")).unwrap().as_str() {
        "postgres" => Engine::Postgres,
        "mysql" => Engine::Mysql,
        "sqlserver" => Engine::SqlServer,
        _ => panic!("unknown TLS rotation test engine"),
    };
    let endpoint = Endpoint::parse_for(engine, "reader@127.0.0.1:11433 tls_fixture").unwrap();
    let profile = Profile::new("Direct TLS fixture", endpoint.clone(), Some(OLD_CA.into()), Environment::Unclassified).unwrap();
    let ssh = Endpoint::parse("reader@127.0.0.1 unrelated").unwrap().with_ssh_bastion(Some("fixture-bastion")).unwrap();
    let other = Profile::new("SSH database fixture", ssh, None, Environment::Unclassified).unwrap();
    let store = Store::open_default().unwrap();
    store.save(&profile).unwrap();
    store.save(&other).unwrap();
    let key = store.credential_key(&profile);
    let original_job = recovery_runner::job_source(&profile).map(|source| {
        let recovery = jobs::Store::open_fixture(&fixture.join("recovery")).unwrap();
        let folder = fixture.canonicalize().unwrap();
        let now = jobs::now().unwrap();
        let job = recovery.create(jobs::JobSpec { source, folder, cadence: jobs::Cadence::Daily, enabled: true }, now).unwrap();
        (recovery, job, now)
    });
    let _english = crate::i18n::LangGuard::set("en");
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.update(|_, app| {
        app.set_global(recovery_runner::TestCredential { key: key.clone(), account: endpoint.user.clone(), password: PASSWORD.as_bytes().to_vec() });
    });
    cx.simulate_resize(gpui::size(px(900.), px(780.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });

    let picker_view =
        |cx: &mut VisualTestContext| page.update_in(cx, |page, window, cx| page.postgres.active_picker().expect("open picker").read(cx).a11y_view(30, window));
    let choose = |cx: &mut VisualTestContext, choice: &str| {
        let picker = page.read_with(cx, |page, _| page.postgres.active_picker().expect("open picker").clone());
        picker.update(cx, |picker, cx| picker.set_query(choice.to_owned(), cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    };
    let open_trust = |cx: &mut VisualTestContext| {
        let connections = cx.debug_bounds("postgres-probe").expect("Database connections button");
        cx.simulate_click(connections.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(picker_view(cx).placeholder, "Database connections");
        choose(cx, "Update saved TLS trust");
        let profiles = picker_view(cx);
        assert_eq!(profiles.placeholder, "Update saved TLS trust");
        assert_eq!(profiles.rows.len(), 1, "only the direct password profile offers TLS trust rotation");
        choose(cx, &profile.name);
        let trust = picker_view(cx);
        assert_eq!(trust.placeholder, "Database connection security");
        let labels =
            if engine == Engine::Mysql { &["Choose a PEM CA certificate…"][..] } else { &["Use system trust store", "Choose a PEM CA certificate…"][..] };
        assert_eq!(trust.rows.into_iter().map(|(label, _)| label).collect::<Vec<_>>(), labels);
    };
    let choose_ca = |cx: &mut VisualTestContext, path: &str| {
        open_trust(cx);
        choose(cx, "Choose a PEM CA certificate");
        cx.simulate_path_selection(Some(vec![fixture.join(path)]));
        cx.run_until_parked();
    };
    let assert_saved = |cx: &mut VisualTestContext, ca: Option<&str>| {
        let profiles = store.load().unwrap();
        assert_eq!(profiles.len(), 2);
        assert!(profiles.contains(&other));
        let current = profiles.iter().find(|current| current.id() == profile.id()).expect("same saved profile ID");
        assert_eq!(current.endpoint, endpoint);
        assert_eq!(current.name, profile.name);
        assert_eq!(current.environment, profile.environment);
        assert_eq!(current.ca.as_deref(), ca);
        assert_eq!(store.credential_key(current), key);
        if let Some((recovery, job, now)) = &original_job {
            let snapshot = recovery.snapshot(*now).unwrap();
            assert_eq!(snapshot.jobs.as_slice(), std::slice::from_ref(job));
            let source = recovery_runner::resolve_saved_source(&job.spec.source).expect("original job resolves after trust update");
            assert_eq!(source.credential_key(), key);
            assert_eq!(recovery_runner::job_source(current).as_ref(), Some(&job.spec.source));
        }
        cx.update(|_, app| {
            let credential = app.global::<recovery_runner::TestCredential>();
            assert_eq!(credential.key, key);
            assert_eq!(credential.account, endpoint.user);
            assert!(credential.password == PASSWORD.as_bytes());
        });
        page.read_with(cx, |page, _| {
            assert!(page.postgres.session.is_none(), "verification must leave the workspace disconnected");
            assert!(page.postgres.active_picker().is_none());
        });
    };

    choose_ca(cx, "untrusted.pem");
    page.read_with(cx, |page, _| {
        assert!(matches!(page.postgres.notice, Some(Notice::Failed(driver::ProbeError::ReadIssue(driver::ReadIssue::TlsFailed)))));
    });
    assert_saved(cx, Some(OLD_CA));

    choose_ca(cx, "replacement.pem");
    assert_saved(cx, Some(REPLACEMENT_CA));
    page.read_with(cx, |page, _| assert!(matches!(page.postgres.notice, Some(Notice::TlsTrustUpdated))));
    if engine != Engine::Mysql {
        open_trust(cx);
        choose(cx, "Use system trust store");
        assert_saved(cx, None);
        page.read_with(cx, |page, _| assert!(matches!(page.postgres.notice, Some(Notice::TlsTrustUpdated))));
    }
}

#[gpui::test]
#[ignore = "requires the disposable SQL Server TLS rollover fixture in two processes"]
fn sqlserver_desktop_rotates_saved_tls_after_server_restart(cx: &mut gpui::TestAppContext) {
    let fixture = |name| std::env::var(format!("DATAFLECT_TEST_SQLSERVER_ROLLOVER_{name}")).expect("SQL Server rollover fixture variable");
    let scope = PathBuf::from(fixture("SCOPE"));
    assert!(scope.is_absolute());
    for (variable, child) in [("DATAFLECT_STATE_DIR", "state"), ("DATAFLECT_CONFIG_DIR", "config")] {
        assert_eq!(std::env::var_os(variable).map(PathBuf::from), Some(scope.join(child)));
    }
    let before = match fixture("PHASE").as_str() {
        "before" => true,
        "after" => false,
        _ => panic!("expected before or after server restart"),
    };
    let port: u16 = fixture("PORT").parse().unwrap();
    assert_ne!(port, 0);
    let address = format!("dataflect_reader@127.0.0.1:{port} dataflect_fixture");
    let endpoint = Endpoint::parse_for(Engine::SqlServer, &address).unwrap();
    let old_ca = read_ca(&scope.join("original.pem")).unwrap();
    let new_ca_path = scope.join("replacement.pem");
    let new_ca = read_ca(&new_ca_path).unwrap();
    assert_ne!(old_ca, new_ca);
    assert!(driver::available(), "the staged companion is required");
    let store = Store::open_default().unwrap();
    let profile_id = scope.join("original-profile-id");
    let profile = if before {
        assert!(store.load().unwrap().is_empty());
        let profile = Profile::new("SQL Server rollover fixture", endpoint.clone(), Some(old_ca), Environment::Unclassified).unwrap();
        store.save(&profile).unwrap();
        fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&profile_id).unwrap().write_all(profile.id().as_bytes()).unwrap();
        profile
    } else {
        let [profile]: [Profile; 1] = store.load().unwrap().try_into().expect("original profile survives into the process after restart");
        assert_eq!(profile.id(), fs::read_to_string(&profile_id).unwrap());
        assert_eq!(profile.endpoint, endpoint);
        assert_eq!(profile.ca.as_deref(), Some(old_ca.as_str()));
        profile
    };
    let key = store.credential_key(&profile);
    let _english = crate::i18n::LangGuard::set("en");
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.update(|_, app| {
        app.set_global(recovery_runner::TestCredential { key: key.clone(), account: endpoint.user.clone(), password: fixture("PASSWORD").into_bytes() });
    });
    cx.simulate_resize(gpui::size(px(900.), px(780.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    let click = |cx: &mut VisualTestContext, selector: &'static str| {
        let control = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}"));
        cx.simulate_click(control.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let choose = |cx: &mut VisualTestContext, choice: &str| {
        let picker = page.read_with(cx, |page, _| page.a11y_picker().expect("open connection picker").clone());
        picker.update(cx, |picker, cx| picker.set_query(choice.to_owned(), cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    };

    click(cx, "database-saved-connection-0");
    let require_connected = |cx: &mut VisualTestContext| {
        page.read_with(cx, |page, _| {
            assert!(
                page.postgres.session.is_some(),
                "saved profile did not connect, notice: {:?}, picker open: {}",
                page.postgres.notice.as_ref().map(Notice::label),
                page.postgres.picker_is_open()
            );
        });
    };
    let active_profile = if before {
        require_connected(cx);
        profile
    } else {
        page.read_with(cx, |page, _| {
            assert!(page.postgres.session.is_none());
            assert!(matches!(page.postgres.notice, Some(Notice::Failed(driver::ProbeError::ReadIssue(driver::ReadIssue::TlsFailed)))));
        });
        assert_eq!(store.load().unwrap().as_slice(), std::slice::from_ref(&profile), "rejected trust leaves the profile intact");
        click(cx, "postgres-probe");
        for choice in ["Update saved TLS trust", &profile.name, "Choose a PEM CA certificate"] {
            choose(cx, choice);
        }
        cx.simulate_path_selection(Some(vec![new_ca_path]));
        cx.run_until_parked();
        page.read_with(cx, |page, _| {
            assert!(page.postgres.session.is_none());
            assert!(matches!(page.postgres.notice, Some(Notice::TlsTrustUpdated)));
        });
        let [updated]: [Profile; 1] = Store::open_default().unwrap().load().unwrap().try_into().expect("single persisted profile");
        assert_eq!(updated.id(), profile.id());
        assert_eq!(updated.name, profile.name);
        assert_eq!(updated.endpoint, endpoint);
        assert_eq!(updated.environment, profile.environment);
        assert_eq!(updated.ca.as_deref(), Some(new_ca.as_str()));
        assert_eq!(store.credential_key(&updated), key);
        click(cx, "database-saved-connection-0");
        require_connected(cx);
        updated
    };
    click(cx, "database-open-object");
    choose(cx, "fixture.events");
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().expect("saved profile connected with verified TLS");
        assert_eq!(session.profile.as_ref(), Some(&active_profile));
        let preview = session.data.preview.as_ref().expect("fixture table loaded");
        assert!(session.data.selected.as_ref().is_some_and(|relation| relation.schema == "fixture" && relation.name == "events"));
        assert_eq!(preview.rows[0][0], Cell::Text { value: "1".into(), complete: true });
        assert_eq!(preview.rows[0][1], Cell::Text { value: "çağrı".into(), complete: true });
    });
}

#[gpui::test]
#[ignore = "requires the disposable scheduled TLS rollover fixture in two processes"]
fn saved_tls_rotation_preserves_live_scheduled_backup(cx: &mut gpui::TestAppContext) {
    use sha2::{Digest as _, Sha256};
    use std::os::unix::fs::FileTypeExt as _;

    let flavor = std::env::var("DATAFLECT_TEST_NATIVE_SCHEDULED_TLS_ENGINE").expect("recovery engine fixture");
    let before = match std::env::var("DATAFLECT_TEST_NATIVE_SCHEDULED_TLS_PHASE").as_deref() {
        Ok("before") => true,
        Ok("after") => false,
        _ => panic!("expected an exact before or after fixture phase"),
    };
    let (engine, prefix, suffix, magic) = match flavor.as_str() {
        "postgres" => (Engine::Postgres, "PG", "dump", b"PGDMP".as_slice()),
        "mysql" | "mariadb" => (Engine::Mysql, "MYSQL", "cydb", b"CYMYSQL1".as_slice()),
        _ => panic!("unexpected recovery engine fixture"),
    };
    let fixture = |name: &str| std::env::var(format!("DATAFLECT_TEST_NATIVE_{prefix}_RECOVERY_{name}")).expect("recovery fixture value");
    let socket = PathBuf::from(fixture("SOCKET"));
    let endpoint = Endpoint::parse_for(engine, &fixture("SOURCE")).expect("fixture address");
    let (root, socket_file, database) = if engine == Engine::Postgres {
        (socket.as_path(), socket.join(format!(".s.PGSQL.{}", endpoint.port)), "recovery_source")
    } else {
        assert_eq!(fixture("FLAVOR"), flavor);
        (socket.parent().unwrap(), socket.clone(), "recoverysource")
    };
    let root_prefix = if engine == Engine::Postgres { "cydbr." } else { "cydbrm." };
    assert!(root.is_absolute() && root.file_name().is_some_and(|name| name.to_string_lossy().starts_with(root_prefix)));
    assert_eq!(root.canonicalize().unwrap(), root);
    assert!(socket_file.symlink_metadata().unwrap().file_type().is_socket());
    assert_ne!(endpoint.port, 0);
    assert_eq!(endpoint.address(), format!("recovery_reader@127.0.0.1:{} {database}", endpoint.port));
    for (variable, child) in [("DATAFLECT_STATE_DIR", "state"), ("DATAFLECT_CONFIG_DIR", "config")] {
        assert_eq!(std::env::var_os(variable).map(PathBuf::from), Some(root.join(child)));
        assert_eq!(root.join(child).canonicalize().unwrap(), root.join(child));
    }
    assert!(driver::available(), "real companion is required");
    let old_ca_path = PathBuf::from(fixture("CA"));
    let new_ca_path = PathBuf::from(std::env::var_os("DATAFLECT_TEST_NATIVE_SCHEDULED_TLS_CA").expect("replacement CA fixture"));
    assert_eq!(old_ca_path, root.join("ca.pem"));
    assert_eq!(new_ca_path, root.join("scheduled-tls/ca.pem"));
    assert_eq!(new_ca_path.canonicalize().unwrap(), new_ca_path);
    let old_ca = read_ca(&old_ca_path).unwrap();
    let new_ca = read_ca(&new_ca_path).unwrap();
    assert_ne!(old_ca, new_ca);
    let password = fixture("SOURCE_PASSWORD");
    let token = QueryCancellation::default();
    let verify = |ca: &str| driver::verify(endpoint.clone(), password.clone(), Some(ca), &token);
    let profiles = Store::open_default().unwrap();
    let recovery = jobs::Store::open_default().unwrap();
    let snapshot = || recovery.snapshot(jobs::now().unwrap()).unwrap();
    let folder = root.join("artifacts/scheduled-tls");
    let (profile, job) = if before {
        verify(&old_ca).expect("initial trust verifies");
        assert_eq!(verify(&new_ca), Err(driver::ProbeError::ReadIssue(driver::ReadIssue::TlsFailed)));
        assert!(profiles.load().unwrap().is_empty() && snapshot().jobs.is_empty());
        fs::create_dir(&folder).unwrap();
        let profile = Profile::new("Scheduled TLS fixture", endpoint.clone(), Some(old_ca.clone()), Environment::Unclassified).unwrap();
        profiles.save(&profile).unwrap();
        let source = recovery_runner::job_source(&profile).expect("initial durable job source");
        let job = recovery
            .create(jobs::JobSpec { source, folder: folder.clone(), cadence: jobs::Cadence::Daily, enabled: true }, jobs::now().unwrap() - 86_400)
            .unwrap();
        (profile, job)
    } else {
        assert_eq!(verify(&old_ca), Err(driver::ProbeError::ReadIssue(driver::ReadIssue::TlsFailed)));
        verify(&new_ca).expect("replacement trust verifies against the same endpoint");
        let [profile]: [Profile; 1] = profiles.load().unwrap().try_into().expect("single persisted fixture profile");
        let [job]: [jobs::Job; 1] = snapshot().jobs.try_into().expect("single persisted scheduled job");
        assert_eq!(profile.endpoint, endpoint);
        assert_eq!(profile.ca.as_deref(), Some(old_ca.as_str()));
        assert_eq!(job.spec.folder, folder);
        assert_eq!(recovery_runner::job_source(&profile).as_ref(), Some(&job.spec.source));
        (profile, job)
    };
    let key = profiles.credential_key(&profile);
    let archive = |run: &jobs::Run| folder.join(format!("dataflect-backup-{}-{}.{suffix}", job.id, run.id));
    let history = || {
        let runs = snapshot().runs;
        assert!(runs.iter().all(|run| run.job_id.as_deref() == Some(job.id.as_str())));
        runs
    };
    let _english = crate::i18n::LangGuard::set("en");
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.update(|_, app| {
        app.set_global(recovery_runner::TestCredential { key: key.clone(), account: endpoint.user.clone(), password: password.as_bytes().to_vec() });
        recovery_runner::start(app);
    });
    cx.run_until_parked();
    let [prior]: [jobs::Run; 1] = history().try_into().expect("original job finished exactly one initial run");
    assert_eq!(prior.outcome, jobs::Outcome::Succeeded);
    let prior_archive = fs::read(archive(&prior)).unwrap();
    assert!(prior_archive.starts_with(magic));
    let prior_hash: String = Sha256::digest(&prior_archive).iter().map(|byte| format!("{byte:02x}")).collect();
    let witness = root.join("scheduled-tls/original-archive-sha256");
    if before {
        fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&witness).unwrap().write_all(prior_hash.as_bytes()).unwrap();
        return;
    }
    assert_eq!(fs::read_to_string(&witness).unwrap(), prior_hash, "the original archive survived restarting the fixture");

    let queue = |cx: &mut VisualTestContext| {
        let [current]: [jobs::Job; 1] = snapshot().jobs.try_into().expect("same single job");
        assert_eq!(current.id, job.id);
        assert_eq!(current.spec, job.spec);
        recovery.queue(&current, jobs::now().unwrap()).unwrap();
        cx.update(|_, app| recovery_runner::wake(app));
        cx.run_until_parked();
    };
    queue(cx);
    let [failed, first]: [jobs::Run; 2] = history().try_into().expect("old trust produced one failed run");
    assert_eq!(failed.outcome, jobs::Outcome::Failed);
    assert_eq!(first, prior);
    assert!(!archive(&failed).exists());
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);

    // Keep the same lease that a credential update holds while the due job
    // wakes. The runner must leave the occurrence pending without a receipt.
    let updating = profiles.transaction().unwrap();
    let now = jobs::now().unwrap();
    let [current_job]: [jobs::Job; 1] = snapshot().jobs.try_into().expect("same single job");
    let due = recovery.queue(&current_job, now).unwrap();
    recovery_headless::run_due().expect("the background worker defers a busy saved profile");
    assert_eq!(snapshot().jobs, std::slice::from_ref(&due));
    assert_eq!(history(), [failed.clone(), prior.clone()]);
    cx.update(|_, app| recovery_runner::wake(app));
    cx.run_until_parked();
    assert_eq!(snapshot().jobs, [due]);
    assert_eq!(history(), [failed.clone(), prior.clone()]);
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);

    cx.simulate_resize(gpui::size(px(900.), px(780.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    let bounds = cx.debug_bounds("postgres-probe").expect("Database connections");
    cx.simulate_click(bounds.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    for choice in ["Update saved TLS trust", profile.name.as_str(), "Choose a PEM CA certificate"] {
        let picker = page.read_with(cx, |page, _| page.postgres.active_picker().expect("TLS picker").clone());
        picker.update(cx, |picker, cx| picker.set_query(choice.to_owned(), cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    }
    drop(updating);
    cx.simulate_path_selection(Some(vec![new_ca_path]));
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        assert!(matches!(page.postgres.notice, Some(Notice::TlsTrustUpdated)));
        assert!(page.postgres.session.is_none());
    });
    let reopened = Store::open_default().unwrap();
    let [current]: [Profile; 1] = reopened.load().unwrap().try_into().expect("same persisted profile");
    assert_eq!(current.id(), profile.id());
    assert_eq!(current.endpoint, profile.endpoint);
    assert_eq!(current.name, profile.name);
    assert_eq!(current.environment, profile.environment);
    assert_eq!(current.ca.as_deref(), Some(new_ca.as_str()));
    assert_eq!(reopened.credential_key(&current), key);
    cx.update(|_, app| {
        let credential = app.global::<recovery_runner::TestCredential>();
        assert_eq!(credential.key, key);
        assert_eq!(credential.account, endpoint.user);
        assert!(credential.password == password.as_bytes(), "rotation must preserve the stored password");
    });

    // Run the next scheduler pass after the saved connections list refresh.
    // The original occurrence should still be due if the first wake deferred.
    cx.update(|_, app| recovery_runner::wake(app));
    cx.run_until_parked();
    let [latest, failed_again, first]: [jobs::Run; 3] = history().try_into().expect("exactly three runs of the original job");
    assert_eq!(latest.outcome, jobs::Outcome::Succeeded);
    assert_eq!(failed_again, failed);
    assert_eq!(first, prior);
    assert_eq!(fs::read(archive(&first)).unwrap(), prior_archive);
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 2);
    assert!(fs::read(archive(&latest)).unwrap().starts_with(magic));
    let bin = PathBuf::from(fixture("BIN"));
    assert!(bin.is_absolute());
    verify_live_rotated_archive(&bin, &socket, &endpoint, &new_ca, &archive(&latest), fixture);
}

fn verify_live_rotated_archive(bin: &Path, socket: &Path, endpoint: &Endpoint, ca: &str, archive: &Path, fixture: impl Fn(&str) -> String) {
    let run_sql = |mut command: Command, sql: &str| {
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().expect("fixture-only SQL reader");
        child.stdin.take().unwrap().write_all(sql.as_bytes()).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "fixture readback SQL failed: {}", String::from_utf8_lossy(&output.stderr));
        output.stdout
    };
    if endpoint.engine == Engine::Postgres {
        let port = endpoint.port.to_string();
        let psql = |database, sql| {
            let mut command = Command::new(bin.join("psql"));
            command.env_clear().env("LC_ALL", "C").env("PGCLIENTENCODING", "UTF8").arg("-h").arg(socket).args([
                "-p",
                &port,
                "-U",
                "recovery_fixture_admin",
                "-d",
                database,
                "-XqwAt",
                "-v",
                "ON_ERROR_STOP=1",
            ]);
            run_sql(command, sql)
        };
        psql("postgres", "CREATE DATABASE recovery_tls_proof;\n");
        let restored = Command::new(bin.join("pg_restore"))
            .env_clear()
            .env("LC_ALL", "C")
            .arg("-h")
            .arg(socket)
            .args(["-p", &port, "-U", "recovery_fixture_admin", "--dbname=recovery_tls_proof", "--exit-on-error", "--no-owner", "--no-privileges"])
            .arg(archive)
            .output()
            .expect("independent pg_restore of the scheduled archive");
        assert!(restored.status.success(), "the backup with replacement TLS trust must restore");
        let sql = "SELECT tenant_id,event_id,encode(payload, 'hex'),label FROM recovery_lab.events WHERE tenant_id=1 ORDER BY event_id;\n";
        let rows = psql("recovery_tls_proof", sql);
        assert_eq!(rows, "1|10|00ff80|çağrı 🌊\n1|11||東京\n".as_bytes());
        assert_eq!(rows, psql("recovery_source", sql));
        return;
    }

    let maintenance = Endpoint::parse_for(Engine::Mysql, &fixture("MAINTENANCE")).unwrap();
    let destination = fixture("NEW_UI_DATABASE");
    assert_eq!(destination, "recoveryui");
    assert_eq!(maintenance.address(), format!("writer_recoveryui@127.0.0.1:{} recoverymaintenance", endpoint.port));
    let password = fixture("MAINTENANCE_PASSWORD");
    let target = || driver::restore::Target {
        endpoint: &maintenance,
        password: &password,
        ca: Some(ca),
        destination: &destination,
        environment: driver::WriteEnvironment::Development,
    };
    let token = QueryCancellation::default();
    let review = driver::restore::review(target(), archive, &token).expect("review scheduled archive for the disposable destination");
    assert!(matches!(driver::restore::apply(target(), archive, &review, &token), driver::restore::Outcome::Restored { objects } if objects > 0));
    let flavor = fixture("FLAVOR");
    let read = |database| {
        let mut command = Command::new(bin.join(&flavor));
        command.env_clear().env("LC_ALL", "C").arg("--no-defaults");
        if flavor == "mysql" {
            command.arg("--no-login-paths");
        }
        if let Some(libraries) = std::env::var_os("DATAFLECT_TEST_MYSQL_DYLIB_PATH") {
            command.env("DYLD_LIBRARY_PATH", libraries);
        }
        command.arg("--protocol=SOCKET").arg(format!("--socket={}", socket.display())).args([
            "-uroot",
            "--batch",
            "--skip-column-names",
            "--default-character-set=utf8mb4",
        ]);
        run_sql(command, &format!("SELECT label, HEX(payload), amount, huge FROM {database}.events ORDER BY tenant_id,event_id;\n"))
    };
    let rows = read("recoveryui");
    assert!(rows.starts_with("çağrı 🌊\t00FF80\t1234567890123456789012345.12345678901234567890\t18446744073709551615\n".as_bytes()));
    assert_eq!(rows, read("recoverysource"));
}
