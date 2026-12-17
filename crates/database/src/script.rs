use std::collections::BTreeMap;
use std::ops::Range;
use std::path::Path;
use std::time::Instant;

use rusqlite::hooks::{AuthContext, Authorization};
use rusqlite::{Connection, ErrorCode};

use super::parameters::{MAX_OCCURRENCES, check_parameter_slots, check_values, required_names, rewrite_parameters};
use super::{
    CANCELLABLE_QUERY_TIMEOUT, Error, InspectablePreview, MAX_COLUMNS, QueryCancellation, SqlDialect, SqlParameter, authorize_read, collect_preview_using,
    name_deadline, open_read_only_until, prepare_read_only, sql_statement_spans,
};

// Across eight result sets, even lossy UTF-8 expansion of the displayed
// prefixes plus retained exact values and headers stays bounded.
const SCRIPT_PREVIEW_ROWS: usize = 64;
const SCRIPT_EXACT_BYTES: usize = 256 * 1024;
const SCRIPT_HEADER_BYTES: usize = 4096;

/// One completed SQLite script statement, with its original byte span and
/// the parameter names it requested in their first appearance order.
#[derive(Debug)]
pub struct SqlScriptPreview {
    pub span: Range<usize>,
    pub preview: InspectablePreview,
    pub parameter_names: Vec<String>,
}

/// The results of the entire script, or the names needed before it can run.
#[derive(Debug)]
pub enum SqlScriptOutcome {
    Preview(Vec<SqlScriptPreview>),
    Parameters(Vec<String>),
}

/// Preview each unbound statement in a read-only SQLite script in one snapshot.
/// Each result retains up to 64 rows and bounded exact values for inspection.
///
/// # Errors
/// Invalid, unavailable, non-read-only, parameterized, or cancelled scripts
/// return an error without publishing any partial results.
pub fn sqlite_inspectable_script_cancellable(
    path: &Path,
    sql: &str,
    cancellation: &QueryCancellation,
) -> Result<Vec<(Range<usize>, InspectablePreview)>, Error> {
    match sqlite_script_with_parameters(path, sql, None, cancellation)? {
        SqlScriptOutcome::Preview(results) => Ok(results.into_iter().map(|result| (result.span, result.preview)).collect()),
        SqlScriptOutcome::Parameters(_) => Err(Error::InvalidQuery),
    }
}

/// Discover or bind parameters for a read-only SQLite script in one snapshot.
/// All statements are prepared and all arguments are bound before the first
/// user statement is stepped. Discovery never steps any user statement.
///
/// # Errors
/// Returns an error for invalid SQL, invalid parameter names or values, or
/// SQLite execution failures or cancellation, without any partial results.
pub fn sqlite_script_with_parameters(
    path: &Path,
    sql: &str,
    values: Option<&BTreeMap<String, SqlParameter>>,
    cancellation: &QueryCancellation,
) -> Result<SqlScriptOutcome, Error> {
    sqlite_script_with_parameters_and_started(path, sql, values, cancellation, || {})
}

/// Like [`sqlite_script_with_parameters`], with a signal just before execution.
/// The callback runs once, after all user statements are authorized and bound.
/// Parameter discovery and errors during preparation leave it uncalled.
///
/// # Errors
/// Returns an error for invalid SQL, invalid parameter names or values, or
/// SQLite execution failures or cancellation, without any partial results.
pub fn sqlite_script_with_parameters_and_started(
    path: &Path,
    sql: &str,
    values: Option<&BTreeMap<String, SqlParameter>>,
    cancellation: &QueryCancellation,
    on_start: impl FnOnce(),
) -> Result<SqlScriptOutcome, Error> {
    if cancellation.is_cancelled() {
        return Err(Error::Cancelled);
    }
    let result = preview_script(path, sql, values, cancellation, on_start);
    if cancellation.is_cancelled() { Err(Error::Cancelled) } else { name_deadline(result, CANCELLABLE_QUERY_TIMEOUT) }
}

fn preview_script(
    path: &Path,
    sql: &str,
    values: Option<&BTreeMap<String, SqlParameter>>,
    cancellation: &QueryCancellation,
    on_start: impl FnOnce(),
) -> Result<SqlScriptOutcome, Error> {
    let deadline = Instant::now() + CANCELLABLE_QUERY_TIMEOUT;
    let spans = sql_statement_spans(sql, SqlDialect::Sqlite).map_err(|_| Error::InvalidQuery)?;
    if spans.is_empty() {
        return Err(Error::InvalidQuery);
    }
    let mut connection = open_read_only_until(path, Some(cancellation), deadline)?;
    // The authorizer denies transaction SQL. Only these fixed boundaries run
    // without it. Draft SQL is prepared and stepped under the authorizer.
    connection.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)?;
    connection.execute_batch("BEGIN DEFERRED")?;
    connection.authorizer(Some(authorize_read))?;
    // Take the read snapshot before any user statement is prepared.
    connection.query_row("SELECT EXISTS(SELECT 1 FROM main.sqlite_schema)", [], |row| row.get::<_, bool>(0))?;
    let result = preview_script_on_connection(&connection, sql, spans, values, cancellation, on_start);
    connection.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)?;
    connection.execute_batch("ROLLBACK")?;
    result
}

fn preview_script_on_connection(
    connection: &Connection,
    sql: &str,
    spans: Vec<Range<usize>>,
    values: Option<&BTreeMap<String, SqlParameter>>,
    cancellation: &QueryCancellation,
    on_start: impl FnOnce(),
) -> Result<SqlScriptOutcome, Error> {
    let mut prepared = Vec::with_capacity(spans.len());
    let mut all_occurrences = Vec::new();
    for (index, span) in spans.into_iter().enumerate() {
        if cancellation.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let (rewritten, occurrences) = rewrite_parameters(&sql[span.clone()])?;
        let statement = prepare_read_only(connection, &rewritten).map_err(|error| match error {
            Error::InvalidQuery => Error::UnsupportedScriptStatement(index + 1),
            Error::Sqlite(ref cause) if cause.sqlite_error_code() == Some(ErrorCode::AuthorizationForStatementDenied) => {
                Error::UnsupportedScriptStatement(index + 1)
            }
            error => error,
        })?;
        if (occurrences.is_empty() && statement.parameter_count() != 0)
            || statement.column_names().take(MAX_COLUMNS).any(|name| name.len() > SCRIPT_HEADER_BYTES)
        {
            return Err(Error::InvalidQuery);
        }
        check_parameter_slots(&statement, occurrences.len())?;
        if all_occurrences.len() + occurrences.len() > MAX_OCCURRENCES {
            return Err(Error::InvalidParameter("Use SQL parameters at most 128 times per script."));
        }
        all_occurrences.extend_from_slice(&occurrences);
        prepared.push((span, statement, occurrences));
    }
    let names = required_names(&all_occurrences)?;
    if let Some(values) = values {
        check_values(&names, values)?;
        for (_, statement, occurrences) in &mut prepared {
            if cancellation.is_cancelled() {
                return Err(Error::Cancelled);
            }
            for (index, name) in occurrences.iter().enumerate() {
                statement.raw_bind_parameter(index + 1, values[*name].as_sql())?;
            }
        }
    } else if !names.is_empty() {
        return Ok(SqlScriptOutcome::Parameters(names.into_iter().map(str::to_owned).collect()));
    }

    let mut previews = Vec::with_capacity(prepared.len());
    if cancellation.is_cancelled() {
        return Err(Error::Cancelled);
    }
    on_start();
    for (span, mut statement, occurrences) in prepared {
        if cancellation.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let preview = InspectablePreview::capture_limited(SCRIPT_EXACT_BYTES, |exact| {
            collect_preview_using(&mut statement, SCRIPT_PREVIEW_ROWS, Some(exact), |statement| Ok(statement.raw_query()))
        })?;
        previews.push(SqlScriptPreview { span, preview, parameter_names: required_names(&occurrences)?.into_iter().map(str::to_owned).collect() });
    }
    Ok(SqlScriptOutcome::Preview(previews))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Cell, ExactCell};

    #[test]
    fn script_returns_exact_spans_and_result_order() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let writer = Connection::open(file.path()).unwrap();
        writer.execute_batch("CREATE TABLE items(id INTEGER); INSERT INTO items VALUES (73);").unwrap();
        let sql = "-- leading\nSELECT '🌱;ç';\n/* between */ SELECT id FROM items; -- trailing";
        let results = sqlite_inspectable_script_cancellable(file.path(), sql, &QueryCancellation::default()).unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(&sql[results[0].0.clone()], "SELECT '🌱;ç';");
        assert_eq!(&sql[results[1].0.clone()], "SELECT id FROM items;");
        assert_eq!(results[0].1.exact_cell(0, 0), Some(ExactCell::Text("🌱;ç")));
        assert_eq!(results[1].1.preview.rows, [vec![Cell::Integer(73)]]);
    }

    #[test]
    fn bound_script_discovers_shared_names_in_order_and_keeps_per_result_names() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let sql = "-- leading\nSELECT {{z}}, {{a}}, '{{ignore}}', {{z}};\nSELECT {{nil}}, {{a}};";
        let cancellation = QueryCancellation::default();
        let SqlScriptOutcome::Parameters(names) = sqlite_script_with_parameters(file.path(), sql, None, &cancellation).unwrap() else {
            panic!("parameterized script must request arguments");
        };
        assert_eq!(names, ["z", "a", "nil"]);

        let supplied = "O'Reilly; SELECT 99";
        let values = BTreeMap::from([
            ("z".into(), SqlParameter::Text(supplied.into())),
            ("a".into(), SqlParameter::Integer(i64::MIN)),
            ("nil".into(), SqlParameter::Null),
        ]);
        let SqlScriptOutcome::Preview(results) = sqlite_script_with_parameters(file.path(), sql, Some(&values), &cancellation).unwrap() else {
            panic!("bound script must return completed previews");
        };
        assert_eq!(results.len(), 2);
        assert_eq!(&sql[results[0].span.clone()], "SELECT {{z}}, {{a}}, '{{ignore}}', {{z}};");
        assert_eq!(results[0].parameter_names, ["z", "a"]);
        assert_eq!(results[0].preview.exact_cell(0, 0), Some(ExactCell::Text(supplied)));
        assert_eq!(results[0].preview.exact_cell(0, 2), Some(ExactCell::Text("{{ignore}}")));
        assert_eq!(results[0].preview.exact_cell(0, 3), Some(ExactCell::Text(supplied)));
        assert_eq!(results[1].parameter_names, ["nil", "a"]);
        assert_eq!(results[1].preview.preview.rows, [vec![Cell::Null, Cell::Integer(i64::MIN)]]);
    }

    #[test]
    fn bound_script_validates_every_statement_and_all_values_before_stepping() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let writer = Connection::open(file.path()).unwrap();
        writer.execute_batch("CREATE TABLE items(id INTEGER); INSERT INTO items VALUES (73);").unwrap();
        let cancellation = QueryCancellation::default();
        let sql = "SELECT abs(-9223372036854775808), {{x}}; SELECT {{y}};";
        assert!(matches!(
            sqlite_script_with_parameters(file.path(), sql, None, &cancellation).unwrap(),
            SqlScriptOutcome::Parameters(names) if names == ["x", "y"]
        ));
        for values in [
            BTreeMap::from([("x".into(), SqlParameter::Integer(1))]),
            BTreeMap::from([("x".into(), SqlParameter::Integer(1)), ("y".into(), SqlParameter::Real(f64::INFINITY))]),
        ] {
            assert!(matches!(sqlite_script_with_parameters(file.path(), sql, Some(&values), &cancellation), Err(Error::InvalidParameter(_))));
        }
        let values = BTreeMap::from([("x".into(), SqlParameter::Integer(1)), ("y".into(), SqlParameter::Boolean(true))]);
        let forbidden = "SELECT abs(-9223372036854775808), {{x}}; UPDATE items SET id={{y}} RETURNING id;";
        let error = sqlite_script_with_parameters(file.path(), forbidden, Some(&values), &cancellation).unwrap_err();
        assert!(matches!(error, Error::UnsupportedScriptStatement(2)));
        let late_error = "SELECT {{x}}; SELECT abs(-9223372036854775808), {{y}};";
        let error = sqlite_script_with_parameters(file.path(), late_error, Some(&values), &cancellation).unwrap_err();
        assert!(error.to_string().contains("integer overflow"));
        assert_eq!(writer.query_row("SELECT id FROM items", [], |row| row.get::<_, i64>(0)).unwrap(), 73);
    }

    #[test]
    fn script_validates_all_statements_before_stepping_any() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let writer = Connection::open(file.path()).unwrap();
        writer.execute_batch("CREATE TABLE items(id INTEGER); INSERT INTO items VALUES (73);").unwrap();
        let cancellation = QueryCancellation::default();
        let runtime_error = "SELECT abs(-9223372036854775808);";
        assert!(sqlite_inspectable_script_cancellable(file.path(), runtime_error, &cancellation).unwrap_err().to_string().contains("integer overflow"));
        let write_after_runtime_error = format!("{runtime_error} UPDATE items SET id = 99 RETURNING id;");
        assert!(matches!(
            sqlite_inspectable_script_cancellable(file.path(), &write_after_runtime_error, &cancellation),
            Err(Error::UnsupportedScriptStatement(2))
        ));
        assert!(matches!(sqlite_inspectable_script_cancellable(file.path(), "SELECT 1; SELECT ?;", &cancellation), Err(Error::InvalidQuery)));
        assert!(sqlite_inspectable_script_cancellable(file.path(), "SELECT 1; SELECT abs(-9223372036854775808);", &cancellation).is_err());
        assert_eq!(writer.query_row("SELECT id FROM items", [], |row| row.get::<_, i64>(0)).unwrap(), 73);
    }

    #[test]
    fn script_announces_execution_only_after_preparation_and_binding() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let writer = Connection::open(file.path()).unwrap();
        writer.execute_batch("CREATE TABLE items(id INTEGER); INSERT INTO items VALUES (73);").unwrap();
        let cancellation = QueryCancellation::default();
        let starts = std::cell::Cell::new(0);
        let started = || starts.set(starts.get() + 1);
        let parameterized = "SELECT id FROM items; SELECT {{value}};";

        assert!(matches!(
            sqlite_script_with_parameters_and_started(file.path(), "SELECT 1; UPDATE items SET id = 99;", None, &cancellation, started),
            Err(Error::UnsupportedScriptStatement(2))
        ));
        assert!(matches!(
            sqlite_script_with_parameters_and_started(file.path(), parameterized, None, &cancellation, started).unwrap(),
            SqlScriptOutcome::Parameters(names) if names == ["value"]
        ));
        assert!(matches!(
            sqlite_script_with_parameters_and_started(file.path(), parameterized, Some(&BTreeMap::new()), &cancellation, started),
            Err(Error::InvalidParameter(_))
        ));
        let cancelled = QueryCancellation::default();
        cancelled.cancel();
        assert!(matches!(sqlite_script_with_parameters_and_started(file.path(), "SELECT 1; SELECT 2;", None, &cancelled, started), Err(Error::Cancelled)));
        assert_eq!(starts.get(), 0);

        assert!(matches!(
            sqlite_script_with_parameters_and_started(file.path(), "SELECT 1; SELECT 2;", None, &cancellation, started).unwrap(),
            SqlScriptOutcome::Preview(results) if results.len() == 2
        ));
        assert_eq!(starts.get(), 1);

        let values = BTreeMap::from([("value".into(), SqlParameter::Integer(99))]);
        assert!(matches!(
            sqlite_script_with_parameters_and_started(file.path(), parameterized, Some(&values), &cancellation, started).unwrap(),
            SqlScriptOutcome::Preview(results) if results.len() == 2 && results[1].preview.preview.rows == [vec![Cell::Integer(99)]]
        ));
        assert_eq!(starts.get(), 2);
    }

    #[test]
    fn script_respects_one_read_snapshot_and_retention_caps() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let writer = Connection::open(file.path()).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE items(id INTEGER); INSERT INTO items VALUES (73);").unwrap();
        let cancellation = QueryCancellation::default();
        let mut reader = open_read_only_until(file.path(), Some(&cancellation), Instant::now() + CANCELLABLE_QUERY_TIMEOUT).unwrap();
        reader.authorizer(None::<fn(AuthContext<'_>) -> Authorization>).unwrap();
        reader.execute_batch("BEGIN DEFERRED").unwrap();
        reader.authorizer(Some(authorize_read)).unwrap();
        assert_eq!(reader.query_row("SELECT id FROM items", [], |row| row.get::<_, i64>(0)).unwrap(), 73);
        writer.execute_batch("UPDATE items SET id=99").unwrap();
        let sql = "SELECT id FROM items; SELECT id FROM items;";
        let spans = sql_statement_spans(sql, SqlDialect::Sqlite).unwrap();
        let SqlScriptOutcome::Preview(previous) = preview_script_on_connection(&reader, sql, spans, None, &cancellation, || {}).unwrap() else {
            panic!("unbound script must produce previews");
        };
        assert!(previous.iter().all(|result| result.preview.preview.rows == [vec![Cell::Integer(73)]]));
        let fresh = sqlite_inspectable_script_cancellable(file.path(), sql, &cancellation).unwrap();
        assert!(fresh.iter().all(|(_, result)| result.preview.rows == [vec![Cell::Integer(99)]]));

        let bounded = sqlite_inspectable_script_cancellable(
            file.path(),
            "WITH RECURSIVE x(n) AS (VALUES (1) UNION ALL SELECT n+1 FROM x WHERE n<65) SELECT zeroblob(65536) FROM x;",
            &cancellation,
        )
        .unwrap();
        let preview = &bounded[0].1;
        assert_eq!(preview.preview.rows.len(), SCRIPT_PREVIEW_ROWS);
        assert!(preview.preview.more_rows);
        assert!(matches!(preview.exact_cell(3, 0), Some(ExactCell::Blob(bytes)) if bytes.len() == 65536));
        assert_eq!(preview.exact_cell(4, 0), None);
        cancellation.cancel();
        assert!(matches!(sqlite_inspectable_script_cancellable(file.path(), "SELECT 1; SELECT 2;", &cancellation), Err(Error::Cancelled)));
    }
}
