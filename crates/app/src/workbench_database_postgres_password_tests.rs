use std::io::Write as _;
use std::process::{Command, Stdio};

use super::super::{
    DatabasePage, Engine, Environment, Notice, OpenDatabaseManager, Page, Profile, QueryCancellation, WorkKind, driver, profiles, recovery_runner,
};
use super::Target;
use crate::workbench::database_glue::recovery_jobs_store as jobs;

#[cfg(target_os = "macos")]
pub(super) struct MacPasswordVault {
    fixture: gpui::MacCredentialFixture,
    directory: tempfile::TempDir,
    key: String,
    account: String,
}

#[cfg(target_os = "macos")]
impl gpui::Global for MacPasswordVault {}

#[cfg(target_os = "macos")]
impl MacPasswordVault {
    pub(super) fn seed(parent: &std::path::Path, key: &str, account: &str, password: &[u8]) -> gpui::Result<Self> {
        let directory = tempfile::tempdir_in(parent)?;
        let fixture = gpui::MacCredentialFixture::create(directory.path(), "disposable-password-rotation-vault")?;
        fixture.insert(key, account, password)?;
        let vault = Self { fixture, directory, key: key.to_owned(), account: account.to_owned() };
        if !vault.read(key)?.is_some_and(|(stored_account, stored)| stored_account == account && stored == password) {
            return Err(std::io::Error::other("the initial private password rotation credential did not match").into());
        }
        Ok(vault)
    }

    pub(super) fn read(&self, key: &str) -> gpui::Result<Option<(String, Vec<u8>)>> {
        if self.key != key {
            return Err(std::io::Error::other("unexpected key in private password rotation fixture").into());
        }
        self.fixture.read(key)
    }

    pub(super) fn upsert(&self, key: &str, account: &str, password: &[u8]) -> gpui::Result<()> {
        if self.key != key || self.account != account {
            return Err(std::io::Error::other("unexpected credential in private password rotation fixture").into());
        }
        self.fixture.upsert(key, account, password)
    }

    pub(super) fn remove(self) -> gpui::Result<()> {
        self.fixture.delete(&self.key, &self.account)?;
        if self.read(&self.key)?.is_some() {
            return Err(std::io::Error::other("the private password rotation credential remained after removal").into());
        }
        drop(self.fixture);
        self.directory.close()?;
        Ok(())
    }
}

#[gpui::test]
fn saving_password_keeps_the_connection_until_vault_write_finishes(cx: &mut gpui::TestAppContext) {
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| {
        let endpoint = super::super::Endpoint::parse("reader@127.0.0.1 rotation_fixture").unwrap();
        let profile = Profile::new("Rotation fixture", endpoint.clone(), None, Environment::Unclassified).unwrap();
        let catalog = driver::RemoteCatalog { relations: Vec::new(), more: false, timescale: Vec::new() };
        let session = super::super::workspace::Session::new(endpoint, None, String::new(), catalog, Some(profile), window, cx);
        let connection = session.connection_id();
        page.postgres.session = Some(session);
        let (id, token) = page.postgres.start_work(WorkKind::SavingPassword);
        assert!(!page.postgres.can_cancel());
        assert!(page.postgres.navigation_blocked());

        page.disconnect_postgres(window, cx);
        page.postgres.stop(cx);
        assert_eq!(page.postgres.session.as_ref().unwrap().connection_id(), connection);
        assert_eq!(page.postgres.work.as_ref().unwrap().id, id);
        assert!(!token.is_cancelled());

        assert!(page.postgres.finish_work(id));
        assert!(!page.postgres.navigation_blocked());
        page.disconnect_postgres(window, cx);
        assert!(page.postgres.session.is_none());
    });
}

#[gpui::test]
fn saved_postgres_password_rotation_preserves_profile_and_scheduled_backup(cx: &mut gpui::TestAppContext) {
    const FIXTURE: &str = "native-postgres-password-fixture";
    const PREFIX: &str = "DATAFLECT_TEST_NATIVE_PG_RECOVERY_";
    let native_vault = std::env::var_os("DATAFLECT_TEST_MACOS_PASSWORD_ROTATION_KEYCHAIN").is_some_and(|setting| {
        assert!(cfg!(target_os = "macos") && setting == "1", "native password-rotation Keychain mode requires macOS and an explicit value of 1");
        true
    });
    let Ok(address) = std::env::var(format!("{PREFIX}SOURCE")) else {
        assert!(!native_vault, "native Keychain mode requires the disposable PostgreSQL TLS fixture");
        crate::test_sshd::skip_missing(FIXTURE);
        return;
    };
    if !driver::available() {
        assert!(!native_vault, "native Keychain mode requires a sibling database companion");
        crate::test_sshd::skip_missing("dataflect-database-driver");
        return;
    }
    let fixture = |name| std::env::var(format!("{PREFIX}{name}")).expect("disposable PostgreSQL recovery fixture");
    let socket = std::path::PathBuf::from(fixture("SOCKET"));
    let port = fixture("PORT");
    let ca_file = std::path::PathBuf::from(fixture("CA"));
    let bin = std::path::PathBuf::from(fixture("BIN"));
    let state = std::path::PathBuf::from(std::env::var_os("DATAFLECT_STATE_DIR").expect("isolated fixture state"));
    assert!(socket.is_absolute() && socket.file_name().is_some_and(|name| name.to_string_lossy().starts_with("cydbr.")));
    assert_eq!(socket.canonicalize().unwrap(), socket);
    assert_eq!(state, socket.join("state"));
    assert_eq!(ca_file, socket.join("ca.pem"));
    assert!(port.parse::<u16>().is_ok_and(|port| port != 0));
    assert_eq!(address, format!("recovery_reader@127.0.0.1:{port} recovery_source"));
    assert!(bin.is_absolute());
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt as _;
        assert!(socket.join(format!(".s.PGSQL.{port}")).symlink_metadata().unwrap().file_type().is_socket());
    }
    let psql = |database: &str, sql: &str| {
        let mut child = Command::new(bin.join("psql"))
            .env_clear()
            .env("LC_ALL", "C")
            .env("PGCLIENTENCODING", "UTF8")
            .arg("-h")
            .arg(&socket)
            .args(["-p", &port, "-U", "recovery_fixture_admin", "-d", database, "-XqwAt", "-v", "ON_ERROR_STOP=1"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("start fixture-only psql");
        child.stdin.take().unwrap().write_all(sql.as_bytes()).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "disposable fixture SQL failed");
        output.stdout
    };
    let ca = super::super::read_ca(&ca_file).expect("disposable server CA");
    let endpoint = super::super::Endpoint::parse_for(Engine::Postgres, &address).unwrap();
    let old = fixture("SOURCE_PASSWORD");
    let replacement = "rotated-postgres-fixture-password";
    let verify = |password: &str| driver::verify(endpoint.clone(), password.to_owned(), Some(&ca), &QueryCancellation::default());
    verify(&old).expect("fixture accepts its original TLS password");

    let profile = Profile::new("Rotation TLS fixture", endpoint.clone(), Some(ca.clone()), Environment::Unclassified).unwrap();
    let profiles = profiles::Store::open_default().unwrap();
    profiles.save(&profile).unwrap();
    let key = profiles.credential_key(&profile);
    let profile_path = state.join("database-postgres/profiles.json");
    let initial_profile = std::fs::read(&profile_path).unwrap();
    let store = jobs::Store::open_default().unwrap();
    let folder = tempfile::tempdir_in(socket.join("artifacts")).unwrap();
    let spec = jobs::JobSpec {
        source: recovery_runner::job_source(&profile).expect("same approved TLS scope"),
        folder: folder.path().canonicalize().unwrap(),
        cadence: jobs::Cadence::Daily,
        enabled: true,
    };
    let now = jobs::now().unwrap();
    let job = store.create(spec.clone(), now - 86_400).unwrap();

    let _english = crate::i18n::LangGuard::set("en");
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.update(|_, app| {
        #[cfg(target_os = "macos")]
        if native_vault {
            app.set_global(MacPasswordVault::seed(&socket, &key, &endpoint.user, old.as_bytes()).expect("seed original password in private Keychain"));
        }
        if !native_vault {
            app.set_global(recovery_runner::TestCredential { key: key.clone(), account: endpoint.user.clone(), password: old.as_bytes().to_vec() });
        }
        recovery_runner::start(app);
    });
    cx.run_until_parked();
    let snapshot = || store.snapshot(jobs::now().unwrap()).unwrap();
    let runs = || snapshot().runs.into_iter().filter(|run| run.job_id.as_deref() == Some(job.id.as_str())).collect::<Vec<_>>();
    let archive = |run: &jobs::Run| folder.path().join(format!("dataflect-backup-{}-{}.dump", job.id, run.id));
    let prior = runs().into_iter().next().expect("initial saved-password backup");
    assert_eq!(prior.outcome, jobs::Outcome::Succeeded);
    let prior_archive = std::fs::read(archive(&prior)).unwrap();
    assert!(prior_archive.starts_with(b"PGDMP"));
    let queue = |cx: &mut gpui::VisualTestContext| {
        let current = snapshot().jobs.into_iter().find(|current| current.id == job.id).unwrap();
        assert_eq!(current.spec, spec);
        store.queue(&current, jobs::now().unwrap()).unwrap();
        cx.update(|_, app| recovery_runner::wake(app));
        cx.run_until_parked();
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
    let assert_rejected = |cx: &gpui::VisualTestContext| {
        page.read_with(cx, |page, _| {
            assert!(page.postgres.session.is_none());
            assert!(page.postgres.active_picker().is_some(), "retry requests the current database password");
            assert!(matches!(page.postgres.notice, Some(Notice::Failed(driver::ProbeError::ReadIssue(driver::ReadIssue::AuthenticationFailed)))));
        });
    };
    let assert_vault = |cx: &mut gpui::VisualTestContext, expected: &str| {
        cx.update(|_, app| {
            #[cfg(target_os = "macos")]
            if native_vault {
                let vault = app.global::<MacPasswordVault>();
                let (account, stored) = vault.read(&key).expect("read from private Keychain").expect("scoped credential remains present");
                assert_eq!(account, endpoint.user);
                assert!(stored == expected.as_bytes(), "unexpected scoped Keychain value");
                return;
            }
            let secret = app.global::<recovery_runner::TestCredential>();
            assert_eq!(secret.key, key);
            assert_eq!(secret.account, endpoint.user);
            assert!(secret.password == expected.as_bytes(), "unexpected scoped vault value");
        });
        assert_eq!(std::fs::read(&profile_path).unwrap(), initial_profile);
        assert_eq!(profiles.load().unwrap().as_slice(), std::slice::from_ref(&profile));
    };
    let picker_input = |cx: &mut gpui::VisualTestContext, text: &str| {
        let picker = page.read_with(cx, |page, _| page.postgres.active_picker().unwrap().clone());
        picker.update(cx, |picker, cx| picker.set_query(text.to_owned(), cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    };
    let prompt_update = |cx: &mut gpui::VisualTestContext| {
        page.update_in(cx, |page: &mut DatabasePage, window, cx| {
            assert!(page.can_update_saved_postgres_password(cx));
            page.open_postgres_probe(window, cx);
        });
        cx.run_until_parked();
        picker_input(cx, "Update saved password");
    };

    connect(cx);
    page.read_with(cx, |page, _| assert!(page.postgres.session.is_some()));
    prompt_update(cx);
    picker_input(cx, "invalid-rotation-fixture-password");
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().expect("rejected replacement leaves the active connection intact");
        assert_eq!(session.profile.as_ref(), Some(&profile));
        assert!(session.password == old, "the session should retain its original password");
        assert!(!session.entered_saved_password);
        assert!(matches!(page.postgres.notice, Some(Notice::Failed(driver::ProbeError::ReadIssue(driver::ReadIssue::AuthenticationFailed)))));
    });
    assert_vault(cx, &old);
    page.update_in(cx, |page, window, cx| page.disconnect_postgres(window, cx));
    psql("postgres", &format!("ALTER ROLE recovery_reader PASSWORD '{replacement}';\n"));
    assert_eq!(verify(&old), Err(driver::ProbeError::ReadIssue(driver::ReadIssue::AuthenticationFailed)));
    verify(replacement).expect("fixture accepts the rotated TLS password");
    queue(cx);
    let failed = runs()[0].clone();
    assert_eq!(failed.outcome, jobs::Outcome::Failed);
    assert!(!archive(&failed).exists());
    assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);

    connect(cx);
    assert_rejected(cx);
    picker_input(cx, "invalid-rotation-fixture-password");
    assert_rejected(cx);
    assert_vault(cx, &old);
    picker_input(cx, replacement);
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().expect("new password connects to the same saved profile");
        assert_eq!(session.profile.as_ref(), Some(&profile));
        assert!(session.entered_saved_password);
    });
    assert_vault(cx, &old);
    prompt_update(cx);
    assert_vault(cx, &old);
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.postgres.active_picker().is_none()));
    assert_vault(cx, &old);
    page.update_in(cx, |page, _, cx| {
        let session = page.postgres.session.as_ref().unwrap();
        let target = Target { session: session.connection_id(), profile: profile.clone() };
        page.update_saved_postgres_password(target, replacement.to_owned(), cx);
        let work = page.postgres.work.as_ref().expect("verification is cancellable before the vault write");
        assert!(matches!(work.kind, WorkKind::VerifyingPassword));
        work.cancellation.cancel();
    });
    cx.run_until_parked();
    page.read_with(cx, |page, _| assert!(matches!(page.postgres.notice, Some(Notice::Failed(driver::ProbeError::Cancelled)))));
    assert_vault(cx, &old);
    prompt_update(cx);
    assert_vault(cx, &old);
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    assert_vault(cx, replacement);
    page.read_with(cx, |page, _| {
        assert!(matches!(page.postgres.notice, Some(Notice::PasswordUpdated)));
        assert!(!page.postgres.session.as_ref().unwrap().entered_saved_password);
    });
    page.update_in(cx, |page, window, cx| page.disconnect_postgres(window, cx));
    connect(cx);
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().expect("the same saved connection reopens without prompting");
        assert_eq!(session.profile.as_ref(), Some(&profile));
        assert!(!session.entered_saved_password);
    });

    queue(cx);
    let history = runs();
    assert_eq!(history.len(), 3);
    let [last, failed_again, first] = history.as_slice() else { unreachable!() };
    assert_eq!(last.outcome, jobs::Outcome::Succeeded);
    assert_eq!(failed_again, &failed);
    assert_eq!(first, &prior);
    assert_eq!(std::fs::read(archive(first)).unwrap(), prior_archive);
    assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 2);

    psql("postgres", "CREATE DATABASE recovery_rotation_proof;\n");
    let restored = Command::new(bin.join("pg_restore"))
        .env_clear()
        .env("LC_ALL", "C")
        .arg("-h")
        .arg(&socket)
        .args(["-p", &port, "-U", "recovery_fixture_admin", "--dbname=recovery_rotation_proof", "--exit-on-error", "--no-owner", "--no-privileges"])
        .arg(archive(last))
        .output()
        .expect("independent pg_restore of scheduled backup");
    assert!(restored.status.success(), "the rotated-password backup must restore independently");
    let check = "SELECT tenant_id,event_id,encode(payload, 'hex'),label FROM recovery_lab.events WHERE tenant_id = 1 ORDER BY event_id;\n";
    let restored = psql("recovery_rotation_proof", check);
    assert_eq!(restored, "1|10|00ff80|çağrı 🌊\n1|11||東京\n".as_bytes());
    assert_eq!(restored, psql("recovery_source", check));

    #[cfg(target_os = "macos")]
    if native_vault {
        cx.update(|_, app| {
            app.remove_global::<MacPasswordVault>().remove().expect("remove exact scoped credential and private Keychain");
        });
    }
}
