//! Runtime TLS client material and its nonsecret saved identity marker.

use std::{fmt, net::IpAddr, sync::Arc};

use ring::digest::{Context, SHA256};

use super::Endpoint;

pub(super) const MAX_CERTIFICATE_BYTES: usize = 32 * 1024;
pub(super) const MAX_PRIVATE_KEY_BYTES: usize = 16 * 1024;

#[derive(Clone)]
pub(super) struct Identity(Arc<Material>);

struct Material {
    certificate: String,
    private_key: String,
    digest: String,
}

impl Identity {
    pub(super) fn new(certificate: String, private_key: String) -> Option<Self> {
        if !valid_pair(&certificate, &private_key) {
            return None;
        }
        let mut input = Context::new(&SHA256);
        input.update(b"codeyard-database-client-identity-v1\0");
        for part in [&certificate, &private_key] {
            input.update(&(part.len() as u64).to_be_bytes());
            input.update(part.as_bytes());
        }
        let digest = input
            .finish()
            .as_ref()
            .iter()
            .flat_map(|byte| {
                const HEX: &[u8; 16] = b"0123456789abcdef";
                [char::from(HEX[usize::from(byte >> 4)]), char::from(HEX[usize::from(byte & 0xf)])]
            })
            .collect();
        Some(Self(Arc::new(Material { certificate, private_key, digest })))
    }

    pub(super) fn certificate(&self) -> &str {
        &self.0.certificate
    }

    pub(super) fn private_key(&self) -> &str {
        &self.0.private_key
    }

    pub(super) fn digest(&self) -> &str {
        &self.0.digest
    }
}

impl fmt::Debug for Identity {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Identity([redacted])")
    }
}

pub(super) fn valid_pair(certificate: &str, private_key: &str) -> bool {
    let valid = |pem: &str, limit| pem.len() <= limit && !pem.trim().is_empty() && !pem.contains('\0');
    valid(certificate, MAX_CERTIFICATE_BYTES) && valid(private_key, MAX_PRIVATE_KEY_BYTES)
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

impl PartialEq for Endpoint {
    fn eq(&self, other: &Self) -> bool {
        self.engine == other.engine
            && self.user == other.user
            && self.host == other.host
            && self.port == other.port
            && self.database == other.database
            && self.ssh_bastion == other.ssh_bastion
            && self.ssh_jumps == other.ssh_jumps
            && self.ssh_password_hops == other.ssh_password_hops
            && self.ssh_interactive_hops == other.ssh_interactive_hops
            && self.client_identity_digest == other.client_identity_digest
            && self.mysql_session_time_zone() == other.mysql_session_time_zone()
            && self.path == other.path
    }
}

impl Eq for Endpoint {}

impl Endpoint {
    pub(super) fn with_client_identity(mut self, identity: Identity) -> Option<Self> {
        if !self.engine.supports_full_workspace()
            || self.ssh_bastion().is_some()
            || self.client_identity_digest.as_deref().is_some_and(|digest| digest != identity.digest())
        {
            return None;
        }
        self.client_identity_digest.get_or_insert_with(|| identity.digest().to_owned());
        self.client_identity = Some(identity);
        Some(self)
    }

    pub(super) fn without_client_identity(mut self) -> Self {
        self.client_identity = None;
        self
    }

    pub(super) fn client_identity_required(&self) -> bool {
        self.client_identity_digest.is_some()
    }

    pub(super) fn client_identity(&self) -> Option<&Identity> {
        self.client_identity.as_ref()
    }
}

pub(super) fn deserialize_digest<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    let digest = <String as serde::Deserialize>::deserialize(deserializer)?;
    if !valid_digest(&digest) {
        return Err(serde::de::Error::custom("invalid TLS client identity digest"));
    }
    Ok(Some(digest))
}

pub(super) fn valid_endpoint_host(host: &str) -> bool {
    if host.len() > 253 {
        return false;
    }
    host.parse::<IpAddr>().is_ok()
        || host.strip_suffix('.').unwrap_or(host).split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label.bytes().all(|ch| ch.is_ascii_alphanumeric() || ch == b'-')
        })
}

pub(super) fn valid_ssh_bastion(alias: &str) -> bool {
    (1..=128).contains(&alias.len())
        && alias.as_bytes()[0].is_ascii_alphanumeric()
        && alias.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

/// The most jump hosts a route may have before its bastion, as the driver allows.
pub(super) const MAX_SSH_JUMPS: usize = 3;

/// One to three jump host aliases, each as a bastion alias. A repeated alias is allowed: two aliases may name one host
/// anyway, and the driver chains them as given.
pub(super) fn valid_ssh_jumps(jumps: &[String]) -> bool {
    (1..=MAX_SSH_JUMPS).contains(&jumps.len()) && jumps.iter().all(|jump| valid_ssh_bastion(jump))
}

/// A saved list of jump hosts: present only when not empty.
pub(super) fn deserialize_ssh_jumps<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    let jumps = <Vec<String> as serde::Deserialize>::deserialize(deserializer)?;
    if !valid_ssh_jumps(&jumps) {
        return Err(serde::de::Error::custom("invalid SSH jump host aliases"));
    }
    Ok(jumps)
}

pub(super) fn deserialize_ssh_bastion<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    let alias = <Option<String> as serde::Deserialize>::deserialize(deserializer)?;
    if alias.as_deref().is_some_and(|alias| !valid_ssh_bastion(alias)) {
        return Err(serde::de::Error::custom("invalid SSH bastion alias"));
    }
    Ok(alias)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workbench::database_glue::postgres::Engine;

    #[test]
    fn identity_marker_round_trips_without_runtime_material() {
        let original = Endpoint::from_parts(Engine::Postgres, "reader", "db.example", 5432, "fixture").unwrap();
        let identity = Identity::new("cert\n".into(), "key\r\n".into()).unwrap();
        let bound = original.clone().with_client_identity(identity.clone()).unwrap();
        let json = serde_json::to_value(&bound).unwrap();
        assert_eq!(json["client_identity_digest"], "a5d1284a2d8411441b734d1520fa5a506e55fb6bf474bf29f5e23c0899adf232");
        assert!(json.get("client_identity").is_none());
        assert!(json.get("client_certificate_pem").is_none());
        assert!(json.get("client_private_key_pem").is_none());
        let debug = format!("{bound:?}");
        assert!(debug.contains("[redacted]"));
        assert!(!debug.contains("cert\\n") && !debug.contains("key\\r\\n"));

        let saved: Endpoint = serde_json::from_value(json.clone()).unwrap();
        assert!(saved.client_identity_required());
        assert!(saved.client_identity().is_none());
        assert_eq!(saved, bound);
        assert_ne!(saved, original);
        assert_eq!(bound.clone().without_client_identity(), saved);
        assert!(saved.clone().with_client_identity(Identity::new("cert\n".into(), "key\n".into()).unwrap()).is_none());
        assert!(saved.clone().with_client_identity(identity).unwrap().client_identity().is_some());
        assert!(saved.with_ssh_bastion(Some("fixture-bastion")).is_none());

        let mut invalid = json;
        invalid["client_identity_digest"] = serde_json::Value::Null;
        assert!(serde_json::from_value::<Endpoint>(invalid).is_err());
    }
}
