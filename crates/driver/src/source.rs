//! The connection a request names (`source` in `connections.go`).

use serde::Deserialize;

/// The `source` object of a request. Empty strings mean "not set", as in Go.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub engine: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub database: String,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub ca_certificate_pem: Option<String>,
    #[serde(default)]
    pub client_certificate_pem: Option<String>,
    #[serde(default)]
    pub client_private_key_pem: Option<String>,
    #[serde(default)]
    pub ssh_bastion: Option<String>,
    /// The jump hosts before the bastion, in order; absent when there are none.
    #[serde(default)]
    pub ssh_jumps: Vec<String>,
    /// The hops that sign in with a password, and their passwords; absent when every hop uses public keys.
    #[serde(default)]
    pub ssh_auth: Vec<crate::ssh_askpass::HopSecret>,
    /// The SSH master the run goes through (stage 2), as the app's master start named it; absent without one.
    #[serde(default)]
    pub ssh_master: Option<crate::ssh_master::Binding>,
    /// The value as sent, when present at all, even as `null`: Go rejects a `null` here, and any value outside MySQL.
    #[serde(default, deserialize_with = "present")]
    mysql_session_time_zone: Option<serde_json::Value>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    pub local_plaintext: Option<bool>,
}

fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<serde_json::Value>, D::Error> {
    serde_json::Value::deserialize(deserializer).map(Some)
}

/// `mysqlFixedTransferZone`: the offset in seconds east of UTC of a MySQL time zone that names a fixed offset. A
/// named zone such as `SYSTEM`, or GMT that may observe daylight saving time, has none.
pub(crate) fn mysql_fixed_zone(zone: &str) -> Option<i64> {
    if matches!(zone, "UTC" | "GMT" | "Etc/UTC" | "Etc/GMT") {
        return Some(0);
    }
    let bytes = zone.as_bytes();
    let digit = |index: usize| bytes.get(index).filter(|byte| byte.is_ascii_digit()).map(|byte| i64::from(byte - b'0'));
    if bytes.len() != 6 || bytes[3] != b':' {
        return None;
    }
    let sign = match bytes[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let hours = digit(1)? * 10 + digit(2)?;
    let minutes = digit(4)? * 10 + digit(5)?;
    // Go reads the offset and must print it back the same: `-00:00` prints as `+00:00`, `:60` as the next hour.
    if hours > 24 || minutes > 59 || sign < 0 && hours == 0 && minutes == 0 {
        return None;
    }
    let offset = sign * (hours * 3600 + minutes * 60);
    (offset.abs() <= 14 * 3600).then_some(offset)
}

/// `validMySQLProfileTimeZone`: a fixed offset from -13:59 to +14:00.
fn valid_profile_zone(zone: &str) -> bool {
    zone.len() == 6 && zone.starts_with(['+', '-']) && zone != "-00:00" && zone != "-14:00" && mysql_fixed_zone(zone).is_some()
}

fn set(value: &Option<String>) -> bool {
    value.as_deref().is_some_and(|value| !value.is_empty())
}

impl Source {
    /// A TLS connection to the server, with or without a client certificate or an SSH hop: the connection kind the
    /// Rust driver answers so far.
    pub fn direct_tls(&self) -> bool {
        let zone = match &self.mysql_session_time_zone {
            None => true,
            Some(serde_json::Value::String(zone)) => self.engine == "mysql" && valid_profile_zone(zone),
            Some(_) => false,
        };
        zone && !set(&self.path) && self.local_plaintext != Some(true)
    }

    /// The connection without its MySQL session time zone, which a restore session does not apply.
    pub(crate) fn without_session_time_zone(&self) -> Self {
        Self { mysql_session_time_zone: None, ..self.clone() }
    }

    /// The MySQL session time zone the connection sets after login (`mysql_session_time_zone`), when one is given.
    pub(crate) fn session_time_zone(&self) -> &str {
        match &self.mysql_session_time_zone {
            Some(serde_json::Value::String(zone)) => zone,
            _ => "",
        }
    }

    /// Whether the connection names a client certificate or key: Go then requires both, and presents them.
    pub fn has_client_identity(&self) -> bool {
        set(&self.client_certificate_pem) || set(&self.client_private_key_pem)
    }

    /// The CA bundle, when one is set.
    pub fn ca_bundle(&self) -> Option<&str> {
        self.ca_certificate_pem.as_deref().filter(|pem| !pem.is_empty())
    }

    /// Whether the connection goes through SSH: a bastion, or jump hosts, SSH passwords or an SSH master, which are
    /// refused without one. Engines and operations without SSH refuse them all alike.
    pub fn uses_ssh(&self) -> bool {
        set(&self.ssh_bastion) || !self.ssh_jumps.is_empty() || !self.ssh_auth.is_empty() || self.ssh_master.is_some()
    }

    /// Whether the connection names CockroachDB. CockroachDB speaks the PostgreSQL wire protocol, so it shares the
    /// PostgreSQL session code; every operation that reads its catalog checks this to use CockroachDB's own SQL.
    pub fn is_cockroach(&self) -> bool {
        self.engine == "cockroach"
    }

    /// The file of a file-based connection (DuckDB), as sent. A server connection with a path is refused by
    /// [`Source::direct_tls`].
    pub fn path(&self) -> Option<&str> {
        self.path.as_deref()
    }

    /// Whether the request names a MySQL session time zone at all, even an invalid one.
    pub fn has_session_time_zone(&self) -> bool {
        self.mysql_session_time_zone.is_some()
    }

    /// Whether the settings name a single server (`connectWithOptions`).
    pub fn complete(&self) -> bool {
        !self.host.is_empty() && self.port != 0 && !self.user.is_empty() && !self.database.is_empty()
    }
}

/// A single hostname or IP address (`validServerHost`): no list, path, bracket or zone, no colon unless it is an IP
/// address, and no space or control character.
pub fn valid_server_host(host: &str) -> bool {
    !host.contains([',', '/', '\\', '[', ']', '%'])
        && (!host.contains(':') || host.parse::<std::net::IpAddr>().is_ok())
        && !host.chars().any(|char| char.is_whitespace() || char.is_control())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_hosts_are_checked_as_in_go() {
        for host in ["db.example", "127.0.0.1", "::1", "2001:db8::1", "db_1.internal"] {
            assert!(valid_server_host(host), "{host}");
        }
        for host in ["a,b", "a/b", "a\\b", "[::1]", "fe80::1%en0", "db:5432", "d b", "db\n", "db\u{85}", "db\u{3000}"] {
            assert!(!valid_server_host(host), "{host:?}");
        }
    }
}
