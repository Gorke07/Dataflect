//! Server connection addressing and validation.

use super::{Engine, client_identity};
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
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "client_identity::deserialize_digest")]
    pub(super) client_identity_digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_mysql_session_time_zone")]
    pub(super) mysql_session_time_zone: Option<String>,
    #[serde(skip)]
    pub(super) client_identity: Option<client_identity::Identity>,
}

impl Endpoint {
    #[cfg(test)]
    pub(super) fn parse(address: &str) -> Option<Self> {
        Self::parse_for(Engine::Postgres, address)
    }

    pub(super) fn parse_for(engine: Engine, address: &str) -> Option<Self> {
        let mut parts = address.split_whitespace();
        let (user, server) = parts.next()?.rsplit_once('@')?;
        let database = parts.next()?;
        if parts.next().is_some()
            || user.is_empty()
            || ((engine.supports_full_workspace() || matches!(engine, Engine::Cockroach | Engine::ClickHouse))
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
            client_identity_digest: None,
            mysql_session_time_zone: None,
            client_identity: None,
        };
        endpoint.validated().then_some(endpoint)
    }

    /// The route through `alias`, keeping any jump hosts before it; without a bastion the connection is direct and
    /// has no jump hosts either.
    pub(crate) fn with_ssh_bastion(mut self, alias: Option<&str>) -> Option<Self> {
        if alias.is_some_and(|alias| !self.engine.supports_full_workspace() || !valid_ssh_bastion(alias) || self.client_identity_required()) {
            return None;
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
        self.ssh_jumps = jumps.to_vec();
        Some(self)
    }

    pub(crate) fn ssh_jumps(&self) -> &[String] {
        &self.ssh_jumps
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
        let host = if self.host.contains(':') { format!("[{}]", self.host) } else { self.host.clone() };
        format!("{}@{}:{} {}", self.user, host, self.port, self.database)
    }

    pub(super) fn validated(&self) -> bool {
        if self.mysql_session_time_zone().is_some_and(|time_zone| self.engine != Engine::Mysql || !valid_mysql_session_time_zone(time_zone)) {
            return false;
        }
        // SQL Server, CockroachDB and ClickHouse connect straight to the server with a password: neither SSH routes nor
        // client certificates were verified for them, and their companion paths refuse both.
        if matches!(self.engine, Engine::SqlServer | Engine::Cockroach | Engine::ClickHouse) {
            return self.port != 0
                && Self::valid_user(self.engine, &self.user)
                && Self::valid_database(self.engine, &self.database)
                && valid_endpoint_host(&self.host)
                && self.ssh_bastion().is_none()
                && self.ssh_jumps.is_empty()
                && !self.client_identity_required();
        }
        self.port != 0
            && Self::valid_user(self.engine, &self.user)
            && Self::valid_database(self.engine, &self.database)
            && valid_endpoint_host(&self.host)
            && self.ssh_bastion().is_none_or(|alias| valid_ssh_bastion(alias) && !self.client_identity_required())
            && (self.ssh_jumps.is_empty() || self.ssh_bastion().is_some() && valid_ssh_jumps(&self.ssh_jumps))
    }

    pub(super) fn valid_user(engine: Engine, value: &str) -> bool {
        if engine == Engine::SqlServer { Self::valid_sqlserver_login(value) } else { Self::valid_database(engine, value) }
    }

    pub(super) fn valid_database(engine: Engine, value: &str) -> bool {
        if engine == Engine::SqlServer {
            Self::valid_sqlserver_name(value)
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
}
