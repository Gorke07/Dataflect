use super::*;

fn profile(name: &str, client_identity: bool) -> Profile {
    let mut endpoint = Endpoint::parse("vault-reader@db.example:5432 accounts").unwrap();
    if client_identity {
        let identity = super::super::client_identity::Identity::new("synthetic certificate".into(), "synthetic key".into()).unwrap();
        endpoint = endpoint.with_client_identity(identity).unwrap().without_client_identity();
    }
    Profile::new(name, endpoint, None, Environment::Unclassified).unwrap()
}

#[test]
fn credential_cleanup_journal_reopens_orphans_and_never_sweeps_published_profiles() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path()).unwrap();
    let interrupted = profile("Interrupted save", true);
    let established = profile("Completed save", false);
    let saved_credential = store.credential_key(&interrupted);

    let (orphan, committed) = {
        let tx = store.transaction().unwrap();
        assert!(tx.pending_cleanup().unwrap().is_empty());
        let orphan = tx.stage_save(&interrupted).unwrap();
        assert!(tx.stage_save(&interrupted).is_err(), "a remaining orphan reserves its ID");
        assert_eq!(tx.credential_key(&orphan), saved_credential);
        assert_eq!(orphan.account(), "vault-reader");
        assert_eq!(orphan.mode(), CredentialMode::ClientIdentity);
        let committed = tx.stage_save(&established).unwrap();
        tx.save(&established).unwrap();
        (orphan, committed)
    };

    let reopened = Store::open(directory.path()).unwrap();
    let tx = reopened.transaction().unwrap();
    assert_eq!(tx.pending_cleanup().unwrap(), std::slice::from_ref(&orphan));
    assert_eq!(reopened.load().unwrap(), std::slice::from_ref(&established));
    assert_eq!(committed.mode(), CredentialMode::Password);
    let removed = tx.remove_for_cleanup(&established).unwrap();
    assert_eq!(removed, committed);
    assert_eq!(tx.credential_key(&removed), reopened.credential_key(&established));
    assert!(reopened.load().unwrap().is_empty());
    drop(tx);

    let tx = reopened.transaction().unwrap();
    assert_eq!(tx.pending_cleanup().unwrap(), [orphan.clone(), removed.clone()]);
    tx.finish_cleanup(&removed).unwrap();
    tx.finish_cleanup(&removed).unwrap();
    assert_eq!(tx.pending_cleanup().unwrap(), std::slice::from_ref(&orphan));
    tx.finish_cleanup(&orphan).unwrap();
    assert!(tx.pending_cleanup().unwrap().is_empty());
}

#[test]
fn credential_cleanup_guard_blocks_other_catalog_writers_and_stale_removal() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path()).unwrap();
    let saved = profile("Saved", false);
    let different = profile("Unpublished", false);
    store.save(&saved).unwrap();
    let peer = Store::open(directory.path()).unwrap();

    let tx = store.transaction().unwrap();
    assert!(peer.transaction().is_err());
    assert!(peer.save(&different).is_err());
    assert!(peer.remove(&saved).is_err());
    let mut stale = saved.clone();
    stale.name = "Stale".into();
    assert!(tx.remove_for_cleanup(&stale).is_err());
    assert!(tx.pending_cleanup().unwrap().is_empty());
    assert_eq!(peer.load().unwrap(), [saved]);
    drop(tx);
    assert!(peer.transaction().is_ok());
}

#[test]
fn credential_cleanup_refuses_malformed_oversize_and_duplicate_records() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path()).unwrap();
    let candidate = profile("Candidate", false);
    let intent = CleanupIntent::for_profile(&candidate);
    let valid = serde_json::to_string(&intent).unwrap();
    let path = directory.path().join(CLEANUP_NAME);
    let tx = store.transaction().unwrap();
    for bad in [
        format!(r#"{{"version":1,"intents":[{valid},{valid}]}}"#),
        format!(r#"{{"version":1,"intents":[{}]}}"#, valid.replace("vault-reader", "\\u0000")),
        format!(r#"{{"version":2,"intents":[{valid}]}}"#),
        format!(r#"[1,[{valid}]]"#),
        format!(r#"{{"version":1,"intents":[["{}","postgres","vault-reader","password"]]}}"#, candidate.id()),
        format!(r#"{{"version":1,"intents":[{valid}],"secret":"invalid"}}"#),
        " ".repeat(MAX_CLEANUP_BYTES as usize + 1),
    ] {
        crate::fsutil::write_private(&path, &bad).unwrap();
        assert!(tx.pending_cleanup().is_err());
        assert!(tx.stage_save(&candidate).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), bad);
    }

    let mut intents = Vec::new();
    for index in 0..MAX_CLEANUP_INTENTS {
        let mut intent = intent.clone();
        intent.profile_id = format!("{index:032x}");
        intents.push(intent);
    }
    tx.write_intents(intents).unwrap();
    assert_eq!(tx.pending_cleanup().unwrap().len(), MAX_CLEANUP_INTENTS);
    assert!(tx.stage_save(&candidate).is_err());
}

#[cfg(unix)]
#[test]
fn credential_cleanup_does_not_follow_links_or_change_legacy_catalog() {
    let directory = tempfile::tempdir().unwrap();
    let store = Store::open(directory.path()).unwrap();
    let candidate = profile("Candidate", false);
    let legacy = directory.path().join(CATALOG_NAME);
    let legacy_data = br#"{"version":1,"profiles":[]}"#;
    crate::fsutil::write_private(&legacy, legacy_data).unwrap();
    let outside = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(outside.path(), br#"{"version":1,"intents":[]}"#).unwrap();
    std::os::unix::fs::symlink(outside.path(), directory.path().join(CLEANUP_NAME)).unwrap();
    let tx = store.transaction().unwrap();
    assert!(tx.pending_cleanup().is_err());
    assert!(tx.stage_save(&candidate).is_err());
    assert_eq!(std::fs::read(outside.path()).unwrap(), br#"{"version":1,"intents":[]}"#);
    assert_eq!(std::fs::read(legacy).unwrap(), legacy_data);
}
