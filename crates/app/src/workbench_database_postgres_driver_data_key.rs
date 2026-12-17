//! Exact ordered primary-key values carried by the companion protocol.

use std::fmt;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::Engine;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(untagged, deny_unknown_fields)]
pub(in super::super) enum KeyPart {
    Integer(i64),
    Uuid {
        #[serde(with = "canonical_uuid")]
        uuid: Uuid,
    },
    Unsigned {
        #[serde(with = "canonical_unsigned")]
        unsigned: u64,
    },
}

impl fmt::Display for KeyPart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Integer(value) => value.fmt(f),
            Self::Uuid { uuid } => uuid.hyphenated().fmt(f),
            Self::Unsigned { unsigned } => unsigned.fmt(f),
        }
    }
}

impl KeyPart {
    pub(in super::super) fn is_tagged(self) -> bool {
        !matches!(self, Self::Integer(_))
    }

    pub(super) fn supported_by(self, engine: Engine) -> bool {
        match self {
            Self::Integer(_) => true,
            Self::Uuid { .. } => engine == Engine::Postgres,
            Self::Unsigned { .. } => engine == Engine::Mysql,
        }
    }
}

pub(super) fn same_layout(left: &[KeyPart], right: &[KeyPart]) -> bool {
    left.len() == right.len() && left.iter().zip(right).all(|(left, right)| std::mem::discriminant(left) == std::mem::discriminant(right))
}

mod canonical_unsigned {
    use serde::{Deserialize, Deserializer, Serializer, de};

    pub(super) fn serialize<S: Serializer>(value: &u64, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(value)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
        let raw = String::deserialize(deserializer)?;
        if !(1..=20).contains(&raw.len()) || (raw.len() > 1 && raw.starts_with('0')) || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(de::Error::custom("unsigned key must use canonical decimal form"));
        }
        raw.parse().map_err(de::Error::custom)
    }
}

mod canonical_uuid {
    use serde::{Deserialize, Deserializer, Serializer, de};
    use uuid::Uuid;

    pub(super) fn serialize<S: Serializer>(value: &Uuid, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(value.hyphenated().encode_lower(&mut Uuid::encode_buffer()))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Uuid, D::Error> {
        let raw = String::deserialize(deserializer)?;
        let uuid = Uuid::parse_str(&raw).map_err(de::Error::custom)?;
        let mut buffer = Uuid::encode_buffer();
        let canonical: &str = uuid.hyphenated().encode_lower(&mut buffer);
        if raw != canonical {
            return Err(de::Error::custom("UUID must use canonical lowercase hyphenated form"));
        }
        Ok(uuid)
    }
}
