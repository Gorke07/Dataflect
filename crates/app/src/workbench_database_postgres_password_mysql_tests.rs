use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use super::super::{Endpoint, Engine, Environment, Notice, OpenDatabaseManager, Page, Profile, QueryCancellation, driver, profiles, recovery_runner};
#[cfg(target_os = "macos")]
use super::tests::MacPasswordVault;
use crate::workbench::database_glue::recovery_jobs_store as jobs;

#[gpui::test]
fn saved_mysql_family_password_rotation_preserves_profile_and_scheduled_backup(cx: &mut gpui::TestAppContext) {
    const PREFIX: &str = "DATAFLECT_TEST_NATIVE_MYSQL_RECOVERY_";
    const FIXTURE: &str = "native-mysql-password-fixture";
    let native_vault = std::env::var_os("DATAFLECT_TEST_MACOS_PASSWORD_ROTATION_KEYCHAIN").is_some_and(|setting| {
        assert!(cfg!(target_os = "macos") && setting == "1", "native password-rotation Keychain mode requires macOS and an explicit value of 1");
        true
    });
    let Ok(address) = std::env::var(format!("{PREFIX}SOURCE")) else {
        assert!(!native_vault, "native Keychain mode requires the disposable MySQL-family TLS fixture");
        crate::test_sshd::skip_missing(FIXTURE);
        return;
    };
    if !driver::available() {
        assert!(!native_vault, "native Keychain mode requires a sibling database companion");
        crate::test_sshd::skip_missing("dataflect-database-driver");
        return;
    }
    let fixture = |name| std::env::var(format!("{PREFIX}{name}")).expect("disposable MySQL-family recovery fixture");
    let endpoint = Endpoint::parse_for(Engine::Mysql, &address).unwrap();
    let socket = PathBuf::from(fixture("SOCKET"));
    let root = socket.parent().unwrap();
    let artifacts = PathBuf::from(fixture("ROOT"));
    let state = PathBuf::from(std::env::var_os("DATAFLECT_STATE_DIR").expect("isolated fixture state"));
    let ca_file = PathBuf::from(fixture("CA"));
    let flavor = fixture("FLAVOR");
    let bin = PathBuf::from(fixture("BIN"));
    assert!(matches!(flavor.as_str(), "mysql" | "mariadb") && bin.is_absolute());
    assert!(root.is_absolute() && root.file_name().is_some_and(|name| name.to_string_lossy().starts_with("cydbrm.")));
    assert_eq!(root.canonicalize().unwrap(), root);
    assert_eq!(socket, root.join("mysql.sock"));
    assert_eq!(artifacts, root.join("artifacts"));
    assert_eq!(state, root.join("state"));
    assert_eq!(ca_file, root.join("ca.pem"));
    assert_eq!(address, format!("recovery_reader@127.0.0.1:{} recoverysource", endpoint.port));
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt as _;
        assert!(socket.symlink_metadata().unwrap().file_type().is_socket());
    }
    let admin = |sql: &str| {
        let mut command = Command::new(bin.join(&flavor));
        command.env_clear().env("LC_ALL", "C").arg("--no-defaults");
        if flavor == "mysql" {
            command.arg("--no-login-paths");
        }
        if let Some(libraries) = std::env::var_os("DATAFLECT_TEST_MYSQL_DYLIB_PATH") {
            command.env("DYLD_LIBRARY_PATH", libraries);
        }
        let mut child = command
            .arg("--protocol=SOCKET")
            .arg(format!("--socket={}", socket.display()))
            .args(["-uroot", "--batch", "--skip-column-names", "--default-character-set=utf8mb4"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start fixture-only admin client");
        child.stdin.take().unwrap().write_all(sql.as_bytes()).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "disposable MySQL-family fixture SQL failed");
        output.stdout
    };
    let ca = super::super::read_ca(&ca_file).unwrap();
    let old = fixture("SOURCE_PASSWORD");
    // Synthetic fixed lowercase hex value, used only in this new cluster via admin stdin.
    let replacement = "bbf6e076a3cb694f1cf365f252a4cc176afe94687d5c131d";
    let token = QueryCancellation::default();
    let verify = |password: &str| driver::verify(endpoint.clone(), password.to_owned(), Some(&ca), &token);
    verify(&old).expect("fixture accepts its original password over verified TLS");

    let profile = Profile::new("MySQL-family rotation fixture", endpoint.clone(), Some(ca.clone()), Environment::Unclassified).unwrap();
    let profiles = profiles::Store::open_default().unwrap();
    profiles.save(&profile).unwrap();
    let key = profiles.credential_key(&profile);
    let catalog = state.join("database-postgres/profiles.json");
    let profile_bytes = std::fs::read(&catalog).unwrap();
    let store = jobs::Store::open_default().unwrap();
    let folder = tempfile::tempdir_in(artifacts).unwrap();
    let spec = jobs::JobSpec {
        source: recovery_runner::job_source(&profile).expect("eligible scheduled TLS backup"),
        folder: folder.path().canonicalize().unwrap(),
        cadence: jobs::Cadence::Daily,
        enabled: true,
    };
    let job = store.create(spec.clone(), jobs::now().unwrap() - 86_400).unwrap();

    let _english = crate::i18n::LangGuard::set("en");
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.update(|_, app| {
        #[cfg(target_os = "macos")]
        if native_vault {
            app.set_global(MacPasswordVault::seed(root, &key, &endpoint.user, old.as_bytes()).expect("seed only the scoped native vault"));
        }
        if !native_vault {
            app.set_global(recovery_runner::TestCredential { key: key.clone(), account: endpoint.user.clone(), password: old.as_bytes().to_vec() });
        }
        recovery_runner::start(app);
    });
    cx.run_until_parked();
    let snapshot = || store.snapshot(jobs::now().unwrap()).unwrap();
    let history = || snapshot().runs.into_iter().filter(|run| run.job_id.as_deref() == Some(job.id.as_str())).collect::<Vec<_>>();
    let archive = |run: &jobs::Run| folder.path().join(format!("dataflect-backup-{}-{}.cydb", job.id, run.id));
    let prior = history().into_iter().next().expect("scheduled original-password backup");
    assert_eq!(prior.outcome, jobs::Outcome::Succeeded);
    let prior_archive = std::fs::read(archive(&prior)).unwrap();
    assert!(prior_archive.starts_with(b"CYMYSQL1"));
    let queue = |cx: &mut gpui::VisualTestContext| {
        let current = snapshot().jobs.into_iter().find(|current| current.id == job.id).unwrap();
        assert_eq!(current.spec, spec);
        store.queue(&current, jobs::now().unwrap()).unwrap();
        cx.update(|_, app| recovery_runner::wake(app));
        cx.run_until_parked();
    };
    let assert_vault = |cx: &mut gpui::VisualTestContext, expected: &str| {
        cx.update(|_, app| {
            #[cfg(target_os = "macos")]
            if native_vault {
                let (account, password) = app.global::<MacPasswordVault>().read(&key).unwrap().unwrap();
                assert_eq!(account, endpoint.user);
                assert!(password == expected.as_bytes(), "unexpected scoped Keychain value");
                return;
            }
            let secret = app.global::<recovery_runner::TestCredential>();
            assert_eq!(secret.key, key);
            assert_eq!(secret.account, endpoint.user);
            assert!(secret.password == expected.as_bytes(), "unexpected scoped vault value");
        });
        assert_eq!(std::fs::read(&catalog).unwrap(), profile_bytes);
        assert_eq!(profiles.load().unwrap().as_slice(), std::slice::from_ref(&profile));
    };

    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    let connect = |cx: &mut gpui::VisualTestContext| {
        cx.run_until_parked();
        let button = cx.debug_bounds("database-saved-connection-0").expect("saved connection is available on the landing page");
        cx.simulate_click(button.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let submit = |cx: &mut gpui::VisualTestContext, text: &str| {
        let picker = page.read_with(cx, |page, _| page.postgres.active_picker().unwrap().clone());
        picker.update(cx, |picker, cx| picker.set_query(text.to_owned(), cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    };
    let prompt_update = |cx: &mut gpui::VisualTestContext| {
        page.update_in(cx, |page, window, cx| {
            assert!(page.can_update_saved_postgres_password(cx));
            page.open_postgres_probe(window, cx);
        });
        cx.run_until_parked();
        submit(cx, "Update saved password");
    };
    let auth_failed = |notice: &Option<Notice>| matches!(notice, Some(Notice::Failed(driver::ProbeError::ReadIssue(driver::ReadIssue::AuthenticationFailed))));
    connect(cx);
    prompt_update(cx);
    submit(cx, "invalid-mysql-rotation-fixture-password");
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().expect("unsuccessful verification leaves the active session");
        assert_eq!(session.profile.as_ref(), Some(&profile));
        assert!(session.password == old, "rejected replacement must preserve the active password");
        assert!(auth_failed(&page.postgres.notice));
    });
    assert_vault(cx, &old);

    admin(&format!("ALTER USER 'recovery_reader'@'127.0.0.1' IDENTIFIED BY '{replacement}';\n"));
    assert_eq!(verify(&old), Err(driver::ProbeError::ReadIssue(driver::ReadIssue::AuthenticationFailed)));
    verify(replacement).expect("the rotated password verifies on the same TLS endpoint");
    queue(cx);
    let failed = history()[0].clone();
    assert_eq!(failed.outcome, jobs::Outcome::Failed);
    assert!(!archive(&failed).exists());
    assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);

    page.update_in(cx, |page, window, cx| page.disconnect_postgres(window, cx));
    connect(cx);
    page.read_with(cx, |page, _| {
        assert!(page.postgres.session.is_none());
        assert!(auth_failed(&page.postgres.notice));
        assert!(page.postgres.active_picker().is_some());
    });
    submit(cx, replacement);
    page.read_with(cx, |page, _| assert!(page.postgres.session.as_ref().unwrap().entered_saved_password));
    prompt_update(cx);
    assert_vault(cx, &old);
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    page.read_with(cx, |page, _| assert!(matches!(page.postgres.notice, Some(Notice::PasswordUpdated))));
    assert_vault(cx, replacement);
    page.update_in(cx, |page, window, cx| page.disconnect_postgres(window, cx));
    connect(cx);
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().expect("saved connection reopens with the rotated password");
        assert_eq!(session.profile.as_ref(), Some(&profile));
        assert!(!session.entered_saved_password);
    });

    queue(cx);
    let history = history();
    let [last, failure, first] = history.as_slice() else { panic!("expected original success, stale failure and rotated success") };
    assert_eq!(last.outcome, jobs::Outcome::Succeeded);
    assert_eq!(failure, &failed);
    assert_eq!(first, &prior);
    assert_eq!(std::fs::read(archive(first)).unwrap(), prior_archive);
    assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 2);

    let maintenance = Endpoint::parse_for(Engine::Mysql, &fixture("MAINTENANCE")).unwrap();
    let destination = fixture("NEW_UI_DATABASE");
    assert_eq!(destination, "recoveryui");
    assert_eq!(maintenance.host, endpoint.host);
    assert_eq!(maintenance.port, endpoint.port);
    assert_eq!(maintenance.user, "writer_recoveryui");
    assert_eq!(maintenance.database, "recoverymaintenance");
    let maintenance_password = fixture("MAINTENANCE_PASSWORD");
    let target = || driver::restore::Target {
        endpoint: &maintenance,
        password: &maintenance_password,
        ca: Some(&ca),
        destination: &destination,
        environment: driver::WriteEnvironment::Development,
    };
    let restored_archive = archive(last);
    let review = driver::restore::review(target(), &restored_archive, &token).expect("review scheduled archive for the empty fixture destination");
    let result = driver::restore::apply(target(), &restored_archive, &review, &token);
    assert!(matches!(result, driver::restore::Outcome::Restored { objects } if objects > 0), "unexpected restore outcome: {result:?}");
    let rows = |schema: &str| admin(&format!("SELECT label, HEX(payload), amount, huge FROM {schema}.events ORDER BY tenant_id,event_id;\n"));
    let restored_rows = rows("recoveryui");
    assert!(restored_rows.starts_with("çağrı 🌊\t00FF80\t1234567890123456789012345.12345678901234567890\t18446744073709551615\n".as_bytes()));
    assert_eq!(restored_rows, rows("recoverysource"));

    #[cfg(target_os = "macos")]
    if native_vault {
        cx.update(|_, app| app.remove_global::<MacPasswordVault>().remove().expect("remove exact scoped native credential"));
    }
}
