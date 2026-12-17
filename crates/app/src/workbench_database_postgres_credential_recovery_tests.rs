use super::*;

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use ring::digest::{SHA256, digest};

const FIXTURE: &str = "DATAFLECT_TEST_CREDENTIAL_JOURNAL_FIXTURE";
const PHASE: &str = "DATAFLECT_TEST_CREDENTIAL_JOURNAL_PHASE";
const PREFIX: &str = "cy-credential-recovery-";
const ACCOUNT: &str = "reader";
const SECRET: &[u8] = b"synthetic-vault-value-never-in-the-journal";
const UNRELATED: &[u8] = b"retain-this-unrelated-item";

#[cfg(any(windows, target_os = "macos"))]
#[test]
#[ignore = "bootstrap for the signed PostgreSQL profile upgrade fixture"]
fn saved_profile_upgrade_fixture_seed() {
    use std::io::Write as _;
    #[cfg(target_os = "macos")]
    use std::os::unix::fs::MetadataExt as _;
    #[cfg(windows)]
    use std::os::windows::fs::MetadataExt as _;

    use super::super::super::recovery_jobs_store as jobs;

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Connection {
        port: u16,
        ca_pem: String,
    }

    #[cfg(windows)]
    const ROOT: &str = "DATAFLECT_TEST_WINDOWS_PROFILE_UPGRADE_ROOT";
    #[cfg(target_os = "macos")]
    const ROOT: &str = "DATAFLECT_TEST_MACOS_PROFILE_UPGRADE_ROOT";
    let root = PathBuf::from(std::env::var_os(ROOT).expect("Set the disposable profile upgrade fixture root."));
    assert!(root.is_absolute() && root.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.starts_with("dataflect-profile-upgrade-")));
    #[cfg(windows)]
    let ordinary = |metadata: &fs::Metadata| metadata.file_attributes() & windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT.0 == 0;
    #[cfg(target_os = "macos")]
    let ordinary = |metadata: &fs::Metadata| !metadata.file_type().is_symlink();
    let root_metadata = root.symlink_metadata().unwrap();
    assert!(root_metadata.is_dir() && ordinary(&root_metadata), "Use an ordinary private fixture directory.");
    #[cfg(target_os = "macos")]
    {
        // SAFETY: geteuid takes no arguments and only reads process identity.
        let owner = unsafe { libc::geteuid() };
        assert_eq!(root_metadata.uid(), owner, "Use a fixture owned by the current user.");
        assert_eq!(root_metadata.mode() & 0o077, 0, "Use an owner-only fixture directory.");
    }
    for (variable, name) in [("DATAFLECT_STATE_DIR", "state"), ("DATAFLECT_CONFIG_DIR", "config")] {
        let directory = root.join(name);
        assert_eq!(std::env::var_os(variable).map(PathBuf::from), Some(directory.clone()));
        match directory.symlink_metadata() {
            Ok(metadata) => {
                assert!(metadata.is_dir() && ordinary(&metadata), "The fixture must use an ordinary directory for {variable}.");
                if name == "state" {
                    assert!(fs::read_dir(&directory).unwrap().next().is_none(), "The fixture state must start empty.");
                }
            }
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::NotFound),
        }
    }
    let receipt = root.join("seed.json");
    assert!(receipt.symlink_metadata().is_err_and(|error| error.kind() == io::ErrorKind::NotFound), "The bootstrap receipt must use a new path.");

    let input = root.join("connection.json");
    let metadata = input.symlink_metadata().unwrap();
    const MAX_INPUT: u64 = 128 * 1024;
    assert!(metadata.is_file() && ordinary(&metadata) && metadata.len() <= MAX_INPUT, "Use an ordinary bounded public connection fixture.");
    let mut input_bytes = Vec::new();
    fs::File::open(input).unwrap().take(MAX_INPUT + 1).read_to_end(&mut input_bytes).unwrap();
    assert!(input_bytes.len() as u64 <= MAX_INPUT && input_bytes.iter().copied().find(|byte| !byte.is_ascii_whitespace()) == Some(b'{'));
    let Connection { port, ca_pem } = serde_json::from_slice(&input_bytes).expect("Expected public fixture port and CA PEM.");
    assert!(port != 0);

    let endpoint = Endpoint::parse_for(Engine::Postgres, &format!("upgrade_reader@127.0.0.1:{port} upgrade_saved_profile")).unwrap();
    let profile = Profile::new("Upgrade PostgreSQL fixture", endpoint, Some(ca_pem), Environment::Unclassified).unwrap();
    let source = super::super::recovery_runner::job_source(&profile).expect("The fixture must use a supported saved server profile.");
    let folder = root.join("verified backups");
    fs::create_dir(&folder).expect("Create a new disposable backup directory.");
    let folder = folder.canonicalize().unwrap();

    // Metadata only. The orchestrator provisions the password in its isolated account.
    let profiles = Store::open_default().unwrap();
    profiles.save(&profile).unwrap();
    let credential_key = profiles.credential_key(&profile);
    let recovery = jobs::Store::open_default().unwrap();
    let timestamp = jobs::now().unwrap();
    let job = recovery.create(jobs::JobSpec { source, folder, cadence: jobs::Cadence::Daily, enabled: true }, timestamp).unwrap();
    let job = recovery.queue(&job, timestamp).unwrap();
    assert!(job.next_due <= timestamp);

    let mut output = fs::OpenOptions::new().write(true).create_new(true).open(receipt).unwrap();
    serde_json::to_writer(&mut output, &serde_json::json!({"version": 1, "credential_key": credential_key, "job_id": job.id})).unwrap();
    output.write_all(b"\n").unwrap();
    output.sync_all().unwrap();
}

#[test]
fn saved_profile_credential_recovery_survives_process_interruption() {
    for scenario in ["interrupted-save", "committed-save", "interrupted-removal"] {
        let directory = tempfile::Builder::new().prefix(PREFIX).tempdir().unwrap();
        let root = directory.path();
        fs::create_dir(root.join("state")).unwrap();
        fs::create_dir(root.join("vault")).unwrap();
        fs::write(root.join("scenario"), scenario).unwrap();
        fs::write(vault_slot(root, "unrelated-profile", ACCOUNT), UNRELATED).unwrap();

        let mut writer = Probe::start(root, "write");
        writer.wait_for_ready(&root.join("ready"));
        Probe::start(root, "blocked").expect_success();
        writer.stop();

        Probe::start(root, "recover").expect_success();
        Probe::start(root, "verify").expect_success();
        assert_eq!(fs::read(vault_slot(root, "unrelated-profile", ACCOUNT)).unwrap(), UNRELATED);
        assert_eq!(fs::read_dir(root.join("vault")).unwrap().count(), if scenario == "committed-save" { 5 } else { 2 });
    }
}

#[test]
#[ignore = "child process for saved_profile_credential_recovery_survives_process_interruption"]
fn credential_recovery_process_probe() {
    let Some(directory) = std::env::var_os(FIXTURE) else { return };
    let root = Path::new(&directory);
    assert!(root.file_name().unwrap().to_string_lossy().starts_with(PREFIX));
    let scenario = fs::read_to_string(root.join("scenario")).unwrap();
    let store = Store::open_default().expect("open only the disposable catalog");
    match std::env::var(PHASE).unwrap().as_str() {
        "write" => {
            let identity = client_identity::Identity::new("synthetic certificate".into(), "synthetic key".into()).unwrap();
            let endpoint = Endpoint::parse_for(Engine::Postgres, "reader@db.example:5432 disposable").unwrap().with_client_identity(identity).unwrap();
            let profile = Profile::new("Fixture connection", endpoint.without_client_identity(), None, Environment::Unclassified).unwrap();
            let tx = store.transaction().unwrap();
            let intent = tx.stage_save(&profile).unwrap();
            let key = tx.credential_key(&intent);
            let paths = fixture_slots(root, &key, intent.account());
            fs::write(vault_slot(root, &format!("{key}:tls-client-v1:0"), "other-account"), UNRELATED).unwrap();
            // Persist only the scoped key in the fake vault fixture, so parent
            // processes can assert exact item preservation without a host vault.
            fs::write(root.join("fixture-key"), key).unwrap();
            fs::write(&paths[1], SECRET).unwrap();
            match scenario.as_str() {
                "interrupted-save" => {}
                "committed-save" | "interrupted-removal" => {
                    fs::write(&paths[2], SECRET).unwrap();
                    fs::write(&paths[0], SECRET).unwrap();
                    tx.save(&profile).unwrap();
                    if scenario == "interrupted-removal" {
                        assert_eq!(tx.remove_for_cleanup(&profile).unwrap(), intent);
                        fs::remove_file(&paths[0]).unwrap();
                    }
                }
                _ => panic!("unexpected credential interruption fixture"),
            }
            fs::write(root.join("ready"), b"parked").unwrap();
            let mut unexpected = [0];
            io::stdin().read_exact(&mut unexpected).expect_err("parent should terminate the child without releasing its lease");
            drop(tx);
            panic!("parent did not terminate the credential writer");
        }
        "blocked" => {
            assert!(store.transaction().is_err(), "a second process acquired the live credential transaction");
            assert_eq!(store.load().unwrap().len(), usize::from(scenario == "committed-save"));
            let key = fs::read_to_string(root.join("fixture-key")).unwrap();
            assert_eq!(fs::read(&fixture_slots(root, &key, ACCOUNT)[1]).unwrap(), SECRET);
        }
        "recover" => {
            let key = fs::read_to_string(root.join("fixture-key")).unwrap();
            let tx = store.transaction().expect("the dead writer's lease must be released");
            let pending = tx.pending_cleanup().unwrap();
            assert_eq!(pending.len(), usize::from(scenario != "committed-save"));
            for intent in pending {
                assert_eq!(tx.credential_key(&intent), key);
                assert_eq!(intent.mode(), CredentialMode::ClientIdentity);
                assert_eq!(intent.account(), ACCOUNT);
                let cleaned = futures::executor::block_on(saved_identity::sweep_with(&key, async |key: &str| {
                    match fs::remove_file(vault_slot(root, key, intent.account())) {
                        Ok(()) => true,
                        Err(error) => error.kind() == io::ErrorKind::NotFound,
                    }
                }));
                assert!(cleaned);
                tx.finish_cleanup(&intent).unwrap();
            }
        }
        "verify" => {
            let key = fs::read_to_string(root.join("fixture-key")).unwrap();
            let tx = store.transaction().unwrap();
            assert!(tx.pending_cleanup().unwrap().is_empty());
            let profiles = store.load().unwrap();
            assert_eq!(profiles.len(), usize::from(scenario == "committed-save"));
            if let Some(profile) = profiles.first() {
                assert_eq!(store.credential_key(profile), key);
            }
            for slot in fixture_slots(root, &key, ACCOUNT) {
                if scenario == "committed-save" {
                    assert_eq!(fs::read(slot).unwrap(), SECRET);
                } else {
                    assert!(!slot.exists());
                }
            }
            assert_eq!(fs::read(vault_slot(root, &format!("{key}:tls-client-v1:0"), "other-account")).unwrap(), UNRELATED);
            let journal = fs::read(root.join("state/database-postgres/credential-cleanup.json")).unwrap();
            assert!(!journal.windows(SECRET.len()).any(|window| window == SECRET));
        }
        _ => panic!("unexpected credential recovery child phase"),
    }
}

fn fixture_slots(root: &Path, key: &str, account: &str) -> [PathBuf; 3] {
    ["tls-client-v1", "tls-client-v1:0", "tls-client-v1:1"].map(|suffix| vault_slot(root, &format!("{key}:{suffix}"), account))
}

fn vault_slot(root: &Path, key: &str, account: &str) -> PathBuf {
    let name: String = digest(&SHA256, format!("{key}\0{account}").as_bytes()).as_ref().iter().map(|byte| format!("{byte:02x}")).collect();
    root.join("vault").join(name)
}

struct Probe(Child);

impl Probe {
    fn start(root: &Path, phase: &str) -> Self {
        let (_, module) = module_path!().split_once("::").unwrap();
        let test = format!("{module}::credential_recovery_process_probe");
        Self(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &test, "--ignored", "--nocapture"])
                .env(FIXTURE, root)
                .env(PHASE, phase)
                .env("DATAFLECT_STATE_DIR", root.join("state"))
                .env("DATAFLECT_CONFIG_DIR", root.join("config"))
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        )
    }

    fn wait_for_ready(&mut self, path: &Path) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !path.is_file() {
            assert!(self.0.try_wait().unwrap().is_none(), "writer exited before its interruption point");
            assert!(Instant::now() < deadline, "writer did not reach its interruption point");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn expect_success(mut self) {
        assert!(self.wait().success(), "credential recovery subprocess failed");
    }

    fn stop(mut self) {
        self.0.kill().unwrap();
        assert!(!self.wait().success(), "credential writer must be terminated without unwinding");
    }

    fn wait(&mut self) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "credential recovery subprocess timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        if self.0.try_wait().is_ok_and(|status| status.is_none()) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}
