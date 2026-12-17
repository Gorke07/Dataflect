//! Opt-in test of the native Windows registrar and real scheduler clock.

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use ring::rand::{SecureRandom, SystemRandom};
use rusqlite::Connection;

use super::*;
use crate::workbench::database_glue::recovery_jobs_store::{self as jobs, Cadence, JobSpec, Operation, Outcome, RunSource, Source, Store};

const OPT_IN: &str = "DATAFLECT_TEST_WINDOWS_TASK_SCHEDULER";
const PACKAGED_APP: &str = "DATAFLECT_TEST_WINDOWS_DATAFLECT";
const SEED_ROOT: &str = "DATAFLECT_TEST_WINDOWS_SCHEDULER_SEED";
const SEED_BOUND_SOURCE: &str = "DATAFLECT_TEST_SCHEDULER_SEED_BOUND_SOURCE";
const UPGRADE_DIR: &str = "DATAFLECT_TEST_WINDOWS_SCHEDULER_UPGRADE_DIR";

/// If an assertion fails after registration, remove the random task even if its
/// recorded action or principal turned out to differ from what Dataflect wrote.
struct TestRegistration<'a> {
    scheduler: &'a Scheduler,
    armed: bool,
}

impl Drop for TestRegistration<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // SAFETY: the scheduler interfaces belong to this thread. The only
        // name accepted by this cleanup was generated for the disposable test.
        unsafe {
            let scheduler = self.scheduler;
            if let Ok(task) = scheduler.folder.GetTask(&scheduler.task_name) {
                let _ = task.Stop(0);
                let _ = scheduler.folder.DeleteTask(&scheduler.task_name, 0);
            }
        }
    }
}

#[test]
#[ignore = "requires an interactive disposable Windows runner and a packaged Dataflect executable"]
fn recovery_task_scheduler_round_trip() {
    assert_eq!(std::env::var(OPT_IN).as_deref(), Ok("1"), "Run only on a disposable Windows account with an interactive session.");
    let executable = PathBuf::from(std::env::var_os(PACKAGED_APP).expect("Provide the path to a packaged Dataflect executable."));
    assert!(executable.is_absolute() && executable.is_file());
    assert!(executable.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.eq_ignore_ascii_case("dataflect.exe")));

    let scratch = tempfile::Builder::new().prefix("dataflect recovery scheduler ").tempdir().unwrap();
    let state = scratch.path().join("backup state");
    let config = scratch.path().join("backup config & settings");
    let folder = scratch.path().join("verified backups");
    for directory in [&state, &config, &folder] {
        crate::fsutil::create_private_dir(directory).unwrap();
    }

    let source = scratch.path().join("source # with WAL.sqlite");
    let connection = Connection::open(&source).unwrap();
    connection.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE evidence(id INTEGER PRIMARY KEY, caption TEXT NOT NULL, payload BLOB NOT NULL);").unwrap();
    connection.execute("INSERT INTO evidence VALUES (1, ?1, ?2)", ("çağrı 🌊", &[0u8, 255, 128][..])).unwrap();

    // Seed through the production store in a distinct process with explicit
    // scope. Environment overrides never leave this disposable test tree.
    queue_fixture_job(scratch.path(), &state, &config, SeedBinding::FileIdentity);
    let catalog_path = state.join("database-recovery").join("recovery.json");
    let initial = catalog(&catalog_path);
    assert_eq!(initial.jobs.len(), 1);
    assert!(initial.runs.is_empty());
    let job = &initial.jobs[0];

    let mut random = [0u8; 16];
    SystemRandom::new().fill(&mut random).unwrap();
    let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let mut scheduler = Scheduler::open().expect("Connect to the local Task Scheduler service.");
    scheduler.task_name = BSTR::from(format!("{TASK_NAME} {} DisposableTest {suffix}", scheduler.sid));
    let invocation = Invocation { executable, state_dir: Some(state), config_dir: Some(config) };

    assert_eq!(scheduler.status(&invocation).unwrap(), Status::NotInstalled);
    let mut registration = TestRegistration { scheduler: &scheduler, armed: true };
    scheduler.install(&invocation).expect("Install a disposable task through the production registrar.");
    assert_eq!(scheduler.status(&invocation).unwrap(), Status::Installed);
    scheduler.install(&invocation).expect("An identical registration is idempotent.");
    let (task, definition) = scheduler.owned().unwrap().expect("Read the actual registered task and command line.");
    assert_eq!(definition, invocation);
    let replacement_state = scratch.path().join("different state");
    crate::fsutil::create_private_dir(&replacement_state).unwrap();
    let replacement =
        Invocation { executable: invocation.executable.clone(), state_dir: Some(replacement_state.clone()), config_dir: invocation.config_dir.clone() };
    assert_eq!(scheduler.status(&replacement).unwrap(), Status::NeedsRepair);

    // Wait for the production one-minute time trigger. Calling Run here would
    // hide a broken trigger even if the action itself could be launched.
    let completed = wait_for(Duration::from_secs(140), || {
        let snapshot = catalog(&catalog_path);
        assert!(snapshot.runs.len() <= 1, "the scheduler replayed a due occurrence");
        snapshot.runs.first().is_some_and(|run| run.finished_at.is_some()).then_some(snapshot)
    })
    .expect("Windows did not complete the scheduled backup. Use an interactive runner account.");
    let run = &completed.runs[0];
    assert_eq!(run.job_id.as_deref(), Some(job.id.as_str()));
    assert_eq!(run.source, RunSource::SQLite);
    assert_eq!(run.operation, Operation::Backup);
    assert_eq!(run.outcome, Outcome::Succeeded);
    assert!(completed.jobs[0].next_due > jobs::now().unwrap());

    let expected = folder.join(format!("dataflect-backup-{}-{}.sqlite", job.id, run.id));
    let contents: Vec<_> = fs::read_dir(&folder).unwrap().map(|entry| entry.unwrap().path()).collect();
    assert_eq!(contents.as_slice(), std::slice::from_ref(&expected));
    let restored = Connection::open_with_flags(expected, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let integrity: String = restored.query_row("PRAGMA quick_check", [], |row| row.get(0)).unwrap();
    assert_eq!(integrity, "ok");
    let restored_row: (i64, String, Vec<u8>) =
        restored.query_row("SELECT id, caption, payload FROM evidence", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).unwrap();
    assert_eq!(restored_row, (1, "çağrı 🌊".into(), vec![0, 255, 128]));

    wait_for(Duration::from_secs(10), || {
        // SAFETY: task is a live COM object on its owning thread.
        let idle = unsafe { task.State() }.unwrap() != TASK_STATE_RUNNING;
        idle.then_some(())
    })
    .expect("The scheduled worker did not exit after publishing its backup.");
    // SAFETY: task is a live COM object on its owning thread.
    assert_eq!(unsafe { task.LastTaskResult() }.unwrap(), 0, "the scheduled app did not exit successfully");
    drop(task);
    scheduler.install(&replacement).expect("Repair the disposable task for a changed backup state scope.");
    assert_eq!(scheduler.status(&invocation).unwrap(), Status::NeedsRepair);
    assert_eq!(scheduler.status(&replacement).unwrap(), Status::Installed);
    assert!(!replacement_state.join("database-recovery").exists(), "repair must not seed or run any job in the new scope");
    scheduler.remove().expect("Remove the disposable task through the production registrar.");
    assert_eq!(scheduler.status(&replacement).unwrap(), Status::NotInstalled);
    registration.armed = false;
}

#[test]
#[ignore = "requires a disposable interactive Windows account and signed Setup orchestration"]
fn recovery_task_scheduler_survives_native_upgrade() {
    use std::io::Write as _;
    use std::os::windows::fs::MetadataExt as _;
    use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    assert_eq!(std::env::var(OPT_IN).as_deref(), Ok("1"), "Run only on a disposable Windows account with an interactive session.");
    let executable = PathBuf::from(std::env::var_os(PACKAGED_APP).expect("Provide the stable installed Dataflect.exe path."));
    assert!(executable.is_absolute() && executable.is_file());
    assert!(executable.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.eq_ignore_ascii_case("dataflect.exe")));
    let rendezvous = PathBuf::from(std::env::var_os(UPGRADE_DIR).expect("Provide the private Setup rendezvous directory."));
    let ordinary = |metadata: &fs::Metadata| metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0;
    let metadata = rendezvous.symlink_metadata().unwrap();
    assert!(rendezvous.is_absolute() && metadata.is_dir() && ordinary(&metadata));
    let rendezvous = rendezvous.canonicalize().unwrap();
    assert!(fs::read_dir(&rendezvous).unwrap().next().is_none(), "The Setup rendezvous directory must be empty.");
    let marker_present = |name: &str| match rendezvous.join(name).symlink_metadata() {
        Ok(metadata) => {
            assert!(metadata.is_file() && ordinary(&metadata) && metadata.len() == 0, "Invalid Setup rendezvous marker.");
            true
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => panic!("Could not inspect the Setup rendezvous marker: {error}"),
    };
    let check_not_aborted = || assert!(!marker_present("abort"), "The installer aborted the scheduler continuity check.");
    let previous_app_sha256 = file_sha256(&executable);

    let scratch = tempfile::Builder::new().prefix("dataflect-scheduler-native-upgrade-").tempdir().unwrap();
    let state = scratch.path().join("backup state");
    let config = scratch.path().join("backup config & settings");
    let folder = scratch.path().join("verified backups");
    for directory in [&state, &config, &folder] {
        crate::fsutil::create_private_dir(directory).unwrap();
    }
    let source = scratch.path().join("source # with WAL.sqlite");
    let connection = Connection::open(&source).unwrap();
    connection.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE evidence(id INTEGER PRIMARY KEY, caption TEXT NOT NULL, payload BLOB NOT NULL);").unwrap();
    let original = (1_i64, "çağrı 🌊".to_owned(), vec![0_u8, 255, 128]);
    let added = (2_i64, "東京".to_owned(), vec![0_u8, 17]);
    connection.execute("INSERT INTO evidence VALUES (?1, ?2, ?3)", (&original.0, &original.1, &original.2)).unwrap();
    queue_fixture_job(scratch.path(), &state, &config, SeedBinding::LegacyPath);
    let catalog_path = state.join("database-recovery/recovery.json");
    let initial = catalog(&catalog_path);
    assert_eq!(initial.jobs.len(), 1);
    assert!(initial.runs.is_empty());
    let job = &initial.jobs[0];

    let mut random = [0u8; 16];
    SystemRandom::new().fill(&mut random).unwrap();
    let suffix: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
    let mut scheduler = Scheduler::open().expect("Connect to the local Task Scheduler service.");
    scheduler.task_name = BSTR::from(format!("{TASK_NAME} {} DisposableTest {suffix}", scheduler.sid));
    let invocation = Invocation { executable: executable.clone(), state_dir: Some(state.clone()), config_dir: Some(config.clone()) };
    assert_eq!(scheduler.status(&invocation).unwrap(), Status::NotInstalled);
    let mut registration = TestRegistration { scheduler: &scheduler, armed: true };
    scheduler.install(&invocation).expect("Register the predecessor path once.");
    let registered_task = || {
        assert_eq!(scheduler.status(&invocation).unwrap(), Status::Installed);
        let (task, action) = scheduler.owned().unwrap().expect("Read the original task under the exact disposable name.");
        assert_eq!(action, invocation);
        task
    };
    let task_identity = |task: &IRegisteredTask| {
        // SAFETY: the task is a live interface in this thread's COM apartment.
        unsafe { (bstr(&task.Name().unwrap()).unwrap(), bstr(&task.Path().unwrap()).unwrap(), bstr(&task.Xml().unwrap()).unwrap()) }
    };
    let wait_idle = |task: &IRegisteredTask| {
        wait_for(Duration::from_secs(15), || {
            check_not_aborted();
            // SAFETY: the task is a live interface in this thread's COM apartment.
            (unsafe { task.State() }.unwrap() == windows::Win32::System::TaskScheduler::TASK_STATE_READY).then_some(())
        })
        .expect("The scheduled worker did not exit.");
    };
    let task = registered_task();
    let identity = task_identity(&task);
    // SAFETY: the task is a live interface in this thread's COM apartment.
    let installed_last_run = unsafe { task.LastRunTime() }.unwrap();
    drop(task);
    let timed_backup = |expected_runs: usize, prior_time: f64, expected_rows: &[(i64, String, Vec<u8>)]| {
        let snapshot = wait_for(Duration::from_secs(140), || {
            check_not_aborted();
            let snapshot = catalog(&catalog_path);
            assert!(snapshot.runs.len() <= expected_runs, "A single due occurrence was replayed.");
            (snapshot.runs.len() == expected_runs && snapshot.runs[0].finished_at.is_some()).then_some(snapshot)
        })
        .expect("Task Scheduler did not run the due backup on the native time trigger.");
        let run = &snapshot.runs[0];
        assert_eq!(run.job_id.as_deref(), Some(job.id.as_str()));
        assert_eq!(run.source, RunSource::SQLite);
        assert_eq!(run.operation, Operation::Backup);
        assert_eq!(run.outcome, Outcome::Succeeded);
        assert_eq!(snapshot.jobs[0].id, job.id);
        assert_eq!(snapshot.jobs[0].spec, job.spec);
        assert!(snapshot.jobs[0].next_due > jobs::now().unwrap());
        let backup = folder.join(format!("dataflect-backup-{}-{}.sqlite", job.id, run.id));
        let copied = Connection::open_with_flags(&backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let verdict: String = copied.query_row("PRAGMA quick_check", [], |row| row.get(0)).unwrap();
        assert_eq!(verdict, "ok");
        let mut statement = copied.prepare("SELECT id, caption, payload FROM evidence ORDER BY id").unwrap();
        let rows = statement
            .query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get::<_, Vec<u8>>(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(rows, expected_rows);
        let task = registered_task();
        wait_idle(&task);
        // SAFETY: the task is a live interface in this thread's COM apartment.
        unsafe {
            let last_run = task.LastRunTime().unwrap();
            assert!(last_run.is_finite() && last_run > prior_time, "The scheduler's LastRunTime must advance.");
            assert_eq!(task.LastTaskResult().unwrap(), 0);
        }
        assert_eq!(task_identity(&task), identity);
        assert_eq!(catalog(&catalog_path), snapshot);
        (snapshot, backup)
    };
    let (first, first_backup) = timed_backup(1, installed_last_run, std::slice::from_ref(&original));
    assert_eq!(file_sha256(&executable), previous_app_sha256);
    let first_digest = file_sha256(&first_backup);
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 1);
    assert!(!marker_present("installed"), "Setup must wait until the predecessor's worker is idle.");
    fs::OpenOptions::new().write(true).create_new(true).open(rendezvous.join("ready")).unwrap().sync_all().unwrap();
    wait_for(Duration::from_secs(300), || {
        check_not_aborted();
        marker_present("installed").then_some(())
    })
    .expect("The verified Setup replacement did not complete within the allotted time.");
    let candidate_app_sha256 = file_sha256(&executable);
    assert_ne!(candidate_app_sha256, previous_app_sha256, "Setup must replace Dataflect.exe with a distinct native build.");
    assert_eq!(catalog(&catalog_path), first);
    assert_eq!(file_sha256(&first_backup), first_digest);
    let task = registered_task();
    assert_eq!(task_identity(&task), identity);
    // A timer may have fired with no due job during Setup. Wait for it to settle
    // and use its current run time as the baseline for the next due occurrence.
    wait_idle(&task);
    // SAFETY: the task is a live interface in this thread's COM apartment.
    let upgraded_last_run = unsafe { task.LastRunTime() }.unwrap();
    drop(task);
    connection.execute("INSERT INTO evidence VALUES (?1, ?2, ?3)", (&added.0, &added.1, &added.2)).unwrap();
    queue_fixture_job(scratch.path(), &state, &config, SeedBinding::LegacyPath);
    let (second, second_backup) = timed_backup(2, upgraded_last_run, &[original, added]);
    assert_eq!(&second.runs[1..], first.runs.as_slice());
    assert_ne!(second_backup, first_backup);
    assert_eq!(file_sha256(&first_backup), first_digest);
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 2);
    assert_eq!(file_sha256(&executable), candidate_app_sha256);
    scheduler.remove().expect("Remove the exact disposable task.");
    assert_eq!(scheduler.status(&invocation).unwrap(), Status::NotInstalled);
    registration.armed = false;
    drop(connection);
    scratch.close().unwrap();
    check_not_aborted();
    let receipt = serde_json::json!({
        "version": 1,
        "previous_app_sha256": previous_app_sha256,
        "candidate_app_sha256": candidate_app_sha256,
        "registration_preserved": true,
        "prior_backup_preserved": true,
        "prior_history_preserved": true,
        "timed_runs": 2,
    });
    let mut output = fs::OpenOptions::new().write(true).create_new(true).open(rendezvous.join("receipt.json")).unwrap();
    serde_json::to_writer(&mut output, &receipt).unwrap();
    output.write_all(b"\n").unwrap();
    output.sync_all().unwrap();
}

fn file_sha256(path: &Path) -> String {
    use sha2::{Digest, Sha256};
    use std::io::Read as _;

    let mut file = fs::File::open(path).unwrap();
    let mut digest = Sha256::new();
    let mut bytes = [0; 64 * 1024];
    loop {
        let count = file.read(&mut bytes).unwrap();
        if count == 0 {
            return digest.finalize().iter().map(|byte| format!("{byte:02x}")).collect();
        }
        digest.update(&bytes[..count]);
    }
}

enum SeedBinding {
    LegacyPath,
    FileIdentity,
}

fn queue_fixture_job(root: &Path, state: &Path, config: &Path, binding: SeedBinding) {
    let (_, path) = module_path!().split_once("::").expect("tester lives in an application module");
    let helper = format!("{path}::recovery_scheduler_fixture_seed");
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
    assert!(output.status.success(), "failed to queue the scheduler fixture: {output:?}");
}

#[test]
#[ignore = "invoked only by the opt-in scheduler fixture"]
fn recovery_scheduler_fixture_seed() {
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
    let scheduled = if path.exists() {
        let snapshot = catalog(&path);
        let [job] = snapshot.jobs.as_slice() else { panic!("expected exactly one existing fixture job") };
        assert_eq!(job.spec, spec);
        assert_eq!(snapshot.runs.len(), 1);
        assert_eq!(snapshot.runs[0].outcome, Outcome::Succeeded);
        job.clone()
    } else {
        store.create(spec, timestamp).unwrap()
    };
    store.queue(&scheduled, timestamp).unwrap();
}

fn catalog(path: &Path) -> jobs::Snapshot {
    let bytes = fs::read(path).expect("Read the durable scheduler fixture catalog.");
    serde_json::from_slice(&bytes).expect("Parse the durable scheduler fixture catalog.")
}

fn wait_for<T>(timeout: Duration, mut observe: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Some(result) = observe() {
            return Some(result);
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    None
}
