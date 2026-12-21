//! Credential-free server connection metadata for sharing between Dataflect installs.

use std::fmt;
use std::fs::{Metadata, OpenOptions};
use std::io::Read;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::{Endpoint, Engine, Environment, Profile};

pub(super) const MAX_BYTES: usize = 32 * 1024;
pub(super) const SUFFIX: &str = ".dataflect-connection.json";
const DIRECT_VERSION: u64 = 1;
const ROUTED_VERSION: u64 = 2;
const MYSQL_TIME_ZONE_VERSION: u64 = 3;
/// A route with jump hosts before its bastion, with or without a MySQL session time zone. Installs that predate it
/// refuse the file rather than connect through the bastion alone.
const JUMP_VERSION: u64 = 4;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct Template {
    pub(super) name: String,
    pub(super) endpoint: Endpoint,
    /// A label supplied by the sender. The importer chooses local access policy.
    pub(super) environment: Environment,
}

impl Template {
    pub(super) fn from_profile(profile: &Profile) -> Result<Self, TemplateError> {
        let template = Self { name: profile.name.clone(), endpoint: profile.endpoint.clone(), environment: profile.environment };
        template.validate()?;
        Ok(template)
    }

    pub(super) fn read(path: &Path) -> Result<Self, TemplateError> {
        check_file(&path.symlink_metadata().map_err(|_| TemplateError::Unreadable)?)?;
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let file = options.open(path).map_err(|_| TemplateError::Unreadable)?;
        let metadata = file.metadata().map_err(|_| TemplateError::Unreadable)?;
        check_file(&metadata)?;
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes).map_err(|_| TemplateError::Unreadable)?;
        Self::decode(&bytes)
    }

    pub(super) fn decode(bytes: &[u8]) -> Result<Self, TemplateError> {
        if bytes.len() > MAX_BYTES {
            return Err(TemplateError::TooLarge);
        }
        let wire: Wire = serde_json::from_slice(bytes).map_err(|_| TemplateError::Malformed)?;
        match wire.version {
            DIRECT_VERSION | ROUTED_VERSION | MYSQL_TIME_ZONE_VERSION if wire.ssh_jumps.is_some() => return Err(TemplateError::Malformed),
            JUMP_VERSION if wire.ssh_jumps.as_ref().is_none_or(Vec::is_empty) || wire.ssh_bastion.is_none() => return Err(TemplateError::Malformed),
            JUMP_VERSION => {}
            DIRECT_VERSION if wire.ssh_bastion.is_some() => return Err(TemplateError::Malformed),
            ROUTED_VERSION if wire.ssh_bastion.is_none() => return Err(TemplateError::Malformed),
            DIRECT_VERSION | ROUTED_VERSION if wire.mysql_session_time_zone.is_some() => return Err(TemplateError::Malformed),
            MYSQL_TIME_ZONE_VERSION if wire.mysql_session_time_zone.is_none() => return Err(TemplateError::Malformed),
            DIRECT_VERSION | ROUTED_VERSION | MYSQL_TIME_ZONE_VERSION => {}
            _ => return Err(TemplateError::UnsupportedVersion),
        }
        let endpoint = Endpoint::from_parts(wire.engine, &wire.user, &wire.host, wire.port, &wire.database)
            .and_then(|endpoint| endpoint.with_ssh_bastion(wire.ssh_bastion.as_deref()))
            .and_then(|endpoint| endpoint.with_ssh_jumps(wire.ssh_jumps.as_deref().unwrap_or_default()))
            .and_then(|endpoint| endpoint.with_mysql_session_time_zone(wire.mysql_session_time_zone.as_deref()))
            .ok_or(TemplateError::InvalidProfile)?;
        let template = Self { name: wire.name, endpoint, environment: wire.environment };
        template.validate()?;
        Ok(template)
    }

    pub(super) fn encode(&self) -> Result<Vec<u8>, TemplateError> {
        self.validate()?;
        let endpoint = &self.endpoint;
        let ssh_bastion = endpoint.ssh_bastion().map(str::to_owned);
        let mysql_session_time_zone = endpoint.mysql_session_time_zone().map(str::to_owned);
        let ssh_jumps = (!endpoint.ssh_jumps().is_empty()).then(|| endpoint.ssh_jumps().to_vec());
        let version = if ssh_jumps.is_some() {
            JUMP_VERSION
        } else if mysql_session_time_zone.is_some() {
            MYSQL_TIME_ZONE_VERSION
        } else if ssh_bastion.is_some() {
            ROUTED_VERSION
        } else {
            DIRECT_VERSION
        };
        let wire = Wire {
            version,
            name: self.name.clone(),
            engine: endpoint.engine,
            host: endpoint.host.clone(),
            port: endpoint.port,
            database: endpoint.database.clone(),
            user: endpoint.user.clone(),
            environment: self.environment,
            ssh_bastion,
            ssh_jumps,
            mysql_session_time_zone,
        };
        let mut bytes = serde_json::to_vec_pretty(&wire).map_err(|_| TemplateError::Malformed)?;
        bytes.push(b'\n');
        if bytes.len() > MAX_BYTES {
            return Err(TemplateError::TooLarge);
        }
        Ok(bytes)
    }

    fn validate(&self) -> Result<(), TemplateError> {
        if !super::profiles::valid_profile_name(&self.name) || !self.endpoint.validated() {
            return Err(TemplateError::InvalidProfile);
        }
        Ok(())
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Wire {
    version: u64,
    name: String,
    engine: Engine,
    host: String,
    port: u16,
    database: String,
    user: String,
    environment: Environment,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present_string")]
    ssh_bastion: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present_jumps")]
    ssh_jumps: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "present_string")]
    mysql_session_time_zone: Option<String>,
}

fn present_jumps<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Vec<String>>, D::Error> {
    Vec::<String>::deserialize(deserializer).map(Some)
}

fn present_string<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

fn check_file(metadata: &Metadata) -> Result<(), TemplateError> {
    if !metadata.is_file() {
        return Err(TemplateError::InvalidFile);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(TemplateError::InvalidFile);
        }
    }
    if metadata.len() > MAX_BYTES as u64 {
        return Err(TemplateError::TooLarge);
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum TemplateError {
    TooLarge,
    InvalidFile,
    Unreadable,
    Malformed,
    UnsupportedVersion,
    InvalidProfile,
}

impl fmt::Display for TemplateError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::TooLarge => "Choose a connection template of 32 KiB or smaller.",
            Self::InvalidFile => "Choose a regular local connection template file.",
            Self::Unreadable => "The connection template could not be read.",
            Self::Malformed => "Choose a valid Dataflect connection template JSON file.",
            Self::UnsupportedVersion => "The connection template uses an unsupported version.",
            Self::InvalidProfile => "The connection template has an invalid name or endpoint.",
        })
    }
}

impl std::error::Error for TemplateError {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn legacy() -> Value {
        json!({
            "version": 1,
            "name": "Shared database",
            "engine": "postgres",
            "host": "::1",
            "port": 5444,
            "database": "my database",
            "user": "first@last",
            "environment": "production"
        })
    }

    fn decode(value: &Value) -> Result<Template, TemplateError> {
        Template::decode(&serde_json::to_vec(value).unwrap())
    }

    #[test]
    fn native_profile_template_accepts_exact_structured_v1_endpoint() {
        let wire = legacy();
        let direct = decode(&wire).unwrap();
        assert_eq!(direct.endpoint.host, "::1");
        assert_eq!(direct.endpoint.database, "my database");
        assert_eq!(direct.endpoint.user, "first@last");
        assert_eq!(direct.environment, Environment::Production);
        assert_eq!(direct.endpoint.ssh_bastion(), None);
        assert_eq!(serde_json::from_slice::<Value>(&direct.encode().unwrap()).unwrap(), wire);
        assert!(Endpoint::parse_for(Engine::Postgres, &direct.endpoint.address()).is_none());

        let account = "x".repeat(256);
        let database = "🧪".repeat(256);
        let endpoint = Endpoint::from_parts(Engine::Postgres, &account, "host.example", 12, &database).unwrap();
        assert_eq!(endpoint.database, database);
        assert_eq!(endpoint.user, account);
        assert!(Endpoint::from_parts(Engine::Postgres, &"x".repeat(257), "host.example", 12, "inventory").is_none());
    }

    #[test]
    fn native_profile_template_routed_export_contains_only_allowed_metadata() {
        let endpoint =
            Endpoint::from_parts(Engine::Mysql, "team ops", "db.example", 3306, "reporting/logs").unwrap().with_ssh_bastion(Some("team-gateway")).unwrap();
        let ca = "-----BEGIN CERTIFICATE-----\nYQ==\n-----END CERTIFICATE-----";
        let profile = Profile::new("Analytics", endpoint, Some(ca.into()), Environment::Staging).unwrap();
        let template = Template::from_profile(&profile).unwrap();
        let encoded = template.encode().unwrap();
        let wire: Value = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(
            wire,
            json!({
                "version": 2,
                "name": "Analytics",
                "engine": "mysql",
                "host": "db.example",
                "port": 3306,
                "database": "reporting/logs",
                "user": "team ops",
                "environment": "staging",
                "ssh_bastion": "team-gateway"
            })
        );
        let text = std::str::from_utf8(&encoded).unwrap();
        assert!(!text.contains(profile.id()) && !text.contains("CERTIFICATE"));
        assert_eq!(Template::decode(&encoded).unwrap(), template);
    }

    #[test]
    fn native_profile_template_rejects_versions_duplicates_and_sensitive_fields() {
        for key in ["password", "id", "keychain", "ca", "ca_certificate_pem", "client_certificate_pem", "client_private_key_pem", "local_plaintext", "path"] {
            let mut wire = legacy();
            wire[key] = json!("fixture-sensitive");
            let error = decode(&wire).unwrap_err();
            assert_eq!(error, TemplateError::Malformed);
            assert!(!error.to_string().contains("fixture-sensitive"));
        }
        let encoded = serde_json::to_string(&legacy()).unwrap();
        let duplicate = encoded.replacen(r#""version":1"#, r#""version":1,"version":1"#, 1);
        assert_eq!(Template::decode(duplicate.as_bytes()), Err(TemplateError::Malformed));
        for (version, alias, expected) in [
            (1, Some(json!("team")), TemplateError::Malformed),
            (1, Some(Value::Null), TemplateError::Malformed),
            (2, None, TemplateError::Malformed),
            (2, Some(Value::Null), TemplateError::Malformed),
            (2, Some(json!("-oHost")), TemplateError::InvalidProfile),
            (2, Some(json!("")), TemplateError::InvalidProfile),
            (3, None, TemplateError::Malformed),
            (4, None, TemplateError::Malformed),
            (4, Some(json!("team")), TemplateError::Malformed),
            (5, None, TemplateError::UnsupportedVersion),
        ] {
            let mut wire = legacy();
            wire["version"] = json!(version);
            if let Some(alias) = alias {
                wire["ssh_bastion"] = alias;
            }
            assert_eq!(decode(&wire), Err(expected));
        }
        for (key, value) in [
            ("host", json!("[::1]")),
            ("host", json!("-embedded.example")),
            ("host", json!("host.example/other")),
            ("host", json!("user@host.example")),
            ("port", json!(0)),
            ("database", json!("one\nmore")),
            ("name", json!("x".repeat(81))),
        ] {
            let mut wire = legacy();
            wire[key] = value;
            assert_eq!(decode(&wire), Err(TemplateError::InvalidProfile), "{key}");
        }
    }

    #[test]
    fn native_profile_template_requires_v3_for_a_mysql_session_time_zone() {
        let mut wire = legacy();
        wire["engine"] = json!("mysql");
        wire["mysql_session_time_zone"] = json!("+05:30");
        assert_eq!(decode(&wire), Err(TemplateError::Malformed));

        wire["version"] = json!(3);
        for alias in [None, Some("team-gateway")] {
            if let Some(alias) = alias {
                wire["ssh_bastion"] = json!(alias);
            }
            let template = decode(&wire).unwrap();
            assert_eq!(template.endpoint.mysql_session_time_zone(), Some("+05:30"));
            assert_eq!(template.endpoint.ssh_bastion(), alias);
            assert_eq!(serde_json::from_slice::<Value>(&template.encode().unwrap()).unwrap(), wire);
        }
        wire["engine"] = json!("postgres");
        assert_eq!(decode(&wire), Err(TemplateError::InvalidProfile));
        wire["engine"] = json!("mysql");
        wire["mysql_session_time_zone"] = json!("-00:00");
        assert_eq!(decode(&wire), Err(TemplateError::InvalidProfile));
        wire["mysql_session_time_zone"] = Value::Null;
        assert_eq!(decode(&wire), Err(TemplateError::Malformed));
    }

    #[test]
    fn native_profile_template_requires_v4_for_jump_hosts() {
        let jumps = vec!["outer".to_owned(), "inner".to_owned()];
        let endpoint = Endpoint::from_parts(Engine::Mysql, "team ops", "db.example", 3306, "logs")
            .unwrap()
            .with_ssh_bastion(Some("team-gateway"))
            .unwrap()
            .with_ssh_jumps(&jumps)
            .unwrap();
        let profile = Profile::new("Analytics", endpoint, None, Environment::Staging).unwrap();
        let template = Template::from_profile(&profile).unwrap();
        let wire: Value = serde_json::from_slice(&template.encode().unwrap()).unwrap();
        assert_eq!(
            wire,
            json!({
                "version": 4, "name": "Analytics", "engine": "mysql", "host": "db.example", "port": 3306, "database": "logs",
                "user": "team ops", "environment": "staging", "ssh_bastion": "team-gateway", "ssh_jumps": ["outer", "inner"]
            })
        );
        assert_eq!(decode(&wire).unwrap(), template);
        let mut zoned = wire.clone();
        zoned["mysql_session_time_zone"] = json!("+05:30");
        let decoded = decode(&zoned).unwrap();
        assert_eq!((decoded.endpoint.ssh_jumps(), decoded.endpoint.mysql_session_time_zone()), (jumps.as_slice(), Some("+05:30")));
        assert_eq!(serde_json::from_slice::<Value>(&decoded.encode().unwrap()).unwrap(), zoned);
        for version in [1, 2, 3] {
            let mut older = wire.clone();
            older["version"] = json!(version);
            assert_eq!(decode(&older), Err(TemplateError::Malformed), "{version}");
        }
        for (jumps, expected) in [
            (json!([]), TemplateError::Malformed),
            (Value::Null, TemplateError::Malformed),
            (json!("outer"), TemplateError::Malformed),
            (json!(["-o"]), TemplateError::InvalidProfile),
            (json!(["a", "b", "c", "d"]), TemplateError::InvalidProfile),
        ] {
            let mut broken = wire.clone();
            broken["ssh_jumps"] = jumps.clone();
            assert_eq!(decode(&broken), Err(expected), "{jumps}");
        }
        let mut unrouted = wire;
        unrouted.as_object_mut().unwrap().remove("ssh_bastion");
        assert_eq!(decode(&unrouted), Err(TemplateError::Malformed));
    }

    #[test]
    fn native_profile_template_read_is_bounded_and_refuses_nonregular_input() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join(format!("sample{SUFFIX}"));
        std::fs::write(&path, serde_json::to_vec(&legacy()).unwrap()).unwrap();
        assert_eq!(Template::read(&path).unwrap(), decode(&legacy()).unwrap());
        assert_eq!(Template::read(directory.path()), Err(TemplateError::InvalidFile));
        #[cfg(unix)]
        {
            let symlink = directory.path().join(format!("link{SUFFIX}"));
            std::os::unix::fs::symlink(&path, &symlink).unwrap();
            assert_eq!(Template::read(&symlink), Err(TemplateError::InvalidFile));
        }
        std::fs::File::create(&path).unwrap().set_len(MAX_BYTES as u64 + 1).unwrap();
        assert_eq!(Template::read(&path), Err(TemplateError::TooLarge));
        assert_eq!(Template::decode(&vec![b'x'; MAX_BYTES + 1]), Err(TemplateError::TooLarge));
    }
}
