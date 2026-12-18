//! Native, read-only SQLite catalog and query previews for Dataflect.

use std::path::Path;
use std::time::{Duration, Instant};

use rusqlite::config::DbConfig;
use rusqlite::fallible_iterator::FallibleIterator;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::types::ValueRef;
use rusqlite::{Batch, Connection, OpenFlags};
pub use sql_format::{
    Engine as SqlDialect, MAX_SCRIPT_STATEMENTS, builtin_function_candidates, common_function_candidates, null_comparison_fix, timescale_function_candidates,
    statement_at as sql_statement_at, statement_spans as sql_statement_spans,
};

/// Format a SQLite editor draft without executing it. Returns `None` when it is already formatted.
///
/// # Errors
/// Returns an error when the shared formatter cannot safely format the draft.
pub fn format_sqlite(sql: &str) -> Result<Option<String>, &'static str> {
    sql_format::format(sql, sql_format::Engine::Sqlite)
}

mod browse;
mod cancel;
mod edits;
mod export;
mod file_identity;
mod import_source;
mod import_sqlite;
mod inspection;
mod parameters;
mod postgres_snapshot;
mod recovery;
mod schema;
mod script;
mod statement_check;
pub use browse::{
    BrowseFilter, BrowseRequest, BrowseSort, DEFAULT_RELATION_PAGE_SIZE, MAX_RELATION_FILTER_BYTES, MAX_RELATION_FILTERS, MAX_RELATION_PAGE,
    MAX_RELATION_SORTS, SortDirection, sqlite_inspectable_relation_page, sqlite_relation_page,
};
pub use cancel::QueryCancellation;
pub use edits::{
    ConflictRow, EditCapabilities, EditColumn, EditConflict, EditError, EditValue, ReviewedEdits, ReviewedStatement, RowEdit, sqlite_apply_edits,
    sqlite_edit_capabilities, sqlite_edit_capabilities_from_identity, sqlite_plan_edits, sqlite_plan_edits_from_identity,
};
pub use export::{ExportFormat, ExportSource, ExportSummary, csv_requires_formula_escape, sqlite_export, sqlite_export_with_parameters};
pub use file_identity::SqliteFileIdentity;
pub use import_source::{ImportDocument, ImportParseError, ImportParseErrorKind, ImportSourceValue};
pub use import_sqlite::{
    SqliteImportError, SqliteImportInspection, SqliteImportMapping, SqliteImportReview, SqliteImportTargetField, sqlite_import_apply, sqlite_import_inspect,
    sqlite_import_inspect_from_identity, sqlite_import_preview,
};
use inspection::RetainedCells;
pub use inspection::{ExactCell, InspectablePreview};
pub use parameters::{SqlParameter, SqlReadMode, SqlReadOutcome, sqlite_read_with_parameters};
pub use postgres_snapshot::{SqlitePostgresColumn, SqlitePostgresSnapshot, SqliteTransferIssue, sqlite_postgres_snapshot, sqlite_postgres_type};
pub use recovery::{SqliteRecoveryError, sqlite_recovery_copy, sqlite_recovery_copy_from_identity};
pub use rusqlite::ErrorCode as SqliteErrorCode;
pub use schema::{
    SchemaColumn, SchemaColumnKind, SchemaForeignKey, SchemaForeignKeyColumn, SchemaIndex, SchemaIndexOrigin, SchemaIndexPart, SchemaIndexPartKind,
    SchemaInventory, SchemaRelation, SchemaTrigger, sqlite_schema,
};
pub use script::{
    SqlScriptOutcome, SqlScriptPreview, sqlite_inspectable_script_cancellable, sqlite_script_with_parameters, sqlite_script_with_parameters_and_started,
};
pub use statement_check::{SqliteStatementDiagnostic, sqlite_check_statement};

const MAX_OBJECTS: u16 = 1_000;
const MAX_COMPLETION_COLUMNS: usize = 4_096;
const MAX_COMPLETION_IDENTIFIER_BYTES: usize = 512;
const MAX_COMPLETION_BYTES: usize = 256 * 1024;
const MAX_SQL_BYTES: usize = 128 * 1024;
const MAX_ROWS: usize = 200;
const MAX_COLUMNS: usize = 32;
const MAX_TEXT_BYTES: usize = 192;
const MAX_BLOB_BYTES: usize = 64;
const QUERY_TIMEOUT: Duration = Duration::from_secs(5);
/// A read the person can cancel needs no short guard: the cap only stops one that was forgotten.
const CANCELLABLE_QUERY_TIMEOUT: Duration = Duration::from_secs(300);

/// A SQLite table or view in the main schema.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Relation {
    /// Exact name from the SQLite catalog.
    pub name: String,
    /// Whether the relation is a table or view.
    pub kind: RelationKind,
}

/// The SQLite relation kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelationKind {
    Table,
    View,
}

/// Exact SQLite table or view names and visible column names for SQL completion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionRelation {
    pub name: String,
    pub columns: Vec<String>,
}

/// One cell in a bounded query preview.
#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    Null,
    Integer(i64),
    Real(f64),
    Text {
        value: String,
        /// False if the preview was clipped or contains UTF-8 replacements.
        complete: bool,
    },
    Blob {
        prefix: Vec<u8>,
        /// Byte length before clipping.
        length: usize,
    },
}

/// The rows and columns available to display in the workbench.
#[derive(Debug, Clone, PartialEq)]
pub struct Preview {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Cell>>,
    pub more_rows: bool,
    pub hidden_columns: usize,
}

/// A native SQLite operation failed.
#[derive(Debug)]
pub enum Error {
    Sqlite(rusqlite::Error),
    InvalidQuery,
    /// One-based position of a statement that cannot run in a read-only script.
    UnsupportedScriptStatement(usize),
    InvalidParameter(&'static str),
    Cancelled,
    CatalogLimit,
    RelationUnavailable,
    InvalidBrowse(&'static str),
    InvalidExport(&'static str),
    InvalidTransfer(SqliteTransferIssue),
    ExportIo(std::io::Error),
    SchemaLimit,
    InvalidSchema(&'static str),
    /// SQLite stopped the statement at the read's time limit, in whole seconds.
    TimedOut(u64),
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sqlite(error) => error.fmt(formatter),
            Self::InvalidQuery => formatter.write_str("Enter one read-only SQL statement that returns rows."),
            Self::UnsupportedScriptStatement(ordinal) => write!(formatter, "Statement {ordinal} is unsupported in a read-only script."),
            Self::InvalidParameter(message) => formatter.write_str(message),
            Self::Cancelled => formatter.write_str("The SQLite query was cancelled."),
            Self::CatalogLimit => write!(formatter, "The SQLite catalog contains more than {MAX_OBJECTS} tables and views."),
            Self::RelationUnavailable => formatter.write_str("The SQLite table or view is no longer available."),
            Self::InvalidBrowse(message) => formatter.write_str(message),
            Self::InvalidExport(message) => formatter.write_str(message),
            Self::InvalidTransfer(issue) => std::fmt::Display::fmt(issue, formatter),
            Self::ExportIo(error) => error.fmt(formatter),
            Self::SchemaLimit => formatter.write_str("The SQLite schema exceeds the inventory limits."),
            Self::InvalidSchema(message) => formatter.write_str(message),
            Self::TimedOut(seconds) => write!(formatter, "The query reached its {seconds} second limit."),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sqlite(error) => Some(error),
            Self::ExportIo(error) => Some(error),
            Self::InvalidQuery
            | Self::UnsupportedScriptStatement(_)
            | Self::InvalidParameter(_)
            | Self::Cancelled
            | Self::CatalogLimit
            | Self::RelationUnavailable
            | Self::InvalidBrowse(_)
            | Self::InvalidExport(_)
            | Self::InvalidTransfer(_)
            | Self::SchemaLimit
            | Self::InvalidSchema(_)
            | Self::TimedOut(_) => None,
        }
    }
}

impl Error {
    /// The SQLite result code behind this error, if SQLite reported one.
    #[must_use]
    pub fn sqlite_code(&self) -> Option<rusqlite::ErrorCode> {
        match self {
            Self::Sqlite(error) => error.sqlite_error_code(),
            _ => None,
        }
    }
}

/// Name the time limit when SQLite interrupted a read that nobody cancelled. The progress handler
/// interrupts at the deadline, so an interruption without a cancellation is the deadline.
fn name_deadline<T>(result: Result<T, Error>, limit: Duration) -> Result<T, Error> {
    match result {
        Err(error) if error.sqlite_code() == Some(rusqlite::ErrorCode::OperationInterrupted) => Err(Error::TimedOut(limit.as_secs())),
        result => result,
    }
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

/// List user tables and views. Call from a background task.
///
/// # Errors
///
/// Returns an error for unreadable databases or catalogs above the object limit.
pub fn sqlite_relations(path: &Path) -> Result<Vec<Relation>, Error> {
    let (relations, more) = sqlite_catalog_page(path)?;
    if more { Err(Error::CatalogLimit) } else { Ok(relations) }
}

/// Read the first page of visible SQLite tables and views for the browser.
pub fn sqlite_catalog_page(path: &Path) -> Result<(Vec<Relation>, bool), Error> {
    name_deadline(open_read_only(path).and_then(|connection| sqlite_relation_page_on(&connection, None)), QUERY_TIMEOUT)
}

/// Look up one exact user relation in the main schema without scanning table rows.
pub fn sqlite_lookup_relation(path: &Path, name: &str) -> Result<Option<Relation>, Error> {
    use rusqlite::OptionalExtension;
    let db = open_read_only(path)?;
    Ok(db
        .query_row(
            "SELECT name,type FROM main.sqlite_schema WHERE name=?1 COLLATE BINARY AND type IN ('table','view') AND name NOT GLOB 'sqlite_*' LIMIT 1",
            [name],
            |row| Ok(Relation { name: row.get(0)?, kind: if row.get::<_, String>(1)? == "table" { RelationKind::Table } else { RelationKind::View } }),
        )
        .optional()?)
}

/// Search names across the main schema, returning up to 100 matching tables and views.
/// The boolean indicates further matches. Wildcards in the search term are literal.
///
/// # Errors
/// Rejects empty, oversized or NUL-containing terms and reports cancellation or SQLite errors.
pub fn sqlite_search_relations(path: &Path, query: &str, cancel: &QueryCancellation) -> Result<(Vec<Relation>, bool), Error> {
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    if query.is_empty() || query.len() > 1024 || query.contains('\0') {
        return Err(Error::InvalidBrowse("Object search requires 1 to 1,024 bytes without NUL characters."));
    }
    const PAGE: usize = 100;
    let connection = open_read_only_with_cancel(path, Some(cancel))?;
    let mut statement = connection.prepare(
        "SELECT name,type FROM main.sqlite_schema
         WHERE type IN ('table','view') AND name NOT GLOB 'sqlite_*'
         AND instr(lower('main.' || name),lower(?1)) > 0
         ORDER BY name COLLATE NOCASE, name LIMIT ?2",
    )?;
    let rows = statement.query(rusqlite::params![query, PAGE as i64 + 1])?;
    let result = read_relation_page(rows, PAGE);
    if cancel.is_cancelled() { Err(Error::Cancelled) } else { result }
}

fn sqlite_relation_page_on(connection: &Connection, name_length_limit: Option<i64>) -> Result<(Vec<Relation>, bool), Error> {
    let mut statement = connection.prepare(
        "SELECT name, type FROM main.sqlite_schema
         WHERE type IN ('table', 'view') AND name NOT GLOB 'sqlite_*'
           AND (?1 IS NULL OR length(name) <= ?1)
         ORDER BY name COLLATE NOCASE, name
         LIMIT ?2",
    )?;
    read_relation_page(statement.query(rusqlite::params![name_length_limit, MAX_OBJECTS + 1])?, usize::from(MAX_OBJECTS))
}

fn read_relation_page(mut rows: rusqlite::Rows<'_>, limit: usize) -> Result<(Vec<Relation>, bool), Error> {
    let mut relations = Vec::new();
    while let Some(row) = rows.next()? {
        if relations.len() == limit {
            return Ok((relations, true));
        }
        let kind = if row.get::<_, String>(1)? == "table" { RelationKind::Table } else { RelationKind::View };
        relations.push(Relation { name: row.get(0)?, kind });
    }
    Ok((relations, false))
}

/// Read the main schema's table, view, and column names without reading table rows.
/// Call from a background task. Oversized identifiers and columns beyond the
/// completion budgets are omitted.
///
/// # Errors
///
/// Returns an error for unreadable databases. Completion metadata is bounded.
pub fn sqlite_completion_catalog(path: &Path) -> Result<Vec<CompletionRelation>, Error> {
    let mut connection = open_read_only(path)?;
    let (relations, _) = sqlite_relation_page_on(&connection, Some(MAX_COMPLETION_IDENTIFIER_BYTES as i64))?;
    completion_on_connection(&mut connection, &relations).map(|(completion, _)| completion)
}

/// The relation tree and bounded SQL completion metadata from one read snapshot.
pub struct CatalogRefresh {
    pub more_relations: bool,
    pub relations: Vec<Relation>,
    pub completion: Vec<CompletionRelation>,
    pub completion_complete: bool,
}

/// Refresh the tree and SQL completion from the same read-only SQLite snapshot.
///
/// # Errors
///
/// Returns an error if the file cannot be read. Larger relation trees return the first catalog page.
pub fn sqlite_relations_and_completion(path: &Path) -> Result<CatalogRefresh, Error> {
    let mut connection = open_read_only(path)?;
    // Keep the schema snapshot pinned until all PRAGMA table_xinfo reads finish.
    // Dropping the read-only connection ends the transaction.
    connection.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Transaction { operation: rusqlite::hooks::TransactionOperation::Begin } => Authorization::Allow,
        _ => authorize_read(context),
    }))?;
    connection.execute_batch("BEGIN")?;
    let (relations, more_relations) = sqlite_relation_page_on(&connection, None)?;
    let (completion, completion_complete) = completion_on_connection(&mut connection, &relations)?;
    Ok(CatalogRefresh { relations, more_relations, completion, completion_complete: completion_complete && !more_relations })
}

fn completion_on_connection(connection: &mut Connection, relations: &[Relation]) -> Result<(Vec<CompletionRelation>, bool), Error> {
    connection.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Pragma { pragma_name: "table_xinfo", pragma_value: Some(_) } if context.database_name == Some("main") && context.accessor.is_none() => {
            Authorization::Allow
        }
        _ => authorize_read(context),
    }))?;

    let mut remaining_bytes = MAX_COMPLETION_BYTES;
    let mut remaining_columns = MAX_COMPLETION_COLUMNS;
    let mut catalog = Vec::with_capacity(relations.len());
    let mut complete = true;
    for relation in relations {
        if !completion_identifier_fits(&relation.name, remaining_bytes) {
            complete = false;
            continue;
        }
        remaining_bytes -= relation.name.len();
        catalog.push((relation.kind, CompletionRelation { name: relation.name.clone(), columns: Vec::new() }));
    }
    for (kind, relation) in &mut catalog {
        if remaining_columns == 0 || remaining_bytes == 0 {
            complete = false;
            break;
        }
        // The built-in pragma cannot be shadowed by a user table with the
        // same name as the table-valued pragma function.
        let sql = format!("PRAGMA main.table_xinfo({})", quote_identifier(&relation.name));
        let mut statement = match connection.prepare(&sql) {
            Ok(statement) => statement,
            Err(rusqlite::Error::SqliteFailure(error, _)) if *kind == RelationKind::View && error.extended_code == rusqlite::ffi::SQLITE_ERROR => {
                // A view can outlive its source tables.
                complete = false;
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        let mut rows = statement.query([])?;
        while remaining_columns > 0 && remaining_bytes > 0 {
            let Some(row) = rows.next()? else { break };
            if row.get::<_, i64>(6)? == 1 {
                continue;
            }
            let name: &str =
                row.get_ref(1)?.as_str().map_err(|error| rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(error)))?;
            if completion_identifier_fits(name, remaining_bytes) {
                remaining_bytes -= name.len();
                remaining_columns -= 1;
                relation.columns.push(name.to_owned());
            } else {
                complete = false;
            }
        }
        complete &= remaining_columns > 0 && remaining_bytes > 0;
    }
    Ok((catalog.into_iter().map(|(_, relation)| relation).collect(), complete))
}

fn completion_identifier_fits(name: &str, remaining_bytes: usize) -> bool {
    name.len() <= remaining_bytes.min(MAX_COMPLETION_IDENTIFIER_BYTES) && !name.contains('\0')
}

fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Preview one read-only SQL statement. Call from a background task.
///
/// # Errors
///
/// Returns an error for statements without rows, SQL that changes connection
/// or database state, invalid SQL, and SQLite execution errors.
pub fn sqlite_preview(path: &Path, sql: &str) -> Result<Preview, Error> {
    validate_preview_sql(sql)?;
    let connection = open_read_only(path)?;
    preview_on_connection(&connection, sql)
}

/// Preview one read-only SQL statement with cancellation. Call from a background task.
///
/// # Errors
/// Returns the same errors as [`sqlite_preview`], or [`Error::Cancelled`] if the
/// cancellation signal is set before or during the preview.
pub fn sqlite_preview_cancellable(path: &Path, sql: &str, cancellation: &QueryCancellation) -> Result<Preview, Error> {
    preview_cancellable(path, sql, cancellation, preview_on_connection)
}

/// Preview one read-only statement while retaining bounded exact cell values.
/// Call from a background task.
///
/// # Errors
/// Returns the same errors as [sqlite_preview_cancellable].
pub fn sqlite_inspectable_preview_cancellable(path: &Path, sql: &str, cancellation: &QueryCancellation) -> Result<InspectablePreview, Error> {
    preview_cancellable(path, sql, cancellation, inspectable_preview_on_connection)
}

/// Produce the estimated SQLite query plan without executing the statement.
/// Call from a background task.
///
/// # Errors
/// Returns the same errors as [`sqlite_preview_cancellable`], and rejects
/// statements already prefixed with EXPLAIN.
pub fn sqlite_explain_cancellable(path: &Path, sql: &str, cancellation: &QueryCancellation) -> Result<Preview, Error> {
    preview_cancellable(path, sql, cancellation, explain_on_connection)
}

fn preview_cancellable<T>(
    path: &Path,
    sql: &str,
    cancellation: &QueryCancellation,
    preview: impl FnOnce(&Connection, &str) -> Result<T, Error>,
) -> Result<T, Error> {
    if cancellation.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let result = validate_preview_sql(sql).and_then(|()| {
        let connection = open_read_only_with_cancel(path, Some(cancellation))?;
        preview(&connection, sql)
    });
    if cancellation.is_cancelled() { Err(Error::Cancelled) } else { name_deadline(result, CANCELLABLE_QUERY_TIMEOUT) }
}

/// Preview the selected user table or view in the main SQLite schema. Call from a background task.
///
/// # Errors
///
/// Returns an error if the relation has disappeared or changed kind, or if SQLite cannot open or query it.
pub fn sqlite_relation_preview(path: &Path, relation: &Relation) -> Result<Preview, Error> {
    if relation.name.len() > MAX_SQL_BYTES || relation.name.contains('\0') {
        return Err(Error::RelationUnavailable);
    }
    let sql = format!("SELECT * FROM main.{}", quote_identifier(&relation.name));
    validate_preview_sql(&sql)?;
    let result = open_read_only(path).and_then(|connection| {
        require_relation(&connection, relation)?;
        preview_on_connection(&connection, &sql)
    });
    name_deadline(result, QUERY_TIMEOUT)
}

fn require_relation(connection: &Connection, relation: &Relation) -> Result<(), Error> {
    let kind = match relation.kind {
        RelationKind::Table => "table",
        RelationKind::View => "view",
    };
    let exists: bool = connection.query_row(
        "SELECT EXISTS (
            SELECT 1 FROM main.sqlite_schema
            WHERE name = ?1 COLLATE BINARY AND type = ?2 AND name NOT GLOB 'sqlite_*'
        )",
        [&relation.name, kind],
        |row| row.get(0),
    )?;
    if !exists {
        return Err(Error::RelationUnavailable);
    }
    Ok(())
}

fn validate_preview_sql(sql: &str) -> Result<(), Error> {
    if sql.len() > MAX_SQL_BYTES || sql.contains('\0') {
        return Err(Error::InvalidQuery);
    }
    Ok(())
}

fn preview_on_connection(connection: &Connection, sql: &str) -> Result<Preview, Error> {
    let mut statement = prepare_read_only(connection, sql)?;
    collect_preview(&mut statement, [], MAX_ROWS, None)
}

fn inspectable_preview_on_connection(connection: &Connection, sql: &str) -> Result<InspectablePreview, Error> {
    let mut statement = prepare_read_only(connection, sql)?;
    InspectablePreview::capture(|exact| collect_preview(&mut statement, [], MAX_ROWS, Some(exact)))
}

fn explain_on_connection(connection: &Connection, sql: &str) -> Result<Preview, Error> {
    // Validate the original statement first, never stepping its bytecode.
    let original = prepare_read_only(connection, sql)?;
    if original.is_explain() != 0 {
        return Err(Error::InvalidQuery);
    }
    drop(original);
    preview_on_connection(connection, &format!("EXPLAIN QUERY PLAN {sql}"))
}

fn prepare_read_only<'connection>(connection: &'connection Connection, sql: &str) -> Result<rusqlite::Statement<'connection>, Error> {
    let mut batch = Batch::new(connection, sql);
    let statement = batch.next()?.ok_or(Error::InvalidQuery)?;
    if !statement.readonly() || statement.column_count() == 0 || batch.next()?.is_some() {
        return Err(Error::InvalidQuery);
    }
    Ok(statement)
}

fn collect_preview(
    statement: &mut rusqlite::Statement<'_>,
    params: impl rusqlite::Params,
    limit: usize,
    exact: Option<&mut RetainedCells>,
) -> Result<Preview, Error> {
    collect_preview_using(statement, limit, exact, |statement| statement.query(params))
}

fn collect_preview_using<'statement>(
    statement: &'statement mut rusqlite::Statement<'_>,
    limit: usize,
    mut exact: Option<&mut RetainedCells>,
    query: impl FnOnce(&'statement mut rusqlite::Statement<'_>) -> rusqlite::Result<rusqlite::Rows<'statement>>,
) -> Result<Preview, Error> {
    let column_count = statement.column_count();
    let visible_columns = column_count.min(MAX_COLUMNS);
    let mut preview = Preview {
        columns: statement.column_names().take(visible_columns).map(str::to_owned).collect(),
        rows: Vec::new(),
        more_rows: false,
        hidden_columns: column_count - visible_columns,
    };
    let mut rows = query(statement)?;
    while let Some(row) = rows.next()? {
        if preview.rows.len() == limit {
            preview.more_rows = true;
            break;
        }
        let row_index = preview.rows.len();
        let cells = (0..visible_columns)
            .map(|column| {
                let raw = row.get_ref(column)?;
                let cell = preview_cell(raw);
                if let Some(exact) = exact.as_deref_mut() {
                    exact.record(row_index, column, raw, &cell);
                }
                Ok(cell)
            })
            .collect::<rusqlite::Result<_>>()?;
        preview.rows.push(cells);
    }
    Ok(preview)
}

fn open_read_only(path: &Path) -> Result<Connection, Error> {
    open_read_only_with_cancel(path, None)
}

fn open_read_only_with_cancel(path: &Path, cancellation: Option<&QueryCancellation>) -> Result<Connection, Error> {
    let limit = if cancellation.is_some() { CANCELLABLE_QUERY_TIMEOUT } else { QUERY_TIMEOUT };
    open_read_only_until(path, cancellation, Instant::now() + limit)
}

fn open_read_only_until(path: &Path, cancellation: Option<&QueryCancellation>, deadline: Instant) -> Result<Connection, Error> {
    let mut connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    connection.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
    connection.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
    let cancellation = cancellation.cloned();
    let cancellable = cancellation.is_some();
    let should_stop = move || Instant::now() >= deadline || cancellation.as_ref().is_some_and(QueryCancellation::is_cancelled);
    if cancellable {
        let should_stop = should_stop.clone();
        connection.busy_handler(Some(move |_| {
            if should_stop() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
            !should_stop()
        }))?;
    } else {
        connection.busy_timeout(QUERY_TIMEOUT)?;
    }
    connection.progress_handler(1_000, Some(should_stop))?;
    connection.authorizer(Some(authorize_read))?;
    Ok(connection)
}

fn authorize_read(context: AuthContext<'_>) -> Authorization {
    match context.action {
        AuthAction::Read { .. } | AuthAction::Select | AuthAction::Recursive => Authorization::Allow,
        AuthAction::Function { function_name } if !function_name.eq_ignore_ascii_case("load_extension") => Authorization::Allow,
        _ => Authorization::Deny,
    }
}

fn preview_cell(value: ValueRef<'_>) -> Cell {
    match value {
        ValueRef::Null => Cell::Null,
        ValueRef::Integer(value) => Cell::Integer(value),
        ValueRef::Real(value) => Cell::Real(value),
        ValueRef::Text(value) => {
            let prefix = &value[..value.len().min(MAX_TEXT_BYTES)];
            let preview = match std::str::from_utf8(prefix) {
                Err(error) if error.error_len().is_none() && prefix.len() < value.len() => &prefix[..error.valid_up_to()],
                _ => prefix,
            };
            let text = String::from_utf8_lossy(preview);
            let complete = preview.len() == value.len() && matches!(text, std::borrow::Cow::Borrowed(_));
            Cell::Text { value: text.into_owned(), complete }
        }
        ValueRef::Blob(value) => Cell::Blob { prefix: value[..value.len().min(MAX_BLOB_BYTES)].to_vec(), length: value.len() },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interrupted_reads_name_their_time_limit_and_cancelled_reads_stay_cancelled() {
        let file = tempfile::NamedTempFile::new().unwrap();
        Connection::open(file.path()).unwrap().execute_batch("CREATE TABLE sample (n INTEGER);").unwrap();
        // An endless recursive query runs into a deadline that has already passed.
        let connection = open_read_only_until(file.path(), None, Instant::now()).unwrap();
        let sql = "WITH RECURSIVE forever(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM forever) SELECT count(*) FROM forever";
        let interrupted = preview_on_connection(&connection, sql);
        assert_eq!(interrupted.as_ref().err().and_then(Error::sqlite_code), Some(rusqlite::ErrorCode::OperationInterrupted));
        let named = name_deadline(interrupted, Duration::from_secs(300)).unwrap_err();
        assert!(matches!(named, Error::TimedOut(300)));
        assert_eq!(named.to_string(), "The query reached its 300 second limit.");
        assert!(matches!(name_deadline(Err::<(), _>(Error::InvalidQuery), QUERY_TIMEOUT), Err(Error::InvalidQuery)));

        let cancellation = QueryCancellation::default();
        cancellation.cancel();
        assert!(matches!(sqlite_preview_cancellable(file.path(), sql, &cancellation), Err(Error::Cancelled)));
        assert!(CANCELLABLE_QUERY_TIMEOUT > QUERY_TIMEOUT);
    }

    #[test]
    fn sqlite_errors_expose_their_result_code() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), b"this is plainly not a SQLite database file, but it is long enough to have a header").unwrap();
        let error = sqlite_relations(file.path()).unwrap_err();
        assert_eq!(error.sqlite_code(), Some(rusqlite::ErrorCode::NotADatabase));
        assert_eq!(Error::InvalidQuery.sqlite_code(), None);
    }

    #[test]
    fn partial_catalog_search_filters_before_limiting_results() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let mut db = Connection::open(file.path()).unwrap();
        let transaction = db.transaction().unwrap();
        for i in 0..1001 {
            transaction.execute_batch(&format!("CREATE TABLE alpha_{i:04}(id INTEGER)")).unwrap();
        }
        transaction.execute_batch(r#"CREATE VIEW "z%_Last" AS SELECT 1"#).unwrap();
        transaction.commit().unwrap();
        let cancel = QueryCancellation::default();
        let (first, more) = sqlite_catalog_page(file.path()).unwrap();
        assert!(more && !first.iter().any(|r| r.name.starts_with('z')));
        let (matches, more) = sqlite_search_relations(file.path(), "%_last", &cancel).unwrap();
        assert!(!more);
        assert_eq!(matches, [Relation { name: "z%_Last".into(), kind: RelationKind::View }]);
        let (matches, more) = sqlite_search_relations(file.path(), "main.alpha_", &cancel).unwrap();
        assert!(more);
        assert_eq!(matches.len(), 100);
        assert_eq!(matches[99].name, "alpha_0099");
        cancel.cancel();
        assert!(matches!(sqlite_search_relations(file.path(), "last", &cancel), Err(Error::Cancelled)));
    }

    #[test]
    fn native_catalog_and_preview_preserve_sqlite_value_types() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection
            .execute_batch("CREATE TABLE data (id INTEGER PRIMARY KEY); CREATE VIEW data_view AS SELECT id FROM data; INSERT INTO data VALUES (42);")
            .unwrap();

        let catalog = sqlite_relations(file.path()).unwrap();
        assert_eq!(catalog, [Relation { name: "data".into(), kind: RelationKind::Table }, Relation { name: "data_view".into(), kind: RelationKind::View }]);
        let preview = sqlite_preview(file.path(), "SELECT id, x'FF00', CAST(x'FF' AS TEXT), 1.5, NULL FROM data_view; -- trailing comment").unwrap();
        assert_eq!(
            preview.rows,
            [vec![
                Cell::Integer(42),
                Cell::Blob { prefix: vec![255, 0], length: 2 },
                Cell::Text { value: "�".into(), complete: false },
                Cell::Real(1.5),
                Cell::Null,
            ]]
        );
    }

    #[test]
    fn native_preview_rejects_writes_and_multiple_statements() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection.execute_batch("CREATE TABLE sample (n INTEGER); INSERT INTO sample VALUES (7);").unwrap();
        for sql in [
            "UPDATE sample SET n = 5 RETURNING n",
            "ATTACH ':memory:' AS extra",
            "PRAGMA query_only = OFF",
            "SELECT load_extension('example')",
            "SELECT n FROM sample; SELECT n FROM sample",
            "SELECT n FROM sample; DELETE FROM sample",
        ] {
            assert!(sqlite_preview(file.path(), sql).is_err(), "{sql}");
        }
        let value = connection.query_row("SELECT n FROM sample", [], |row| row.get::<_, i64>(0)).unwrap();
        assert_eq!(value, 7);
    }

    #[test]
    fn relation_preview_quotes_names_and_checks_exact_catalog_identity() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection
            .execute_batch(
                r#"CREATE TABLE "sales ""FY"";--" (total INTEGER); INSERT INTO "sales ""FY"";--" VALUES (32);
                   CREATE VIEW "current.sales" AS SELECT total FROM "sales ""FY"";--";"#,
            )
            .unwrap();
        let table = Relation { name: "sales \"FY\";--".into(), kind: RelationKind::Table };
        let view = Relation { name: "current.sales".into(), kind: RelationKind::View };
        for relation in [&table, &view] {
            let preview = sqlite_relation_preview(file.path(), relation).unwrap();
            assert_eq!(preview.columns, ["total"]);
            assert_eq!(preview.rows, [vec![Cell::Integer(32)]]);
        }

        for missing in [
            Relation { name: "Sales \"FY\";--".into(), kind: RelationKind::Table },
            Relation { name: table.name.clone(), kind: RelationKind::View },
            Relation { name: "deleted table".into(), kind: RelationKind::Table },
            Relation { name: "sqlite_schema".into(), kind: RelationKind::Table },
        ] {
            assert!(matches!(sqlite_relation_preview(file.path(), &missing), Err(Error::RelationUnavailable)), "{missing:?}");
        }
    }

    #[test]
    fn completion_catalog_preserves_visible_identifiers_without_reading_data() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection
            .execute_batch(
                r#"CREATE TABLE "sales 'Q' ""FY"";--" (
                     "total.amount" INTEGER, "İşlem" TEXT, "record label" TEXT GENERATED ALWAYS AS ("İşlem" || '!') VIRTUAL);
                   CREATE VIEW "report summary" AS SELECT "total.amount" AS "total ""quoted""" FROM "sales 'Q' ""FY"";--";
                   CREATE VIEW "broken view" AS SELECT value FROM missing_table;
                   CREATE TABLE pragma_table_xinfo ("own column" TEXT);"#,
            )
            .unwrap();
        let catalog = sqlite_completion_catalog(file.path()).unwrap();
        assert_eq!(
            catalog,
            [
                CompletionRelation { name: "broken view".into(), columns: vec![] },
                CompletionRelation { name: "pragma_table_xinfo".into(), columns: vec!["own column".into()] },
                CompletionRelation { name: "report summary".into(), columns: vec!["total \"quoted\"".into()] },
                CompletionRelation { name: "sales 'Q' \"FY\";--".into(), columns: vec!["total.amount".into(), "İşlem".into(), "record label".into()] },
            ],
        );
        assert!(sqlite_preview(file.path(), "PRAGMA main.table_xinfo('pragma_table_xinfo')").is_err());
    }

    #[test]
    fn refreshed_catalog_pairs_current_tree_and_completion_and_reports_partial_metadata() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection.execute_batch("CREATE TABLE old (removed INTEGER); CREATE TABLE existing (before TEXT);").unwrap();
        let before = sqlite_relations_and_completion(file.path()).unwrap();
        assert!(before.completion_complete);
        assert_eq!(before.completion.iter().map(|item| item.name.as_str()).collect::<Vec<_>>(), ["existing", "old"]);

        connection
            .execute_batch("DROP TABLE old; ALTER TABLE existing RENAME COLUMN before TO after; CREATE VIEW later AS SELECT after FROM existing;")
            .unwrap();
        let after = sqlite_relations_and_completion(file.path()).unwrap();
        assert!(after.completion_complete);
        assert_eq!(after.relations.iter().map(|item| item.name.as_str()).collect::<Vec<_>>(), ["existing", "later"]);
        assert_eq!(after.completion.iter().map(|item| item.columns.as_slice()).collect::<Vec<_>>(), [&["after".to_owned()][..]; 2]);

        connection.execute_batch("CREATE VIEW broken AS SELECT absent FROM missing;").unwrap();
        let partial = sqlite_relations_and_completion(file.path()).unwrap();
        assert!(!partial.completion_complete);
        assert_eq!(partial.relations[0].name, "broken");
        assert_eq!(partial.completion[0], CompletionRelation { name: "broken".into(), columns: vec![] });
    }

    #[test]
    fn completion_catalog_caps_column_count_and_omits_oversized_identifiers() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        let columns = (0..900).map(|index| format!("column_{index} INT")).collect::<Vec<_>>().join(", ");
        for index in 0..5 {
            connection.execute_batch(&format!("CREATE TABLE data_{index} ({columns});")).unwrap();
        }
        let oversized = "ü".repeat(MAX_COMPLETION_IDENTIFIER_BYTES / 2 + 1);
        connection
            .execute_batch(&format!("CREATE TABLE {} (id INT); CREATE TABLE a ({} INT, safe INT);", quote_identifier(&oversized), quote_identifier(&oversized)))
            .unwrap();
        let catalog = sqlite_completion_catalog(file.path()).unwrap();
        assert_eq!(catalog.len(), 6);
        assert_eq!(catalog[0].columns, ["safe"]);
        assert_eq!(catalog.iter().map(|relation| relation.columns.len()).sum::<usize>(), MAX_COMPLETION_COLUMNS);
    }

    #[test]
    fn native_preview_reports_omitted_data() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let columns = std::iter::repeat_n("zeroblob(65)", MAX_COLUMNS + 1).collect::<Vec<_>>().join(", ");
        let query = format!(
            "WITH RECURSIVE counter(n) AS (VALUES (1) UNION ALL SELECT n + 1 FROM counter WHERE n < {})
             SELECT {columns} FROM counter",
            MAX_ROWS + 1
        );
        let preview = sqlite_preview(file.path(), &query).unwrap();
        assert_eq!(preview.rows.len(), MAX_ROWS);
        assert_eq!(preview.columns.len(), MAX_COLUMNS);
        assert_eq!(preview.hidden_columns, 1);
        assert!(preview.more_rows);
        assert_eq!(preview.rows[0][0], Cell::Blob { prefix: vec![0; 64], length: 65 });
    }

    #[test]
    fn native_explain_reports_index_use_without_running_sql() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection.execute_batch("CREATE TABLE sample (n INT); CREATE INDEX sample_idx ON sample(n); INSERT INTO sample VALUES (7)").unwrap();
        let statement = "-- Keep this comment.\nSELECT abs(-9223372036854775808) FROM sample WHERE n = 7; -- trail";
        assert!(sqlite_preview(file.path(), statement).is_err(), "executing this statement would overflow");
        let plan = sqlite_explain_cancellable(file.path(), statement, &QueryCancellation::default()).unwrap();
        assert_eq!(plan.columns, ["id", "parent", "notused", "detail"]);
        assert!(plan.rows.iter().any(|row| matches!(&row[3], Cell::Text { value, .. } if value.contains("sample_idx"))));
    }

    #[test]
    fn native_explain_rejects_writes_batches_and_nested_explain_and_honors_cancellation() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection.execute_batch("CREATE TABLE sample (n INT); INSERT INTO sample VALUES (7)").unwrap();
        let cancellation = QueryCancellation::default();
        for statement in [
            "UPDATE sample SET n=9 RETURNING n",
            "WITH input(n) AS (VALUES(9)) INSERT INTO sample SELECT n FROM input RETURNING n",
            "SELECT 1; SELECT 2",
            "SELECT 1; DELETE FROM sample",
            "EXPLAIN SELECT 1",
            "EXPLAIN QUERY PLAN SELECT 1",
            "PRAGMA main.table_info('sample')",
            "SELECT load_extension('invalid')",
        ] {
            assert!(sqlite_explain_cancellable(file.path(), statement, &cancellation).is_err(), "{statement}");
        }
        assert_eq!(connection.query_row("SELECT n FROM sample", [], |row| row.get::<_, i64>(0)).unwrap(), 7);
        cancellation.cancel();
        let missing = file.path().with_extension("missing");
        assert!(matches!(sqlite_explain_cancellable(&missing, "SELECT 1", &cancellation), Err(Error::Cancelled)));
    }
}
