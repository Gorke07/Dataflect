//! Device-managed configuration and direct HTTPS for native write audit delivery.

use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ext_net::direct_https::{DirectHttps, Request};
use ring::digest::{Context, SHA256};
use serde::Deserialize;

use super::super::policy;
use super::wire::{Envelope, Head};

const CONFIG_BYTES: u64 = 64 * 1024;
const CONFIG_FILE: &str = "database-audit-delivery.json";
const KEYCHAIN_PREFIX: &str = "dataflect-database-audit-delivery-v1:";
const CREDENTIAL_TIMEOUT: Duration = Duration::from_secs(3);
const HEAD_ROUTE: &str = "/v1/audit/head";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in super::super) struct Unavailable;

pub(in super::super) enum EnrollmentCheckError {
    Credential,
    Collector,
}

pub(in super::super) struct Config {
    client: DirectHttps,
    installation: String,
    binding: String,
    credential: Credential,
}

enum Credential {
    Store(String),
    #[cfg(test)]
    Fixture(String),
}

impl Config {
    pub(in super::super) fn read() -> Result<Option<Self>, Unavailable> {
        let path = policy::system_path().ok_or(Unavailable)?.with_file_name(CONFIG_FILE);
        read_config(&path)?.as_deref().map(Self::decode).transpose()
    }

    pub(in super::super) fn validate_document(reader: impl Read) -> Result<(), Unavailable> {
        let mut content = Vec::new();
        reader.take(CONFIG_BYTES + 1).read_to_end(&mut content).map_err(|_| Unavailable)?;
        Self::decode(&content).map(|_| ())
    }

    fn decode(content: &[u8]) -> Result<Self, Unavailable> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Document {
            version: u8,
            url: String,
            installation: String,
            credential: String,
            ca_pem: String,
        }
        // Serde's struct deserializer can also accept positional arrays. The
        // installed document must have the same object shape as admin tooling.
        if content.len() as u64 > CONFIG_BYTES || content.trim_ascii_start().first() != Some(&b'{') {
            return Err(Unavailable);
        }
        let document = serde_json::from_slice::<Document>(content).map_err(|_| Unavailable)?;
        if document.version != 1
            || document.credential.is_empty()
            || document.credential.len() > 64
            || !document.credential.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
        {
            return Err(Unavailable);
        }
        let credential = Credential::Store(format!("{KEYCHAIN_PREFIX}{}", document.credential));
        Self::new(&document.url, document.installation, &document.ca_pem, credential)
    }

    fn new(url: &str, installation: String, ca_pem: &str, credential: Credential) -> Result<Self, Unavailable> {
        if !is_hex(installation.as_bytes(), 32) || ca_pem.len() as u64 > CONFIG_BYTES {
            return Err(Unavailable);
        }
        let client = DirectHttps::new(url, ca_pem).map_err(|_| Unavailable)?;
        let mut binding = Context::new(&SHA256);
        binding.update(b"codeyard-database-audit-delivery-binding-v1\0");
        binding.update(client.origin().as_bytes());
        binding.update(b"\0");
        binding.update(installation.as_bytes());
        let binding = super::hex(binding.finish().as_ref());
        Ok(Self { client, installation, binding, credential })
    }

    #[cfg(test)]
    pub(in super::super) fn from_fixture(url: &str, installation: &str, ca_pem: &str, token: &str) -> Result<Self, Unavailable> {
        if !is_hex(token.as_bytes(), 64) {
            return Err(Unavailable);
        }
        Self::new(url, installation.to_owned(), ca_pem, Credential::Fixture(token.to_owned()))
    }

    pub(in super::super) fn installation(&self) -> &str {
        &self.installation
    }

    pub(in super::super) fn binding(&self) -> String {
        self.binding.clone()
    }

    pub(in super::super) fn head(&self) -> Result<Head, Unavailable> {
        self.request(HEAD_ROUTE, Request::Get)
    }

    pub(in super::super) fn check_enrollment(&self) -> Result<(), EnrollmentCheckError> {
        let token = self.token().map_err(|_| EnrollmentCheckError::Credential)?;
        self.request_authenticated(HEAD_ROUTE, Request::Get, &token).map(|_| ()).map_err(|_| EnrollmentCheckError::Collector)
    }

    pub(in super::super) fn heartbeat(&self) -> Result<Head, Unavailable> {
        self.request("/v1/audit/heartbeat", Request::Post)
    }

    pub(in super::super) fn send(&self, envelope: &Envelope) -> Result<Head, Unavailable> {
        if envelope.installation != self.installation {
            return Err(Unavailable);
        }
        let json = serde_json::to_vec(envelope).map_err(|_| Unavailable)?;
        let ack = self.request("/v1/audit/events", Request::PostJson(json))?;
        if ack != envelope.head() {
            return Err(Unavailable);
        }
        Ok(ack)
    }

    fn request(&self, path: &str, request: Request) -> Result<Head, Unavailable> {
        self.request_authenticated(path, request, &self.token()?)
    }

    fn token(&self) -> Result<String, Unavailable> {
        match &self.credential {
            Credential::Store(key) => read_token(key, &self.installation),
            #[cfg(test)]
            Credential::Fixture(token) => Ok(token.clone()),
        }
    }

    fn request_authenticated(&self, path: &str, request: Request, token: &str) -> Result<Head, Unavailable> {
        static RUNTIME: OnceLock<Result<tokio::runtime::Runtime, Unavailable>> = OnceLock::new();
        let runtime = RUNTIME
            .get_or_init(|| tokio::runtime::Builder::new_current_thread().enable_all().max_blocking_threads(2).build().map_err(|_| Unavailable))
            .as_ref()
            .map_err(|_| Unavailable)?;
        let response = runtime.block_on(self.client.request(path, &self.installation, token, request));
        let head: Head = serde_json::from_slice(&response.map_err(|_| Unavailable)?).map_err(|_| Unavailable)?;
        if !head.valid_for(&self.installation) {
            return Err(Unavailable);
        }
        Ok(head)
    }
}

fn read_token(key: &str, installation: &str) -> Result<String, Unavailable> {
    // The noninteractive OS lookup may block in a system call. Allow one such
    // worker and refuse new attempts until a timed-out lookup actually returns.
    static LOOKUP_ACTIVE: AtomicBool = AtomicBool::new(false);
    struct Lookup;
    impl Drop for Lookup {
        fn drop(&mut self) {
            LOOKUP_ACTIVE.store(false, Ordering::Release);
        }
    }

    if LOOKUP_ACTIVE.swap(true, Ordering::Acquire) {
        return Err(Unavailable);
    }
    let lookup = Lookup;
    let key = key.to_owned();
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("database-audit-credential".into())
        .spawn(move || {
            let _lookup = lookup;
            let _ = send.send(futures::executor::block_on(gpui::read_credentials_noninteractive(&key)));
        })
        .map_err(|_| Unavailable)?;
    let (account, secret) = receive.recv_timeout(CREDENTIAL_TIMEOUT).map_err(|_| Unavailable)?.map_err(|_| Unavailable)?.ok_or(Unavailable)?;
    validate_token(&account, secret, installation)
}

fn validate_token(account: &str, secret: Vec<u8>, installation: &str) -> Result<String, Unavailable> {
    if account != installation || !is_hex(&secret, 64) {
        return Err(Unavailable);
    }
    String::from_utf8(secret).map_err(|_| Unavailable)
}

fn is_hex(value: &[u8], len: usize) -> bool {
    value.len() == len && value.iter().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn read_config(path: &Path) -> Result<Option<Vec<u8>>, Unavailable> {
    super::super::device_file::read(path, CONFIG_BYTES).map_err(|_| Unavailable)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE_INSTALLATION: &str = "0123456789abcdef0123456789abcdef";

    fn device_document(version: u8, credential: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "version": version,
            "url": "https://audit.example.test",
            "installation": FIXTURE_INSTALLATION,
            "credential": credential,
            "ca_pem": include_str!("../../ext-net/testdata/ca.pem"),
        }))
        .unwrap()
    }

    #[test]
    fn device_config_rejects_unknown_unversioned_or_credential_fields() {
        let ca = include_str!("../../ext-net/testdata/ca.pem");
        for (version, credential) in [(2, "valid"), (1, ""), (1, "bad:reference"), (1, "upperCase")] {
            assert!(Config::decode(&device_document(version, credential)).is_err());
        }
        let valid = Config::decode(&device_document(1, "good-reference")).unwrap();
        assert_eq!(valid.installation(), FIXTURE_INSTALLATION);
        assert!(matches!(valid.credential, Credential::Store(key) if key == "dataflect-database-audit-delivery-v1:good-reference"));
        let mut document: serde_json::Value = serde_json::from_slice(&device_document(1, "valid")).unwrap();
        document["token"] = serde_json::Value::String("misplaced".into());
        assert!(Config::decode(&serde_json::to_vec(&document).unwrap()).is_err());
        assert!(Config::from_fixture("https://audit.example.test", FIXTURE_INSTALLATION, ca, "short").is_err());
    }

    #[test]
    fn device_document_validation_reuses_runtime_parser_and_caps_input() {
        let valid = device_document(1, "valid");
        assert_eq!(Config::validate_document(valid.as_slice()), Ok(()));
        let mut excess = valid.clone();
        // Trailing JSON whitespace is permitted within the size limit only.
        excess.resize(CONFIG_BYTES as usize + 1, b' ');
        assert_eq!(Config::validate_document(excess.as_slice()), Err(Unavailable));
        assert_eq!(Config::validate_document(device_document(2, "valid").as_slice()), Err(Unavailable));
    }

    #[test]
    fn device_document_requires_a_json_object_and_rejects_duplicate_fields() {
        let document = device_document(1, "valid");
        let fields: serde_json::Value = serde_json::from_slice(&document).unwrap();
        let positional =
            serde_json::to_vec(&serde_json::json!([fields["version"], fields["url"], fields["installation"], fields["credential"], fields["ca_pem"],]))
                .unwrap();
        assert_eq!(Config::validate_document(positional.as_slice()), Err(Unavailable));

        let mut duplicate = br#"{"version":1,"#.to_vec();
        duplicate.extend_from_slice(&document[1..]);
        assert_eq!(Config::validate_document(duplicate.as_slice()), Err(Unavailable));

        let mut padded = b"\n\t ".to_vec();
        padded.extend_from_slice(&document);
        assert_eq!(Config::validate_document(padded.as_slice()), Ok(()));
    }

    #[test]
    fn device_document_accepts_only_public_pem_certificates() {
        let mut document: serde_json::Value = serde_json::from_slice(&device_document(1, "valid")).unwrap();
        let ca = include_str!("../../ext-net/testdata/ca.pem").trim_end();
        document["ca_pem"] = format!(" \t{}\r\n\t{ca} ", ca.replace('\n', "\r\n")).into();
        assert_eq!(Config::validate_document(serde_json::to_vec(&document).unwrap().as_slice()), Ok(()));

        let key = "-----BEGIN PRIVATE KEY-----\nYQ==\n-----END PRIVATE KEY-----";
        for pem in [format!("{ca}\n{key}"), format!("{key}\n{ca}"), format!("{ca}\nUnexpected text")] {
            document["ca_pem"] = pem.into();
            assert_eq!(Config::validate_document(serde_json::to_vec(&document).unwrap().as_slice()), Err(Unavailable));
        }
    }

    #[test]
    fn device_document_requires_a_valid_dns_collector_name() {
        let mut document: serde_json::Value = serde_json::from_slice(&device_document(1, "valid")).unwrap();
        for url in ["https://localhost:9443", "https://Audit-Lab.Example.Test.:443/"] {
            document["url"] = url.into();
            assert_eq!(Config::validate_document(serde_json::to_vec(&document).unwrap().as_slice()), Ok(()));
        }
        for url in [
            "https://-collector.example.test",
            "https://collector-.example.test",
            "https://127.0.0.1",
            "https://[::1]",
            &format!("https://{}.example.test", "a".repeat(64)),
        ] {
            document["url"] = url.into();
            assert_eq!(Config::validate_document(serde_json::to_vec(&document).unwrap().as_slice()), Err(Unavailable));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn managed_audit_token_uses_a_scoped_macos_internet_password() {
        let directory = tempfile::tempdir().unwrap();
        let keychain = gpui::MacCredentialFixture::create(directory.path(), "synthetic-scoped-audit-fixture").expect("create an explicitly scoped keychain");
        let token = [b'a'; 64];
        let other_account = "1234567890abcdef1234567890abcdef";
        for (reference, account, secret) in [
            ("managed-audit", FIXTURE_INSTALLATION, token.as_slice()),
            ("wrong-account", other_account, token.as_slice()),
            ("short-token", FIXTURE_INSTALLATION, b"abc".as_slice()),
        ] {
            let config = Config::decode(&device_document(1, reference)).unwrap();
            let Credential::Store(key) = &config.credential else { panic!("expected the normal managed credential namespace") };
            keychain.insert(key, account, secret).expect("store a synthetic Internet password");
            let (actual_account, actual_secret) = keychain.read(key).expect("noninteractive Security.framework lookup").expect("scoped credential");
            let result = validate_token(&actual_account, actual_secret, config.installation());
            if reference == "managed-audit" {
                assert!(result.is_ok_and(|token_text| token_text.as_bytes() == token), "exact audit token bytes must round-trip");
            } else {
                assert!(matches!(result, Err(Unavailable)), "malformed audit credential must be rejected");
            }
        }
        assert!(keychain.read("dataflect-database-audit-delivery-v1:missing").expect("scoped missing item lookup").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn managed_audit_rejects_links_and_non_device_files() {
        use std::os::unix::fs::symlink;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(CONFIG_FILE);
        assert!(matches!(read_config(&path), Err(Unavailable)), "an untrusted directory cannot establish absence");

        let product = directory.path().join("Dataflect");
        symlink(directory.path().join("missing-product"), &product).unwrap();
        assert!(matches!(read_config(&product.join(CONFIG_FILE)), Err(Unavailable)), "a dangling product link cannot establish absence");

        std::fs::write(&path, device_document(1, "valid")).unwrap();
        assert!(matches!(read_config(&path), Err(Unavailable)), "a disposable file outside the protected device path is never accepted");

        let alias = directory.path().join("linked-config.json");
        symlink(&path, &alias).unwrap();
        assert!(matches!(read_config(&alias), Err(Unavailable)), "links to existing config files must be refused");
    }
}
