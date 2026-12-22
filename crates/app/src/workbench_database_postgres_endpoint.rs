//! Server connection addressing and validation, and the local file a DuckDB connection reads.

use std::path::Path;

use super::{Engine, client_identity, ssh_master, ssh_password};
use client_identity::{deserialize_ssh_bastion, deserialize_ssh_jumps, valid_endpoint_host, valid_ssh_bastion, valid_ssh_jumps};

#[derive(Clone, Debug, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Endpoint {
    #[serde(default)]
    pub(super) engine: Engine,
    pub(super) user: String,
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) database: String,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_ssh_bastion")]
    pub(super) ssh_bastion: Option<String>,
    /// The jump hosts before the bastion, in order. Only with a bastion; left out of the saved profile when empty,
    /// so profiles without them keep their bytes.
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "deserialize_ssh_jumps")]
    pub(super) ssh_jumps: Vec<String>,
    /// The hops that sign in with a password (jump hosts from 0, the bastion last); the others use keys or the agent.
    /// Only with a bastion; left out when empty, so routes without password hops keep their bytes. The passwords
    /// themselves are in the credential store and, while connected, in `ssh_passwords`.
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "ssh_password::deserialize_ssh_password_hops")]
    pub(super) ssh_password_hops: Vec<u8>,
    /// The hops whose servers ask questions at sign-in, such as a one-time code (stage 2), answered by the user at
    /// connect time. Independent of `ssh_password_hops`: a server may ask for the password, then a code. Only with a
    /// bastion; left out when empty, so other routes keep their bytes. Answers are never saved anywhere.
    #[serde(default, skip_serializing_if = "Vec::is_empty", deserialize_with = "ssh_password::deserialize_ssh_password_hops")]
    pub(super) ssh_interactive_hops: Vec<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "client_identity::deserialize_digest")]
    pub(super) client_identity_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_mysql_session_time_zone")]
    pub(super) mysql_session_time_zone: Option<String>,
    /// The absolute, canonical path of the file a DuckDB connection reads (DuckDB only). Left out of every other
    /// engine's bytes, so their saved endpoints and requests are unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) path: Option<String>,
    #[serde(skip)]
    pub(super) client_identity: Option<client_identity::Identity>,
    /// The passwords of `ssh_password_hops` for this run: never saved, sent to the driver only inside a request.
    #[serde(skip)]
    pub(super) ssh_passwords: Option<ssh_password::SshPasswords>,
    /// The signed-in SSH master this connection's runs go through, while it is open: never saved, and named in every
    /// request built from this endpoint. Required when `ssh_interactive_hops` is not empty.
    #[serde(skip)]
    pub(super) ssh_master: Option<ssh_master::Master>,
}

/// The longest DuckDB file path the companion accepts, in bytes: the common `PATH_MAX`.
pub(super) const MAX_DUCKDB_PATH_BYTES: usize = 4096;

/// The schema DuckDB resolves unqualified names in, and the one it creates in every file.
pub(super) const DUCKDB_DEFAULT_SCHEMA: &str = "main";

/// Whether `path` can name a DuckDB file for the companion: absolute, valid UTF-8 (it travels in JSON), without NUL
/// and no longer than [`MAX_DUCKDB_PATH_BYTES`]. Whether it is a regular file is checked where it is chosen.
pub(super) fn valid_duckdb_path(path: &str) -> bool {
    !path.is_empty() && path.len() <= MAX_DUCKDB_PATH_BYTES && !path.contains('\0') && Path::new(path).is_absolute()
}

impl Endpoint {
    #[cfg(test)]
    pub(super) fn parse(address: &str) -> Option<Self> {
        Self::parse_for(Engine::Postgres, address)
    }

    pub(super) fn parse_for(engine: Engine, address: &str) -> Option<Self> {
        // A DuckDB endpoint is a file, never a `user@host database` address: only `Endpoint::duckdb` builds one.
        if engine.is_local_file() {
            return None;
        }
        let mut parts = address.split_whitespace();
        let (user, server) = parts.next()?.rsplit_once('@')?;
        let database = parts.next()?;
        if parts.next().is_some()
            || user.is_empty()
            || ((engine.supports_full_workspace() || matches!(engine, Engine::Cockroach | Engine::ClickHouse | Engine::Redis | Engine::MongoDb))
                && (user.len() > 255 || user.contains([':', '/', '\\']) || database.len() > 255))
            || address.chars().any(char::is_control)
        {
            return None;
        }
        let (host, port) = if let Some(server) = server.strip_prefix('[') {
            let (host, rest) = server.split_once(']')?;
            host.parse::<std::net::Ipv6Addr>().ok()?;
            (host, if rest.is_empty() { engine.port() } else { rest.strip_prefix(':')?.parse().ok()? })
        } else {
            match server.split_once(':') {
                Some((host, port)) => (host, port.parse().ok()?),
                None => (server, engine.port()),
            }
        };
        Self::from_parts(engine, user, host, port, database)
    }

    pub(super) fn from_parts(engine: Engine, user: &str, host: &str, port: u16, database: &str) -> Option<Self> {
        let endpoint = Self {
            engine,
            user: user.into(),
            host: host.into(),
            port,
            database: database.into(),
            ssh_bastion: None,
            ssh_jumps: Vec::new(),
            ssh_password_hops: Vec::new(),
            ssh_interactive_hops: Vec::new(),
            client_identity_digest: None,
            mysql_session_time_zone: None,
            path: None,
            client_identity: None,
            ssh_passwords: None,
            ssh_master: None,
        };
        endpoint.validated().then_some(endpoint)
    }

    /// A read-only connection to the DuckDB file at `path`, which the caller has already canonicalized and found to be
    /// a regular file. DuckDB has no server: no host, port, user or password, and so no SSH route, TLS or client
    /// certificate either. `database` holds the schema DuckDB resolves unqualified names in.
    pub(super) fn duckdb(path: &Path) -> Option<Self> {
        let path = path.to_str()?;
        let endpoint = Self {
            engine: Engine::DuckDb,
            user: String::new(),
            host: String::new(),
            port: 0,
            database: DUCKDB_DEFAULT_SCHEMA.into(),
            ssh_bastion: None,
            ssh_jumps: Vec::new(),
            ssh_password_hops: Vec::new(),
            ssh_interactive_hops: Vec::new(),
            client_identity_digest: None,
            mysql_session_time_zone: None,
            path: Some(path.into()),
            client_identity: None,
            ssh_passwords: None,
            ssh_master: None,
        };
        endpoint.validated().then_some(endpoint)
    }

    /// The DuckDB file this connection reads; `None` for every server engine.
    pub(super) fn path(&self) -> Option<&str> {
        self.path.as_deref()
    }

    /// The short name a connection without a saved profile goes by: the file name of a DuckDB file, else the
    /// database.
    pub(super) fn display_name(&self) -> &str {
        self.path().and_then(|path| Path::new(path).file_name()).and_then(|name| name.to_str()).unwrap_or(&self.database)
    }

    /// The route through `alias`, keeping any jump hosts before it; without a bastion the connection is direct and
    /// has no jump hosts either.
    pub(crate) fn with_ssh_bastion(mut self, alias: Option<&str>) -> Option<Self> {
        if alias.is_some_and(|alias| !self.engine.supports_full_workspace() || !valid_ssh_bastion(alias) || self.client_identity_required()) {
            return None;
        }
        // Another bastion is another hop: how the old one signed in says nothing about it.
        if alias != self.ssh_bastion() {
            self.clear_ssh_passwords();
        }
        self.ssh_bastion = alias.map(str::to_owned);
        if alias.is_none() {
            self.ssh_jumps.clear();
        }
        Some(self)
    }

    pub(crate) fn ssh_bastion(&self) -> Option<&str> {
        self.ssh_bastion.as_deref()
    }

    /// The route with these jump hosts before its bastion, which it must already have.
    pub(crate) fn with_ssh_jumps(mut self, jumps: &[String]) -> Option<Self> {
        if !jumps.is_empty() && (self.ssh_bastion().is_none() || !valid_ssh_jumps(jumps)) {
            return None;
        }
        // Hop numbers follow the route, so a changed list of jump hosts starts again with keys only.
        if jumps != self.ssh_jumps.as_slice() {
            self.clear_ssh_passwords();
        }
        self.ssh_jumps = jumps.to_vec();
        Some(self)
    }

    pub(crate) fn ssh_jumps(&self) -> &[String] {
        &self.ssh_jumps
    }

    /// The route's hops in order: the jump hosts, then the bastion. Empty without a bastion.
    pub(crate) fn ssh_hops(&self) -> Vec<&str> {
        self.ssh_bastion().map_or_else(Vec::new, |bastion| self.ssh_jumps.iter().map(String::as_str).chain([bastion]).collect())
    }

    fn clear_ssh_passwords(&mut self) {
        self.ssh_password_hops.clear();
        self.ssh_passwords = None;
        self.ssh_interactive_hops.clear();
        self.ssh_master = None;
    }

    /// The route with these hops answering the server's questions at sign-in (none: no hop asks). A master already
    /// attached is dropped: it was started for the hops marked before.
    pub(crate) fn with_ssh_interactive_hops(mut self, hops: &[u8]) -> Option<Self> {
        if !hops.is_empty() && (self.ssh_bastion().is_none() || !ssh_password::valid_ssh_password_hops(hops, self.ssh_jumps.len())) {
            return None;
        }
        if hops != self.ssh_interactive_hops.as_slice() {
            self.ssh_master = None;
        }
        self.ssh_interactive_hops = hops.to_vec();
        Some(self)
    }

    pub(crate) fn ssh_interactive_hops(&self) -> &[u8] {
        &self.ssh_interactive_hops
    }

    /// The route with its signed-in master attached, when the master was started for this very route.
    pub(crate) fn with_ssh_master(mut self, master: ssh_master::Master) -> Option<Self> {
        if self.ssh_interactive_hops.is_empty() || !master.fits(&self) {
            return None;
        }
        self.ssh_master = Some(master);
        Some(self)
    }

    pub(crate) fn without_ssh_master(mut self) -> Self {
        self.ssh_master = None;
        self
    }

    pub(crate) fn ssh_master(&self) -> Option<&ssh_master::Master> {
        self.ssh_master.as_ref()
    }

    /// The route with these hops signing in with a password (none: keys or the agent everywhere). Passwords already
    /// held stay only for hops that still sign in with one.
    pub(crate) fn with_ssh_password_hops(mut self, hops: &[u8]) -> Option<Self> {
        if !hops.is_empty() && (self.ssh_bastion().is_none() || !ssh_password::valid_ssh_password_hops(hops, self.ssh_jumps.len())) {
            return None;
        }
        self.ssh_password_hops = hops.to_vec();
        self.ssh_passwords = self.ssh_passwords.take().and_then(|passwords| {
            let kept: Vec<(u8, String)> =
                passwords.hops().filter(|hop| hops.contains(hop)).filter_map(|hop| passwords.get(hop).map(|password| (hop, password.to_owned()))).collect();
            ssh_password::SshPasswords::new(kept)
        });
        Some(self)
    }

    pub(crate) fn ssh_password_hops(&self) -> &[u8] {
        &self.ssh_password_hops
    }

    /// The route with passwords attached for this run, each for one of its password hops; any hop still without
    /// one is in [`Endpoint::missing_ssh_passwords`], and no request is sent until there is none.
    pub(crate) fn with_ssh_passwords(mut self, passwords: ssh_password::SshPasswords) -> Option<Self> {
        if !passwords.hops().all(|hop| self.ssh_password_hops.contains(&hop)) {
            return None;
        }
        self.ssh_passwords = Some(passwords);
        Some(self)
    }

    pub(crate) fn without_ssh_passwords(mut self) -> Self {
        self.ssh_passwords = None;
        self
    }

    pub(crate) fn ssh_passwords(&self) -> Option<&ssh_password::SshPasswords> {
        self.ssh_passwords.as_ref()
    }

    /// The password hops that have no password attached yet.
    pub(crate) fn missing_ssh_passwords(&self) -> Vec<u8> {
        self.ssh_password_hops.iter().copied().filter(|&hop| self.ssh_passwords.as_ref().and_then(|passwords| passwords.get(hop)).is_none()).collect()
    }

    pub(super) fn with_mysql_session_time_zone(mut self, time_zone: Option<&str>) -> Option<Self> {
        if time_zone.is_some_and(|time_zone| self.engine != Engine::Mysql || !valid_mysql_session_time_zone(time_zone)) {
            return None;
        }
        self.mysql_session_time_zone = time_zone.map(str::to_owned);
        Some(self)
    }

    pub(super) fn mysql_session_time_zone(&self) -> Option<&str> {
        self.mysql_session_time_zone.as_deref()
    }

    pub(super) fn address(&self) -> String {
        // A DuckDB file has no server address; its path says where the connection reads.
        if let Some(path) = self.path() {
            return path.to_owned();
        }
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        format!("{}@{}:{} {}", self.user, host, self.port, self.database)
    }

    pub(super) fn validated(&self) -> bool {
        if self.mysql_session_time_zone().is_some_and(|time_zone| self.engine != Engine::Mysql || !valid_mysql_session_time_zone(time_zone)) {
            return false;
        }
        // A DuckDB connection is its file and nothing else; every server engine has an address and no file.
        if self.engine == Engine::DuckDb {
            return self.path().is_some_and(valid_duckdb_path)
                && self.host.is_empty()
                && self.user.is_empty()
                && self.port == 0
                && self.database == DUCKDB_DEFAULT_SCHEMA
                && self.ssh_bastion().is_none()
                && self.ssh_jumps.is_empty()
                && self.ssh_password_hops.is_empty()
                && self.ssh_interactive_hops.is_empty()
                && self.client_identity_digest.is_none()
                && !self.client_identity_required()
                && self.mysql_session_time_zone().is_none();
        }
        if self.path.is_some() {
            return false;
        }
        // SQL Server, CockroachDB, ClickHouse, Redis and MongoDB connect straight to the server with a password: neither
        // SSH routes nor client certificates were verified for them, and their companion paths refuse both.
        if matches!(self.engine, Engine::SqlServer | Engine::Cockroach | Engine::ClickHouse | Engine::Redis | Engine::MongoDb) {
            return self.port != 0
                && Self::valid_user(self.engine, &self.user)
                && Self::valid_database(self.engine, &self.database)
                && valid_endpoint_host(&self.host)
                && self.ssh_bastion().is_none()
                && self.ssh_jumps.is_empty()
                && self.ssh_password_hops.is_empty()
                && self.ssh_interactive_hops.is_empty()
                && !self.client_identity_required();
        }
        self.port != 0
            && Self::valid_user(self.engine, &self.user)
            && Self::valid_database(self.engine, &self.database)
            && valid_endpoint_host(&self.host)
            && self.ssh_bastion().is_none_or(|alias| valid_ssh_bastion(alias) && !self.client_identity_required())
            && (self.ssh_jumps.is_empty() || self.ssh_bastion().is_some() && valid_ssh_jumps(&self.ssh_jumps))
            && (self.ssh_password_hops.is_empty()
                || self.ssh_bastion().is_some() && ssh_password::valid_ssh_password_hops(&self.ssh_password_hops, self.ssh_jumps.len()))
            && (self.ssh_interactive_hops.is_empty()
                || self.ssh_bastion().is_some() && ssh_password::valid_ssh_password_hops(&self.ssh_interactive_hops, self.ssh_jumps.len()))
    }

    pub(super) fn valid_user(engine: Engine, value: &str) -> bool {
        match engine {
            Engine::SqlServer => Self::valid_sqlserver_login(value),
            // A Redis ACL user and a MongoDB user are names like another engine's login; only their databases follow
            // rules of their own.
            Engine::Redis | Engine::MongoDb => Self::valid_database(Engine::Postgres, value),
            engine => Self::valid_database(engine, value),
        }
    }

    pub(super) fn valid_database(engine: Engine, value: &str) -> bool {
        if engine == Engine::SqlServer {
            Self::valid_sqlserver_name(value)
        } else if engine == Engine::Redis {
            // A Redis "database" is a logical database's number (`SELECT`).
            super::driver::redis::valid_database(value)
        } else if engine == Engine::MongoDb {
            // A MongoDB database name: the authentication database, as the server names databases.
            super::driver::mongodb::valid_database(value)
        } else {
            !value.trim().is_empty() && value.chars().count() <= 256 && !value.chars().any(char::is_control)
        }
    }

    pub(super) fn valid_sqlserver_login(value: &str) -> bool {
        Self::valid_sqlserver_name(value) && !value.contains('\\')
    }

    fn valid_sqlserver_name(value: &str) -> bool {
        !value.trim().is_empty() && value.len() <= 512 && value.encode_utf16().count() <= 128 && !value.chars().any(char::is_control)
    }
}

fn valid_mysql_session_time_zone(time_zone: &str) -> bool {
    let &[sign, hour_tens, hour_ones, b':', minute_tens, minute_ones] = time_zone.as_bytes() else {
        return false;
    };
    if ![hour_tens, hour_ones, minute_tens, minute_ones].iter().all(u8::is_ascii_digit) {
        return false;
    }
    let hours = (hour_tens - b'0') * 10 + (hour_ones - b'0');
    let minutes = (minute_tens - b'0') * 10 + (minute_ones - b'0');
    minutes < 60
        && match sign {
            b'+' => hours < 14 || (hours == 14 && minutes == 0),
            b'-' => hours < 14 && (hours != 0 || minutes != 0),
            _ => false,
        }
}

fn deserialize_mysql_session_time_zone<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    let time_zone = <String as serde::Deserialize>::deserialize(deserializer)?;
    if !valid_mysql_session_time_zone(&time_zone) {
        return Err(serde::de::Error::custom("invalid MySQL session time zone"));
    }
    Ok(Some(time_zone))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn mysql_session_time_zone_is_explicit_and_bounded() {
        let legacy = json!({"engine":"mysql","user":"reader","host":"db.example","port":3306,"database":"fixture"});
        let unset: Endpoint = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(unset.mysql_session_time_zone(), None);
        assert_eq!(serde_json::to_value(&unset).unwrap(), legacy);

        for zone in ["+00:00", "+05:45", "-00:01", "-13:59", "+14:00"] {
            let endpoint = unset.clone().with_mysql_session_time_zone(Some(zone)).unwrap();
            assert_eq!(endpoint.mysql_session_time_zone(), Some(zone));
            assert!(endpoint.validated());
            assert_ne!(endpoint, unset);
            assert_eq!(endpoint.address(), unset.address());
            let encoded = serde_json::to_value(&endpoint).unwrap();
            assert_eq!(encoded["mysql_session_time_zone"], zone);
            assert_eq!(serde_json::from_value::<Endpoint>(encoded).unwrap(), endpoint);
        }

        for zone in ["-00:00", "+14:01", "-14:00", "+01:60", "+3:00", "03:00", "SYSTEM", "+03:00 ", "+٠٣:00"] {
            assert!(unset.clone().with_mysql_session_time_zone(Some(zone)).is_none(), "{zone}");
            let mut invalid = legacy.clone();
            invalid["mysql_session_time_zone"] = json!(zone);
            assert!(serde_json::from_value::<Endpoint>(invalid).is_err(), "{zone}");
        }
        let mut explicit_null = legacy;
        explicit_null["mysql_session_time_zone"] = Value::Null;
        assert!(serde_json::from_value::<Endpoint>(explicit_null).is_err());

        for engine in [Engine::Postgres, Engine::SqlServer] {
            let other = Endpoint::parse_for(engine, "reader@db.example fixture").unwrap();
            assert!(other.with_mysql_session_time_zone(Some("+05:45")).is_none());
        }
    }

    /// A DuckDB endpoint is its canonical file and nothing else: it round-trips with its path, refuses every server
    /// option, and adding the field leaves every server engine's saved bytes as they were.
    #[test]
    fn duckdb_endpoint_is_a_local_file_without_server_options() {
        let endpoint = Endpoint::duckdb(Path::new("/data/shop.duckdb")).unwrap();
        assert_eq!(endpoint.engine, Engine::DuckDb);
        assert_eq!(endpoint.path(), Some("/data/shop.duckdb"));
        assert_eq!((endpoint.host.as_str(), endpoint.user.as_str(), endpoint.port), ("", "", 0));
        assert_eq!(endpoint.database, DUCKDB_DEFAULT_SCHEMA);
        assert_eq!(endpoint.display_name(), "shop.duckdb");
        // No server address ever names a DuckDB endpoint.
        assert!(Endpoint::parse_for(Engine::DuckDb, "reader@db.example main").is_none());
        assert_eq!(endpoint.address(), "/data/shop.duckdb");
        let encoded = serde_json::to_value(&endpoint).unwrap();
        assert_eq!(encoded, json!({"engine":"duckdb","user":"","host":"","port":0,"database":"main","path":"/data/shop.duckdb"}));
        assert_eq!(serde_json::from_value::<Endpoint>(encoded).unwrap(), endpoint);
        // Two files are two connections.
        assert_ne!(Endpoint::duckdb(Path::new("/data/other.duckdb")).unwrap(), endpoint);

        // No SSH route, client certificate or session time zone.
        assert!(endpoint.clone().with_ssh_bastion(Some("edge")).is_none());
        assert!(endpoint.clone().with_ssh_jumps(&["jump".into()]).is_none());
        assert!(endpoint.clone().with_mysql_session_time_zone(Some("+00:00")).is_none());
        let pem = "-----BEGIN CERTIFICATE-----\nQUJD\n-----END CERTIFICATE-----\n";
        let identity = client_identity::Identity::new(pem.into(), "-----BEGIN PRIVATE KEY-----\nQUJD\n-----END PRIVATE KEY-----\n".into()).unwrap();
        assert!(endpoint.clone().with_client_identity(identity).is_none());
        for mutate in [
            |endpoint: &mut Endpoint| endpoint.host = "db.example".into(),
            |endpoint: &mut Endpoint| endpoint.user = "reader".into(),
            |endpoint: &mut Endpoint| endpoint.port = 5432,
            |endpoint: &mut Endpoint| endpoint.database = "analytics".into(),
            |endpoint: &mut Endpoint| endpoint.ssh_bastion = Some("edge".into()),
            |endpoint: &mut Endpoint| endpoint.client_identity_digest = Some("a".repeat(64)),
            |endpoint: &mut Endpoint| endpoint.mysql_session_time_zone = Some("+00:00".into()),
            |endpoint: &mut Endpoint| endpoint.path = None,
            |endpoint: &mut Endpoint| endpoint.path = Some("relative.duckdb".into()),
            |endpoint: &mut Endpoint| endpoint.path = Some("/data/a\0b.duckdb".into()),
            |endpoint: &mut Endpoint| endpoint.path = Some(format!("/{}", "a".repeat(MAX_DUCKDB_PATH_BYTES))),
        ] as [fn(&mut Endpoint); 11]
        {
            let mut changed = endpoint.clone();
            mutate(&mut changed);
            assert!(!changed.validated(), "{changed:?}");
        }
        let longest = format!("/{}", "a".repeat(MAX_DUCKDB_PATH_BYTES - 1));
        assert!(Endpoint::duckdb(Path::new(&longest)).is_some());
        // A relative path, or a DuckDB endpoint built from a server address, is impossible.
        assert!(Endpoint::duckdb(Path::new("shop.duckdb")).is_none());
        assert!(Endpoint::parse_for(Engine::DuckDb, "reader@localhost main").is_none());
        assert!(Endpoint::from_parts(Engine::DuckDb, "", "", 0, "main").is_none());

        // Server engines never carry a file, and their saved bytes have no `path` key.
        let legacy = json!({"engine":"postgres","user":"reader","host":"db.example","port":5432,"database":"fixture"});
        let server: Endpoint = serde_json::from_value(legacy.clone()).unwrap();
        assert_eq!(server.path(), None);
        assert_eq!(serde_json::to_value(&server).unwrap(), legacy);
        let mut with_file = server;
        with_file.path = Some("/data/shop.duckdb".into());
        assert!(!with_file.validated());
    }
}
