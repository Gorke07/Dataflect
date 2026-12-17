//! Verify an in-memory SQL client identity without opening or saving a profile.

use std::ffi::OsString;
use std::io::{Read, Write};

use database::QueryCancellation;
use serde::{Deserialize, Deserializer, Serialize};

use super::driver::{self, ProbeError, ReadIssue};
use super::{Endpoint, Engine};

pub(crate) const CHECK_DATABASE_CLIENT_CONNECTION_ARG: &str = "--check-database-client-connection";
const VALIDATE_STDIN_ARG: &str = "--validate-stdin";
const MAX_REQUEST_BYTES: u64 = 128 * 1024;
const MAX_CERTIFICATE_BYTES: usize = 32 * 1024;
const MAX_PRIVATE_KEY_BYTES: usize = 16 * 1024;
const MAX_PASSWORD_BYTES: usize = 4 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    version: u8,
    engine: Engine,
    address: String,
    password: String,
    #[serde(default, deserialize_with = "present_certificate")]
    ca_certificate_pem: Option<String>,
    client_certificate_pem: String,
    client_private_key_pem: String,
}

fn present_certificate<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

impl Request {
    fn read(input: impl Read) -> Option<(Endpoint, Self)> {
        let mut bytes = Vec::new();
        let size = input.take(MAX_REQUEST_BYTES + 1).read_to_end(&mut bytes).ok()?;
        if size as u64 > MAX_REQUEST_BYTES {
            return None;
        }
        if bytes.iter().copied().find(|byte| !byte.is_ascii_whitespace()) != Some(b'{') {
            return None;
        }
        let request: Self = serde_json::from_slice(&bytes).ok()?;
        let endpoint = Endpoint::parse_for(request.engine, &request.address)?;
        let valid_pem = |value: &str, max: usize| value.len() <= max && !value.trim().is_empty() && !value.contains('\0');
        (request.version == 1
            && endpoint.address() == request.address
            && request.password.len() <= MAX_PASSWORD_BYTES
            && !request.password.contains('\0')
            && request.ca_certificate_pem.as_deref().is_none_or(|ca| valid_pem(ca, MAX_CERTIFICATE_BYTES))
            && valid_pem(&request.client_certificate_pem, MAX_CERTIFICATE_BYTES)
            && valid_pem(&request.client_private_key_pem, MAX_PRIVATE_KEY_BYTES))
        .then_some((endpoint, request))
    }
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Verified,
    InvalidRequest,
    TlsFailed,
    AuthenticationFailed,
    PermissionDenied,
    ConnectionFailed,
    DriverUnavailable,
    VerificationFailed,
}

#[derive(Serialize)]
struct Report {
    version: u8,
    status: Status,
}

/// Validate a bounded stdin document and verify the configured identity over TLS.
pub(crate) fn run_database_client_check(args: impl Iterator<Item = OsString>, input: impl Read, output: impl Write) -> u8 {
    check(args, input, output, |endpoint, request| {
        driver::verify_client_identity(
            endpoint,
            request.password,
            request.ca_certificate_pem.as_deref(),
            &request.client_certificate_pem,
            &request.client_private_key_pem,
            &QueryCancellation::default(),
        )
    })
}

fn check(
    mut args: impl Iterator<Item = OsString>,
    input: impl Read,
    mut output: impl Write,
    verify: impl FnOnce(Endpoint, Request) -> Result<(), ProbeError>,
) -> u8 {
    if !args.next().is_some_and(|arg| arg == VALIDATE_STDIN_ARG) || args.next().is_some() {
        return 2;
    }
    let status = match Request::read(input) {
        None => Status::InvalidRequest,
        Some((endpoint, request)) => match verify(endpoint, request) {
            Ok(()) => Status::Verified,
            Err(ProbeError::Unavailable | ProbeError::IncompatibleDriver) => Status::DriverUnavailable,
            Err(ProbeError::ReadIssue(ReadIssue::TlsFailed)) => Status::TlsFailed,
            Err(ProbeError::ReadIssue(ReadIssue::AuthenticationFailed)) => Status::AuthenticationFailed,
            Err(ProbeError::ReadIssue(ReadIssue::PermissionDenied)) => Status::PermissionDenied,
            Err(ProbeError::TimedOut | ProbeError::ReadIssue(ReadIssue::ConnectionFailed)) => Status::ConnectionFailed,
            Err(_) => Status::VerificationFailed,
        },
    };
    if serde_json::to_writer(&mut output, &Report { version: 1, status }).is_err() || writeln!(output).is_err() {
        return 1;
    }
    u8::from(!matches!(status, Status::Verified))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOCUMENT: &str = r#"{"version":1,"engine":"postgres","address":"reader@[::1]:5432 db","password":"","client_certificate_pem":"fixture-cert","client_private_key_pem":"fixture-key"}"#;

    #[test]
    fn client_check_validates_canonical_bounded_input_before_dispatch() {
        let mut output = Vec::new();
        assert_eq!(check(std::iter::empty(), DOCUMENT.as_bytes(), &mut output, |_, _| unreachable!()), 2);
        assert!(output.is_empty());
        for invalid in [
            r#"[1,"postgres","reader@[::1]:5432 db","","fixture CA","fixture-cert","fixture-key"]"#.to_owned(),
            DOCUMENT.replace("\"version\":1", "\"version\":2"),
            DOCUMENT.replace("\"version\":1", "\"version\":1,\"version\":1"),
            DOCUMENT.replace("\"engine\":\"postgres\"", "\"engine\":\"sqlite\""),
            DOCUMENT.replace(":5432 db", " db"),
            DOCUMENT.replace("\"password\":\"\"", r#""password":"\u0000""#),
            DOCUMENT.replace("\"password\":\"\"", "\"ca_certificate_pem\":null,\"password\":\"\""),
            DOCUMENT.replace("\"password\":\"\"", "\"ssh_bastion\":\"fixture\",\"password\":\"\""),
            DOCUMENT.replace("fixture-key", ""),
            DOCUMENT.replace("fixture-key", &"x".repeat(MAX_PRIVATE_KEY_BYTES + 1)),
            format!("{DOCUMENT}{}", " ".repeat(MAX_REQUEST_BYTES as usize)),
        ] {
            output.clear();
            let code = check([VALIDATE_STDIN_ARG.into()].into_iter(), invalid.as_bytes(), &mut output, |_, _| unreachable!());
            assert_eq!(code, 1);
            assert_eq!(output, b"{\"version\":1,\"status\":\"invalid_request\"}\n");
        }
    }

    #[test]
    fn client_check_report_contains_only_fixed_status() {
        for (result, exit, status) in [
            (Ok(()), 0, "verified"),
            (Err(ProbeError::ReadIssue(ReadIssue::TlsFailed)), 1, "tls_failed"),
            (Err(ProbeError::ReadIssue(ReadIssue::AuthenticationFailed)), 1, "authentication_failed"),
            (Err(ProbeError::ReadIssue(ReadIssue::PermissionDenied)), 1, "permission_denied"),
            (Err(ProbeError::ReadIssue(ReadIssue::ConnectionFailed)), 1, "connection_failed"),
            (Err(ProbeError::IncompatibleDriver), 1, "driver_unavailable"),
            (Err(ProbeError::DriverFailed), 1, "verification_failed"),
        ] {
            let mut output = Vec::new();
            let code = check([VALIDATE_STDIN_ARG.into()].into_iter(), DOCUMENT.as_bytes(), &mut output, |endpoint, request| {
                assert_eq!(endpoint.address(), "reader@[::1]:5432 db");
                assert!(request.password.is_empty());
                assert!(request.ca_certificate_pem.is_none());
                assert_eq!(request.client_certificate_pem, "fixture-cert");
                assert_eq!(request.client_private_key_pem, "fixture-key");
                result
            });
            assert_eq!(code, exit);
            assert_eq!(output, format!("{{\"version\":1,\"status\":\"{status}\"}}\n").into_bytes());
        }
    }
}
