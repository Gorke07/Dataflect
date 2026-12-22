//! Versioned local metadata for saved native server connections.
//!
//! Passwords belong to the OS credential store. This catalog has no field for them.

use std::borrow::Cow;
use std::collections::HashSet;
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use ring::digest::{Context, SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Deserializer, Serialize};

use super::{Endpoint, Engine, MAX_CA_BYTES, policy, t};

const MYSQL_CATALOG_VERSION: u8 = 3;
const SQL_SERVER_CATALOG_VERSION: u8 = 4;
const TLS_ROLLOVER_CATALOG_VERSION: u8 = 5;
const MYSQL_TIME_ZONE_CATALOG_VERSION: u8 = 6;
/// The first catalog that may hold a CockroachDB profile. An older Dataflect cannot read the engine, so a catalog
/// holding one carries this version and older builds refuse it as a whole instead of misreading it.
const COCKROACH_CATALOG_VERSION: u8 = 7;
/// The first catalog that may hold a ClickHouse profile, for the same reason.
const CLICKHOUSE_CATALOG_VERSION: u8 = 8;
/// The first catalog that may hold a Redis profile, for the same reason.
const REDIS_CATALOG_VERSION: u8 = 9;
/// The first catalog that may hold a MongoDB profile, for the same reason.
const MONGODB_CATALOG_VERSION: u8 = 10;
const MAX_PROFILES: usize = 32;
const MAX_METADATA_BYTES: u64 = 2 * 1024 * 1024;
const CATALOG_NAME: &str = "profiles.json";
const CLEANUP_NAME: &str = "credential-cleanup.json";
const CLEANUP_VERSION: u8 = 1;
const SQL_SERVER_CLEANUP_VERSION: u8 = 2;
const COCKROACH_CLEANUP_VERSION: u8 = 3;
const CLICKHOUSE_CLEANUP_VERSION: u8 = 4;
const REDIS_CLEANUP_VERSION: u8 = 5;
const MONGODB_CLEANUP_VERSION: u8 = 6;
const MAX_CLEANUP_INTENTS: usize = 64;
const MAX_CLEANUP_BYTES: u64 = 96 * 1024;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Environment {
    #[default]
    Unclassified,
    Development,
    Staging,
    Production,
}

impl Environment {
    pub(super) const CHOICES: [Self; 4] = [Self::Unclassified, Self::Development, Self::Staging, Self::Production];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Unclassified => t("Unclassified"),
            Self::Development => t("Development"),
            Self::Staging => t("Staging"),
            Self::Production => t("Production"),
        }
    }

    pub(super) fn allows_reviewed_writes(self) -> bool {
        matches!(self, Self::Development | Self::Staging)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Profile {
    pub(super) name: String,
    pub(super) endpoint: Endpoint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) ca: Option<String>,
    #[serde(default)]
    pub(super) environment: Environment,
    id: String,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present_recovery_binding")]
    recovery_binding: Option<RecoveryBinding>,
}

/// Preserve a pre-rollover recovery source without retaining the old CA.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RecoveryBinding {
    endpoint: String,
    legacy_source: String,
    current_trust: String,
}

fn present_recovery_binding<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<RecoveryBinding>, D::Error> {
    use serde::de::{MapAccess, Visitor, value::MapAccessDeserializer};

    struct Binding;
    impl<'de> Visitor<'de> for Binding {
        type Value = RecoveryBinding;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("a recovery binding object")
        }

        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
            RecoveryBinding::deserialize(MapAccessDeserializer::new(map))
        }
    }

    deserializer.deserialize_map(Binding).map(Some)
}

impl Profile {
    pub(super) fn id(&self) -> &str {
        &self.id
    }

    pub(super) fn new(name: &str, endpoint: Endpoint, ca: Option<String>, environment: Environment) -> gpui::Result<Self> {
        let mut random = [0u8; 16];
        SystemRandom::new().fill(&mut random).map_err(|_| io::Error::other("Could not create a unique database profile identifier."))?;
        let id = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let profile = Self { name: name.trim().into(), endpoint, ca, environment, id, recovery_binding: None };
        profile.validate()?;
        Ok(profile)
    }

    pub(super) fn supports_saved_tls_update(&self) -> bool {
        self.endpoint.validated() && self.endpoint.ssh_bastion().is_none() && !self.endpoint.client_identity_required()
    }

    pub(super) fn recovery_source_fingerprint(&self) -> Option<String> {
        if !self.supports_saved_tls_update() || self.endpoint.engine.recovery_engine().is_none() {
            return None;
        }
        match &self.recovery_binding {
            Some(binding) => (binding.legacy_source.len() == 64
                && binding.legacy_source.bytes().all(lower_hex)
                && binding.endpoint == self.recovery_endpoint_fingerprint()?
                && binding.current_trust == recovery_trust_fingerprint(&self.ca)?)
            .then(|| binding.legacy_source.clone()),
            // This wire input is already used by existing scheduled jobs.
            None => fingerprint(b"", &(self.recovery_endpoint().as_ref(), &self.ca)),
        }
    }

    fn recovery_endpoint_fingerprint(&self) -> Option<String> {
        fingerprint(b"codeyard-scheduled-backup-profile-endpoint-v1\0", &(&self.id, self.recovery_endpoint().as_ref()))
    }

    fn recovery_endpoint(&self) -> Cow<'_, Endpoint> {
        // Recovery archives use UTC. Interactive session time zones do not change the backup source.
        if self.endpoint.mysql_session_time_zone().is_none() {
            return Cow::Borrowed(&self.endpoint);
        }
        let mut endpoint = self.endpoint.clone();
        endpoint.mysql_session_time_zone = None;
        Cow::Owned(endpoint)
    }

    fn validate(&self) -> gpui::Result<()> {
        if !valid_profile_name(&self.name) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Enter a connection name of 1–80 printable characters.").into());
        }
        if !self.endpoint.validated() || !self.endpoint.address().chars().all(visible) || self.id.len() != 32 || !self.id.bytes().all(lower_hex) {
            return Err(invalid_catalog().into());
        }
        // A DuckDB file is opened, never saved, as a SQLite file is: no catalog version names the engine, so a catalog
        // that holds one is refused as a whole.
        if self.endpoint.engine.is_local_file() {
            return Err(invalid_catalog().into());
        }
        if self.ca.as_deref().is_some_and(|ca| !certificate_bundle(ca)) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "Choose a PEM file containing only public certificates, up to 32 KiB.").into());
        }
        if self.recovery_binding.is_some() && self.recovery_source_fingerprint().is_none() {
            return Err(invalid_catalog().into());
        }
        Ok(())
    }
}

fn fingerprint(domain: &[u8], value: &impl Serialize) -> Option<String> {
    let mut digest = Context::new(&SHA256);
    digest.update(domain);
    digest.update(&serde_json::to_vec(value).ok()?);
    Some(digest.finish().as_ref().iter().map(|byte| format!("{byte:02x}")).collect())
}

fn recovery_trust_fingerprint(ca: &Option<String>) -> Option<String> {
    fingerprint(b"codeyard-scheduled-backup-profile-trust-v1\0", ca)
}

pub(super) fn valid_profile_name(name: &str) -> bool {
    !name.is_empty() && name.trim() == name && name.chars().count() <= 80 && name.chars().all(visible)
}

fn visible(ch: char) -> bool {
    !ext_manifest::is_deceptive(ch) && !matches!(ch, '\u{2028}' | '\u{2029}')
}

fn lower_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || matches!(byte, b'a'..=b'f')
}

pub(super) fn certificate_bundle(pem: &str) -> bool {
    if pem.len() as u64 > MAX_CA_BYTES {
        return false;
    }
    // Permit a chain of certificate blocks only. The TLS probe checks the decoded certificates.
    let mut lines = pem.lines().map(str::trim).filter(|line| !line.is_empty()).peekable();
    if lines.peek().is_none() {
        return false;
    }
    while let Some(marker) = lines.next() {
        if marker != "-----BEGIN CERTIFICATE-----" {
            return false;
        }
        let mut body = false;
        loop {
            match lines.next() {
                Some("-----END CERTIFICATE-----") if body => break,
                Some(line) if line.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'+' | b'=')) => body = true,
                _ => return false,
            }
        }
    }
    true
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    version: u8,
    profiles: Vec<Profile>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum CredentialMode {
    Password,
    ClientIdentity,
}

/// Only the public metadata required to locate an OS vault record. No trust
/// material, passwords, endpoint address or display name belongs here.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CleanupIntent {
    profile_id: String,
    engine: Engine,
    account: String,
    mode: CredentialMode,
}

impl CleanupIntent {
    fn for_profile(profile: &Profile) -> Self {
        Self {
            profile_id: profile.id.clone(),
            engine: profile.endpoint.engine,
            account: profile.endpoint.user.clone(),
            mode: if profile.endpoint.client_identity_required() { CredentialMode::ClientIdentity } else { CredentialMode::Password },
        }
    }

    fn valid(&self) -> bool {
        self.profile_id.len() == 32
            && self.profile_id.bytes().all(lower_hex)
            && !self.account.trim().is_empty()
            && self.account.chars().count() <= 256
            && self.account.chars().all(|ch| !ch.is_control() && visible(ch))
            && (self.engine != Engine::SqlServer || (self.mode == CredentialMode::Password && Endpoint::valid_sqlserver_login(&self.account)))
    }

    pub(super) fn mode(&self) -> CredentialMode {
        self.mode
    }

    pub(super) fn account(&self) -> &str {
        &self.account
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CleanupJournal {
    version: u8,
    intents: Vec<CleanupIntent>,
}

#[derive(Clone)]
pub(super) struct Store {
    directory: PathBuf,
}

/// How often, and how far apart, a held catalog lock is tried before it counts as busy (about 20 ms in all).

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum ConnectionLeaseError {
    Busy,
    Changed,
    Unavailable,
}

#[cfg(test)]
static TEST_SQLSERVER_ROW_POLICIES: std::sync::Mutex<Vec<(PathBuf, policy::Policy)>> = std::sync::Mutex::new(Vec::new());

#[cfg(test)]
pub(super) struct TestSqlServerRowPolicy(PathBuf);

#[cfg(test)]
impl Drop for TestSqlServerRowPolicy {
    fn drop(&mut self) {
        TEST_SQLSERVER_ROW_POLICIES.lock().unwrap().retain(|(directory, _)| directory != &self.0);
    }
}

impl Store {
    pub(super) fn open_default() -> gpui::Result<Self> {
        let state = crate::workbench::state_path().ok_or_else(|| io::Error::other("The local Dataflect state directory is unavailable."))?;
        let root = state.parent().ok_or_else(|| io::Error::other("The local Dataflect state directory is unavailable."))?;
        Self::open(&root.join("database-postgres"))
    }

    fn open(directory: &Path) -> gpui::Result<Self> {
        match directory.symlink_metadata() {
            Ok(metadata) if !metadata.is_dir() => return Err(invalid_catalog().into()),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        crate::fsutil::create_private_dir(directory)?;
        Ok(Self { directory: directory.canonicalize()? })
    }

    #[cfg(test)]
    pub(super) fn open_for_test(directory: &Path) -> gpui::Result<Self> {
        Self::open(directory)
    }

    /// The secret belongs to this specific identity and local state directory, never to a display name or endpoint.
    pub(super) fn credential_key(&self, profile: &Profile) -> String {
        self.key_for(profile.endpoint.engine, &profile.id)
    }

    fn key_for(&self, engine: Engine, id: &str) -> String {
        let backend = match engine {
            Engine::Postgres => "postgres",
            Engine::Mysql => "mysql",
            Engine::SqlServer => "sqlserver",
            Engine::Cockroach => "cockroach",
            Engine::ClickHouse => "clickhouse",
            // Unreachable: a DuckDB connection is never saved (`Profile::validate`) and has no password to keep.
            Engine::DuckDb => "duckdb",
            Engine::Redis => "redis",
            Engine::MongoDb => "mongodb",
        };
        crate::fsutil::profile_key(&format!("dataflect-native-{backend}:{id}"), Some(&self.directory))
    }

    pub(super) fn load(&self) -> gpui::Result<Vec<Profile>> {
        let path = self.directory.join(CATALOG_NAME);
        match path.symlink_metadata() {
            Ok(metadata) if !metadata.is_file() || metadata.len() > MAX_METADATA_BYTES => return Err(invalid_catalog().into()),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        }
        let mut data = Vec::new();
        File::open(path)?.take(MAX_METADATA_BYTES + 1).read_to_end(&mut data)?;
        if data.len() as u64 > MAX_METADATA_BYTES {
            return Err(invalid_catalog().into());
        }
        let mut catalog: Catalog = serde_json::from_slice(&data).map_err(|_| invalid_catalog())?;
        if !matches!(catalog.version, 1..=MONGODB_CATALOG_VERSION) || catalog.profiles.len() > MAX_PROFILES {
            return Err(invalid_catalog().into());
        }
        let mut names = HashSet::new();
        let mut ids = HashSet::new();
        for profile in &catalog.profiles {
            profile.validate().map_err(|_| invalid_catalog())?;
            if (catalog.version == 1 && profile.environment != Environment::Unclassified)
                || (catalog.version < MYSQL_CATALOG_VERSION && profile.endpoint.engine != Engine::Postgres)
                || (catalog.version < SQL_SERVER_CATALOG_VERSION && profile.endpoint.engine == Engine::SqlServer)
                || (catalog.version < COCKROACH_CATALOG_VERSION && profile.endpoint.engine == Engine::Cockroach)
                || (catalog.version < CLICKHOUSE_CATALOG_VERSION && profile.endpoint.engine == Engine::ClickHouse)
                || (catalog.version < REDIS_CATALOG_VERSION && profile.endpoint.engine == Engine::Redis)
                || (catalog.version < MONGODB_CATALOG_VERSION && profile.endpoint.engine == Engine::MongoDb)
                || (catalog.version < TLS_ROLLOVER_CATALOG_VERSION && profile.recovery_binding.is_some())
                || (catalog.version < MYSQL_TIME_ZONE_CATALOG_VERSION && profile.endpoint.mysql_session_time_zone().is_some())
                || !ids.insert(profile.id.as_str())
                || !names.insert(profile.name.to_lowercase())
            {
                return Err(invalid_catalog().into());
            }
        }
        catalog.profiles.sort_by_cached_key(|profile| profile.name.to_lowercase());
        Ok(catalog.profiles)
    }

    /// Add a new profile. The caller has already saved its provisional password in the OS credential store.
    pub(super) fn save(&self, profile: &Profile) -> gpui::Result<()> {
        self.transaction()?.save(profile)
    }

    pub(super) fn update_mysql_session_time_zone(&self, expected: &Profile, time_zone: Option<&str>) -> gpui::Result<()> {
        let transaction = self.transaction()?;
        let mut profiles = self.load()?;
        let index = exact_profile_index(&profiles, expected)?;
        if expected.endpoint.engine != Engine::Mysql {
            return Err(invalid_catalog().into());
        }
        let endpoint = expected.endpoint.clone().with_mysql_session_time_zone(time_zone).ok_or_else(invalid_catalog)?;
        if endpoint == expected.endpoint {
            return Ok(());
        }
        profiles[index].endpoint = endpoint;
        profiles[index].validate()?;
        transaction.write_profiles(profiles)
    }

    /// Remove only fixture metadata. Production removal stages credential cleanup first.
    #[cfg(test)]
    pub(super) fn remove(&self, profile: &Profile) -> gpui::Result<()> {
        let transaction = self.transaction()?;
        let mut profiles = self.load()?;
        profiles.remove(exact_profile_index(&profiles, profile)?);
        transaction.write_profiles(profiles)
    }

    /// Authorize a reviewed action against the exact saved profile for its full lifetime.
    pub(super) fn with_current_profile<T>(&self, profile: &Profile, action: impl FnOnce() -> T) -> gpui::Result<T> {
        self.with_current_write_profile(
            profile,
            profile.endpoint.engine.supports_full_workspace(),
            || policy::Policy::read().allows_for(&profile.endpoint, profile.environment),
            action,
        )
    }

    /// Authorize one reviewed SQL write: a SQL Server write as its row edits are, any other as a reviewed action.
    pub(super) fn with_current_sql_write_profile<T>(&self, profile: &Profile, action: impl FnOnce() -> T) -> gpui::Result<T> {
        if profile.endpoint.engine == Engine::SqlServer {
            self.with_current_sqlserver_row_profile(profile, action)
        } else {
            self.with_current_profile(profile, action)
        }
    }

    /// Authorize one typed SQL Server row update using the current machine policy.
    pub(super) fn with_current_sqlserver_row_profile<T>(&self, profile: &Profile, action: impl FnOnce() -> T) -> gpui::Result<T> {
        self.with_current_write_profile(
            profile,
            profile.endpoint.engine == Engine::SqlServer,
            || self.sqlserver_row_policy().allows_sqlserver_row_write(&profile.endpoint, profile.environment),
            action,
        )
    }

    fn with_current_write_profile<T>(&self, profile: &Profile, supported: bool, allows: impl FnOnce() -> bool, action: impl FnOnce() -> T) -> gpui::Result<T> {
        let _lock = self.lock_catalog()?;
        if !supported || !profile.environment.allows_reviewed_writes() || !self.load()?.iter().any(|current| current == profile) {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "The saved database connection is no longer eligible for reviewed writes.").into());
        }
        if !allows() {
            return Err(policy::Denied.into());
        }
        Ok(action())
    }

    fn sqlserver_row_policy(&self) -> policy::Policy {
        #[cfg(test)]
        if let Some((_, policy)) = TEST_SQLSERVER_ROW_POLICIES.lock().unwrap().iter().find(|(directory, _)| directory == &self.directory) {
            return policy.clone();
        }
        policy::Policy::read()
    }

    /// Whether the current machine policy allows a reviewed SQL write to the profile: a SQL Server write as its row
    /// edits are, any other as a reviewed action.
    pub(super) fn allows_sql_write(&self, profile: &Profile) -> bool {
        if profile.endpoint.engine == Engine::SqlServer {
            self.sqlserver_row_policy().allows_sqlserver_row_write(&profile.endpoint, profile.environment)
        } else {
            policy::Policy::read().allows_for(&profile.endpoint, profile.environment)
        }
    }

    #[cfg(test)]
    pub(super) fn test_sqlserver_row_policy(&self, policy: policy::Policy) -> TestSqlServerRowPolicy {
        let mut policies = TEST_SQLSERVER_ROW_POLICIES.lock().unwrap();
        assert!(!policies.iter().any(|(directory, _)| directory == &self.directory));
        policies.push((self.directory.clone(), policy));
        TestSqlServerRowPolicy(self.directory.clone())
    }

    pub(super) fn transaction(&self) -> gpui::Result<CatalogTransaction> {
        Ok(CatalogTransaction { store: self.clone(), _lock: self.lock_catalog()? })
    }

    /// Acquire the profile catalog without waiting. An existing owner is not an I/O error.
    pub(super) fn try_transaction(&self) -> io::Result<Option<CatalogTransaction>> {
        Ok(self.try_lock_catalog()?.map(|lock| CatalogTransaction { store: self.clone(), _lock: lock }))
    }

    /// Pin the exact saved connection before reading credentials or connecting.
    pub(super) fn lease_current_connection(&self, expected: &Profile) -> Result<CatalogTransaction, ConnectionLeaseError> {
        let transaction = self.try_transaction().map_err(|_| ConnectionLeaseError::Unavailable)?.ok_or(ConnectionLeaseError::Busy)?;
        transaction.require_current_connection(expected)?;
        Ok(transaction)
    }

    fn lock_catalog(&self) -> gpui::Result<File> {
        self.try_lock_catalog()?.ok_or_else(|| std::fs::TryLockError::WouldBlock.into())
    }

    fn try_lock_catalog(&self) -> io::Result<Option<File>> {
        let lock_path = self.directory.join("profiles.lock");
        match lock_path.symlink_metadata() {
            Ok(metadata) if !regular_catalog_file(&metadata) => return Err(invalid_catalog()),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let lock = catalog_open_options().read(true).write(true).create(true).truncate(false).open(lock_path)?;
        if !regular_catalog_file(&lock.metadata()?) {
            return Err(invalid_catalog());
        }
        // Lock a separate file so the atomic replacement cannot invalidate the lock. A process this app starts shares the
        // open lock until it execs; `try_lock_settled` looks again briefly before calling it busy.
        match crate::fsutil::try_lock_settled(&lock) {
            Ok(()) => Ok(Some(lock)),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(error),
        }
    }
}

/// Holds the shared catalog lock through both catalog updates and the caller's
/// asynchronous vault operations. The separate lock file is never replaced.
pub(super) struct CatalogTransaction {
    store: Store,
    _lock: File,
}

impl CatalogTransaction {
    /// Verify the exact saved connection while this transaction holds the catalog lock.
    pub(super) fn require_current_connection(&self, expected: &Profile) -> Result<(), ConnectionLeaseError> {
        let profiles = self.store.load().map_err(|_| ConnectionLeaseError::Unavailable)?;
        if profiles.contains(expected) { Ok(()) } else { Err(ConnectionLeaseError::Changed) }
    }

    pub(super) fn credential_key(&self, intent: &CleanupIntent) -> String {
        self.store.key_for(intent.engine, &intent.profile_id)
    }

    /// Resolve a password slot for the exact saved profile while holding the catalog lock.
    pub(super) fn current_password_key(&self, profile: &Profile) -> gpui::Result<String> {
        if profile.endpoint.client_identity_required() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "A TLS client identity profile does not have a separate password slot.").into());
        }
        exact_profile_index(&self.store.load()?, profile)?;
        Ok(self.store.credential_key(profile))
    }

    /// Resolve the selected profile before verifying replacement TLS trust.
    pub(super) fn current_saved_tls_key(&self, expected: &Profile) -> gpui::Result<String> {
        require_saved_tls_profile(expected)?;
        self.current_password_key(expected)
    }

    /// Publish verified TLS trust and keep the saved recovery source anchored to the same endpoint.
    pub(super) fn replace_saved_ca(&self, expected: &Profile, ca: Option<String>) -> gpui::Result<()> {
        require_saved_tls_profile(expected)?;
        let mut profiles = self.store.load()?;
        let index = exact_profile_index(&profiles, expected)?;
        let profile = &mut profiles[index];
        if profile.ca == ca {
            return Ok(());
        }
        let engine = profile.endpoint.engine;
        if engine.recovery_engine().is_some() {
            if ca.is_none() && super::recovery_runner::requires_explicit_ca(engine) {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "This saved connection requires an explicit CA for recovery.").into());
            }
            let current_trust = recovery_trust_fingerprint(&ca).ok_or_else(invalid_catalog)?;
            if let Some(binding) = &mut profile.recovery_binding {
                binding.current_trust = current_trust;
            } else {
                profile.recovery_binding = Some(RecoveryBinding {
                    endpoint: profile.recovery_endpoint_fingerprint().ok_or_else(invalid_catalog)?,
                    legacy_source: profile.recovery_source_fingerprint().ok_or_else(invalid_catalog)?,
                    current_trust,
                });
            }
        }
        profile.ca = ca;
        profile.validate()?;
        self.write_profiles(profiles)
    }

    pub(super) fn stage_save(&self, profile: &Profile) -> gpui::Result<CleanupIntent> {
        let profiles = self.store.load()?;
        check_insert(&profiles, profile)?;
        self.queue(profile, &profiles)
    }

    pub(super) fn save(&self, profile: &Profile) -> gpui::Result<()> {
        let mut profiles = self.store.load()?;
        check_insert(&profiles, profile)?;
        profiles.push(profile.clone());
        self.write_profiles(profiles)
    }

    pub(super) fn remove_for_cleanup(&self, profile: &Profile) -> gpui::Result<CleanupIntent> {
        let mut profiles = self.store.load()?;
        let index = exact_profile_index(&profiles, profile)?;
        let intent = self.queue(profile, &profiles)?;
        profiles.remove(index);
        self.write_profiles(profiles)?;
        Ok(intent)
    }

    fn queue(&self, profile: &Profile, profiles: &[Profile]) -> gpui::Result<CleanupIntent> {
        let mut intents = self.read_intents()?;
        // These IDs are published. Their writes either completed or never
        // reached removal, so their old intents must not sweep live secrets.
        intents.retain(|intent| !profiles.iter().any(|profile| profile.id == intent.profile_id));
        if intents.len() >= MAX_CLEANUP_INTENTS || intents.iter().any(|intent| intent.profile_id == profile.id) {
            return Err(invalid_cleanup().into());
        }
        let intent = CleanupIntent::for_profile(profile);
        if !intent.valid() {
            return Err(invalid_cleanup().into());
        }
        intents.push(intent.clone());
        self.write_intents(intents)?;
        Ok(intent)
    }

    pub(super) fn pending_cleanup(&self) -> gpui::Result<Vec<CleanupIntent>> {
        let mut intents = self.read_intents()?;
        if !intents.is_empty() {
            let profiles = self.store.load()?;
            intents.retain(|intent| !profiles.iter().any(|profile| profile.id == intent.profile_id));
            // A prior catalog rename may have succeeded just before the
            // previous process stopped. Commit that directory state first.
            if !intents.is_empty() {
                self.sync_directory()?;
            }
        }
        Ok(intents)
    }

    pub(super) fn finish_cleanup(&self, intent: &CleanupIntent) -> gpui::Result<()> {
        let mut intents = self.read_intents()?;
        if let Some(index) = intents.iter().position(|pending| pending == intent) {
            intents.remove(index);
            self.write_intents(intents)?;
        }
        Ok(())
    }

    fn write_profiles(&self, profiles: Vec<Profile>) -> gpui::Result<()> {
        let version = if profiles.iter().any(|profile| profile.endpoint.engine == Engine::MongoDb) {
            MONGODB_CATALOG_VERSION
        } else if profiles.iter().any(|profile| profile.endpoint.engine == Engine::Redis) {
            REDIS_CATALOG_VERSION
        } else if profiles.iter().any(|profile| profile.endpoint.engine == Engine::ClickHouse) {
            CLICKHOUSE_CATALOG_VERSION
        } else if profiles.iter().any(|profile| profile.endpoint.engine == Engine::Cockroach) {
            COCKROACH_CATALOG_VERSION
        } else if profiles.iter().any(|profile| profile.endpoint.mysql_session_time_zone().is_some()) {
            MYSQL_TIME_ZONE_CATALOG_VERSION
        } else if profiles.iter().any(|profile| profile.recovery_binding.is_some()) {
            TLS_ROLLOVER_CATALOG_VERSION
        } else if profiles.iter().any(|profile| profile.endpoint.engine == Engine::SqlServer) {
            SQL_SERVER_CATALOG_VERSION
        } else {
            MYSQL_CATALOG_VERSION
        };
        self.publish(CATALOG_NAME, &Catalog { version, profiles }, MAX_METADATA_BYTES)
    }

    fn write_intents(&self, intents: Vec<CleanupIntent>) -> gpui::Result<()> {
        let version = cleanup_version(&intents);
        self.publish(CLEANUP_NAME, &CleanupJournal { version, intents }, MAX_CLEANUP_BYTES)
    }

    fn read_intents(&self) -> gpui::Result<Vec<CleanupIntent>> {
        let path = self.store.directory.join(CLEANUP_NAME);
        match path.symlink_metadata() {
            Ok(metadata) if !cleanup_file(&metadata) => return Err(invalid_cleanup().into()),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        }
        let file = catalog_open_options().read(true).open(path)?;
        if !cleanup_file(&file.metadata()?) {
            return Err(invalid_cleanup().into());
        }
        let mut data = Vec::new();
        file.take(MAX_CLEANUP_BYTES + 1).read_to_end(&mut data)?;
        if data.len() as u64 > MAX_CLEANUP_BYTES {
            return Err(invalid_cleanup().into());
        }
        // Serde named structs also allow positional sequences. Require JSON
        // objects, then decode the original bytes to reject duplicate fields.
        use serde_json::Value;
        let objects = serde_json::from_slice::<Value>(&data)
            .is_ok_and(|document| document.get("intents").and_then(Value::as_array).is_some_and(|rows| rows.iter().all(Value::is_object)));
        if !objects {
            return Err(invalid_cleanup().into());
        }
        let journal: CleanupJournal = serde_json::from_slice(&data).map_err(|_| invalid_cleanup())?;
        let mut ids = HashSet::new();
        if journal.version != cleanup_version(&journal.intents)
            || journal.intents.len() > MAX_CLEANUP_INTENTS
            || journal.intents.iter().any(|intent| !intent.valid() || !ids.insert(intent.profile_id.as_str()))
        {
            return Err(invalid_cleanup().into());
        }
        Ok(journal.intents)
    }

    fn publish(&self, name: &str, document: &impl Serialize, limit: u64) -> gpui::Result<()> {
        let data = serde_json::to_vec(document)?;
        if data.len() as u64 > limit {
            return Err(invalid_catalog().into());
        }
        crate::fsutil::write_private(&self.store.directory.join(name), data)?;
        self.sync_directory()
    }

    fn sync_directory(&self) -> gpui::Result<()> {
        #[cfg(unix)]
        {
            File::open(&self.store.directory)?.sync_all()?;
            File::open(self.store.directory.parent().ok_or_else(invalid_catalog)?)?.sync_all()?;
        }
        Ok(())
    }
}

fn cleanup_version(intents: &[CleanupIntent]) -> u8 {
    if intents.iter().any(|intent| intent.engine == Engine::MongoDb) {
        MONGODB_CLEANUP_VERSION
    } else if intents.iter().any(|intent| intent.engine == Engine::Redis) {
        REDIS_CLEANUP_VERSION
    } else if intents.iter().any(|intent| intent.engine == Engine::ClickHouse) {
        CLICKHOUSE_CLEANUP_VERSION
    } else if intents.iter().any(|intent| intent.engine == Engine::Cockroach) {
        COCKROACH_CLEANUP_VERSION
    } else if intents.iter().any(|intent| intent.engine == Engine::SqlServer) {
        SQL_SERVER_CLEANUP_VERSION
    } else {
        CLEANUP_VERSION
    }
}

fn check_insert(profiles: &[Profile], profile: &Profile) -> gpui::Result<()> {
    profile.validate()?;
    if profiles.len() >= MAX_PROFILES {
        return Err(io::Error::other("Remove an unused database connection before saving another.").into());
    }
    let name = profile.name.to_lowercase();
    if profiles.iter().any(|entry| entry.id == profile.id || entry.name.to_lowercase() == name) {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "A saved database connection already uses this name.").into());
    }
    Ok(())
}

fn exact_profile_index(profiles: &[Profile], profile: &Profile) -> io::Result<usize> {
    profiles
        .iter()
        .position(|entry| entry == profile)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "The saved database connection changed or was removed."))
}

fn require_saved_tls_profile(profile: &Profile) -> io::Result<()> {
    if profile.supports_saved_tls_update() {
        return Ok(());
    }
    Err(io::Error::new(io::ErrorKind::PermissionDenied, "This saved connection does not support updating TLS trust."))
}

fn cleanup_file(metadata: &Metadata) -> bool {
    regular_catalog_file(metadata) && metadata.len() <= MAX_CLEANUP_BYTES
}

fn catalog_open_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0020_0000); // FILE_FLAG_OPEN_REPARSE_POINT
    }
    options
}

fn regular_catalog_file(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return false;
        }
    }
    metadata.is_file()
}

fn invalid_cleanup() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Saved database credential cleanup uses invalid or unsupported metadata.")
}

fn invalid_catalog() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Saved database connections use invalid or unsupported metadata.")
}

#[cfg(test)]
#[path = "workbench_database_postgres_profile_cleanup_tests.rs"]
mod cleanup_tests;

#[cfg(test)]
mod tests {
    use std::fs;

    use sha2::{Digest, Sha256};

    use super::*;

    fn profile(name: &str, ca: Option<String>) -> Profile {
        Profile::new(name, Endpoint::parse("readonly@[::1]:5444 accounts").unwrap(), ca, Environment::Unclassified).unwrap()
    }

    fn legacy_postgres_credential_key(directory: &Path, id: &str) -> String {
        let digest = Sha256::digest(directory.to_string_lossy().as_bytes());
        let directory_tag: String = digest[..8].iter().map(|byte| format!("{byte:02x}")).collect();
        format!("dataflect-native-postgres@{directory_tag}:{id}")
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn legacy_profile_rewrite_keeps_macos_credential_and_reconnects() {
        use database::{Cell, QueryCancellation};
        use gpui::MacCredentialFixture;

        let Ok(address) = std::env::var("DATAFLECT_TEST_NATIVE_PG_RECOVERY_SOURCE") else {
            crate::test_sshd::skip_missing("native-profile-keychain-upgrade-fixture");
            return;
        };
        assert!(address.starts_with("recovery_reader@127.0.0.1:") && address.ends_with(" recovery_source"), "disposable fixture required");
        let password = std::env::var("DATAFLECT_TEST_NATIVE_PG_RECOVERY_SOURCE_PASSWORD").expect("fixture password");
        let ca = fs::read_to_string(std::env::var_os("DATAFLECT_TEST_NATIVE_PG_RECOVERY_CA").expect("fixture CA path")).expect("read fixture CA");
        let endpoint = Endpoint::parse(&address).expect("TLS fixture endpoint");
        let directory = tempfile::tempdir().expect("temporary profile and keychain root");
        let keychain_dir = directory.path().join("keychain");
        crate::fsutil::create_private_dir(&keychain_dir).expect("private keychain directory");
        let passphrase = profile("Fixture passphrase seed", None);
        let keychain = MacCredentialFixture::create(&keychain_dir, passphrase.id()).expect("create scoped macOS Keychain");

        for (version, id, environment) in
            [(1, "000102030405060708090a0b0c0d0e0f", Environment::Unclassified), (2, "101112131415161718191a1b1c1d1e1f", Environment::Staging)]
        {
            let profile_dir = directory.path().join(format!("v{version}"));
            let store = Store::open(&profile_dir).expect("open disposable profile directory");
            let mut legacy = serde_json::json!({
                "name": "Legacy recovery",
                "endpoint": {"user": endpoint.user, "host": endpoint.host, "port": endpoint.port, "database": endpoint.database},
                "ca": ca,
                "id": id,
            });
            if version == 2 {
                legacy["environment"] = "staging".into();
            }
            let legacy = serde_json::json!({"version": version, "profiles": [legacy]});
            crate::fsutil::write_private(&profile_dir.join(CATALOG_NAME), serde_json::to_vec(&legacy).expect("legacy metadata"))
                .expect("write historical catalog");

            let credential_key = legacy_postgres_credential_key(&store.directory, id);
            keychain.insert(&credential_key, &endpoint.user, password.as_bytes()).expect("store legacy Internet password in scratch keychain");
            store.save(&profile("Current additional profile", None)).expect("write current catalog version");
            drop(store);

            let store = Store::open(&profile_dir).expect("reopen upgraded catalog");
            let saved = store.load().expect("read upgraded catalog").into_iter().find(|entry| entry.id() == id).expect("legacy profile retained");
            assert_eq!(saved.environment, environment);
            assert_eq!(saved.endpoint, endpoint);
            assert_eq!(saved.ca.as_deref(), Some(ca.as_str()));
            let current_key = store.credential_key(&saved);
            assert_eq!(current_key, credential_key);
            let (account, secret) = keychain.read(&current_key).expect("noninteractive Security.framework lookup").expect("existing Keychain entry");
            assert_eq!(account, saved.endpoint.user);
            assert!(secret == password.as_bytes(), "scratch credential bytes changed");
            assert!(keychain.read(&format!("{current_key}-missing")).expect("scoped item lookup").is_none());

            let preview = super::super::driver::query(
                saved.endpoint,
                String::from_utf8(secret).unwrap_or_else(|_| panic!("fixture credential is not UTF-8")),
                saved.ca.as_deref(),
                "SELECT count(*)::text FROM recovery_lab.events",
                &QueryCancellation::default(),
            )
            .expect("saved profile reconnects with verified TLS and legacy Keychain credential");
            assert!(
                matches!(preview.rows.as_slice(), [row] if matches!(row.as_slice(), [Cell::Text { value, complete: true }] if value == "4")),
                "expected exact fixture row count after reconnect"
            );
        }
    }

    #[test]
    fn profiles_round_trip_and_never_replace_a_different_identity_or_scope() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("primary")).unwrap();
        let other_store = Store::open(&dir.path().join("other")).unwrap();
        assert!(store.load().unwrap().is_empty());
        let ca = "-----BEGIN CERTIFICATE-----\nYQ==\n-----END CERTIFICATE-----\n";
        let saved = Profile { environment: Environment::Staging, ..profile("  Analytics  ", Some(ca.into())) };
        store.save(&saved).unwrap();
        let reopened = Store::open(&dir.path().join("primary")).unwrap();
        assert_eq!(reopened.load().unwrap().as_slice(), std::slice::from_ref(&saved));
        assert_eq!(store.credential_key(&saved), reopened.credential_key(&saved));
        assert_ne!(store.credential_key(&saved), other_store.credential_key(&saved));
        assert!(other_store.load().unwrap().is_empty());

        let path = store.directory.join(CATALOG_NAME);
        let encoded = fs::read(&path).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(json["version"], MYSQL_CATALOG_VERSION);
        assert_eq!(json["profiles"][0]["ca"], ca);
        assert_eq!(json["profiles"][0]["environment"], "staging");
        assert!(json["profiles"][0].get("password").is_none());
        let unrelated = profile("ANALYTICS", None);
        assert!(store.save(&unrelated).is_err());
        assert!(store.remove(&unrelated).is_err());
        let stale = Profile { environment: Environment::Development, ..saved.clone() };
        assert_eq!(store.credential_key(&saved), store.credential_key(&stale));
        assert!(store.remove(&stale).is_err());
        assert_eq!(fs::read(&path).unwrap(), encoded);
        reopened.remove(&saved).unwrap();
        assert!(store.load().unwrap().is_empty());
    }

    #[test]
    fn legacy_profiles_load_read_only_and_v1_cannot_assert_classification() {
        const LEGACY_ID: &str = "000102030405060708090a0b0c0d0e0f";
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let metadata = |environment: &str| {
            format!(
                r#"{{"version":1,"profiles":[{{"name":"Legacy","endpoint":{{"user":"readonly","host":"db.test","port":5432,"database":"accounts"}},"id":"{LEGACY_ID}"{environment}}}]}}"#,
            )
        };
        let path = dir.path().join(CATALOG_NAME);
        let fixture = metadata("");
        fs::write(&path, &fixture).unwrap();
        let legacy = store.load().unwrap().pop().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), fixture);
        assert_eq!(legacy.id(), LEGACY_ID);
        assert_eq!(legacy.endpoint, Endpoint::parse("readonly@db.test accounts").unwrap());
        assert_eq!(legacy.environment, Environment::Unclassified);
        assert_eq!(store.credential_key(&legacy), legacy_postgres_credential_key(&store.directory, LEGACY_ID));
        assert!(store.with_current_profile(&legacy, || panic!("unclassified legacy profile authorized")).is_err());
        assert!(!Environment::Production.allows_reviewed_writes());
        assert!(Environment::Development.allows_reviewed_writes());
        assert!(Environment::Staging.allows_reviewed_writes());

        fs::write(&path, metadata(r#","environment":"development""#)).unwrap();
        assert!(store.load().is_err());
        fs::write(&path, metadata(r#","environment":"unknown""#)).unwrap();
        assert!(store.load().is_err());
    }

    #[test]
    fn mixed_engine_catalog_loads_legacy_postgres_and_verifies_current_mysql_profiles() {
        // V2 PostgreSQL metadata had an environment and optional public CA;
        // the endpoint did not serialize an engine or an SSH route.
        const LEGACY_ID: &str = "101112131415161718191a1b1c1d1e1f";
        const CA: &str = "-----BEGIN CERTIFICATE-----\nYQ==\n-----END CERTIFICATE-----\n";
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let postgres = Profile {
            name: "PostgreSQL".into(),
            endpoint: Endpoint::parse("readonly@[::1]:5444 accounts").unwrap(),
            ca: Some(CA.into()),
            environment: Environment::Staging,
            id: LEGACY_ID.into(),
            recovery_binding: None,
        };
        let mysql = Profile::new("MariaDB", Endpoint::parse_for(Engine::Mysql, "reader@db.test app").unwrap(), None, Environment::Development).unwrap();
        let path = store.directory.join(CATALOG_NAME);
        let legacy = serde_json::json!({
            "version": 2,
            "profiles": [{
                "name": "PostgreSQL",
                "endpoint": {"user": "readonly", "host": "::1", "port": 5444, "database": "accounts"},
                "ca": CA,
                "environment": "staging",
                "id": LEGACY_ID,
            }],
        });
        fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        assert_eq!(store.load().unwrap().as_slice(), std::slice::from_ref(&postgres));
        let credential = legacy_postgres_credential_key(&store.directory, LEGACY_ID);
        assert_eq!(store.credential_key(&postgres), credential);

        store.save(&mysql).unwrap();
        let reopened = Store::open(dir.path()).unwrap();
        let saved = reopened.load().unwrap();
        assert_eq!(saved, [mysql.clone(), postgres.clone()]);
        assert_eq!(reopened.credential_key(&saved[1]), credential);
        let same_id = Profile { endpoint: mysql.endpoint.clone(), ..postgres.clone() };
        assert_ne!(store.credential_key(&postgres), store.credential_key(&same_id));
        assert_eq!(store.with_current_profile(&mysql, || 42).unwrap(), 42);
        let stale = Profile { environment: Environment::Staging, ..mysql.clone() };
        assert!(store.with_current_profile(&stale, || panic!("stale MySQL profile authorized")).is_err());

        let mut wrong_version: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(wrong_version["version"], MYSQL_CATALOG_VERSION);
        wrong_version["version"] = 2.into();
        fs::write(&path, serde_json::to_vec(&wrong_version).unwrap()).unwrap();
        assert!(store.load().is_err());
    }

    #[test]
    fn mysql_session_time_zone_update_preserves_credentials_and_recovery_source() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let endpoint = Endpoint::parse_for(Engine::Mysql, "reader@db.example fixture").unwrap();
        let old_ca = "-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----";
        let new_ca = "-----BEGIN CERTIFICATE-----\nBAUG\n-----END CERTIFICATE-----";
        let original = Profile::new("Warehouse", endpoint, Some(old_ca.into()), Environment::Staging).unwrap();
        store.save(&original).unwrap();
        let fingerprint = original.recovery_source_fingerprint().unwrap();
        let key = store.credential_key(&original);

        let transaction = store.transaction().unwrap();
        assert!(store.update_mysql_session_time_zone(&original, Some("+05:45")).is_err());
        drop(transaction);
        assert!(store.update_mysql_session_time_zone(&original, Some("SYSTEM")).is_err());
        assert_eq!(store.load().unwrap(), std::slice::from_ref(&original));
        store.update_mysql_session_time_zone(&original, Some("+05:45")).unwrap();
        let configured = store.load().unwrap().remove(0);
        assert_eq!(configured.endpoint.mysql_session_time_zone(), Some("+05:45"));
        assert_eq!(Profile { endpoint: original.endpoint.clone(), ..configured.clone() }, original);
        assert_eq!(store.credential_key(&configured), key);
        assert_eq!(configured.recovery_source_fingerprint().as_deref(), Some(fingerprint.as_str()));
        assert!(store.update_mysql_session_time_zone(&original, Some("+05:45")).is_err());
        assert_eq!(store.lease_current_connection(&original).err(), Some(ConnectionLeaseError::Changed));

        let catalog = dir.path().join(CATALOG_NAME);
        let saved = fs::read(&catalog).unwrap();
        let mut document: serde_json::Value = serde_json::from_slice(&saved).unwrap();
        assert_eq!(document["version"], MYSQL_TIME_ZONE_CATALOG_VERSION);
        document["version"] = TLS_ROLLOVER_CATALOG_VERSION.into();
        fs::write(&catalog, serde_json::to_vec(&document).unwrap()).unwrap();
        assert!(store.load().is_err());
        fs::write(&catalog, saved).unwrap();

        store.transaction().unwrap().replace_saved_ca(&configured, Some(new_ca.into())).unwrap();
        let rolled = store.load().unwrap().remove(0);
        store.update_mysql_session_time_zone(&rolled, Some("-05:00")).unwrap();
        let revised = store.load().unwrap().remove(0);
        assert_eq!(revised.recovery_binding, rolled.recovery_binding);
        assert_eq!(revised.recovery_source_fingerprint().as_deref(), Some(fingerprint.as_str()));
        store.update_mysql_session_time_zone(&revised, None).unwrap();
        let cleared = store.load().unwrap().remove(0);
        assert_eq!(cleared.endpoint.mysql_session_time_zone(), None);
        assert_eq!(cleared.recovery_source_fingerprint().as_deref(), Some(fingerprint.as_str()));
        assert_eq!(store.credential_key(&cleared), key);
    }

    #[test]
    fn sql_server_endpoints_use_the_direct_sql_login_and_utf16_limits() {
        let endpoint = Endpoint::parse_for(Engine::SqlServer, "reader@[::1] inventory").unwrap();
        assert_eq!(endpoint.port, 1433);
        assert_eq!(endpoint.address(), "reader@[::1]:1433 inventory");
        assert!(endpoint.clone().with_ssh_bastion(Some("fixture-bastion")).is_none());
        for address in ["DOMAIN\\reader@db.example fixture", "reader@db.example\\instance fixture", "reader@db.example:0 fixture"] {
            assert!(Endpoint::parse_for(Engine::SqlServer, address).is_none(), "{address}");
        }
        let maximum = "🌱".repeat(64);
        assert!(Endpoint::parse_for(Engine::SqlServer, &format!("{maximum}@db.example {maximum}")).is_some());
        let oversized = "🌱".repeat(65);
        assert!(Endpoint::from_parts(Engine::SqlServer, &oversized, "db.example", 1433, "fixture").is_none());
        assert!(Endpoint::from_parts(Engine::SqlServer, "reader", "db.example", 1433, &oversized).is_none());
        assert!(Endpoint::from_parts(Engine::SqlServer, "reader", "db.example", 1433, "fixture\0").is_none());
    }

    #[test]
    fn sql_server_catalog_and_cleanup_preserve_existing_credential_namespaces() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let postgres = profile("Existing PostgreSQL", None);
        let mysql = Profile::new("Existing MySQL", Endpoint::parse_for(Engine::Mysql, "reader@db.example inventory").unwrap(), None, Environment::Unclassified)
            .unwrap();
        store.save(&postgres).unwrap();
        store.save(&mysql).unwrap();
        let before = [store.credential_key(&postgres), store.credential_key(&mysql)];
        let path = directory.path().join(CATALOG_NAME);
        let persisted = || serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(persisted()["version"], MYSQL_CATALOG_VERSION);

        let endpoint = Endpoint::parse_for(Engine::SqlServer, "reader@db.example inventory").unwrap();
        let sql_server = Profile::new("SQL Server fixture", endpoint, None, Environment::Development).unwrap();
        let transaction = store.transaction().unwrap();
        let intent = transaction.stage_save(&sql_server).unwrap();
        let key = transaction.credential_key(&intent);
        assert!(key.starts_with("dataflect-native-sqlserver@"));
        assert!(key.ends_with(sql_server.id()));
        assert_eq!(intent.mode(), CredentialMode::Password);
        assert_eq!(transaction.pending_cleanup().unwrap(), std::slice::from_ref(&intent));
        transaction.save(&sql_server).unwrap();
        assert!(transaction.pending_cleanup().unwrap().is_empty());
        assert_eq!(transaction.current_password_key(&sql_server).unwrap(), key);
        transaction.finish_cleanup(&intent).unwrap();
        drop(transaction);

        let document = persisted();
        assert_eq!(document["version"], SQL_SERVER_CATALOG_VERSION);
        assert_eq!(document["profiles"][2]["endpoint"]["engine"], "sqlserver");
        assert_eq!(store.load().unwrap(), [mysql.clone(), postgres.clone(), sql_server.clone()]);
        assert_eq!([store.credential_key(&postgres), store.credential_key(&mysql)], before);
        assert!(store.with_current_profile(&sql_server, || panic!("SQL Server cannot authorize writes")).is_err());
        let mut previous_version = document.clone();
        previous_version["version"] = MYSQL_CATALOG_VERSION.into();
        fs::write(&path, serde_json::to_vec(&previous_version).unwrap()).unwrap();
        assert!(store.load().is_err());
        fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();

        let transaction = store.transaction().unwrap();
        let removed = transaction.remove_for_cleanup(&sql_server).unwrap();
        assert_eq!(transaction.credential_key(&removed), key);
        assert_eq!(transaction.pending_cleanup().unwrap(), std::slice::from_ref(&removed));
        transaction.finish_cleanup(&removed).unwrap();
        assert_eq!(persisted()["version"], MYSQL_CATALOG_VERSION);
        assert_eq!(store.load().unwrap(), [mysql, postgres]);
    }

    /// A ClickHouse profile raises the catalog and cleanup journal to versions older builds refuse as a whole, keeps
    /// its own credential key, and a catalog that claims an older version with one is refused.
    #[test]
    fn clickhouse_profiles_raise_the_catalog_version() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let path = directory.path().join(CATALOG_NAME);
        let persisted = || serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).unwrap();
        let endpoint = Endpoint::parse_for(Engine::ClickHouse, "reader@ch.example default").unwrap();
        assert_eq!(endpoint.port, 8443);
        let clickhouse = Profile::new("ClickHouse fixture", endpoint, None, Environment::Production).unwrap();
        let transaction = store.transaction().unwrap();
        let intent = transaction.stage_save(&clickhouse).unwrap();
        let key = transaction.credential_key(&intent);
        assert!(key.starts_with("dataflect-native-clickhouse@"), "{key}");
        let journal = serde_json::from_slice::<serde_json::Value>(&fs::read(directory.path().join(CLEANUP_NAME)).unwrap()).unwrap();
        assert_eq!(journal["version"], CLICKHOUSE_CLEANUP_VERSION);
        transaction.save(&clickhouse).unwrap();
        transaction.finish_cleanup(&intent).unwrap();
        drop(transaction);
        let document = persisted();
        assert_eq!(document["version"], CLICKHOUSE_CATALOG_VERSION);
        assert_eq!(document["profiles"][0]["endpoint"]["engine"], "clickhouse");
        assert_eq!(store.load().unwrap(), [clickhouse.clone()]);
        assert!(store.with_current_profile(&clickhouse, || panic!("ClickHouse cannot authorize writes")).is_err());
        let mut previous_version = document.clone();
        previous_version["version"] = COCKROACH_CATALOG_VERSION.into();
        fs::write(&path, serde_json::to_vec(&previous_version).unwrap()).unwrap();
        assert!(store.load().is_err());
        fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        // SSH routes and client certificates are not offered for ClickHouse.
        let direct = Endpoint::parse_for(Engine::ClickHouse, "reader@ch.example default").unwrap();
        assert!(direct.with_ssh_bastion(Some("edge")).is_none());
    }

    /// A DuckDB file is opened, never saved: no profile can hold one, the catalog version stays as it was, and a
    /// catalog that names one anyway is refused as a whole.
    #[test]
    fn duckdb_files_are_never_saved() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let endpoint = Endpoint::duckdb(Path::new("/data/shop.duckdb")).unwrap();
        assert!(Profile::new("DuckDB fixture", endpoint.clone(), None, Environment::Development).is_err());
        let saved = profile("Server", None);
        store.save(&saved).unwrap();
        let path = directory.path().join(CATALOG_NAME);
        let mut document = serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).unwrap();
        assert!(document["version"].as_u64().unwrap() <= u64::from(REDIS_CATALOG_VERSION));
        assert_eq!(store.load().unwrap(), [saved]);
        document["profiles"][0]["endpoint"] = serde_json::to_value(&endpoint).unwrap();
        document["version"] = REDIS_CATALOG_VERSION.into();
        fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        assert!(store.load().is_err());
    }

    /// A Redis profile raises the catalog and cleanup journal to versions older builds refuse as a whole, keeps its own
    /// credential key, never authorizes a write, and a catalog that claims an older version with one is refused.
    #[test]
    fn redis_profiles_raise_the_catalog_version() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let path = directory.path().join(CATALOG_NAME);
        let persisted = || serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).unwrap();
        let endpoint = Endpoint::parse_for(Engine::Redis, "default@cache.example 0").unwrap();
        assert_eq!(endpoint.port, 6379);
        let redis = Profile::new("Redis fixture", endpoint, None, Environment::Production).unwrap();
        let transaction = store.transaction().unwrap();
        let intent = transaction.stage_save(&redis).unwrap();
        let key = transaction.credential_key(&intent);
        assert!(key.starts_with("dataflect-native-redis@"), "{key}");
        let journal = serde_json::from_slice::<serde_json::Value>(&fs::read(directory.path().join(CLEANUP_NAME)).unwrap()).unwrap();
        assert_eq!(journal["version"], REDIS_CLEANUP_VERSION);
        transaction.save(&redis).unwrap();
        transaction.finish_cleanup(&intent).unwrap();
        drop(transaction);
        let document = persisted();
        assert_eq!(document["version"], REDIS_CATALOG_VERSION);
        assert_eq!(document["profiles"][0]["endpoint"]["engine"], "redis");
        assert_eq!(store.load().unwrap(), [redis.clone()]);
        assert!(store.with_current_profile(&redis, || panic!("Redis cannot authorize writes")).is_err());
        let mut previous_version = document.clone();
        previous_version["version"] = CLICKHOUSE_CATALOG_VERSION.into();
        fs::write(&path, serde_json::to_vec(&previous_version).unwrap()).unwrap();
        assert!(store.load().is_err());
        fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        assert_eq!(store.load().unwrap(), [redis]);
        // SSH routes and client certificates are not offered for Redis.
        let direct = Endpoint::parse_for(Engine::Redis, "default@cache.example 0").unwrap();
        assert!(direct.with_ssh_bastion(Some("edge")).is_none());
    }

    /// A MongoDB profile raises the catalog and cleanup journal past Redis's, keeps its own credential key, never
    /// authorizes a write, and a catalog that claims an older version with one is refused.
    #[test]
    fn mongodb_profiles_raise_the_catalog_version() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let path = directory.path().join(CATALOG_NAME);
        let endpoint = Endpoint::parse_for(Engine::MongoDb, "reader@db.example admin").unwrap();
        assert_eq!(endpoint.port, 27017);
        let mongodb = Profile::new("MongoDB fixture", endpoint, None, Environment::Production).unwrap();
        let transaction = store.transaction().unwrap();
        let intent = transaction.stage_save(&mongodb).unwrap();
        let key = transaction.credential_key(&intent);
        assert!(key.starts_with("dataflect-native-mongodb@"), "{key}");
        let journal = serde_json::from_slice::<serde_json::Value>(&fs::read(directory.path().join(CLEANUP_NAME)).unwrap()).unwrap();
        assert_eq!(journal["version"], MONGODB_CLEANUP_VERSION);
        transaction.save(&mongodb).unwrap();
        transaction.finish_cleanup(&intent).unwrap();
        drop(transaction);
        let document = serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(document["version"], MONGODB_CATALOG_VERSION);
        assert_eq!(document["profiles"][0]["endpoint"]["engine"], "mongodb");
        assert_eq!(store.load().unwrap(), [mongodb.clone()]);
        assert!(store.with_current_profile(&mongodb, || panic!("MongoDB cannot authorize writes")).is_err());
        let mut previous_version = document.clone();
        previous_version["version"] = REDIS_CATALOG_VERSION.into();
        fs::write(&path, serde_json::to_vec(&previous_version).unwrap()).unwrap();
        assert!(store.load().is_err());
        fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        assert_eq!(store.load().unwrap(), [mongodb]);
        // SSH routes are not offered for MongoDB, and its database is a MongoDB database name.
        let direct = Endpoint::parse_for(Engine::MongoDb, "reader@db.example admin").unwrap();
        assert!(direct.with_ssh_bastion(Some("edge")).is_none());
        assert!(Endpoint::parse_for(Engine::MongoDb, "reader@db.example a.b").is_none());
    }

    /// A profile keeps its jump hosts through the catalog, a profile without them saves no key for them, and a chain
    /// is refused a saved TLS update as a bastion is.
    #[test]
    fn jump_hosts_round_trip_through_the_catalog() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let jumps = vec!["outer".to_owned(), "inner".to_owned()];
        let mut chain = profile("Chain", None);
        chain.endpoint = chain.endpoint.with_ssh_bastion(Some("edge")).unwrap().with_ssh_jumps(&jumps).unwrap();
        let mut routed = profile("Routed", None);
        routed.endpoint = routed.endpoint.with_ssh_bastion(Some("edge")).unwrap();
        store.save(&chain).unwrap();
        store.save(&routed).unwrap();
        let loaded = Store::open(dir.path()).unwrap().load().unwrap();
        assert_eq!(loaded.iter().find(|profile| profile.name == "Chain"), Some(&chain));
        assert_eq!(loaded.iter().find(|profile| profile.name == "Routed"), Some(&routed));
        let json: serde_json::Value = serde_json::from_slice(&fs::read(store.directory.join(CATALOG_NAME)).unwrap()).unwrap();
        let saved = |name: &str| json["profiles"].as_array().unwrap().iter().find(|profile| profile["name"] == name).unwrap()["endpoint"].clone();
        assert_eq!(saved("Chain")["ssh_jumps"], serde_json::json!(["outer", "inner"]));
        assert!(saved("Routed").get("ssh_jumps").is_none());
        assert!(!chain.supports_saved_tls_update());
    }

    #[test]
    fn sql_server_tls_trust_update_preserves_profile_and_requires_an_exact_match() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let endpoint = Endpoint::parse_for(Engine::SqlServer, "reader@db.example Warehouse").unwrap();
        let old_ca = "-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----";
        let new_ca = "-----BEGIN CERTIFICATE-----\nBAUG\n-----END CERTIFICATE-----";
        let saved = Profile::new("Warehouse", endpoint.clone(), Some(old_ca.into()), Environment::Staging).unwrap();
        let mut postgres = profile("Existing PostgreSQL", None);
        postgres.endpoint = postgres.endpoint.with_ssh_bastion(Some("fixture-bastion")).unwrap();
        store.save(&saved).unwrap();
        store.save(&postgres).unwrap();
        let key = store.credential_key(&saved);
        let catalog = directory.path().join(CATALOG_NAME);
        let original = fs::read(&catalog).unwrap();

        let transaction = store.transaction().unwrap();
        assert_eq!(transaction.current_saved_tls_key(&saved).unwrap(), key);
        assert!(transaction.current_saved_tls_key(&postgres).is_err());
        assert!(transaction.replace_saved_ca(&postgres, None).is_err());
        assert!(store.transaction().is_err());
        transaction.replace_saved_ca(&saved, Some(old_ca.into())).unwrap();
        let private = "-----BEGIN PRIVATE KEY-----\nBAUG\n-----END PRIVATE KEY-----";
        assert!(transaction.replace_saved_ca(&saved, Some(private.into())).is_err());
        assert_eq!(fs::read(&catalog).unwrap(), original);
        transaction.replace_saved_ca(&saved, Some(new_ca.into())).unwrap();

        let current = Profile { ca: Some(new_ca.into()), ..saved.clone() };
        assert_eq!(store.load().unwrap(), [postgres.clone(), current.clone()]);
        assert_eq!(transaction.current_saved_tls_key(&current).unwrap(), key);
        assert!(transaction.current_saved_tls_key(&saved).is_err());
        assert!(transaction.replace_saved_ca(&saved, Some(new_ca.into())).is_err(), "matching the new CA does not authorize a stale profile");
        transaction.replace_saved_ca(&current, None).unwrap();
        drop(transaction);

        let system_trust = Profile { ca: None, ..current };
        let reopened = Store::open(directory.path()).unwrap();
        assert_eq!(reopened.load().unwrap(), [postgres, system_trust.clone()]);
        assert_eq!(reopened.credential_key(&system_trust), key);
        assert!(!directory.path().join(CLEANUP_NAME).exists());
        reopened.remove(&system_trust).unwrap();
        let recreated = Profile::new("Warehouse", endpoint, None, Environment::Staging).unwrap();
        reopened.save(&recreated).unwrap();
        let transaction = reopened.transaction().unwrap();
        assert!(transaction.current_saved_tls_key(&system_trust).is_err());
        assert!(transaction.replace_saved_ca(&system_trust, None).is_err());
        assert_eq!(transaction.current_saved_tls_key(&recreated).unwrap(), reopened.credential_key(&recreated));
        assert_ne!(reopened.credential_key(&recreated), key);
    }

    #[test]
    fn saved_tls_rollover_keeps_the_legacy_job_pin_bound_to_the_same_profile_and_endpoint() {
        let old_ca = "-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----";
        let next_ca = "-----BEGIN CERTIFICATE-----\nBAUG\n-----END CERTIFICATE-----";
        let final_ca = "-----BEGIN CERTIFICATE-----\nBwgJ\n-----END CERTIFICATE-----";
        for engine in [Engine::Postgres, Engine::Mysql] {
            let directory = tempfile::tempdir().unwrap();
            let store = Store::open(directory.path()).unwrap();
            let endpoint = Endpoint::parse_for(engine, "reader@db.example Warehouse").unwrap();
            let saved = Profile::new("Warehouse", endpoint, Some(old_ca.into()), Environment::Staging).unwrap();
            store.save(&saved).unwrap();
            let credential_key = store.credential_key(&saved);
            let legacy_bytes = serde_json::to_vec(&(&saved.endpoint, &saved.ca)).unwrap();
            let legacy_fingerprint: String = ring::digest::digest(&SHA256, &legacy_bytes).as_ref().iter().map(|byte| format!("{byte:02x}")).collect();
            assert_eq!(saved.recovery_source_fingerprint().as_deref(), Some(legacy_fingerprint.as_str()));
            let catalog = directory.path().join(CATALOG_NAME);
            let transaction = store.transaction().unwrap();
            transaction.replace_saved_ca(&saved, Some(old_ca.into())).unwrap();
            assert!(store.load().unwrap()[0].recovery_binding.is_none());
            transaction.replace_saved_ca(&saved, Some(next_ca.into())).unwrap();
            let first = store.load().unwrap().remove(0);
            assert_eq!(first.recovery_source_fingerprint().as_deref(), Some(legacy_fingerprint.as_str()));
            assert!(transaction.replace_saved_ca(&saved, Some(next_ca.into())).is_err());
            transaction.replace_saved_ca(&first, Some(final_ca.into())).unwrap();
            let second = store.load().unwrap().remove(0);
            let initial_pin = first.recovery_binding.as_ref().unwrap();
            let updated_pin = second.recovery_binding.as_ref().unwrap();
            assert_eq!((&updated_pin.endpoint, &updated_pin.legacy_source), (&initial_pin.endpoint, &initial_pin.legacy_source));
            assert_ne!(updated_pin.current_trust, initial_pin.current_trust);
            assert_eq!(second.recovery_source_fingerprint().as_deref(), Some(legacy_fingerprint.as_str()));
            assert_eq!(transaction.current_saved_tls_key(&second).unwrap(), credential_key);
            assert_eq!(second.ca.as_deref(), Some(final_ca));
            assert_eq!((&second.endpoint, second.id(), &second.name, second.environment), (&saved.endpoint, saved.id(), &saved.name, saved.environment));

            let system_trust = transaction.replace_saved_ca(&second, None);
            assert_eq!(system_trust.is_ok(), engine == Engine::Postgres && cfg!(not(windows)));
            let current = store.load().unwrap().remove(0);
            assert_eq!(current.ca.as_deref(), if system_trust.is_ok() { None } else { Some(final_ca) });
            assert_eq!(current.recovery_source_fingerprint().as_deref(), Some(legacy_fingerprint.as_str()));
            drop(transaction);

            let intact = fs::read(&catalog).unwrap();
            let persisted: serde_json::Value = serde_json::from_slice(&intact).unwrap();
            assert_eq!(persisted["version"], TLS_ROLLOVER_CATALOG_VERSION);
            for (pointer, value) in [
                ("/version", MYSQL_CATALOG_VERSION.into()),
                ("/profiles/0/endpoint/port", 9999.into()),
                ("/profiles/0/endpoint/database", "warehouse".into()),
                ("/profiles/0/id", "99".repeat(16).into()),
                ("/profiles/0/recovery_binding/legacy_source", "invalid".into()),
                ("/profiles/0/recovery_binding", serde_json::Value::Null),
                ("/profiles/0/recovery_binding", serde_json::json!([updated_pin.endpoint, updated_pin.legacy_source, updated_pin.current_trust])),
            ] {
                let mut changed = persisted.clone();
                *changed.pointer_mut(pointer).unwrap() = value;
                fs::write(&catalog, serde_json::to_vec(&changed).unwrap()).unwrap();
                assert!(store.load().is_err(), "invalid recovery scope accepted at {pointer}");
            }
            let mut changed = persisted;
            changed["profiles"][0]["ca"] = next_ca.into();
            fs::write(&catalog, serde_json::to_vec(&changed).unwrap()).unwrap();
            assert!(store.load().is_err(), "edited trust must not keep the old recovery binding");
            fs::write(&catalog, intact).unwrap();
            store.remove(&current).unwrap();
            let mut recreated = Profile::new(&current.name, current.endpoint.clone(), current.ca.clone(), current.environment).unwrap();
            recreated.recovery_binding = current.recovery_binding;
            assert!(store.save(&recreated).is_err(), "a new profile cannot copy the old recovery binding");
        }
    }

    #[test]
    fn reviewed_action_requires_current_eligible_profile_and_holds_the_catalog_lock() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let development = Profile { environment: Environment::Development, ..profile("Dev", None) };
        let production = Profile { environment: Environment::Production, ..profile("Prod", None) };
        store.save(&development).unwrap();
        store.save(&production).unwrap();

        let stale = Profile { environment: Environment::Staging, ..development.clone() };
        assert!(store.with_current_profile(&stale, || panic!("stale profile authorized")).is_err());
        assert!(store.with_current_profile(&production, || panic!("production profile authorized")).is_err());

        let answer = store
            .with_current_profile(&development, || {
                assert!(store.remove(&development).is_err());
                assert!(store.with_current_profile(&development, || panic!("busy catalog authorized")).is_err());
                42
            })
            .unwrap();
        assert_eq!(answer, 42);
        store.remove(&development).unwrap();
        assert!(store.with_current_profile(&development, || panic!("removed profile authorized")).is_err());
    }

    #[test]
    fn nonblocking_profile_transaction_distinguishes_a_busy_catalog_from_an_invalid_lock() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let owner = store.try_transaction().unwrap().expect("fresh catalog lock");
        assert!(store.try_transaction().unwrap().is_none());
        let busy = store.transaction().err().expect("existing callers still receive a busy error");
        assert_eq!(busy.to_string(), std::fs::TryLockError::WouldBlock.to_string());
        drop(owner);
        assert!(store.try_transaction().unwrap().is_some());

        let lock = directory.path().join("profiles.lock");
        fs::remove_file(&lock).unwrap();
        fs::create_dir(lock).unwrap();
        assert!(store.try_transaction().is_err());
    }

    #[test]
    fn connection_lease_pins_exact_saved_password_and_certificate_profiles() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let ca = "-----BEGIN CERTIFICATE-----\nAQID\n-----END CERTIFICATE-----";
        let password = profile("Password profile", Some(ca.into()));
        let identity = super::super::client_identity::Identity::new("fixture certificate".into(), "fixture key".into()).unwrap();
        let endpoint = password.endpoint.clone().with_client_identity(identity).unwrap().without_client_identity();
        let certificate = Profile::new("Certificate profile", endpoint, Some(ca.into()), Environment::Unclassified).unwrap();
        store.save(&password).unwrap();
        store.save(&certificate).unwrap();

        let lease = store.lease_current_connection(&password).unwrap();
        assert_eq!(lease.require_current_connection(&password), Ok(()));
        assert_eq!(store.lease_current_connection(&certificate).err(), Some(ConnectionLeaseError::Busy));
        let new_ca = "-----BEGIN CERTIFICATE-----\nBAUG\n-----END CERTIFICATE-----";
        lease.replace_saved_ca(&password, Some(new_ca.into())).unwrap();
        assert_eq!(lease.require_current_connection(&password), Err(ConnectionLeaseError::Changed));
        drop(lease);

        assert_eq!(store.lease_current_connection(&password).err(), Some(ConnectionLeaseError::Changed));
        let lease = store.lease_current_connection(&certificate).unwrap();
        assert_eq!(lease.require_current_connection(&certificate), Ok(()));
        drop(lease);
        store.remove(&certificate).unwrap();
        assert_eq!(store.lease_current_connection(&certificate).err(), Some(ConnectionLeaseError::Changed));

        fs::write(directory.path().join(CATALOG_NAME), b"invalid catalog").unwrap();
        assert_eq!(store.lease_current_connection(&password).err(), Some(ConnectionLeaseError::Unavailable));
        assert!(store.try_transaction().unwrap().is_some(), "failed validation releases the catalog lock");
    }

    #[test]
    fn sql_server_row_write_checks_the_exact_saved_profile_and_holds_its_lock() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(&directory.path().join("catalog")).unwrap();
        let target = Endpoint::parse_for(Engine::SqlServer, "reader@db.example Fixture").unwrap();
        let saved = Profile::new("SQL Server", target, None, Environment::Staging).unwrap();
        store.save(&saved).unwrap();
        let machine = directory.path().join("device-policy.json");
        fs::write(
            &machine,
            br#"{"version":2,"allowed_write_environments":["staging"],"endpoints":[{"engine":"sqlserver","host":"DB.EXAMPLE","port":1433,"database":"Fixture","environment":"staging"}]}"#,
        )
        .unwrap();
        let scope = store.test_sqlserver_row_policy(policy::Policy::read_paths(&machine, None));
        let stale = Profile { name: "Renamed profile".into(), ..saved.clone() };
        assert!(store.with_current_sqlserver_row_profile(&stale, || panic!("stale profile authorized")).is_err());
        assert!(store.with_current_profile(&saved, || panic!("generic review authorized")).is_err());
        let answer = store
            .with_current_sqlserver_row_profile(&saved, || {
                assert!(store.remove(&saved).is_err());
                42
            })
            .unwrap();
        assert_eq!(answer, 42);
        drop(scope);
        let _deny = store.test_sqlserver_row_policy(policy::Policy::unavailable());
        let error = store.with_current_sqlserver_row_profile(&saved, || panic!("revoked profile authorized")).unwrap_err();
        assert!(error.downcast_ref::<policy::Denied>().is_some());
    }

    #[test]
    fn password_key_requires_exact_current_profile_and_held_catalog_lock() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        let password = Profile { environment: Environment::Production, ..profile("Password profile", None) };
        let mut stale = password.clone();
        stale.endpoint = stale.endpoint.with_ssh_bastion(Some("different-route")).unwrap();
        let identity = super::super::client_identity::Identity::new("fixture certificate".into(), "fixture key".into()).unwrap();
        let endpoint = password.endpoint.clone().with_client_identity(identity).unwrap().without_client_identity();
        let certificate = Profile::new("Certificate profile", endpoint, None, Environment::Unclassified).unwrap();
        store.save(&password).unwrap();
        store.save(&certificate).unwrap();

        let transaction = store.transaction().unwrap();
        assert_eq!(transaction.current_password_key(&password).unwrap(), store.credential_key(&password));
        assert!(transaction.current_password_key(&stale).is_err());
        assert!(transaction.current_password_key(&certificate).is_err());
        assert!(store.transaction().is_err(), "another writer must wait for the credential operation to finish");
        drop(transaction);

        store.remove(&password).unwrap();
        assert!(store.transaction().unwrap().current_password_key(&password).is_err());
    }

    #[test]
    fn profiles_refuse_busy_or_unrecognized_catalogs_and_private_pem() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let profile = profile("Read only", None);
        let lock = File::create(dir.path().join("profiles.lock")).unwrap();
        lock.try_lock().unwrap();
        assert!(store.save(&profile).is_err());
        assert!(store.load().unwrap().is_empty());
        drop(lock);
        store.save(&profile).unwrap();

        let path = store.directory.join(CATALOG_NAME);
        let unsupported = br#"{"version":255,"profiles":[]}"#;
        fs::write(&path, unsupported).unwrap();
        assert!(store.load().is_err());
        assert!(store.save(&profile).is_err());
        assert_eq!(fs::read(&path).unwrap(), unsupported);
        assert!(!certificate_bundle("-----BEGIN PRIVATE KEY-----\nYQ==\n-----END PRIVATE KEY-----\n"));
        assert!(!certificate_bundle("-----BEGIN CERTIFICATE-----\n-----END CERTIFICATE-----\n"));
        assert!(!certificate_bundle(&"a".repeat(MAX_CA_BYTES as usize + 1)));
    }
}
