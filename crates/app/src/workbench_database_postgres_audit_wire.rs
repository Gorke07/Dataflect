//! Immutable, redacted events for the central database audit stream.

use ring::digest::{Context, SHA256};
use serde::{Deserialize, Serialize};

use super::{Engine, Entry, Environment, Operation, Outcome, Unavailable, hex, is_hex};

pub(in super::super) const VERSION: u8 = 1;
pub(in super::super) const INITIAL_DIGEST: &str = "0000000000000000000000000000000000000000000000000000000000000000";
pub(super) const MAX_COUNTER: u64 = i64::MAX as u64;

// Declaration order is the v1 canonical JSON order. All strings are ASCII enums or IDs.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct Event {
    pub(super) id: String,
    pub(super) operation: Operation,
    pub(super) outcome: Outcome,
    pub(super) engine: Engine,
    pub(super) environment: Environment,
    pub(super) started_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) finished_at_ms: Option<u64>,
}

impl From<&Entry> for Event {
    fn from(entry: &Entry) -> Self {
        Self {
            id: entry.id.clone(),
            operation: entry.operation,
            outcome: entry.outcome,
            engine: entry.engine,
            environment: entry.environment,
            started_at_ms: entry.started_at_ms,
            finished_at_ms: entry.finished_at_ms,
        }
    }
}

impl Event {
    fn valid(&self) -> bool {
        is_hex(&self.id, 32)
            && (1..=MAX_COUNTER).contains(&self.started_at_ms)
            && match (self.outcome, self.finished_at_ms) {
                (Outcome::Started, None) => true,
                (Outcome::Started, Some(_)) | (_, None) => false,
                (_, Some(finished)) => (self.started_at_ms..=MAX_COUNTER).contains(&finished),
            }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct Envelope {
    pub(super) version: u8,
    pub(in super::super) installation: String,
    pub(in super::super) sequence: u64,
    pub(super) previous_digest: String,
    pub(super) event: Event,
    pub(in super::super) digest: String,
}

impl Envelope {
    pub(in super::super) fn new(installation: &str, sequence: u64, previous_digest: &str, event: Event) -> Result<Self, Unavailable> {
        if !is_hex(installation, 32)
            || !(1..=MAX_COUNTER).contains(&sequence)
            || !is_hex(previous_digest, 64)
            || (sequence == 1) != (previous_digest == INITIAL_DIGEST)
            || !event.valid()
        {
            return Err(Unavailable);
        }
        let json = serde_json::to_vec(&event).map_err(|_| Unavailable)?;
        let mut hash = Context::new(&SHA256);
        hash.update(b"codeyard-audit-event-v1\0");
        hash.update(installation.as_bytes());
        hash.update(&sequence.to_be_bytes());
        hash.update(previous_digest.as_bytes());
        hash.update(&json);
        Ok(Self {
            version: VERSION,
            installation: installation.to_owned(),
            sequence,
            previous_digest: previous_digest.to_owned(),
            event,
            digest: hex(hash.finish().as_ref()),
        })
    }

    pub(in super::super) fn head(&self) -> Head {
        Head { version: self.version, installation: self.installation.clone(), sequence: self.sequence, digest: self.digest.clone() }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct Head {
    pub(in super::super) version: u8,
    pub(in super::super) installation: String,
    pub(in super::super) sequence: u64,
    pub(in super::super) digest: String,
}

impl Head {
    pub(in super::super) fn initial(installation: &str) -> Self {
        Self { version: VERSION, installation: installation.to_owned(), sequence: 0, digest: INITIAL_DIGEST.to_owned() }
    }

    pub(in super::super) fn valid_for(&self, installation: &str) -> bool {
        self.version == VERSION
            && self.installation == installation
            && is_hex(installation, 32)
            && self.sequence <= MAX_COUNTER
            && is_hex(&self.digest, 64)
            && (self.sequence == 0) == (self.digest == INITIAL_DIGEST)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delivery_wire_matches_the_cross_language_golden_event_and_omits_local_details() {
        let entry = Entry {
            version: 1,
            id: "f".repeat(32),
            operation: Operation::SqlWrite,
            outcome: Outcome::Started,
            engine: Engine::Postgres,
            environment: Environment::Staging,
            endpoint_fingerprint: "a".repeat(64),
            started_at_ms: 1_700_000_000_000,
            finished_at_ms: None,
        };
        let event = Envelope::new("0123456789abcdef0123456789abcdef", 1, INITIAL_DIGEST, Event::from(&entry)).unwrap();
        assert_eq!(event.digest, "c208d666071c4cfdab988e8f6132b60ef30d75c39358c696ca4dda8bcfd54d67");
        let json = serde_json::to_string(&event).unwrap();
        assert!(!json.contains(&entry.endpoint_fingerprint));
        assert!(!json.contains("finished_at_ms"));
        assert!(event.head().valid_for("0123456789abcdef0123456789abcdef"));
        assert!(!event.head().valid_for(&"0".repeat(32)));
    }
}
