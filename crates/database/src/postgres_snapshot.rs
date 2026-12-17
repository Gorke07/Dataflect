//! Read a local SQLite table as an immutable source for reviewed PostgreSQL imports.

use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use rusqlite::{limits::Limit, types::ValueRef};

use crate::export::{BoundedOutput, json_cell, json_scalar};
use crate::schema::{authorize_schema, transfer_columns};
use crate::{Error, QueryCancellation, SchemaColumn, SchemaColumnKind, open_read_only_until, quote_identifier};

// Match the native reviewed-import protocol limits before any remote work starts.
const MAX_BYTES: usize = 16 * 1024 * 1024;
const MAX_ROWS: usize = 10_000;
const MAX_FIELDS: usize = 512;
const MAX_IDENTIFIER_BYTES: usize = 512;
const TIMEOUT: Duration = Duration::from_secs(90);

/// SQLite declaration and its lossless PostgreSQL destination type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqlitePostgresColumn {
    pub name: String,
    pub declared_type: String,
    pub postgres_type: &'static str,
}

/// Complete JSON Lines rows and column mappings captured in one SQLite read transaction.
pub struct SqlitePostgresSnapshot {
    pub columns: Vec<SqlitePostgresColumn>,
    pub rows: usize,
    pub json_lines: String,
}

impl std::fmt::Debug for SqlitePostgresSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqlitePostgresSnapshot").field("columns", &self.columns).field("rows", &self.rows).finish_non_exhaustive()
    }
}

/// A source column or value that cannot be represented in the target table.
#[derive(Debug)]
pub enum SqliteTransferIssue {
    InvalidTableName,
    TimedOut,
    PayloadTooLarge,
    InvalidEncoding,
    TooManyColumns,
    SchemaChanged,
    TooManyRows,
    EmptyTable,
    UnsupportedTable,

    UnsupportedColumn { name: String },
    UnsupportedDeclaration { name: String, declaration: String },
    IncompatibleValue { row: usize, name: String, postgres_type: &'static str },
}

impl std::fmt::Display for SqliteTransferIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidTableName => f.write_str("Choose a valid SQLite table name for transfer."),
            Self::TimedOut => f.write_str("The SQLite transfer snapshot exceeded its 90-second time limit."),
            Self::PayloadTooLarge => f.write_str("The SQLite transfer snapshot exceeds the 16 MiB limit."),
            Self::InvalidEncoding => f.write_str("The SQLite transfer snapshot contains invalid UTF-8."),
            Self::TooManyColumns => f.write_str("The SQLite transfer exceeds 512 columns."),
            Self::SchemaChanged => f.write_str("SQLite transfer columns do not match the table schema."),
            Self::TooManyRows => f.write_str("The SQLite transfer exceeds 10,000 rows."),
            Self::EmptyTable => f.write_str("The selected SQLite table has no rows to transfer."),
            Self::UnsupportedTable => f.write_str("Choose an ordinary SQLite table for PostgreSQL transfer."),

            Self::UnsupportedColumn { name } => write!(f, "Column {name:?} requires an ordinary named source column for transfer."),
            Self::UnsupportedDeclaration { name, declaration } => {
                write!(f, "Column {name:?} with SQLite declaration {declaration:?} has no supported PostgreSQL mapping.")
            }
            Self::IncompatibleValue { row, name, postgres_type } => {
                write!(f, "Source row {row}, column {name:?} cannot be copied losslessly to PostgreSQL {postgres_type}.")
            }
        }
    }
}

fn map_column(column: SchemaColumn) -> Result<SqlitePostgresColumn, Error> {
    if column.kind != SchemaColumnKind::Normal || column.name.is_empty() || column.name.len() > MAX_IDENTIFIER_BYTES || column.name.contains('\0') {
        return Err(Error::InvalidTransfer(SqliteTransferIssue::UnsupportedColumn { name: column.name }));
    }
    let Some(postgres_type) = sqlite_postgres_type(&column.declared_type) else {
        return Err(Error::InvalidTransfer(SqliteTransferIssue::UnsupportedDeclaration { name: column.name, declaration: column.declared_type }));
    };
    Ok(SqlitePostgresColumn { name: column.name, declared_type: column.declared_type, postgres_type })
}

/// PostgreSQL type accepted by the reviewed SQLite transfer for this declaration.
pub fn sqlite_postgres_type(declaration: &str) -> Option<&'static str> {
    let declaration = declaration.trim().to_ascii_uppercase();
    // SQLite tests these substrings in order when assigning type affinity.
    if declaration.contains("INT") {
        Some("BIGINT")
    } else if ["CHAR", "CLOB", "TEXT"].iter().any(|part| declaration.contains(part)) {
        Some("TEXT")
    } else if declaration.contains("BLOB") {
        Some("BYTEA")
    } else if ["REAL", "FLOA", "DOUB"].iter().any(|part| declaration.contains(part)) {
        Some("DOUBLE PRECISION")
    } else {
        None
    }
}

impl SqlitePostgresColumn {
    fn accepts(&self, value: ValueRef<'_>) -> bool {
        match (self.postgres_type, value) {
            (_, ValueRef::Null) | ("BIGINT", ValueRef::Integer(_)) | ("BYTEA", ValueRef::Blob(_)) => true,
            ("DOUBLE PRECISION", ValueRef::Real(number)) => number.is_finite(),
            ("TEXT", ValueRef::Text(bytes)) => !bytes.contains(&0) && std::str::from_utf8(bytes).is_ok(),
            _ => false,
        }
    }
}

/// Capture an ordinary SQLite table for a reviewed PostgreSQL transfer. Run on a background thread.
///
/// # Errors
/// Rejects unsupported declarations, unrepresentable values, empty input, cancellation, or
/// a snapshot exceeding the reviewed import limits (10,000 rows, 512 fields, 16 MiB).
pub fn sqlite_postgres_snapshot(path: &Path, table: &str, cancellation: &QueryCancellation) -> Result<SqlitePostgresSnapshot, Error> {
    if cancellation.is_cancelled() {
        return Err(Error::Cancelled);
    }
    if table.is_empty() || table.len() > MAX_IDENTIFIER_BYTES || table.contains('\0') {
        return Err(Error::InvalidTransfer(SqliteTransferIssue::InvalidTableName));
    }
    let deadline = Instant::now() + TIMEOUT;
    let mut bytes = Vec::new();
    let mut output = BoundedOutput::new(&mut bytes, cancellation, deadline, MAX_BYTES);
    let result = capture(path, table, cancellation, deadline, &mut output);
    if cancellation.is_cancelled() {
        return Err(Error::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(Error::InvalidTransfer(SqliteTransferIssue::TimedOut));
    }
    if output.exceeded() {
        return Err(Error::InvalidTransfer(SqliteTransferIssue::PayloadTooLarge));
    }
    let (columns, rows) = result?;
    let json_lines = String::from_utf8(bytes).map_err(|_| Error::InvalidTransfer(SqliteTransferIssue::InvalidEncoding))?;
    Ok(SqlitePostgresSnapshot { columns, rows, json_lines })
}

fn capture(
    path: &Path,
    table: &str,
    cancellation: &QueryCancellation,
    deadline: Instant,
    output: &mut dyn Write,
) -> Result<(Vec<SqlitePostgresColumn>, usize), Error> {
    let mut connection = open_read_only_until(path, Some(cancellation), deadline)?;
    connection.set_limit(Limit::SQLITE_LIMIT_LENGTH, MAX_BYTES as i32)?;
    connection.authorizer(Some(authorize_schema))?;
    let tx = connection.transaction()?;
    let source_columns = transfer_columns(&tx, table)?;
    if source_columns.len() > MAX_FIELDS {
        return Err(Error::InvalidTransfer(SqliteTransferIssue::TooManyColumns));
    }
    let columns = source_columns.into_iter().map(map_column).collect::<Result<Vec<_>, _>>()?;
    let mut statement = tx.prepare(&format!("SELECT * FROM main.{}", quote_identifier(table)))?;
    if statement.column_count() != columns.len() {
        return Err(Error::InvalidTransfer(SqliteTransferIssue::SchemaChanged));
    }
    let mut records = statement.query([])?;
    let mut count = 0;
    let mut writer = BufWriter::new(output);
    while let Some(record) = records.next()? {
        if count == MAX_ROWS {
            return Err(Error::InvalidTransfer(SqliteTransferIssue::TooManyRows));
        }
        writer.write_all(b"{")?;
        for (index, column) in columns.iter().enumerate() {
            if cancellation.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let value = record.get_ref(index)?;
            if !column.accepts(value) {
                return Err(Error::InvalidTransfer(SqliteTransferIssue::IncompatibleValue {
                    row: count + 1,
                    name: column.name.clone(),
                    postgres_type: column.postgres_type,
                }));
            }
            if index != 0 {
                writer.write_all(b",")?;
            }
            json_scalar(&mut writer, &column.name)?;
            writer.write_all(b":")?;
            json_cell(&mut writer, value)?;
        }
        writer.write_all(b"}\n")?;
        count += 1;
    }
    if count == 0 {
        return Err(Error::InvalidTransfer(SqliteTransferIssue::EmptyTable));
    }
    writer.flush()?;
    Ok((columns, count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExportFormat, ImportDocument, ImportSourceValue};
    use rusqlite::Connection;

    #[test]
    fn captures_exact_values_and_schema_from_a_quoted_table() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection
            .execute_batch(
                r#"
            CREATE TABLE "Odd "" Table" ("id" INTEGER, "n'ote" VARCHAR, blank TEXT, bytes BLOB, r REAL);
            INSERT INTO "Odd "" Table" VALUES (9223372036854775807, NULL, '', x'00ff', 1.25);
        "#,
            )
            .unwrap();
        let cancellation = QueryCancellation::default();
        let snapshot = sqlite_postgres_snapshot(file.path(), "Odd \" Table", &cancellation).unwrap();
        connection.execute_batch(r#"DELETE FROM "Odd "" Table""#).unwrap();
        assert_eq!(snapshot.rows, 1);
        assert_eq!(snapshot.columns.iter().map(|column| column.postgres_type).collect::<Vec<_>>(), ["BIGINT", "TEXT", "TEXT", "BYTEA", "DOUBLE PRECISION"]);
        let document = ImportDocument::parse(&snapshot.json_lines, ExportFormat::JsonLines, &cancellation).unwrap();
        assert_eq!(document.field_names(), &["id", "n'ote", "blank", "bytes", "r"]);
        assert_eq!(
            document.rows()[0],
            [
                ImportSourceValue::Number(i64::MAX.to_string()),
                ImportSourceValue::Null,
                ImportSourceValue::Text(String::new()),
                ImportSourceValue::Blob(vec![0, 255]),
                ImportSourceValue::Number("1.25".into())
            ]
        );
    }

    #[test]
    fn rejects_incompatible_values_and_reports_source_coordinates() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        for (declaration, value) in [("INTEGER", "'secret'"), ("BLOB", "''"), ("TEXT", "char(0)"), ("TEXT", "CAST(x'ff' AS TEXT)"), ("REAL", "1e999")] {
            connection
                .execute_batch(&format!("DROP TABLE IF EXISTS src; CREATE TABLE src(field {declaration}); INSERT INTO src VALUES(NULL),({value});"))
                .unwrap();
            let error = sqlite_postgres_snapshot(file.path(), "src", &QueryCancellation::default()).unwrap_err().to_string();
            assert!(error.contains("row 2") && error.contains("field") && !error.contains("secret"), "{error}");
        }
    }

    #[test]
    fn rejects_unsupported_schema_empty_tables_and_oversized_row_counts() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection.execute_batch("CREATE TABLE empty(id INT); CREATE TABLE unmapped(n DECIMAL); CREATE TABLE virtual_column(id INT, n INT AS (id*2)); CREATE VIEW v AS SELECT * FROM empty; CREATE TABLE oversized(n INTEGER); WITH RECURSIVE x(i) AS (VALUES(0) UNION ALL SELECT i+1 FROM x WHERE i<10000) INSERT INTO oversized SELECT i FROM x;").unwrap();
        for (table, hint) in
            [("empty", "no rows"), ("unmapped", "DECIMAL"), ("virtual_column", "ordinary"), ("v", "no longer available"), ("oversized", "10,000")]
        {
            let error = sqlite_postgres_snapshot(file.path(), table, &QueryCancellation::default()).unwrap_err().to_string();
            assert!(error.contains(hint), "{table}: {error}");
        }
        let cancellation = QueryCancellation::default();
        cancellation.cancel();
        assert!(matches!(sqlite_postgres_snapshot(file.path(), "empty", &cancellation), Err(Error::Cancelled)));
    }

    #[test]
    fn enforces_the_encoded_payload_limit_before_returning_a_snapshot() {
        let file = tempfile::NamedTempFile::new().unwrap();
        Connection::open(file.path())
            .unwrap()
            .execute_batch("CREATE TABLE src(b BLOB); INSERT INTO src VALUES(zeroblob(7000000)),(zeroblob(7000000));")
            .unwrap();
        let error = sqlite_postgres_snapshot(file.path(), "src", &QueryCancellation::default()).unwrap_err();
        assert!(error.to_string().contains("16 MiB"), "{error}");
    }
}
