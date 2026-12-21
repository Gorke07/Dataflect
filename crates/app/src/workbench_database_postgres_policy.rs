//! Read administrator-managed server write policy without caching authority.

use std::ffi::OsString;
use std::fmt;
use std::io::{self, Read, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use serde::de::{IntoDeserializer, MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer, Serialize};

use super::{Endpoint, Engine, Environment, device_file, valid_endpoint_host, valid_ssh_bastion, valid_ssh_jumps};

pub(super) const SUPPLEMENTAL_ENV: &str = "DATAFLECT_DATABASE_POLICY";
pub(super) const DENIED_MESSAGE: &str = "This database write is disabled by the managed database policy.";
pub(crate) const CHECK_DATABASE_WRITE_POLICY_ARG: &str = "--check-database-write-policy";
const VALIDATE_STDIN_ARG: &str = "--validate-stdin";
const MAX_POLICY_BYTES: u64 = 16 * 1024;
const MAX_ENDPOINTS: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Status {
    Unmanaged,
    Managed,
    Unavailable,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum CheckStatus {
    PolicyValid,
    Managed,
    NotConfigured,
    PolicyInvalid,
}

#[derive(Serialize)]
struct CheckReport {
    version: u8,
    status: CheckStatus,
}

/// Check write policy without launching the workspace or connecting to a database.
pub(crate) fn check_database_write_policy_cli(args: impl Iterator<Item = OsString>) -> i32 {
    let code = check_cli(args, io::stdin().lock(), io::stdout().lock(), || Policy::read().status());
    if code == 2 {
        eprintln!("usage: dataflect {CHECK_DATABASE_WRITE_POLICY_ARG} [{VALIDATE_STDIN_ARG}]");
    }
    code
}

fn check_cli(mut args: impl Iterator<Item = OsString>, input: impl Read, mut output: impl Write, installed: impl FnOnce() -> Status) -> i32 {
    let status = match args.next() {
        None => match installed() {
            Status::Managed => CheckStatus::Managed,
            Status::Unmanaged => CheckStatus::NotConfigured,
            Status::Unavailable => CheckStatus::PolicyInvalid,
        },
        Some(mode) if mode == VALIDATE_STDIN_ARG && args.next().is_none() => {
            let mut content = Vec::new();
            if input.take(MAX_POLICY_BYTES + 1).read_to_end(&mut content).is_ok() && decode(&content).is_ok() {
                CheckStatus::PolicyValid
            } else {
                CheckStatus::PolicyInvalid
            }
        }
        Some(_) => return 2,
    };
    let report = CheckReport { version: 1, status };
    if serde_json::to_writer(&mut output, &report).is_err() || writeln!(output).is_err() || output.flush().is_err() {
        return 1;
    }
    i32::from(matches!(status, CheckStatus::PolicyInvalid))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Policy {
    allowed: Allowed,
    status: Status,
    endpoints: [Option<Vec<EndpointRule>>; 2],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Classification {
    Local,
    Managed(Environment),
    Unlisted,
    Conflict,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct EndpointRule {
    key: EndpointKey,
    environment: Environment,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct EndpointKey {
    engine: Engine,
    host: Host,
    port: u16,
    database: String,
    ssh_bastion: Option<String>,
    /// The jump hosts before the bastion, in order: a rule for the bastion alone does not cover a chain.
    ssh_jumps: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Host {
    Address(IpAddr),
    Dns(String),
}

impl Host {
    fn normalized(host: &str) -> Self {
        match host.parse::<IpAddr>() {
            Ok(address) => Self::Address(address.to_canonical()),
            Err(_) => Self::Dns(host.to_ascii_lowercase()),
        }
    }

    fn matches(&self, host: &str) -> bool {
        match self {
            Self::Address(address) => host.parse::<IpAddr>().is_ok_and(|peer| peer.to_canonical() == *address),
            Self::Dns(dns) => dns.eq_ignore_ascii_case(host),
        }
    }
}

impl EndpointKey {
    fn matches(&self, endpoint: &Endpoint) -> bool {
        self.engine == endpoint.engine
            && self.port == endpoint.port
            && self.database == endpoint.database
            && self.ssh_bastion.as_deref() == endpoint.ssh_bastion()
            && self.ssh_jumps == endpoint.ssh_jumps()
            && self.host.matches(&endpoint.host)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Allowed {
    development: bool,
    staging: bool,
}

impl Allowed {
    const ALL: Self = Self { development: true, staging: true };

    fn intersect(self, other: Self) -> Self {
        Self { development: self.development && other.development, staging: self.staging && other.staging }
    }

    fn contains(self, environment: Environment) -> bool {
        match environment {
            Environment::Development => self.development,
            Environment::Staging => self.staging,
            Environment::Unclassified | Environment::Production => false,
        }
    }
}

impl Default for Policy {
    fn default() -> Self {
        Self::unavailable()
    }
}

impl Policy {
    pub(super) const fn unavailable() -> Self {
        Self { allowed: Allowed { development: false, staging: false }, status: Status::Unavailable, endpoints: [None, None] }
    }

    pub(super) fn read() -> Self {
        let Some(system) = system_path() else { return Self::unavailable() };
        let supplemental = std::env::var_os(SUPPLEMENTAL_ENV);
        let base = device_file::read(&system, MAX_POLICY_BYTES).map_err(|_| ()).and_then(|content| content.as_deref().map(decode).transpose());
        Self::with_supplemental(base, supplemental.as_deref().map(Path::new))
    }

    pub(super) fn allows_for(&self, endpoint: &Endpoint, environment: Environment) -> bool {
        if !endpoint.engine.supports_full_workspace() {
            return false;
        }
        self.allowed.contains(environment)
            && match self.classification(endpoint) {
                Classification::Local => true,
                Classification::Managed(required) => required == environment,
                Classification::Unlisted | Classification::Conflict => false,
            }
    }

    /// Whether a reviewed SQL write may target this connection: as reviewed writes for PostgreSQL and MySQL, and
    /// only as a row edit for SQL Server.
    pub(super) fn allows_sql_write(&self, endpoint: &Endpoint, environment: Environment) -> bool {
        self.allows_for(endpoint, environment) || self.allows_sqlserver_row_write(endpoint, environment)
    }

    pub(super) fn allows_sqlserver_row_write(&self, endpoint: &Endpoint, environment: Environment) -> bool {
        endpoint.engine == Engine::SqlServer
            && endpoint.validated()
            && self.status == Status::Managed
            && self.endpoints[0].is_some()
            && self.allowed.contains(environment)
            && self.classification(endpoint) == Classification::Managed(environment)
    }

    pub(super) fn classification(&self, endpoint: &Endpoint) -> Classification {
        if self.status == Status::Unavailable {
            return Classification::Unlisted;
        }
        let mut environment = None;
        for rules in self.endpoints.iter().flatten() {
            let Some(current) = rules.iter().find(|rule| rule.key.matches(endpoint)).map(|rule| rule.environment) else {
                return Classification::Unlisted;
            };
            if environment.is_some_and(|previous| previous != current) {
                return Classification::Conflict;
            }
            environment = Some(current);
        }
        environment.map_or(Classification::Local, Classification::Managed)
    }

    pub(super) fn status(&self) -> Status {
        self.status
    }

    #[cfg(test)]
    pub(super) fn read_paths(system: &Path, supplemental: Option<&Path>) -> Self {
        Self::with_supplemental(read_policy_file(system), supplemental)
    }

    fn with_supplemental(system: Result<Option<Document>, ()>, supplemental: Option<&Path>) -> Self {
        let Ok(system) = system else { return Self::unavailable() };
        let extra = if let Some(path) = supplemental {
            if !path.is_absolute() {
                return Self::unavailable();
            }
            let Ok(Some(policy)) = read_policy_file(path) else { return Self::unavailable() };
            Some(policy)
        } else {
            None
        };
        let status = if system.is_some() || extra.is_some() { Status::Managed } else { Status::Unmanaged };
        let system = system.unwrap_or_default();
        let extra = extra.unwrap_or_default();
        let allowed = system.allowed.intersect(extra.allowed);
        Self { allowed, status, endpoints: [system.endpoints, extra.endpoints] }
    }
}

#[cfg(target_os = "macos")]
pub(super) fn system_path() -> Option<PathBuf> {
    Some(PathBuf::from("/Library/Application Support/Dataflect/database-policy.json"))
}

#[cfg(target_os = "linux")]
pub(super) fn system_path() -> Option<PathBuf> {
    Some(PathBuf::from("/etc/dataflect/database-policy.json"))
}

#[cfg(windows)]
pub(super) fn system_path() -> Option<PathBuf> {
    use std::ffi::OsString;
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{FOLDERID_ProgramData, KF_FLAG_DEFAULT, SHGetKnownFolderPath};

    // SAFETY: The known-folder ID is valid and no user token is needed for this machine folder.
    let raw = unsafe { SHGetKnownFolderPath(&FOLDERID_ProgramData, KF_FLAG_DEFAULT, None) }.ok()?;
    if raw.is_null() {
        return None;
    }
    // SAFETY: The shell returned an allocated NUL-terminated UTF-16 path.
    let path = PathBuf::from(OsString::from_wide(unsafe { raw.as_wide() }));
    // SAFETY: The copied path no longer borrows the shell allocation.
    unsafe { CoTaskMemFree(Some(raw.0.cast())) };
    path.is_absolute().then(|| path.join("Dataflect").join("database-policy.json"))
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub(super) fn system_path() -> Option<PathBuf> {
    None
}

fn read_policy_file(path: &Path) -> Result<Option<Document>, ()> {
    device_file::read_supplemental(path, MAX_POLICY_BYTES).map_err(|_| ())?.as_deref().map(decode).transpose()
}

#[derive(Debug, Eq, PartialEq)]
struct Document {
    allowed: Allowed,
    endpoints: Option<Vec<EndpointRule>>,
}

impl Default for Document {
    fn default() -> Self {
        Self { allowed: Allowed::ALL, endpoints: None }
    }
}

fn decode(content: &[u8]) -> Result<Document, ()> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Wire {
        version: u8,
        allowed_write_environments: Vec<PolicyString<Environment>>,
        #[serde(default, deserialize_with = "present")]
        endpoints: Option<Vec<PolicyObject<WireRule>>>,
    }

    if content.len() as u64 > MAX_POLICY_BYTES {
        return Err(());
    }
    let PolicyObject(document) = serde_json::from_slice::<PolicyObject<Wire>>(content).map_err(|_| ())?;
    let endpoints = match (document.version, document.endpoints) {
        (1, None) => None,
        (2, Some(rules)) => Some(decode_rules(rules)?),
        _ => return Err(()),
    };
    let mut allowed = Allowed::default();
    for PolicyString(environment) in document.allowed_write_environments {
        let member = match environment {
            Environment::Development => &mut allowed.development,
            Environment::Staging => &mut allowed.staging,
            Environment::Unclassified | Environment::Production => return Err(()),
        };
        if std::mem::replace(member, true) {
            return Err(());
        }
    }
    Ok(Document { allowed, endpoints })
}

// Serde named structs also accept positional sequences by default. Restrict
// both policy levels to objects while retaining duplicate-field detection.
struct PolicyObject<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for PolicyObject<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ObjectVisitor<T>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for ObjectVisitor<T> {
            type Value = PolicyObject<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a policy object")
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                T::deserialize(MapAccessDeserializer::new(map)).map(PolicyObject)
            }
        }

        deserializer.deserialize_map(ObjectVisitor(std::marker::PhantomData))
    }
}

// A policy enum uses its existing serialized spelling, in a JSON string only.
struct PolicyString<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for PolicyString<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        T::deserialize(String::deserialize(deserializer)?.into_deserializer()).map(Self)
    }
}

fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(deserializer: D) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WireRule {
    engine: PolicyString<Engine>,
    host: String,
    port: u16,
    database: String,
    #[serde(default, deserialize_with = "present")]
    ssh_bastion: Option<String>,
    /// Present only with at least one jump host, as the driver reads it.
    #[serde(default, deserialize_with = "present")]
    ssh_jumps: Option<Vec<String>>,
    environment: PolicyString<Environment>,
}

fn decode_rules(wire: Vec<PolicyObject<WireRule>>) -> Result<Vec<EndpointRule>, ()> {
    if wire.len() > MAX_ENDPOINTS {
        return Err(());
    }
    let mut rules = Vec::<EndpointRule>::with_capacity(wire.len());
    for PolicyObject(rule) in wire {
        if rule.port == 0
            || !valid_endpoint_host(&rule.host)
            || rule.database.trim().is_empty()
            || rule.database.chars().count() > 256
            || rule.database.chars().any(|ch| ext_manifest::is_deceptive(ch) || matches!(ch, '\u{2028}' | '\u{2029}'))
            || rule.ssh_bastion.as_deref().is_some_and(|alias| !valid_ssh_bastion(alias))
            || rule.ssh_jumps.as_deref().is_some_and(|jumps| rule.ssh_bastion.is_none() || !valid_ssh_jumps(jumps))
            || rule.engine.0 == Engine::SqlServer && (rule.ssh_bastion.is_some() || rule.database.encode_utf16().count() > 128)
        {
            return Err(());
        }
        let key = EndpointKey {
            engine: rule.engine.0,
            host: Host::normalized(&rule.host),
            port: rule.port,
            database: rule.database,
            ssh_bastion: rule.ssh_bastion,
            ssh_jumps: rule.ssh_jumps.unwrap_or_default(),
        };
        if rules.iter().any(|existing| existing.key == key) {
            return Err(());
        }
        rules.push(EndpointRule { key, environment: rule.environment.0 });
    }
    Ok(rules)
}

#[derive(Debug)]
pub(super) struct Denied;

impl fmt::Display for Denied {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(DENIED_MESSAGE)
    }
}

impl std::error::Error for Denied {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn endpoint() -> Endpoint {
        Endpoint::parse_for(Engine::Postgres, "operator@db.example inventory").unwrap()
    }

    fn file(path: &Path, document: &[u8]) {
        std::fs::write(path, document).unwrap();
    }

    #[test]
    fn database_policy_cli_validates_stdin_without_loading_installed_policy() {
        let check = |bytes: &[u8], expected, status| {
            let mut output = Vec::new();
            assert_eq!(check_cli([VALIDATE_STDIN_ARG.into()].into_iter(), bytes, &mut output, || panic!("loaded installed policy")), expected);
            assert_eq!(serde_json::from_slice::<Value>(&output).unwrap(), json!({"version": 1, "status": status}));
            assert!(output.ends_with(b"\n"));
        };
        let valid = br#"{"version":2,"allowed_write_environments":["staging"],"endpoints":[{"engine":"postgres","host":"private.example","port":5432,"database":"personal","environment":"staging"}]}"#;
        check(valid, 0, "policy_valid");
        let mut maximum = valid.to_vec();
        maximum.resize(MAX_POLICY_BYTES as usize, b' ');
        check(&maximum, 0, "policy_valid");
        maximum.push(b' ');
        check(&maximum, 1, "policy_invalid");
        check(br#"{"version":1,"version":1,"allowed_write_environments":[]}"#, 1, "policy_invalid");
        check(br#"{"version":1,"allowed_write_environments":[],"password":"secret"}"#, 1, "policy_invalid");
        check(b"", 1, "policy_invalid");
    }

    #[test]
    fn database_policy_cli_reports_installed_status_and_rejects_extra_arguments() {
        let directory = tempfile::tempdir().unwrap();
        let system = directory.path().join("system.json");
        let extra = directory.path().join("extra.json");
        let check = |extra: Option<&Path>, code, status| {
            let mut output = Vec::new();
            assert_eq!(check_cli(std::iter::empty(), io::empty(), &mut output, || Policy::read_paths(&system, extra).status()), code);
            assert_eq!(serde_json::from_slice::<Value>(&output).unwrap(), json!({"version": 1, "status": status}));
        };
        check(None, 0, "not_configured");
        check(Some(&extra), 1, "policy_invalid");
        let valid = br#"{"version":1,"allowed_write_environments":[]}"#;
        file(&system, valid);
        check(None, 0, "managed");
        file(&extra, valid);
        check(Some(&extra), 0, "managed");
        file(&extra, b"invalid");
        check(Some(&extra), 1, "policy_invalid");

        for args in [vec!["other"], vec![VALIDATE_STDIN_ARG, "other"]] {
            let mut output = Vec::new();
            assert_eq!(check_cli(args.into_iter().map(OsString::from), io::empty(), &mut output, || panic!("loaded installed policy")), 2);
            assert!(output.is_empty());
        }
    }

    #[test]
    fn database_policy_accepts_only_the_versioned_write_subset() {
        let parsed = decode(br#"{"version":1,"allowed_write_environments":["staging"]}"#).unwrap();
        assert_eq!(parsed.allowed, Allowed { development: false, staging: true });
        assert_eq!(decode(br#"{"version":1,"allowed_write_environments":[]}"#).unwrap().allowed, Allowed::default());
        for invalid in [
            br#"{"version":1,"allowed_write_environments":["production"]}"#.as_slice(),
            br#"{"version":1,"allowed_write_environments":["unclassified"]}"#,
            br#"{"version":1,"allowed_write_environments":["development","development"]}"#,
            br#"{"version":1,"allowed_write_environments":["Development"]}"#,
            br#"{"version":2,"allowed_write_environments":[]}"#,
            br#"{"version":1,"allowed_write_environments":null}"#,
            br#"{"version":1,"allowed_write_environments":[],"password":"secret"}"#,
            br#"{"version":1,"allowed_write_environments":[],"allowed_write_environments":[]}"#,
            br#"{"version":1,"version":1,"allowed_write_environments":[]}"#,
        ] {
            assert!(decode(invalid).is_err());
        }
        assert!(decode(&vec![b' '; MAX_POLICY_BYTES as usize + 1]).is_err());
    }

    #[test]
    fn database_policy_rejects_positional_structs_and_externally_tagged_enums() {
        for invalid in [
            br#"[1,["staging"]]"#.as_slice(),
            br#"[2,["staging"],[]]"#,
            br#"{"version":2,"allowed_write_environments":[],"endpoints":[["postgres","localhost",5432,"db","Route_1","staging"]]}"#,
            br#"{"version":1,"allowed_write_environments":[{"staging":null}]}"#,
            br#"{"version":2,"allowed_write_environments":[],"endpoints":[{"engine":{"postgres":null},"host":"localhost","port":5432,"database":"db","environment":"staging"}]}"#,
            br#"{"version":2,"allowed_write_environments":[],"endpoints":[{"engine":"postgres","host":"localhost","port":5432,"database":"db","environment":{"staging":null}}]}"#,
        ] {
            assert!(decode(invalid).is_err());
        }
    }

    #[test]
    fn database_policy_intersects_sources_and_rereads_changes() {
        let directory = tempfile::tempdir().unwrap();
        let system = directory.path().join("system.json");
        let extra = directory.path().join("extra.json");
        let unmanaged = Policy::read_paths(&system, None);
        assert_eq!(unmanaged.status(), Status::Unmanaged);
        assert!(unmanaged.allows_for(&endpoint(), Environment::Development) && unmanaged.allows_for(&endpoint(), Environment::Staging));
        assert!(!unmanaged.allows_for(&endpoint(), Environment::Production) && !unmanaged.allows_for(&endpoint(), Environment::Unclassified));
        assert_eq!(Policy::read_paths(&system, Some(&extra)), Policy::unavailable());
        assert_eq!(Policy::read_paths(&system, Some(Path::new("relative.json"))), Policy::unavailable());

        file(&system, br#"{"version":1,"allowed_write_environments":["development"]}"#);
        file(&extra, br#"{"version":1,"allowed_write_environments":["staging","development"]}"#);
        let allowed = Policy::read_paths(&system, Some(&extra));
        assert_eq!(allowed.status(), Status::Managed);
        assert!(allowed.allows_for(&endpoint(), Environment::Development) && !allowed.allows_for(&endpoint(), Environment::Staging));
        file(&extra, br#"{"version":1,"allowed_write_environments":["staging"]}"#);
        let denied = Policy::read_paths(&system, Some(&extra));
        assert_eq!(denied.status(), Status::Managed);
        assert!(!denied.allows_for(&endpoint(), Environment::Development) && !denied.allows_for(&endpoint(), Environment::Staging));

        file(&extra, b"{");
        assert_eq!(Policy::read_paths(&system, Some(&extra)), Policy::unavailable());
        file(&system, b"");
        assert_eq!(Policy::read_paths(&system, None), Policy::unavailable());
        assert!(!Policy::default().allows_for(&endpoint(), Environment::Development));
    }

    #[test]
    fn database_policy_refuses_nonregular_and_oversized_files() {
        let directory = tempfile::tempdir().unwrap();
        let system = directory.path().join("system.json");
        assert_eq!(Policy::read_paths(directory.path(), None), Policy::unavailable());
        file(&system, br#"{"version":1,"allowed_write_environments":["development"]}"#);
        #[cfg(unix)]
        {
            let link = directory.path().join("linked.json");
            std::os::unix::fs::symlink(&system, &link).unwrap();
            assert_eq!(Policy::read_paths(&link, None), Policy::unavailable());
        }
        std::fs::File::create(&system).unwrap().set_len(MAX_POLICY_BYTES + 1).unwrap();
        assert_eq!(Policy::read_paths(&system, None), Policy::unavailable());
    }

    fn rule(host: &str, environment: &str) -> Value {
        json!({"engine":"postgres","host":host,"port":5432,"database":"inventory","environment":environment})
    }

    fn v2(endpoints: Vec<Value>) -> Value {
        json!({"version":2,"allowed_write_environments":["development","staging"],"endpoints":endpoints})
    }

    fn decode_value(document: &Value) -> Result<Document, ()> {
        decode(&serde_json::to_vec(document).unwrap())
    }

    #[test]
    fn v2_policy_requires_strict_versioned_endpoint_rules_and_normalized_uniqueness() {
        assert!(decode_value(&v2(vec![])).unwrap().endpoints.unwrap().is_empty());
        assert!(decode_value(&v2(vec![rule("Db.Example.", "production")])).is_ok());
        assert!(decode_value(&v2(vec![rule("Db.Example.", "production"), rule("db.example", "staging")])).is_ok());
        for (first, duplicate) in [("D.B.", "d.b."), ("192.0.2.7", "::ffff:192.0.2.7"), ("2001:db8::1", "2001:0db8:0:0:0:0:0:1")] {
            assert!(decode_value(&v2(vec![rule(first, "development"), rule(duplicate, "staging")])).is_err());
        }
        for (key, value) in [
            ("user", json!("wrong")),
            ("engine", json!("sqlite")),
            ("host", json!("[::1]")),
            ("host", json!("fe80::1%eth0")),
            ("host", json!("host.example:5432")),
            ("host", json!("-invalid")),
            ("port", json!(0)),
            ("port", json!(65536)),
            ("database", json!(" ")),
            ("database", json!("hidden\u{2066}word")),
            ("ssh_bastion", Value::Null),
            ("ssh_bastion", json!("-unsafe")),
            ("environment", json!("release")),
        ] {
            let mut endpoint = rule("db.example", "development");
            endpoint[key] = value;
            assert!(decode_value(&v2(vec![endpoint])).is_err(), "{key}");
        }
        let oversized_rules = (0..=MAX_ENDPOINTS).map(|index| rule(&format!("db-{index}.example"), "development")).collect();
        assert!(decode_value(&v2(oversized_rules)).is_err());
        for invalid in [
            br#"{"version":1,"allowed_write_environments":[],"endpoints":[]}"#.as_slice(),
            br#"{"version":1,"allowed_write_environments":[],"endpoints":null}"#,
            br#"{"version":2,"allowed_write_environments":[]}"#,
            br#"{"version":2,"allowed_write_environments":[],"endpoints":null}"#,
            br#"{"version":2,"allowed_write_environments":[],"endpoints":[],"endpoints":[]}"#,
        ] {
            assert!(decode(invalid).is_err());
        }
    }

    #[test]
    fn v2_policy_requires_each_file_to_agree_with_the_saved_endpoint_and_environment() {
        let directory = tempfile::tempdir().unwrap();
        let system = directory.path().join("system.json");
        let extra = directory.path().join("extra.json");
        let set = |path: &Path, document: Value| file(path, &serde_json::to_vec(&document).unwrap());
        let mut routed_rule = rule("Db.Example.", "staging");
        routed_rule["ssh_bastion"] = json!("Team_A");
        routed_rule["database"] = json!("Private DB");
        set(&system, v2(vec![routed_rule.clone()]));
        let endpoint =
            Endpoint::from_parts(Engine::Postgres, "other account", "db.example.", 5432, "Private DB").unwrap().with_ssh_bastion(Some("Team_A")).unwrap();
        let policy = Policy::read_paths(&system, None);
        assert_eq!(policy.classification(&endpoint), Classification::Managed(Environment::Staging));
        assert!(policy.allows_for(&endpoint, Environment::Staging));
        assert!(!policy.allows_for(&endpoint, Environment::Development));
        for peer in [
            endpoint.clone().with_ssh_bastion(None).unwrap(),
            endpoint.clone().with_ssh_bastion(Some("team_a")).unwrap(),
            Endpoint { host: "db.example".into(), ..endpoint.clone() },
            Endpoint { engine: Engine::Mysql, ..endpoint.clone() },
            Endpoint { port: 5433, ..endpoint.clone() },
            Endpoint { database: "private DB".into(), ..endpoint.clone() },
        ] {
            assert_eq!(policy.classification(&peer), Classification::Unlisted);
            assert!(!policy.allows_for(&peer, Environment::Staging));
        }

        set(&extra, v2(Vec::new()));
        assert_eq!(Policy::read_paths(&system, Some(&extra)).classification(&endpoint), Classification::Unlisted);
        let mut conflicting = routed_rule.clone();
        conflicting["environment"] = json!("production");
        set(&extra, v2(vec![conflicting]));
        assert_eq!(Policy::read_paths(&system, Some(&extra)).classification(&endpoint), Classification::Conflict);
        set(&extra, v2(vec![routed_rule.clone()]));
        assert!(Policy::read_paths(&system, Some(&extra)).allows_for(&endpoint, Environment::Staging));
        set(&extra, json!({"version":1,"allowed_write_environments":["development"]}));
        let restricted = Policy::read_paths(&system, Some(&extra));
        assert_eq!(restricted.classification(&endpoint), Classification::Managed(Environment::Staging));
        assert!(!restricted.allows_for(&endpoint, Environment::Staging));

        routed_rule["environment"] = json!("production");
        set(&system, v2(vec![routed_rule]));
        let production = Policy::read_paths(&system, None);
        assert_eq!(production.classification(&endpoint), Classification::Managed(Environment::Production));
        assert!(!production.allows_for(&endpoint, Environment::Production));

        set(&system, v2(vec![rule("::ffff:192.0.2.7", "staging")]));
        let ip = Endpoint::from_parts(Engine::Postgres, "different user", "192.0.2.7", 5432, "inventory").unwrap();
        assert!(Policy::read_paths(&system, None).allows_for(&ip, Environment::Staging));
    }

    /// A rule names a chain as the driver reads it: `ssh_jumps` only with a bastion, one to three aliases, never for
    /// SQL Server. A bastion rule does not cover a chain through it, and the order of the jump hosts counts.
    #[test]
    fn v2_rules_name_jump_hosts_in_order() {
        let directory = tempfile::tempdir().unwrap();
        let system = directory.path().join("system.json");
        let mut chain_rule = rule("db.example", "staging");
        chain_rule["ssh_bastion"] = json!("edge");
        chain_rule["ssh_jumps"] = json!(["outer", "inner"]);
        file(&system, &serde_json::to_vec(&v2(vec![chain_rule.clone()])).unwrap());
        let jumps = |names: &[&str]| names.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>();
        let bastion = Endpoint::from_parts(Engine::Postgres, "u", "db.example", 5432, "inventory").unwrap().with_ssh_bastion(Some("edge")).unwrap();
        let chain = bastion.clone().with_ssh_jumps(&jumps(&["outer", "inner"])).unwrap();
        let policy = Policy::read_paths(&system, None);
        assert_eq!(policy.classification(&chain), Classification::Managed(Environment::Staging));
        for peer in [bastion.clone(), bastion.clone().with_ssh_jumps(&jumps(&["inner", "outer"])).unwrap(), bastion.with_ssh_jumps(&jumps(&["outer"])).unwrap()]
        {
            assert_eq!(policy.classification(&peer), Classification::Unlisted, "{:?}", peer.ssh_jumps());
        }
        for invalid in [json!(null), json!([]), json!(["-x"]), json!(["a", "b", "c", "d"]), json!("outer")] {
            let mut broken = chain_rule.clone();
            broken["ssh_jumps"] = invalid.clone();
            assert!(decode_value(&v2(vec![broken])).is_err(), "{invalid}");
        }
        let mut unrouted = chain_rule.clone();
        unrouted.as_object_mut().unwrap().remove("ssh_bastion");
        assert!(decode_value(&v2(vec![unrouted])).is_err());
        let mut sqlserver = chain_rule;
        sqlserver["engine"] = json!("sqlserver");
        assert!(decode_value(&v2(vec![sqlserver])).is_err());
    }

    #[test]
    fn v2_classifies_direct_sql_server_without_enabling_workspace_writes() {
        let directory = tempfile::tempdir().unwrap();
        let system = directory.path().join("system.json");
        let mut direct = json!({"engine":"sqlserver", "host":"DB.Example", "port":1433, "database":"Fixture", "environment":"staging"});
        let endpoint = Endpoint::parse_for(Engine::SqlServer, "reader@db.example Fixture").unwrap();
        file(&system, &serde_json::to_vec(&v2(vec![direct.clone()])).unwrap());
        let policy = Policy::read_paths(&system, None);
        assert_eq!(policy.classification(&endpoint), Classification::Managed(Environment::Staging));
        assert!(!policy.allows_for(&endpoint, Environment::Staging));
        assert!(policy.allows_sqlserver_row_write(&endpoint, Environment::Staging));
        assert!(!policy.allows_sqlserver_row_write(&endpoint, Environment::Development));
        assert!(!policy.allows_sqlserver_row_write(&endpoint, Environment::Production));
        // A SQL write to SQL Server is allowed exactly where a row edit is.
        assert!(policy.allows_sql_write(&endpoint, Environment::Staging));
        assert!(!policy.allows_sql_write(&endpoint, Environment::Development));
        let wrong_database = Endpoint::parse_for(Engine::SqlServer, "reader@db.example fixture").unwrap();
        assert_eq!(policy.classification(&wrong_database), Classification::Unlisted);
        assert!(!policy.allows_sqlserver_row_write(&wrong_database, Environment::Staging));

        let absent = directory.path().join("absent.json");
        let legacy = directory.path().join("legacy.json");
        file(&legacy, br#"{"version":1,"allowed_write_environments":["staging"]}"#);
        assert!(!Policy::read_paths(&absent, Some(&system)).allows_sqlserver_row_write(&endpoint, Environment::Staging));
        assert!(!Policy::read_paths(&legacy, Some(&system)).allows_sqlserver_row_write(&endpoint, Environment::Staging));
        assert!(Policy::read_paths(&system, Some(&legacy)).allows_sqlserver_row_write(&endpoint, Environment::Staging));
        let extra = directory.path().join("extra.json");
        let mut conflict = direct.clone();
        conflict["environment"] = json!("development");
        file(&extra, &serde_json::to_vec(&v2(vec![conflict])).unwrap());
        assert!(!Policy::read_paths(&system, Some(&extra)).allows_sqlserver_row_write(&endpoint, Environment::Staging));
        file(&extra, br#"{"version":1,"allowed_write_environments":["development"]}"#);
        assert!(!Policy::read_paths(&system, Some(&extra)).allows_sqlserver_row_write(&endpoint, Environment::Staging));

        direct["ssh_bastion"] = json!("test");
        assert!(decode_value(&v2(vec![direct.clone()])).is_err());
        direct.as_object_mut().unwrap().remove("ssh_bastion");
        direct["database"] = json!("𐐀".repeat(64));
        assert!(decode_value(&v2(vec![direct.clone()])).is_ok());
        direct["database"] = json!("𐐀".repeat(65));
        assert!(decode_value(&v2(vec![direct])).is_err());
    }
}
