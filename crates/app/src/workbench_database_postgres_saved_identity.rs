//! Store a client TLS identity only in the operating system's credential store.

use ring::digest::{SHA256, digest};

use super::super::{
    client_identity::{Identity, MAX_CERTIFICATE_BYTES, MAX_PRIVATE_KEY_BYTES},
    profiles::Profile,
};

// Leave room below the Windows generic credential blob limit, including on
// accounts whose certificate chain cannot fit in a single credential.
const PART_BYTES: usize = 2048;
const PASSWORD_BYTES: usize = 4 * 1024;
const BUNDLE_BYTES: usize = PASSWORD_BYTES + MAX_CERTIFICATE_BYTES + MAX_PRIVATE_KEY_BYTES + 2;
const MANIFEST_BYTES: usize = 1 + 4 + 32 + 32;
const VERSION: u8 = 1;

struct Manifest {
    size: usize,
    checksum: [u8; 32],
}

impl Manifest {
    fn encode(payload: &[u8], scope: &[u8; 32]) -> [u8; MANIFEST_BYTES] {
        let mut bytes = [0; MANIFEST_BYTES];
        bytes[0] = VERSION;
        bytes[1..5].copy_from_slice(&(payload.len() as u32).to_be_bytes());
        bytes[5..37].copy_from_slice(scope);
        bytes[37..].copy_from_slice(digest(&SHA256, payload).as_ref());
        bytes
    }

    fn decode(bytes: &[u8], scope: &[u8; 32]) -> Option<Self> {
        if bytes.len() != MANIFEST_BYTES || bytes[0] != VERSION || &bytes[5..37] != scope {
            return None;
        }
        let size = u32::from_be_bytes(bytes[1..5].try_into().ok()?) as usize;
        (1..=BUNDLE_BYTES).contains(&size).then_some(Self { size, checksum: bytes[37..].try_into().ok()? })
    }

    fn parts(&self) -> usize {
        self.size.div_ceil(PART_BYTES)
    }

    fn unpack(&self, payload: &[u8]) -> Option<(String, Identity)> {
        if payload.len() != self.size || digest(&SHA256, payload).as_ref() != self.checksum {
            return None;
        }
        let mut fields = std::str::from_utf8(payload).ok()?.split('\0');
        let password = fields.next()?;
        let certificate = fields.next()?;
        let key = fields.next()?;
        if fields.next().is_some() || password.len() > PASSWORD_BYTES {
            return None;
        }
        Some((password.to_owned(), Identity::new(certificate.to_owned(), key.to_owned())?))
    }
}

fn pack(password: &str, identity: &Identity) -> Option<Vec<u8>> {
    if password.len() > PASSWORD_BYTES || password.contains('\0') {
        return None;
    }
    let mut bytes = Vec::with_capacity(password.len() + identity.certificate().len() + identity.private_key().len() + 2);
    bytes.extend_from_slice(password.as_bytes());
    bytes.push(0);
    bytes.extend_from_slice(identity.certificate().as_bytes());
    bytes.push(0);
    bytes.extend_from_slice(identity.private_key().as_bytes());
    (bytes.len() <= BUNDLE_BYTES).then_some(bytes)
}

fn scope(key: &str, profile: &Profile) -> Option<[u8; 32]> {
    // Endpoint serialization contains only the required identity digest, not
    // runtime certificate or key material. Include trust and the vaulted ID.
    let metadata = serde_json::to_vec(&(key, &profile.endpoint, &profile.ca)).ok()?;
    digest(&SHA256, &metadata).as_ref().try_into().ok()
}

fn manifest_key(key: &str) -> String {
    format!("{key}:tls-client-v1")
}

fn part_key(key: &str, index: usize) -> String {
    format!("{key}:tls-client-v1:{index}")
}

fn account_bytes((account, bytes): (String, Vec<u8>), user: &str) -> Option<Vec<u8>> {
    (account == user).then_some(bytes)
}

async fn read_part(key: &str, cx: &mut gpui::AsyncApp) -> Option<(String, Vec<u8>)> {
    cx.update(|cx| cx.read_credentials(key)).ok()?.await.ok()?
}

async fn write_part(key: &str, user: &str, bytes: &[u8], cx: &mut gpui::AsyncApp) -> bool {
    match cx.update(|cx| cx.write_credentials(key, user, bytes)) {
        Ok(write) => write.await.is_ok(),
        Err(_) => false,
    }
}

pub(super) async fn read(key: &str, profile: &Profile, cx: &mut gpui::AsyncApp) -> Option<(String, Identity)> {
    read_with(key, profile, async |name| read_part(name, cx).await).await
}

async fn read_with(key: &str, profile: &Profile, mut read: impl AsyncFnMut(&str) -> Option<(String, Vec<u8>)>) -> Option<(String, Identity)> {
    let user = &profile.endpoint.user;
    let metadata = account_bytes(read(&manifest_key(key)).await?, user)?;
    let manifest = Manifest::decode(&metadata, &scope(key, profile)?)?;
    let mut payload = Vec::with_capacity(manifest.size);
    for index in 0..manifest.parts() {
        let bytes = account_bytes(read(&part_key(key, index)).await?, user)?;
        let expected = (manifest.size - payload.len()).min(PART_BYTES);
        if bytes.len() != expected {
            return None;
        }
        payload.extend_from_slice(&bytes);
    }
    manifest.unpack(&payload)
}

pub(super) async fn write(key: &str, profile: &Profile, password: &str, identity: &Identity, cx: &mut gpui::AsyncApp) -> Option<()> {
    let payload = pack(password, identity)?;
    let manifest = Manifest::encode(&payload, &scope(key, profile)?);
    let user = &profile.endpoint.user;
    for (index, bytes) in payload.chunks(PART_BYTES).enumerate() {
        if !write_part(&part_key(key, index), user, bytes, cx).await {
            return None;
        }
    }
    write_part(&manifest_key(key), user, &manifest, cx).await.then_some(())
}

pub(super) async fn sweep_with(key: &str, mut delete: impl AsyncFnMut(&str) -> bool) -> bool {
    // An interrupted save can leave shards even if the manifest was never published.
    let mut removed = delete(&manifest_key(key)).await;
    for index in 0..BUNDLE_BYTES.div_ceil(PART_BYTES) {
        removed &= delete(&part_key(key, index)).await;
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::super::super::{Endpoint, Engine, profiles::Environment};
    use super::*;

    #[test]
    fn client_identity_vault_manifest_binds_scope_and_exact_bounded_shards() {
        let certificate = "cert".repeat(6000);
        let key = "key".repeat(3800);
        let identity = Identity::new(certificate.clone(), key.clone()).unwrap();
        let payload = pack("", &identity).unwrap();
        let scope = [7; 32];
        let mut metadata = Manifest::encode(&payload, &scope);
        let manifest = Manifest::decode(&metadata, &scope).unwrap();
        assert!(manifest.parts() > 1);
        assert_eq!(payload.chunks(PART_BYTES).count(), manifest.parts());
        assert!(payload.chunks(PART_BYTES).all(|part| part.len() <= 2048));
        assert!(Manifest::decode(&metadata, &[8; 32]).is_none());
        assert!(manifest.unpack(&payload[..payload.len() - 1]).is_none());
        let mut altered = payload.clone();
        altered[1] ^= 1;
        assert!(manifest.unpack(&altered).is_none());
        let (password, restored) = manifest.unpack(&payload).unwrap();
        assert!(password.is_empty());
        assert!(restored.certificate() == certificate);
        assert!(restored.private_key() == key);
        metadata[1..5].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(Manifest::decode(&metadata, &scope).is_none());
        assert!(pack("forbidden\0password", &identity).is_none());
        assert!(pack(&"x".repeat(PASSWORD_BYTES + 1), &identity).is_none());
        assert_ne!(manifest_key("fixture"), part_key("fixture", 0));
    }

    #[test]
    fn client_identity_vault_scope_binds_the_endpoint_account_and_profile_key() {
        let identity = Identity::new("certificate fixture".into(), "private key fixture".into()).unwrap();
        let endpoint = Endpoint::parse_for(Engine::Postgres, "reader@db.example:5432 db").unwrap().with_client_identity(identity).unwrap();
        let profile = Profile::new("Vault binding", endpoint.clone().without_client_identity(), None, Environment::Unclassified).unwrap();
        let original = scope("first-key", &profile).unwrap();
        assert_ne!(scope("second-key", &profile).unwrap(), original);
        let mut changed = profile.clone();
        changed.endpoint.host = "different.example".into();
        assert_ne!(scope("first-key", &changed).unwrap(), original);
        changed.endpoint = endpoint;
        assert_eq!(scope("first-key", &changed).unwrap(), original, "runtime secret material must not enter the serialized binding");
        changed.endpoint.user = "different-account".into();
        assert_ne!(scope("first-key", &changed).unwrap(), original);
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "creates a private scratch macOS keychain"]
    fn client_identity_vault_round_trips_in_scoped_macos_keychain() {
        let directory = tempfile::tempdir().unwrap();
        let certificate = "synthetic certificate\n".repeat(120);
        let private_key = "synthetic private key\n".repeat(120);
        let identity = Identity::new(certificate, private_key).unwrap();
        let endpoint = Endpoint::parse_for(Engine::Postgres, "reader@db.example:5432 db").unwrap().with_client_identity(identity.clone()).unwrap();
        let profile = Profile::new("Scoped vault", endpoint.without_client_identity(), None, Environment::Unclassified).unwrap();
        let keychain = gpui::MacCredentialFixture::create(directory.path(), profile.id()).expect("create only an explicitly scoped keychain");
        let payload = pack("synthetic-password", &identity).unwrap();
        assert!(payload.len() > 2 * PART_BYTES);

        for case in ["matching", "missing", "mixed", "wrong-account"] {
            let key = format!("synthetic-native-vault:{}:{case}", profile.id());
            let manifest = Manifest::encode(&payload, &scope(&key, &profile).unwrap());
            keychain.insert(&manifest_key(&key), &profile.endpoint.user, &manifest).unwrap();
            keychain.insert(&key, &profile.endpoint.user, b"must-not-be-used").unwrap();
            for (index, bytes) in payload.chunks(PART_BYTES).enumerate() {
                if index == 1 && case == "missing" {
                    continue;
                }
                let mut alternate = Vec::new();
                let bytes = if index == 1 && case == "mixed" {
                    alternate.extend_from_slice(bytes);
                    alternate[0] ^= 1;
                    alternate.as_slice()
                } else {
                    bytes
                };
                let account = if index == 1 && case == "wrong-account" { "wrong-account" } else { &profile.endpoint.user };
                keychain.insert(&part_key(&key, index), account, bytes).unwrap();
            }
            let result = futures::executor::block_on(read_with(&key, &profile, async |name| keychain.read(name).unwrap()));
            if case == "matching" {
                let (password, restored) = result.expect("load scoped real credential shards");
                assert!(password == "synthetic-password");
                assert!(restored.private_key() == identity.private_key());
                assert!(restored.certificate() == identity.certificate());
            } else {
                assert!(result.is_none(), "{case} shards must not authenticate or fall back to a plain password");
            }
            let swept = futures::executor::block_on(sweep_with(&key, async |target| keychain.delete(target, &profile.endpoint.user).is_ok()));
            assert!(swept, "already absent {case} shards must not prevent cleanup");
            assert!(keychain.read(&manifest_key(&key)).unwrap().is_none());
            for index in 0..payload.chunks(PART_BYTES).count() {
                let remaining = keychain.read(&part_key(&key, index)).unwrap();
                if index == 1 && case == "wrong-account" {
                    assert_eq!(remaining.unwrap().0, "wrong-account");
                } else {
                    assert!(remaining.is_none(), "cleanup must clear {case} shard {index}");
                }
            }
            assert!(keychain.read(&key).unwrap().is_some(), "the certificate sweep must be limited to manifest and shards");
        }
        drop(keychain);
        directory.close().expect("remove only the scratch keychain");
    }

    #[cfg(windows)]
    mod windows_vault {
        use super::*;
        use windows::Win32::Foundation::ERROR_NOT_FOUND;
        use windows::Win32::Security::Credentials::{
            CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW, CredDeleteW, CredFree, CredReadW, CredWriteW,
        };
        use windows::core::{PCWSTR, PWSTR};

        const OPT_IN: &str = "DATAFLECT_TEST_WINDOWS_CLIENT_IDENTITY_VAULT";

        #[test]
        #[ignore = "uses Credential Manager under a disposable Windows account"]
        fn password_vault_replaces_exact_record_in_disposable_windows_credential_store() {
            use std::cell::Cell;
            use std::rc::Rc;
            use std::time::Duration;

            use crate::workbench::database_glue::postgres::profiles::Store;

            assert_eq!(std::env::var(OPT_IN).as_deref(), Ok("1"), "run only with the disposable Windows vault fixture");
            let directory = tempfile::tempdir().unwrap();
            let store = Store::open_for_test(directory.path()).unwrap();
            let endpoint = Endpoint::parse_for(Engine::Postgres, "reader@db.example:5432 db").unwrap();
            let profile = Profile::new("Disposable Windows password", endpoint.clone(), None, Environment::Unclassified).unwrap();
            let sibling = Profile::new("Unrelated Windows password", endpoint, None, Environment::Unclassified).unwrap();
            let key = store.credential_key(&profile);
            let sibling_key = store.credential_key(&sibling);
            assert_ne!(key, sibling_key);

            let account = profile.endpoint.user;
            const OLD: &[u8] = b"temporary-old-password";
            const NEW: &[u8] = " temporary-new-çağrı ".as_bytes();
            const SIBLING: &[u8] = b"unrelated-password";
            let mut vault = ScratchCredentials::default();
            vault.insert(&key, &account, OLD);
            vault.insert(&sibling_key, &account, SIBLING);
            let read = |key: &str| {
                futures::executor::block_on(gpui::read_credentials_noninteractive(key)).expect("read real Windows credential").expect("test credential")
            };
            let (stored_account, stored_password) = read(&key);
            assert!(stored_account == account && stored_password == OLD, "the original exact credential must be readable");

            let result = Rc::new(Cell::new(None));
            let complete = result.clone();
            let write_key = key.clone();
            let write_account = account.clone();
            gpui::Application::headless().run(move |cx| {
                // Use the same platform writer as the explicit password update action.
                let write = cx.write_credentials(&write_key, &write_account, NEW);
                cx.spawn(async move |cx| {
                    complete.set(Some(write.await));
                    let _ = cx.update(|cx| cx.quit());
                })
                .detach();
                let timeout = cx.background_executor().timer(Duration::from_secs(10));
                cx.spawn(async move |cx| {
                    timeout.await;
                    let _ = cx.update(|cx| cx.quit());
                })
                .detach();
            });
            result.take().expect("the native credential write completed before the timeout").expect("replace the real Windows credential");

            let (stored_account, stored_password) = read(&key);
            assert!(stored_account == account && stored_password == NEW, "the exact new credential must be readable under the existing key");
            let (stored_account, stored_password) = read(&sibling_key);
            assert!(stored_account == account && stored_password == SIBLING, "a second saved profile sharing the endpoint must remain unchanged");
            futures::executor::block_on(gpui::delete_credentials_noninteractive(&key, &account)).expect("remove the exact replaced credential");
            assert!(missing(&target_name(&key)) && !missing(&target_name(&sibling_key)));
            vault.finish();
        }

        #[test]
        #[ignore = "uses Credential Manager under a disposable Windows account"]
        fn client_identity_vault_round_trips_in_disposable_windows_credential_store() {
            assert_eq!(std::env::var(OPT_IN).as_deref(), Ok("1"), "run only with the disposable Windows vault fixture");
            let directory = tempfile::tempdir().unwrap();
            let scope_path = directory.path().canonicalize().unwrap();
            let identity = Identity::new("synthetic certificate\n".repeat(120), "synthetic private key\n".repeat(120)).unwrap();
            let endpoint = Endpoint::parse_for(Engine::Postgres, "reader@db.example:5432 db")
                .unwrap()
                .with_client_identity(identity.clone())
                .unwrap()
                .without_client_identity();
            let profile = Profile::new("Disposable Windows vault", endpoint, None, Environment::Unclassified).unwrap();
            let key_prefix = crate::ext_accounts::profile_key(&format!("dataflect-native-postgres:{}", profile.id()), Some(&scope_path));
            let payload = pack("synthetic-password", &identity).unwrap();
            assert!(payload.len() > 2 * PART_BYTES);
            let mut vault = ScratchCredentials::default();
            for case in ["matching", "missing", "mixed", "wrong-account"] {
                let key = format!("{key_prefix}:{case}");
                let manifest = Manifest::encode(&payload, &scope(&key, &profile).unwrap());
                vault.insert(&manifest_key(&key), &profile.endpoint.user, &manifest);
                vault.insert(&key, &profile.endpoint.user, b"password-only-fixture");
                for (index, bytes) in payload.chunks(PART_BYTES).enumerate() {
                    if index == 1 && case == "missing" {
                        continue;
                    }
                    let mut alternate = Vec::new();
                    let bytes = if index == 1 && case == "mixed" {
                        alternate.extend_from_slice(bytes);
                        alternate[0] ^= 1;
                        alternate.as_slice()
                    } else {
                        bytes
                    };
                    let account = if index == 1 && case == "wrong-account" { "wrong-account" } else { &profile.endpoint.user };
                    vault.insert(&part_key(&key, index), account, bytes);
                }
                let result =
                    futures::executor::block_on(read_with(&key, &profile, async |name| gpui::read_credentials_noninteractive(name).await.ok().flatten()));
                if case == "matching" {
                    let (password, restored) = result.expect("load the exact Windows Credential Manager shards");
                    assert!(password == "synthetic-password");
                    assert!(restored.certificate() == identity.certificate());
                    assert!(restored.private_key() == identity.private_key());
                    assert!(profile.endpoint.clone().with_client_identity(restored).is_some());
                } else {
                    assert!(result.is_none(), "{case} shards must not hydrate or fall back to a password");
                }
                assert!(futures::executor::block_on(sweep_with(&key, async |target| {
                    gpui::delete_credentials_noninteractive(target, &profile.endpoint.user).await.is_ok()
                })));
                assert!(missing(&target_name(&manifest_key(&key))));
                for index in 0..payload.chunks(PART_BYTES).count() {
                    let part = part_key(&key, index);
                    if index == 1 && case == "wrong-account" {
                        let remaining = futures::executor::block_on(gpui::read_credentials_noninteractive(&part)).unwrap().unwrap();
                        assert_eq!(remaining.0, "wrong-account");
                    } else {
                        assert!(missing(&target_name(&part)), "cleanup must clear {case} shard {index}");
                    }
                }
                assert!(!missing(&target_name(&key)), "certificate cleanup must leave the base record alone");
            }
            vault.finish();
        }

        #[derive(Default)]
        struct ScratchCredentials {
            targets: Vec<Vec<u16>>,
        }

        impl ScratchCredentials {
            fn insert(&mut self, name: &str, account: &str, bytes: &[u8]) {
                assert!(bytes.len() <= CRED_MAX_CREDENTIAL_BLOB_SIZE as usize);
                let target = target_name(name);
                assert!(missing(&target), "test credential target already exists");
                self.targets.push(target);
                let target = self.targets.last_mut().unwrap();
                let mut username: Vec<_> = account.encode_utf16().chain([0]).collect();
                let credential = CREDENTIALW {
                    Type: CRED_TYPE_GENERIC,
                    TargetName: PWSTR(target.as_mut_ptr()),
                    UserName: PWSTR(username.as_mut_ptr()),
                    CredentialBlob: bytes.as_ptr().cast_mut(),
                    CredentialBlobSize: bytes.len() as u32,
                    Persist: CRED_PERSIST_LOCAL_MACHINE,
                    ..CREDENTIALW::default()
                };
                // SAFETY: The record and every buffer it references remain live throughout the call.
                unsafe { CredWriteW(&credential, 0) }.expect("write a synthetic Windows credential");
            }

            fn finish(mut self) {
                for target in &self.targets {
                    delete(target).expect("delete the exact synthetic Windows credential");
                    assert!(missing(target), "test credential remained after deletion");
                }
                self.targets.clear();
            }
        }

        fn target_name(name: &str) -> Vec<u16> {
            format!("zed:url={name}").encode_utf16().chain([0]).collect()
        }

        impl Drop for ScratchCredentials {
            fn drop(&mut self) {
                for target in &self.targets {
                    let _ = delete(target);
                }
            }
        }

        fn delete(target: &[u16]) -> windows::core::Result<()> {
            // SAFETY: Targets are synthetic NUL-terminated strings created and retained by the fixture.
            match unsafe { CredDeleteW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, None) } {
                Err(error) if error.code() == ERROR_NOT_FOUND.to_hresult() => Ok(()),
                result => result,
            }
        }

        fn missing(target: &[u16]) -> bool {
            let mut record = std::ptr::null_mut();
            // SAFETY: Target is NUL-terminated and the result pointer is live and writable.
            match unsafe { CredReadW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, None, &mut record) } {
                Err(error) if error.code() == ERROR_NOT_FOUND.to_hresult() => true,
                Err(error) => panic!("could not inspect the synthetic Windows credential target: {error}"),
                Ok(()) => {
                    if !record.is_null() {
                        // SAFETY: A successful CredReadW allocated the returned record.
                        unsafe { CredFree(record.cast()) };
                    }
                    false
                }
            }
        }
    }
}
