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
    matches!(
        operation,
        "verify-profile"
            | "connection-diagnostics"
            | "query"
            | "explain"
            | "objects"
            | "open-object"
            | "native-schema-names"
            | "native-schema-snapshot"
            | "native-data-snapshot"
            | "lookup-object"
            | "search-objects"
            | "sql-catalog"
            | "relation-structure"
            | "object-relationships"
            | "session-activity"
            | "native-postgres-session-activity"
            | "diagnose-query"
            | "native-query-script"
            | "native-data-scan"
            | "native-data-probe"
            | "native-export-csv"
            | "native-export-jsonl"
            | "plan"
            | "apply"
            | "check-row-edits"
            | "native-sql-write-review"
            | "native-sql-write-apply"
            | "native-migration-review"
            | "native-migration-apply"
            | "native-import-inspect"
            | "native-import-preview"
            | "native-import-apply"
            | "native-data-transfer"
    )
}

/// A request answered here: the operation and its connection.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    operation: String,
    source: Source,
    #[serde(default)]
    sql: Option<String>,
    #[serde(default)]
    object: Option<crate::browse::Object>,
    #[serde(default)]
    browse: Option<crate::browse::Browse>,
    #[serde(default)]
    schema_name: Option<String>,
    #[serde(default)]
    object_search: Option<crate::browse::ObjectSearch>,
    #[serde(default)]
    sql_cursor: Option<usize>,
    #[serde(default)]
    sql_span: Option<crate::spans::Span>,
    #[serde(default)]
    parameters: Option<std::collections::BTreeMap<String, crate::parameters::Parameter>>,
    #[serde(default)]
    sql_script: Option<Vec<crate::spans::Span>>,
    #[serde(default)]
    query_row_limit: Option<i64>,
    #[serde(default)]
    query_timeout_seconds: Option<i64>,
    #[serde(default)]
    native_data_scan: Option<crate::data_scan::ScanInput>,
    #[serde(default)]
    native_data_probe: Option<crate::data_scan::ProbeInput>,
    #[serde(default)]
    changes: Option<Vec<crate::changes::Change>>,
    #[serde(default)]
    write_environment: Option<String>,
    #[serde(default)]
    native_review: Option<String>,
    #[serde(default)]
    reviewed_change_digest: Option<String>,
    #[serde(default)]
    native_sql_write: Option<crate::sql_write::Input>,
    #[serde(default)]
    native_migration: Option<crate::migration::Input>,
    #[serde(default)]
    native_import: Option<crate::import::Input>,
    #[serde(default)]
    native_data_transfer: Option<crate::transfer::Input>,
}

impl Request {
    /// The request when this program answers it, otherwise `None`. `operation` is the one named on the command line,
    /// which the request must repeat.
    pub fn parse(operation: &str, input: &[u8]) -> Option<Self> {
        let request: Self = serde_json::from_slice(input).ok()?;
        // A diagnosis request is decoded strictly in Go (`decodeSQLDiagnosis`): no repeated keys and no nulls.
        if operation == "diagnose-query" && !strict::object(input) {
            return None;
        }
        // A script request is strict at every level in Go (`decodeNativeQueryScript`). Scan and probe requests are
        // looser there; the strict ones, which the editor sends, are answered here and the rest left to Go.
        // Staged edits are decoded strictly here too: the app sends no nulls and no repeated keys.
        if matches!(
            operation,
            "native-query-script"
                | "native-data-scan"
                | "native-data-probe"
                | "native-export-csv"
                | "native-export-jsonl"
                | "plan"
                | "apply"
                | "check-row-edits"
                | "native-sql-write-review"
                | "native-sql-write-apply"
                | "native-migration-review"
                | "native-migration-apply"
                | "native-import-inspect"
                | "native-import-preview"
                | "native-import-apply"
                | "native-data-transfer"
        ) && !strict::deep(input)
        {
            return None;
        }
        // Go decodes a SQL Server SELECT strictly (`decodeQueryRequest`): only these keys, each once and none null.
        if matches!(operation, "query" | "explain") && request.source.engine == "sqlserver" && !strict::sqlserver(input, &["sql", "parameters"]) {
            return None;
        }
        // And a SQL Server export (`decodeNativeExportRequest`).
        if matches!(operation, "native-export-csv" | "native-export-jsonl")
            && request.source.engine == "sqlserver"
            && !strict::sqlserver(input, &["object", "browse", "sql", "parameters"])
        {
            return None;
        }
        (request.operation == operation && request.covered()).then_some(request)
    }

    fn covered(&self) -> bool {
        if self.object_search.is_some() && self.operation != "search-objects" {
            return false;
        }
        let query = self.operation == "query" || self.operation == "explain";
        let script = self.operation == "native-query-script";
        let export = self.export_format().is_some();
        let sql_write = matches!(self.operation.as_str(), "native-sql-write-review" | "native-sql-write-apply");
        if !sql_write && self.native_sql_write.is_some() {
            return false;
        }
        if !query && (self.sql_cursor.is_some() || self.sql_span.is_some()) || !query && !script && !export && !sql_write && self.parameters.is_some() {
            return false;
        }
        if !script && (self.sql_script.is_some() || self.query_row_limit.is_some() || self.query_timeout_seconds.is_some()) {
            return false;
        }
        if self.native_data_scan.is_some() && self.operation != "native-data-scan" || self.native_data_probe.is_some() && self.operation != "native-data-probe"
        {
            return false;
        }
        let migration = matches!(self.operation.as_str(), "native-migration-review" | "native-migration-apply");
        if !migration && self.native_migration.is_some() {
            return false;
        }
        let import = self.operation.starts_with("native-import-");
        if !import && self.native_import.is_some() {
            return false;
        }
        if self.operation != "native-data-transfer" && self.native_data_transfer.is_some() {
            return false;
        }
        let staged = matches!(self.operation.as_str(), "plan" | "apply");
        if !staged && (self.changes.is_some() || self.write_environment.is_some() || self.reviewed_change_digest.is_some()) {
            return false;
        }
        if self.native_review.is_some() && !staged && self.operation != "check-row-edits" {
            return false;
        }
        match self.operation.as_str() {
            // Native MySQL edits (`validateMySQLNativeReview`) in a reviewed environment, with the same limits as
            // PostgreSQL edits; a request Go refuses is left to it.
            "plan" | "apply" if self.native_review.is_some() => {
                let digest = self.reviewed_change_digest.as_deref().unwrap_or_default();
                let digest_valid = if self.operation == "apply" {
                    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                } else {
                    digest.is_empty()
                };
                self.source.engine == "mysql"
                    && !self.source.read_only
                    && self.source.direct_tls()
                    && matches!(self.native_review.as_deref(), Some("development" | "staging"))
                    && self.write_environment.is_none()
                    && digest_valid
                    && self.object.is_some()
                    && self.changes.is_some()
                    && self.no_other_fields()
            }
            "check-row-edits" => {
                self.source.engine == "mysql"
                    && self.source.read_only
                    && self.source.direct_tls()
                    && matches!(self.native_review.as_deref(), Some("development" | "staging"))
                    && self.object.is_some()
                    && self.no_other_fields()
            }
            // Staged edits to a writable PostgreSQL connection in a reviewed environment. Requests without an
            // environment stay with the Go build.
            "plan" | "apply" => {
                self.source.engine == "postgres"
                    && !self.source.read_only
                    && self.source.direct_tls()
                    && self.object.is_some()
                    && self.changes.is_some()
                    && self.write_environment.is_some()
                    && self.no_other_fields()
            }
            // A reviewed SQL write. Parameters Go refuses while decoding (none, too many or badly named) are left to it.
            "native-sql-write-review" | "native-sql-write-apply" => {
                (matches!(self.source.engine.as_str(), "postgres" | "mysql") || crate::sqlserver::valid_direct_source(&self.source))
                    && self.source.direct_tls()
                    && self.browse.is_none()
                    && self.schema_name.is_none()
                    && self.object_search.is_none()
                    && self.sql_script.is_none()
                    && self.parameters.as_ref().is_none_or(|parameters| crate::parameters::valid_script_names(parameters.keys()))
            }
            // A migration between two PostgreSQL or two MySQL connections, with no other field: Go refuses any other
            // field.
            "native-migration-review" | "native-migration-apply" => {
                (matches!(self.source.engine.as_str(), "postgres" | "mysql") || crate::sqlserver::valid_direct_source(&self.source))
                    && self.source.direct_tls()
                    && self.native_migration.as_ref().is_some_and(crate::migration::Input::covered)
                    && self.object.is_none()
                    && self.no_other_fields()
                    && self.sql_cursor.is_none()
                    && self.sql_span.is_none()
            }
            // An import into a PostgreSQL, MySQL or SQL Server table, with no other field: Go refuses the others.
            "native-import-inspect" | "native-import-preview" | "native-import-apply" => {
                (matches!(self.source.engine.as_str(), "postgres" | "mysql") || crate::sqlserver::valid_direct_source(&self.source))
                    && self.source.direct_tls()
                    && self.object.is_some()
                    && self.native_import.is_some()
                    && self.no_other_fields()
            }
            // A transfer between PostgreSQL, MySQL or SQL Server tables, with no other field. Keys Go cannot decode are
            // left to it. A SQL Server transfer runs only over direct connections, which it checks for its source too.
            "native-data-transfer" => {
                (matches!(self.source.engine.as_str(), "postgres" | "mysql") || crate::sqlserver::valid_direct_source(&self.source))
                    && self.source.direct_tls()
                    && self.native_data_transfer.as_ref().is_some_and(|input| input.covered() && input.decodes())
                    && self.no_other_fields()
            }
            // The native read path of a TLS PostgreSQL connection without a client certificate or an SSH hop.
            "verify-profile" => {
                (self.native_postgres()
                    || self.native_mysql()
                    || self.native_sqlserver()
                    || self.native_cockroach()
                    || self.native_clickhouse()
                    || self.native_duckdb()
                    || self.native_redis()
                    || self.native_mongodb())
                    && self.no_fields()
            }
            "connection-diagnostics" => self.native_sqlserver() && self.no_fields(),
            "objects" => {
                (self.native_postgres()
                    || self.native_mysql()
                    || self.native_sqlserver()
                    || self.native_cockroach()
                    || self.native_clickhouse()
                    || self.native_duckdb()
                    || self.native_redis()
                    || self.native_mongodb())
                    && self.no_fields()
            }
            "native-schema-names" => (self.native_postgres() || self.native_mysql() || self.native_sqlserver()) && self.no_fields(),
            "native-schema-snapshot" => {
                (self.native_postgres() || self.native_mysql() || self.native_sqlserver())
                    && self.sql.is_none()
                    && self.object.is_none()
                    && self.browse.is_none()
                    && self.schema_name.is_some()
            }
            // A whole-text preview: no cursor, no parameters (those arrive as other fields) and no `{{name}}`
            // placeholders, which ask for parameter values first.
            // An explain at the cursor runs the statement itself in Go; the editor never asks for one.
            "query" | "explain" if self.source.engine == "sqlserver" => self.native_sqlserver(),
            // A Redis console command: one line, no parameters, no plan and no cursor (`redis_command.rs`).
            "query" | "explain" if self.source.engine == "redis" => {
                self.native_redis()
                    && self.operation == "query"
                    && self.sql.is_some()
                    && self.object.is_none()
                    && self.browse.is_none()
                    && self.schema_name.is_none()
                    && self.parameters.is_none()
                    && self.sql_cursor.is_none()
                    && self.sql_span.is_none()
            }
            // A MongoDB console command (`mongo_console.rs`) or its plan: the whole text, no parameters and no cursor.
            "query" | "explain" if self.source.engine == "mongodb" => {
                self.native_mongodb()
                    && self.sql.is_some()
                    && self.object.is_none()
                    && self.browse.is_none()
                    && self.schema_name.is_none()
                    && self.parameters.is_none()
                    && self.sql_cursor.is_none()
                    && self.sql_span.is_none()
            }
            "query" | "explain" => {
                (self.native_postgres() || self.native_mysql() || self.native_cockroach() || self.native_clickhouse() || self.native_duckdb())
                    && self.object.is_none()
                    && self.browse.is_none()
                    && self.schema_name.is_none()
                    && self.sql.is_some()
                    && (self.operation == "query" || self.sql_cursor.is_none())
                    // The app sends CockroachDB, ClickHouse and DuckDB only the statement to run; reading one at a
                    // cursor was not verified.
                    && !((self.source.is_cockroach() || self.native_clickhouse() || self.native_duckdb()) && (self.sql_cursor.is_some() || self.sql_span.is_some()))
            }
            "native-data-scan" => {
                (self.native_postgres() || self.native_mysql() || self.native_sqlserver())
                    && self.object.is_some()
                    && self.native_data_scan.as_ref().is_some_and(crate::data_scan::ScanInput::decodes)
                    && self.no_other_fields()
            }
            "native-data-probe" => {
                (self.native_postgres() || self.native_mysql() || self.native_sqlserver())
                    && self.object.is_some()
                    && self.native_data_probe.as_ref().is_some_and(crate::data_scan::ProbeInput::decodes)
                    && self.no_other_fields()
            }
            // A query with parameters, or a relation with the grid's settings. Go reads an empty parameter object as
            // an error; that and other odd requests are left to it.
            // A Redis export: a key's value, or a console command's result, without parameters.
            "native-export-csv" | "native-export-jsonl" if self.source.engine == "redis" => {
                self.native_redis()
                    && self.schema_name.is_none()
                    && self.sql_script.is_none()
                    && self.parameters.is_none()
                    && match (&self.sql, &self.object) {
                        (Some(_), None) => self.browse.is_none(),
                        (None, Some(_)) => true,
                        _ => false,
                    }
            }
            // A MongoDB export: an object's documents with the grid's filter and sorts, or a console command's result,
            // without parameters.
            "native-export-csv" | "native-export-jsonl" if self.source.engine == "mongodb" => {
                self.native_mongodb()
                    && self.schema_name.is_none()
                    && self.sql_script.is_none()
                    && self.parameters.is_none()
                    && match (&self.sql, &self.object) {
                        (Some(_), None) => self.browse.is_none(),
                        (None, Some(_)) => true,
                        _ => false,
                    }
            }
            "native-export-csv" | "native-export-jsonl" => {
                (self.native_postgres()
                    || self.native_mysql()
                    || self.native_sqlserver()
                    || self.native_cockroach()
                    || self.native_clickhouse()
                    || self.native_duckdb())
                    && self.schema_name.is_none()
                    && self.sql_script.is_none()
                    && match (&self.sql, &self.object) {
                        (Some(_), None) => self.browse.is_none() && self.parameters.as_ref().is_none_or(|parameters| !parameters.is_empty()),
                        (None, Some(_)) => self.parameters.is_none(),
                        _ => false,
                    }
            }
            // A table's rows read in one read-only transaction; SQL Server over its read-only direct connection.
            "native-data-snapshot" => {
                (self.native_postgres() || self.native_mysql() || self.native_sqlserver())
                    && self.sql.is_none()
                    && self.browse.is_none()
                    && self.schema_name.is_none()
                    && self.object.is_some()
            }
            "lookup-object" => {
                (self.native_postgres()
                    || self.native_mysql()
                    || self.native_sqlserver()
                    || self.native_cockroach()
                    || self.native_clickhouse()
                    || self.native_duckdb()
                    || self.native_redis()
                    || self.native_mongodb())
                    && self.sql.is_none()
                    && self.browse.is_none()
                    && self.schema_name.is_none()
                    && self.object_search.is_none()
                    && self.object.is_some()
            }
            // Go reads a SQL Server search without its input as a crash: that one is left to it.
            "search-objects" => {
                (self.native_postgres()
                    || self.native_mysql()
                    || self.native_cockroach()
                    || self.native_clickhouse()
                    || self.native_duckdb()
                    || self.native_redis() && self.object_search.is_some()
                    || self.native_mongodb() && self.object_search.is_some()
                    || self.native_sqlserver() && self.object_search.is_some())
                    && self.sql.is_none()
                    && self.browse.is_none()
                    && self.schema_name.is_none()
                    && self.object.is_none()
            }
            // ClickHouse has no foreign keys, so it has no relationships to draw. DuckDB's relationships diagram was
            // not built: its structure lists foreign keys as constraints. Redis keys have no relationships.
            "relation-structure" | "object-relationships" => {
                (self.native_postgres()
                    || self.native_mysql()
                    || self.native_sqlserver()
                    || self.native_cockroach()
                    || (self.native_clickhouse() || self.native_duckdb() || self.native_redis() || self.native_mongodb())
                        && self.operation == "relation-structure")
                    && self.sql.is_none()
                    && self.browse.is_none()
                    && self.schema_name.is_none()
                    && self.object.is_some()
            }
            "native-query-script" => {
                (self.native_postgres() || self.native_mysql())
                    && self.sql.is_some()
                    && self.object.is_none()
                    && self.browse.is_none()
                    && self.schema_name.is_none()
                    && self.object_search.is_none()
                    && self.sql_script.as_ref().is_some_and(|spans| (1..=crate::script::STATEMENT_LIMIT).contains(&spans.len()))
                    && self.parameters.as_ref().is_none_or(|values| crate::parameters::valid_script_names(values.keys()))
            }
            "diagnose-query" => {
                (self.native_postgres() || self.native_mysql())
                    && self.sql.is_some()
                    && self.object.is_none()
                    && self.browse.is_none()
                    && self.schema_name.is_none()
                    && self.object_search.is_none()
            }
            "session-activity" if self.source.engine == "mysql" => {
                self.native_mysql() && self.sql.is_none() && self.browse.is_none() && self.schema_name.is_none() && self.object.is_none()
            }
            "session-activity" | "native-postgres-session-activity" => {
                self.native_postgres() && self.sql.is_none() && self.browse.is_none() && self.schema_name.is_none() && self.object.is_none()
            }
            "sql-catalog" => {
                (self.native_postgres()
                    || self.native_mysql()
                    || self.native_sqlserver()
                    || self.native_cockroach()
                    || self.native_clickhouse()
                    || self.native_duckdb())
                    && self.sql.is_none()
                    && self.browse.is_none()
                    && self.schema_name.is_none()
            }
            "open-object" => {
                (self.native_postgres()
                    || self.native_mysql()
                    || self.native_sqlserver()
                    || self.native_cockroach()
                    || self.native_clickhouse()
                    || self.native_duckdb()
                    || self.native_redis()
                    || self.native_mongodb())
                    && self.sql.is_none()
                    && self.schema_name.is_none()
                    && self.object.is_some()
            }
            _ => false,
        }
    }

    /// No operation fields besides the connection.
    /// The format of an export request.
    /// `validSQLServerSource`: what an export under the Windows cancellation event must name.
    pub fn valid_sqlserver_source(&self) -> bool {
        crate::sqlserver::valid_source(&self.source)
    }

    /// Whether the request reads SQL Server through a read-only connection.
    pub fn sqlserver_read_only(&self) -> bool {
        self.source.engine == "sqlserver" && self.source.read_only
    }

    pub fn export_format(&self) -> Option<crate::export::Format> {
        match self.operation.as_str() {
            "native-export-csv" => Some(crate::export::Format::Csv),
            "native-export-jsonl" => Some(crate::export::Format::Jsonl),
            _ => None,
        }
    }

    /// Run an export request: frames on stdout, or an error.
    pub async fn export(&self, format: crate::export::Format) -> Result<(), crate::export::Exit> {
        let rows = match (&self.sql, &self.object) {
            (Some(sql), _) => crate::export::Rows::Query { sql, parameters: self.parameters.as_ref() },
            (None, Some(object)) => crate::export::Rows::Relation { object, browse: self.browse.as_ref() },
            (None, None) => return Err(crate::export::Exit::Failure),
        };
        crate::export::run(&self.source, format, rows).await
    }

    /// No field but the connection, the object and the operation's own input.
    fn no_other_fields(&self) -> bool {
        self.sql.is_none()
            && self.browse.is_none()
            && self.schema_name.is_none()
            && self.object_search.is_none()
            && self.parameters.is_none()
            && self.sql_script.is_none()
    }

    fn no_fields(&self) -> bool {
        self.sql.is_none() && self.object.is_none() && self.browse.is_none() && self.schema_name.is_none() && self.object_search.is_none()
    }

    /// The native read path of a TLS PostgreSQL connection without a client certificate or an SSH hop.
    fn native_postgres(&self) -> bool {
        self.source.engine == "postgres" && self.source.read_only && self.source.direct_tls()
    }

    /// The native read path of a TLS MySQL or MariaDB connection, with or without a client certificate, an SSH hop
    /// or a valid session time zone.
    fn native_mysql(&self) -> bool {
        self.source.engine == "mysql" && self.source.read_only && self.source.direct_tls()
    }

    /// The native read path of SQL Server (`validSQLServerSource`): a read-only profile over verified TLS.
    fn native_sqlserver(&self) -> bool {
        crate::sqlserver::valid_source(&self.source)
    }

    /// The native read path of CockroachDB: a read-only profile over verified TLS, straight to the server. Client
    /// certificates and SSH hops are refused because neither was verified against CockroachDB. Only the operations
    /// whose arms name this are admitted; every other operation, including every write, refuses CockroachDB.
    fn native_cockroach(&self) -> bool {
        self.source.is_cockroach() && self.source.read_only && self.source.direct_tls() && !self.source.uses_ssh() && !self.source.has_client_identity()
    }

    /// The native read path of ClickHouse (`clickhouse::valid_source`): a read-only profile over verified TLS, straight
    /// to the server's HTTPS interface. Only the operations whose arms name this are admitted.
    fn native_clickhouse(&self) -> bool {
        crate::clickhouse::valid_source(&self.source)
    }

    /// The read path of a DuckDB file (`duckdb_file::valid_source`): a read-only connection with a path and no server
    /// settings. Only the operations whose arms name this are admitted.
    fn native_duckdb(&self) -> bool {
        crate::duckdb::valid_source(&self.source)
    }

    /// The read path of Redis (`redis::valid_source`): a read-only profile over verified TLS, straight to the server.
    /// Only the operations whose arms name this are admitted; Redis has no completion catalog, plan or relationships.
    fn native_redis(&self) -> bool {
        crate::redis::valid_source(&self.source)
    }

    /// The read path of MongoDB (`mongo::valid_source`): a read-only profile over verified TLS, straight to one server.
    /// Only the operations whose arms name this are admitted; MongoDB has no completion catalog or relationships.
    fn native_mongodb(&self) -> bool {
        crate::mongo::valid_source(&self.source)
    }
}

/// One JSON reply line, with Go's field order. Only the fields of the cases answered here exist; every other field
/// of the Go reply is omitted there too.
#[derive(Debug, Default, Serialize)]
pub struct Reply {
    #[serde(skip_serializing_if = "Option::is_none")]
    sql_diagnosis: Option<crate::diagnosis::Diagnosis>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    policy_denied: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    ssh_issue: Option<crate::ssh::SshIssue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_sql_write: Option<crate::sql_write::Receipt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_sqlserver_edit: Option<crate::sqlserver_edit::Receipt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_sqlserver_edit_issue: Option<crate::sqlserver_edit::EditIssue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_migration: Option<crate::migration::Receipt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_migration_issue: Option<crate::migration::Stop>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_sql_write_issue: Option<crate::sql_write::Stop>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_data_transfer: Option<crate::transfer::Receipt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_data_transfer_issue: Option<crate::transfer::Stop>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_data_snapshot: Option<crate::data::Snapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_data_scan: Option<crate::data_scan::Scan>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_data_probe: Option<crate::data_scan::Probe>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_data_issue: Option<crate::data::DataIssue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_import: Option<crate::import::Receipt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_import_issue: Option<crate::import::ImportIssue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    schema_names: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    snapshot: Option<crate::schema::Snapshot>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sql_catalog: Option<crate::sql_catalog::Catalog>,
    #[serde(skip_serializing_if = "Option::is_none")]
    structure: Option<crate::structure::Structure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    updates: Option<Vec<crate::changes::Update>>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    editable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    has_primary_key: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    change_digest: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    change_outcome_unknown: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    objects: Vec<crate::browse::Object>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    more_objects: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    timescale_objects: Vec<crate::browse::TimescaleObject>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    profile_verified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    grid: Option<crate::postgres::Grid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    time_order: Option<crate::browse::TimeOrder>,
    #[serde(skip_serializing_if = "Option::is_none")]
    query_script: Option<Vec<crate::script::ScriptResult>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_read_issue: Option<Issue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    query_script_issue: Option<crate::script::ScriptIssue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    query_elapsed_ms: Option<u128>,
    #[serde(skip_serializing_if = "Option::is_none")]
    required_parameters: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sql_span: Option<crate::spans::Span>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

/// Whether Go refuses a SQL write's parameters while decoding (`errInvalidNativeSQLWriteParameters`): a strict
/// request whose `parameters` is not an object of 1 to 24 well-named values, each only a string `kind` and `text`.
fn sql_write_parameters_refused(input: &[u8]) -> bool {
    if !strict_deep(input) {
        return false;
    }
    let Ok(serde_json::Value::Object(request)) = serde_json::from_slice::<serde_json::Value>(input) else { return false };
    let Some(parameters) = request.get("parameters") else { return false };
    let serde_json::Value::Object(values) = parameters else { return true };
    if !crate::parameters::valid_script_names(values.keys()) {
        return true;
    }
    !values
        .values()
        .all(|value| value.as_object().is_some_and(|fields| fields.iter().all(|(key, field)| (key == "kind" || key == "text") && field.is_string())))
}

impl Reply {
    /// `databasePolicyDeniedResponse`.
    pub(crate) fn policy_denied() -> Self {
        Self { policy_denied: true, error: Some(crate::policy::DENIED.into()), ..Self::default() }
    }

    /// A SQL Server edit's receipt.
    pub(crate) fn sqlserver_edit(receipt: crate::sqlserver_edit::Receipt) -> Self {
        Self { native_sqlserver_edit: Some(receipt), ..Self::default() }
    }

    /// `sqlServerEditIssue`: a commit whose outcome is unknown says so.
    pub(crate) fn sqlserver_edit_issue(code: &'static str) -> Self {
        Self {
            native_sqlserver_edit_issue: Some(crate::sqlserver_edit::EditIssue { code }),
            change_outcome_unknown: code == "commit_unconfirmed",
            ..Self::default()
        }
    }

    /// The reply to a request the driver cannot use, outside the families with their own issue.
    pub(crate) fn invalid() -> Self {
        Self { error: Some("Invalid database request.".into()), ..Self::default() }
    }

    /// Go's reply to a request it cannot read (`runDriverWithStderr`): the issue of the operation's family, or the
    /// general refusal.
    pub(crate) fn refusal(operation: &str, input: &[u8]) -> Self {
        match operation {
            crate::sqlserver_edit::REVIEW | crate::sqlserver_edit::APPLY => Self::sqlserver_edit_issue("invalid_request"),
            "native-query-script" => Self { query_script_issue: Some(crate::script::ScriptIssue::new("invalid_request", 0)), ..Self::default() },
            "native-sql-write-review" | "native-sql-write-apply" => Self {
                native_sql_write_issue: Some(if sql_write_parameters_refused(input) {
                    crate::sql_write::Stop::InvalidParameters
                } else {
                    crate::sql_write::Stop::InvalidRequest
                }),
                ..Self::default()
            },
            "native-migration-review" | "native-migration-apply" => {
                Self { native_migration_issue: Some(crate::migration::Stop::InvalidRequest), ..Self::default() }
            }
            "native-import-inspect" | "native-import-preview" | "native-import-apply" => {
                Self { native_import_issue: Some(crate::import::ImportIssue::new("invalid_request")), ..Self::default() }
            }
            "native-data-transfer" => Self { native_data_transfer_issue: Some(crate::transfer::Stop::Issue("invalid_request")), ..Self::default() },
            "native-data-snapshot" | "native-data-scan" | "native-data-probe" => {
                Self { native_data_issue: Some(crate::data::DataIssue::InvalidRequest), ..Self::default() }
            }
            _ => Self::invalid(),
        }
    }

    pub fn read_issue(issue: Issue) -> Self {
        match issue {
            Issue::Ssh(ssh) => Self::ssh(ssh),
            issue => Self { native_read_issue: Some(issue), ..Self::default() },
        }
    }

    /// An SSH bastion failure: Go replies with the issue and its text for every operation.
    fn write_error(error: &crate::changes::WriteError, password: &str) -> Self {
        if error.denied && !error.outcome_unknown {
            return Self { policy_denied: true, error: Some(crate::policy::DENIED.into()), ..Self::default() };
        }
        match error.error.ssh() {
            Some(ssh) if !error.outcome_unknown => Self::ssh(ssh),
            _ => Self { error: Some(error.error.text(password)), change_outcome_unknown: error.outcome_unknown, ..Self::default() },
        }
    }

    fn ssh(issue: crate::ssh::SshIssue) -> Self {
        Self { ssh_issue: Some(issue), error: Some(issue.text().into()), ..Self::default() }
    }

    fn schema_error(error: &crate::schema::SchemaError, password: &str) -> Self {
        match error.ssh() {
            Some(ssh) => Self::ssh(ssh),
            None => Self { error: Some(error.text(password)), ..Self::default() },
        }
    }
}

pub async fn run(request: &Request) -> Reply {
    if request.source.is_cockroach() {
        return run_cockroach(request).await;
    }
    if request.source.engine == "clickhouse" {
        return run_clickhouse(request).await;
    }
    if request.source.engine == "duckdb" {
        return run_duckdb(request).await;
    }
    if request.source.engine == "redis" {
        return run_redis(request).await;
    }
    if request.source.engine == "mongodb" {
        return run_mongodb(request).await;
    }
    match request.operation.as_str() {
        "verify-profile" => match if request.source.engine == "mysql" {
            crate::mysql::verify_profile(&request.source).await
        } else if request.source.engine == "sqlserver" {
            crate::sqlserver::verify_profile(&request.source).await
        } else {
            crate::postgres::verify_profile(&request.source).await
        } {
            Ok(()) => Reply { profile_verified: true, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "connection-diagnostics" => match crate::sqlserver::diagnostics(&request.source).await {
            Ok(grid) => Reply { grid: Some(grid), ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "query" | "explain" => {
            let text = crate::postgres::QueryText {
                sql: request.sql.as_deref().unwrap_or_default(),
                cursor: request.sql_cursor,
                span: request.sql_span,
                parameters: request.parameters.as_ref(),
            };
            let plan = request.operation == "explain";
            if request.source.engine == "sqlserver" {
                return match crate::sqlserver::select(&request.source, text.sql, text.parameters, plan).await {
                    Ok(crate::sqlserver::SelectAnswer::Preview { grid, elapsed_ms }) => {
                        Reply { grid: Some(grid), query_elapsed_ms: Some(elapsed_ms), ..Reply::default() }
                    }
                    Ok(crate::sqlserver::SelectAnswer::Plan(grid)) => Reply { grid: Some(grid), ..Reply::default() },
                    Ok(crate::sqlserver::SelectAnswer::Required(names)) => Reply { required_parameters: Some(names), ..Reply::default() },
                    Err(issue) => Reply::read_issue(issue),
                };
            }
            let answer = if request.source.engine == "mysql" {
                crate::mysql::run_query(&request.source, &text, plan).await
            } else {
                crate::postgres::run_query(&request.source, &text, plan).await
            };
            match answer {
                Ok(crate::postgres::Answer::Preview { grid, elapsed_ms, span }) => {
                    Reply { grid: Some(grid), query_elapsed_ms: Some(elapsed_ms), sql_span: span, ..Reply::default() }
                }
                Ok(crate::postgres::Answer::Required { names, span }) => Reply { required_parameters: Some(names), sql_span: span, ..Reply::default() },
                Err(issue) => Reply::read_issue(issue),
            }
        }
        "native-query-script" => {
            let script = crate::script::ScriptRequest {
                sql: request.sql.as_deref().unwrap_or_default(),
                spans: request.sql_script.as_deref().unwrap_or_default(),
                parameters: request.parameters.as_ref(),
                row_limit: request.query_row_limit,
                timeout_seconds: request.query_timeout_seconds,
            };
            match crate::script::run(&request.source, &script).await {
                crate::script::Outcome::Results(results) => Reply { query_script: Some(results), ..Reply::default() },
                crate::script::Outcome::Required(names) => Reply { required_parameters: Some(names), ..Reply::default() },
                crate::script::Outcome::Issue(issue) => Reply { query_script_issue: Some(issue), ..Reply::default() },
            }
        }
        "diagnose-query" => match crate::diagnosis::diagnose(&request.source, request.sql.as_deref().unwrap_or_default()).await {
            Ok(diagnosis) => Reply { sql_diagnosis: Some(diagnosis), ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "session-activity" if request.source.engine == "mysql" => match crate::mysql::session_activity(&request.source).await {
            Ok(grid) => Reply { grid: Some(grid), ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "session-activity" | "native-postgres-session-activity" => {
            match crate::postgres::session_activity(&request.source, request.operation == "native-postgres-session-activity").await {
                Ok(grid) => Reply { grid: Some(grid), ..Reply::default() },
                Err(issue) => Reply::read_issue(issue),
            }
        }
        "plan" | "apply" if request.native_review.is_some() => {
            let (Some(object), Some(changes), Some(review)) = (&request.object, &request.changes, &request.native_review) else { return Reply::default() };
            let digest = request.reviewed_change_digest.as_deref().unwrap_or_default();
            crate::mysql_changes::run(request.operation == "apply", &request.source, object, changes, review, digest).await.map_or_else(
                |error| Reply::write_error(&error, &request.source.password),
                |plan| plan.map_or_else(Reply::default, |plan| Reply { updates: Some(plan.updates), change_digest: Some(plan.digest), ..Reply::default() }),
            )
        }
        "check-row-edits" => {
            let Some(object) = &request.object else { return Reply::default() };
            match crate::mysql_changes::check(&request.source, object).await {
                Ok(has_primary_key) => Reply { editable: true, has_primary_key: Some(has_primary_key), ..Reply::default() },
                Err(error) => Reply::write_error(&error, &request.source.password),
            }
        }
        "plan" | "apply" => crate::changes::run(
            request.operation == "apply",
            &request.source,
            request.object.as_ref(),
            request.changes.as_deref(),
            request.write_environment.as_deref(),
            request.reviewed_change_digest.as_deref(),
        )
        .await
        .map_or_else(
            |error| Reply::write_error(&error, &request.source.password),
            |plan| plan.map_or_else(Reply::default, |plan| Reply { updates: Some(plan.updates), change_digest: Some(plan.digest), ..Reply::default() }),
        ),
        "native-sql-write-review" | "native-sql-write-apply" => {
            let apply = request.operation == "native-sql-write-apply";
            let parameters = request.parameters.as_ref();
            match crate::sql_write::run(apply, &request.source, request.object.as_ref(), request.sql.as_deref(), parameters, request.native_sql_write.as_ref())
                .await
            {
                crate::sql_write::Outcome::Receipt(receipt) => Reply { native_sql_write: Some(receipt), ..Reply::default() },
                crate::sql_write::Outcome::Required(names) => Reply { required_parameters: Some(names), ..Reply::default() },
                crate::sql_write::Outcome::Stopped(crate::sql_write::Stop::Denied) => {
                    Reply { policy_denied: true, error: Some(crate::policy::DENIED.into()), ..Reply::default() }
                }
                crate::sql_write::Outcome::Stopped(stop) => {
                    Reply { native_sql_write_issue: Some(stop), change_outcome_unknown: stop == crate::sql_write::Stop::CommitUnconfirmed, ..Reply::default() }
                }
            }
        }
        "native-data-transfer" => {
            let input = request.native_data_transfer.as_ref().expect("covered");
            match crate::transfer::run(&request.source, request.object.as_ref(), input).await {
                Ok(receipt) => Reply { native_data_transfer: Some(receipt), ..Reply::default() },
                Err(crate::transfer::Stop::Denied) => Reply { policy_denied: true, error: Some(crate::policy::DENIED.into()), ..Reply::default() },
                Err(stop) => Reply { native_data_transfer_issue: Some(stop), change_outcome_unknown: stop.outcome_unknown(), ..Reply::default() },
            }
        }
        "native-import-inspect" | "native-import-preview" | "native-import-apply" => {
            match crate::import::run(&request.operation, &request.source, request.object.as_ref(), request.native_import.as_ref()).await {
                Ok(receipt) => Reply { native_import: Some(receipt), ..Reply::default() },
                Err(crate::import::Stop::Denied) => Reply { policy_denied: true, error: Some(crate::policy::DENIED.into()), ..Reply::default() },
                Err(crate::import::Stop::Issue(issue)) => {
                    Reply { native_import_issue: Some(issue), change_outcome_unknown: issue.outcome_unknown(), ..Reply::default() }
                }
            }
        }
        "native-migration-review" | "native-migration-apply" => {
            let apply = request.operation == "native-migration-apply";
            match crate::migration::run(apply, &request.source, request.native_migration.as_ref()).await {
                Ok(receipt) => Reply { native_migration: Some(receipt), ..Reply::default() },
                Err(crate::migration::Stop::Denied) => Reply { policy_denied: true, error: Some(crate::policy::DENIED.into()), ..Reply::default() },
                Err(stop) => {
                    Reply { native_migration_issue: Some(stop), change_outcome_unknown: stop == crate::migration::Stop::CommitUnconfirmed, ..Reply::default() }
                }
            }
        }
        "relation-structure" if request.source.engine == "sqlserver" => {
            match crate::sqlserver::relation_structure(&request.source, &request.object.clone().unwrap_or_default()).await {
                Ok(structure) => Reply { structure: Some(structure), ..Reply::default() },
                Err(issue) => Reply::read_issue(issue),
            }
        }
        "object-relationships" if request.source.engine == "sqlserver" => {
            match crate::sqlserver::object_relationships(&request.source, &request.object.clone().unwrap_or_default()).await {
                Ok(snapshot) => Reply { snapshot: Some(snapshot), ..Reply::default() },
                Err(issue) => Reply::read_issue(issue),
            }
        }
        "relation-structure" => match if request.source.engine == "mysql" {
            crate::structure::relation_structure_mysql(&request.source, &request.object.clone().unwrap_or_default()).await
        } else {
            crate::structure::relation_structure(&request.source, &request.object.clone().unwrap_or_default()).await
        } {
            Ok(structure) => Reply { structure: Some(structure), ..Reply::default() },
            Err(error) => Reply::schema_error(&error, &request.source.password),
        },
        "object-relationships" => match crate::schema::object_relationships(&request.source, &request.object.clone().unwrap_or_default()).await {
            Ok(snapshot) => Reply { snapshot: Some(snapshot), ..Reply::default() },
            Err(error) => Reply::schema_error(&error, &request.source.password),
        },
        "sql-catalog" => match if request.source.engine == "mysql" {
            crate::mysql::sql_catalog(&request.source, &request.object.clone().unwrap_or_default()).await
        } else if request.source.engine == "sqlserver" {
            crate::sqlserver::sql_catalog(&request.source, &request.object.clone().unwrap_or_default()).await
        } else {
            crate::sql_catalog::sql_catalog(&request.source, &request.object.clone().unwrap_or_default()).await
        } {
            Ok(catalog) => Reply { sql_catalog: Some(catalog), ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "objects" => match if request.source.engine == "mysql" {
            crate::mysql::list_objects(&request.source).await.map(|(objects, more)| (objects, more, Vec::new()))
        } else if request.source.engine == "sqlserver" {
            crate::sqlserver::objects(&request.source).await.map(|(objects, more)| (objects, more, Vec::new()))
        } else {
            crate::browse::list_objects(&request.source).await
        } {
            Ok((objects, more_objects, timescale_objects)) => Reply { objects, more_objects, timescale_objects, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "lookup-object" => {
            let object = request.object.clone().unwrap_or_default();
            match if request.source.engine == "mysql" {
                crate::mysql::lookup_object(&request.source, &object).await
            } else if request.source.engine == "sqlserver" {
                crate::sqlserver::lookup_object(&request.source, &object).await
            } else {
                crate::browse::lookup_object(&request.source, &object).await
            } {
                Ok(objects) => Reply { objects, ..Reply::default() },
                Err(issue) => Reply::read_issue(issue),
            }
        }
        "search-objects" => {
            let search = request.object_search.clone().unwrap_or_default();
            match if request.source.engine == "mysql" {
                crate::mysql::search_objects(&request.source, &search).await
            } else if request.source.engine == "sqlserver" {
                crate::sqlserver::search_objects(&request.source, &search).await
            } else {
                crate::browse::search_objects(&request.source, &search).await
            } {
                Ok((objects, more_objects)) => Reply { objects, more_objects, ..Reply::default() },
                Err(issue) => Reply::read_issue(issue),
            }
        }
        "open-object" => {
            let object = request.object.clone().unwrap_or_default();
            match if request.source.engine == "mysql" {
                crate::mysql::open_object(&request.source, &object, request.browse.as_ref()).await.map(|grid| (grid, None))
            } else if request.source.engine == "sqlserver" {
                crate::sqlserver::open_object(&request.source, &object, request.browse.as_ref()).await.map(|grid| (grid, None))
            } else {
                crate::browse::open_object(&request.source, &object, request.browse.as_ref()).await
            } {
                Ok((grid, time_order)) => Reply { grid: Some(grid), time_order, ..Reply::default() },
                Err(issue) => Reply::read_issue(issue),
            }
        }
        "native-schema-names" if request.source.engine == "sqlserver" => match crate::sqlserver::schema_names(&request.source).await {
            Ok(names) => Reply { schema_names: Some(names), ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "native-schema-names" => match crate::schema::schema_names(&request.source).await {
            Ok(names) => Reply { schema_names: Some(names), ..Reply::default() },
            Err(error) => Reply::schema_error(&error, &request.source.password),
        },
        "native-schema-snapshot" if request.source.engine == "sqlserver" => {
            match crate::sqlserver_schema::schema_snapshot(&request.source, request.schema_name.as_deref().unwrap_or_default()).await {
                Ok(snapshot) => Reply { snapshot: Some(snapshot), ..Reply::default() },
                Err(crate::sqlserver_schema::SnapshotError::Issue(issue)) => Reply::read_issue(issue),
                Err(crate::sqlserver_schema::SnapshotError::Schema(error)) => Reply::schema_error(&error, &request.source.password),
            }
        }
        "native-schema-snapshot" => match crate::schema::schema_snapshot(&request.source, request.schema_name.as_deref().unwrap_or_default()).await {
            Ok(snapshot) => Reply { snapshot: Some(snapshot), ..Reply::default() },
            Err(error) => Reply::schema_error(&error, &request.source.password),
        },
        "native-data-scan" | "native-data-probe" => {
            let object = request.object.clone().unwrap_or_default();
            let reply = match (&request.native_data_scan, &request.native_data_probe) {
                (Some(input), _) => {
                    crate::data_scan::scan(&request.source, &object, input).await.map(|scan| Reply { native_data_scan: Some(scan), ..Reply::default() })
                }
                (_, Some(input)) => {
                    crate::data_scan::probe(&request.source, &object, input).await.map(|probe| Reply { native_data_probe: Some(probe), ..Reply::default() })
                }
                (None, None) => Err(crate::data::DataIssue::InvalidRequest),
            };
            reply.unwrap_or_else(|issue| Reply { native_data_issue: Some(issue), ..Reply::default() })
        }
        "native-data-snapshot" => {
            let object = request.object.clone().unwrap_or_default();
            match crate::data::data_snapshot(&request.source, &object).await {
                Ok(snapshot) => Reply { native_data_snapshot: Some(snapshot), ..Reply::default() },
                Err(issue) => Reply { native_data_issue: Some(issue), ..Reply::default() },
            }
        }
        _ => Reply::read_issue(Issue::Failed),
    }
}

/// The operations admitted for CockroachDB (`Request::native_cockroach`), each named here rather than left to the
/// PostgreSQL branches of [`run`], so no operation reaches CockroachDB without being chosen for it. They run the
/// PostgreSQL session code, which reads `Source::is_cockroach` wherever CockroachDB needs its own SQL. Exports are
/// answered by `Request::export`.
async fn run_cockroach(request: &Request) -> Reply {
    let source = &request.source;
    let object = || request.object.clone().unwrap_or_default();
    match request.operation.as_str() {
        "verify-profile" => match crate::postgres::verify_profile(source).await {
            Ok(()) => Reply { profile_verified: true, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "query" | "explain" => {
            let text = crate::postgres::QueryText {
                sql: request.sql.as_deref().unwrap_or_default(),
                cursor: request.sql_cursor,
                span: request.sql_span,
                parameters: request.parameters.as_ref(),
            };
            match crate::postgres::run_query(source, &text, request.operation == "explain").await {
                Ok(crate::postgres::Answer::Preview { grid, elapsed_ms, span }) => {
                    Reply { grid: Some(grid), query_elapsed_ms: Some(elapsed_ms), sql_span: span, ..Reply::default() }
                }
                Ok(crate::postgres::Answer::Required { names, span }) => Reply { required_parameters: Some(names), sql_span: span, ..Reply::default() },
                Err(issue) => Reply::read_issue(issue),
            }
        }
        "objects" => match crate::browse::list_objects(source).await {
            Ok((objects, more_objects, _)) => Reply { objects, more_objects, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "lookup-object" => match crate::browse::lookup_object(source, &object()).await {
            Ok(objects) => Reply { objects, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "search-objects" => match crate::browse::search_objects(source, &request.object_search.clone().unwrap_or_default()).await {
            Ok((objects, more_objects)) => Reply { objects, more_objects, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "open-object" => match crate::browse::open_object(source, &object(), request.browse.as_ref()).await {
            Ok((grid, _)) => Reply { grid: Some(grid), ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "relation-structure" => match crate::structure::relation_structure(source, &object()).await {
            Ok(structure) => Reply { structure: Some(structure), ..Reply::default() },
            Err(error) => Reply::schema_error(&error, &source.password),
        },
        "object-relationships" => match crate::schema::object_relationships(source, &object()).await {
            Ok(snapshot) => Reply { snapshot: Some(snapshot), ..Reply::default() },
            Err(error) => Reply::schema_error(&error, &source.password),
        },
        "sql-catalog" => match crate::sql_catalog::sql_catalog(source, &object()).await {
            Ok(catalog) => Reply { sql_catalog: Some(catalog), ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        // `covered` admits nothing else for CockroachDB.
        _ => Reply::invalid(),
    }
}

/// The operations admitted for ClickHouse (`Request::native_clickhouse`), each answered by `clickhouse.rs` and never by
/// another engine's code. Exports are answered by `Request::export`.
async fn run_clickhouse(request: &Request) -> Reply {
    let source = &request.source;
    let object = || request.object.clone().unwrap_or_default();
    match request.operation.as_str() {
        "verify-profile" => match crate::clickhouse::verify_profile(source).await {
            Ok(()) => Reply { profile_verified: true, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "query" | "explain" => {
            let text = crate::postgres::QueryText {
                sql: request.sql.as_deref().unwrap_or_default(),
                cursor: request.sql_cursor,
                span: request.sql_span,
                parameters: request.parameters.as_ref(),
            };
            match crate::clickhouse::run_query(source, &text, request.operation == "explain").await {
                Ok(crate::postgres::Answer::Preview { grid, elapsed_ms, span }) => {
                    Reply { grid: Some(grid), query_elapsed_ms: Some(elapsed_ms), sql_span: span, ..Reply::default() }
                }
                Ok(crate::postgres::Answer::Required { names, span }) => Reply { required_parameters: Some(names), sql_span: span, ..Reply::default() },
                Err(issue) => Reply::read_issue(issue),
            }
        }
        "objects" => match crate::clickhouse::list_objects(source).await {
            Ok((objects, more_objects)) => Reply { objects, more_objects, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "lookup-object" => match crate::clickhouse::lookup_object(source, &object()).await {
            Ok(objects) => Reply { objects, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "search-objects" => match crate::clickhouse::search_objects(source, &request.object_search.clone().unwrap_or_default()).await {
            Ok((objects, more_objects)) => Reply { objects, more_objects, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "open-object" => match crate::clickhouse::open_object(source, &object(), request.browse.as_ref()).await {
            Ok(grid) => Reply { grid: Some(grid), ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "relation-structure" => match crate::clickhouse::relation_structure(source, &object()).await {
            Ok(structure) => Reply { structure: Some(structure), ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "sql-catalog" => match crate::clickhouse::sql_catalog(source, &object()).await {
            Ok(catalog) => Reply { sql_catalog: Some(catalog), ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        // `covered` admits nothing else for ClickHouse.
        _ => Reply::invalid(),
    }
}

/// The operations admitted for DuckDB (`Request::native_duckdb`), each answered by `duckdb.rs` and never by another
/// engine's code. Exports are answered by `Request::export`.
async fn run_duckdb(request: &Request) -> Reply {
    let source = &request.source;
    let object = || request.object.clone().unwrap_or_default();
    match request.operation.as_str() {
        "verify-profile" => match crate::duckdb::verify_profile(source).await {
            Ok(()) => Reply { profile_verified: true, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "query" | "explain" => {
            let text = crate::postgres::QueryText {
                sql: request.sql.as_deref().unwrap_or_default(),
                cursor: request.sql_cursor,
                span: request.sql_span,
                parameters: request.parameters.as_ref(),
            };
            match crate::duckdb::run_query(source, &text, request.operation == "explain").await {
                Ok(crate::postgres::Answer::Preview { grid, elapsed_ms, span }) => {
                    Reply { grid: Some(grid), query_elapsed_ms: Some(elapsed_ms), sql_span: span, ..Reply::default() }
                }
                Ok(crate::postgres::Answer::Required { names, span }) => Reply { required_parameters: Some(names), sql_span: span, ..Reply::default() },
                Err(issue) => Reply::read_issue(issue),
            }
        }
        "objects" => match crate::duckdb::list_objects(source).await {
            Ok((objects, more_objects)) => Reply { objects, more_objects, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "lookup-object" => match crate::duckdb::lookup_object(source, &object()).await {
            Ok(objects) => Reply { objects, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "search-objects" => match crate::duckdb::search_objects(source, &request.object_search.clone().unwrap_or_default()).await {
            Ok((objects, more_objects)) => Reply { objects, more_objects, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "open-object" => match crate::duckdb::open_object(source, &object(), request.browse.as_ref()).await {
            Ok(grid) => Reply { grid: Some(grid), ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "relation-structure" => match crate::duckdb::relation_structure(source, &object()).await {
            Ok(structure) => Reply { structure: Some(structure), ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "sql-catalog" => match crate::duckdb::sql_catalog(source, &object()).await {
            Ok(catalog) => Reply { sql_catalog: Some(catalog), ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        // `covered` admits nothing else for DuckDB.
        _ => Reply::invalid(),
    }
}

/// The operations admitted for Redis (`Request::native_redis`), each answered by `redis.rs` and never by another
/// engine's code. Exports are answered by `Request::export`.
async fn run_redis(request: &Request) -> Reply {
    let source = &request.source;
    let object = || request.object.clone().unwrap_or_default();
    match request.operation.as_str() {
        "verify-profile" => match crate::redis::verify_profile(source).await {
            Ok(()) => Reply { profile_verified: true, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "query" => {
            let text = crate::postgres::QueryText {
                sql: request.sql.as_deref().unwrap_or_default(),
                cursor: request.sql_cursor,
                span: request.sql_span,
                parameters: request.parameters.as_ref(),
            };
            match crate::redis::run_query(source, &text, false).await {
                Ok(crate::postgres::Answer::Preview { grid, elapsed_ms, span }) => {
                    Reply { grid: Some(grid), query_elapsed_ms: Some(elapsed_ms), sql_span: span, ..Reply::default() }
                }
                // Redis has no parameters to ask for.
                Ok(crate::postgres::Answer::Required { .. }) => Reply::read_issue(Issue::Failed),
                Err(issue) => Reply::read_issue(issue),
            }
        }
        "objects" => match crate::redis::list_objects(source).await {
            Ok((objects, more_objects)) => Reply { objects, more_objects, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "lookup-object" => match crate::redis::lookup_object(source, &object()).await {
            Ok(objects) => Reply { objects, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "search-objects" => match crate::redis::search_objects(source, &request.object_search.clone().unwrap_or_default()).await {
            Ok((objects, more_objects)) => Reply { objects, more_objects, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "open-object" => match crate::redis::open_object(source, &object(), request.browse.as_ref()).await {
            Ok(grid) => Reply { grid: Some(grid), ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "relation-structure" => match crate::redis::relation_structure(source, &object()).await {
            Ok(structure) => Reply { structure: Some(structure), ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        // `covered` admits nothing else for Redis.
        _ => Reply::invalid(),
    }
}

async fn run_mongodb(request: &Request) -> Reply {
    let source = &request.source;
    let object = || request.object.clone().unwrap_or_default();
    match request.operation.as_str() {
        "verify-profile" => match crate::mongo::verify_profile(source).await {
            Ok(()) => Reply { profile_verified: true, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "query" | "explain" => {
            let text = crate::postgres::QueryText {
                sql: request.sql.as_deref().unwrap_or_default(),
                cursor: request.sql_cursor,
                span: request.sql_span,
                parameters: request.parameters.as_ref(),
            };
            match crate::mongo::run_query(source, &text, request.operation == "explain").await {
                Ok(crate::postgres::Answer::Preview { grid, elapsed_ms, span }) => {
                    Reply { grid: Some(grid), query_elapsed_ms: Some(elapsed_ms), sql_span: span, ..Reply::default() }
                }
                // The console has no parameters to ask for.
                Ok(crate::postgres::Answer::Required { .. }) => Reply::read_issue(Issue::Failed),
                Err(issue) => Reply::read_issue(issue),
            }
        }
        "objects" => match crate::mongo::list_objects(source).await {
            Ok((objects, more_objects)) => Reply { objects, more_objects, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "lookup-object" => match crate::mongo::lookup_object(source, &object()).await {
            Ok(objects) => Reply { objects, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "search-objects" => match crate::mongo::search_objects(source, &request.object_search.clone().unwrap_or_default()).await {
            Ok((objects, more_objects)) => Reply { objects, more_objects, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "open-object" => match crate::mongo::open_object(source, &object(), request.browse.as_ref()).await {
            Ok((grid, time_order)) => Reply { grid: Some(grid), time_order, ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        "relation-structure" => match crate::mongo::relation_structure(source, &object()).await {
            Ok(structure) => Reply { structure: Some(structure), ..Reply::default() },
            Err(issue) => Reply::read_issue(issue),
        },
        // `covered` admits nothing else for MongoDB.
        _ => Reply::invalid(),
    }
}

/// Go's strict request objects (`decodeUniqueJSONObject` with `decodeRestoreValue`): each key once and no null
/// value, in the request and in its connection.
/// Whether `input` is JSON without repeated keys or nulls at any depth.
pub(crate) fn strict_deep(input: &[u8]) -> bool {
    strict::deep(input)
}

mod strict {
    use std::collections::HashSet;
    use std::fmt;

    use serde::de::{self, Deserializer, IgnoredAny, MapAccess, Visitor};

    /// A SQL Server request as Go's strict decoders read it: `operation`, `source` and the operation's `fields`, the
    /// source with only the fields Go knows, and a non-empty `parameters` object whose values have only `kind` and
    /// `text`.
    pub fn sqlserver(input: &[u8], fields: &[&str]) -> bool {
        const SOURCE: [&str; 14] = [
            "engine",
            "path",
            "host",
            "port",
            "database",
            "user",
            "password",
            "local_plaintext",
            "ca_certificate_pem",
            "client_certificate_pem",
            "client_private_key_pem",
            "mysql_session_time_zone",
            "read_only",
            "ssh_bastion",
        ];
        let Ok(serde_json::Value::Object(request)) = serde_json::from_slice::<serde_json::Value>(input) else { return false };
        if !deep(input) || !request.keys().all(|key| key == "operation" || key == "source" || fields.contains(&key.as_str())) {
            return false;
        }
        // A time zone is only for MySQL sources.
        let source_valid = request
            .get("source")
            .and_then(serde_json::Value::as_object)
            .is_some_and(|source| source.keys().all(|key| SOURCE.contains(&key.as_str())) && !source.contains_key("mysql_session_time_zone"));
        let parameters_valid = match request.get("parameters") {
            None => true,
            Some(serde_json::Value::Object(values)) => {
                crate::parameters::valid_script_names(values.keys())
                    && values.values().all(|value| value.as_object().is_some_and(|value| value.keys().all(|key| key == "kind" || key == "text")))
            }
            Some(_) => false,
        };
        source_valid && parameters_valid
    }

    /// Whether `input` is an object with each key once and no null at any depth.
    pub fn deep(input: &[u8]) -> bool {
        let mut deserializer = serde_json::Deserializer::from_slice(input);
        deserializer.deserialize_map(Deep).is_ok() && deserializer.end().is_ok()
    }

    struct Deep;

    impl<'de> Visitor<'de> for Deep {
        type Value = ();

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("a value other than null")
        }

        fn visit_bool<E>(self, _: bool) -> Result<(), E> {
            Ok(())
        }

        fn visit_i64<E>(self, _: i64) -> Result<(), E> {
            Ok(())
        }

        fn visit_u64<E>(self, _: u64) -> Result<(), E> {
            Ok(())
        }

        fn visit_f64<E>(self, _: f64) -> Result<(), E> {
            Ok(())
        }

        fn visit_str<E>(self, _: &str) -> Result<(), E> {
            Ok(())
        }

        fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            while seq.next_element_seed(DeepSeed)?.is_some() {}
            Ok(())
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            let mut seen = HashSet::new();
            while let Some(key) = map.next_key::<String>()? {
                if !seen.insert(key) {
                    return Err(de::Error::custom("repeated key"));
                }
                map.next_value_seed(DeepSeed)?;
            }
            Ok(())
        }
    }

    struct DeepSeed;

    impl<'de> de::DeserializeSeed<'de> for DeepSeed {
        type Value = ();

        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            deserializer.deserialize_any(Deep)
        }
    }

    /// Whether `input` is such an object.
    pub fn object(input: &[u8]) -> bool {
        let mut deserializer = serde_json::Deserializer::from_slice(input);
        deserializer.deserialize_map(Strict { nested: true }).is_ok() && deserializer.end().is_ok()
    }

    struct Strict {
        nested: bool,
    }

    impl<'de> Visitor<'de> for Strict {
        type Value = ();

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("an object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
            let mut seen = HashSet::new();
            while let Some(key) = map.next_key::<String>()? {
                if !seen.insert(key.clone()) {
                    return Err(de::Error::custom("repeated key"));
                }
                if self.nested && key == "source" {
                    map.next_value_seed(Seed)?;
                } else {
                    map.next_value_seed(NotNull)?;
                }
            }
            Ok(())
        }
    }

    /// The connection object.
    struct Seed;

    impl<'de> de::DeserializeSeed<'de> for Seed {
        type Value = ();

        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            deserializer.deserialize_map(Strict { nested: false })
        }
    }

    /// Any value but null.
    struct NotNull;

    impl<'de> de::DeserializeSeed<'de> for NotNull {
        type Value = ();

        fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
            match deserializer.deserialize_option(Present)? {
                true => Ok(()),
                false => Err(de::Error::custom("null")),
            }
        }
    }

    struct Present;

    impl<'de> Visitor<'de> for Present {
        type Value = bool;

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("a value")
        }

        fn visit_none<E>(self) -> Result<bool, E> {
            Ok(false)
        }

        fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<bool, D::Error> {
            IgnoredAny::deserialize(deserializer)?;
            Ok(true)
        }
    }

    use serde::Deserialize;

    #[cfg(test)]
    #[test]
    fn go_strict_objects() {
        assert!(object(br#"{"operation":"x","source":{"engine":"postgres","port":1},"sql":"SELECT 1"}"#));
        assert!(!object(br#"{"operation":"x","sql":"a","sql":"b"}"#));
        assert!(!object(br#"{"operation":"x","sql":null}"#));
        assert!(!object(br#"{"operation":"x","source":{"engine":"a","engine":"b"}}"#));
        assert!(!object(br#"{"operation":"x","source":{"password":null}}"#));
        assert!(!object(br#"{"operation":"x","source":null}"#));
        assert!(!object(br#"{"operation":"x"} {}"#));
        assert!(deep(br#"{"a":[{"b":1,"c":"d"}],"e":{"f":true,"g":1.5}}"#));
        assert!(!deep(br#"{"a":[{"b":1,"b":2}]}"#));
        assert!(!deep(br#"{"a":[null]}"#));
        assert!(!deep(br#"{"a":{"b":{"c":null}}}"#));
        assert!(!deep(br#"[]"#));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = r#""source":{"engine":"postgres","host":"db.example","port":5432,"database":"app","user":"u","password":"p","read_only":true}"#;

    /// CockroachDB answers exactly the reads verified against it, and only over a read-only direct TLS connection:
    /// each refused request below is one the PostgreSQL engine accepts, so only the engine refuses it.
    #[test]
    fn cockroach_answers_only_its_verified_reads() {
        let cockroach = SOURCE.replace("\"engine\":\"postgres\"", "\"engine\":\"cockroach\"");
        let writable = |source: &str| source.replace("\"read_only\":true", "\"read_only\":false");
        let table = r#""object":{"schema":"public","name":"t","kind":"table"}"#;
        let body = |operation: &str, source: &str, extra: &str| format!(r#"{{"operation":"{operation}",{source}{extra}}}"#);
        let parses = |operation: &str, source: &str, extra: &str| Request::parse(operation, body(operation, source, extra).as_bytes()).is_some();
        let object = format!(",{table}");
        let admitted: [(&str, &str); 12] = [
            ("verify-profile", ""),
            ("objects", ""),
            ("query", r#","sql":"SELECT 1""#),
            ("explain", r#","sql":"SELECT 1""#),
            ("lookup-object", &object),
            ("search-objects", r#","object_search":{"query":"t","schema":null,"after":null}"#),
            ("open-object", &object),
            ("relation-structure", &object),
            ("object-relationships", &object),
            ("sql-catalog", ""),
            ("native-export-csv", &object),
            ("native-export-jsonl", r#","sql":"SELECT 1""#),
        ];
        for (operation, extra) in admitted {
            assert!(parses(operation, &cockroach, extra), "{operation}");
            // Writes, SSH hops, client certificates and plaintext were not verified against CockroachDB.
            for (from, to) in [
                ("\"read_only\":true", "\"read_only\":false"),
                ("\"read_only\":true", "\"read_only\":true,\"ssh_bastion\":\"jump\""),
                ("\"read_only\":true", "\"read_only\":true,\"client_certificate_pem\":\"x\""),
                ("\"read_only\":true", "\"read_only\":true,\"local_plaintext\":true"),
            ] {
                assert!(!parses(operation, &cockroach.replace(from, to), extra), "{operation} {to}");
            }
        }
        let refused: [(&str, String, &str); 14] = [
            ("native-schema-names", cockroach.clone(), ""),
            ("native-schema-snapshot", cockroach.clone(), r#","schema_name":"public""#),
            ("native-data-snapshot", cockroach.clone(), &object),
            ("native-data-scan", cockroach.clone(), r#","object":{"schema":"public","name":"t","kind":"table"},"native_data_scan":{"limit":1}"#),
            ("native-query-script", cockroach.clone(), r#","sql":"SELECT 1","sql_script":[{"start":0,"end":8}]"#),
            ("diagnose-query", cockroach.clone(), r#","sql":"SELECT 1""#),
            ("session-activity", cockroach.clone(), ""),
            ("native-postgres-session-activity", cockroach.clone(), ""),
            ("connection-diagnostics", cockroach.clone(), ""),
            ("plan", writable(&cockroach), r#","object":{"schema":"public","name":"t","kind":"table"},"changes":[],"write_environment":"development""#),
            ("apply", writable(&cockroach), r#","object":{"schema":"public","name":"t","kind":"table"},"changes":[],"write_environment":"development""#),
            ("native-sql-write-review", writable(&cockroach), r#","sql":"DELETE FROM t""#),
            ("native-sql-write-review", cockroach.clone(), r#","sql":"DELETE FROM t""#),
            ("query", cockroach.clone(), r#","sql":"SELECT 1; SELECT 2","sql_cursor":1"#),
        ];
        for (operation, source, extra) in refused {
            assert!(!parses(operation, &source, extra), "{operation}");
            // `connection-diagnostics` is SQL Server's alone; every other request is one PostgreSQL answers.
            let postgres = source.replace("\"engine\":\"cockroach\"", "\"engine\":\"postgres\"");
            assert_eq!(parses(operation, &postgres, extra), operation != "connection-diagnostics", "{operation}");
        }
    }

    /// DuckDB answers exactly its reads, and only for a read-only file connection without any server setting.
    #[test]
    fn redis_answers_only_its_reads() {
        let redis = r#""source":{"engine":"redis","host":"cache.example","port":6379,"database":"0","user":"default","password":"p","read_only":true}"#;
        let body = |operation: &str, source: &str, extra: &str| format!(r#"{{"operation":"{operation}",{source}{extra}}}"#);
        let parses = |operation: &str, source: &str, extra: &str| Request::parse(operation, body(operation, source, extra).as_bytes()).is_some();
        let key = r#","object":{"schema":"0","name":"user:1","kind":"hash"}"#;
        let admitted: [(&str, &str); 10] = [
            ("verify-profile", ""),
            ("objects", ""),
            ("query", r#","sql":"HGETALL user:1""#),
            ("lookup-object", r#","object":{"schema":"0","name":"user:1","kind":""}"#),
            ("search-objects", r#","object_search":{"query":"user","schema":null,"after":null}"#),
            ("open-object", key),
            ("open-object", r#","object":{"schema":"0","name":"user:1","kind":"hash"},"browse":{"filters":[],"sorts":[],"page":2}"#),
            ("relation-structure", key),
            ("native-export-csv", key),
            ("native-export-jsonl", r#","sql":"HGETALL user:1""#),
        ];
        for (operation, extra) in admitted {
            assert!(parses(operation, redis, extra), "{operation} {extra}");
            // Writes, SSH hops, client certificates and plaintext were not verified against Redis.
            for (from, to) in [
                ("\"read_only\":true", "\"read_only\":false"),
                ("\"read_only\":true", "\"read_only\":true,\"ssh_bastion\":\"jump\""),
                ("\"read_only\":true", "\"read_only\":true,\"client_certificate_pem\":\"x\""),
                ("\"read_only\":true", "\"read_only\":true,\"local_plaintext\":true"),
                ("\"read_only\":true", "\"read_only\":true,\"mysql_session_time_zone\":\"+00:00\""),
            ] {
                assert!(!parses(operation, &redis.replace(from, to), extra), "{operation} {to}");
            }
        }
        let writable = redis.replace("\"read_only\":true", "\"read_only\":false");
        let refused: [(&str, &str, &str); 19] = [
            // Redis has no plan, completion catalog, relationships, scripts or session views.
            ("explain", redis, r#","sql":"GET k""#),
            ("sql-catalog", redis, ""),
            ("object-relationships", redis, key),
            ("native-schema-names", redis, ""),
            ("native-schema-snapshot", redis, r#","schema_name":"0""#),
            ("native-data-snapshot", redis, key),
            ("native-data-scan", redis, r#","object":{"schema":"0","name":"k","kind":"hash"},"native_data_scan":{"limit":1}"#),
            ("native-query-script", redis, r#","sql":"GET k","sql_script":[{"start":0,"end":5}]"#),
            ("diagnose-query", redis, r#","sql":"GET k""#),
            ("session-activity", redis, ""),
            ("connection-diagnostics", redis, ""),
            ("plan", &writable, r#","object":{"schema":"0","name":"k","kind":"hash"},"changes":[],"write_environment":"development""#),
            ("native-sql-write-review", &writable, r#","sql":"SET k v""#),
            // No parameters, cursors or statement spans.
            ("query", redis, r#","sql":"GET k","parameters":{"a":{"kind":"text","text":"x"}}"#),
            ("query", redis, r#","sql":"GET k","sql_cursor":1"#),
            ("query", redis, r#","sql":"GET k","sql_span":{"start":0,"end":5}"#),
            ("native-export-csv", redis, r#","sql":"GET k","parameters":{"a":{"kind":"text","text":"x"}}"#),
            // A search names its text.
            ("search-objects", redis, ""),
            ("query", redis, ""),
        ];
        for (operation, source, extra) in refused {
            assert!(!parses(operation, source, extra), "{operation} {extra}");
        }
    }

    #[test]
    fn mongodb_answers_only_its_reads() {
        let mongodb = r#""source":{"engine":"mongodb","host":"db.example","port":27017,"database":"admin","user":"reader","password":"p","read_only":true}"#;
        let body = |operation: &str, source: &str, extra: &str| format!(r#"{{"operation":"{operation}",{source}{extra}}}"#);
        let parses = |operation: &str, source: &str, extra: &str| Request::parse(operation, body(operation, source, extra).as_bytes()).is_some();
        let collection = r#","object":{"schema":"app","name":"people","kind":"collection"}"#;
        let filtered = r#","object":{"schema":"app","name":"people","kind":"collection"},"browse":{"filters":[],"sorts":[{"column":"age","descending":true}],"page":0,"search":"{\"age\": 1}"}"#;
        let admitted: [(&str, &str); 13] = [
            ("verify-profile", ""),
            ("objects", ""),
            ("query", r#","sql":"db.people.find({})""#),
            ("explain", r#","sql":"db.people.find({})""#),
            ("lookup-object", r#","object":{"schema":"app","name":"people","kind":""}"#),
            ("search-objects", r#","object_search":{"query":"peo","schema":null,"after":null}"#),
            ("open-object", collection),
            (
                "open-object",
                r#","object":{"schema":"app","name":"people","kind":"collection"},"browse":{"filters":[],"sorts":[],"page":2,"after":{"time":"1","skip":0}}"#,
            ),
            ("open-object", filtered),
            ("relation-structure", collection),
            ("native-export-csv", collection),
            ("native-export-csv", filtered),
            ("native-export-jsonl", r#","sql":"db.people.find({})""#),
        ];
        for (operation, extra) in admitted {
            assert!(parses(operation, mongodb, extra), "{operation} {extra}");
            // Writes, SSH hops, client certificates and plaintext were not verified against MongoDB.
            for (from, to) in [
                ("\"read_only\":true", "\"read_only\":false"),
                ("\"read_only\":true", "\"read_only\":true,\"ssh_bastion\":\"jump\""),
                ("\"read_only\":true", "\"read_only\":true,\"client_certificate_pem\":\"x\""),
                ("\"read_only\":true", "\"read_only\":true,\"local_plaintext\":true"),
                ("\"read_only\":true", "\"read_only\":true,\"mysql_session_time_zone\":\"+00:00\""),
            ] {
                assert!(!parses(operation, &mongodb.replace(from, to), extra), "{operation} {to}");
            }
        }
        let writable = mongodb.replace("\"read_only\":true", "\"read_only\":false");
        let refused: [(&str, &str, &str); 20] = [
            // MongoDB has no completion catalog, relationships, scripts, snapshots or session views here.
            ("sql-catalog", mongodb, ""),
            ("object-relationships", mongodb, collection),
            ("native-schema-names", mongodb, ""),
            ("native-schema-snapshot", mongodb, r#","schema_name":"app""#),
            ("native-data-snapshot", mongodb, collection),
            ("native-data-scan", mongodb, r#","object":{"schema":"app","name":"people","kind":"collection"},"native_data_scan":{"limit":1}"#),
            ("native-query-script", mongodb, r#","sql":"db.c.find()","sql_script":[{"start":0,"end":11}]"#),
            ("diagnose-query", mongodb, r#","sql":"db.c.find()""#),
            ("session-activity", mongodb, ""),
            ("connection-diagnostics", mongodb, ""),
            ("native-data-transfer", mongodb, ""),
            ("plan", &writable, r#","object":{"schema":"app","name":"people","kind":"collection"},"changes":[],"write_environment":"development""#),
            ("native-sql-write-review", &writable, r#","sql":"db.c.insertOne({})""#),
            // No parameters, cursors or statement spans.
            ("query", mongodb, r#","sql":"db.c.find()","parameters":{"a":{"kind":"text","text":"x"}}"#),
            ("query", mongodb, r#","sql":"db.c.find()","sql_cursor":1"#),
            ("explain", mongodb, r#","sql":"db.c.find()","sql_span":{"start":0,"end":11}"#),
            ("native-export-jsonl", mongodb, r#","sql":"db.c.find()","parameters":{"a":{"kind":"text","text":"x"}}"#),
            ("native-export-jsonl", mongodb, r#","sql":"db.c.find()","browse":{"filters":[],"sorts":[],"page":0}"#),
            // A search names its text, and a query its command.
            ("search-objects", mongodb, ""),
            ("query", mongodb, ""),
        ];
        for (operation, source, extra) in refused {
            assert!(!parses(operation, source, extra), "{operation} {extra}");
        }
    }

    #[test]
    fn duckdb_answers_only_its_reads() {
        let duckdb = r#""source":{"engine":"duckdb","path":"/data/app.duckdb","read_only":true}"#;
        let body = |operation: &str, source: &str, extra: &str| format!(r#"{{"operation":"{operation}",{source}{extra}}}"#);
        let parses = |operation: &str, source: &str, extra: &str| Request::parse(operation, body(operation, source, extra).as_bytes()).is_some();
        let object = r#","object":{"schema":"main","name":"t","kind":"table"}"#;
        let admitted: [(&str, &str); 11] = [
            ("verify-profile", ""),
            ("objects", ""),
            ("query", r#","sql":"SELECT 1""#),
            ("explain", r#","sql":"SELECT 1""#),
            ("lookup-object", r#","object":{"schema":"main","name":"t","kind":""}"#),
            ("search-objects", r#","object_search":{"query":"t","schema":null,"after":null}"#),
            ("open-object", object),
            ("relation-structure", object),
            ("sql-catalog", ""),
            ("native-export-csv", object),
            ("native-export-jsonl", r#","sql":"SELECT 1""#),
        ];
        for (operation, extra) in admitted {
            assert!(parses(operation, duckdb, extra), "{operation}");
            // A writable connection, any server setting, and a missing path are refused.
            for (from, to) in [
                ("\"read_only\":true", "\"read_only\":false"),
                ("\"read_only\":true", "\"read_only\":true,\"host\":\"db\""),
                ("\"read_only\":true", "\"read_only\":true,\"port\":1"),
                ("\"read_only\":true", "\"read_only\":true,\"user\":\"u\""),
                ("\"read_only\":true", "\"read_only\":true,\"password\":\"p\""),
                ("\"read_only\":true", "\"read_only\":true,\"database\":\"main\""),
                ("\"read_only\":true", "\"read_only\":true,\"ca_certificate_pem\":\"x\""),
                ("\"read_only\":true", "\"read_only\":true,\"ssh_bastion\":\"jump\""),
                ("\"read_only\":true", "\"read_only\":true,\"client_certificate_pem\":\"x\""),
                ("\"read_only\":true", "\"read_only\":true,\"local_plaintext\":true"),
                ("\"read_only\":true", "\"read_only\":true,\"mysql_session_time_zone\":\"+00:00\""),
                ("\"path\":\"/data/app.duckdb\",", ""),
                ("\"path\":\"/data/app.duckdb\"", "\"path\":\"\""),
            ] {
                assert!(!parses(operation, &duckdb.replace(from, to), extra), "{operation} {to}");
            }
        }
        // A path never reaches another engine's code.
        let postgres_with_path = SOURCE.replace("\"read_only\":true", "\"read_only\":true,\"path\":\"/data/app.duckdb\"");
        assert!(!parses("objects", &postgres_with_path, ""));
        let writable = duckdb.replace("\"read_only\":true", "\"read_only\":false");
        let refused: [(&str, &str, &str); 16] = [
            ("object-relationships", duckdb, object),
            ("native-schema-names", duckdb, ""),
            ("native-schema-snapshot", duckdb, r#","schema_name":"main""#),
            ("native-data-snapshot", duckdb, object),
            ("native-data-scan", duckdb, r#","object":{"schema":"main","name":"t","kind":"table"},"native_data_scan":{"limit":1}"#),
            ("native-query-script", duckdb, r#","sql":"SELECT 1","sql_script":[{"start":0,"end":8}]"#),
            ("diagnose-query", duckdb, r#","sql":"SELECT 1""#),
            ("session-activity", duckdb, ""),
            ("native-postgres-session-activity", duckdb, ""),
            ("connection-diagnostics", duckdb, ""),
            ("plan", &writable, r#","object":{"schema":"main","name":"t","kind":"table"},"changes":[],"write_environment":"development""#),
            ("apply", &writable, r#","object":{"schema":"main","name":"t","kind":"table"},"changes":[],"write_environment":"development""#),
            ("native-sql-write-review", &writable, r#","sql":"DELETE FROM t""#),
            ("native-sql-write-review", duckdb, r#","sql":"DELETE FROM t""#),
            ("query", duckdb, r#","sql":"SELECT 1; SELECT 2","sql_cursor":1"#),
            ("query", duckdb, r#","sql":"SELECT 1","sql_span":{"start":0,"end":8}"#),
        ];
        for (operation, source, extra) in refused {
            assert!(!parses(operation, source, extra), "{operation} {extra}");
        }
    }

    #[test]
    fn clickhouse_answers_only_its_verified_reads() {
        let clickhouse = SOURCE.replace("\"engine\":\"postgres\"", "\"engine\":\"clickhouse\"");
        let writable = |source: &str| source.replace("\"read_only\":true", "\"read_only\":false");
        let table = r#""object":{"schema":"app","name":"t","kind":"table"}"#;
        let body = |operation: &str, source: &str, extra: &str| format!(r#"{{"operation":"{operation}",{source}{extra}}}"#);
        let parses = |operation: &str, source: &str, extra: &str| Request::parse(operation, body(operation, source, extra).as_bytes()).is_some();
        let object = format!(",{table}");
        let admitted: [(&str, &str); 11] = [
            ("verify-profile", ""),
            ("objects", ""),
            ("query", r#","sql":"SELECT 1""#),
            ("explain", r#","sql":"SELECT 1""#),
            ("lookup-object", &object),
            ("search-objects", r#","object_search":{"query":"t","schema":null,"after":null}"#),
            ("open-object", &object),
            ("relation-structure", &object),
            ("sql-catalog", ""),
            ("native-export-csv", &object),
            ("native-export-jsonl", r#","sql":"SELECT 1""#),
        ];
        for (operation, extra) in admitted {
            assert!(parses(operation, &clickhouse, extra), "{operation}");
            // Writes, SSH hops, client certificates and plaintext were not verified against ClickHouse.
            for (from, to) in [
                ("\"read_only\":true", "\"read_only\":false"),
                ("\"read_only\":true", "\"read_only\":true,\"ssh_bastion\":\"jump\""),
                ("\"read_only\":true", "\"read_only\":true,\"client_certificate_pem\":\"x\""),
                ("\"read_only\":true", "\"read_only\":true,\"local_plaintext\":true"),
                ("\"read_only\":true", "\"read_only\":true,\"mysql_session_time_zone\":\"+00:00\""),
            ] {
                assert!(!parses(operation, &clickhouse.replace(from, to), extra), "{operation} {to}");
            }
        }
        let refused: [(&str, String, &str); 16] = [
            // ClickHouse has no foreign keys to draw.
            ("object-relationships", clickhouse.clone(), &object),
            ("native-schema-names", clickhouse.clone(), ""),
            ("native-schema-snapshot", clickhouse.clone(), r#","schema_name":"app""#),
            ("native-data-snapshot", clickhouse.clone(), &object),
            ("native-data-scan", clickhouse.clone(), r#","object":{"schema":"app","name":"t","kind":"table"},"native_data_scan":{"limit":1}"#),
            ("native-query-script", clickhouse.clone(), r#","sql":"SELECT 1","sql_script":[{"start":0,"end":8}]"#),
            ("diagnose-query", clickhouse.clone(), r#","sql":"SELECT 1""#),
            ("session-activity", clickhouse.clone(), ""),
            ("native-postgres-session-activity", clickhouse.clone(), ""),
            ("connection-diagnostics", clickhouse.clone(), ""),
            ("plan", writable(&clickhouse), r#","object":{"schema":"app","name":"t","kind":"table"},"changes":[],"write_environment":"development""#),
            ("apply", writable(&clickhouse), r#","object":{"schema":"app","name":"t","kind":"table"},"changes":[],"write_environment":"development""#),
            ("native-sql-write-review", writable(&clickhouse), r#","sql":"DELETE FROM t""#),
            ("native-sql-write-review", clickhouse.clone(), r#","sql":"DELETE FROM t""#),
            ("query", clickhouse.clone(), r#","sql":"SELECT 1; SELECT 2","sql_cursor":1"#),
            ("query", clickhouse.clone(), r#","sql":"SELECT 1","sql_span":{"start":0,"end":8}"#),
        ];
        for (operation, source, extra) in refused {
            assert!(!parses(operation, &source, extra), "{operation} {extra}");
        }
    }

    #[test]
    fn only_covered_requests_are_answered_here() {
        let request = |body: &str| Request::parse("verify-profile", body.as_bytes());
        assert!(request(&format!(r#"{{"operation":"verify-profile",{SOURCE}}}"#)).is_some());
        // The command line and the request must name the same operation.
        assert!(Request::parse("objects", format!(r#"{{"operation":"verify-profile",{SOURCE}}}"#).as_bytes()).is_none());
        // Unknown fields, trailing data, other engines and writable connections go to Go; client certificates and SSH
        // bastions stay.
        assert!(request(&format!(r#"{{"operation":"verify-profile",{SOURCE},"sql":"x"}}"#)).is_none());
        assert!(request(&format!(r#"{{"operation":"verify-profile",{SOURCE}}} x"#)).is_none());
        for (from, to) in [
            ("postgres", "sqlite"),
            ("\"read_only\":true", "\"read_only\":false"),
            ("\"read_only\":true", "\"read_only\":true,\"local_plaintext\":true"),
            ("\"read_only\":true", "\"read_only\":true,\"mysql_session_time_zone\":\"+00:00\""),
            ("\"read_only\":true", "\"read_only\":true,\"mysql_session_time_zone\":null"),
        ] {
            assert!(request(&format!(r#"{{"operation":"verify-profile",{}}}"#, SOURCE.replace(from, to))).is_none(), "{to}");
        }
        let identity = SOURCE.replace("\"read_only\":true", "\"read_only\":true,\"client_certificate_pem\":\"x\"");
        assert!(request(&format!(r#"{{"operation":"verify-profile",{identity}}}"#)).is_some());
        // SQL Server (`validSQLServerSource`): a read-only direct TLS profile, without a client identity, SSH, a
        // domain user or an overlong field.
        let sqlserver = SOURCE.replace("postgres", "sqlserver");
        for operation in ["verify-profile", "connection-diagnostics"] {
            let body = format!(r#"{{"operation":"{operation}",{sqlserver}}}"#);
            assert!(Request::parse(operation, body.as_bytes()).is_some(), "{operation}");
        }
        // A SQL Server data snapshot: a table through the read-only direct connection, and no other field.
        let table = r#""object":{"schema":"dbo","name":"t","kind":"table"}"#;
        let snapshot = |source: &str, extra: &str| format!(r#"{{"operation":"native-data-snapshot",{source},{table}{extra}}}"#);
        assert!(Request::parse("native-data-snapshot", snapshot(&sqlserver, "").as_bytes()).is_some());
        for (source, extra) in [
            (sqlserver.replace("\"read_only\":true", "\"read_only\":false"), ""),
            (sqlserver.replace("\"read_only\":true", "\"read_only\":true,\"ssh_bastion\":\"jump\""), ""),
            (sqlserver.clone(), r#","sql":"SELECT 1""#),
            (sqlserver.clone(), r#","native_data_scan":{"limit":1}"#),
        ] {
            assert!(Request::parse("native-data-snapshot", snapshot(&source, extra).as_bytes()).is_none(), "{source} {extra}");
        }
        // A SQL Server scan page and a probe over the same read-only direct connection, each with its own fields only.
        let digest = "a".repeat(64);
        let scan = |source: &str, input: &str| format!(r#"{{"operation":"native-data-scan",{source},{table},"native_data_scan":{input}}}"#);
        let probe = |source: &str, keys: &str| {
            format!(r#"{{"operation":"native-data-probe",{source},{table},"native_data_probe":{{"layout_revision":"{digest}","keys":{keys}}}}}"#)
        };
        assert!(Request::parse("native-data-scan", scan(&sqlserver, r#"{"limit":1024}"#).as_bytes()).is_some());
        let cursor = format!(r#"{{"limit":5,"after":[1],"through":[9],"shape":"{digest}"}}"#);
        assert!(Request::parse("native-data-scan", scan(&sqlserver, &cursor).as_bytes()).is_some());
        assert!(Request::parse("native-data-probe", probe(&sqlserver, "[[1],[2]]").as_bytes()).is_some());
        // Writable connections, SSH hops, other fields and a cursor without its shape stay with Go.
        let writable = sqlserver.replace("\"read_only\":true", "\"read_only\":false");
        let hop = sqlserver.replace("\"read_only\":true", "\"read_only\":true,\"ssh_bastion\":\"jump\"");
        for body in [
            scan(&writable, r#"{"limit":1}"#),
            scan(&hop, r#"{"limit":1}"#),
            format!(r#"{{"operation":"native-data-scan",{sqlserver},{table},"native_data_scan":{{"limit":1}},"sql":"SELECT 1"}}"#),
            scan(&sqlserver, r#"{"limit":1,"after":[1]}"#),
            probe(&writable, "[[1]]"),
            probe(&hop, "[[1]]"),
        ] {
            let operation = if body.contains("native-data-scan") { "native-data-scan" } else { "native-data-probe" };
            assert!(Request::parse(operation, body.as_bytes()).is_none(), "{body}");
        }
        // A SQL Server transfer: the target over a direct connection, writable for an apply and read-only for a review,
        // with the transfer as its only other field. The driver checks the transfer's own source when it runs.
        let transfer = |target: &str, extra: &str| {
            let source = sqlserver.strip_prefix(r#""source":"#).unwrap();
            format!(
                r#"{{"operation":"native-data-transfer",{target},{table},"native_data_transfer":{{"source":{source},"object":{{"schema":"dbo","name":"t","kind":"table"}},"environment":"staging","source_layout":"{digest}","target_layout":"{digest}","rows":[{{"signed_key":[1],"source_revision":"{digest}"}}]}}{extra}}}"#
            )
        };
        assert!(Request::parse("native-data-transfer", transfer(&writable, "").as_bytes()).is_some());
        assert!(Request::parse("native-data-transfer", transfer(&sqlserver, "").as_bytes()).is_some());
        let identity = writable.replace("\"read_only\":false", "\"read_only\":false,\"client_certificate_pem\":\"x\"");
        let plaintext = writable.replace("\"read_only\":false", "\"read_only\":false,\"local_plaintext\":true");
        for body in [
            transfer(&writable.replace("\"read_only\":false", "\"read_only\":false,\"ssh_bastion\":\"jump\""), ""),
            transfer(&identity, ""),
            transfer(&plaintext, ""),
            transfer(&writable, r#","sql":"SELECT 1""#),
        ] {
            assert!(Request::parse("native-data-transfer", body.as_bytes()).is_none(), "{body}");
        }
        let postgres_diagnostics = format!(r#"{{"operation":"connection-diagnostics",{SOURCE}}}"#);
        assert!(Request::parse("connection-diagnostics", postgres_diagnostics.as_bytes()).is_none());
        for (from, to) in [
            ("\"read_only\":true", "\"read_only\":false"),
            ("\"read_only\":true", "\"read_only\":true,\"client_certificate_pem\":\"x\""),
            ("\"read_only\":true", "\"read_only\":true,\"ssh_bastion\":\"jump\""),
            ("\"read_only\":true", "\"read_only\":true,\"local_plaintext\":true"),
            ("\"user\":\"", "\"user\":\"dom\\\\"),
            ("\"password\":\"", format!("\"password\":\"{}", "x".repeat(129)).as_str()),
        ] {
            let body = format!(r#"{{"operation":"verify-profile",{}}}"#, sqlserver.replace(from, to));
            assert!(request(&body).is_none(), "{to}");
        }
        let bastion = SOURCE.replace("\"read_only\":true", "\"read_only\":true,\"ssh_bastion\":\"jump\"");
        assert!(request(&format!(r#"{{"operation":"verify-profile",{bastion}}}"#)).is_some());
        // Jump hosts travel with the bastion, and SQL Server, which takes no SSH, refuses them as it refuses a bastion.
        let chain = SOURCE.replace("\"read_only\":true", "\"read_only\":true,\"ssh_bastion\":\"jump\",\"ssh_jumps\":[\"a\",\"b\"]");
        assert!(request(&format!(r#"{{"operation":"verify-profile",{chain}}}"#)).is_some());
        for chain in [
            sqlserver.replace("\"read_only\":true", "\"read_only\":true,\"ssh_jumps\":[\"a\"]"),
            sqlserver.replace("\"read_only\":true", "\"read_only\":true,\"ssh_bastion\":\"jump\",\"ssh_jumps\":[\"a\"]"),
        ] {
            assert!(request(&format!(r#"{{"operation":"verify-profile",{chain}}}"#)).is_none(), "{chain}");
            assert!(Request::parse("native-data-snapshot", snapshot(&chain, "").as_bytes()).is_none(), "{chain}");
        }
        // MySQL and MariaDB: a read-only profile check is answered here, also over SSH or with a valid session time
        // zone; writable, with a zone Go refuses, or any other operation, it goes to Go.
        let mysql = SOURCE.replace("postgres", "mysql");
        assert!(request(&format!(r#"{{"operation":"verify-profile",{mysql}}}"#)).is_some());
        let tunnelled = mysql.replace("\"read_only\":true", "\"read_only\":true,\"ssh_bastion\":\"jump\"");
        assert!(request(&format!(r#"{{"operation":"verify-profile",{tunnelled}}}"#)).is_some());
        for zone in ["+00:00", "-13:59", "+14:00", "+05:30"] {
            let zoned = mysql.replace("\"read_only\":true", &format!("\"read_only\":true,\"mysql_session_time_zone\":\"{zone}\""));
            assert!(request(&format!(r#"{{"operation":"verify-profile",{zoned}}}"#)).is_some(), "{zone}");
        }
        for (from, to) in [
            ("\"read_only\":true", "\"read_only\":false"),
            ("\"read_only\":true", "\"read_only\":true,\"mysql_session_time_zone\":null"),
            ("\"read_only\":true", "\"read_only\":true,\"mysql_session_time_zone\":\"-00:00\""),
            ("\"read_only\":true", "\"read_only\":true,\"mysql_session_time_zone\":\"-14:00\""),
            ("\"read_only\":true", "\"read_only\":true,\"mysql_session_time_zone\":\"UTC\""),
            ("\"read_only\":true", "\"read_only\":true,\"mysql_session_time_zone\":\"\""),
            ("\"read_only\":true", "\"read_only\":true,\"mysql_session_time_zone\":3"),
        ] {
            assert!(request(&format!(r#"{{"operation":"verify-profile",{}}}"#, mysql.replace(from, to))).is_none(), "{to}");
        }
        assert!(Request::parse("objects", format!(r#"{{"operation":"objects",{mysql}}}"#).as_bytes()).is_some());
        assert!(Request::parse("native-schema-names", format!(r#"{{"operation":"native-schema-names",{mysql}}}"#).as_bytes()).is_some());
        assert!(
            Request::parse(
                "object-relationships",
                format!(r#"{{"operation":"object-relationships",{mysql},"object":{{"schema":"a","name":"b","kind":"table"}}}}"#).as_bytes()
            )
            .is_some()
        );
        assert!(
            Request::parse("native-schema-snapshot", format!(r#"{{"operation":"native-schema-snapshot",{mysql},"schema_name":"a"}}"#).as_bytes()).is_some()
        );
        // MySQL previews are answered here, with a cursor and parameters too; an explain at the cursor goes to Go.
        let query = |operation: &str, extra: &str| Request::parse(operation, format!(r#"{{"operation":"{operation}",{mysql}{extra}}}"#).as_bytes());
        assert!(query("query", r#","sql":"SELECT 1""#).is_some());
        assert!(query("explain", r#","sql":"SELECT 1""#).is_some());
        assert!(query("query", r#","sql":"SELECT {{a}}","parameters":{"a":{"kind":"text","text":"x"}},"sql_cursor":0"#).is_some());
        assert!(query("explain", r#","sql":"SELECT 1","sql_cursor":0"#).is_none());
    }

    #[test]
    fn each_operation_takes_only_its_own_fields() {
        let parse = |operation: &str, fields: &str| Request::parse(operation, format!(r#"{{"operation":"{operation}",{SOURCE}{fields}}}"#).as_bytes());
        let object = r#","object":{"schema":"s","name":"n","kind":"table"}"#;
        assert!(parse("objects", "").is_some());
        assert!(parse("objects", object).is_none());
        assert!(parse("open-object", object).is_some());
        assert!(parse("open-object", &format!(r#"{object},"browse":{{"page":2,"search":"x"}}"#)).is_some());
        assert!(parse("open-object", "").is_none());
        assert!(parse("open-object", r#","object":null"#).is_none());
        // Legacy paging fields, unknown browse properties and browse settings outside open-object go to Go.
        for fields in [
            format!(r#"{object},"page":1"#),
            format!(r#"{object},"filters":[]"#),
            format!(r#"{object},"browse":{{"sorts":[{{"column":"id","direction":"desc"}}]}}"#),
            format!(r#"{object},"sql":"SELECT 1""#),
        ] {
            assert!(parse("open-object", &fields).is_none(), "{fields}");
        }
        assert!(parse("query", r#","sql":"SELECT 1","browse":{}"#).is_none());
        assert!(parse("query", r#","sql":"SELECT 1""#).is_some());
        assert!(parse("query", r#","sql":"SELECT {{a}}""#).is_some());
        assert!(
            parse("query", r#","sql":"SELECT {{a}}","parameters":{"a":{"kind":"text","text":"x"}},"sql_cursor":0,"sql_span":{"start":0,"end":14}"#).is_some()
        );
        // Go matches field names without case; Rust leaves anything but the exact names to it.
        assert!(parse("query", r#","sql":"SELECT {{a}}","parameters":{"a":{"Kind":"text"}}"#).is_none());
        assert!(parse("query", r#","sql":"SELECT 1","sql_cursor":-1"#).is_none());
        assert!(parse("query", r#","sql":"SELECT 1","query_row_limit":5"#).is_none());
        assert!(parse("explain", r#","sql":"SELECT 1","sql_cursor":0"#).is_none());
        assert!(parse("objects", r#","parameters":{}"#).is_none());
        assert!(parse("native-schema-names", "").is_some());
        assert!(parse("native-schema-names", r#","schema_name":"s""#).is_none());
        assert!(parse("native-schema-snapshot", r#","schema_name":"s""#).is_some());
        assert!(parse("native-schema-snapshot", "").is_none());
        assert!(parse("query", r#","sql":"SELECT 1","schema_name":"s""#).is_none());
        assert!(parse("search-objects", "").is_some());
        assert!(parse("search-objects", r#","object_search":{"query":"a","after":{"schema":"s","name":"n","kind":"table"}}"#).is_some());
        assert!(parse("search-objects", r#","object_search":{"query":"a","limit":1}"#).is_none());
        assert!(parse("objects", r#","object_search":{}"#).is_none());
        assert!(parse("lookup-object", r#","object":{"schema":"Şema","name":"tablo 1"}"#).is_some());
        assert!(parse("lookup-object", r#","object":{"schema":"s","name":"a\u200bb"}"#).is_some());
        assert!(parse("sql-catalog", "").is_some());
        assert!(parse("sql-catalog", r#","object":{"schema":"s","name":"n"}"#).is_some());
        assert!(parse("sql-catalog", r#","sql":"x""#).is_none());
        assert!(parse("lookup-object", "").is_none());
    }

    #[test]
    fn replies_are_the_go_json() {
        assert_eq!(serde_json::to_string(&Reply::default()).unwrap(), "{}");
        assert_eq!(serde_json::to_string(&Reply { profile_verified: true, ..Reply::default() }).unwrap(), r#"{"profile_verified":true}"#);
        assert_eq!(serde_json::to_string(&Reply::read_issue(Issue::TlsFailed)).unwrap(), r#"{"native_read_issue":{"code":"tls_failed"}}"#);
    }
}
