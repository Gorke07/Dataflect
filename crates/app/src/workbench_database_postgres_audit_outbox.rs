//! Durable enrolled audit events and a single delivery lease.

use std::fs::File;

use serde::{Deserialize, Serialize};

use super::wire::{Envelope, Event, Head, MAX_COUNTER};
use super::{Entry, Journal, Outcome, Unavailable, is_hex};

const DELIVERY_LOCK: &str = ".delivery.lock";
const MAX_EVENTS: usize = 1024;
const MAX_BATCH: usize = 32;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Outbox {
    binding: String,
    acknowledged: Head,
    pending: Vec<Envelope>,
    // Acknowledging a Started event never frees the space reserved for its outcome.
    reserved: Vec<String>,
}

impl Outbox {
    pub(super) fn new(installation: &str, binding: &str) -> Result<Self, Unavailable> {
        let acknowledged = Head::initial(installation);
        if !is_hex(binding, 64) || !acknowledged.valid_for(installation) {
            return Err(Unavailable);
        }
        Ok(Self { binding: binding.to_owned(), acknowledged, pending: Vec::new(), reserved: Vec::new() })
    }

    pub(super) fn require_binding(&self, installation: &str, binding: &str) -> Result<(), Unavailable> {
        (self.acknowledged.installation == installation && self.binding == binding).then_some(()).ok_or(Unavailable)
    }

    pub(super) fn validate(&self, entries: &[Entry]) -> Result<(), Unavailable> {
        if !is_hex(&self.binding, 64)
            || !self.acknowledged.valid_for(&self.acknowledged.installation)
            || self.pending.len() + self.reserved.len() > MAX_EVENTS
            || self.reserved.windows(2).any(|pair| pair[0] >= pair[1])
            || self.reserved.iter().any(|id| !entries.iter().any(|entry| entry.id == *id && entry.outcome == Outcome::Started))
        {
            return Err(Unavailable);
        }
        let (mut sequence, mut digest) = (self.acknowledged.sequence, self.acknowledged.digest.as_str());
        for envelope in &self.pending {
            sequence = sequence.checked_add(1).ok_or(Unavailable)?;
            let expected = Envelope::new(&self.acknowledged.installation, sequence, digest, envelope.event.clone())?;
            if envelope != &expected {
                return Err(Unavailable);
            }
            digest = &envelope.digest;
        }
        if sequence > MAX_COUNTER - self.reserved.len() as u64 {
            return Err(Unavailable);
        }
        Ok(())
    }

    pub(super) fn start(&mut self, entry: &Entry) -> Result<(), Unavailable> {
        let slots = self.pending.len() + self.reserved.len() + 2;
        if slots > MAX_EVENTS || self.acknowledged.sequence > MAX_COUNTER - slots as u64 || self.pending.iter().any(|pending| pending.event.id == entry.id) {
            return Err(Unavailable);
        }
        let position = self.reserved.binary_search(&entry.id).err().ok_or(Unavailable)?;
        self.append(entry)?;
        self.reserved.insert(position, entry.id.clone());
        Ok(())
    }

    pub(super) fn finish(&mut self, entry: &Entry) -> Result<(), Unavailable> {
        let position = self.reserved.binary_search(&entry.id).map_err(|_| Unavailable)?;
        self.append(entry)?;
        self.reserved.remove(position);
        Ok(())
    }

    fn append(&mut self, entry: &Entry) -> Result<(), Unavailable> {
        let (sequence, digest) = self.pending.last().map_or((self.acknowledged.sequence, &self.acknowledged.digest), |last| (last.sequence, &last.digest));
        let sequence = sequence.checked_add(1).ok_or(Unavailable)?;
        let envelope = Envelope::new(&self.acknowledged.installation, sequence, digest, Event::from(entry))?;
        self.pending.push(envelope);
        Ok(())
    }

    fn batch(&self) -> DeliveryBatch {
        DeliveryBatch { acknowledged: self.acknowledged.clone(), pending: self.pending.iter().take(MAX_BATCH).cloned().collect() }
    }

    fn ack(&mut self, expected: &Head, accepted: &Head) -> Result<(), Unavailable> {
        if expected != &self.acknowledged || !accepted.valid_for(&expected.installation) {
            return Err(Unavailable);
        }
        if accepted == expected {
            return Ok(());
        }
        let position =
            self.pending.iter().take(MAX_BATCH).position(|entry| entry.sequence == accepted.sequence && entry.digest == accepted.digest).ok_or(Unavailable)?;
        self.pending.drain(..=position);
        self.acknowledged = accepted.clone();
        Ok(())
    }
}

/// The exclusive sender for an enrolled journal. Writes use a different lease.
pub(in super::super) struct Delivery {
    journal: Journal,
    _lease: File,
    installation: String,
    binding: String,
}

/// A bounded consecutive prefix and its last acknowledged predecessor.
pub(in super::super) struct DeliveryBatch {
    pub(in super::super) acknowledged: Head,
    pub(in super::super) pending: Vec<Envelope>,
}

impl Delivery {
    pub(super) fn claim(journal: Journal, installation: &str, binding: &str) -> Result<Self, Unavailable> {
        let lease = journal.lock_file(DELIVERY_LOCK)?;
        crate::fsutil::try_lock_settled(&lease).map_err(|_| Unavailable)?;
        {
            let _lock = journal.lock()?;
            journal.snapshot(false)?.outbox.as_ref().ok_or(Unavailable)?.require_binding(installation, binding)?;
        }
        Ok(Self { journal, _lease: lease, installation: installation.to_owned(), binding: binding.to_owned() })
    }

    pub(in super::super) fn batch(&self) -> Result<DeliveryBatch, Unavailable> {
        let _lock = self.journal.lock()?;
        let snapshot = self.journal.snapshot(false)?;
        let outbox = snapshot.outbox.as_ref().ok_or(Unavailable)?;
        outbox.require_binding(&self.installation, &self.binding)?;
        Ok(outbox.batch())
    }

    pub(in super::super) fn ack(&self, expected: &Head, accepted: &Head) -> Result<(), Unavailable> {
        let _lock = self.journal.lock()?;
        let mut snapshot = self.journal.snapshot(false)?;
        let outbox = snapshot.outbox.as_mut().ok_or(Unavailable)?;
        outbox.require_binding(&self.installation, &self.binding)?;
        outbox.ack(expected, accepted)?;
        if expected == accepted {
            return Ok(());
        }
        self.journal.publish_snapshot(&snapshot, true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workbench::database_glue::postgres::{Endpoint, Engine, Environment, audit};

    const INSTALLATION: &str = "cda00000000000000000000000000001";
    const BINDING: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn endpoint() -> Endpoint {
        Endpoint::from_parts(Engine::Postgres, "local-fixture", "db.example.test", 5432, "staging").unwrap()
    }

    fn acknowledge(batch: &DeliveryBatch, index: usize) -> Head {
        batch.pending[index].head()
    }

    #[test]
    fn audit_outbox_enrollment_reuses_seal_and_retires_only_the_exact_acknowledged_prefix() {
        let directory = tempfile::tempdir().unwrap();
        let journal = || Journal::open(directory.path()).unwrap();
        let lease = || Delivery::claim(journal(), INSTALLATION, BINDING);
        let start = || journal().start_with(audit::Operation::Transfer, &endpoint(), Environment::Staging, Some((INSTALLATION, BINDING)));

        journal().start(audit::Operation::Import, &endpoint(), Environment::Staging).unwrap().finish(Outcome::Applied).unwrap();
        let prior = journal().recent().unwrap();
        journal().enroll(INSTALLATION, BINDING).unwrap();
        assert_eq!(journal().recent().unwrap(), prior);
        assert!(journal().enroll(INSTALLATION, &"f".repeat(64)).is_err());
        assert!(journal().start(audit::Operation::Import, &endpoint(), Environment::Staging).is_err());
        let sealed = std::fs::read(directory.path().join(audit::SEALED_FILE)).unwrap();
        let key = std::fs::read(directory.path().join(audit::SEAL_KEY_FILE)).unwrap().try_into().unwrap();
        assert!(audit::seal::decode(&sealed, &key).is_err(), "a v2 reader must reject the enrolled snapshot");

        let ticket = start().unwrap();
        let delivery = lease().unwrap();
        assert!(lease().is_err(), "a second sender must not interleave requests");
        let batch = delivery.batch().unwrap();
        assert_eq!(batch.pending[0].sequence, 1);
        assert_eq!(batch.pending[0].event, Event::from(&ticket.started));
        assert_eq!(batch.pending.len(), 1);
        let first = acknowledge(&batch, 0);
        drop(delivery);

        let delivery = lease().unwrap();
        assert_eq!(delivery.batch().unwrap().pending, batch.pending, "an uncertain delivery retries the same bytes");
        // Writes can finish while the one sender holds its own lease.
        ticket.finish(Outcome::Applied).unwrap();
        let latest = delivery.batch().unwrap();
        assert_eq!(latest.pending.len(), 2);
        assert_eq!(latest.pending[1].event, Event::from(journal().recent().unwrap().iter().find(|entry| entry.id != prior[0].id).unwrap()));
        let mut incorrect = first.clone();
        incorrect.digest = "f".repeat(64);
        assert!(delivery.ack(&batch.acknowledged, &incorrect).is_err());
        assert_eq!(delivery.batch().unwrap().pending, latest.pending);
        delivery.ack(&batch.acknowledged, &first).unwrap();
        assert!(delivery.ack(&batch.acknowledged, &first).is_err());
        let second = acknowledge(&latest, 1);
        delivery.ack(&first, &second).unwrap();
        assert_eq!(delivery.batch().unwrap().acknowledged, second);
        assert!(delivery.batch().unwrap().pending.is_empty());

        let interrupted = start().unwrap();
        let interrupted_id = interrupted.started.id.clone();
        drop(interrupted);
        drop(delivery);
        let recovered = lease().unwrap().batch().unwrap();
        assert_eq!(recovered.pending[0].sequence, 3);
        assert!(journal().recent().unwrap().iter().any(|entry| entry.id == interrupted_id && entry.outcome == Outcome::Started));
    }

    #[test]
    fn audit_outbox_finishes_existing_local_attempts_without_delivering_them() {
        let directory = tempfile::tempdir().unwrap();
        let journal = || Journal::open(directory.path()).unwrap();
        let local = journal().start(audit::Operation::Import, &endpoint(), Environment::Staging).unwrap();
        let local_id = local.started.id.clone();
        journal().enroll(INSTALLATION, BINDING).unwrap();
        let managed = journal().start_with(audit::Operation::Transfer, &endpoint(), Environment::Staging, Some((INSTALLATION, BINDING))).unwrap();
        let managed_id = managed.started.id.clone();

        local.finish(Outcome::Applied).unwrap();
        managed.finish(Outcome::Rejected).unwrap();

        let entries = journal().recent().unwrap();
        assert_eq!(entries.iter().find(|entry| entry.id == local_id).unwrap().outcome, Outcome::Applied);
        assert_eq!(entries.iter().find(|entry| entry.id == managed_id).unwrap().outcome, Outcome::Rejected);

        let batch = Delivery::claim(journal(), INSTALLATION, BINDING).unwrap().batch().unwrap();
        assert_eq!(batch.pending.len(), 2);
        assert!(batch.pending.iter().all(|pending| pending.event.id == managed_id));
        assert_eq!((batch.pending[0].event.outcome, batch.pending[1].event.outcome), (Outcome::Started, Outcome::Rejected));
    }

    #[test]
    fn audit_outbox_protects_terminal_capacity_while_offline() {
        let mut outbox = Outbox::new(INSTALLATION, BINDING).unwrap();
        let mut entry = Entry {
            version: audit::VERSION,
            id: String::new(),
            operation: audit::Operation::Migration,
            outcome: Outcome::Started,
            engine: Engine::Postgres,
            environment: Environment::Staging,
            endpoint_fingerprint: BINDING.to_owned(),
            started_at_ms: 1,
            finished_at_ms: None,
        };
        for index in 0..MAX_EVENTS / 2 {
            entry.id = format!("{index:032x}");
            outbox.start(&entry).unwrap();
            entry.outcome = Outcome::Rejected;
            entry.finished_at_ms = Some(2);
            outbox.finish(&entry).unwrap();
            entry.outcome = Outcome::Started;
            entry.finished_at_ms = None;
        }
        entry.id = "f".repeat(32);
        assert!(outbox.start(&entry).is_err());
        let batch = outbox.batch();
        assert_eq!(batch.pending.len(), MAX_BATCH);
        outbox.ack(&batch.acknowledged, &acknowledge(&batch, MAX_BATCH - 1)).unwrap();
        outbox.start(&entry).unwrap();
        assert_eq!(outbox.reserved, [entry.id]);
    }
}
