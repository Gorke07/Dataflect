//! The connection a request names (`source` in `connections.go`).

use serde::Deserialize;

/// The `source` object of a request. Empty strings mean "not set", as in Go.
#[derive(Debug, Deserialize)]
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
    ssh_bastion: Option<String>,
    /// Present at all, even as `null`: Go rejects a `null` here, and any value outside MySQL.
    #[serde(default, deserialize_with = "present")]
    mysql_session_time_zone: bool,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    local_plaintext: Option<bool>,
}

fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    serde::de::IgnoredAny::deserialize(deserializer).map(|_| true)
}

fn set(value: &Option<String>) -> bool {
    value.as_deref().is_some_and(|value| !value.is_empty())
}

impl Source {
    /// A TLS connection straight to the server, with or without a client certificate, but without an SSH hop: the
    /// connection kind the Rust driver answers so far.
    pub fn direct_tls(&self) -> bool {
        !set(&self.ssh_bastion) && !self.mysql_session_time_zone && !set(&self.path) && self.local_plaintext != Some(true)
    }

    /// Whether the connection names a client certificate or key: Go then requires both, and presents them.
    pub fn has_client_identity(&self) -> bool {
        set(&self.client_certificate_pem) || set(&self.client_private_key_pem)
    }

    /// The CA bundle, when one is set.
    pub fn ca_bundle(&self) -> Option<&str> {
        self.ca_certificate_pem.as_deref().filter(|pem| !pem.is_empty())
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
