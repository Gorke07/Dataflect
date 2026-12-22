//! Run remote database operations in the trusted companion driver.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use database::{Cell, Preview, QueryCancellation, SqlParameter};
use futures::channel::oneshot;
use serde::{Deserialize, Serialize, Serializer, de::DeserializeOwned, ser::SerializeStruct};

use super::client_identity;
use super::policy::{DENIED_MESSAGE, SUPPLEMENTAL_ENV};
use super::{Endpoint, Engine};
use crate::database_sql_completion::PostgresCompletionRelation;

#[path = "workbench_database_postgres_driver_protocol.rs"]
mod protocol;
#[path = "workbench_database_postgres_driver_ssh_master.rs"]
pub(super) mod ssh_master;
use protocol::NATIVE_PROTOCOL_ARG;
pub(super) use protocol::check_compatibility;

#[path = "workbench_database_postgres_driver_sqlserver.rs"]
pub(super) mod sql_server;

#[path = "workbench_database_postgres_driver_cockroach.rs"]
pub(super) mod cockroach;

#[path = "workbench_database_postgres_driver_clickhouse.rs"]
pub(super) mod clickhouse;

#[path = "workbench_database_postgres_driver_duckdb.rs"]
pub(super) mod duckdb;
#[path = "workbench_database_postgres_driver_mongodb.rs"]
pub(super) mod mongodb;
#[path = "workbench_database_postgres_driver_redis.rs"]
pub(super) mod redis;
use sql_server::valid_sql_server_identifier;

#[path = "workbench_database_postgres_driver_recovery_cancel.rs"]
mod recovery_cancel;

#[path = "workbench_database_postgres_driver_edits.rs"]
mod edits;
pub(super) use edits::UpdateDraft as EditDraft;
pub(super) use edits::{ApplyError, ReviewedUpdate, UpdateDraft, WriteEnvironment, apply_update, check_row_edits, plan_update};

#[path = "workbench_database_postgres_driver_structure.rs"]
mod structure;
pub(super) use structure::{ClickHouseDetails, MongoDetails, RedisDetails, RelationStructure, StructureText, Timescale, structure};

#[path = "workbench_database_postgres_driver_schema.rs"]
pub(super) mod schema;
pub(super) use schema::{SchemaSnapshot, schema_names, schema_snapshot, supports_schema_snapshot};
#[path = "workbench_database_postgres_driver_relationships.rs"]
mod relationships;
pub(super) use relationships::relationships;

#[path = "workbench_database_postgres_driver_export.rs"]
mod export;
pub(super) use export::{ExportSource, backup_server, export};
#[path = "workbench_database_postgres_driver_import.rs"]
mod import;
pub(super) use import::{
    CaptureError, ImportApplyError, ImportConnection, ImportError, ImportInspection, ImportIssue, ImportIssueCode, ImportMapping, ImportReview, SourceFile,
    apply_import, inspect_import, preview_import,
};
#[path = "workbench_database_postgres_driver_data.rs"]
pub(super) mod data;
pub(super) use data::{
    DataSnapshot, DataSnapshotError, DataSnapshotIssue, DataTransferEndpoint, DataTransferError, DataTransferIssue, DataTransferPlan, DataTransferReview,
    DisplayValue, IndexedTransferRow, MAX_DATA_TRANSFER_ROWS, apply_data_transfer, data_snapshot, review_data_transfer,
};
#[path = "workbench_database_postgres_driver_data_key.rs"]
mod data_key;
pub(super) use data_key::KeyPart;
#[path = "workbench_database_postgres_driver_data_scan.rs"]
mod data_scan;
pub(super) use data_scan::{DataScanCursor, DataScanError, DataScanIssue, DataScanPage, DataScanRow, MAX_DATA_SCAN_ROWS, data_probe, data_scan};
#[path = "workbench_database_postgres_driver_sql_write.rs"]
mod sql_write;
pub(super) use sql_write::{
    ReviewedSqlWrite, SqlWriteAction, SqlWriteApplyError, SqlWriteError, SqlWriteIssue, SqlWriteReviewOutcome, apply_sql_write, review_sql_write,
};
#[path = "workbench_database_postgres_driver_sql_script.rs"]
mod sql_script;
pub(super) use sql_script::{ScriptError, ScriptIssueCode, ScriptOutcome, SqlScript, query_script};

#[path = "workbench_database_postgres_driver_migration.rs"]
mod migration;
pub(super) use migration::{
    MigrationApplyError, MigrationEndpoint, MigrationIssue, MigrationReviewError, MigrationStep, ReviewedMigration, apply_migration, review_migration,
};

#[path = "workbench_database_postgres_driver_recovery_tools.rs"]
mod recovery_tools;
pub(super) use recovery_tools::{RecoveryTools, check_recovery_tools};

const PROBE_RESPONSE_BYTES: u64 = 4096;
const CATALOG_RESPONSE_BYTES: u64 = 1024 * 1024;
const GRID_RESPONSE_BYTES: u64 = 3 * 1024 * 1024;
const MAX_SQL_BYTES: usize = 128 * 1024;
const MAX_CA_BYTES: usize = 32 * 1024;
const RELATION_LIMIT: usize = 1000;
const COMPLETION_COLUMN_LIMIT: usize = 4096;
const COMPLETION_IDENTIFIER_BYTES: usize = 256 * 1024;
const PAGE_ROWS: usize = 50;
const QUERY_ROWS: usize = 200;
const VISIBLE_COLUMNS: usize = 32;
const PROBE_TIMEOUT: Duration = Duration::from_secs(14);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RemoteRelation {
    pub(super) schema: String,
    pub(super) name: String,
    pub(super) kind: String,
}

pub(super) struct RemoteCatalog {
    pub(super) relations: Vec<RemoteRelation>,
    pub(super) more: bool,
    /// Listed relations TimescaleDB manages, which the object tree marks.
    pub(super) timescale: Vec<TimescaleObject>,
}

impl RemoteCatalog {
    /// What the object tree calls `relation`: a hypertable or continuous aggregate by that name, else its kind.
    pub(super) fn kind_label(&self, relation: &RemoteRelation) -> &'static str {
        match self.timescale.iter().find(|object| object.schema == relation.schema && object.name == relation.name).map(|object| object.role.as_str()) {
            Some("hypertable") => crate::i18n::t("Hypertable"),
            Some(_) => crate::i18n::t("Continuous aggregate"),
            None => match relation.kind.as_str() {
                "view" => crate::i18n::t("View"),
                "materialized view" => crate::i18n::t("Materialized view"),
                "foreign table" => crate::i18n::t("Foreign table"),
                "dictionary" => crate::i18n::t("Dictionary"),
                kind if redis::KINDS.contains(&kind) => redis_kind_label(kind),
                // MongoDB's kinds; "view" is shared with the relational engines above.
                "collection" => crate::i18n::t("Collection"),
                "time series" => crate::i18n::t("Time series collection"),
                _ => crate::i18n::t("Table"),
            },
        }
    }
}

/// What the interface calls a Redis key of `kind` (`redis::KINDS`).
pub(in crate::workbench::database_glue) fn redis_kind_label(kind: &str) -> &'static str {
    use crate::i18n::t;
    match kind {
        "string" => t("String"),
        "hash" => t("Hash"),
        "list" => t("List"),
        "set" => t("Set"),
        "sorted set" => t("Sorted set"),
        "stream" => t("Stream"),
        _ => t("JSON document"),
    }
}

/// A listed relation TimescaleDB manages, as the driver names it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TimescaleObject {
    schema: String,
    name: String,
    role: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SqlCatalog {
    pub(super) tables: Vec<PostgresCompletionRelation>,
    pub(super) truncated: bool,
    /// The PostgreSQL database has TimescaleDB, whose functions the editor then offers.
    #[serde(default)]
    pub(super) timescale: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ProbeError {
    Unavailable,
    IncompatibleDriver,
    Cancelled,
    TimedOut,
    Rejected,
    InvalidResponse,
    DriverFailed,
    OutputFailed,
    ExportTimeZoneRequired,
    BackupToolsUnavailable,
    PostgresBackupCertificateRequired,
    BackupTooLarge,
    BackupUnsupported,
    BackupSetupFailed,
    BackupVerificationFailed,
    PolicyDenied,
    ReadIssue(ReadIssue),
    Ssh(SshIssue),
    /// A hop's SSH host key is unknown or changed (`ssh_issue` with a `host_key`).
    SshHostKey(super::ssh_host_keys::HostKeyIssue),
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum ReadIssue {
    AuthenticationFailed,
    PermissionDenied,
    TlsFailed,
    ConnectionFailed,
    SyntaxError,
    Cancelled,
    Timeout,
    Failed,
    /// The server is not the engine the connection names: CockroachDB reached as PostgreSQL, or the reverse.
    EngineMismatch,
    /// A CockroachDB release outside the range the companion was verified against.
    UnsupportedServerVersion,
    /// CockroachDB aborted the read so it could be retried, as its serializable transactions do under contention.
    TransactionRetry,
    /// The endpoint of a ClickHouse connection did not answer as ClickHouse's HTTPS interface.
    #[serde(rename = "not_clickhouse")]
    NotClickHouse,
    /// A ClickHouse release outside the line the companion was verified against.
    #[serde(rename = "unsupported_clickhouse_version")]
    UnsupportedClickHouseVersion,
    /// The chosen file is not a DuckDB database, or it is damaged.
    #[serde(rename = "not_duckdb")]
    NotDuckDb,
    /// The DuckDB file uses a storage format the companion's DuckDB cannot read, or it is encrypted.
    #[serde(rename = "unsupported_duckdb_storage")]
    UnsupportedDuckDbStorage,
    /// Another process holds the DuckDB file open for writing, so it cannot be opened read-only.
    #[serde(rename = "duckdb_file_locked")]
    DuckDbFileLocked,
    /// The DuckDB file is missing or is not a regular file. The app also reports this when the chosen path fails its
    /// own checks, before the companion starts.
    #[serde(rename = "file_unavailable")]
    FileUnavailable,
    /// DuckDB refused a statement: the companion opens the file read-only, with access to other files, URLs and
    /// extensions turned off, so DuckDB's `permission_denied` is never about a database account. The companion sends
    /// the shared code; `run_reporting` names it for DuckDB, so it never arrives on the wire.
    #[serde(skip_deserializing)]
    DuckDbRefused,
    /// The endpoint of a Redis connection did not answer in Redis's protocol.
    #[serde(rename = "not_redis")]
    NotRedis,
    /// A Redis server outside the releases the companion reads (Redis 7.2 to 8.x, Valkey 8.x), or not a standalone
    /// server: a cluster node or a sentinel.
    #[serde(rename = "unsupported_redis_server")]
    UnsupportedRedisServer,
    /// A console command that is not on the companion's read-only allowlist, or that the server does not flag
    /// read-only.
    #[serde(rename = "redis_command_refused")]
    RedisCommandRefused,
    /// The companion could not read the console line as one command: an unclosed quote, a line break, or the server's
    /// syntax or argument count error. The companion sends the shared `syntax_error`; `run_reporting` names it for
    /// Redis, so it never arrives on the wire.
    #[serde(skip_deserializing)]
    RedisCommandSyntax,
    /// The endpoint of a MongoDB connection answered the protocol but is not MongoDB's own server (FerretDB or another
    /// imitation).
    #[serde(rename = "not_mongodb")]
    NotMongoDb,
    /// A MongoDB server outside the releases the companion reads (7.0 and 8.x), or a router (mongos) or arbiter.
    #[serde(rename = "unsupported_mongodb_server")]
    UnsupportedMongoDbServer,
    /// A console command, stage or operator outside the companion's read-only allowlist.
    #[serde(rename = "mongodb_command_refused")]
    MongoDbCommandRefused,
    /// The companion could not read the console text or filter as MongoDB's, or the server could not parse it. The
    /// companion sends the shared `syntax_error`; `run_reporting` names it for MongoDB, so it never arrives on the wire.
    #[serde(skip_deserializing)]
    MongoDbSyntax,
}

impl ReadIssue {
    fn into_probe_error(self) -> ProbeError {
        match self {
            Self::Cancelled => ProbeError::Cancelled,
            Self::Timeout => ProbeError::TimedOut,
            issue => ProbeError::ReadIssue(issue),
        }
    }

    pub(super) fn label(self) -> &'static str {
        use crate::i18n::t;
        match self {
            Self::AuthenticationFailed => t("The database rejected the credentials. Check the username and password."),
            Self::PermissionDenied => t("The database account does not have permission to run this statement."),
            Self::TlsFailed => t("Could not establish verified database TLS. Check the server name and trusted CA."),
            Self::ConnectionFailed => t("Could not reach the database server. Check the address and network connection."),
            Self::SyntaxError => t("The server reported a SQL syntax error. Review the statement."),
            Self::Cancelled => t("Database operation cancelled."),
            Self::Timeout => t("Database operation timed out."),
            Self::Failed => t("The database could not complete the request."),
            Self::EngineMismatch => t(
                "The server is a different database engine than this connection names. Choose CockroachDB for a CockroachDB server and PostgreSQL for a PostgreSQL server.",
            ),
            Self::UnsupportedServerVersion => t("This CockroachDB release is not supported. Connect to CockroachDB v25."),
            Self::TransactionRetry => t("CockroachDB asked to retry the transaction because of contention. Nothing was changed. Run it again."),
            Self::NotClickHouse => t("The server did not answer as ClickHouse. Check the host and port of the ClickHouse HTTPS interface, usually 8443."),
            Self::UnsupportedClickHouseVersion => t("This ClickHouse release is not supported. Connect to ClickHouse 25.8."),
            Self::NotDuckDb => t("The file is not a DuckDB database, or it is damaged."),
            Self::UnsupportedDuckDbStorage => t(
                "This DuckDB file was written in a storage format this version cannot read, or it is encrypted. Open it with a matching DuckDB release and export it, or choose another file.",
            ),
            Self::DuckDbFileLocked => t("Another program has this DuckDB file open for writing. Close it there and try again."),
            Self::FileUnavailable => t("The DuckDB file cannot be opened. Choose an existing regular file, not a link or a folder."),
            Self::DuckDbRefused => t("DuckDB refused this. The file is opened read-only, without access to other files, URLs or extensions."),
            Self::NotRedis => t("The server did not answer as Redis. Check the host and the TLS port of the Redis server."),
            Self::UnsupportedRedisServer => t(
                "This Redis server is not supported. Connect to a standalone Redis 7.2 or later, Redis 8, or Valkey 8 server, not a cluster node or sentinel.",
            ),
            Self::RedisCommandRefused => t(
                "Dataflect runs only Redis commands that read, and only when the server also marks them read-only. Writes, scripts, transactions and administration commands are not run.",
            ),
            Self::RedisCommandSyntax => t("Enter one Redis command with its arguments. Quote arguments with spaces, and close every quote."),
            Self::NotMongoDb => t("The server did not answer as MongoDB. Dataflect reads MongoDB's own server, not FerretDB or other compatible servers."),
            Self::UnsupportedMongoDbServer => t(
                "This MongoDB server is not supported. Connect to MongoDB 7.0 or 8 directly, not through mongos or to an arbiter. Amazon DocumentDB and Azure Cosmos DB are not supported.",
            ),
            Self::MongoDbCommandRefused => t(
                "Dataflect runs only MongoDB reads: find, aggregate without $out or $merge, counts, distinct values, indexes and statistics. Writes, JavaScript ($where, $function) and administration commands are not run.",
            ),
            Self::MongoDbSyntax => t(
                "Enter one command such as db.users.find({\"age\": {\"$gte\": 30}}), or a JSON command document. Arguments are Extended JSON with quoted keys, not JavaScript.",
            ),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum SshIssue {
    InvalidAlias,
    TlsRequired,
    ClientUnavailable,
    ConnectionFailed,
    /// A password hop's server did not accept the password (jump hosts from 0, the bastion last).
    AuthRejected {
        hop: u8,
    },
    /// A hop's server asked a question no answer was sent for, such as a one-time code.
    InteractiveRequired {
        hop: u8,
    },
    /// The SSH master that answered the server's questions for this connection is gone: the run did not connect
    /// (stage 2 of the SSH password design). Signing in again starts it anew.
    MasterUnavailable,
}

impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unavailable => "The database driver is unavailable. Reinstall the complete Dataflect package.",
            Self::IncompatibleDriver => "The database driver is incompatible. Update or reinstall the complete Dataflect package.",
            Self::Cancelled => "Connection test cancelled.",
            Self::TimedOut => "The database driver operation timed out.",
            Self::Rejected => "The database could not complete the requested operation.",
            Self::InvalidResponse => "The database driver returned an invalid response.",
            Self::DriverFailed => "The database driver could not complete the requested operation.",
            Self::OutputFailed => "The export data could not be written.",
            Self::ExportTimeZoneRequired => "Use a fixed session time zone, such as +00:00, to export MySQL or MariaDB TIMESTAMP columns.",
            Self::BackupToolsUnavailable => "Install the database client tools to create a backup.",
            Self::PostgresBackupCertificateRequired => "Add a CA certificate to use PostgreSQL backup and restore on Windows.",
            Self::BackupTooLarge => "The backup exceeds the supported size or verification limits.",
            Self::BackupSetupFailed => "Could not prepare the backup connection.",
            Self::BackupVerificationFailed => "The backup did not pass database verification.",
            Self::BackupUnsupported => "This database has objects outside the supported backup scope.",
            Self::PolicyDenied => DENIED_MESSAGE,
            Self::ReadIssue(issue) => issue.label(),
            Self::Ssh(SshIssue::InvalidAlias) => "The SSH bastion alias is invalid.",
            Self::Ssh(SshIssue::TlsRequired) => "SSH bastions require verified database TLS.",
            Self::Ssh(SshIssue::ClientUnavailable) => "The OpenSSH client is unavailable.",
            Self::Ssh(SshIssue::ConnectionFailed) => "Could not connect through the SSH bastion. Check the alias, authentication and trusted host key.",
            Self::Ssh(SshIssue::AuthRejected { .. }) => "The SSH server did not accept the password.",
            Self::Ssh(SshIssue::InteractiveRequired { .. }) => "The SSH server asked for more than a password.",
            Self::Ssh(SshIssue::MasterUnavailable) => "The SSH connection that answered the server's questions is closed.",
            Self::SshHostKey(super::ssh_host_keys::HostKeyIssue::Unknown(_)) => "An SSH host key is not trusted yet.",
            Self::SshHostKey(super::ssh_host_keys::HostKeyIssue::Changed(_)) => "An SSH host key differs from the one on file.",
        })
    }
}

impl std::error::Error for ProbeError {}

pub(super) fn available() -> bool {
    driver_path().is_ok()
}

pub(super) fn verify(endpoint: Endpoint, password: String, ca: Option<&str>, cancellation: &QueryCancellation) -> Result<(), ProbeError> {
    verify_request(Request::new("verify-profile", &endpoint, &password, ca, None), cancellation)
}

pub(super) fn verify_client_identity(
    endpoint: Endpoint,
    password: String,
    ca: Option<&str>,
    cert: &str,
    key: &str,
    cancellation: &QueryCancellation,
) -> Result<(), ProbeError> {
    let request = Request::client_identity_verification(&endpoint, &password, ca, cert, key)?;
    verify_request(request, cancellation)
}

fn verify_request(request: Request<'_>, cancellation: &QueryCancellation) -> Result<(), ProbeError> {
    let reply: Verification = run(request, cancellation, PROBE_RESPONSE_BYTES)?;
    if reply.profile_verified { Ok(()) } else { Err(ProbeError::InvalidResponse) }
}

pub(super) fn objects(endpoint: Endpoint, password: String, ca: Option<&str>, cancellation: &QueryCancellation) -> Result<RemoteCatalog, ProbeError> {
    let reply: CatalogReply = run(Request::new("objects", &endpoint, &password, ca, None), cancellation, CATALOG_RESPONSE_BYTES)?;
    reply.into_catalog(endpoint.engine)
}

pub(super) fn search_objects(
    endpoint: &Endpoint,
    password: &str,
    ca: Option<&str>,
    query: &str,
    cancellation: &QueryCancellation,
) -> Result<RemoteCatalog, ProbeError> {
    if query.is_empty() || query.len() > 1024 || query.contains('\0') {
        return Err(ProbeError::Rejected);
    }
    let mut req = Request::new("search-objects", endpoint, password, ca, None);
    req.object_search = Some(ObjectSearch { query });
    let response: CatalogReply = run(req, cancellation, CATALOG_RESPONSE_BYTES)?;
    response.with_limit(endpoint.engine, 100)
}

pub(super) fn lookup_object(
    endpoint: &Endpoint,
    password: &str,
    ca: Option<&str>,
    schema: String,
    name: String,
    cancellation: &QueryCancellation,
) -> Result<Option<RemoteRelation>, ProbeError> {
    if !valid_identifier_for_engine(endpoint.engine, &schema)
        || !valid_identifier_for_engine(endpoint.engine, &name)
        || endpoint.engine == Engine::Redis && !(redis::valid_database(&schema) && redis::valid_key_name(&name))
        || endpoint.engine == Engine::MongoDb && !(mongodb::valid_database(&schema) && mongodb::valid_collection(&name))
    {
        return Err(ProbeError::Rejected);
    }
    let key = RemoteRelation { schema, name, kind: String::new() };
    let reply: CatalogReply = run(Request::new("lookup-object", endpoint, password, ca, Some(&key)), cancellation, PROBE_RESPONSE_BYTES)?;
    let mut result = reply.into_catalog(endpoint.engine)?;
    if result.more || result.relations.len() > 1 || result.relations.first().is_some_and(|r| r.schema != key.schema || r.name != key.name) {
        return Err(ProbeError::InvalidResponse);
    }
    Ok(result.relations.pop())
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(super) enum SqlDiagnosisKind {
    Valid,
    Syntax,
    UnknownTable,
    UnknownColumn,
    IndeterminateParameter,
    Unsupported,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct SqlDiagnosis {
    pub(super) kind: SqlDiagnosisKind,
    /// UTF-8 byte offset in the submitted statement, including the end of input.
    pub(super) position: Option<usize>,
}

pub(super) fn diagnose_postgres_sql(
    endpoint: &Endpoint,
    password: &str,
    ca: Option<&str>,
    sql: &str,
    cancellation: &QueryCancellation,
) -> Result<SqlDiagnosis, ProbeError> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Receipt {
        sql_diagnosis: SqlDiagnosis,
    }

    if endpoint.engine != Engine::Postgres || sql.trim().is_empty() || sql.len() > MAX_SQL_BYTES || sql.contains('\0') {
        return Err(ProbeError::Rejected);
    }
    let mut request = Request::new("diagnose-query", endpoint, password, ca, None);
    request.sql = Some(sql);
    let Receipt { sql_diagnosis } = run(request, cancellation, PROBE_RESPONSE_BYTES)?;
    if sql_diagnosis
        .position
        .is_some_and(|offset| !sql.is_char_boundary(offset) || matches!(sql_diagnosis.kind, SqlDiagnosisKind::Valid | SqlDiagnosisKind::Unsupported))
    {
        return Err(ProbeError::InvalidResponse);
    }
    Ok(sql_diagnosis)
}

pub(super) fn session_activity(endpoint: &Endpoint, password: &str, ca: Option<&str>, cancellation: &QueryCancellation) -> Result<Preview, ProbeError> {
    let (operation, columns): (_, &[&str]) = match endpoint.engine {
        Engine::Postgres => ("native-postgres-session-activity", &["Session ID", "State", "State age (s)", "Wait / stage", "Blocking sessions"]),
        Engine::Mysql => ("session-activity", &["Session ID", "State", "State age (s)", "Wait / stage"]),
        // CockroachDB, ClickHouse, DuckDB and Redis session activity is not offered: their companion paths refuse it.
        Engine::SqlServer | Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => return Err(ProbeError::Rejected),
    };
    let reply: GridReply = run(Request::new(operation, endpoint, password, ca, None), cancellation, GRID_RESPONSE_BYTES)?;
    if reply.grid.columns != columns || reply.grid.hidden_columns != 0 {
        return Err(ProbeError::InvalidResponse);
    }
    reply.grid.into_preview(100, false)
}

#[cfg(test)]
pub(super) fn open_object(
    endpoint: Endpoint,
    password: String,
    ca: Option<&str>,
    relation: &RemoteRelation,
    cancellation: &QueryCancellation,
) -> Result<Preview, ProbeError> {
    browse_object(endpoint, password, ca, relation, &BrowseRequest::default(), cancellation)
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(super) struct BrowseRequest {
    pub(super) filters: Vec<BrowseFilter>,
    pub(super) sorts: Vec<BrowseSort>,
    pub(super) page: usize,
    pub(super) search: Option<String>,
    /// For a PostgreSQL hypertable read newest first: `cursors[n]` is where page `n + 1` starts, as the reply for
    /// page `n` gave it. Only the cursor of the page asked for is sent, so a request reset to page 0 sends none.
    pub(super) cursors: Vec<Option<TimeCursor>>,
    /// What the reply for this request said about the newest-first order: the time column and the next cursor.
    pub(super) time_order: Option<TimeOrder>,
}

impl BrowseRequest {
    fn has_rules(&self) -> bool {
        self.search.is_some() || !self.filters.is_empty() || !self.sorts.is_empty()
    }

    /// The cursor the driver continues from for this page.
    fn after(&self) -> Option<&TimeCursor> {
        self.page.checked_sub(1).and_then(|index| self.cursors.get(index)).and_then(Option::as_ref)
    }

    /// The request for the page after this one, starting at the cursor this page's reply gave, if any.
    pub(super) fn next_page(&self) -> Self {
        let mut next = self.clone();
        next.cursors.truncate(self.page);
        next.cursors.resize(self.page, None);
        next.cursors.push(self.time_order.as_ref().and_then(|order| order.next.clone()));
        next.page += 1;
        next.time_order = None;
        next
    }

    /// The request for the page before this one, which starts at the cursor kept for it.
    pub(super) fn previous_page(&self) -> Self {
        Self { page: self.page.saturating_sub(1), time_order: None, ..self.clone() }
    }

    /// The column read newest first when no sort is set.
    pub(super) fn time_column(&self) -> Option<&str> {
        self.time_order.as_ref().filter(|_| self.sorts.is_empty()).map(|order| order.column.as_str())
    }
}

impl Serialize for BrowseRequest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let after = self.after();
        let mut fields = serializer.serialize_struct("BrowseRequest", 3 + usize::from(self.search.is_some()) + usize::from(after.is_some()))?;
        fields.serialize_field("filters", &self.filters)?;
        fields.serialize_field("sorts", &self.sorts)?;
        fields.serialize_field("page", &self.page)?;
        if let Some(search) = &self.search {
            fields.serialize_field("search", search)?;
        }
        if let Some(after) = after {
            fields.serialize_field("after", after)?;
        }
        fields.end()
    }
}

/// Where the next page of a hypertable read newest first starts, as the driver gave it. The app keeps it as is.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TimeCursor {
    time: String,
    skip: u64,
}

/// A hypertable opened without sorts is read newest first by this column.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub(super) struct TimeOrder {
    pub(super) column: String,
    #[serde(default)]
    next: Option<TimeCursor>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(super) struct BrowseFilter {
    pub(super) column: String,
    pub(super) value: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(super) struct BrowseSort {
    pub(super) column: String,
    pub(super) descending: bool,
}

pub(super) fn browse_object(
    endpoint: Endpoint,
    password: String,
    ca: Option<&str>,
    relation: &RemoteRelation,
    browse: &BrowseRequest,
    cancellation: &QueryCancellation,
) -> Result<Preview, ProbeError> {
    browse_object_ordered(endpoint, password, ca, relation, browse, cancellation).map(|(preview, _)| preview)
}

/// [`browse_object`] with what the driver said about reading a hypertable newest first.
pub(super) fn browse_object_ordered(
    endpoint: Endpoint,
    password: String,
    ca: Option<&str>,
    relation: &RemoteRelation,
    browse: &BrowseRequest,
    cancellation: &QueryCancellation,
) -> Result<(Preview, Option<TimeOrder>), ProbeError> {
    if !valid_relation(endpoint.engine, relation) {
        return Err(ProbeError::InvalidResponse);
    }
    let engine = endpoint.engine;
    let mut request = Request::new("open-object", &endpoint, &password, ca, Some(relation));
    request.browse = (browse.has_rules() || browse.page != 0).then_some(browse);
    let reply: GridReply = run(request, cancellation, GRID_RESPONSE_BYTES)?;
    let preview = reply.grid.into_preview(PAGE_ROWS, false)?;
    let time_order = checked_time_order(engine, browse, &preview, reply.time_order)?;
    Ok((preview, time_order))
}

/// Only PostgreSQL reads a hypertable newest first, and MongoDB a collection by ascending `_id`; only without sorts,
/// and a cursor only comes with more rows. The time column may be past the columns the grid shows; its header then has
/// no arrow.
fn checked_time_order(engine: Engine, browse: &BrowseRequest, preview: &Preview, order: Option<TimeOrder>) -> Result<Option<TimeOrder>, ProbeError> {
    match order {
        Some(order)
            if !(engine == Engine::Postgres || engine == Engine::MongoDb && order.column == "_id")
                || !browse.sorts.is_empty()
                || order.next.is_some() && !preview.more_rows =>
        {
            Err(ProbeError::InvalidResponse)
        }
        order => Ok(order),
    }
}

#[cfg(test)]
pub(super) fn query(endpoint: Endpoint, password: String, ca: Option<&str>, sql: &str, cancellation: &QueryCancellation) -> Result<Preview, ProbeError> {
    let input = SqlRead { sql, range: None, explain: false, values: None };
    match sql_preview(endpoint, password, ca, input, cancellation)? {
        SqlOutcome::Preview(preview) => Ok(preview),
        SqlOutcome::Parameters(_) => Err(ProbeError::Rejected),
    }
}

pub(super) struct SqlRead<'a> {
    pub sql: &'a str,
    pub range: Option<std::ops::Range<usize>>,
    pub explain: bool,
    pub values: Option<&'a BTreeMap<String, SqlParameter>>,
}

#[derive(Debug, PartialEq)]
pub(super) enum SqlOutcome {
    Preview(Preview),
    Parameters(Vec<String>),
}

#[derive(Serialize)]
#[serde(tag = "kind", content = "text", rename_all = "snake_case")]
enum Parameter<'a> {
    Text(&'a str),
    Integer(String),
    Real(String),
    Boolean(&'static str),
    Null,
}

fn wire_parameters(values: &BTreeMap<String, SqlParameter>) -> Result<BTreeMap<&str, Parameter<'_>>, ProbeError> {
    values
        .iter()
        .map(|(name, value)| {
            let value = match value {
                SqlParameter::Text(text) => Parameter::Text(text),
                SqlParameter::Integer(value) => Parameter::Integer(value.to_string()),
                SqlParameter::Real(value) if value.is_finite() => Parameter::Real(format!("{value:e}")),
                SqlParameter::Real(_) => return Err(ProbeError::Rejected),
                SqlParameter::Boolean(value) => Parameter::Boolean(if *value { "true" } else { "false" }),
                SqlParameter::Null => Parameter::Null,
            };
            Ok((name.as_str(), value))
        })
        .collect()
}

pub(super) fn sql_preview(
    endpoint: Endpoint,
    password: String,
    ca: Option<&str>,
    input: SqlRead<'_>,
    cancellation: &QueryCancellation,
) -> Result<SqlOutcome, ProbeError> {
    if cancellation.is_cancelled() {
        return Err(ProbeError::Cancelled);
    }
    let sql = input.sql;
    if sql.len() > MAX_SQL_BYTES || sql.trim().is_empty() || sql.contains('\0') {
        return Err(ProbeError::Rejected);
    }
    let span = if let Some(range) = input.range {
        if input.explain || sql.get(range.clone()).is_none_or(|statement| statement.trim().is_empty()) {
            return Err(ProbeError::Rejected);
        }
        Some(SqlSpan { start: range.start, end: range.end })
    } else {
        None
    };
    let operation = if input.explain { "explain" } else { "query" };
    let mut request = Request::new(operation, &endpoint, &password, ca, None);
    request.sql = Some(sql);
    request.sql_cursor = span.map(|span| span.start);
    request.sql_span = span;
    request.parameters = input.values.map(wire_parameters).transpose()?;
    let reply: SqlPreviewReply = run(request, cancellation, GRID_RESPONSE_BYTES)?;
    if reply.sql_span != span {
        return Err(ProbeError::InvalidResponse);
    }
    let outcome = reply.into_outcome(input.explain, input.values.is_some())?;
    if input.explain
        && endpoint.engine == Engine::SqlServer
        && let SqlOutcome::Preview(preview) = &outcome
        && super::sqlserver_plan::Plan::parse(preview).is_none()
    {
        return Err(ProbeError::InvalidResponse);
    }
    Ok(outcome)
}

pub(super) fn sql_catalog(
    endpoint: Endpoint,
    password: String,
    ca: Option<&str>,
    priority: Option<&RemoteRelation>,
    cancellation: &QueryCancellation,
) -> Result<SqlCatalog, ProbeError> {
    if priority.is_some_and(|relation| !valid_relation(endpoint.engine, relation)) {
        return Err(ProbeError::InvalidResponse);
    }
    let reply: SqlCatalogReply = run(Request::new("sql-catalog", &endpoint, &password, ca, priority), cancellation, GRID_RESPONSE_BYTES)?;
    reply.sql_catalog.validate(endpoint.engine)
}

fn driver_path() -> Result<PathBuf, ProbeError> {
    let executable = std::env::current_exe().and_then(|path| path.canonicalize()).map_err(|_| ProbeError::Unavailable)?;
    let path = executable.with_file_name(format!("dataflect-database-driver{}", std::env::consts::EXE_SUFFIX));
    let metadata = path.symlink_metadata().map_err(|_| ProbeError::Unavailable)?;
    if !metadata.is_file() {
        return Err(ProbeError::Unavailable);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err(ProbeError::Unavailable);
        }
    }
    Ok(path)
}

fn run<T: DeserializeOwned>(request: Request<'_>, cancellation: &QueryCancellation, response_bytes: u64) -> Result<T, ProbeError> {
    run_reporting(request, cancellation, response_bytes, None)
}

fn run_reporting<T: DeserializeOwned>(
    request: Request<'_>,
    cancellation: &QueryCancellation,
    response_bytes: u64,
    script_started: Option<oneshot::Sender<()>>,
) -> Result<T, ProbeError> {
    if cancellation.is_cancelled() {
        return Err(ProbeError::Cancelled);
    }
    if request.source.ca_certificate_pem.is_some_and(|ca| ca.len() > MAX_CA_BYTES || ca.trim().is_empty()) {
        return Err(ProbeError::Rejected);
    }
    request.validate_wire()?;
    let local_file = request.source.engine == "duckdb";
    let redis = request.source.engine == "redis";
    let mongodb = request.source.engine == "mongodb";
    let response = run_with_driver_reporting(&driver_path()?, request, cancellation, PROBE_TIMEOUT, response_bytes, script_started)
        .map_err(DriverRunError::probe_error)?;
    parse_response(&response, response_bytes).map_err(|error| match error {
        error if local_file => duckdb_issue(error),
        // Redis's console reads commands, not SQL: the shared syntax error would speak of SQL.
        ProbeError::ReadIssue(ReadIssue::SyntaxError) if redis => ProbeError::ReadIssue(ReadIssue::RedisCommandSyntax),
        // So would MongoDB's: its console and filters read Extended JSON.
        ProbeError::ReadIssue(ReadIssue::SyntaxError) if mongodb => ProbeError::ReadIssue(ReadIssue::MongoDbSyntax),
        error => error,
    })
}

/// DuckDB's refusals in its own words: the shared `permission_denied` speaks of a database account, which a local file
/// opened read-only does not have.
fn duckdb_issue(error: ProbeError) -> ProbeError {
    match error {
        ProbeError::ReadIssue(ReadIssue::PermissionDenied) => ProbeError::ReadIssue(ReadIssue::DuckDbRefused),
        error => error,
    }
}

fn run_with_driver(path: &Path, request: Request<'_>, cancellation: &QueryCancellation, timeout: Duration, response_bytes: u64) -> Result<Vec<u8>, ProbeError> {
    run_with_driver_tracked(path, request, cancellation, timeout, response_bytes).map_err(DriverRunError::probe_error)
}

#[derive(Debug, PartialEq, Eq)]
enum DriverRunError {
    BeforeRequest(ProbeError),
    AfterRequest(ProbeError),
}

impl DriverRunError {
    fn probe_error(self) -> ProbeError {
        match self {
            Self::BeforeRequest(error) | Self::AfterRequest(error) => error,
        }
    }

    fn not_started(self) -> Option<ProbeError> {
        match self {
            Self::BeforeRequest(error) => Some(error),
            Self::AfterRequest(ProbeError::PolicyDenied) => Some(ProbeError::PolicyDenied),
            Self::AfterRequest(_) => None,
        }
    }
}

fn run_with_driver_tracked(
    path: &Path,
    request: Request<'_>,
    cancellation: &QueryCancellation,
    timeout: Duration,
    response_bytes: u64,
) -> Result<Vec<u8>, DriverRunError> {
    run_with_driver_reporting(path, request, cancellation, timeout, response_bytes, None)
}

fn run_with_driver_reporting(
    path: &Path,
    request: Request<'_>,
    cancellation: &QueryCancellation,
    timeout: Duration,
    response_bytes: u64,
    script_started: Option<oneshot::Sender<()>>,
) -> Result<Vec<u8>, DriverRunError> {
    request.validate_wire().map_err(DriverRunError::BeforeRequest)?;
    let master = request.source.ssh_master.cloned();
    let deadline = Instant::now() + timeout;
    let event = if cfg!(windows) && matches!(request.operation, "query" | "explain") && request.source.engine == "sqlserver" && request.source.read_only {
        Some(recovery_cancel::Event::new().map_err(DriverRunError::BeforeRequest)?)
    } else {
        None
    };
    let mut child = if script_started.is_some() {
        protocol::start_script_driver(path, request.operation, cancellation, deadline)
    } else {
        protocol::start_driver_with_event(path, request.operation, cancellation, deadline, event.as_ref())
    }
    .map_err(DriverRunError::BeforeRequest)?;

    let result = std::thread::scope(|scope| {
        let stdin = child.stdin.take().ok_or(ProbeError::DriverFailed)?;
        let stdout = child.stdout.take().ok_or(ProbeError::DriverFailed)?;
        if let Some(started) = script_started {
            let stderr = child.stderr.take().ok_or(ProbeError::DriverFailed)?;
            scope.spawn(move || read_script_progress(stderr, started));
        }
        let send = scope.spawn(move || send_request(stdin, &request));
        let receive = scope.spawn(move || {
            let mut response = Vec::new();
            stdout.take(response_bytes + 1).read_to_end(&mut response).map_err(|_| ProbeError::DriverFailed)?;
            Ok::<_, ProbeError>(response)
        });
        // Before joining either pipe worker, reap the process or close its pipes by terminating it.
        let status = match wait(&mut child, || cancellation.is_cancelled(), deadline) {
            Ok(status) => status,
            Err(error) => {
                recovery_cancel::terminate_recovery(&mut child, event.as_ref(), &error);
                return Err(error);
            }
        };
        if !status.success() {
            return Err(ProbeError::DriverFailed);
        }
        send.join().map_err(|_| ProbeError::DriverFailed)??;
        receive.join().map_err(|_| ProbeError::DriverFailed)?
    });
    // Also cover a failure before the pipe workers are started.
    if result.is_err() && child.try_wait().ok().flatten().is_none() {
        terminate(&mut child);
    }
    let result = match result {
        Ok(response) if is_policy_denied(&response) => Err(ProbeError::PolicyDenied),
        other => other,
    };
    // Whatever the operation, a reply that the connection's master is gone marks the connection as needing to sign
    // in again; the reply itself still reaches the caller as its error.
    if let (Ok(response), Some(master)) = (&result, &master)
        && ssh_master::master_unavailable(response)
    {
        master.mark_lost();
    }
    result.map_err(|error| match error {
        // Serialization rejected the request before the companion could
        // decode it, even when the unusable identity was a nested source.
        ProbeError::Rejected => DriverRunError::BeforeRequest(error),
        _ => DriverRunError::AfterRequest(error),
    })
}

fn read_script_progress(mut stream: impl Read, started: oneshot::Sender<()>) {
    const STARTED: &[u8] = b"DATAFLECT_SQL_SCRIPT_STARTED\n";
    let mut prefix = [0; STARTED.len()];
    if stream.read_exact(&mut prefix).is_ok() && prefix == STARTED {
        let _ = started.send(());
    }
    // Discard all diagnostics without interpreting or retaining them.
    let _ = io::copy(&mut stream, &mut io::sink());
}

fn is_policy_denied(response: &[u8]) -> bool {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Receipt {
        policy_denied: bool,
        error: Option<String>,
    }

    response.len() <= 512
        && serde_json::from_slice::<Receipt>(response)
            .is_ok_and(|receipt| receipt.policy_denied && receipt.error.as_deref().is_none_or(|error| error == DENIED_MESSAGE))
}

fn driver_command(path: &Path) -> Command {
    let mut command = Command::new(path);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // OpenSSH inherits the companion's process group.
        command.process_group(0);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows::Win32::System::Threading::CREATE_NO_WINDOW;
        command.creation_flags(CREATE_NO_WINDOW.0);
    }
    command
}

fn spawn_driver(path: &Path, operation: &str, event: Option<&recovery_cancel::Event>, script_progress: bool) -> Result<Child, ProbeError> {
    let mut command = driver_command(path);
    command
        .arg(NATIVE_PROTOCOL_ARG)
        .arg(operation)
        .env_clear()
        .envs(["DATAFLECT_SSH_CONFIG", "SSH_AUTH_SOCK", SUPPLEMENTAL_ENV].into_iter().filter_map(|key| std::env::var_os(key).map(|value| (key, value))));
    // The app's own known_hosts file: with it the driver reports unknown and changed host keys instead of a generic
    // SSH failure, and honours the keys the user approved here.
    if let Some(trust) = super::ssh_host_keys::trust_file() {
        command.env(super::ssh_host_keys::TRUST_FILE_ENV, trust);
    }
    if let Some((key, value)) = event.and_then(recovery_cancel::Event::environment) {
        command.env(key, value);
    }
    if script_progress {
        command.env("DATAFLECT_SQL_SCRIPT_PROGRESS", "1").stderr(Stdio::piped());
    } else {
        command.stderr(Stdio::null());
    }
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().map_err(|_| ProbeError::Unavailable)
}

#[derive(Serialize)]
struct ObjectSearch<'a> {
    query: &'a str,
}

#[derive(Serialize)]
struct Request<'a> {
    operation: &'static str,
    source: Source<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    object: Option<&'a RemoteRelation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    browse: Option<&'a BrowseRequest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    object_search: Option<ObjectSearch<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sql: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sql_cursor: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sql_span: Option<SqlSpan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parameters: Option<BTreeMap<&'a str, Parameter<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sql_script: Option<&'a [SqlSpan]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    changes: Option<&'a [UpdateDraft]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reviewed_change_digest: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_review: Option<WriteEnvironment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    write_environment: Option<WriteEnvironment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    schema_name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_import: Option<import::Payload<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_data_transfer: Option<data::TransferPayload<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_data_scan: Option<data_scan::Payload<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_data_probe: Option<data_scan::ProbePayload<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_sql_write: Option<sql_write::Payload<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_migration: Option<migration::Payload<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_sqlserver_edit: Option<sql_server::RowEditPayload<'a>>,
}

struct Source<'a> {
    engine: &'static str,
    /// The DuckDB file to read (DuckDB only). A DuckDB source is this path and the read-only flag, nothing else.
    path: Option<&'a str>,
    host: &'a str,
    port: u16,
    database: &'a str,
    user: &'a str,
    password: &'a str,
    read_only: bool,
    ca_certificate_pem: Option<&'a str>,
    client_certificate_pem: Option<&'a str>,
    client_private_key_pem: Option<&'a str>,
    ssh_bastion: Option<&'a str>,
    /// Sent only when there are any, so a request without jump hosts keeps its bytes.
    ssh_jumps: &'a [String],
    /// The password hops and their passwords. Sent only when there are any, so a route that signs in with keys
    /// alone keeps its bytes.
    ssh_auth: Vec<SshAuth<'a>>,
    /// A password hop whose password is not attached: such a request is never sent.
    ssh_password_missing: bool,
    /// The SSH master the run goes through (stage 2): present exactly when the route has hops that ask the server's
    /// questions, so such a route never connects on its own, where it could not answer them.
    ssh_master: Option<&'a super::ssh_master::Master>,
    /// A route with question hops but no master: such a request is never sent.
    ssh_master_missing: bool,
    mysql_session_time_zone: Option<&'a str>,
    client_identity_required: bool,
}

/// One password hop of a request: its number, its alias as the route names it, and its password.
#[derive(Serialize)]
struct SshAuth<'a> {
    hop: u8,
    alias: &'a str,
    password: &'a str,
}

impl std::fmt::Debug for SshAuth<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("SshAuth").field("hop", &self.hop).field("alias", &self.alias).finish_non_exhaustive()
    }
}

/// `source.ssh_master` of a normal run: the master's directory and id, as its start named them.
#[derive(Serialize)]
struct SshMasterBinding<'a> {
    dir: &'a str,
    id: &'a str,
}

/// The `ssh_auth` entries of a route, and whether any password hop has no password attached.
fn ssh_auth(endpoint: &Endpoint) -> (Vec<SshAuth<'_>>, bool) {
    let hops = endpoint.ssh_hops();
    let mut missing = false;
    let entries = endpoint
        .ssh_password_hops()
        .iter()
        .filter_map(|&hop| {
            let entry = hops.get(usize::from(hop)).zip(endpoint.ssh_passwords().and_then(|passwords| passwords.get(hop)));
            missing |= entry.is_none();
            entry.map(|(alias, password)| SshAuth { hop, alias, password })
        })
        .collect();
    (entries, missing)
}

impl Source<'_> {
    fn validate_wire_options(&self) -> Result<(), ProbeError> {
        if self.mysql_session_time_zone.is_some() && self.engine != "mysql" {
            return Err(ProbeError::Rejected);
        }
        // Only a DuckDB source names a file, and it always does.
        if self.path.is_some() != (self.engine == "duckdb") {
            return Err(ProbeError::Rejected);
        }
        if !self.ssh_jumps.is_empty() && (self.ssh_bastion.is_none() || !client_identity::valid_ssh_jumps(self.ssh_jumps)) {
            return Err(ProbeError::Rejected);
        }
        // Password hops only on a route through a bastion, each with its password: the driver would otherwise run
        // the hop with keys alone and fail without saying why.
        if self.ssh_password_missing || !self.ssh_auth.is_empty() && self.ssh_bastion.is_none() {
            return Err(ProbeError::Rejected);
        }
        // A route whose hops ask the server's questions runs only through the master that answered them: without one
        // OpenSSH would try to sign in on its own, which a one-time code cannot survive.
        if self.ssh_master_missing {
            return Err(ProbeError::Ssh(SshIssue::MasterUnavailable));
        }
        if self.ssh_master.is_some() && self.ssh_bastion.is_none() {
            return Err(ProbeError::Rejected);
        }
        match (self.client_certificate_pem, self.client_private_key_pem) {
            (None, None) if !self.client_identity_required => Ok(()),
            (Some(_), Some(_)) if self.read_only && self.ssh_bastion.is_none() => Ok(()),
            _ => Err(ProbeError::Rejected),
        }
    }
}

impl Serialize for Source<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.validate_wire_options().map_err(|_| serde::ser::Error::custom("The connection options do not support this operation"))?;
        // A DuckDB source is exactly its engine, file and read-only flag: it has no server, account or transport to
        // describe, and the companion refuses any other key for it. `validate_duckdb_wire` has already refused a
        // request carrying any of them, so nothing set is dropped here.
        if let Some(path) = self.path {
            let mut source = serializer.serialize_struct("Source", 3)?;
            source.serialize_field("engine", self.engine)?;
            source.serialize_field("path", path)?;
            source.serialize_field("read_only", &self.read_only)?;
            return source.end();
        }
        let optional = [
            ("ca_certificate_pem", self.ca_certificate_pem),
            ("client_certificate_pem", self.client_certificate_pem),
            ("client_private_key_pem", self.client_private_key_pem),
            ("ssh_bastion", self.ssh_bastion),
            ("mysql_session_time_zone", self.mysql_session_time_zone),
        ];
        let jumps = usize::from(!self.ssh_jumps.is_empty()) + usize::from(!self.ssh_auth.is_empty()) + usize::from(self.ssh_master.is_some());
        let mut source = serializer.serialize_struct("Source", 7 + jumps + optional.iter().filter(|(_, field)| field.is_some()).count())?;
        source.serialize_field("engine", self.engine)?;
        source.serialize_field("host", self.host)?;
        source.serialize_field("port", &self.port)?;
        source.serialize_field("database", self.database)?;
        source.serialize_field("user", self.user)?;
        source.serialize_field("password", self.password)?;
        source.serialize_field("read_only", &self.read_only)?;
        for (name, value) in optional {
            if let Some(value) = value {
                source.serialize_field(name, value)?;
            }
            if name == "ssh_bastion" && !self.ssh_jumps.is_empty() {
                source.serialize_field("ssh_jumps", self.ssh_jumps)?;
            }
            if name == "ssh_bastion" && !self.ssh_auth.is_empty() {
                source.serialize_field("ssh_auth", &self.ssh_auth)?;
            }
            if name == "ssh_bastion"
                && let Some(master) = self.ssh_master
            {
                source.serialize_field("ssh_master", &SshMasterBinding { dir: master.dir(), id: master.id() })?;
            }
        }
        source.end()
    }
}

#[path = "workbench_database_postgres_driver_restore.rs"]
pub(super) mod restore;

impl<'a> Request<'a> {
    fn new(operation: &'static str, endpoint: &'a Endpoint, password: &'a str, ca: Option<&'a str>, object: Option<&'a RemoteRelation>) -> Self {
        let identity = endpoint.client_identity();
        let (ssh_auth, ssh_password_missing) = ssh_auth(endpoint);
        let source = Source {
            engine: match endpoint.engine {
                Engine::Postgres => "postgres",
                Engine::Mysql => "mysql",
                Engine::SqlServer => "sqlserver",
                Engine::Cockroach => "cockroach",
                Engine::ClickHouse => "clickhouse",
                Engine::DuckDb => "duckdb",
                Engine::Redis => "redis",
                Engine::MongoDb => "mongodb",
            },
            path: endpoint.path(),
            host: &endpoint.host,
            port: endpoint.port,
            database: &endpoint.database,
            user: &endpoint.user,
            password,
            read_only: true,
            ca_certificate_pem: ca,
            client_certificate_pem: identity.map(client_identity::Identity::certificate),
            client_private_key_pem: identity.map(client_identity::Identity::private_key),
            ssh_bastion: endpoint.ssh_bastion(),
            ssh_jumps: endpoint.ssh_jumps(),
            ssh_auth,
            ssh_password_missing,
            ssh_master: endpoint.ssh_master(),
            ssh_master_missing: !endpoint.ssh_interactive_hops().is_empty() && endpoint.ssh_master().is_none(),
            mysql_session_time_zone: endpoint.mysql_session_time_zone(),
            client_identity_required: endpoint.client_identity_required(),
        };
        Self {
            operation,
            source,
            object,
            browse: None,
            object_search: None,
            sql: None,
            sql_cursor: None,
            sql_span: None,
            parameters: None,
            sql_script: None,
            changes: None,
            reviewed_change_digest: None,
            native_review: None,
            write_environment: None,
            schema_name: None,
            native_import: None,
            native_data_transfer: None,
            native_data_scan: None,
            native_data_probe: None,
            native_sql_write: None,
            native_migration: None,
            native_sqlserver_edit: None,
        }
    }

    fn client_identity_verification(endpoint: &'a Endpoint, password: &'a str, ca: Option<&'a str>, cert: &'a str, key: &'a str) -> Result<Self, ProbeError> {
        if !endpoint.engine.supports_full_workspace()
            || endpoint.ssh_bastion().is_some()
            || endpoint.client_identity_required()
            || !client_identity::valid_pair(cert, key)
        {
            return Err(ProbeError::Rejected);
        }
        let mut request = Self::new("verify-profile", endpoint, password, ca, None);
        request.source.client_certificate_pem = Some(cert);
        request.source.client_private_key_pem = Some(key);
        Ok(request)
    }
}

fn send_request(stdin: impl std::io::Write, request: &Request<'_>) -> Result<(), ProbeError> {
    request.validate_wire()?;
    serde_json::to_writer(stdin, request).map_err(|error| if error.is_data() { ProbeError::Rejected } else { ProbeError::DriverFailed })
}

fn wait(child: &mut Child, cancelled: impl Fn() -> bool, deadline: Instant) -> Result<ExitStatus, ProbeError> {
    loop {
        if cancelled() {
            return Err(ProbeError::Cancelled);
        }
        if let Some(status) = child.try_wait().map_err(|_| ProbeError::DriverFailed)? {
            return Ok(status);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ProbeError::TimedOut);
        }
        std::thread::sleep(remaining.min(Duration::from_millis(20)));
    }
}

fn terminate(child: &mut Child) {
    #[cfg(unix)]
    {
        let Ok(pid) = libc::pid_t::try_from(child.id()) else {
            force_terminate(child);
            return;
        };
        if child.try_wait().is_ok_and(|status| status.is_none()) {
            // SAFETY: This is the positive PID of our own unreaped companion process.
            let signalled = unsafe { libc::kill(pid, libc::SIGTERM) } == 0;
            if signalled && wait(child, || false, Instant::now() + Duration::from_millis(750)).is_ok() {
                return;
            }
        }
    }
    // Windows does not have a targeted SIGTERM for this headless child.
    force_terminate(child);
}

fn force_terminate(child: &mut Child) {
    #[cfg(unix)]
    if let Ok(pid) = libc::pid_t::try_from(child.id())
        && pid > 1
        && child.try_wait().is_ok_and(|status| status.is_none())
    {
        // SAFETY: spawn_driver created this group for the child. Its PID
        // cannot be reused before we reap it, even if it has just exited.
        if unsafe { libc::kill(-pid, libc::SIGKILL) } == 0 {
            let _ = child.wait();
            return;
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn parse_response<T: DeserializeOwned>(output: &[u8], limit: u64) -> Result<T, ProbeError> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Reply<T> {
        ReadFailure(ReadFailure),
        Ssh(SshRejected),
        Success(T),
        Rejected(Rejected),
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Rejected {
        error: String,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ReadFailure {
        native_read_issue: ReadIssueReceipt,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct ReadIssueReceipt {
        code: ReadIssue,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct SshRejected {
        ssh_issue: SshIssueReceipt,
        #[serde(rename = "error")]
        _legacy_error: Option<String>,
    }
    if output.len() as u64 > limit {
        return Err(ProbeError::InvalidResponse);
    }
    let result = serde_json::from_slice::<Reply<T>>(output).map_err(|_| ProbeError::InvalidResponse)?;
    match result {
        Reply::ReadFailure(receipt) => Err(receipt.native_read_issue.code.into_probe_error()),
        Reply::Ssh(SshRejected { ssh_issue, .. }) => Err(ssh_issue.into_probe_error()),
        Reply::Success(reply) => Ok(reply),
        Reply::Rejected(Rejected { error }) if error == "The SQL preview reached its time limit." => Err(ProbeError::TimedOut),
        Reply::Rejected(Rejected { error }) if !error.is_empty() => Err(ProbeError::Rejected),
        _ => Err(ProbeError::InvalidResponse),
    }
}

/// A reply's `ssh_issue`: its code, and the host key or hop the codes that need one carry.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SshIssueReceipt {
    code: SshCode,
    host_key: Option<super::ssh_host_keys::HostKeyReceipt>,
    /// The hop of a password or question sign-in failure.
    hop: Option<u8>,
}

/// Every `ssh_issue` code: the plain ones, the two that carry a host key and the two that carry a hop.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum SshCode {
    InvalidAlias,
    TlsRequired,
    ClientUnavailable,
    ConnectionFailed,
    HostKeyUnknown,
    HostKeyChanged,
    SshAuthRejected,
    SshInteractiveRequired,
    SshMasterUnavailable,
}

impl SshIssueReceipt {
    /// The error a reply's `ssh_issue` stands for; a code with a field it does not carry, or without one it needs, is
    /// an invalid response.
    fn into_probe_error(self) -> ProbeError {
        match (self.code, self.host_key, self.hop) {
            (SshCode::InvalidAlias, None, None) => ProbeError::Ssh(SshIssue::InvalidAlias),
            (SshCode::TlsRequired, None, None) => ProbeError::Ssh(SshIssue::TlsRequired),
            (SshCode::ClientUnavailable, None, None) => ProbeError::Ssh(SshIssue::ClientUnavailable),
            (SshCode::ConnectionFailed, None, None) => ProbeError::Ssh(SshIssue::ConnectionFailed),
            (SshCode::SshMasterUnavailable, None, None) => ProbeError::Ssh(SshIssue::MasterUnavailable),
            (SshCode::HostKeyUnknown, Some(key), None) => key.unknown().map_or(ProbeError::InvalidResponse, ProbeError::SshHostKey),
            (SshCode::HostKeyChanged, Some(key), None) => key.changed().map_or(ProbeError::InvalidResponse, ProbeError::SshHostKey),
            (SshCode::SshAuthRejected, None, Some(hop)) if usize::from(hop) <= client_identity::MAX_SSH_JUMPS => {
                ProbeError::Ssh(SshIssue::AuthRejected { hop })
            }
            (SshCode::SshInteractiveRequired, None, Some(hop)) if usize::from(hop) <= client_identity::MAX_SSH_JUMPS => {
                ProbeError::Ssh(SshIssue::InteractiveRequired { hop })
            }
            _ => ProbeError::InvalidResponse,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Verification {
    profile_verified: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogReply {
    #[serde(default)]
    objects: Vec<RemoteRelation>,
    #[serde(default)]
    more_objects: bool,
    #[serde(default)]
    timescale_objects: Vec<TimescaleObject>,
}

impl CatalogReply {
    fn into_catalog(self, engine: Engine) -> Result<RemoteCatalog, ProbeError> {
        self.with_limit(engine, RELATION_LIMIT)
    }

    fn with_limit(self, engine: Engine, limit: usize) -> Result<RemoteCatalog, ProbeError> {
        // Redis's list says it is not the whole keyspace also when keys were left out for their type, their name or the
        // login's key patterns, or when its SCAN budget ran out: `more_objects` may come with fewer than the limit.
        // MongoDB's likewise when a database could not be listed or a namespace was of a type it does not read.
        if self.objects.len() > limit || self.more_objects && self.objects.len() != limit && !matches!(engine, Engine::Redis | Engine::MongoDb) {
            return Err(ProbeError::InvalidResponse);
        }
        let mut seen = HashSet::with_capacity(self.objects.len());
        if self.objects.iter().any(|relation| !valid_relation(engine, relation) || !seen.insert((&relation.schema, &relation.name))) {
            return Err(ProbeError::InvalidResponse);
        }
        // Each mark names a listed relation of the matching kind, once, and only PostgreSQL sends them.
        let mut marked = HashSet::with_capacity(self.timescale_objects.len());
        for object in &self.timescale_objects {
            let kind = match object.role.as_str() {
                "hypertable" => "table",
                "continuous aggregate" => "view",
                _ => return Err(ProbeError::InvalidResponse),
            };
            if engine != Engine::Postgres
                || !marked.insert((&object.schema, &object.name))
                || !self.objects.iter().any(|relation| relation.schema == object.schema && relation.name == object.name && relation.kind == kind)
            {
                return Err(ProbeError::InvalidResponse);
            }
        }
        Ok(RemoteCatalog { relations: self.objects, more: self.more_objects, timescale: self.timescale_objects })
    }
}

fn valid_relation(engine: Engine, relation: &RemoteRelation) -> bool {
    // Redis's objects are keys, not relations: a key type, a database number and a key name.
    if engine == Engine::Redis {
        return redis::valid_key(relation);
    }
    // MongoDB's are collections, views and time series collections of a database.
    if engine == Engine::MongoDb {
        return mongodb::valid_namespace(relation);
    }
    (matches!(relation.kind.as_str(), "table" | "view")
        || engine == Engine::Postgres && matches!(relation.kind.as_str(), "materialized view" | "foreign table")
        || engine == Engine::Cockroach && relation.kind == "materialized view"
        || engine == Engine::ClickHouse && matches!(relation.kind.as_str(), "materialized view" | "dictionary"))
        && valid_identifier_for_engine(engine, &relation.schema)
        && valid_identifier_for_engine(engine, &relation.name)
}

fn valid_identifier(part: &str) -> bool {
    !part.is_empty() && part.len() <= 512 && !part.contains('\0')
}

fn valid_identifier_for_engine(engine: Engine, part: &str) -> bool {
    if engine == Engine::SqlServer { valid_sql_server_identifier(part) } else { valid_identifier(part) }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SqlCatalogReply {
    sql_catalog: SqlCatalog,
}

impl SqlCatalog {
    fn validate(self, engine: Engine) -> Result<Self, ProbeError> {
        let mut tables = HashSet::with_capacity(self.tables.len().min(RELATION_LIMIT));
        let mut columns = 0;
        let mut bytes = 0;
        if self.tables.len() > RELATION_LIMIT {
            return Err(ProbeError::InvalidResponse);
        }
        for table in &self.tables {
            columns += table.columns.len();
            bytes += table.schema.len() + table.name.len() + table.columns.iter().map(String::len).sum::<usize>();
            if columns > COMPLETION_COLUMN_LIMIT
                || bytes > COMPLETION_IDENTIFIER_BYTES
                || !valid_identifier_for_engine(engine, &table.schema)
                || !valid_identifier_for_engine(engine, &table.name)
                // Only engines with a search path mark relations as reachable without a schema: PostgreSQL's dialects,
                // and DuckDB, which resolves them in `main`.
                || (!(engine.speaks_postgres() || engine == Engine::DuckDb) && table.unqualified_visible)
                || (engine == Engine::DuckDb && table.unqualified_visible && table.schema != super::endpoint::DUCKDB_DEFAULT_SCHEMA)
                || !tables.insert((&table.schema, &table.name))
                || table.columns.is_empty()
                || !table.columns.iter().all(|column| valid_identifier_for_engine(engine, column))
            {
                return Err(ProbeError::InvalidResponse);
            }
        }
        Ok(self)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GridReply {
    grid: Grid,
    #[serde(default)]
    time_order: Option<TimeOrder>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SqlPreviewReply {
    grid: Option<Grid>,
    #[serde(rename = "query_elapsed_ms")]
    _query_elapsed_ms: Option<u64>,
    required_parameters: Option<Vec<String>>,
    sql_span: Option<SqlSpan>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SqlSpan {
    start: usize,
    end: usize,
}

impl SqlPreviewReply {
    fn into_outcome(self, explain: bool, submitted_values: bool) -> Result<SqlOutcome, ProbeError> {
        match (self.grid, self.required_parameters) {
            (Some(grid), None) => grid.into_preview(QUERY_ROWS, !explain).map(SqlOutcome::Preview),
            (None, Some(parameters)) if !submitted_values && valid_parameter_names(&parameters) => Ok(SqlOutcome::Parameters(parameters)),
            _ => Err(ProbeError::InvalidResponse),
        }
    }
}

fn valid_parameter_names(parameters: &[String]) -> bool {
    let mut unique = HashSet::new();
    (1..=24).contains(&parameters.len()) && parameters.iter().all(|name| valid_parameter_name(name) && unique.insert(name))
}

fn valid_parameter_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    name.len() <= 64
        && bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Grid {
    columns: Vec<String>,
    rows: Vec<Vec<GridValue>>,
    more_rows: bool,
    hidden_columns: usize,
}

impl Grid {
    fn into_preview(self, max_rows: usize, clipped_by_bytes: bool) -> Result<Preview, ProbeError> {
        let columns = self.columns.len();
        if !(1..=VISIBLE_COLUMNS).contains(&columns)
            || self.rows.len() > max_rows
            || (self.more_rows && !clipped_by_bytes && self.rows.len() != max_rows)
            || (self.hidden_columns > 0 && columns != VISIBLE_COLUMNS)
            || self.rows.iter().any(|row| row.len() != columns)
        {
            return Err(ProbeError::InvalidResponse);
        }
        let rows: Result<Vec<_>, _> = self.rows.into_iter().map(|row| row.into_iter().map(GridValue::into_cell).collect()).collect();
        Ok(Preview { columns: self.columns, rows: rows?, more_rows: self.more_rows, hidden_columns: self.hidden_columns })
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", content = "text", rename_all = "lowercase", deny_unknown_fields)]
enum GridValue {
    Null(String),
    Text(String),
    Truncated(String),
    Blob(String),
}

impl GridValue {
    fn into_cell(self) -> Result<Cell, ProbeError> {
        match self {
            Self::Null(text) if text.is_empty() => Ok(Cell::Null),
            Self::Null(_) => Err(ProbeError::InvalidResponse),
            Self::Text(value) => Ok(Cell::Text { value, complete: true }),
            Self::Truncated(mut text) if text.ends_with('…') => {
                text.pop();
                Ok(Cell::Text { value: text, complete: false })
            }
            Self::Truncated(_) => Err(ProbeError::InvalidResponse),
            Self::Blob(text) => {
                let (hex, clipped) = text.strip_suffix('…').map_or((text.as_str(), false), |prefix| (prefix, true));
                let bytes = hex.as_bytes().as_chunks::<2>();
                if !bytes.1.is_empty() || hex.len() > 128 {
                    return Err(ProbeError::InvalidResponse);
                }
                let prefix: Option<Vec<_>> = bytes
                    .0
                    .iter()
                    .map(|pair| {
                        let [high, low] = pair.map(|byte| char::from(byte).to_digit(16));
                        Some(((high? << 4) | low?) as u8)
                    })
                    .collect();
                let prefix = prefix.ok_or(ProbeError::InvalidResponse)?;
                if clipped {
                    // This wire format only supplies the prefix, not the original byte length.
                    return Ok(Cell::Text { value: format!("0x{hex}"), complete: false });
                }
                Ok(Cell::Blob { length: prefix.len(), prefix })
            }
        }
    }
}

#[cfg(test)]
#[path = "workbench_database_postgres_driver_tests.rs"]
mod tests;
