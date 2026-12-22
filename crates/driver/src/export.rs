//! `native-export-csv` and `native-export-jsonl` (`native_export.go`, `transfer.go`,
//! `transfer_jsonl.go`, `native_export_csv.go`): the rows of a read-only query or of a relation, written to stdout
//! as framed CSV or JSON Lines.
//!
//! After the protocol banner the output is `CYDBEXP1`, then frames of a big-endian `u32` length and up to 64 KiB
//! of the file, then a zero length and the row count as a big-endian `u32`. A failure ends the process with status
//! 1 and no trailer; the app discards whatever came before. Frame boundaries carry no meaning: the Go build writes
//! them where its buffers flush.
//!
//! Values reach the file as Go's database/sql values from pgx: the integers, oid, xid and cid as `int64`, the floats
//! as `float64`, `bool`, `bytea` as bytes, `date` and `timestamp` as UTC `time.Time`, `timestamptz` as a
//! `time.Time` in the local zone, json, jsonb and xml as bytes and every other type as PostgreSQL's text.

use std::time::Duration;

use tokio::io::AsyncWriteExt;

use crate::browse::{self, Browse, Object};
use crate::go_text;
use crate::issue::Issue;
use crate::parameters::{self, Parameter};
use crate::postgres;
use crate::source::Source;

const MAGIC: &[u8] = b"CYDBEXP1";
/// The most file bytes in one frame (`nativeExportChunkMax`).
const CHUNK: usize = 64 * 1024;
/// `transferMaxRows`, `transferMaxBytes`, `transferMaxFields`.
pub(crate) const MAX_ROWS: u32 = 100_000;
const MAX_BYTES: usize = 128 << 20;
pub(crate) const MAX_FIELDS: usize = 512;
/// `operationTimeout` of the export operations.
pub(crate) const BUDGET: Duration = Duration::from_secs(90);
/// `validateReadSQLSize`.
const SQL_LIMIT: usize = 128 * 1024;

const BOOL: u32 = 16;
const BYTEA: u32 = 17;
const INT8: u32 = 20;
const INT2: u32 = 21;
const INT4: u32 = 23;
const OID: u32 = 26;
const XID: u32 = 28;
const CID: u32 = 29;
const JSON: u32 = 114;
const XML: u32 = 142;
const FLOAT4: u32 = 700;
const FLOAT8: u32 = 701;
const DATE: u32 = 1082;
const TIMESTAMP: u32 = 1114;
const TIMESTAMPTZ: u32 = 1184;
const NUMERIC: u32 = 1700;
const JSONB: u32 = 3802;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// `exportSpreadsheetCSV`: CSV that a spreadsheet will not read as formulas.
    Csv,
    Jsonl,
}

/// What to export: a query with its parameters, or a relation with the grid's filters, sorts and search.
pub enum Rows<'a> {
    Query { sql: &'a str, parameters: Option<&'a std::collections::BTreeMap<String, Parameter>> },
    Relation { object: &'a Object, browse: Option<&'a Browse> },
}

/// Whether the SQL text passes `validateReadSQLSize`.
pub fn sql_size_valid(sql: &str) -> bool {
    !sql.trim_matches(go_text::is_space).is_empty() && sql.len() <= SQL_LIMIT
}

/// How an export fails: the process exits with status 1, or for a MySQL TIMESTAMP without a fixed session time zone
/// with `nativeExportTimeZoneExit`, so the app can say why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Failure,
    TimeZone,
}

impl From<Issue> for Exit {
    fn from(_: Issue) -> Self {
        Self::Failure
    }
}

/// Run the export and write its frames to stdout. The banner is already written.
pub async fn run(source: &Source, format: Format, rows: Rows<'_>) -> Result<(), Exit> {
    if source.engine == "mysql" {
        return crate::mysql_export::run(source, format, rows).await;
    }
    if source.engine == "sqlserver" {
        return crate::sqlserver_export::run(source, format, rows).await;
    }
    if source.engine == "clickhouse" {
        return crate::clickhouse::export(source, format, rows).await;
    }
    if source.engine == "duckdb" {
        return crate::duckdb::export(source, format, rows).await;
    }
    if source.engine == "redis" {
        return crate::redis::export(source, format, rows).await;
    }
    if source.engine == "mongodb" {
        return crate::mongo::export(source, format, rows).await;
    }
    // CockroachDB exports through the PostgreSQL code, which picks its object list and columns
    // (`browse::relation_select`); its values arrive in the PostgreSQL wire formats.
    if !matches!(source.engine.as_str(), "postgres" | "cockroach") {
        return Err(Exit::Failure);
    }
    Ok(run_postgres(source, format, rows).await?)
}

/// The export of a PostgreSQL query or relation (the module's description).
async fn run_postgres(source: &Source, format: Format, rows: Rows<'_>) -> Result<(), Issue> {
    let settings = match &rows {
        Rows::Query { sql, .. } => {
            if !sql_size_valid(sql) {
                return Err(Issue::Failed);
            }
            None
        }
        Rows::Relation { object, browse } => {
            if !relation_kind(&object.kind) || !browse::valid_column(&object.schema) || !browse::valid_column(&object.name) {
                return Err(Issue::Failed);
            }
            let settings = browse::settings(*browse)?.without_cursor()?;
            if settings.page != 0 {
                return Err(Issue::Failed);
            }
            Some(settings)
        }
    };
    postgres::settings(source)?;
    let mut frames = Frames::default();
    let count = postgres::with_session(source, BUDGET, async |session| {
        let client = &session.client;
        client.batch_execute("begin read only").await.map_err(|_| Issue::Failed)?;
        let count = match &rows {
            Rows::Query { sql, parameters } => {
                let sites = if sql.contains("{{") { parameters::sites(sql).map_err(|_| Issue::Failed)? } else { Vec::new() };
                let bound = parameters::bind(sql, &sites, *parameters).map_err(|()| Issue::Failed)?;
                if !bound.required.is_empty() && parameters.is_none() || !crate::sql_check::bound_allowed(&bound.sql) {
                    return Err(Issue::Failed);
                }
                let arguments: Vec<Option<&str>> = bound.arguments.iter().map(Option::as_deref).collect();
                stream(client, &bound.sql, &arguments, format, &mut frames).await?
            }
            Rows::Relation { object, .. } => {
                let settings = settings.as_ref().ok_or(Issue::Failed)?;
                browse::require_visible_in(client, object, source.is_cockroach()).await?;
                let projection = format!("SELECT * FROM {} LIMIT 0", crate::data::qualified(object));
                let statement = client.prepare(&projection).await.map_err(|_| Issue::Failed)?;
                client.query(&statement, &[]).await.map_err(|_| Issue::Failed)?;
                browse::require_visible_in(client, object, source.is_cockroach()).await?;
                if statement.columns().is_empty() || statement.columns().len() > MAX_FIELDS {
                    return Err(Issue::Failed);
                }
                let (sql, params) = browse::relation_select(client, object, settings, source.is_cockroach()).await?;
                let sql = format!("{sql} LIMIT {}", MAX_ROWS + 1);
                let params: Vec<Option<&str>> = params.into_iter().map(Some).collect();
                stream(client, &sql, &params, format, &mut frames).await?
            }
        };
        frames.flush(true).await?;
        // The Go driver rolls back before it writes the trailer, and a failed rollback fails the export.
        client.batch_execute("rollback").await.map_err(|_| Issue::Failed)?;
        Ok(count)
    })
    .await?;
    frames.finish(count).await
}

/// The relation kinds an export reads.
fn relation_kind(kind: &str) -> bool {
    matches!(kind, "table" | "view" | "materialized view" | "foreign table")
}

/// The file's bytes on their way to stdout, framed.
#[derive(Default)]
pub(crate) struct Frames {
    buffer: Vec<u8>,
    started: bool,
    total: usize,
}

impl Frames {
    /// Add file bytes, within the transfer limit.
    pub(crate) fn push(&mut self, bytes: &[u8]) -> Result<(), Issue> {
        if bytes.len() > MAX_BYTES - self.total {
            return Err(Issue::Failed);
        }
        self.total += bytes.len();
        self.buffer.extend_from_slice(bytes);
        Ok(())
    }

    /// Write full frames, and with `all` the rest too.
    pub(crate) async fn flush(&mut self, all: bool) -> Result<(), Issue> {
        let mut out = Vec::new();
        let mut taken = 0;
        while self.buffer.len() - taken >= CHUNK || all && taken < self.buffer.len() {
            if !self.started {
                out.extend_from_slice(MAGIC);
                self.started = true;
            }
            let length = (self.buffer.len() - taken).min(CHUNK);
            out.extend_from_slice(&u32::try_from(length).map_err(|_| Issue::Failed)?.to_be_bytes());
            out.extend_from_slice(&self.buffer[taken..taken + length]);
            taken += length;
        }
        if out.is_empty() {
            return Ok(());
        }
        self.buffer.drain(..taken);
        write(&out).await
    }

    /// The trailer: the magic if nothing was written yet, then a zero length and the row count.
    pub(crate) async fn finish(mut self, count: u32) -> Result<(), Issue> {
        self.flush(true).await?;
        let mut out = Vec::new();
        if !self.started {
            out.extend_from_slice(MAGIC);
        }
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(&count.to_be_bytes());
        write(&out).await
    }
}

async fn write(bytes: &[u8]) -> Result<(), Issue> {
    let mut stdout = tokio::io::stdout();
    stdout.write_all(bytes).await.map_err(|_| Issue::Failed)?;
    stdout.flush().await.map_err(|_| Issue::Failed)
}

/// A value as Go's database/sql hands it to the export.
enum Value<'a> {
    Null,
    /// An `int64`, as its digits.
    Integer(&'a str),
    Float(f64),
    Bool(bool),
    /// `bytea`.
    Binary(&'a [u8]),
    /// A string, or bytes that are not binary (json, jsonb, xml).
    Text(&'a str),
    /// A `time.Time`: microseconds since 2000-01-01 UTC and the zone's offset in seconds.
    Time {
        micros: i64,
        offset: i64,
    },
    /// A date or timestamp that is still a `time.Time` but prints as text (`transferDateTimeValue`).
    Formatted(String),
}

/// The value of a column read in [`crate::values::result_format`], and whether it came as a string (which the
/// spreadsheet protection looks at).
fn value(oid: u32, raw: Option<&[u8]>) -> Result<(Value<'_>, bool), Issue> {
    let Some(raw) = raw else { return Ok((Value::Null, false)) };
    let text = || std::str::from_utf8(raw).map_err(|_| Issue::Failed);
    Ok(match oid {
        BOOL => match raw {
            [0] => (Value::Bool(false), false),
            [1] => (Value::Bool(true), false),
            _ => return Err(Issue::Failed),
        },
        BYTEA => (Value::Binary(raw), true),
        INT2 | INT4 | INT8 | OID | XID | CID => (Value::Integer(text()?), false),
        FLOAT4 => (Value::Float(f64::from(f32::from_be_bytes(raw.try_into().map_err(|_| Issue::Failed)?))), false),
        FLOAT8 => (Value::Float(f64::from_be_bytes(raw.try_into().map_err(|_| Issue::Failed)?)), false),
        DATE => match i32::from_be_bytes(raw.try_into().map_err(|_| Issue::Failed)?) {
            i32::MAX => (Value::Text("infinity"), true),
            i32::MIN => (Value::Text("-infinity"), true),
            days => {
                let micros = i64::from(days) * 86_400_000_000;
                let time = crate::values::rfc3339(micros, 0);
                if (1..=9999).contains(&year(micros, 0)) {
                    (Value::Formatted(time[..10].to_owned()), false)
                } else {
                    (Value::Time { micros, offset: 0 }, false)
                }
            }
        },
        TIMESTAMP | TIMESTAMPTZ => match i64::from_be_bytes(raw.try_into().map_err(|_| Issue::Failed)?) {
            i64::MAX => (Value::Text("infinity"), true),
            i64::MIN => (Value::Text("-infinity"), true),
            micros if oid == TIMESTAMPTZ => (Value::Time { micros, offset: crate::values::local_offset(micros).map_err(|()| Issue::Failed)? }, false),
            micros if (1..=9999).contains(&year(micros, 0)) => {
                let time = crate::values::rfc3339(micros, 0);
                (Value::Formatted(time.trim_end_matches('Z').to_owned()), false)
            }
            micros => (Value::Time { micros, offset: 0 }, false),
        },
        JSON | JSONB | XML => (Value::Text(text()?), true),
        _ => (Value::Text(text()?), true),
    })
}

/// The year of a `time.Time` in its zone.
fn year(micros: i64, offset: i64) -> i128 {
    let seconds = (i128::from(micros) + i128::from(offset + 946_684_800) * 1_000_000).div_euclid(1_000_000);
    crate::values::civil_from_days(seconds.div_euclid(86_400)).0
}

/// Run `sql` and write each row in `format`; the row count.
async fn stream(client: &tokio_postgres::Client, sql: &str, params: &[Option<&str>], format: Format, frames: &mut Frames) -> Result<u32, Issue> {
    let statement = client.prepare(sql).await.map_err(|_| Issue::Failed)?;
    let names: Vec<&str> = statement.columns().iter().map(tokio_postgres::Column::name).collect();
    let types: Vec<u32> = statement.columns().iter().map(|column| column.type_().oid()).collect();
    if names.is_empty() || names.len() > MAX_FIELDS {
        return Err(Issue::Failed);
    }
    let keys = match format {
        Format::Csv => {
            let mut header = Vec::with_capacity(names.len());
            for name in &names {
                if name.contains('\0') {
                    return Err(Issue::Failed);
                }
                header.push(if formula(name) { format!("'{name}") } else { (*name).to_owned() });
            }
            frames.push(&csv_record(&header))?;
            Vec::new()
        }
        Format::Jsonl => {
            let mut keys = Vec::with_capacity(names.len());
            for (index, name) in names.iter().enumerate() {
                if names[..index].contains(name) {
                    return Err(Issue::Failed);
                }
                keys.push(format!("{}:", crate::json::go_encode(name).map_err(|_| Issue::Failed)?));
            }
            keys
        }
    };
    let formats: Vec<i16> = types.iter().map(|&oid| crate::values::result_format(oid)).collect();
    let rows = client.query_raw_with_result_formats_nullable(&statement, params, &formats).await.map_err(|_| Issue::Failed)?;
    let mut rows = std::pin::pin!(rows);
    let mut count = 0;
    let mut cells = Vec::with_capacity(names.len());
    while let Some(row) = std::future::poll_fn(|context| futures_util::Stream::poll_next(rows.as_mut(), context)).await {
        let row = row.map_err(|_| Issue::Failed)?;
        if count == MAX_ROWS {
            return Err(Issue::Failed);
        }
        match format {
            Format::Csv => {
                cells.clear();
                for (index, &oid) in types.iter().enumerate() {
                    cells.push(csv_cell(oid, crate::data::raw(&row, index))?);
                }
                frames.push(&csv_record(&cells))?;
            }
            Format::Jsonl => {
                let mut line = String::from("{");
                for (index, &oid) in types.iter().enumerate() {
                    if index > 0 {
                        line.push(',');
                    }
                    line.push_str(&keys[index]);
                    json_value(&mut line, oid, crate::data::raw(&row, index))?;
                }
                line.push_str("}\n");
                frames.push(line.as_bytes())?;
            }
        }
        count += 1;
        frames.flush(false).await?;
    }
    Ok(count)
}

/// `encoding/csv`'s `Writer.Write` with `,` and `\n`.
pub(crate) fn csv_record(fields: &[String]) -> Vec<u8> {
    let mut out = Vec::new();
    for (index, field) in fields.iter().enumerate() {
        if index > 0 {
            out.push(b',');
        }
        let quoted =
            field == "\\." || field.bytes().any(|byte| matches!(byte, b'\n' | b'\r' | b'"' | b',')) || field.chars().next().is_some_and(go_text::is_space);
        if !quoted {
            out.extend_from_slice(field.as_bytes());
            continue;
        }
        out.push(b'"');
        for byte in field.bytes() {
            if byte == b'"' {
                out.push(b'"');
            }
            out.push(byte);
        }
        out.push(b'"');
    }
    out.push(b'\n');
    out
}

/// `encodeCSVCell` of text.
pub(crate) fn csv_text(text: &str) -> Result<String, Issue> {
    if text.contains('\0') {
        return Err(Issue::Failed);
    }
    Ok(if text.is_empty() {
        "\\E".to_owned()
    } else if text.contains('\r') {
        format!("\\Q{}", go_text::quote(text))
    } else if text.starts_with('\\') {
        format!("\\{text}")
    } else {
        text.to_owned()
    })
}

/// A cell of the spreadsheet CSV: `encodeCSVCell` of the value, then `protectExportCSVCell`.
fn csv_cell(oid: u32, raw: Option<&[u8]>) -> Result<String, Issue> {
    let (value, string) = value(oid, raw)?;
    let encoded = match &value {
        Value::Null => return Ok("\\N".to_owned()),
        Value::Binary(_) => return Err(Issue::Failed),
        Value::Integer(digits) => csv_text(digits)?,
        Value::Float(number) => csv_text(&go_float(*number))?,
        Value::Bool(value) => csv_text(if *value { "true" } else { "false" })?,
        Value::Text(text) => csv_text(text)?,
        Value::Time { micros, offset } => csv_text(&crate::values::rfc3339(*micros, *offset))?,
        Value::Formatted(text) => csv_text(text)?,
    };
    if let (true, Value::Text(text)) = (string, &value)
        && formula(text)
        && !(oid == NUMERIC && crate::data::json_number(text))
    {
        return csv_text(&format!("'{text}"));
    }
    Ok(encoded)
}

/// `fmt.Sprint` of a float64.
pub(crate) fn go_float(number: f64) -> String {
    if number.is_nan() {
        "NaN".into()
    } else if number.is_infinite() {
        if number > 0.0 { "+Inf" } else { "-Inf" }.into()
    } else {
        crate::data::format_g(number)
    }
}

/// `csvNeedsFormulaEscape`: text a spreadsheet would read as a formula, after leading space and invisible characters.
pub(crate) fn formula(value: &str) -> bool {
    if value.starts_with(['\t', '\r', '\n']) {
        return true;
    }
    let invisible = |char: char| {
        go_text::is_space(char)
            || go_text::is_control(char)
            || ('\u{200B}'..='\u{200F}').contains(&char)
            || ('\u{202A}'..='\u{202E}').contains(&char)
            || ('\u{2060}'..='\u{2064}').contains(&char)
            || ('\u{2066}'..='\u{2069}').contains(&char)
            || matches!(char, '\u{061C}' | '\u{FEFF}' | '\u{00AD}')
    };
    value.trim_start_matches(invisible).chars().next().is_some_and(|char| "=+-@＝＋－＠".contains(char))
}

/// `writeJSONLValue` of a value.
fn json_value(line: &mut String, oid: u32, raw: Option<&[u8]>) -> Result<(), Issue> {
    let (value, _) = value(oid, raw)?;
    match value {
        Value::Null => line.push_str("null"),
        Value::Integer(digits) => line.push_str(digits),
        Value::Float(number) => line.push_str(&json_float(number)?),
        Value::Bool(value) => line.push_str(if value { "true" } else { "false" }),
        Value::Binary(bytes) => {
            use base64::Engine;
            line.push_str("{\"$binary\":\"");
            line.push_str(&base64::engine::general_purpose::STANDARD.encode(bytes));
            line.push_str("\"}");
        }
        Value::Text(text) if oid == NUMERIC => {
            if !crate::data::json_number(text) {
                return Err(Issue::Failed);
            }
            line.push_str(text);
        }
        Value::Text(text) => line.push_str(&crate::json::go_encode(text).map_err(|_| Issue::Failed)?),
        Value::Formatted(text) => line.push_str(&crate::json::go_encode(&text).map_err(|_| Issue::Failed)?),
        Value::Time { micros, offset } => {
            // `Time.MarshalJSON` refuses years outside 0 to 9999.
            if !(0..=9999).contains(&year(micros, offset)) {
                return Err(Issue::Failed);
            }
            line.push('"');
            line.push_str(&crate::values::rfc3339(micros, offset));
            line.push('"');
        }
    }
    Ok(())
}

/// `json.Marshal` of a finite float64: plain between 1e-6 and 1e21, else an exponent without a leading zero.
pub(crate) fn json_float(number: f64) -> Result<String, Issue> {
    if !number.is_finite() {
        return Err(Issue::Failed);
    }
    let magnitude = number.abs();
    if magnitude == 0.0 || (1e-6..1e21).contains(&magnitude) {
        return Ok(format!("{number}"));
    }
    let scientific = format!("{number:e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    Ok(if exponent.starts_with('-') { format!("{mantissa}e{exponent}") } else { format!("{mantissa}e+{exponent}") })
}

/// `json.Marshal` of a finite float32: as [`json_float`], with the shortest digits of the 32-bit value.
pub(crate) fn json_float32(number: f32) -> Result<String, Issue> {
    if !number.is_finite() {
        return Err(Issue::Failed);
    }
    let magnitude = number.abs();
    if magnitude == 0.0 || (1e-6..1e21).contains(&magnitude) {
        return Ok(format!("{number}"));
    }
    let scientific = format!("{number:e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    Ok(if exponent.starts_with('-') { format!("{mantissa}e{exponent}") } else { format!("{mantissa}e+{exponent}") })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_encode_as_go_json() {
        for (number, want) in [(1e21f32, "1e+21"), (2.5f32, "2.5"), (1e-7f32, "1e-7"), (0.1f32, "0.1"), (16_777_216f32, "16777216")] {
            assert_eq!(json_float32(number).unwrap(), want);
        }
        for (number, want) in [(1e21, "1e+21"), (1e20, "100000000000000000000"), (1e-7, "1e-7"), (1.5e-10, "1.5e-10"), (1e-6, "0.000001"), (-0.0, "-0")] {
            assert_eq!(json_float(number).unwrap(), want);
        }
        assert_eq!(go_float(f64::NEG_INFINITY), "-Inf");
    }

    #[test]
    fn csv_quotes_as_go() {
        let record = |fields: &[&str]| String::from_utf8(csv_record(&fields.iter().map(|field| (*field).to_owned()).collect::<Vec<_>>())).unwrap();
        assert_eq!(record(&["a", "b,c", "d\"e", " f", "\\.", "", "x\ny"]), "a,\"b,c\",\"d\"\"e\",\" f\",\"\\.\",,\"x\ny\"\n");
        assert_eq!(csv_text("a\rb").unwrap(), "\\Q\"a\\rb\"");
        assert_eq!(csv_text("\\x").unwrap(), "\\\\x");
        assert!(formula("\u{200B} =1") && formula("\t") && formula("＝") && !formula("a=") && !formula(""));
    }
}
