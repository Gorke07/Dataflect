use super::*;

fn endpoint() -> Endpoint {
    Endpoint::from_parts(Engine::Postgres, "audit fixture login", "audit.fixture.example", 5432, "audit fixture database").unwrap()
}

fn legacy_entry(id: u32, outcome: Outcome) -> Entry {
    Entry {
        version: 1,
        id: format!("{id:032x}"),
        operation: Operation::Transfer,
        outcome,
        engine: Engine::Postgres,
        environment: Environment::Staging,
        endpoint_fingerprint: "a".repeat(64),
        started_at_ms: 100 + u64::from(id),
        finished_at_ms: (outcome != Outcome::Started).then_some(200),
    }
}

fn seed_legacy(directory: &Path, entry: &Entry) -> PathBuf {
    let path = directory.join(format!("{}.json", entry.id));
    let mut file = crate::fsutil::create_private(&path).unwrap();
    serde_json::to_writer(&mut file, entry).unwrap();
    file.sync_all().unwrap();
    path
}

fn assert_blocked(directory: &Path) {
    assert_eq!(Journal::open(directory).and_then(|journal| journal.recent()), Err(Unavailable));
    assert!(matches!(Journal::open(directory).and_then(|journal| journal.start(Operation::Import, &endpoint(), Environment::Development)), Err(Unavailable)));
}

#[test]
fn audit_integrity_migrates_exact_legacy_records_and_detects_later_legacy_writes() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path();
    let terminal = legacy_entry(1, Outcome::Unknown);
    let started = legacy_entry(2, Outcome::Started);
    let terminal_path = seed_legacy(directory, &terminal);
    let started_path = seed_legacy(directory, &started);
    let original_terminal = fs::read(&terminal_path).unwrap();
    let original_started = fs::read(&started_path).unwrap();

    assert_eq!(Journal::open(directory).unwrap().recent().unwrap(), [started.clone(), terminal.clone()]);
    let ticket = Journal::open(directory).unwrap().start(Operation::Migration, &endpoint(), Environment::Staging).unwrap();
    let new_id = ticket.started.id.clone();
    assert_eq!(fs::read(directory.join(SEAL_KEY_FILE)).unwrap().len(), 32);
    for file_name in [SEALED_FILE, SEAL_KEY_FILE, SEAL_READY_FILE] {
        let metadata = directory.join(file_name).symlink_metadata().unwrap();
        assert!(metadata.is_file() && is_private(&metadata), "{file_name} must be a private regular file");
    }
    assert_eq!(fs::read(&terminal_path).unwrap(), original_terminal);
    assert_eq!(fs::read(&started_path).unwrap(), original_started);

    ticket.finish(Outcome::Applied).unwrap();
    let reopened = Journal::open(directory).unwrap().recent().unwrap();
    assert_eq!(reopened.len(), 3);
    assert_eq!(reopened[0].id, new_id);
    assert_eq!(reopened[0].outcome, Outcome::Applied);
    assert_eq!(&reopened[1..], &[started, terminal.clone()]);

    let mut rewritten = terminal;
    rewritten.outcome = Outcome::Applied;
    fs::write(&terminal_path, serde_json::to_vec(&rewritten).unwrap()).unwrap();
    assert_blocked(directory);
    fs::write(&terminal_path, original_terminal).unwrap();
    let late_path = seed_legacy(directory, &legacy_entry(3, Outcome::Rejected));
    assert_blocked(directory);
    fs::remove_file(late_path).unwrap();
    assert_eq!(Journal::open(directory).unwrap().recent().unwrap(), reopened);
}

#[test]
fn audit_integrity_rejects_a_valid_json_outcome_edit_and_leaves_it_unmodified() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path();
    let journal = || Journal::open(directory).unwrap();
    journal().start(Operation::SqlWrite, &endpoint(), Environment::Staging).unwrap().finish(Outcome::Applied).unwrap();
    let ticket = journal().start(Operation::RowEdit, &endpoint(), Environment::Staging).unwrap();
    let expected = journal().recent().unwrap();
    let path = directory.join(SEALED_FILE);
    let original = fs::read(&path).unwrap();
    let mut edited = original.clone();
    let applied = br#""outcome":"applied""#;
    let unknown = br#""outcome":"unknown""#;
    let position = edited.windows(applied.len()).position(|value| value == applied).expect("JSON outcome in sealed payload");
    edited[position..position + applied.len()].copy_from_slice(unknown);
    fs::write(&path, &edited).unwrap();

    assert_blocked(directory);
    assert_eq!(ticket.finish(Outcome::Rejected), Err(Unavailable));
    assert_eq!(fs::read(&path).unwrap(), edited);
    fs::write(&path, original).unwrap();
    assert_eq!(journal().recent().unwrap(), expected);
}

#[test]
fn audit_integrity_missing_seal_or_key_blocks_read_and_start_with_valid_v1_on_disk() {
    for missing in [SEALED_FILE, SEAL_KEY_FILE] {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path();
        let retained = legacy_entry(1, Outcome::Applied);
        let retained_path = seed_legacy(directory, &retained);
        let ticket = Journal::open(directory).unwrap().start(Operation::Migration, &endpoint(), Environment::Staging).unwrap();
        let original = fs::read(&retained_path).unwrap();
        assert!(directory.join(SEAL_READY_FILE).is_file());
        fs::remove_file(directory.join(missing)).unwrap();

        assert_blocked(directory);
        assert_eq!(ticket.finish(Outcome::Applied), Err(Unavailable));
        assert_eq!(fs::read(retained_path).unwrap(), original);
        assert!(!directory.join(missing).exists(), "we must not silently create a replacement for {missing}");
        assert!(directory.join(SEAL_READY_FILE).is_file());
    }
}

#[test]
fn audit_integrity_recreates_ready_marker_from_authenticated_snapshot() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path();
    let journal = || Journal::open(directory).unwrap();
    let ticket = journal().start(Operation::Transfer, &endpoint(), Environment::Staging).unwrap();
    let expected = journal().recent().unwrap();
    let marker_path = directory.join(SEAL_READY_FILE);
    let sealed_path = directory.join(SEALED_FILE);
    let key_path = directory.join(SEAL_KEY_FILE);
    let sealed = fs::read(&sealed_path).unwrap();
    let key = fs::read(&key_path).unwrap();
    fs::remove_file(&marker_path).unwrap();
    assert_eq!(journal().recent().unwrap(), expected);
    assert!(marker_path.is_file());
    assert_eq!(fs::read(sealed_path).unwrap(), sealed);
    assert_eq!(fs::read(key_path).unwrap(), key);
    ticket.finish(Outcome::Applied).unwrap();
}

#[test]
fn audit_integrity_finish_requires_the_exact_unfinished_entry() {
    let root = tempfile::tempdir().unwrap();
    let directory = root.path();
    let ticket = Journal::open(directory).unwrap().start(Operation::RowEdit, &endpoint(), Environment::Staging).unwrap();
    let started = ticket.started.clone();
    let journal = Journal::open(directory).unwrap();
    let mut wrong = started.clone();
    wrong.operation = Operation::Transfer;
    assert_eq!(journal.finish(wrong, Outcome::Applied, false), Err(Unavailable));
    assert_eq!(journal.finish(started.clone(), Outcome::Started, false), Err(Unavailable));
    assert_eq!(journal.recent().unwrap().as_slice(), std::slice::from_ref(&started));

    ticket.finish(Outcome::Applied).unwrap();
    let finished = journal.recent().unwrap();
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].id, started.id);
    assert_eq!(finished[0].outcome, Outcome::Applied);
    assert_eq!(journal.finish(started, Outcome::Denied, false), Err(Unavailable));
    assert_eq!(Journal::open(directory).unwrap().recent().unwrap(), finished);
}
