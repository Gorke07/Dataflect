//! Prepare one read-only SQL editor statement against its SQLite database.

use std::path::Path;

use rusqlite::{Connection, ErrorCode};

use crate::parameters::{check_parameter_slots, required_names, rewrite_parameters_for_check};
use crate::{Error, QueryCancellation, prepare_read_only, preview_cancellable};

/// A problem in the SQL supplied to the SQLite statement checker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqliteStatementDiagnostic {
    /// SQLite's message or a read-only editor validation message.
    pub message: String,
    /// UTF-8 byte offset in the supplied SQL, when SQLite identifies a token.
    pub byte_offset: Option<usize>,
}

/// Prepare one read-only, row-producing statement without stepping it or binding parameter values.
///
/// Returns no diagnostic for a valid statement. The caller supplies the same selection or
/// active statement used by the SQL editor. Offsets are relative to that exact text.
///
/// # Errors
/// Returns an operational error for an unavailable database, cancellation or an interrupted check.
pub fn sqlite_check_statement(path: &Path, sql: &str, cancellation: &QueryCancellation) -> Result<Option<SqliteStatementDiagnostic>, Error> {
    match preview_cancellable(path, sql, cancellation, check_on_connection) {
        Err(Error::InvalidQuery) => Ok(Some(SqliteStatementDiagnostic { message: Error::InvalidQuery.to_string(), byte_offset: None })),
        Err(Error::InvalidParameter(message)) => Ok(Some(SqliteStatementDiagnostic { message: message.to_owned(), byte_offset: None })),
        other => other,
    }
}

fn check_on_connection(connection: &Connection, sql: &str) -> Result<Option<SqliteStatementDiagnostic>, Error> {
    let (prepared_sql, occurrences) = rewrite_parameters_for_check(sql)?;
    match prepare_read_only(connection, &prepared_sql) {
        Ok(statement) => {
            check_parameter_slots(&statement, occurrences.len())?;
            required_names(&occurrences)?;
            Ok(None)
        }
        Err(Error::Sqlite(rusqlite::Error::SqlInputError { msg, sql: tail, offset, .. })) => {
            // A Batch prepare error can point into the suffix after a semicolon. Parameter
            // rewriting preserves every byte position, including those after repeated markers.
            let byte_offset = prepared_sql.strip_suffix(&tail).and_then(|prefix| {
                let token = usize::try_from(offset).ok()?;
                (token <= tail.len()).then_some(prefix.len() + token).filter(|&at| sql.is_char_boundary(at))
            });
            Ok(Some(SqliteStatementDiagnostic { message: msg, byte_offset }))
        }
        Err(Error::Sqlite(rusqlite::Error::SqliteFailure(error, Some(message)))) if error.code == ErrorCode::Unknown => {
            Ok(Some(SqliteStatementDiagnostic { message, byte_offset: None }))
        }
        Err(Error::Sqlite(cause)) if cause.sqlite_error_code() == Some(ErrorCode::AuthorizationForStatementDenied) => Err(Error::InvalidQuery),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checks_against_the_schema_and_never_steps_the_statement() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection.execute_batch("CREATE TABLE inventory(id INTEGER); INSERT INTO inventory VALUES (1)").unwrap();
        let check = |sql| sqlite_check_statement(file.path(), sql, &QueryCancellation::default()).unwrap();
        for sql in [
            "SELECT id FROM inventory",
            "SELECT id FROM inventory WHERE id={{id}} OR id={{id}}",
            "SELECT json('invalid JSON at execution time')",
            "WITH RECURSIVE forever(n) AS (VALUES (1) UNION ALL SELECT n+1 FROM forever) SELECT MAX(n) FROM forever",
        ] {
            assert_eq!(check(sql), None, "{sql}");
        }
        let missing = check("SELECT id FROM missing_table").unwrap();
        assert!(missing.message.contains("no such table: missing_table"), "{missing:?}");
        for sql in ["UPDATE inventory SET id=2 RETURNING id", "DELETE FROM inventory", "SELECT 1; SELECT 2", "SELECT :id", "SELECT ? + {{id}}"] {
            assert!(check(sql).is_some(), "{sql}");
        }
        assert_eq!(connection.query_row("SELECT id FROM inventory", [], |r| r.get::<_, i64>(0)).unwrap(), 1);
    }

    #[test]
    fn reports_original_utf8_offsets_after_comments_and_repeated_named_parameters() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let token = QueryCancellation::default();
        for (sql, invalid) in [
            ("SELECT 'Şehir', {{some_name}}, {{some_name}}, missing_col", "missing_col"),
            ("-- İstanbul\nSELECT '😀', {{x}} AS v, FROM nowhere", "FROM"),
            ("SELECT {{name}}; SELECT '🌱', FROM x", "FROM"),
        ] {
            let issue = sqlite_check_statement(file.path(), sql, &token).unwrap().unwrap();
            assert_eq!(issue.byte_offset, sql.find(invalid), "{issue:?}");
            assert!(!issue.message.contains(sql));
        }
    }

    #[test]
    fn reports_cancellation_and_file_failures_separately_from_bad_sql() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("missing.sqlite");
        let token = QueryCancellation::default();
        assert!(sqlite_check_statement(&path, "SELECT 1", &token).is_err());
        token.cancel();
        assert!(matches!(sqlite_check_statement(&path, "SELECT 1", &token), Err(Error::Cancelled)));
        assert!(!path.exists());
    }
}
