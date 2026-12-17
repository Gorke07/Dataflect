//! The fixed issue codes of a native read reply (`native_read_errors.go`). The app matches these codes and never
//! sees certificate, server or connection text.

use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Issue {
    Cancelled,
    Timeout,
    AuthenticationFailed,
    PermissionDenied,
    SyntaxError,
    ConnectionFailed,
    TlsFailed,
    Failed,
    /// An SSH bastion failure, which the Go driver replies with as `ssh_issue` and its text instead of a read issue.
    Ssh(crate::ssh::SshIssue),
}

impl Issue {
    pub fn code(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::Timeout => "timeout",
            Self::AuthenticationFailed => "authentication_failed",
            Self::PermissionDenied => "permission_denied",
            Self::SyntaxError => "syntax_error",
            Self::ConnectionFailed => "connection_failed",
            Self::TlsFailed => "tls_failed",
            Self::Failed => "failed",
            Self::Ssh(crate::ssh::SshIssue::TlsRequired) => "tls_failed",
            Self::Ssh(_) => "connection_failed",
        }
    }

    /// The issue for a PostgreSQL SQLSTATE, as the Go driver maps pgconn errors.
    pub fn from_sqlstate(code: &str, message: &str) -> Self {
        match code {
            // SQLSTATE 57014 is also used by pg_cancel_backend and CancelRequest.
            "57014" if message == "canceling statement due to statement timeout" => Self::Timeout,
            "28P01" => Self::AuthenticationFailed,
            "28000" | "42501" => Self::PermissionDenied,
            "42601" => Self::SyntaxError,
            "3D000" | "57P03" => Self::ConnectionFailed,
            code if code.starts_with("08") => Self::ConnectionFailed,
            _ => Self::Failed,
        }
    }
}

impl Serialize for Issue {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut issue = serializer.serialize_struct("Issue", 1)?;
        issue.serialize_field("code", self.code())?;
        issue.end()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sqlstates_map_as_in_go() {
        for (code, message, issue) in [
            ("57014", "canceling statement due to statement timeout", Issue::Timeout),
            ("57014", "canceling statement due to user request", Issue::Failed),
            ("28P01", "", Issue::AuthenticationFailed),
            ("28000", "", Issue::PermissionDenied),
            ("42501", "", Issue::PermissionDenied),
            ("42601", "", Issue::SyntaxError),
            ("3D000", "", Issue::ConnectionFailed),
            ("57P03", "", Issue::ConnectionFailed),
            ("08006", "", Issue::ConnectionFailed),
            ("42P01", "", Issue::Failed),
        ] {
            assert_eq!(Issue::from_sqlstate(code, message), issue, "{code} {message}");
        }
    }
}
