//! PostgreSQL namespaces and the native schema snapshot (`nativeSchemaNames` and `readNativeSchemaInTx` in
//! `native_schema.go`, `collectSchemaSnapshot` in `catalog.go`, the migration proofs in `native_migration.go` and
//! `native_migration_indexes.go`).
//!
//! These operations are not native reads for the Go driver: a failure is `{"error": text}`. The app treats every
//! non-empty error text the same, so the texts below follow Go where Go writes them itself or relays a server error,
//! and are generic for connection failures, timeouts and cancellation.

use std::collections::{BTreeMap, HashMap};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::browse::Object;
use crate::catalog_sql as sql;
use crate::issue::Issue;
use crate::postgres::{self, DEFAULT_OPERATION_TIMEOUT, Failure};
use crate::source::Source;

/// The most namespaces, and tables and views per snapshot (`objectLimit`).
pub(crate) const OBJECT_LIMIT: usize = 1000;
/// The most catalog records a snapshot reads (`catalogRecordLimit`).
pub(crate) const RECORD_LIMIT: usize = 25_000;
/// The largest encoded snapshot reply (`catalogByteLimit`).
pub(crate) const BYTE_LIMIT: usize = 2 * 1024 * 1024;
/// The longest namespace or object name (`maxNativeSchemaNameBytes`).
const NAME_LIMIT: usize = 512;

const TOO_MANY_NAMESPACES: &str = "The visible namespaces exceed the native schema snapshot limits.";
pub(crate) const OVER_RECORDS: &str = "The visible schema exceeds the metadata limit.";
pub(crate) const OVER_BYTES: &str = "The visible schema exceeds the 2 MiB snapshot limit.";
const INVALID_CATALOG: &str = "The catalog returned ambiguous or invalid native schema metadata.";

/// A failed schema operation: the error text of the reply.
#[derive(Debug, PartialEq, Eq)]
pub struct SchemaError {
    text: String,
    interrupted: bool,
    ssh: Option<crate::ssh::SshIssue>,
    /// A MySQL server error's number and SQLSTATE (`MySQLError`), which some operations classify.
    server: Option<(u16, String)>,
}

impl SchemaError {
    pub(crate) fn new(text: impl Into<String>) -> Self {
        Self { text: text.into(), interrupted: false, ssh: None, server: None }
    }

    /// A MySQL server error, keeping its number and SQLSTATE.
    pub(crate) fn mysql_server(text: String, number: u16, state: String) -> Self {
        Self { server: Some((number, state)), ..Self::new(text) }
    }

    /// The MySQL error number, when the server reported the failure.
    pub(crate) fn mysql_number(&self) -> Option<u16> {
        self.server.as_ref().map(|(number, _)| *number)
    }

    /// The SSH issue, which the reply carries with its text.
    pub fn ssh(&self) -> Option<crate::ssh::SshIssue> {
        self.ssh
    }

    /// The text, without the password, as the Go driver redacts it.
    pub fn text(&self, password: &str) -> String {
        if password.is_empty() { self.text.clone() } else { self.text.replace(password, "[redacted]") }
    }
}

impl From<Issue> for SchemaError {
    fn from(issue: Issue) -> Self {
        if let Issue::Ssh(ssh) = issue {
            return Self { text: ssh.text().into(), interrupted: false, ssh: Some(ssh), server: None };
        }
        let text = match issue {
            Issue::Timeout => "context deadline exceeded",
            Issue::Cancelled => "context canceled",
            Issue::TlsFailed => "failed to connect: TLS verification failed",
            Issue::AuthenticationFailed => "failed to connect: password authentication failed",
            Issue::PermissionDenied => "failed to connect: permission denied",
            Issue::EngineMismatch => "failed to connect: the server is not the database engine the connection names",
            Issue::UnsupportedServerVersion => "failed to connect: this CockroachDB release is not supported",
            _ => "failed to connect to the PostgreSQL server",
        };
        Self { text: text.into(), interrupted: matches!(issue, Issue::Timeout | Issue::Cancelled), ssh: None, server: None }
    }
}

impl Failure for SchemaError {
    fn interrupted(&self) -> bool {
        self.interrupted
    }
}

/// A server error as pgx writes it (`PgError.Error`), any other error as text.
pub(crate) fn server_error(error: tokio_postgres::Error) -> SchemaError {
    match error.as_db_error() {
        Some(server) => SchemaError::new(format!("{}: {} (SQLSTATE {})", server.severity(), server.message(), server.code().code())),
        None => SchemaError::new(error.to_string()),
    }
}

pub(crate) fn wrap(context: &'static str) -> impl Fn(SchemaError) -> SchemaError {
    move |error| SchemaError { text: format!("{context}: {}", error.text), ..error }
}

pub(crate) type Row = Vec<Option<String>>;

/// The rows of `statement` as text, stopping after `limit + 1` rows; the flag says whether there were more than
/// `limit`.
pub(crate) async fn rows(client: &tokio_postgres::Client, statement: &str, params: &[&str], limit: usize) -> Result<(Vec<Row>, bool), SchemaError> {
    let prepared = client.prepare(statement).await.map_err(server_error)?;
    let formats = vec![0; prepared.columns().len()];
    let stream = client.query_raw_with_result_formats(&prepared, params, &formats).await.map_err(server_error)?;
    let mut stream = std::pin::pin!(stream);
    let mut rows = Vec::new();
    while let Some(row) = std::future::poll_fn(|context| futures_util::Stream::poll_next(stream.as_mut(), context)).await {
        let row = row.map_err(server_error)?;
        if rows.len() == limit {
            return Ok((rows, true));
        }
        let mut cells = Vec::with_capacity(row.len());
        for index in 0..row.len() {
            let raw: postgres::Raw = row.try_get(index).map_err(server_error)?;
            cells.push(raw.0.map(|bytes| String::from_utf8_lossy(bytes).into_owned()));
        }
        rows.push(cells);
    }
    Ok((rows, false))
}

pub(crate) async fn execute(client: &tokio_postgres::Client, statement: &str) -> Result<(), SchemaError> {
    client.batch_execute(statement).await.map_err(server_error)
}

/// Scan helpers with the conversion errors of database/sql.
pub(crate) fn text(cell: &Option<String>) -> Result<String, SchemaError> {
    cell.clone().ok_or_else(|| SchemaError::new("sql: Scan error: converting NULL to string is unsupported"))
}

pub(crate) fn boolean(cell: &Option<String>) -> Result<bool, SchemaError> {
    match cell.as_deref() {
        Some("t") => Ok(true),
        Some("f") => Ok(false),
        _ => Err(SchemaError::new("sql: Scan error: invalid boolean")),
    }
}

pub(crate) fn integer(cell: &Option<String>) -> Result<i64, SchemaError> {
    cell.as_deref().and_then(|value| value.parse().ok()).ok_or_else(|| SchemaError::new("sql: Scan error: invalid integer"))
}

/// A namespace or object name the snapshot can carry (`validNativeSchemaName`).
pub fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= NAME_LIMIT && !name.contains('\0')
}

/// An identifier quoted for PostgreSQL (`quote`).
fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// The namespaces the user can use, by byte order (`nativeSchemaNames`).
async fn namespace_names(client: &tokio_postgres::Client) -> Result<Vec<String>, SchemaError> {
    let hidden = if timescale(client).await? { format!(" AND {}", crate::browse::TIMESCALE_SCHEMA) } else { String::new() };
    let statement = format!(
        "SELECT n.nspname FROM pg_catalog.pg_namespace n WHERE {}{hidden} ORDER BY n.nspname::text COLLATE pg_catalog.\"C\" LIMIT {}",
        sql::NATIVE_SCHEMA_VISIBLE,
        OBJECT_LIMIT + 1
    );
    let (rows, more) = rows(client, &statement, &[], OBJECT_LIMIT).await?;
    let mut names: Vec<String> = Vec::new();
    for row in &rows {
        let name = text(&row[0])?;
        if !valid_name(&name) || names.last() == Some(&name) {
            return Err(SchemaError::new(TOO_MANY_NAMESPACES));
        }
        names.push(name);
    }
    if more {
        return Err(SchemaError::new(TOO_MANY_NAMESPACES));
    }
    Ok(names)
}

/// `native-schema-names`.
pub async fn schema_names(source: &Source) -> Result<Vec<String>, SchemaError> {
    if source.engine == "mysql" {
        let deadline = std::time::Instant::now() + DEFAULT_OPERATION_TIMEOUT;
        return crate::mysql::run_conn(source, DEFAULT_OPERATION_TIMEOUT, deadline, false, async |conn: &mut crate::mysql::Conn| {
            mysql_namespace_names(conn).await
        })
        .await;
    }
    postgres::with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| namespace_names(&session.client).await).await
}

/// The current database under the names `@@lower_case_table_names` gives it (`mysqlNativeDatabaseSchema`).
pub(crate) const MYSQL_DATABASE_SCHEMA: &str = "SCHEMA_NAME=DATABASE() AND CASE @@lower_case_table_names
	WHEN 0 THEN BINARY SCHEMA_NAME=BINARY DATABASE()
	ELSE BINARY LOWER(CONVERT(SCHEMA_NAME USING utf8mb4))=BINARY LOWER(CONVERT(DATABASE() USING utf8mb4)) END";

/// `nativeSchemaNames` for MySQL: the current database, unless it is a system database.
pub(crate) async fn mysql_namespace_names(conn: &mut crate::mysql::Conn) -> Result<Vec<String>, SchemaError> {
    let statement = format!(
        "SELECT SCHEMA_NAME FROM INFORMATION_SCHEMA.SCHEMATA WHERE {MYSQL_DATABASE_SCHEMA} AND LOWER(SCHEMA_NAME) NOT IN ('information_schema','mysql','performance_schema','sys') ORDER BY BINARY SCHEMA_NAME LIMIT {}",
        OBJECT_LIMIT + 1
    );
    let (rows, more) = crate::mysql_catalog::rows(conn, &statement, &[], OBJECT_LIMIT).await?;
    let mut names: Vec<String> = Vec::new();
    for row in &rows {
        let name = text(&row[0])?;
        if !valid_name(&name) || names.last() == Some(&name) {
            return Err(SchemaError::new(TOO_MANY_NAMESPACES));
        }
        names.push(name);
    }
    if more {
        return Err(SchemaError::new(TOO_MANY_NAMESPACES));
    }
    Ok(names)
}

/// A snapshot (`catalogSnapshot`), with Go's field order.
#[derive(Debug, Serialize)]
pub struct Snapshot {
    pub(crate) engine: &'static str,
    pub(crate) tables: Vec<Table>,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) schema_name: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) namespaces: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) scope_complete: Option<bool>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) relationships_limited: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) migration_relation_names: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct Table {
    pub(crate) object: Object,
    pub(crate) columns: Vec<Column>,
    pub(crate) facets: BTreeMap<String, String>,
    pub(crate) foreign_keys: Vec<ForeignKey>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) migration_append: Option<AppendProof>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) migration_indexes: Option<IndexesProof>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) limitations: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct Column {
    pub(crate) name: String,
    #[serde(rename = "type")]
    pub(crate) data_type: String,
    pub(crate) nullable: bool,
    pub(crate) default: Option<String>,
    pub(crate) primary_key: i64,
    pub(crate) options: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct ForeignKey {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) name: String,
    pub(crate) target_schema: String,
    pub(crate) target_name: String,
    pub(crate) columns: Vec<ColumnPair>,
    pub(crate) on_update: String,
    pub(crate) on_delete: String,
    #[serde(rename = "match")]
    pub(crate) match_type: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct ColumnPair {
    pub(crate) from: String,
    pub(crate) to: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct AppendProof {
    pub(crate) structure: String,
    pub(crate) columns: Vec<AppendColumn>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct AppendColumn {
    pub(crate) name: String,
    pub(crate) declaration: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) add_type: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) add_default: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) add_default_constraint: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct IndexesProof {
    pub(crate) structure: String,
    pub(crate) indexes: Vec<MigrationIndex>,
    /// The fingerprint of each MySQL index declaration; PostgreSQL has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) definitions: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct MigrationIndex {
    pub(crate) name: String,
    pub(crate) columns: Vec<String>,
}

/// The SHA-256 of a value encoded as Go encodes it, in hex (`migrationHash`).
pub(crate) fn go_hash<T: Serialize>(value: &T) -> Result<String, SchemaError> {
    let encoded = crate::json::go_encode(value).map_err(|error| SchemaError::new(error.to_string()))?;
    Ok(hex(&Sha256::digest(encoded.as_bytes())))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn encoded_len<T: Serialize>(value: &T) -> Result<usize, SchemaError> {
    crate::json::go_encode(value).map(|encoded| encoded.len()).map_err(|error| SchemaError::new(error.to_string()))
}

#[derive(Serialize)]
pub(crate) struct Reply<'a> {
    pub(crate) snapshot: &'a Snapshot,
}

/// `native-schema-snapshot` for one namespace, in a repeatable-read, read-only transaction.
pub async fn schema_snapshot(source: &Source, schema: &str) -> Result<Snapshot, SchemaError> {
    if !valid_name(schema) {
        return Err(SchemaError::new("Choose an exact, available namespace for the native schema snapshot."));
    }
    if source.engine == "mysql" {
        return crate::mysql_schema::schema_snapshot(source, schema).await;
    }
    postgres::with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| {
        let client = &session.client;
        execute(client, "begin isolation level repeatable read read only").await?;
        let snapshot = snapshot_in_transaction(client, schema).await;
        let _ = client.batch_execute("rollback").await;
        snapshot
    })
    .await
}

/// Whether the database has TimescaleDB, whose own schemas, chunks and compressed chunks the schema names and
/// snapshots leave out: they are not part of the user's schema, and a hypertable's chunks alone can pass the object
/// limit. The Go driver had no such filter.
async fn timescale(client: &tokio_postgres::Client) -> Result<bool, SchemaError> {
    let (found, _) = rows(client, "SELECT 1 FROM pg_catalog.pg_extension WHERE extname='timescaledb'", &[], 1).await?;
    Ok(!found.is_empty())
}

/// `readNativeSchemaInTx`.
pub(crate) async fn snapshot_in_transaction(client: &tokio_postgres::Client, schema: &str) -> Result<Snapshot, SchemaError> {
    execute(client, "SET LOCAL search_path TO pg_catalog").await?;
    let namespaces = namespace_names(client).await?;
    if !namespaces.iter().any(|name| name == schema) {
        return Err(SchemaError::new("The selected namespace is no longer available with the same name."));
    }
    let chunks = if timescale(client).await? { format!(" AND {}", crate::browse::TIMESCALE_CHUNK) } else { String::new() };
    let key = |expression: &str| format!("CAST({expression} AS text) COLLATE \"C\"");
    let statement = format!(
        "SELECT object_schema,object_name,object_kind FROM ({}{chunks}) AS candidate WHERE {}={} ORDER BY {} LIMIT {}",
        sql::OBJECT_LIST_SOURCE,
        key("object_schema"),
        key("$1"),
        key("object_name"),
        OBJECT_LIMIT + 1
    );
    let (rows, more) = rows(client, &statement, &[schema], OBJECT_LIMIT).await?;
    let mut objects = Vec::with_capacity(rows.len());
    for row in &rows {
        objects.push(Object { schema: text(&row[0])?, name: text(&row[1])?, kind: text(&row[2])? });
    }
    if more {
        return Err(SchemaError::new(format!("Native schema inspection supports up to {OBJECT_LIMIT} visible tables and views.")));
    }
    if objects.iter().any(|object| object.schema != schema || !valid_name(&object.name)) {
        return Err(SchemaError::new("The catalog returned ambiguous namespace or object metadata."));
    }
    let (snapshot, complete) = postgres_native_schema(client, schema, objects, &chunks).await?;
    finish(snapshot, schema, namespaces, complete)
}

/// The end of `readNativeSchemaInTx`: the snapshot checked, with its namespace, within the reply limit.
pub(crate) fn finish(mut snapshot: Snapshot, schema: &str, namespaces: Vec<String>, complete: bool) -> Result<Snapshot, SchemaError> {
    validate(&snapshot)?;
    snapshot.schema_name = schema.to_owned();
    snapshot.namespaces = namespaces;
    snapshot.scope_complete = Some(complete);
    // Prefer keeping the append proofs over all optional proofs.
    if encoded_len(&Reply { snapshot: &snapshot })? + 1 > BYTE_LIMIT {
        drop_migration_indexes(&mut snapshot);
    }
    if encoded_len(&Reply { snapshot: &snapshot })? + 1 > BYTE_LIMIT {
        for table in &mut snapshot.tables {
            table.migration_append = None;
        }
        if encoded_len(&Reply { snapshot: &snapshot })? + 1 > BYTE_LIMIT {
            return Err(SchemaError::new(OVER_BYTES));
        }
    }
    Ok(snapshot)
}

pub(crate) fn drop_migration_indexes(snapshot: &mut Snapshot) {
    snapshot.migration_relation_names = None;
    for table in &mut snapshot.tables {
        table.migration_indexes = None;
    }
}

/// `readPostgresNativeSchema`: the snapshot and whether every relation in the namespace is readable.
/// `chunks` leaves TimescaleDB's chunks out of whether every relation is readable, as it does out of `objects`.
async fn postgres_native_schema(client: &tokio_postgres::Client, schema: &str, objects: Vec<Object>, chunks: &str) -> Result<(Snapshot, bool), SchemaError> {
    let statement = format!(
        "SELECT NOT EXISTS (
		SELECT 1 FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
		WHERE n.nspname::text COLLATE \"C\"=$1 AND {}{chunks} AND NOT pg_catalog.has_table_privilege(c.oid,'SELECT')),
		pg_catalog.current_setting('max_identifier_length')::int>=63",
        sql::VISIBLE_SCHEMA
    );
    let (flags, _) = rows(client, &statement, &[schema], 1).await?;
    let flags = flags.first().ok_or_else(|| SchemaError::new("sql: no rows in result set"))?;
    let (complete, standard_identifiers) = (boolean(&flags[0])?, boolean(&flags[1])?);
    // Builtins resolve first, while references inside this namespace are written without its name.
    execute(client, &format!("SET LOCAL search_path TO pg_catalog, {}", quote(schema))).await?;
    let queries = CatalogQueries {
        columns: format!("{} AND n.nspname::text COLLATE \"C\"=$1 ORDER BY c.relname,a.attnum", sql::CATALOG_COLUMNS),
        foreign_keys: format!(
            "{} AND n.nspname::text COLLATE \"C\"=$1
		AND pg_catalog.has_schema_privilege(pn.oid,'USAGE') AND pg_catalog.has_table_privilege(p.oid,'SELECT')
		AND left(pn.nspname,3)<>'pg_' AND pn.nspname<>'information_schema' ORDER BY c.relname,f.conname,k.pos",
            sql::CATALOG_FOREIGN_KEYS
        ),
        facets: [sql::FACETS[0], sql::FACETS[1], sql::PORTABLE_INDEX_FACETS, sql::FACETS[3]]
            .iter()
            .map(|statement| format!("SELECT scoped.* FROM ({statement}) AS scoped(namespace, relation) WHERE namespace::text COLLATE \"C\"=$1"))
            .collect(),
    };
    let mut snapshot = collect(&mut PostgresReader { client, schema }, "postgres", objects, &queries).await?;

    let statement = format!(
        "SELECT c.relname, f.conname FROM pg_catalog.pg_constraint f
		JOIN pg_catalog.pg_class c ON c.oid=f.conrelid
		JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
		JOIN pg_catalog.pg_class p ON p.oid=f.confrelid
		JOIN pg_catalog.pg_namespace pn ON pn.oid=p.relnamespace
		WHERE n.nspname::text COLLATE \"C\"=$1 AND f.contype='f' AND {} AND NOT (pg_catalog.has_schema_privilege(pn.oid,'USAGE') AND pg_catalog.has_table_privilege(p.oid,'SELECT')
			AND left(pn.nspname,3)<>'pg_' AND pn.nspname<>'information_schema')
		LIMIT 25001",
        sql::VISIBLE
    );
    let (hidden, more) = rows(client, &statement, &[schema], RECORD_LIMIT).await?;
    if more {
        return Err(SchemaError::new(OVER_RECORDS));
    }
    for row in &hidden {
        let (name, constraint) = (text(&row[0])?, text(&row[1])?);
        if let Some(table) = snapshot.tables.iter_mut().find(|table| table.object.name == name) {
            if !table.limitations.iter().any(|section| section == "foreign_keys") {
                table.limitations.push("foreign_keys".into());
            }
            table.facets.remove(&format!("constraint {constraint}"));
        }
    }
    if !chunks.is_empty() {
        for (name, facet, definition) in crate::timescale::schema_facets(client, schema).await? {
            if let Some(table) = snapshot.tables.iter_mut().find(|table| table.object.name == name && table.object.kind == "table") {
                table.facets.insert(facet, hex(&Sha256::digest(definition.as_bytes())));
            }
        }
        if encoded_len(&snapshot)? > BYTE_LIMIT {
            return Err(SchemaError::new(OVER_BYTES));
        }
    }
    if complete && standard_identifiers {
        snapshot.migration_relation_names = relation_names(client, schema).await?;
    }
    add_migration_proofs(client, schema, &mut snapshot).await?;
    Ok((snapshot, complete))
}

/// The statements of a snapshot (`catalogQueries`), each scoped to one namespace.
pub(crate) struct CatalogQueries {
    pub(crate) columns: String,
    pub(crate) foreign_keys: String,
    pub(crate) facets: Vec<String>,
}

/// A connection that reads a namespace's catalog rows as text, with the namespace bound to every statement.
pub(crate) trait CatalogReader {
    async fn read(&mut self, statement: &str, limit: usize) -> Result<(Vec<Row>, bool), SchemaError>;
}

struct PostgresReader<'a> {
    client: &'a tokio_postgres::Client,
    schema: &'a str,
}

impl CatalogReader for PostgresReader<'_> {
    async fn read(&mut self, statement: &str, limit: usize) -> Result<(Vec<Row>, bool), SchemaError> {
        rows(self.client, statement, &[self.schema], limit).await
    }
}

/// A bool scanned from PostgreSQL's `t`/`f` or MySQL's `1`/`0`.
fn truth(cell: &Option<String>) -> Result<bool, SchemaError> {
    match cell.as_deref() {
        Some("t" | "1") => Ok(true),
        Some("f" | "0") => Ok(false),
        _ => Err(SchemaError::new("sql: Scan error: invalid boolean")),
    }
}

/// `collectSchemaSnapshot` with the native scope: columns, foreign keys and fingerprinted definitions of `objects`.
pub(crate) async fn collect<R: CatalogReader>(
    reader: &mut R,
    engine: &'static str,
    objects: Vec<Object>,
    queries: &CatalogQueries,
) -> Result<Snapshot, SchemaError> {
    let mut snapshot = Snapshot {
        engine,
        tables: objects
            .into_iter()
            .map(|object| Table {
                object,
                columns: Vec::new(),
                facets: BTreeMap::new(),
                foreign_keys: Vec::new(),
                migration_append: None,
                migration_indexes: None,
                limitations: Vec::new(),
            })
            .collect(),
        schema_name: String::new(),
        namespaces: Vec::new(),
        scope_complete: None,
        relationships_limited: false,
        migration_relation_names: None,
    };
    if snapshot.tables.is_empty() {
        return Ok(snapshot);
    }
    let index =
        |snapshot: &Snapshot, schema: &str, name: &str| snapshot.tables.iter().position(|table| table.object.schema == schema && table.object.name == name);
    let mut records = 0;
    let mut metadata_bytes = 0;
    let mut count_bytes = |size: usize| {
        metadata_bytes += size;
        if metadata_bytes > BYTE_LIMIT { Err(SchemaError::new(OVER_BYTES)) } else { Ok(()) }
    };
    // Each read shares one record budget, as `read` does.
    let mut read = async |statement: &str, context: &'static str| -> Result<Vec<Row>, SchemaError> {
        let (rows, more) = reader.read(statement, RECORD_LIMIT - records).await.map_err(wrap(context))?;
        records += rows.len();
        if more {
            return Err(wrap(context)(SchemaError::new(OVER_RECORDS)));
        }
        Ok(rows)
    };

    for row in read(&queries.columns, "Read schema columns").await? {
        let scan = || -> Result<_, SchemaError> {
            Ok((
                text(&row[0])?,
                text(&row[1])?,
                Column {
                    name: text(&row[2])?,
                    data_type: text(&row[3])?,
                    nullable: truth(&row[4])?,
                    default: row[5].clone(),
                    primary_key: integer(&row[6])?,
                    options: text(&row[7])?,
                },
            ))
        };
        let (table_schema, table_name, column) = scan().map_err(wrap("Read schema columns"))?;
        if let Some(position) = index(&snapshot, &table_schema, &table_name) {
            let size = column.name.len() + column.data_type.len() + column.options.len() + column.default.as_ref().map_or(0, String::len);
            count_bytes(size).map_err(wrap("Read schema columns"))?;
            snapshot.tables[position].columns.push(column);
        }
    }

    let mut seen: Vec<((usize, String), usize)> = Vec::new();
    for row in read(&queries.foreign_keys, "Read schema foreign keys").await? {
        let fields = (0..11).map(|index| if index == 7 { Ok(String::new()) } else { text(&row[index]) }).collect::<Result<Vec<_>, _>>();
        let fields = fields.map_err(wrap("Read schema foreign keys"))?;
        let Some(position) = index(&snapshot, &fields[0], &fields[1]) else { continue };
        let pair = ColumnPair { from: fields[6].clone(), to: row[7].clone() };
        let size = [3, 4, 5, 8, 9, 10, 6].iter().map(|&index| fields[index].len()).sum::<usize>() + pair.to.as_ref().map_or(0, String::len);
        count_bytes(size).map_err(wrap("Read schema foreign keys"))?;
        let id = (position, fields[2].clone());
        let table = &mut snapshot.tables[position];
        let key = match seen.iter().find(|(seen, _)| *seen == id) {
            Some((_, key)) => *key,
            None => {
                table.foreign_keys.push(ForeignKey {
                    name: fields[3].clone(),
                    target_schema: fields[4].clone(),
                    target_name: fields[5].clone(),
                    columns: Vec::new(),
                    on_update: fields[8].clone(),
                    on_delete: fields[9].clone(),
                    match_type: fields[10].clone(),
                });
                seen.push((id, table.foreign_keys.len() - 1));
                table.foreign_keys.len() - 1
            }
        };
        table.foreign_keys[key].columns.push(pair);
    }

    for statement in &queries.facets {
        for row in read(statement, "Read schema definitions").await? {
            let scan = || -> Result<_, SchemaError> { Ok((text(&row[0])?, text(&row[1])?, text(&row[2])?)) };
            let (table_schema, table_name, name) = scan().map_err(wrap("Read schema definitions"))?;
            let Some(position) = index(&snapshot, &table_schema, &table_name) else { continue };
            let table = &mut snapshot.tables[position];
            if table.facets.contains_key(&name) {
                return Err(wrap("Read schema definitions")(SchemaError::new("The catalog returned ambiguous schema definitions.")));
            }
            count_bytes(name.len() + 64).map_err(wrap("Read schema definitions"))?;
            // Definitions are fingerprinted to keep the reply bounded while still comparing exactly.
            let digest = row[3].as_ref().map_or_else(String::new, |definition| hex(&Sha256::digest(definition.as_bytes())));
            table.facets.insert(name, digest);
        }
    }
    if encoded_len(&snapshot)? > BYTE_LIMIT {
        return Err(SchemaError::new(OVER_BYTES));
    }
    Ok(snapshot)
}

/// Every relation name in the namespace, which index names may not collide with (`postgresMigrationRelationNames`).
/// `None` when the names cannot all be carried.
async fn relation_names(client: &tokio_postgres::Client, schema: &str) -> Result<Option<Vec<String>>, SchemaError> {
    let statement = "SELECT c.relname FROM pg_catalog.pg_class c
		JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
		WHERE n.nspname::text COLLATE pg_catalog.\"C\"=$1
		ORDER BY c.relname::text COLLATE pg_catalog.\"C\" LIMIT 25001";
    let (rows, more) = rows(client, statement, &[schema], RECORD_LIMIT).await?;
    let mut names: Vec<String> = Vec::new();
    for row in &rows {
        let name = text(&row[0])?;
        if !valid_name(&name) || names.last().is_some_and(|last| last.as_str() >= name.as_str()) {
            return Ok(None);
        }
        names.push(name);
    }
    Ok(if more { None } else { Some(names) })
}

/// `postgresAppendSignedDefault`: an integer default the migration can add as a literal, or "".
pub(crate) fn signed_default(expression: &str, add_type: &str) -> String {
    let mut value = expression;
    if let Some(quoted) = expression.strip_prefix('\'') {
        let Some((literal, cast)) = quoted.split_once("'::") else { return String::new() };
        if !signed_integer(literal, add_type) {
            return String::new();
        }
        let int4 = literal.parse::<i32>().is_ok();
        if int4 && cast == "integer" && literal.starts_with('-') || !int4 && cast == "bigint" && add_type == "pg_bigint" {
            value = literal;
        } else {
            return String::new();
        }
    } else if !value.parse::<i32>().is_ok_and(|number| number >= 0) {
        return String::new();
    }
    if signed_integer(value, add_type) { value.to_owned() } else { String::new() }
}

/// `migrationSignedInteger`: a canonical integer that fits the type.
pub(crate) fn signed_integer(value: &str, add_type: &str) -> bool {
    let bits = match add_type {
        "mysql_tinyint" => 8,
        "pg_smallint" | "mysql_smallint" => 16,
        "mysql_mediumint" => 24,
        "pg_integer" | "mysql_integer" => 32,
        "pg_bigint" | "mysql_bigint" => 64,
        _ => return false,
    };
    let Ok(number) = value.parse::<i64>() else { return false };
    let limit = 1i128 << (bits - 1);
    (-limit..limit).contains(&i128::from(number)) && value == number.to_string()
}

/// `postgresMigrationStructure`.
fn structure(properties: &str, facets: &BTreeMap<String, String>) -> Result<String, SchemaError> {
    #[derive(Serialize)]
    #[allow(non_snake_case)]
    struct Structure<'a> {
        Properties: &'a str,
        Facets: &'a BTreeMap<String, String>,
    }
    go_hash(&Structure { Properties: properties, Facets: facets })
}

/// `addPostgresMigrationProofs`: what a migration may append to each fully readable table.
async fn add_migration_proofs(client: &tokio_postgres::Client, schema: &str, snapshot: &mut Snapshot) -> Result<(), SchemaError> {
    let eligible = |table: &Table| table.object.kind == "table" && table.limitations.is_empty();
    if !snapshot.tables.iter().any(eligible) {
        return Ok(());
    }
    let (rows, more) = rows(client, sql::APPEND_PROOFS, &[schema], RECORD_LIMIT).await?;
    if more {
        return Err(SchemaError::new("The schema migration metadata exceeds the snapshot limit."));
    }
    let with_indexes = snapshot.migration_relation_names.is_some();
    let mut properties_of: BTreeMap<String, String> = BTreeMap::new();
    for row in &rows {
        let table_name = text(&row[0])?;
        let properties = text(&row[1])?;
        let declaration = text(&row[3])?;
        let Some(table) = snapshot.tables.iter_mut().find(|table| eligible(table) && table.object.name == table_name) else { continue };
        if table.migration_append.is_none() {
            properties_of.insert(table_name.clone(), properties.clone());
            table.migration_append = Some(AppendProof { structure: String::new(), columns: Vec::new() });
            if with_indexes {
                let non_indexes = table.facets.iter().filter(|(name, _)| !name.starts_with("index ")).map(|(k, v)| (k.clone(), v.clone())).collect();
                table.migration_indexes = Some(IndexesProof { structure: structure(&properties, &non_indexes)?, indexes: Vec::new(), definitions: None });
            }
        }
        let Some(field_name) = row[2].clone() else { continue };
        let position = table.migration_append.as_ref().map_or(0, |proof| proof.columns.len());
        if position >= table.columns.len() || table.columns[position].name != field_name {
            return Err(SchemaError::new("The schema migration column order does not match the native catalog."));
        }
        let column = table.columns[position].clone();
        #[derive(Serialize)]
        #[allow(non_snake_case)]
        struct Declared<'a> {
            Column: &'a Column,
            Declaration: &'a str,
        }
        let digest = go_hash(&Declared { Column: &column, Declaration: &declaration })?;
        let add_type = row[4].clone().unwrap_or_default();
        let mut proof = AppendColumn {
            name: field_name,
            declaration: digest,
            add_type: add_type.clone(),
            add_default: String::new(),
            add_default_constraint: String::new(),
        };
        if !column.nullable {
            proof.add_type = String::new();
            if let (0, Some(default), Some(expression)) = (column.primary_key, &column.default, &row[5])
                && default == expression
            {
                let value = signed_default(expression, &add_type);
                if !value.is_empty() {
                    let constraint = row[6].clone();
                    let has_facet = constraint.as_ref().is_some_and(|name| table.facets.contains_key(&format!("constraint {name}")));
                    if constraint.is_none() || has_facet {
                        proof.add_type = add_type;
                        proof.add_default = value;
                        proof.add_default_constraint = constraint.unwrap_or_default();
                    }
                }
            }
        }
        if let Some(append) = table.migration_append.as_mut() {
            append.columns.push(proof);
        }
    }
    for table in snapshot.tables.iter_mut().filter(|table| eligible(table)) {
        let Some(append) = table.migration_append.as_mut() else { continue };
        if append.columns.len() != table.columns.len() {
            return Err(SchemaError::new("The schema migration proof does not cover the native catalog columns."));
        }
        let mut facets = table.facets.clone();
        for column in &append.columns {
            if !column.add_default_constraint.is_empty() {
                facets.remove(&format!("constraint {}", column.add_default_constraint));
            }
        }
        append.structure = structure(properties_of.get(&table.object.name).map_or("", String::as_str), &facets)?;
    }
    if with_indexes {
        add_migration_indexes(client, schema, snapshot).await?;
    }
    Ok(())
}

/// `addPostgresMigrationIndexes`: plain btree indexes a migration may recreate.
async fn add_migration_indexes(client: &tokio_postgres::Client, schema: &str, snapshot: &mut Snapshot) -> Result<(), SchemaError> {
    let (rows, more) = rows(client, sql::MIGRATION_INDEXES, &[schema], RECORD_LIMIT).await?;
    let mut records = snapshot.migration_relation_names.as_ref().map_or(0, Vec::len);
    for row in &rows {
        let (table_name, name, columns) = (text(&row[0])?, text(&row[1])?, text(&row[2])?);
        let Some(table) = snapshot.tables.iter_mut().find(|table| table.object.name == table_name && table.migration_indexes.is_some()) else {
            continue;
        };
        let columns: Vec<String> = serde_json::from_str(&columns).map_err(|error| SchemaError::new(error.to_string()))?;
        records += 1 + columns.len();
        if records > RECORD_LIMIT {
            drop_migration_indexes(snapshot);
            return Ok(());
        }
        if let Some(proof) = table.migration_indexes.as_mut() {
            proof.indexes.push(MigrationIndex { name, columns });
        }
    }
    if more {
        drop_migration_indexes(snapshot);
    }
    Ok(())
}

/// `validateNativeCatalog`.
pub(crate) fn validate(snapshot: &Snapshot) -> Result<(), SchemaError> {
    let invalid = || SchemaError::new(INVALID_CATALOG);
    let valid_text = |text: &str| !text.contains('\0');
    let mut records = 0;
    let mut tables: Vec<&Object> = Vec::new();
    for table in &snapshot.tables {
        if tables.contains(&&table.object) {
            return Err(invalid());
        }
        tables.push(&table.object);
        records += table.facets.len() + table.columns.len();
        if table.facets.keys().any(|name| name.is_empty() || name.len() > 4096 || !valid_text(name)) {
            return Err(invalid());
        }
        let mut fields: Vec<&str> = Vec::new();
        let mut keys: Vec<i64> = Vec::new();
        for column in &table.columns {
            if !valid_name(&column.name)
                || fields.contains(&column.name.as_str())
                || !valid_text(&column.data_type)
                || column.data_type.is_empty()
                || !valid_text(&column.options)
                || column.default.as_deref().is_some_and(|default| !valid_text(default))
                || column.primary_key < 0
                || (column.primary_key > 0 && keys.contains(&column.primary_key))
            {
                return Err(invalid());
            }
            fields.push(&column.name);
            if column.primary_key > 0 {
                keys.push(column.primary_key);
            }
        }
        if !table.limitations.iter().any(|section| section == "columns") && keys.iter().any(|&ordinal| ordinal > keys.len() as i64) {
            return Err(invalid());
        }
        let mut names: Vec<&str> = Vec::new();
        for key in &table.foreign_keys {
            if !valid_name(&key.name)
                || names.contains(&key.name.as_str())
                || !valid_name(&key.target_schema)
                || !valid_name(&key.target_name)
                || key.columns.is_empty()
            {
                return Err(invalid());
            }
            names.push(&key.name);
            records += key.columns.len();
            let mut mapped: Vec<&str> = Vec::new();
            for pair in &key.columns {
                if !valid_name(&pair.from) || mapped.contains(&pair.from.as_str()) || !pair.to.as_deref().is_some_and(valid_name) {
                    return Err(invalid());
                }
                mapped.push(&pair.from);
            }
        }
        if records > RECORD_LIMIT {
            return Err(SchemaError::new(OVER_RECORDS));
        }
    }
    Ok(())
}

/// `requireVisibleCatalogObject` with the Go driver's error texts: the object must still be in the object list of
/// PostgreSQL or CockroachDB, with the same kind.
pub(crate) async fn require_visible_in(client: &tokio_postgres::Client, object: &Object, cockroach: bool) -> Result<(), SchemaError> {
    if object.name.is_empty() || object.name.contains('\0') || object.schema.contains('\0') {
        return Err(SchemaError::new("Choose an object from the catalog."));
    }
    let key = |sql: &str| format!("CAST({sql} AS text) COLLATE \"C\"");
    let statement = format!(
        "SELECT object_schema, object_name, object_kind FROM ({}) AS candidate WHERE {} = {} AND {} = {} LIMIT 2",
        if cockroach { crate::cockroach::object_list_source().into() } else { std::borrow::Cow::Borrowed(sql::OBJECT_LIST_SOURCE) },
        key("object_schema"),
        key("$1"),
        key("object_name"),
        key("$2"),
    );
    let (found, more) = rows(client, &statement, &[&object.schema, &object.name], 1).await?;
    let mut objects = Vec::new();
    for row in &found {
        objects.push(Object { schema: text(&row[0])?, name: text(&row[1])?, kind: text(&row[2])? });
    }
    if more || objects != [object.clone()] {
        return Err(SchemaError::new("The selected object is no longer visible with the same catalog identity."));
    }
    Ok(())
}

/// Foreign-key column mappings an inspection may read (`relationshipMappingLimit`).
const RELATIONSHIP_MAPPINGS: usize = 1000;
/// The relationship metadata an inspection may return (`relationshipByteLimit`).
const RELATIONSHIP_BYTES: usize = 256 * 1024;
const INCOMPLETE_RELATIONSHIP: &str = "The database returned an incomplete foreign-key mapping for the selected object.";
const RELATIONSHIP_SIZE: &str = "The selected object's relationship metadata exceeds 256 KiB.";

/// `object-relationships` (`readObjectRelationships`): the selected relation and the tables its foreign keys connect
/// it to, with those keys.
pub async fn object_relationships(source: &Source, object: &Object) -> Result<Snapshot, SchemaError> {
    if source.engine == "mysql" {
        return object_relationships_mysql(source, object).await;
    }
    let cockroach = source.is_cockroach();
    postgres::with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| {
        let client = &session.client;
        // CockroachDB runs every transaction serializable unless its cluster enables REPEATABLE READ: ask for the
        // read-only transaction it always has rather than an isolation level it may silently change.
        execute(client, if cockroach { "begin read only" } else { "begin isolation level repeatable read read only" }).await?;
        execute(client, "SET LOCAL search_path TO pg_catalog").await?;
        require_visible_in(client, object, cockroach).await?;
        let mappings = if object.kind != "view" && object.kind != "materialized view" {
            let statement = format!("{} LIMIT {}", sql::RELATIONSHIPS, RELATIONSHIP_MAPPINGS + 1);
            rows(client, &statement, &[&object.schema, &object.name], usize::MAX).await?.0
        } else {
            Vec::new()
        };
        let snapshot = relationship_snapshot(if cockroach { "cockroach" } else { "postgres" }, object, &mappings)?;
        checked_relationships(&snapshot)?;
        // The Go driver rolls back in a deferred call and ignores its result.
        let _ = client.batch_execute("rollback").await;
        Ok(snapshot)
    })
    .await
}

/// `readObjectRelationships` for MySQL.
async fn object_relationships_mysql(source: &Source, object: &Object) -> Result<Snapshot, SchemaError> {
    use crate::mysql_catalog as catalog;
    let deadline = std::time::Instant::now() + DEFAULT_OPERATION_TIMEOUT;
    crate::mysql::run_conn(source, DEFAULT_OPERATION_TIMEOUT, deadline, false, async |conn: &mut crate::mysql::Conn| {
        catalog::begin_read_only(conn).await?;
        catalog::require_visible(conn, object).await?;
        if object.kind == "view" || object.kind == "materialized view" {
            let snapshot = relationship_snapshot("mysql", object, &[])?;
            checked_relationships(&snapshot)?;
            let _ = conn.exec("ROLLBACK").await;
            return Ok(snapshot);
        }
        let statement = format!("{MYSQL_RELATIONSHIPS} LIMIT {}", RELATIONSHIP_MAPPINGS + 1);
        let arguments = [object.schema.as_str(), object.name.as_str(), object.schema.as_str(), object.name.as_str()];
        let (mappings, _) = catalog::rows(conn, &statement, &arguments, usize::MAX).await?;
        let snapshot = relationship_snapshot("mysql", object, &mappings)?;
        verify_mysql_mappings(conn, &snapshot.tables).await?;
        checked_relationships(&snapshot)?;
        let _ = conn.exec("ROLLBACK").await;
        Ok(snapshot)
    })
    .await
}

const MYSQL_RELATIONSHIPS: &str = "SELECT k.TABLE_SCHEMA,k.TABLE_NAME,'table',k.CONSTRAINT_NAME,k.CONSTRAINT_NAME,
	p.TABLE_SCHEMA,p.TABLE_NAME,
	k.COLUMN_NAME,k.REFERENCED_COLUMN_NAME,r.UPDATE_RULE,r.DELETE_RULE,r.MATCH_OPTION,
	'table',k.ORDINAL_POSITION
	FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE k
	JOIN INFORMATION_SCHEMA.TABLES s ON s.TABLE_SCHEMA=k.TABLE_SCHEMA AND s.TABLE_NAME=k.TABLE_NAME
		AND BINARY s.TABLE_SCHEMA=BINARY k.TABLE_SCHEMA AND BINARY s.TABLE_NAME=BINARY k.TABLE_NAME
	JOIN INFORMATION_SCHEMA.TABLES p ON p.TABLE_SCHEMA=k.REFERENCED_TABLE_SCHEMA AND p.TABLE_NAME=k.REFERENCED_TABLE_NAME
		AND BINARY p.TABLE_SCHEMA=BINARY k.REFERENCED_TABLE_SCHEMA AND BINARY p.TABLE_NAME=BINARY k.REFERENCED_TABLE_NAME
		AND p.TABLE_SCHEMA=DATABASE() AND BINARY p.TABLE_SCHEMA=BINARY k.TABLE_SCHEMA
		AND p.TABLE_TYPE IN ('BASE TABLE','SYSTEM VERSIONED')
	LEFT JOIN INFORMATION_SCHEMA.REFERENTIAL_CONSTRAINTS r
	ON r.CONSTRAINT_SCHEMA=k.CONSTRAINT_SCHEMA AND r.CONSTRAINT_NAME=k.CONSTRAINT_NAME AND r.TABLE_NAME=k.TABLE_NAME
		AND BINARY r.CONSTRAINT_SCHEMA=BINARY k.CONSTRAINT_SCHEMA AND BINARY r.TABLE_NAME=BINARY k.TABLE_NAME
		AND BINARY r.CONSTRAINT_NAME=BINARY k.CONSTRAINT_NAME
		AND BINARY r.UNIQUE_CONSTRAINT_SCHEMA=BINARY p.TABLE_SCHEMA AND BINARY r.REFERENCED_TABLE_NAME=BINARY p.TABLE_NAME
	WHERE k.TABLE_SCHEMA=DATABASE() AND k.REFERENCED_TABLE_NAME IS NOT NULL
		AND ((BINARY k.TABLE_SCHEMA=BINARY ? AND BINARY k.TABLE_NAME=BINARY ?)
			OR (BINARY p.TABLE_SCHEMA=BINARY ? AND BINARY p.TABLE_NAME=BINARY ?))
	ORDER BY k.TABLE_SCHEMA,k.TABLE_NAME,k.CONSTRAINT_NAME,k.ORDINAL_POSITION";

/// `checkedRelationshipSnapshot`.
fn checked_relationships(snapshot: &Snapshot) -> Result<(), SchemaError> {
    if crate::json::go_encode(snapshot).map_or(true, |encoded| encoded.len() > RELATIONSHIP_BYTES) {
        return Err(SchemaError::new(RELATIONSHIP_SIZE));
    }
    Ok(())
}

/// The relationship snapshot of `object` from its foreign-key column mappings (the loop of
/// `readObjectRelationships`).
fn relationship_snapshot(engine: &'static str, object: &Object, mappings: &[Vec<Option<String>>]) -> Result<Snapshot, SchemaError> {
    let mut snapshot = Snapshot {
        engine,
        tables: Vec::new(),
        schema_name: String::new(),
        namespaces: Vec::new(),
        scope_complete: None,
        relationships_limited: false,
        migration_relation_names: None,
    };
    let mut table_indexes: HashMap<(String, String), usize> = HashMap::new();
    let mut add_table = |snapshot: &mut Snapshot, peer: Object| -> usize {
        let key = (peer.schema.clone(), peer.name.clone());
        if let Some(&index) = table_indexes.get(&key) {
            return index;
        }
        snapshot.tables.push(Table {
            object: peer,
            columns: Vec::new(),
            facets: BTreeMap::new(),
            foreign_keys: Vec::new(),
            migration_append: None,
            migration_indexes: None,
            limitations: Vec::new(),
        });
        table_indexes.insert(key, snapshot.tables.len() - 1);
        snapshot.tables.len() - 1
    };
    add_table(&mut snapshot, object.clone());
    // Each foreign key's index in its table, or `None` for one the server did not disclose.
    let mut key_indexes: HashMap<(String, String, String), Option<usize>> = HashMap::new();
    let mut metadata = object.schema.len() + object.name.len() + object.kind.len();
    for (count, row) in mappings.iter().enumerate() {
        if count + 1 > RELATIONSHIP_MAPPINGS {
            return Err(SchemaError::new(format!("Relationship inspection supports up to {RELATIONSHIP_MAPPINGS} foreign-key column mappings.")));
        }
        let source = Object { schema: text(&row[0])?, name: text(&row[1])?, kind: text(&row[2])? };
        let id = text(&row[3])?;
        let (name, target_schema, target_name, from) = (text(&row[4])?, text(&row[5])?, text(&row[6])?, text(&row[7])?);
        let to = row[8].clone();
        let (on_update, on_delete, match_type, target_kind) = (row[9].clone(), row[10].clone(), row[11].clone(), row[12].clone());
        let ordinal = integer(&row[13])?;
        let length = |value: &Option<String>| value.as_ref().map_or(0, String::len);
        metadata += source.schema.len()
            + source.name.len()
            + source.kind.len()
            + id.len()
            + name.len()
            + target_schema.len()
            + target_name.len()
            + from.len()
            + length(&on_update)
            + length(&on_delete)
            + length(&match_type)
            + length(&target_kind)
            + length(&to);
        if metadata > RELATIONSHIP_BYTES {
            return Err(SchemaError::new(RELATIONSHIP_SIZE));
        }
        let key = (source.schema.clone(), source.name.clone(), id);
        let known = key_indexes.get(&key).copied();
        let (Some(on_update), Some(on_delete), Some(match_type)) = (on_update, on_delete, match_type) else {
            if engine != "mysql" || matches!(known, Some(Some(_))) {
                return Err(SchemaError::new(INCOMPLETE_RELATIONSHIP));
            }
            // Some MySQL-compatible servers disclose the column row without disclosing its constraint. Neither the
            // edge nor its peer is included.
            snapshot.relationships_limited = true;
            key_indexes.insert(key, None);
            continue;
        };
        if known == Some(None) {
            return Err(SchemaError::new(INCOMPLETE_RELATIONSHIP));
        }
        if let Some(kind) = target_kind {
            add_table(&mut snapshot, Object { schema: target_schema.clone(), name: target_name.clone(), kind });
        }
        let source_index = add_table(&mut snapshot, source);
        let table = &mut snapshot.tables[source_index];
        let index = match known {
            Some(Some(index)) => index,
            _ => {
                table.foreign_keys.push(ForeignKey { name, target_schema, target_name, columns: Vec::new(), on_update, on_delete, match_type });
                key_indexes.insert(key, Some(table.foreign_keys.len() - 1));
                table.foreign_keys.len() - 1
            }
        };
        let pairs = &mut table.foreign_keys[index].columns;
        if ordinal != pairs.len() as i64 + 1 {
            return Err(SchemaError::new(INCOMPLETE_RELATIONSHIP));
        }
        pairs.push(ColumnPair { from, to });
    }
    Ok(snapshot)
}

/// `verifyMySQLRelationshipMappings`: the catalog can hide single source columns of a foreign key from a user
/// without a SELECT grant on the table, so its mapping is compared with the table's definition.
async fn verify_mysql_mappings(conn: &mut crate::mysql::Conn, tables: &[Table]) -> Result<(), SchemaError> {
    use crate::mysql_catalog as catalog;
    let sources: Vec<&Table> = tables.iter().filter(|table| !table.foreign_keys.is_empty()).collect();
    if sources.is_empty() {
        return Ok(());
    }
    let names: Vec<&str> = sources.iter().map(|table| table.object.name.as_str()).collect();
    let (covers_database, covered) = catalog::select_grants(conn, &names).await?;
    if covers_database {
        return Ok(());
    }
    let mut mode = None;
    let mut budget = catalog::DDL_BYTE_LIMIT as isize;
    for table in sources {
        if covered.contains(&table.object.name) {
            continue;
        }
        let (ansi_quotes, escape_strings) = match mode {
            Some(mode) => mode,
            None => *mode.insert(catalog::ddl_mode(conn).await?),
        };
        let definition =
            catalog::create_table(conn, &table.object).await.map_err(wrap("The MySQL connection cannot rule out an incomplete foreign-key mapping"))?;
        budget -= definition.len() as isize;
        if budget < 0 {
            return Err(SchemaError::new("The MySQL foreign-key definitions exceed the relationship verification limit."));
        }
        let (keys, _) = catalog::create_table_fields(&definition, ansi_quotes, escape_strings);
        if table.foreign_keys.iter().any(|key| keys.get(&key.name).copied().unwrap_or(0) != key.columns.len()) {
            return Err(SchemaError::new("The MySQL connection returned an incomplete foreign-key mapping that could not be verified."));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_defaults_follow_go() {
        for (expression, add_type, want) in [
            ("5", "pg_integer", "5"),
            ("0", "pg_smallint", "0"),
            ("-5", "pg_integer", ""),
            ("'-5'::integer", "pg_integer", "-5"),
            ("'-5'::bigint", "pg_bigint", ""),
            ("'3000000000'::bigint", "pg_bigint", "3000000000"),
            ("'-3000000000'::bigint", "pg_bigint", "-3000000000"),
            ("40000", "pg_smallint", ""),
            ("05", "pg_integer", ""),
            ("'5'::integer", "pg_integer", ""),
            ("nextval('s'::regclass)", "pg_integer", ""),
            ("5", "pg_numeric", ""),
        ] {
            assert_eq!(signed_default(expression, add_type), want, "{expression} {add_type}");
        }
    }

    #[test]
    fn hashes_use_go_json() {
        let column = Column { name: "a<b".into(), data_type: "integer".into(), nullable: false, default: None, primary_key: 1, options: "[]".into() };
        #[derive(Serialize)]
        #[allow(non_snake_case)]
        struct Declared<'a> {
            Column: &'a Column,
            Declaration: &'a str,
        }
        let encoded = crate::json::go_encode(&Declared { Column: &column, Declaration: "d" }).unwrap();
        assert_eq!(
            encoded,
            r#"{"Column":{"name":"a\u003cb","type":"integer","nullable":false,"default":null,"primary_key":1,"options":"[]"},"Declaration":"d"}"#
        );
    }

    /// The PostgreSQL cases of `TestMigrationSignedDefaultRejectsUnprovedDeclarations` in `native_migration_test.go`.
    #[test]
    fn go_unproved_signed_defaults() {
        for (expression, add_type) in [
            ("32768", "pg_smallint"),
            ("'-32769'::integer", "pg_smallint"),
            ("'-2147483649'::bigint", "pg_integer"),
            ("'9223372036854775808'::bigint", "pg_bigint"),
            ("'-7'::bigint", "pg_bigint"),
            ("7 + 0", "pg_integer"),
            ("'7'::integer", "pg_integer"),
            ("07", "pg_integer"),
            ("7", "pg_numeric"),
        ] {
            assert_eq!(signed_default(expression, add_type), "", "{add_type} {expression}");
        }
    }

    /// `TestNativeSchemaMetadataValidationDoesNotTreatPartialKeysAsComplete` in `native_schema_test.go`.
    #[test]
    fn go_partial_keys_are_not_complete() {
        let column = Column { name: "later_key".into(), data_type: "integer".into(), nullable: false, default: None, primary_key: 2, options: String::new() };
        let mut snapshot = Snapshot {
            engine: "postgres",
            tables: vec![Table {
                object: Object { schema: "exact".into(), name: "composite".into(), kind: "table".into() },
                columns: vec![column.clone()],
                facets: BTreeMap::new(),
                foreign_keys: Vec::new(),
                migration_append: None,
                migration_indexes: None,
                limitations: Vec::new(),
            }],
            schema_name: String::new(),
            namespaces: Vec::new(),
            scope_complete: None,
            relationships_limited: false,
            migration_relation_names: None,
        };
        assert!(validate(&snapshot).is_err());
        snapshot.tables[0].limitations = vec!["columns".into()];
        assert!(validate(&snapshot).is_ok());
        snapshot.tables[0].columns.push(column);
        assert!(validate(&snapshot).is_err());
    }

    /// The PostgreSQL namespace cases of `TestNativeSchemaValidatesReadOnlyScopeBeforeConnecting`; the others go to the
    /// Go build (see `request.rs`).
    #[test]
    fn go_namespaces_are_checked_before_connecting() {
        assert!(!valid_name(""));
        assert!(!valid_name("bad\0"));
        assert!(valid_name("Exact namespace"));
    }
}
