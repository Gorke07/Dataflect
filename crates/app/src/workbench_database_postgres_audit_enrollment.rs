//! Inspect managed audit enrollment without changing the delivery stream.

use std::ffi::OsString;
use std::io::{self, Write};

use serde::Serialize;

use super::audit::transport::{Config, EnrollmentCheckError, Unavailable};

pub(crate) const CHECK_DATABASE_AUDIT_ENROLLMENT_ARG: &str = "--check-database-audit-enrollment";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Status {
    Verified,
    ConfigurationValid,
    NotConfigured,
    ConfigurationInvalid,
    CredentialUnavailable,
    CollectorUnverified,
}

#[derive(Serialize)]
struct Report {
    version: u8,
    status: Status,
}

pub(crate) fn run_cli(mut args: impl Iterator<Item = OsString>) -> i32 {
    let status = match args.next() {
        None => check(Config::read()),
        Some(mode) if mode == "--validate-stdin" && args.next().is_none() => match Config::validate_document(io::stdin().lock()) {
            Ok(()) => Status::ConfigurationValid,
            Err(_) => Status::ConfigurationInvalid,
        },
        Some(_) => return 2,
    };
    let mut stdout = io::stdout().lock();
    let report = Report { version: 1, status };
    if serde_json::to_writer(&mut stdout, &report).is_err() || writeln!(stdout).is_err() {
        return 1;
    }
    i32::from(!matches!(status, Status::Verified | Status::ConfigurationValid))
}

fn check(config: Result<Option<Config>, Unavailable>) -> Status {
    match config {
        Ok(Some(config)) => check_receiver(&config),
        Ok(None) => Status::NotConfigured,
        Err(_) => Status::ConfigurationInvalid,
    }
}

pub(super) fn check_receiver(config: &Config) -> Status {
    match config.check_enrollment() {
        Ok(()) => Status::Verified,
        Err(EnrollmentCheckError::Credential) => Status::CredentialUnavailable,
        Err(EnrollmentCheckError::Collector) => Status::CollectorUnverified,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enrollment_reports_are_stable_and_have_no_device_identifiers() {
        assert_eq!(check(Ok(None)), Status::NotConfigured);
        assert_eq!(check(Err(Unavailable)), Status::ConfigurationInvalid);
        for (status, value) in [
            (Status::Verified, "verified"),
            (Status::ConfigurationValid, "configuration_valid"),
            (Status::NotConfigured, "not_configured"),
            (Status::ConfigurationInvalid, "configuration_invalid"),
            (Status::CredentialUnavailable, "credential_unavailable"),
            (Status::CollectorUnverified, "collector_unverified"),
        ] {
            assert_eq!(serde_json::to_value(Report { version: 1, status }).unwrap(), serde_json::json!({"version": 1, "status": value}));
        }
    }
}
