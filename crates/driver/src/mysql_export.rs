//! `native-export-csv` and `native-export-jsonl` for MySQL and MariaDB (`nativeExportRows`, `streamCSV`,
//! `streamJSONLWithOptions`, `mysql_transfer_time.go`). The frames are those of [`crate::export`].
//!
//! Values reach the file as go-sql-driver hands them to database/sql without `parseTime`: integers and floats as
//! numbers and everything else as the server's bytes, by the binary protocol for a query (always prepared) and a
//! filtered relation, and by the text protocol for an unfiltered relation. TIMESTAMP values are moved from the
//! session's fixed time zone to UTC; without a fixed zone such a value ends the export with [`Exit::TimeZone`].

use crate::export::{self, Exit, Format, Frames, Rows};
use crate::issue::Issue;
use crate::mysql::{self, AnyRows, Column, Conn, Value};
use crate::source::Source;

/// The types whose bytes a CSV refuses (`encodeCSVCell`).
const CSV_BINARY: &[&str] = &["BYTEA", "BINARY", "VARBINARY", "BLOB", "MEDIUMBLOB", "LONGBLOB", "TINYBLOB", "BIT"];
/// The types JSON Lines writes as base64 (`jsonlBinaryType`).
const JSONL_BINARY: &[&str] = &["BYTEA", "BINARY", "VARBINARY", "BLOB", "MEDIUMBLOB", "LONGBLOB", "TINYBLOB", "BIT", "GEOMETRY", "VECTOR"];

/// `jsonlExactNumber`: the types whose text is an exact number.
fn exact_number(type_name: &str) -> bool {
    matches!(type_name, "NUMERIC" | "DECIMAL" | "UNSIGNED BIGINT")
}

/// `mysqlFixedTransferZone`: the offset in seconds east of UTC of a session time zone that names a fixed offset.
/// A named zone such as `SYSTEM`, or GMT that may observe daylight saving time, has none.
fn fixed_zone(zone: &str) -> Option<i64> {
    if matches!(zone, "UTC" | "GMT" | "Etc/UTC" | "Etc/GMT") {
        return Some(0);
    }
    let bytes = zone.as_bytes();
    let digit = |index: usize| bytes.get(index).filter(|byte| byte.is_ascii_digit()).map(|byte| i64::from(byte - b'0'));
    if bytes.len() != 6 || bytes[3] != b':' {
        return None;
    }
    let sign = match bytes[0] {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let hours = digit(1)? * 10 + digit(2)?;
    let minutes = digit(4)? * 10 + digit(5)?;
    // Go reads the offset and must print it back the same: `-00:00` prints as `+00:00`, `:60` as the next hour.
    if hours > 24 || minutes > 59 || sign < 0 && hours == 0 && minutes == 0 {
        return None;
    }
    let offset = sign * (hours * 3600 + minutes * 60);
    (offset.abs() <= 14 * 3600).then_some(offset)
}

/// Days from 1970-01-01 to a proleptic Gregorian date (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let day_of_year = (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// `mysqlExportTime.timestamp`: a `YYYY-MM-DD HH:MM:SS[.fraction]` in the zone `offset` seconds east of UTC, as
/// RFC 3339 in UTC; `None` for text Go would not parse or a year 0.
fn utc_timestamp(bytes: &[u8], offset: i64) -> Option<String> {
    let text = std::str::from_utf8(bytes).ok()?;
    let field = |range: std::ops::Range<usize>| -> Option<i64> {
        let part = text.get(range)?;
        part.bytes().all(|byte| byte.is_ascii_digit()).then(|| part.parse().ok())?
    };
    let separators = [(4, b'-'), (7, b'-'), (10, b' '), (13, b':'), (16, b':')];
    if text.len() < 19 || separators.iter().any(|&(index, separator)| text.as_bytes()[index] != separator) {
        return None;
    }
    let (year, month, day) = (field(0..4)?, field(5..7)?, field(8..10)?);
    let (hour, minute, second) = (field(11..13)?, field(14..16)?, field(17..19)?);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        2 if leap => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return None,
    };
    if year == 0 || !(1..=days_in_month).contains(&day) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let mut micros = 0;
    let rest = &text[19..];
    if !rest.is_empty() {
        let digits = rest.strip_prefix(['.', ','])?;
        if digits.is_empty() || digits.len() > 9 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        micros = format!("{digits:0<6}")[..6].parse().ok()?;
    }
    let local = days_from_civil(year, month, day) * 86_400 + hour * 3600 + minute * 60 + second;
    let since_2000 = local - offset - 946_684_800;
    Some(crate::values::rfc3339(since_2000.checked_mul(1_000_000)?.checked_add(micros)?, 0))
}

/// A value after `exportStreamOptions.value`: a converted TIMESTAMP is text.
enum Cell<'a> {
    Value(&'a Value),
    Text(String),
}

/// `exportStreamOptions.value` for MySQL: a TIMESTAMP moves to UTC, any other value stays.
fn converted<'a>(value: &'a Value, type_name: &str, zone: Option<i64>, refused: &mut bool) -> Result<Cell<'a>, Issue> {
    if type_name != "TIMESTAMP" || *value == Value::Null {
        return Ok(Cell::Value(value));
    }
    let Some(offset) = zone else {
        *refused = true;
        return Err(Issue::Failed);
    };
    match value {
        Value::Bytes(bytes) => utc_timestamp(bytes, offset).map(Cell::Text).ok_or(Issue::Failed),
        _ => Err(Issue::Failed),
    }
}

/// `encodeCSVCell` and `protectExportCSVCell` of one value.
fn csv_cell(value: &Value, type_name: &str, zone: Option<i64>, refused: &mut bool) -> Result<String, Issue> {
    let encoded = match converted(value, type_name, zone, refused)? {
        Cell::Text(text) => export::csv_text(&text)?,
        Cell::Value(Value::Null) => return Ok("\\N".to_owned()),
        Cell::Value(Value::Int(number)) => export::csv_text(&number.to_string())?,
        Cell::Value(Value::Float32(number)) => export::csv_text(&crate::data::format_g32(*number))?,
        Cell::Value(Value::Float64(number)) => export::csv_text(&export::go_float(*number))?,
        Cell::Value(Value::Bytes(bytes)) => {
            if CSV_BINARY.contains(&type_name) {
                return Err(Issue::Failed);
            }
            export::csv_text(std::str::from_utf8(bytes).map_err(|_| Issue::Failed)?)?
        }
    };
    // The protection looks at the value as the server sent it: only bytes, never a number.
    if let Value::Bytes(bytes) = value {
        let text = String::from_utf8_lossy(bytes);
        if export::formula(&text) && !(exact_number(type_name) && crate::data::json_number(&text)) {
            return export::csv_text(&format!("'{text}"));
        }
    }
    Ok(encoded)
}

/// `writeJSONLValue` of one value.
fn json_value(line: &mut String, value: &Value, type_name: &str, zone: Option<i64>, refused: &mut bool) -> Result<(), Issue> {
    let text = match converted(value, type_name, zone, refused)? {
        Cell::Text(text) => text,
        Cell::Value(Value::Null) => {
            line.push_str("null");
            return Ok(());
        }
        Cell::Value(Value::Int(number)) => {
            line.push_str(&number.to_string());
            return Ok(());
        }
        Cell::Value(Value::Float32(number)) => {
            line.push_str(&export::json_float32(*number)?);
            return Ok(());
        }
        Cell::Value(Value::Float64(number)) => {
            line.push_str(&export::json_float(*number)?);
            return Ok(());
        }
        Cell::Value(Value::Bytes(bytes)) => {
            if JSONL_BINARY.contains(&type_name) {
                use base64::Engine;
                line.push_str("{\"$binary\":\"");
                line.push_str(&base64::engine::general_purpose::STANDARD.encode(bytes));
                line.push_str("\"}");
                return Ok(());
            }
            std::str::from_utf8(bytes).map_err(|_| Issue::Failed)?.to_owned()
        }
    };
    if exact_number(type_name) {
        if !crate::data::json_number(&text) {
            return Err(Issue::Failed);
        }
        line.push_str(&text);
    } else {
        line.push_str(&crate::json::go_encode(&text).map_err(|_| Issue::Failed)?);
    }
    Ok(())
}

/// Write each row of `rows` in `format`; the row count. The rows are closed on success; after a failure the
/// connection is not reused.
async fn stream(mut rows: AnyRows<'_>, format: Format, zone: Option<i64>, refused: &mut bool, frames: &mut Frames) -> Result<u32, Issue> {
    let columns: Vec<Column> = rows.columns().to_vec();
    if columns.is_empty() || columns.len() > export::MAX_FIELDS {
        return Err(Issue::Failed);
    }
    let types: Vec<&str> = columns.iter().map(Column::database_type_name).collect();
    let keys = match format {
        Format::Csv => {
            let mut header = Vec::with_capacity(columns.len());
            for column in &columns {
                if column.name.contains('\0') {
                    return Err(Issue::Failed);
                }
                header.push(if export::formula(&column.name) { format!("'{}", column.name) } else { column.name.clone() });
            }
            frames.push(&export::csv_record(&header))?;
            Vec::new()
        }
        Format::Jsonl => {
            let mut keys = Vec::with_capacity(columns.len());
            for (index, column) in columns.iter().enumerate() {
                if columns[..index].iter().any(|earlier| earlier.name == column.name) {
                    return Err(Issue::Failed);
                }
                keys.push(format!("{}:", crate::json::go_encode(&column.name).map_err(|_| Issue::Failed)?));
            }
            keys
        }
    };
    let mut count = 0;
    let mut cells = Vec::with_capacity(columns.len());
    while let Some(values) = rows.next().await? {
        if count == export::MAX_ROWS {
            return Err(Issue::Failed);
        }
        match format {
            Format::Csv => {
                cells.clear();
                for (value, type_name) in values.iter().zip(&types) {
                    cells.push(csv_cell(value, type_name, zone, refused)?);
                }
                frames.push(&export::csv_record(&cells))?;
            }
            Format::Jsonl => {
                let mut line = String::from("{");
                for (index, (value, type_name)) in values.iter().zip(&types).enumerate() {
                    if index > 0 {
                        line.push(',');
                    }
                    line.push_str(&keys[index]);
                    json_value(&mut line, value, type_name, zone, refused)?;
                }
                line.push_str("}\n");
                frames.push(line.as_bytes())?;
            }
        }
        count += 1;
        frames.flush(false).await?;
    }
    rows.close().await?;
    Ok(count)
}

/// Run a prepared statement and stream its rows, then close the statement.
async fn stream_prepared(
    conn: &mut Conn,
    sql: &str,
    arguments: &[crate::parameters::Typed],
    format: Format,
    zone: Option<i64>,
    refused: &mut bool,
    frames: &mut Frames,
) -> Result<u32, Issue> {
    let mut statement = conn.prepare(sql).await?;
    let count = {
        let rows = conn.execute(&mut statement, arguments).await?;
        stream(AnyRows::Binary(rows), format, zone, refused, frames).await?
    };
    conn.close_statement(statement).await?;
    Ok(count)
}

/// The export of a MySQL or MariaDB query or relation.
pub(crate) async fn run(source: &Source, format: Format, rows: Rows<'_>) -> Result<(), Exit> {
    let settings = match &rows {
        Rows::Query { sql, .. } => {
            if !export::sql_size_valid(sql) {
                return Err(Exit::Failure);
            }
            None
        }
        Rows::Relation { object, browse } => {
            if !matches!(object.kind.as_str(), "table" | "view") || !crate::browse::valid_column(&object.schema) || !crate::browse::valid_column(&object.name) {
                return Err(Exit::Failure);
            }
            let settings = crate::browse::settings(*browse)?;
            if settings.page != 0 {
                return Err(Exit::Failure);
            }
            Some(settings)
        }
    };
    mysql::settings(source)?;
    let mut frames = Frames::default();
    let mut refused = false;
    let deadline = std::time::Instant::now() + export::BUDGET;
    let result = mysql::run_conn(source, export::BUDGET, deadline, true, async |conn: &mut Conn| -> Result<u32, Issue> {
        conn.exec("START TRANSACTION READ ONLY").await?;
        let (session, _) = mysql::catalog_rows(conn, "SELECT @@session.sql_mode, @@session.time_zone", &[], 1).await?;
        let [Some(mode), Some(zone)] = session.first().map(Vec::as_slice).unwrap_or_default() else { return Err(Issue::Failed) };
        let zone = fixed_zone(zone);
        let count = match &rows {
            Rows::Query { sql, parameters } => {
                let dialect = crate::sql_check::Dialect::mysql(mode);
                let mut checked = (*sql).to_owned();
                let mut arguments = Vec::new();
                let mut required = Vec::new();
                if parameters.is_some() || sql.contains("{{") {
                    let sites = if sql.contains("{{") { crate::parameters::sites_in(sql, dialect).map_err(|_| Issue::Failed)? } else { Vec::new() };
                    required = crate::parameters::bind(sql, &sites, *parameters).map_err(|()| Issue::Failed)?.required;
                    checked = crate::parameters::rewrite_marks(sql, &sites);
                    if let Some(values) = parameters {
                        arguments = sites
                            .iter()
                            .map(|site| values.get(&site.name).ok_or(()).and_then(crate::parameters::typed))
                            .collect::<Result<_, ()>>()
                            .map_err(|()| Issue::Failed)?;
                    }
                }
                if !required.is_empty() && parameters.is_none() || !crate::sql_check::bound_allowed_in(&checked, dialect) {
                    return Err(Issue::Failed);
                }
                stream_prepared(conn, &checked, &arguments, format, zone, &mut refused, &mut frames).await?
            }
            Rows::Relation { object, .. } => {
                let settings = settings.as_ref().ok_or(Issue::Failed)?;
                mysql::require_visible(conn, object).await?;
                // `inspectExportProjection`: the projection takes the relation's lock, then the identity is checked again.
                let projection = conn.query(&format!("SELECT * FROM {} LIMIT 0", crate::mysql_catalog::qualified(object))).await?;
                let fields = projection.columns.len();
                projection.close().await?;
                mysql::require_visible(conn, object).await?;
                if fields == 0 || fields > export::MAX_FIELDS {
                    return Err(Issue::Failed);
                }
                let columns = mysql::relation_columns(conn, object).await?;
                let (sql, params) = mysql::data_query(object, &columns, settings)?;
                let sql = format!("{sql} LIMIT {}", export::MAX_ROWS + 1);
                if params.is_empty() {
                    let rows = conn.query(&sql).await?;
                    stream(AnyRows::Text(rows), format, zone, &mut refused, &mut frames).await?
                } else {
                    let arguments: Vec<crate::parameters::Typed> = params.into_iter().map(crate::parameters::Typed::Text).collect();
                    stream_prepared(conn, &sql, &arguments, format, zone, &mut refused, &mut frames).await?
                }
            }
        };
        frames.flush(true).await?;
        // The Go driver rolls back before it writes the trailer, and a failed rollback fails the export.
        conn.exec("ROLLBACK").await?;
        Ok(count)
    })
    .await;
    match result {
        Ok(count) => Ok(frames.finish(count).await?),
        Err(_) if refused => Err(Exit::TimeZone),
        Err(_) => Err(Exit::Failure),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_zones_are_go_offsets() {
        for (zone, want) in [
            ("UTC", Some(0)),
            ("Etc/GMT", Some(0)),
            ("+00:00", Some(0)),
            ("-00:00", None),
            ("+05:30", Some(19_800)),
            ("-14:00", Some(-50_400)),
            ("+14:01", None),
            ("+13:60", None),
            ("SYSTEM", None),
            ("+5:30", None),
            ("Europe/Istanbul", None),
        ] {
            assert_eq!(fixed_zone(zone), want, "{zone}");
        }
    }

    #[test]
    fn timestamps_move_to_utc() {
        assert_eq!(utc_timestamp(b"2024-01-02 03:04:05", 0).as_deref(), Some("2024-01-02T03:04:05Z"));
        assert_eq!(utc_timestamp(b"2024-01-02 03:04:05.120000", 3 * 3600).as_deref(), Some("2024-01-02T00:04:05.12Z"));
        assert_eq!(utc_timestamp(b"2024-03-01 00:30:00", 3600).as_deref(), Some("2024-02-29T23:30:00Z"));
        for invalid in ["0000-00-00 00:00:00", "2023-02-29 00:00:00", "2024-01-02 24:00:00", "2024-01-02 03:04:05x", "2024-01-02"] {
            assert_eq!(utc_timestamp(invalid.as_bytes(), 0), None, "{invalid}");
        }
    }
}
