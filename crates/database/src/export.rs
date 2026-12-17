//! Full, bounded SQLite result exports into a caller-owned staging writer.

use std::collections::{BTreeMap, HashSet};
use std::io::{self, BufWriter, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD;
use base64::write::EncoderWriter;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization, TransactionOperation};
use rusqlite::limits::Limit;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, Params, Statement, params_from_iter};

use super::browse::{browse_transaction, relation_query};
use super::parameters::{SqlParameter, prepare_bound_query};
use super::{BrowseRequest, Error, QueryCancellation, Relation, authorize_read, open_read_only_until, prepare_read_only, validate_preview_sql};

const MAX_ROWS: usize = 100_000;
const MAX_FIELDS: usize = 512;
const MAX_BYTES: usize = 128 * 1024 * 1024;
const EXPORT_TIMEOUT: Duration = Duration::from_secs(90);

/// The SQL result or relation to read from a SQLite file.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExportSource {
    Query(String),
    /// Export all matches in browse order, ignoring the preview page index.
    Relation {
        relation: Relation,
        request: BrowseRequest,
    },
}

/// Output encoding for a full SQLite export.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExportFormat {
    /// Spreadsheet-safe CSV. Binary values require JSON Lines.
    Csv,
    /// One object per row, with BLOB values represented as base64 tags.
    JsonLines,
}

/// The result of successfully streaming and flushing an export.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExportSummary {
    pub rows: usize,
}

enum StreamSource<'a> {
    Query { sql: &'a str, values: Option<&'a BTreeMap<String, SqlParameter>> },
    Relation { relation: &'a Relation, request: &'a BrowseRequest },
}

/// Stream complete SQLite values to a staging writer. Call from a background task.
///
/// # Errors
///
/// Returns an error for invalid SQL, invalid encoding, database or writer
/// failure, cancellation, or a result exceeding 100,000 rows, 512 fields,
/// 128 MiB or 90 seconds. Discard any staged output after an error.
pub fn sqlite_export(
    path: &Path,
    source: &ExportSource,
    format: ExportFormat,
    writer: &mut dyn Write,
    cancellation: &QueryCancellation,
) -> Result<ExportSummary, Error> {
    let source = match source {
        ExportSource::Query(sql) => StreamSource::Query { sql, values: None },
        ExportSource::Relation { relation, request } => StreamSource::Relation { relation, request },
    };
    export(path, source, format, writer, cancellation)
}

/// Stream one read-only SQLite query with scalar values bound to its
/// `{{name}}` markers. Call from a background task with a staging writer.
///
/// # Errors
///
/// Returns the same errors as [`sqlite_export`], or an error when the values
/// do not exactly match the statement's markers. Discard any staged output
/// after an error.
pub fn sqlite_export_with_parameters(
    path: &Path,
    sql: &str,
    values: &BTreeMap<String, SqlParameter>,
    format: ExportFormat,
    writer: &mut dyn Write,
    cancellation: &QueryCancellation,
) -> Result<ExportSummary, Error> {
    export(path, StreamSource::Query { sql, values: Some(values) }, format, writer, cancellation)
}

fn export(
    path: &Path,
    source: StreamSource<'_>,
    format: ExportFormat,
    writer: &mut dyn Write,
    cancellation: &QueryCancellation,
) -> Result<ExportSummary, Error> {
    if cancellation.is_cancelled() {
        return Err(Error::Cancelled);
    }
    if let StreamSource::Query { sql, .. } = source {
        validate_preview_sql(sql)?;
    }
    let deadline = Instant::now() + EXPORT_TIMEOUT;
    let mut output = BoundedOutput::new(writer, cancellation, deadline, MAX_BYTES);
    let result = stream_source(path, source, format, &mut output);
    if cancellation.is_cancelled() {
        return Err(Error::Cancelled);
    }
    if Instant::now() >= deadline {
        return Err(Error::InvalidExport("The SQLite export exceeded its 90-second time limit."));
    }
    if output.exceeded {
        return Err(Error::InvalidExport("The SQLite export exceeds the 128 MiB size limit."));
    }
    if matches!(&result, Err(Error::Sqlite(rusqlite::Error::SqliteFailure(error, _))) if error.code == rusqlite::ErrorCode::TooBig) {
        return Err(Error::InvalidExport("A SQLite value or row exceeds the 128 MiB export size limit."));
    }
    result
}

fn stream_source(path: &Path, source: StreamSource<'_>, format: ExportFormat, output: &mut BoundedOutput<'_>) -> Result<ExportSummary, Error> {
    let mut connection = open_read_only_until(path, Some(output.cancellation), output.deadline)?;
    connection.set_limit(Limit::SQLITE_LIMIT_LENGTH, MAX_BYTES as i32)?;
    let cancellation = output.cancellation;
    let mut writer = BufWriter::with_capacity(64 * 1024, output);
    let summary = match source {
        StreamSource::Query { sql, values } => {
            begin_query_snapshot(&mut connection)?;
            let (mut statement, arguments) = match values {
                Some(values) => prepare_bound_query(&connection, sql, values)?,
                None => (prepare_read_only(&connection, sql)?, Vec::new()),
            };
            stream_statement(&mut statement, params_from_iter(arguments), format, &mut writer, cancellation)?
        }
        StreamSource::Relation { relation, request } => {
            let transaction = browse_transaction(&mut connection)?;
            let (sql, params) = relation_query(&transaction, relation, request)?;
            validate_preview_sql(&sql)?;
            let mut statement = prepare_read_only(&transaction, &sql)?;
            stream_statement(&mut statement, params_from_iter(params), format, &mut writer, cancellation)?
        }
    };
    writer.flush()?;
    Ok(summary)
}

fn begin_query_snapshot(connection: &mut Connection) -> Result<(), Error> {
    connection.authorizer(Some(|context: AuthContext<'_>| match context.action {
        AuthAction::Transaction { operation: TransactionOperation::Begin } => Authorization::Allow,
        _ => authorize_read(context),
    }))?;
    connection.execute_batch("BEGIN")?;
    connection.authorizer(Some(authorize_read))?;
    // Pin the schema before preparing the user statement. Closing this private
    // connection rolls back its read-only transaction.
    connection.query_row("SELECT EXISTS(SELECT 1 FROM main.sqlite_schema)", [], |row| row.get::<_, bool>(0))?;
    Ok(())
}

fn field_names(statement: &Statement<'_>, format: ExportFormat) -> Result<Vec<String>, Error> {
    if !(1..=MAX_FIELDS).contains(&statement.column_count()) {
        return Err(Error::InvalidExport("A SQLite export requires between 1 and 512 fields."));
    }
    // rusqlite's safe column-name accessor panics on invalid UTF-8.
    // Reject a malformed database header before emitting any bytes.
    let names = catch_unwind(AssertUnwindSafe(|| {
        let mut remaining = MAX_BYTES;
        statement
            .column_names()
            .map(|name| {
                remaining = remaining.checked_sub(name.len()).ok_or(Error::InvalidExport("The SQLite export field names exceed the size limit."))?;
                Ok(name.to_owned())
            })
            .collect::<Result<Vec<_>, Error>>()
    }))
    .map_err(|_| Error::InvalidExport("SQLite export requires valid UTF-8 field names."))??;
    if format == ExportFormat::JsonLines && names.iter().collect::<HashSet<_>>().len() != names.len() {
        return Err(Error::InvalidExport("JSON Lines export requires unique field names. Use SQL aliases to name each field."));
    }
    Ok(names)
}

fn stream_statement(
    statement: &mut Statement<'_>,
    params: impl Params,
    format: ExportFormat,
    writer: &mut dyn Write,
    cancellation: &QueryCancellation,
) -> Result<ExportSummary, Error> {
    let names = field_names(statement, format)?;
    let mut rows = statement.query(params)?;
    if format == ExportFormat::Csv {
        for (index, name) in names.iter().enumerate() {
            comma(writer, index)?;
            csv_text(writer, name, "")?;
        }
        writer.write_all(b"\r\n")?;
    }
    let mut count = 0;
    while let Some(row) = rows.next()? {
        if count == MAX_ROWS {
            return Err(Error::InvalidExport("The SQLite export exceeds the 100,000-row limit."));
        }
        if format == ExportFormat::JsonLines {
            writer.write_all(b"{")?;
        }
        for (index, name) in names.iter().enumerate() {
            if cancellation.is_cancelled() {
                return Err(Error::Cancelled);
            }
            comma(writer, index)?;
            let cell = row.get_ref(index)?;
            match format {
                ExportFormat::Csv => csv_cell(writer, cell)?,
                ExportFormat::JsonLines => {
                    json_scalar(writer, name)?;
                    writer.write_all(b":")?;
                    json_cell(writer, cell)?;
                }
            }
        }
        writer.write_all(match format {
            ExportFormat::Csv => b"\r\n",
            ExportFormat::JsonLines => b"}\n",
        })?;
        count += 1;
    }
    Ok(ExportSummary { rows: count })
}

fn comma(writer: &mut dyn Write, column: usize) -> io::Result<()> {
    if column > 0 {
        writer.write_all(b",")?;
    }
    Ok(())
}

fn utf8_text(bytes: &[u8]) -> Result<&str, Error> {
    std::str::from_utf8(bytes).map_err(|_| Error::InvalidExport("SQLite export requires valid UTF-8 text. Export binary data as a BLOB with JSON Lines."))
}

fn csv_cell(writer: &mut dyn Write, cell: ValueRef<'_>) -> Result<(), Error> {
    match cell {
        ValueRef::Null => writer.write_all(br#""\N""#)?,
        ValueRef::Integer(number) => write!(writer, "{number}")?,
        ValueRef::Real(number) if number.is_finite() => write!(writer, "{number}")?,
        ValueRef::Real(_) => return Err(Error::InvalidExport("SQLite export cannot encode a non-finite number.")),
        ValueRef::Text(bytes) => csv_text(writer, utf8_text(bytes)?, r"\E")?,
        ValueRef::Blob(_) => return Err(Error::InvalidExport("CSV cannot represent SQLite BLOBs. Export to JSON Lines instead.")),
    }
    Ok(())
}

fn csv_text(writer: &mut dyn Write, text: &str, empty: &str) -> Result<(), Error> {
    if text.contains('\0') {
        return Err(Error::InvalidExport("CSV does not support text containing NUL. Export to JSON Lines instead."));
    }
    writer.write_all(b"\"")?;
    if text.is_empty() {
        writer.write_all(empty.as_bytes())?;
    } else {
        if csv_requires_formula_escape(text) {
            writer.write_all(b"'")?;
        } else if text.starts_with('\\') {
            // Distinguish literal values from the NULL/empty markers.
            writer.write_all(b"\\")?;
        }
        for (index, fragment) in text.split('"').enumerate() {
            if index > 0 {
                writer.write_all(b"\"\"")?;
            }
            writer.write_all(fragment.as_bytes())?;
        }
    }
    writer.write_all(b"\"")?;
    Ok(())
}

/// Whether untrusted CSV text needs a leading apostrophe for spreadsheet use.
pub fn csv_requires_formula_escape(value: &str) -> bool {
    value.starts_with(['\t', '\r', '\n'])
        || value
            .trim_start_matches(|character: char| {
                character.is_whitespace()
                    || character.is_control()
                    || matches!(
                        character,
                        '\u{200B}'..='\u{200F}'
                            | '\u{202A}'..='\u{202E}'
                            | '\u{2060}'..='\u{2064}'
                            | '\u{2066}'..='\u{2069}'
                            | '\u{061C}'
                            | '\u{FEFF}'
                            | '\u{00AD}'
                    )
            })
            .starts_with(['=', '+', '-', '@', '＝', '＋', '－', '＠'])
}

pub(super) fn json_scalar(writer: &mut dyn Write, value: &(impl serde::Serialize + ?Sized)) -> Result<(), Error> {
    serde_json::to_writer(writer, value).map_err(|error| Error::ExportIo(io::Error::other(error)))
}

pub(super) fn json_cell(writer: &mut dyn Write, cell: ValueRef<'_>) -> Result<(), Error> {
    match cell {
        ValueRef::Null => writer.write_all(b"null")?,
        ValueRef::Integer(number) => json_scalar(writer, &number)?,
        ValueRef::Real(number) if number.is_finite() => json_scalar(writer, &number)?,
        ValueRef::Real(_) => return Err(Error::InvalidExport("SQLite export cannot encode a non-finite number.")),
        ValueRef::Text(bytes) => json_scalar(writer, utf8_text(bytes)?)?,
        ValueRef::Blob(bytes) => {
            writer.write_all(br#"{"$binary":""#)?;
            {
                let mut encoder = EncoderWriter::new(&mut *writer, &STANDARD);
                encoder.write_all(bytes)?;
                encoder.finish()?;
            }
            writer.write_all(b"\"}")?;
        }
    }
    Ok(())
}

pub(super) struct BoundedOutput<'a> {
    writer: &'a mut dyn Write,
    cancellation: &'a QueryCancellation,
    deadline: Instant,
    remaining: usize,
    exceeded: bool,
}

impl<'a> BoundedOutput<'a> {
    pub(super) fn new(writer: &'a mut dyn Write, cancellation: &'a QueryCancellation, deadline: Instant, limit: usize) -> Self {
        Self { writer, cancellation, deadline, remaining: limit, exceeded: false }
    }

    pub(super) fn exceeded(&self) -> bool {
        self.exceeded
    }

    fn check(&self) -> io::Result<()> {
        if self.cancellation.is_cancelled() {
            return Err(io::Error::other("The SQLite export was cancelled."));
        }
        if Instant::now() >= self.deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "The SQLite export timed out."));
        }
        Ok(())
    }
}

impl Write for BoundedOutput<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.check()?;
        if bytes.len() > self.remaining {
            self.exceeded = true;
            return Err(io::Error::new(io::ErrorKind::FileTooLarge, "The SQLite export exceeds the size limit."));
        }
        let written = self.writer.write(bytes)?;
        self.remaining -= written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.check()?;
        self.writer.flush()
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::ExportIo(error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BrowseFilter, BrowseSort, RelationKind, SortDirection};
    use serde_json::{Value, json};

    #[test]
    fn query_exports_preserve_full_cells_and_escape_spreadsheet_formulas() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let cancellation = QueryCancellation::default();
        let source = ExportSource::Query(
            r#"SELECT -12 AS number, NULL AS absent, '' AS blank, '  =1+1' AS "@formula", '\N' AS sentinel,
                       'a"b' || char(13) || char(10) || 'c' AS multiline"#
                .into(),
        );
        let mut csv = Vec::new();
        assert_eq!(sqlite_export(file.path(), &source, ExportFormat::Csv, &mut csv, &cancellation).unwrap().rows, 1);
        assert_eq!(
            String::from_utf8(csv).unwrap(),
            concat!(r#""number","absent","blank","'@formula","sentinel","multiline""#, "\r\n", r#"-12,"\N","\E","'  =1+1","\\N","a""b"#, "\r\n", "c\"\r\n",)
        );
        let native = ExportSource::Query(
            "SELECT 9007199254740993 AS exact, 1.5 AS real, NULL AS missing, char(0) AS nul, x'FF00' AS blob, printf('%0300d',1) AS long_text".into(),
        );
        let mut output = Vec::new();
        assert_eq!(sqlite_export(file.path(), &native, ExportFormat::JsonLines, &mut output, &cancellation).unwrap().rows, 1);
        let row: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(row["exact"], json!(9_007_199_254_740_993_i64));
        assert_eq!(row["real"], json!(1.5));
        assert!(row["missing"].is_null());
        assert_eq!(row["nul"], json!("\0"));
        assert_eq!(row["blob"], json!({"$binary":"/wA="}));
        assert_eq!(row["long_text"].as_str().unwrap().len(), 300);
        assert_eq!(output.last(), Some(&b'\n'));
        assert!(matches!(
            sqlite_export(file.path(), &ExportSource::Query("SELECT x'ff' AS payload".into()), ExportFormat::Csv, &mut io::sink(), &cancellation),
            Err(Error::InvalidExport(message)) if message.contains("JSON Lines")
        ));
        for value in ["\tplain", "\rplain", "\nplain", "＋14", "\u{200B}＝formula", "\u{202E} @formula"] {
            let mut field = Vec::new();
            csv_text(&mut field, value, r"\E").unwrap();
            assert_eq!(String::from_utf8(field).unwrap(), format!("\"'{value}\""));
        }
    }

    #[test]
    fn parameterized_export_bindings_preserve_full_rows_and_cells_in_both_formats() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let cancellation = QueryCancellation::default();
        let row_count = crate::MAX_ROWS + 36;
        let sql = format!(
            "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<{row_count})
             SELECT n AS id, {{{{note}}}} AS label, {{{{absent}}}} AS missing, {{{{empty}}}} AS blank,
                {{{{signed}}}} AS signed_value, {{{{ratio}}}} AS ratio, {{{{flag}}}} AS flag
             FROM seq WHERE {{{{note}}}} = {{{{note}}}} ORDER BY n"
        );
        let note = format!("={}", r#"İstanbul '; "SELECT" "#.repeat(30));
        let values = BTreeMap::from([
            ("note".to_owned(), SqlParameter::Text(note.clone())),
            ("absent".to_owned(), SqlParameter::Null),
            ("empty".to_owned(), SqlParameter::Text(String::new())),
            ("signed".to_owned(), SqlParameter::Integer(i64::MIN)),
            ("ratio".to_owned(), SqlParameter::Real(0.125)),
            ("flag".to_owned(), SqlParameter::Boolean(true)),
        ]);

        let mut csv = Vec::new();
        let result = sqlite_export_with_parameters(file.path(), &sql, &values, ExportFormat::Csv, &mut csv, &cancellation).unwrap();
        assert_eq!(result.rows, row_count);
        let csv = String::from_utf8(csv).unwrap();
        let escaped_note = note.replace('"', "\"\"");
        let mut lines = csv.split_terminator("\r\n");
        assert_eq!(lines.next().unwrap(), r#""id","label","missing","blank","signed_value","ratio","flag""#);
        for id in 1..=row_count {
            assert_eq!(lines.next().unwrap(), format!(r#"{id},"'{escaped_note}","\N","\E",-9223372036854775808,0.125,1"#));
        }
        assert!(lines.next().is_none());

        let mut json_lines = Vec::new();
        let result = sqlite_export_with_parameters(file.path(), &sql, &values, ExportFormat::JsonLines, &mut json_lines, &cancellation).unwrap();
        assert_eq!(result.rows, row_count);
        let expected =
            (1..=row_count).map(|id| json!({ "id": id, "label": note, "missing": null, "blank": "", "signed_value": i64::MIN, "ratio": 0.125, "flag": 1 }));
        let rows = serde_json::Deserializer::from_slice(&json_lines).into_iter::<Value>().collect::<Result<Vec<_>, _>>().unwrap();
        assert!(rows.into_iter().eq(expected));
    }

    #[test]
    fn parameterized_export_rejects_invalid_bindings_and_sql_before_writing() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection.execute_batch("CREATE TABLE items (n INT); INSERT INTO items VALUES (7)").unwrap();
        let cancellation = QueryCancellation::default();
        let values = BTreeMap::from([("n".to_owned(), SqlParameter::Integer(9))]);
        let mut output = Vec::new();
        for (sql, provided) in [
            ("SELECT {{missing}}", &values),
            ("SELECT {{n}}, {{missing}}", &values),
            ("SELECT '{{n}}'", &values),
            ("SELECT {{n}}, ? AS mixed", &values),
            ("SELECT {{n}}", &BTreeMap::new()),
        ] {
            assert!(matches!(
                sqlite_export_with_parameters(file.path(), sql, provided, ExportFormat::Csv, &mut output, &cancellation),
                Err(Error::InvalidParameter(_))
            ));
            assert!(output.is_empty());
        }
        for format in [ExportFormat::Csv, ExportFormat::JsonLines] {
            for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                let values = BTreeMap::from([("n".to_owned(), SqlParameter::Real(invalid))]);
                assert!(matches!(
                    sqlite_export_with_parameters(file.path(), "SELECT {{n}}", &values, format, &mut output, &cancellation),
                    Err(Error::InvalidParameter(_))
                ));
                assert!(output.is_empty());
            }
        }
        for sql in ["SELECT {{n}}; SELECT 2", "UPDATE items SET n={{n}} RETURNING n"] {
            assert!(sqlite_export_with_parameters(file.path(), sql, &values, ExportFormat::Csv, &mut output, &cancellation).is_err());
            assert!(output.is_empty());
        }
        assert_eq!(connection.query_row("SELECT n FROM items", [], |row| row.get::<_, i64>(0)).unwrap(), 7);
    }

    #[test]
    fn relation_export_respects_filter_and_sort_without_preview_paging() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection
            .execute_batch(
                r#"CREATE TABLE "orders ""FY"";--" (id INT PRIMARY KEY, "notes.field" TEXT, score INT);
                   WITH RECURSIVE seq(n) AS (VALUES (1) UNION ALL SELECT n+1 FROM seq WHERE n<302)
                   INSERT INTO "orders ""FY"";--"
                   SELECT n, CASE WHEN n%8=0 THEN 'find%_ archive' WHEN n%2=0 THEN 'find%_ current' ELSE 'current' END, n%4 FROM seq;"#,
            )
            .unwrap();
        let mut output = Vec::new();
        let source = ExportSource::Relation {
            relation: Relation { name: r#"orders "FY";--"#.into(), kind: RelationKind::Table },
            request: BrowseRequest {
                page: u32::MAX,
                search: Some("FIND%_".into()),
                filters: vec![BrowseFilter { column: "notes.field".into(), value: "current".into() }],
                sorts: vec![
                    BrowseSort { column: "score".into(), direction: SortDirection::Descending },
                    BrowseSort { column: "id".into(), direction: SortDirection::Descending },
                ],
            },
        };
        let result = sqlite_export(file.path(), &source, ExportFormat::JsonLines, &mut output, &QueryCancellation::default()).unwrap();
        assert_eq!(result.rows, 114);
        let rows = serde_json::Deserializer::from_slice(&output).into_iter::<Value>().collect::<Result<Vec<_>, _>>().unwrap();
        let expected = (2..=302).rev().step_by(4).chain((4..=300).rev().step_by(8)).collect::<Vec<_>>();
        assert_eq!(rows.iter().map(|row| row["id"].as_i64().unwrap()).collect::<Vec<_>>(), expected);
        assert!(rows.iter().all(|row| row["notes.field"] == "find%_ current"));
    }

    #[test]
    fn export_rejects_unsafe_sql_ambiguous_keys_and_oversized_values() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection.execute_batch("CREATE TABLE source (n INT); INSERT INTO source VALUES (7)").unwrap();
        let cancellation = QueryCancellation::default();
        let export = |sql: &str| sqlite_export(file.path(), &ExportSource::Query(sql.into()), ExportFormat::JsonLines, &mut io::sink(), &cancellation);
        for sql in [
            "SELECT 1; SELECT 2",
            "UPDATE source SET n=9 RETURNING n",
            "PRAGMA main.table_xinfo('source')",
            "SELECT 1 AS same, 2 AS same",
            "SELECT CAST(x'FF' AS TEXT) AS invalid_utf8",
            "SELECT 1e999 AS infinity",
            "SELECT zeroblob(134217729) AS over_limit",
        ] {
            assert!(export(sql).is_err(), "{sql}");
        }
        assert_eq!(connection.query_row("SELECT n FROM source", [], |row| row.get::<_, i64>(0)).unwrap(), 7);
        let sql = format!("WITH RECURSIVE seq(n) AS (VALUES (1) UNION ALL SELECT n+1 FROM seq WHERE n<{}) SELECT n FROM seq", MAX_ROWS + 1);
        assert!(matches!(export(&sql), Err(Error::InvalidExport(message)) if message.contains("100,000")));
    }

    #[test]
    fn export_propagates_cancellation_during_streaming() {
        struct CancelOnWrite(QueryCancellation);

        impl Write for CancelOnWrite {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.cancel();
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let file = tempfile::NamedTempFile::new().unwrap();
        let source = ExportSource::Query(
            "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<10) SELECT zeroblob(100000) AS payload FROM seq".into(),
        );
        let cancellation = QueryCancellation::default();
        let mut writer = CancelOnWrite(cancellation.clone());
        assert!(matches!(sqlite_export(file.path(), &source, ExportFormat::JsonLines, &mut writer, &cancellation), Err(Error::Cancelled)));
        assert!(cancellation.is_cancelled());

        let bound_sql =
            "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<10) SELECT zeroblob(CAST({{size}} AS INTEGER)) AS payload FROM seq";
        let values = BTreeMap::from([("size".to_owned(), SqlParameter::Integer(100000))]);
        let cancellation = QueryCancellation::default();
        let mut writer = CancelOnWrite(cancellation.clone());
        assert!(matches!(
            sqlite_export_with_parameters(file.path(), bound_sql, &values, ExportFormat::JsonLines, &mut writer, &cancellation),
            Err(Error::Cancelled)
        ));
        assert!(cancellation.is_cancelled());
    }

    #[test]
    fn output_limit_refuses_overflow_before_writing_the_next_chunk() {
        let cancellation = QueryCancellation::default();
        let mut bytes = Vec::new();
        let mut sink =
            BoundedOutput { writer: &mut bytes, cancellation: &cancellation, deadline: Instant::now() + EXPORT_TIMEOUT, remaining: 5, exceeded: false };
        sink.write_all(b"first").unwrap();
        assert_eq!(sink.write_all(b"extra").unwrap_err().kind(), io::ErrorKind::FileTooLarge);
        assert!(sink.exceeded);
        assert_eq!(bytes, b"first");
    }
}
