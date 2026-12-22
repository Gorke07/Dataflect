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
    /// The server is not the engine the profile names: a CockroachDB server reached through a PostgreSQL profile,
    /// or the reverse. Checked at login, before any statement runs.
    EngineMismatch,
    /// A CockroachDB server outside the release range the driver was verified against.
    UnsupportedServerVersion,
    /// CockroachDB aborted the transaction so that it can be retried (SQLSTATE 40001, `restart transaction`), as its
    /// serializable transactions do under contention. Nothing is retried here: the user runs the request again.
    TransactionRetry,
    /// The endpoint of a ClickHouse profile did not answer as ClickHouse's HTTPS interface: another server, or not HTTP
    /// at all.
    NotClickHouse,
    /// A ClickHouse server outside the release line the driver was verified against (25.8 LTS).
    UnsupportedClickHouseVersion,
    /// The file of a DuckDB connection is missing, not a regular file, a symbolic link or reached through one, or
    /// its path is not the absolute, canonical path the app sends.
    FileUnavailable,
    /// The file is not a DuckDB database (another kind of file, or a damaged one).
    NotDuckDb,
    /// A DuckDB file in a storage version the bundled DuckDB cannot read, or an encrypted one.
    UnsupportedDuckDbStorage,
    /// Another process holds the DuckDB file open for writing, so a read-only open cannot take its shared lock.
    DuckDbFileLocked,
    /// The endpoint of a Redis profile did not answer in RESP: another server, or not Redis at all.
    NotRedis,
    /// A Redis server the driver was not built for: a release before 7.2 or after 8.x (Valkey 8.x is accepted), or a
    /// cluster node or sentinel rather than a standalone server.
    UnsupportedRedisServer,
    /// A Redis console command that is not on the driver's read-only allowlist, or that the server itself does not
    /// flag read-only.
    RedisCommandRefused,
    /// The endpoint of a MongoDB profile answered the protocol but is not MongoDB's own server: FerretDB or another
    /// server that imitates it, or one whose build does not name a MongoDB release.
    NotMongoDb,
    /// A MongoDB server the driver was not built for: a release other than 7.0 or 8.x, or a router (mongos) or arbiter
    /// rather than a data-bearing server.
    UnsupportedMongoDbServer,
    /// A MongoDB console command, stage or operator outside the driver's read-only allowlist.
    MongoDbCommandRefused,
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
            Self::EngineMismatch => "engine_mismatch",
            Self::UnsupportedServerVersion => "unsupported_server_version",
            Self::TransactionRetry => "transaction_retry",
            Self::NotClickHouse => "not_clickhouse",
            Self::UnsupportedClickHouseVersion => "unsupported_clickhouse_version",
            Self::FileUnavailable => "file_unavailable",
            Self::NotDuckDb => "not_duckdb",
            Self::UnsupportedDuckDbStorage => "unsupported_duckdb_storage",
            Self::DuckDbFileLocked => "duckdb_file_locked",
            Self::NotRedis => "not_redis",
            Self::UnsupportedRedisServer => "unsupported_redis_server",
            Self::RedisCommandRefused => "redis_command_refused",
            Self::NotMongoDb => "not_mongodb",
            Self::UnsupportedMongoDbServer => "unsupported_mongodb_server",
            Self::MongoDbCommandRefused => "mongodb_command_refused",
            Self::Ssh(crate::ssh::SshIssue::TlsRequired) => "tls_failed",
            Self::Ssh(_) => "connection_failed",
        }
    }

    /// The issue for a PostgreSQL SQLSTATE, as the Go driver maps pgconn errors.
    pub fn from_sqlstate(code: &str, message: &str) -> Self {
        match code {
            // SQLSTATE 57014 is also used by pg_cancel_backend and CancelRequest.
            "57014" if message == "canceling statement due to statement timeout" => Self::Timeout,
            // CockroachDB words its statement timeout differently; PostgreSQL never sends this text.
            "57014" if message == "query execution canceled due to statement timeout" => Self::Timeout,
            // CockroachDB's retry errors all start so; PostgreSQL's serialization failures read otherwise and keep
            // the Go driver's mapping.
            "40001" if message.starts_with("restart transaction:") => Self::TransactionRetry,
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
            ("57014", "query execution canceled due to statement timeout", Issue::Timeout),
            ("57014", "query execution canceled", Issue::Failed),
            (
                "40001",
                "restart transaction: TransactionRetryWithProtoRefreshError: injected by `inject_retry_errors_enabled` session variable",
                Issue::TransactionRetry,
            ),
            ("40001", "could not serialize access due to concurrent update", Issue::Failed),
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
