//! Opt-in regression for a real user LaunchAgent on a disposable label.

use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::Connection;

use super::*;
use crate::workbench::database_glue::recovery_jobs_store::{self as jobs, Cadence, JobSpec, Operation, Outcome, RunSource, Source, Store};

const OPT_IN: &str = "DATAFLECT_TEST_MACOS_LAUNCHAGENT";
const PACKAGED_APP: &str = "DATAFLECT_TEST_MACOS_DATAFLECT";
const PREDECESSOR: &str = "DATAFLECT_TEST_MACOS_SCHEDULER_PREDECESSOR";
const SEED_ROOT: &str = "DATAFLECT_TEST_MACOS_SCHEDULER_SEED";
const SEED_BOUND_SOURCE: &str = "DATAFLECT_TEST_SCHEDULER_SEED_BOUND_SOURCE";
const REPORT: &str = "DATAFLECT_TEST_MACOS_LAUNCHAGENT_REPORT";

struct TestRegistration<'a, R: Fn(&[&OsStr]) -> io::Result<Reply>> {
    agent: &'a LaunchAgent<R>,
    armed: bool,
}

impl<R: Fn(&[&OsStr]) -> io::Result<Reply>> Drop for TestRegistration<'_, R> {
    fn drop(&mut self) {
        // The random label was confirmed absent before this test installed it.
        // Remove even on assertion failure or a broken ownership inspection.
        if self.armed && self.agent.remove().is_err() {
            let target = self.agent.target();
            let _ = launchctl(&[OsStr::new("bootout"), OsStr::new(&target)]);
        }
    }
}

#[test]
#[ignore = "requires a GUI login and an explicitly selected packaged macOS executable"]
fn recovery_launchagent_real_round_trip() {
    assert_eq!(std::env::var(OPT_IN).as_deref(), Ok("1"), "Enable only the isolated real LaunchAgent test.");
    let executable = PathBuf::from(std::env::var_os(PACKAGED_APP).expect("Provide the packaged Dataflect executable.")).canonicalize().unwrap();
    assert!(executable.is_file());
    assert_eq!(executable.file_name(), Some(OsStr::new("dataflect")));
    let report = std::env::var_os(REPORT).map(|path| {
        let path = PathBuf::from(path);
        assert!(path.is_absolute(), "The LaunchAgent receipt path must be absolute.");
        let revision = std::env::var("GITHUB_SHA").expect("Set the source revision when writing a LaunchAgent receipt.");
        assert!(
            revision.len() == 40 && revision.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')),
            "The LaunchAgent receipt requires a full lowercase Git revision."
        );
        (path, revision, payload_digests(&executable))
    });

    let scratch = tempfile::Builder::new().prefix("dataflect launchagent recovery ").tempdir().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    let state = root.join("backup state");
    let config = root.join("backup config & settings");
    let folder = root.join("verified backups");
    for directory in [&state, &config, &folder] {
        crate::fsutil::create_private_dir(directory).unwrap();
    }

    let source = root.join("source # with WAL.sqlite");
    let connection = Connection::open(&source).unwrap();
    connection.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE evidence(id INTEGER PRIMARY KEY, text TEXT NOT NULL, payload BLOB NOT NULL);").unwrap();
    connection.execute("INSERT INTO evidence VALUES (1, ?1, ?2)", ("çağrı 🌊", &[0u8, 255, 128][..])).unwrap();

    // Preserve the foreground test environment. Only the fixture seeder
    // process and the registered worker receive the isolated scope.
    queue_fixture_job(&root, &state, &config, SeedBinding::FileIdentity);
    let catalog_path = state.join("database-recovery").join("recovery.json");
    let initial = catalog(&catalog_path);
    assert_eq!(initial.jobs.len(), 1);
    assert!(initial.runs.is_empty());

    let mut random = [0u8; 16];
    SystemRandom::new().fill(&mut random).unwrap();
    let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let agent = LaunchAgent {
        label: format!("{LABEL}.disposable-test.{suffix}"),
        directory: root.join("LaunchAgents"),
        uid: root.metadata().unwrap().uid(),
        run: launchctl,
    };
    let invocation = Invocation { executable, state_dir: Some(state), config_dir: Some(config) };
    assert_eq!(agent.status(&invocation).unwrap(), Status::NotInstalled);
    let mut registration = TestRegistration { agent: &agent, armed: true };
    agent.install(&invocation).expect("Bootstrap the isolated user LaunchAgent.");
    assert_eq!(agent.status(&invocation).unwrap(), Status::Installed);
    agent.install(&invocation).expect("An identical installed LaunchAgent is idempotent.");

    let replacement_state = root.join("different state");
    crate::fsutil::create_private_dir(&replacement_state).unwrap();
    let replacement =
        Invocation { executable: invocation.executable.clone(), state_dir: Some(replacement_state.clone()), config_dir: invocation.config_dir.clone() };
    assert_eq!(agent.status(&replacement).unwrap(), Status::NeedsRepair);

    // The production StartInterval is 60 seconds. No kickstart or manual
    // --run invocation is allowed to mask a broken timed registration.
    let completed = wait_for(Duration::from_secs(135), || {
        let snapshot = catalog(&catalog_path);
        assert!(snapshot.runs.len() <= 1, "the LaunchAgent replayed a single due occurrence");
        snapshot.runs.first().is_some_and(|run| run.finished_at.is_some()).then_some(snapshot)
    })
    .expect("launchd did not complete the scheduled backup. Check the active macOS GUI session.");
    let job = &initial.jobs[0];
    let run = &completed.runs[0];
    assert_eq!(run.job_id.as_deref(), Some(job.id.as_str()));
    assert_eq!(run.operation, Operation::Backup);
    assert_eq!(run.source, RunSource::SQLite);
    assert_eq!(run.outcome, Outcome::Succeeded);
    assert!(completed.jobs[0].next_due > jobs::now().unwrap());

    let path = folder.join(format!("dataflect-backup-{}-{}.sqlite", job.id, run.id));
    let artifacts: Vec<_> = fs::read_dir(&folder).unwrap().map(|entry| entry.unwrap().path()).collect();
    assert_eq!(artifacts.as_slice(), std::slice::from_ref(&path));
    let copied = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let verdict: String = copied.query_row("PRAGMA quick_check", [], |row| row.get(0)).unwrap();
    assert_eq!(verdict, "ok");
    let row: (i64, String, Vec<u8>) =
        copied.query_row("SELECT id, text, payload FROM evidence", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
    assert_eq!(row, (1, "çağrı 🌊".into(), vec![0, 255, 128]));
    assert_eq!(copied.query_row("SELECT count(*) FROM evidence", [], |row| row.get::<_, i64>(0)).unwrap(), 1);

    wait_for(Duration::from_secs(10), || (agent.loaded(Some(&invocation)).unwrap() == Loaded::Idle).then_some(()))
        .expect("The scheduled worker did not exit after writing the outcome.");
    assert_eq!(catalog(&catalog_path).runs.len(), 1, "The timed job must record one completed run.");
    agent.install(&replacement).expect("Repair the real LaunchAgent for a different disposable scope.");
    assert_eq!(agent.status(&invocation).unwrap(), Status::NeedsRepair);
    assert_eq!(agent.status(&replacement).unwrap(), Status::Installed);
    assert!(!replacement_state.join("database-recovery").exists(), "repair must not trigger a backup in the new scope");
    agent.remove().expect("Boot out and remove the isolated LaunchAgent.");
    assert_eq!(agent.status(&replacement).unwrap(), Status::NotInstalled);
    assert!(!agent.path().exists());
    registration.armed = false;

    let receipt = report.map(|(path, revision, digests)| {
        let output = Command::new(&invocation.executable)
            .arg("--version")
            .env("DATAFLECT_STATE_DIR", invocation.state_dir.as_ref().unwrap())
            .env("DATAFLECT_CONFIG_DIR", invocation.config_dir.as_ref().unwrap())
            .output()
            .unwrap();
        let version = std::str::from_utf8(&output.stdout).unwrap().trim().strip_prefix("dataflect ").unwrap();
        assert!(output.status.success());
        assert_eq!(version, env!("CARGO_PKG_VERSION"), "The scheduled executable must match the fixture build version.");
        assert_eq!(payload_digests(&invocation.executable), digests, "The scheduled app or companion changed during the test.");
        let (app_sha256, driver_sha256) = digests;
        (
            path,
            serde_json::json!({
                "version": 1,
                "source_revision": revision,
                "application_version": version,
                "app_sha256": app_sha256,
                "driver_sha256": driver_sha256,
                "checks": {
                    "registered": true,
                    "idempotent": true,
                    "timed_sqlite_backup": true,
                    "backup_integrity_verified": true,
                    "repaired": true,
                    "unregistered": true,
                },
            }),
        )
    });
    drop(copied);
    drop(connection);
    scratch.close().unwrap();
    if let Some((path, receipt)) = receipt {
        use std::io::Write as _;
        use std::os::unix::fs::OpenOptionsExt as _;

        let mut output = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path).unwrap();
        serde_json::to_writer(&mut output, &receipt).unwrap();
        output.write_all(b"\n").unwrap();
        output.sync_all().unwrap();
    }
}

fn payload_digests(executable: &Path) -> (String, String) {
    (file_sha256(executable), file_sha256(&executable.with_file_name("dataflect-database-driver")))
}

fn file_sha256(path: &Path) -> String {
    let output = Command::new("/usr/bin/shasum").args(["-a", "256"]).arg(path).output().unwrap();
    assert!(output.status.success(), "Could not hash the scheduler fixture file.");
    std::str::from_utf8(&output.stdout).unwrap().split_whitespace().next().unwrap().to_owned()
}

#[test]
#[ignore = "requires a GUI login and two distinct packaged native macOS executables"]
fn recovery_launchagent_survives_native_app_replacement() {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt as _;

    assert_eq!(std::env::var(OPT_IN).as_deref(), Ok("1"), "Enable only the isolated real LaunchAgent test.");
    let packaged = |variable: &str| {
        let executable = PathBuf::from(std::env::var_os(variable).expect("Provide the packaged Dataflect executable."));
        assert!(executable.is_absolute() && executable.ends_with("Dataflect.app/Contents/MacOS/dataflect"));
        let executable = executable.canonicalize().unwrap();
        let bundle = executable.ancestors().nth(3).unwrap().to_path_buf();
        assert!(executable.is_file() && bundle.ends_with("Dataflect.app"));
        assert!(Command::new("/usr/bin/codesign").args(["--verify", "--deep", "--strict"]).arg(&bundle).status().unwrap().success());
        (bundle, payload_digests(&executable))
    };
    let (predecessor, prior_payload) = packaged(PREDECESSOR);
    let (candidate, next_payload) = packaged(PACKAGED_APP);
    assert_ne!(prior_payload.0, next_payload.0, "The candidate and predecessor must be distinct native builds.");

    let scratch = tempfile::Builder::new().prefix("dataflect-launchagent-native-replacement-").tempdir().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    let installed = root.join("Dataflect.app");
    let staged = root.join("Candidate.app");
    for (source, destination) in [(&predecessor, &installed), (&candidate, &staged)] {
        // APFS clones keep the disposable copies isolated without duplicating package data.
        assert!(Command::new("/bin/cp").args(["-c", "-p", "-R"]).arg(source).arg(destination).status().unwrap().success());
    }
    let executable = installed.join("Contents/MacOS/dataflect");
    assert_eq!(payload_digests(&executable), prior_payload);
    assert_eq!(payload_digests(&staged.join("Contents/MacOS/dataflect")), next_payload);

    let receipt = launchagent_upgrade_continuity(&executable, || {
        let installed_c = CString::new(installed.as_os_str().as_bytes()).unwrap();
        let staged_c = CString::new(staged.as_os_str().as_bytes()).unwrap();
        // SAFETY: both adjacent paths are valid NUL-terminated strings kept alive for the syscall.
        let swapped = unsafe { libc::renamex_np(installed_c.as_ptr(), staged_c.as_ptr(), libc::RENAME_SWAP) };
        assert_eq!(swapped, 0, "The private fixture requires a filesystem that supports atomic directory exchange: {}", io::Error::last_os_error());
        assert_eq!(payload_digests(&staged.join("Contents/MacOS/dataflect")), prior_payload);
    });
    assert_eq!(receipt["previous_app_sha256"].as_str(), Some(prior_payload.0.as_str()));
    assert_eq!(receipt["previous_driver_sha256"].as_str(), Some(prior_payload.1.as_str()));
    assert_eq!(receipt["candidate_app_sha256"].as_str(), Some(next_payload.0.as_str()));
    assert_eq!(receipt["candidate_driver_sha256"].as_str(), Some(next_payload.1.as_str()));
    scratch.close().unwrap();
}

/// Observe two natural timer runs against the same registration, with the caller's
/// actual package replacement between the runs.
pub(crate) fn launchagent_upgrade_continuity(executable: &Path, replace: impl FnOnce()) -> serde_json::Value {
    assert_eq!(std::env::var(OPT_IN).as_deref(), Ok("1"), "Enable only the isolated real LaunchAgent test.");
    assert!(executable.is_absolute() && executable.ends_with("Dataflect.app/Contents/MacOS/dataflect"));
    let executable = executable.canonicalize().unwrap();
    let previous_payload = payload_digests(&executable);
    let scratch = tempfile::Builder::new().prefix("dataflect-launchagent-upgrade-").tempdir().unwrap();
    let root = scratch.path().canonicalize().unwrap();
    let state = root.join("backup state");
    let config = root.join("backup config & settings");
    let folder = root.join("verified backups");
    for directory in [&state, &config, &folder] {
        crate::fsutil::create_private_dir(directory).unwrap();
    }
    let source = root.join("source # with WAL.sqlite");
    let connection = Connection::open(&source).unwrap();
    connection.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE evidence(id INTEGER PRIMARY KEY, text TEXT NOT NULL, payload BLOB NOT NULL);").unwrap();
    let original = (1_i64, "çağrı 🌊".to_owned(), vec![0_u8, 255, 128]);
    let additional = (2_i64, "東京".to_owned(), vec![0_u8, 17]);
    connection.execute("INSERT INTO evidence VALUES (?1, ?2, ?3)", (&original.0, &original.1, &original.2)).unwrap();
    let check_companion = || {
        assert!(
            Command::new(&executable)
                .arg("--check-database-driver")
                .env("DATAFLECT_STATE_DIR", &state)
                .env("DATAFLECT_CONFIG_DIR", &config)
                .status()
                .unwrap()
                .success(),
            "The installed bundle must have a compatible native database companion."
        );
    };
    check_companion();
    queue_fixture_job(&root, &state, &config, SeedBinding::LegacyPath);
    let catalog_path = state.join("database-recovery/recovery.json");
    let initial = catalog(&catalog_path);
    assert_eq!(initial.jobs.len(), 1);
    assert!(initial.runs.is_empty());
    let job = &initial.jobs[0];

    let mut random = [0u8; 16];
    SystemRandom::new().fill(&mut random).unwrap();
    let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let agent = LaunchAgent {
        label: format!("{LABEL}.disposable-test.{suffix}"),
        directory: root.join("LaunchAgents"),
        uid: root.metadata().unwrap().uid(),
        run: launchctl,
    };
    let invocation = Invocation { executable: executable.clone(), state_dir: Some(state.clone()), config_dir: Some(config.clone()) };
    assert_eq!(agent.status(&invocation).unwrap(), Status::NotInstalled);
    let mut registration = TestRegistration { agent: &agent, armed: true };
    agent.install(&invocation).expect("Register the predecessor bundle once.");
    let plist = fs::read(agent.path()).unwrap();
    let plist_hash = file_sha256(&agent.path());
    let plist_identity = |path: &Path| {
        let metadata = fs::metadata(path).unwrap();
        (metadata.dev(), metadata.ino())
    };
    let identity = plist_identity(&agent.path());
    let assert_registration = || {
        assert_eq!(agent.status(&invocation).unwrap(), Status::Installed);
        assert_eq!(plist_identity(&agent.path()), identity);
        assert_eq!(file_sha256(&agent.path()), plist_hash);
        assert_eq!(fs::read(agent.path()).unwrap(), plist);
    };
    let timed_backup = |expected_runs: usize, expected_rows: &[(i64, String, Vec<u8>)]| {
        let snapshot = wait_for(Duration::from_secs(135), || {
            let snapshot = catalog(&catalog_path);
            assert!(snapshot.runs.len() <= expected_runs, "A single due occurrence was replayed.");
            (snapshot.runs.len() == expected_runs && snapshot.runs[0].finished_at.is_some()).then_some(snapshot)
        })
        .expect("launchd did not complete the timed backup in the active GUI session");
        let run = &snapshot.runs[0];
        assert_eq!(run.job_id.as_deref(), Some(job.id.as_str()));
        assert_eq!(run.operation, Operation::Backup);
        assert_eq!(run.source, RunSource::SQLite);
        assert_eq!(run.outcome, Outcome::Succeeded);
        assert_eq!(snapshot.jobs[0].id, job.id);
        assert!(snapshot.jobs[0].next_due > jobs::now().unwrap());
        let path = folder.join(format!("dataflect-backup-{}-{}.sqlite", job.id, run.id));
        let copied = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let integrity: String = copied.query_row("PRAGMA quick_check", [], |row| row.get(0)).unwrap();
        assert_eq!(integrity, "ok");
        let mut statement = copied.prepare("SELECT id, text, payload FROM evidence ORDER BY id").unwrap();
        let rows = statement
            .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, Vec<u8>>(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(rows, expected_rows);
        wait_for(Duration::from_secs(10), || (agent.loaded(Some(&invocation)).unwrap() == Loaded::Idle).then_some(()))
            .expect("Wait for the scheduled process to exit before inspecting its registration.");
        assert_eq!(catalog(&catalog_path), snapshot);
        (snapshot, path)
    };
    let (first, first_backup) = timed_backup(1, std::slice::from_ref(&original));
    let first_hash = file_sha256(&first_backup);
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
    assert_eq!(payload_digests(&executable), previous_payload);

    replace();
    let candidate_payload = payload_digests(&executable);
    assert_ne!(previous_payload.0, candidate_payload.0, "Package replacement must install a distinct app.");
    check_companion();
    assert_registration();
    assert_eq!(catalog(&catalog_path), first);

    connection.execute("INSERT INTO evidence VALUES (?1, ?2, ?3)", (&additional.0, &additional.1, &additional.2)).unwrap();
    queue_fixture_job(&root, &state, &config, SeedBinding::LegacyPath);
    let (second, second_backup) = timed_backup(2, &[original, additional]);
    assert_eq!(&second.runs[1..], first.runs.as_slice());
    assert_ne!(first_backup, second_backup);
    assert_eq!(file_sha256(&first_backup), first_hash);
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 2);
    assert_registration();
    assert_eq!(payload_digests(&executable), candidate_payload);
    agent.remove().expect("Remove only the disposable registration.");
    assert_eq!(agent.status(&invocation).unwrap(), Status::NotInstalled);
    assert!(!agent.path().exists());
    registration.armed = false;
    drop(connection);
    scratch.close().unwrap();
    let (previous_app_sha256, previous_driver_sha256) = previous_payload;
    let (candidate_app_sha256, candidate_driver_sha256) = candidate_payload;
    eprintln!(
        "Verified two timed backups under the same LaunchAgent registration across distinct native app builds ({previous_app_sha256} -> {candidate_app_sha256})."
    );
    serde_json::json!({
        "version": 1,
        "previous_app_sha256": previous_app_sha256,
        "previous_driver_sha256": previous_driver_sha256,
        "candidate_app_sha256": candidate_app_sha256,
        "candidate_driver_sha256": candidate_driver_sha256,
        "registration_preserved": true,
        "prior_backup_preserved": true,
        "prior_history_preserved": true,
        "timed_runs": 2,
    })
}

enum SeedBinding {
    LegacyPath,
    FileIdentity,
}

fn queue_fixture_job(root: &Path, state: &Path, config: &Path, binding: SeedBinding) {
    let name = module_path!().split_once("::").expect("tester lives in an application module").1;
    let helper = format!("{name}::recovery_launchagent_fixture_seed");
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--exact", &helper])
        .env(SEED_ROOT, root)
        .env(
            SEED_BOUND_SOURCE,
            match binding {
                SeedBinding::LegacyPath => "0",
                SeedBinding::FileIdentity => "1",
            },
        )
        .env("DATAFLECT_STATE_DIR", state)
        .env("DATAFLECT_CONFIG_DIR", config)
        .output()
        .unwrap();
    assert!(output.status.success(), "failed to queue LaunchAgent fixture: {output:?}");
}

#[test]
#[ignore = "invoked by the opt-in LaunchAgent regression"]
fn recovery_launchagent_fixture_seed() {
    assert_eq!(std::env::var(OPT_IN).as_deref(), Ok("1"));
    let root = PathBuf::from(std::env::var_os(SEED_ROOT).expect("Provide the disposable fixture root."));
    let state = PathBuf::from(std::env::var_os("DATAFLECT_STATE_DIR").unwrap());
    assert_eq!(state, root.join("backup state"));
    assert!(state.is_absolute());
    let source = root.join("source # with WAL.sqlite").canonicalize().unwrap();
    let folder = root.join("verified backups").canonicalize().unwrap();
    assert!(source.is_file() && folder.is_dir());
    let store = Store::open_default().unwrap();
    let timestamp = jobs::now().unwrap();
    let source = if std::env::var(SEED_BOUND_SOURCE).as_deref() == Ok("1") {
        let (identity, _) = crate::workbench::database_glue::recovery_jobs::sqlite_source_identity(&source).unwrap();
        Source::SQLiteBound { path: source, identity }
    } else {
        Source::SQLite(source)
    };
    let spec = JobSpec { source, folder, cadence: Cadence::Daily, enabled: true };
    let path = state.join("database-recovery/recovery.json");
    let job = if path.exists() {
        let snapshot = catalog(&path);
        let [job] = snapshot.jobs.as_slice() else { panic!("expected exactly one existing fixture job") };
        assert_eq!(job.spec, spec);
        assert_eq!(snapshot.runs.len(), 1);
        assert_eq!(snapshot.runs[0].outcome, Outcome::Succeeded);
        job.clone()
    } else {
        store.create(spec, timestamp).unwrap()
    };
    store.queue(&job, timestamp).unwrap();
}

fn catalog(path: &Path) -> jobs::Snapshot {
    let bytes = fs::read(path).expect("Read the durable scheduler fixture catalog.");
    serde_json::from_slice(&bytes).expect("Parse the durable scheduler fixture catalog.")
}

fn wait_for<T>(timeout: Duration, mut observe: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(value) = observe() {
            return Some(value);
        }
        thread::sleep(Duration::from_millis(250));
    }
    None
}
