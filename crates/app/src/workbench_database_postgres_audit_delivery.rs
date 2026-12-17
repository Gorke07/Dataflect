//! Require a durable collector acknowledgement before a managed write can start.

use std::fmt;
use std::time::{Duration, Instant};

use super::audit::{self, Operation, Outcome, transport::Config, wire};
use super::{Endpoint, Environment};

const DELIVERY_BUDGET: Duration = Duration::from_secs(12);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Unavailable;

impl fmt::Display for Unavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Central database audit delivery could not be confirmed.")
    }
}

impl std::error::Error for Unavailable {}

pub(super) struct Ticket {
    local: audit::Ticket,
    config: Option<Config>,
}

pub(super) fn start(operation: Operation, endpoint: &Endpoint, environment: Environment) -> gpui::Result<Ticket> {
    match configured()? {
        Some(config) => start_required(config, operation, endpoint, environment).map_err(Into::into),
        None => Ok(Ticket { local: audit::start(operation, endpoint, environment)?, config: None }),
    }
}

fn start_required(config: Config, operation: Operation, endpoint: &Endpoint, environment: Environment) -> Result<Ticket, Unavailable> {
    let installation = config.installation();
    let binding = config.binding();
    let deadline = Instant::now() + DELIVERY_BUDGET;
    // The format change is durable before any configured delivery attempt.
    // An older local-only writer cannot reopen this enrolled journal.
    audit::enroll(installation, &binding).map_err(|_| Unavailable)?;
    let lease = audit::delivery(installation, &binding).map_err(|_| Unavailable)?;
    synchronize(&lease, &config, deadline)?;
    let ticket = audit::start_enrolled(operation, endpoint, environment, installation, &binding).map_err(|_| Unavailable)?;
    if synchronize(&lease, &config, deadline).is_err() {
        // The database operation was never dispatched. Queue this outcome
        // even if the collector received Started and its reply was lost.
        let _ = ticket.finish(Outcome::NotStarted);
        return Err(Unavailable);
    }
    Ok(Ticket { local: ticket, config: Some(config) })
}

impl Ticket {
    pub(super) fn finish(self, outcome: Outcome) -> gpui::Result<()> {
        self.local.finish(outcome)?;
        if let Some(config) = self.config {
            flush(&config)?;
        }
        Ok(())
    }
}

/// Opening history retries outstanding delivery without contacting a database.
pub(super) fn refresh() -> Option<Result<(), Unavailable>> {
    match configured() {
        Ok(Some(config)) => Some(flush(&config)),
        Ok(None) => None,
        Err(_) => Some(Err(Unavailable)),
    }
}

fn configured() -> Result<Option<Config>, Unavailable> {
    #[cfg(test)]
    if std::env::var_os("DATAFLECT_TEST_AUDIT_WRITE_CONTROL").is_some() {
        return live_write_fixture().map(Some);
    }
    Config::read().map_err(|_| Unavailable)
}

#[cfg(test)]
pub(super) fn live_write_fixture() -> Result<Config, Unavailable> {
    use std::path::PathBuf;

    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Fixture {
        url: String,
        installation: String,
        ca_pem: String,
        token: String,
        head_before: u64,
        #[serde(default)]
        unavailable: bool,
        #[serde(default)]
        divergent: bool,
    }

    let path = PathBuf::from(std::env::var_os("DATAFLECT_TEST_AUDIT_RECEIVER_CONFIG").ok_or(Unavailable)?);
    if !path.is_absolute() || std::env::var_os("DATAFLECT_STATE_DIR").is_none() {
        return Err(Unavailable);
    }
    let fixture: Fixture = serde_json::from_slice(&std::fs::read(path).map_err(|_| Unavailable)?).map_err(|_| Unavailable)?;
    if fixture.head_before != 0 || fixture.unavailable || fixture.divergent {
        return Err(Unavailable);
    }
    Config::from_fixture(&fixture.url, &fixture.installation, &fixture.ca_pem, &fixture.token).map_err(|_| Unavailable)
}

fn flush(config: &Config) -> Result<(), Unavailable> {
    let installation = config.installation();
    let binding = config.binding();
    let deadline = Instant::now() + DELIVERY_BUDGET;
    audit::enroll(installation, &binding).map_err(|_| Unavailable)?;
    let lease = audit::delivery(installation, &binding).map_err(|_| Unavailable)?;
    synchronize(&lease, config, deadline)
}

fn synchronize(lease: &audit::Delivery, receiver: &Config, deadline: Instant) -> Result<(), Unavailable> {
    if Instant::now() >= deadline {
        return Err(Unavailable);
    }
    let remote = receiver.head().map_err(|_| Unavailable)?;
    let batch = lease.batch().map_err(|_| Unavailable)?;
    if checkpoint_advance(&batch.acknowledged, &batch.pending, &remote)? {
        lease.ack(&batch.acknowledged, &remote).map_err(|_| Unavailable)?;
    }
    loop {
        let batch = lease.batch().map_err(|_| Unavailable)?;
        if batch.pending.is_empty() {
            return Ok(());
        }
        let mut acknowledged = batch.acknowledged;
        for event in batch.pending {
            if Instant::now() >= deadline {
                return Err(Unavailable);
            }
            let response = receiver.send(&event).map_err(|_| Unavailable)?;
            if response != event.head() {
                return Err(Unavailable);
            }
            lease.ack(&acknowledged, &response).map_err(|_| Unavailable)?;
            acknowledged = response;
        }
    }
}

fn checkpoint_advance(acknowledged: &wire::Head, pending: &[wire::Envelope], remote: &wire::Head) -> Result<bool, Unavailable> {
    if !remote.valid_for(&acknowledged.installation) {
        return Err(Unavailable);
    }
    if remote == acknowledged {
        return Ok(false);
    }
    if remote.sequence > acknowledged.sequence && pending.iter().any(|event| event.sequence == remote.sequence && event.head() == *remote) {
        return Ok(true);
    }
    // A head behind our ACK, or ahead of all locally provable events, is
    // divergence. Only the exact pending prefix can repair a lost ACK.
    Err(Unavailable)
}

#[cfg(test)]
#[path = "workbench_database_postgres_audit_delivery_tests.rs"]
mod tests;
