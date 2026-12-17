//! The requests answered here, and the reply each one gets.
//!
//! A request is answered here only when it is a case this program fully covers. Anything else, including any
//! request the Go driver would reject, goes to the Go build unchanged, so its answer stays the reference.

use serde::{Deserialize, Serialize};

use crate::issue::Issue;
use crate::source::Source;

/// Operations with at least one case answered here. For any other operation the process is replaced by the Go build
/// before stdin is read.
pub fn answered_here(operation: &str) -> bool {
    matches!(operation, "verify-profile")
}

/// A request answered here: the operation and its connection.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    operation: String,
    source: Source,
}

impl Request {
    /// The request when this program answers it, otherwise `None`. `operation` is the one named on the command line,
    /// which the request must repeat.
    pub fn parse(operation: &str, input: &[u8]) -> Option<Self> {
        let request: Self = serde_json::from_slice(input).ok()?;
        (request.operation == operation && request.covered()).then_some(request)
    }

    fn covered(&self) -> bool {
        match self.operation.as_str() {
            // The native read path of a TLS PostgreSQL connection without a client certificate or an SSH hop.
            "verify-profile" => self.source.engine == "postgres" && self.source.read_only && self.source.direct_tls(),
            _ => false,
        }
    }
}

/// One JSON reply line. Only the fields of the cases answered here exist; every other field of the Go reply is
/// omitted there too.
#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub struct Reply {
    #[serde(skip_serializing_if = "Option::is_none")]
    native_read_issue: Option<Issue>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    profile_verified: bool,
}

impl Reply {
    pub fn read_issue(issue: Issue) -> Self {
        Self { native_read_issue: Some(issue), ..Self::default() }
    }
}

pub async fn run(request: &Request) -> Reply {
    match request.operation.as_str() {
        "verify-profile" => match crate::postgres::verify_profile(&request.source).await {
            Ok(()) => Reply { profile_verified: true, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        _ => Reply::read_issue(Issue::Failed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = r#""source":{"engine":"postgres","host":"db.example","port":5432,"database":"app","user":"u","password":"p","read_only":true}"#;

    #[test]
    fn only_covered_requests_are_answered_here() {
        let request = |body: &str| Request::parse("verify-profile", body.as_bytes());
        assert!(request(&format!(r#"{{"operation":"verify-profile",{SOURCE}}}"#)).is_some());
        // The command line and the request must name the same operation.
        assert!(Request::parse("objects", format!(r#"{{"operation":"verify-profile",{SOURCE}}}"#).as_bytes()).is_none());
        // Unknown fields, trailing data, other engines, writable or SSH connections and client certificates go to Go.
        assert!(request(&format!(r#"{{"operation":"verify-profile",{SOURCE},"sql":"x"}}"#)).is_none());
        assert!(request(&format!(r#"{{"operation":"verify-profile",{SOURCE}}} x"#)).is_none());
        for (from, to) in [
            ("postgres", "mysql"),
            ("\"read_only\":true", "\"read_only\":false"),
            ("\"read_only\":true", "\"read_only\":true,\"ssh_bastion\":\"jump\""),
            ("\"read_only\":true", "\"read_only\":true,\"client_certificate_pem\":\"x\""),
            ("\"read_only\":true", "\"read_only\":true,\"local_plaintext\":true"),
            ("\"read_only\":true", "\"read_only\":true,\"mysql_session_time_zone\":\"+00:00\""),
            ("\"read_only\":true", "\"read_only\":true,\"mysql_session_time_zone\":null"),
        ] {
            assert!(request(&format!(r#"{{"operation":"verify-profile",{}}}"#, SOURCE.replace(from, to))).is_none(), "{to}");
        }
    }

    #[test]
    fn replies_are_the_go_json() {
        assert_eq!(serde_json::to_string(&Reply { profile_verified: true, ..Reply::default() }).unwrap(), r#"{"profile_verified":true}"#);
        assert_eq!(serde_json::to_string(&Reply::read_issue(Issue::TlsFailed)).unwrap(), r#"{"native_read_issue":{"code":"tls_failed"}}"#);
    }
}
