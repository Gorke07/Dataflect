//! The PostgreSQL native data snapshot (`executeNativeDataSnapshot` and `readNativeDataSnapshot` in
//! `native_data.go`, `native_data_value.go`, `native_data_revision.go`): every row of a keyed table with a digest per
//! cell, a revision per row and a layout revision for the table, for comparing and transferring data.

use std::time::Duration;

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::browse::Object;
use crate::issue::Issue;
use crate::postgres::{self, Failure};
use crate::source::Source;
use crate::values::{Value, binary_preview};

/// The budget of a data snapshot (`operationTimeout`).
pub(crate) const BUDGET: Duration = Duration::from_secs(30);
pub(crate) const MAX_ROWS: usize = 10_000;
pub(crate) const MAX_COLUMNS: usize = 128;
/// The encoded reply limit (`nativeDataOutputLimit`).
pub(crate) const OUTPUT_LIMIT: usize = 32 << 20;
/// The largest value of one cell (`nativeDataMaxCellBytes`).
pub(crate) const MAX_CELL_BYTES: usize = 1 << 20;
/// The value bytes one snapshot may read (`nativeDataRawLimit`).
pub(crate) const RAW_LIMIT: usize = 128 << 20;
const IDENTIFIER_LIMIT: usize = 512;

/// A data snapshot failure (`nativeDataIssue`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataIssue {
    InvalidRequest,
    TargetUnavailable,
    UnsupportedKey,
    UnsupportedType,
    Limit,
    Stale,
    Conflict,
    Cancelled,
    Failed,
}

impl DataIssue {
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::TargetUnavailable => "target_unavailable",
            Self::UnsupportedKey => "unsupported_key",
            Self::UnsupportedType => "unsupported_type",
            Self::Limit => "limit",
            Self::Stale => "stale",
            Self::Conflict => "conflict",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }
}

impl Serialize for DataIssue {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut issue = serializer.serialize_struct("nativeDataIssue", 1)?;
        issue.serialize_field("code", self.code())?;
        issue.end()
    }
}

impl From<Issue> for DataIssue {
    /// The limits stopping the work: the Go driver reports any failure after its context ended as `cancelled`.
    fn from(issue: Issue) -> Self {
        match issue {
            Issue::Timeout | Issue::Cancelled => Self::Cancelled,
            _ => Self::Failed,
        }
    }
}

impl Failure for DataIssue {
    fn interrupted(&self) -> bool {
        *self == Self::Cancelled
    }

    /// The Go driver opens the connection with the transaction and reports any failure there as unavailable.
    fn connect_failed(_: Issue) -> Self {
        Self::TargetUnavailable
    }
}

/// A snapshot (`nativeDataSnapshot`).
#[derive(Debug, Serialize)]
pub struct Snapshot {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) layout_revision: String,
    pub(crate) columns: Vec<DataColumn>,
    pub(crate) rows: Vec<DataRow>,
    pub(crate) deletion_supported: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct DataColumn {
    pub(crate) name: String,
    pub(crate) data_type: String,
    pub(crate) kind: &'static str,
    pub(crate) primary_key: usize,
}

#[derive(Debug, Serialize)]
pub(crate) struct DataRow {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) revision: String,
    pub(crate) key: Vec<String>,
    pub(crate) cells: Vec<Cell>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct Cell {
    pub(crate) digest: String,
    display: Value,
}

/// `nativeDataDigest`.
pub(crate) fn digest(kind: &str, payload: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(b"codeyard-data-v1\0");
    hash.update(kind.as_bytes());
    hash.update([0]);
    hash.update(payload);
    hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `nativeDataDisplay`: up to 192 bytes cut at a character boundary, and cut at a NUL.
fn display(text: &str) -> Value {
    let mut end = text.len().min(192);
    while end < text.len() && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut prefix = &text[..end];
    if let Some(nul) = prefix.find('\0') {
        prefix = &prefix[..nul];
        end = nul;
    }
    if end < text.len() { Value { kind: "truncated", text: format!("{prefix}…") } } else { Value { kind: "text", text: prefix.to_owned() } }
}

/// Go's `strconv.FormatFloat(n, 'g', -1, 64)`: the shortest digits, with an exponent below 1e-4 or from 1e6 on.
pub(crate) fn format_g(number: f64) -> String {
    let scientific = format!("{number:e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    if number == 0.0 || (-4..6).contains(&exponent) {
        return format!("{number}");
    }
    format!("{mantissa}e{}{:02}", if exponent < 0 { '-' } else { '+' }, exponent.abs())
}

/// Go's `strconv.FormatFloat(float64(n), 'g', -1, 32)`: the shortest digits that read back as the same `f32`.
pub(crate) fn format_g32(number: f32) -> String {
    let scientific = format!("{number:e}");
    let (mantissa, exponent) = scientific.split_once('e').unwrap_or((&scientific, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    if number == 0.0 || (-4..6).contains(&exponent) {
        return format!("{number}");
    }
    format!("{mantissa}e{}{:02}", if exponent < 0 { '-' } else { '+' }, exponent.abs())
}

/// The digits and power of ten of a decimal (`jsonlDecimalShape`), as `[-]digits e exponent`.
fn decimal_identity(input: &str) -> Option<String> {
    if input.len() > 150_000 {
        return None;
    }
    let (negative, input) = match input.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, input),
    };
    let (mut input, mut exponent) = (input, 0i64);
    if let Some(index) = input.find(['e', 'E']) {
        exponent = input[index + 1..].parse::<i32>().ok()?.into();
        input = &input[..index];
    }
    let (whole, fraction) = input.split_once('.').unwrap_or((input, ""));
    let joined = format!("{whole}{fraction}");
    let digits = joined.trim_start_matches('0');
    if digits.is_empty() {
        return Some("0e0".into());
    }
    let trimmed = digits.trim_end_matches('0');
    exponent += (digits.len() - trimmed.len()) as i64 - fraction.len() as i64;
    Some(format!("{}{trimmed}e{exponent}", if negative { "-" } else { "" }))
}

/// A JSON number as `encoding/json` accepts one for `json.Number`.
pub(crate) fn json_number(text: &str) -> bool {
    let rest = text.strip_prefix('-').unwrap_or(text);
    let (int, rest) = rest.split_at(rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len()));
    if int.is_empty() || (int.len() > 1 && int.starts_with('0')) {
        return false;
    }
    let rest = match rest.strip_prefix('.') {
        Some(fraction) => {
            let end = fraction.find(|c: char| !c.is_ascii_digit()).unwrap_or(fraction.len());
            if end == 0 {
                return false;
            }
            &fraction[end..]
        }
        None => rest,
    };
    match rest.strip_prefix(['e', 'E']) {
        Some(exponent) => {
            let exponent = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
            !exponent.is_empty() && exponent.bytes().all(|byte| byte.is_ascii_digit())
        }
        None => rest.is_empty(),
    }
}

/// A cell's digest and display, and the value bytes it counts (`nativeDataCellFingerprint`). `raw` is the column in
/// the format [`crate::values::result_format`] asked for.
pub(crate) fn fingerprint(kind: &str, oid: u32, raw: Option<&[u8]>) -> Result<(Cell, usize), DataIssue> {
    let Some(raw) = raw else { return Ok((Cell { digest: digest("null", &[]), display: Value { kind: "null", text: String::new() } }, 0)) };
    let bad = DataIssue::UnsupportedType;
    if kind == "binary" {
        if oid != 17 {
            return Err(bad);
        }
        if raw.len() > MAX_CELL_BYTES {
            return Err(DataIssue::Limit);
        }
        return Ok((Cell { digest: digest(kind, raw), display: binary_preview(raw) }, raw.len()));
    }
    if kind == "float" {
        let number = match raw.len() {
            4 => f64::from(f32::from_be_bytes(raw.try_into().map_err(|_| bad)?)),
            8 => f64::from_be_bytes(raw.try_into().map_err(|_| bad)?),
            _ => return Err(bad),
        };
        if !number.is_finite() {
            return Err(bad);
        }
        let payload = number.to_bits().to_be_bytes();
        return Ok((Cell { digest: digest(kind, &payload), display: Value { kind: "text", text: format_g(number) } }, payload.len()));
    }
    let text = std::str::from_utf8(raw).map_err(|_| bad)?;
    let (text, identity, size) = match kind {
        "integer" => {
            let normal = match text.parse::<i64>() {
                Ok(number) => number.to_string(),
                Err(_) => text.parse::<u64>().map_err(|_| bad)?.to_string(),
            };
            (normal.clone(), normal.clone(), normal.len())
        }
        "decimal" => {
            if text.len() > MAX_CELL_BYTES {
                return Err(DataIssue::Limit);
            }
            if !json_number(text) || text.is_empty() {
                return Err(bad);
            }
            let identity = decimal_identity(text).ok_or(bad)?;
            (text.to_owned(), identity, text.len())
        }
        "boolean" => {
            let value = match raw {
                [1] => "true",
                [0] => "false",
                _ => return Err(bad),
            };
            (value.to_owned(), value.to_owned(), 1)
        }
        "text" | "date" | "time" | "datetime" | "timestamp" | "uuid" | "json" => (text.to_owned(), text.to_owned(), text.len()),
        _ => return Err(bad),
    };
    if size > MAX_CELL_BYTES {
        return Err(DataIssue::Limit);
    }
    Ok((Cell { digest: digest(kind, identity.as_bytes()), display: display(&text) }, size))
}

/// [`fingerprint`] of a value as go-sql-driver's binary protocol hands it over (`nativeDataCellFingerprint`).
pub(crate) fn fingerprint_value(kind: &str, value: &crate::mysql::Value) -> Result<(Cell, usize), DataIssue> {
    use crate::mysql::Value;
    let bad = DataIssue::UnsupportedType;
    match (kind, value) {
        (_, Value::Null) => fingerprint(kind, 0, None),
        ("binary", Value::Bytes(bytes)) => fingerprint(kind, 17, Some(bytes)),
        ("float", Value::Float32(number)) => float_cell(f64::from(*number), format_g32(*number)),
        ("float", Value::Float64(number)) => float_cell(*number, format_g(*number)),
        ("integer", Value::Int(number)) => fingerprint(kind, 0, Some(number.to_string().as_bytes())),
        ("binary" | "float" | "boolean", _) | (_, Value::Int(_) | Value::Float32(_) | Value::Float64(_)) => Err(bad),
        (_, Value::Bytes(bytes)) => fingerprint(kind, 0, Some(bytes)),
    }
}

pub(crate) fn float_cell(number: f64, display: String) -> Result<(Cell, usize), DataIssue> {
    if !number.is_finite() {
        return Err(DataIssue::UnsupportedType);
    }
    let payload = number.to_bits().to_be_bytes();
    Ok((Cell { digest: digest("float", &payload), display: Value { kind: "text", text: display } }, payload.len()))
}

/// `nativeDataKind`, from the type without modifiers; MySQL's BIT is binary.
fn kind_of(comparison_type: &str, mysql: bool) -> &'static str {
    match comparison_type.to_uppercase().as_str() {
        "BIT" if mysql => "binary",
        "TINYINT" | "SMALLINT" | "MEDIUMINT" | "INTEGER" | "INT" | "BIGINT" => "integer",
        "REAL" | "FLOAT" | "DOUBLE" | "DOUBLE PRECISION" => "float",
        "BYTEA" | "BINARY" | "VARBINARY" | "BLOB" | "TINYBLOB" | "MEDIUMBLOB" | "LONGBLOB" => "binary",
        "NUMERIC" | "DECIMAL" => "decimal",
        "BOOLEAN" => "boolean",
        "TEXT" | "VARCHAR" | "CHAR" | "CHARACTER" | "CHARACTER VARYING" | "TINYTEXT" | "MEDIUMTEXT" | "LONGTEXT" | "ENUM" | "SET" => "text",
        "DATE" => "date",
        "TIME" | "TIME WITHOUT TIME ZONE" => "time",
        "DATETIME" | "TIMESTAMP WITHOUT TIME ZONE" => "datetime",
        "TIMESTAMP" | "TIMESTAMP WITH TIME ZONE" => "timestamp",
        "UUID" => "uuid",
        "JSON" | "JSONB" => "json",
        _ => "",
    }
}

pub(crate) fn valid_identifier(name: &str) -> bool {
    !name.is_empty() && name.len() <= IDENTIFIER_LIMIT && !name.contains('\0')
}

pub(crate) fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

pub(crate) fn qualified(object: &Object) -> String {
    if object.schema.is_empty() { quote(&object.name) } else { format!("{}.{}", quote(&object.schema), quote(&object.name)) }
}

/// A catalog column (`column` as `readNativeDataColumns` fills it).
pub(crate) struct CatalogColumn {
    pub(crate) name: String,
    pub(crate) data_type: String,
    pub(crate) comparison_type: String,
    pub(crate) nullable: String,
}

/// `nativeDataColumns`: the snapshot columns and the position of each key column.
pub(crate) fn data_columns(columns: &[CatalogColumn], key: &[String], mysql: bool) -> Result<(Vec<DataColumn>, Vec<usize>), DataIssue> {
    if columns.len() > MAX_COLUMNS {
        return Err(DataIssue::Limit);
    }
    if key.is_empty() || key.len() > columns.len() {
        return Err(DataIssue::UnsupportedKey);
    }
    for (index, name) in key.iter().enumerate() {
        if key[..index].contains(name) {
            return Err(DataIssue::UnsupportedKey);
        }
    }
    let mut positions = vec![None; key.len()];
    let mut result = Vec::with_capacity(columns.len());
    for (index, column) in columns.iter().enumerate() {
        if !valid_identifier(&column.name)
            || column.data_type.is_empty()
            || column.data_type.len() > 4096
            || column.data_type.contains('\0')
            || columns[..index].iter().any(|seen| seen.name == column.name)
        {
            return Err(DataIssue::TargetUnavailable);
        }
        let kind = kind_of(&column.comparison_type, mysql);
        let ordinal = key.iter().position(|name| *name == column.name).map_or(0, |position| position + 1);
        if ordinal != 0 {
            if kind.is_empty() || kind == "float" || kind == "json" || !column.nullable.eq_ignore_ascii_case("no") {
                return Err(DataIssue::UnsupportedKey);
            }
            positions[ordinal - 1] = Some(index);
        }
        if kind.is_empty() {
            return Err(DataIssue::UnsupportedType);
        }
        result.push(DataColumn { name: column.name.clone(), data_type: column.data_type.clone(), kind, primary_key: ordinal });
    }
    let positions = positions.into_iter().collect::<Option<Vec<_>>>().ok_or(DataIssue::UnsupportedKey)?;
    Ok((result, positions))
}

/// `nativeDataSelect`: every column, with long values replaced by NULL and flagged.
pub(crate) fn select(object: &Object, columns: &[DataColumn]) -> String {
    let mut projection = Vec::with_capacity(columns.len() + 1);
    let mut guards = Vec::new();
    for column in columns {
        let name = quote(&column.name);
        let mut expression = name.clone();
        if matches!(column.kind, "date" | "time" | "datetime" | "timestamp" | "uuid" | "json") {
            expression = format!("CAST({name} AS text)");
        }
        if matches!(column.kind, "text" | "binary" | "json") {
            let guard = format!("OCTET_LENGTH({expression})>{MAX_CELL_BYTES}");
            guards.push(format!("COALESCE({guard},FALSE)"));
            expression = format!("CASE WHEN {guard} THEN NULL ELSE {expression} END");
        }
        projection.push(format!("{expression} AS {name}"));
    }
    projection.push(if guards.is_empty() { "FALSE".into() } else { guards.join(" OR ") });
    format!("SELECT {} FROM ONLY {}", projection.join(","), qualified(object))
}

/// `nativeDataRowRevision`: the digest of name and digest pairs in name order.
pub(crate) fn row_revision(columns: &[DataColumn], cells: &[Cell], order: &[usize]) -> String {
    let mut payload = Vec::new();
    for &index in order {
        payload.extend_from_slice(columns[index].name.as_bytes());
        payload.push(0);
        payload.extend_from_slice(cells[index].digest.as_bytes());
    }
    digest("row", &payload)
}

pub(crate) type Client = tokio_postgres::Client;

pub(crate) fn unavailable<E>(_: E) -> DataIssue {
    DataIssue::TargetUnavailable
}

/// The rows of `statement` with text parameters, each column in the format [`crate::values::result_format`] asks
/// for, and the column types.
pub(crate) async fn raw_rows(client: &Client, statement: &str, params: &[&str]) -> Result<(Vec<u32>, Vec<tokio_postgres::Row>), tokio_postgres::Error> {
    let prepared = client.prepare(statement).await?;
    let types: Vec<u32> = prepared.columns().iter().map(|column| column.type_().oid()).collect();
    let formats: Vec<i16> = types.iter().map(|&oid| crate::values::result_format(oid)).collect();
    let stream = client.query_raw_with_result_formats(&prepared, params, &formats).await?;
    let mut stream = std::pin::pin!(stream);
    let mut rows = Vec::new();
    while let Some(row) = std::future::poll_fn(|context| futures_util::Stream::poll_next(stream.as_mut(), context)).await {
        rows.push(row?);
    }
    Ok((types, rows))
}

pub(crate) fn raw(row: &tokio_postgres::Row, index: usize) -> Option<&[u8]> {
    row.try_get::<_, postgres::Raw>(index).ok().and_then(|raw| raw.0)
}

pub(crate) fn text(row: &tokio_postgres::Row, index: usize) -> Option<String> {
    raw(row, index).map(|bytes| String::from_utf8_lossy(bytes).into_owned())
}

/// `postgresNativeDataInventory`.
pub(crate) async fn inventory(client: &Client, object: &Object) -> Result<(Vec<CatalogColumn>, Vec<String>), DataIssue> {
    client.batch_execute(&format!("LOCK TABLE ONLY {} IN ACCESS SHARE MODE", qualified(object))).await.map_err(unavailable)?;
    crate::browse::require_visible(client, object).await.map_err(unavailable)?;
    for setting in ["SET LOCAL search_path TO pg_catalog", "SET LOCAL DateStyle TO 'ISO, YMD'", "SET LOCAL TIME ZONE 'UTC'"] {
        client.batch_execute(setting).await.map_err(unavailable)?;
    }
    let params = [object.schema.as_str(), object.name.as_str()];
    let (_, rows) = raw_rows(
        client,
        "SELECT c.relkind='r' AND NOT pg_catalog.row_security_active(c.oid) AND NOT EXISTS (
		SELECT 1 FROM pg_catalog.pg_inherits h WHERE h.inhparent=c.oid)
		FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
		WHERE n.nspname=$1 AND c.relname=$2",
        &params,
    )
    .await
    .map_err(unavailable)?;
    if rows.first().and_then(|row| raw(row, 0)) != Some(&[1]) {
        return Err(DataIssue::TargetUnavailable);
    }
    let (_, rows) = raw_rows(
        client,
        "SELECT a.attname, pg_catalog.left(pg_catalog.format_type(a.atttypid,a.atttypmod),4097),
		pg_catalog.left(pg_catalog.format_type(a.atttypid,-1),4097),
		CASE WHEN a.attnotnull THEN 'NO' ELSE 'YES' END
		FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid=a.attrelid
		JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
		WHERE n.nspname=$1 AND c.relname=$2 AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum LIMIT 129",
        &params,
    )
    .await
    .map_err(unavailable)?;
    let mut columns = Vec::with_capacity(rows.len());
    for row in &rows {
        let field = |index| text(row, index).ok_or(DataIssue::TargetUnavailable);
        columns.push(CatalogColumn { name: field(0)?, data_type: field(1)?, comparison_type: field(2)?, nullable: field(3)? });
    }
    let (_, rows) = raw_rows(
        client,
        "SELECT a.attname, a.attnotnull
		FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid=i.indrelid
		JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
		CROSS JOIN LATERAL pg_catalog.unnest(i.indkey) WITH ORDINALITY AS k(attnum, position)
		LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid=c.oid AND a.attnum=k.attnum AND NOT a.attisdropped
		WHERE n.nspname=$1 AND c.relname=$2 AND i.indisprimary AND i.indisvalid AND i.indisready
			AND i.indisunique AND k.position<=i.indnkeyatts
		ORDER BY k.position LIMIT 129",
        &params,
    )
    .await
    .map_err(unavailable)?;
    let mut key = Vec::with_capacity(rows.len());
    for row in &rows {
        match (text(row, 0), raw(row, 1)) {
            (Some(name), Some([1])) => key.push(name),
            _ => return Err(DataIssue::UnsupportedKey),
        }
    }
    Ok((columns, key))
}

/// A row as [`walk`] hands it over: its identity (the key digests joined), the row and the server's values.
pub(crate) type Visit<'a> = dyn FnMut(&str, DataRow, &tokio_postgres::Row) -> Result<(), DataIssue> + 'a;

/// `walkNativeDataFingerprints`: run `statement` (prepared as `withNativeDataRows` does) and fingerprint each row,
/// within the row and value limits, with a complete and unique key.
pub(crate) async fn walk(
    client: &Client,
    statement: &str,
    params: &[Option<&str>],
    columns: &[DataColumn],
    primary: &[usize],
    visit: &mut Visit<'_>,
) -> Result<(), DataIssue> {
    let statement = client.prepare(statement).await.map_err(unavailable)?;
    if statement.columns().len() != columns.len() + 1 || statement.columns().iter().zip(columns).any(|(header, column)| header.name() != column.name) {
        return Err(DataIssue::TargetUnavailable);
    }
    let types: Vec<u32> = statement.columns().iter().map(|column| column.type_().oid()).collect();
    let formats: Vec<i16> = types.iter().map(|&oid| crate::values::result_format(oid)).collect();
    let stream = client.query_raw_with_result_formats_nullable(&statement, params, &formats).await.map_err(unavailable)?;
    let mut stream = std::pin::pin!(stream);
    let mut order: Vec<usize> = (0..columns.len()).collect();
    order.sort_by(|&a, &b| columns[a].name.cmp(&columns[b].name));
    let (mut count, mut raw_bytes) = (0, 0);
    let mut seen_keys = std::collections::HashSet::new();
    while let Some(row) = std::future::poll_fn(|context| futures_util::Stream::poll_next(stream.as_mut(), context)).await {
        let row = row.map_err(|_| DataIssue::Failed)?;
        if count == MAX_ROWS {
            return Err(DataIssue::Limit);
        }
        count += 1;
        if raw(&row, columns.len()) != Some(&[0]) {
            return Err(if raw(&row, columns.len()).is_some() { DataIssue::Limit } else { DataIssue::Failed });
        }
        let mut cells = Vec::with_capacity(columns.len());
        for (index, column) in columns.iter().enumerate() {
            let value = raw(&row, index);
            if value.is_none() && column.primary_key != 0 {
                return Err(DataIssue::UnsupportedKey);
            }
            let (cell, size) = fingerprint(column.kind, types[index], value)?;
            raw_bytes += size;
            if raw_bytes > RAW_LIMIT {
                return Err(DataIssue::Limit);
            }
            cells.push(cell);
        }
        let key: Vec<String> = primary.iter().map(|&position| cells[position].digest.clone()).collect();
        let revision = row_revision(columns, &cells, &order);
        let identity = key.concat();
        if !seen_keys.insert(identity.clone()) {
            return Err(DataIssue::UnsupportedKey);
        }
        visit(&identity, DataRow { revision, key, cells }, &row)?;
    }
    Ok(())
}

/// `collectNativeDataRows`: the rows, within the row, value and reply limits.
async fn collect_rows(client: &Client, object: &Object, columns: &[DataColumn], primary: &[usize]) -> Result<Vec<DataRow>, DataIssue> {
    // The reply's size before any row, with room for the layout revision.
    let head = Snapshot { layout_revision: "0".repeat(64), columns: columns.to_vec(), rows: Vec::new(), deletion_supported: false };
    let mut wire_bytes = crate::json::go_encoded_len(&DataReply { native_data_snapshot: &head }) + 1;
    let mut rows = Vec::new();
    let statement = format!("{} LIMIT {}", select(object, columns), MAX_ROWS + 1);
    walk(client, &statement, &[], columns, primary, &mut |_, row, _| {
        wire_bytes += crate::json::go_encoded_len(&row) + usize::from(!rows.is_empty());
        if wire_bytes > OUTPUT_LIMIT {
            return Err(DataIssue::Limit);
        }
        rows.push(row);
        Ok(())
    })
    .await?;
    Ok(rows)
}

/// The connection as the layout revision records it: Go's `source` without credentials (`withoutCredentials`) and
/// marked writable, in Go's field order. `path` never reaches a snapshot.
#[derive(Serialize)]
pub(crate) struct LayoutSource<'a> {
    #[serde(skip_serializing_if = "str::is_empty")]
    ssh_bastion: &'a str,
    /// Only with jump hosts, so a revision without them is Go's.
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    ssh_jumps: &'a [String],
    engine: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    host: &'a str,
    #[serde(skip_serializing_if = "is_zero")]
    port: u16,
    #[serde(skip_serializing_if = "str::is_empty")]
    database: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    user: &'a str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    local_plaintext: bool,
    #[serde(skip_serializing_if = "str::is_empty")]
    mysql_session_time_zone: &'a str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    read_only: bool,
}

impl<'a> LayoutSource<'a> {
    /// `source.withoutCredentials()`, keeping whether the connection is read-only.
    pub(crate) fn of(source: &'a Source, read_only: bool) -> Self {
        Self {
            ssh_bastion: source.ssh_bastion.as_deref().unwrap_or_default(),
            ssh_jumps: &source.ssh_jumps,
            engine: &source.engine,
            host: &source.host,
            port: source.port,
            database: &source.database,
            user: &source.user,
            local_plaintext: source.local_plaintext == Some(true),
            mysql_session_time_zone: source.session_time_zone(),
            read_only,
        }
    }
}

fn is_zero(port: &u16) -> bool {
    *port == 0
}

/// Go's `sql.NullString`, which encodes as its fields.
#[derive(Serialize)]
#[allow(non_snake_case)]
pub(crate) struct NullString {
    pub(crate) String: String,
    pub(crate) Valid: bool,
}

/// `nativeDataLayout`: a digest of the connection, the relation's identity, its catalog shape and the columns.
/// An unreadable shape is `target_unavailable` and an oversized one `limit`, the issues callers keep.
pub(crate) async fn layout(client: &Client, source: &Source, object: &Object, columns: &[DataColumn]) -> Result<String, DataIssue> {
    let (_, rows) = raw_rows(client, LAYOUT, &[&object.schema, &object.name]).await.map_err(unavailable)?;
    let row = rows.first().ok_or(DataIssue::TargetUnavailable)?;
    let definition = text(row, 1).ok_or(DataIssue::TargetUnavailable)?;
    layout_digest(source, object, text(row, 0), &definition, columns)
}

/// The digest of a relation's layout, from its physical identity and catalog shape.
pub(crate) fn layout_digest(source: &Source, object: &Object, physical: Option<String>, definition: &str, columns: &[DataColumn]) -> Result<String, DataIssue> {
    if definition.len() > 1 << 20 {
        return Err(DataIssue::Limit);
    }
    #[derive(Serialize)]
    #[allow(non_snake_case)]
    struct Layout<'a> {
        Source: LayoutSource<'a>,
        Object: &'a Object,
        Physical: NullString,
        Definition: &'a str,
        Columns: &'a [DataColumn],
    }
    let encoded = crate::json::go_encode(&Layout {
        Source: LayoutSource::of(source, false),
        Object: object,
        Physical: NullString { Valid: physical.is_some(), String: physical.unwrap_or_default() },
        Definition: definition,
        Columns: columns,
    })
    .map_err(|_| DataIssue::Failed)?;
    Ok(Sha256::digest(encoded.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect())
}

/// The relation's physical identity and catalog shape (`nativeDataLayout`).
const LAYOUT: &str = r"SELECT c.oid::text,pg_catalog.left(pg_catalog.jsonb_build_array(
			c.relpersistence,c.relrowsecurity,c.relforcerowsecurity,
			(SELECT pg_catalog.jsonb_agg(pg_catalog.jsonb_build_array(a.attnum,a.attname,a.atttypid,
				a.atttypmod,a.attcollation,a.attidentity,a.attgenerated,a.attnotnull,
				pg_catalog.pg_get_expr(d.adbin,d.adrelid)) ORDER BY a.attnum)
				FROM pg_catalog.pg_attribute a LEFT JOIN pg_catalog.pg_attrdef d
					ON d.adrelid=a.attrelid AND d.adnum=a.attnum
				WHERE a.attrelid=c.oid AND a.attnum>0 AND NOT a.attisdropped),
			(SELECT pg_catalog.jsonb_agg(pg_catalog.jsonb_build_array(f.oid,
				pg_catalog.pg_get_constraintdef(f.oid),f.condeferrable,f.condeferred,f.convalidated) ORDER BY f.oid)
				FROM pg_catalog.pg_constraint f WHERE f.conrelid=c.oid OR f.confrelid=c.oid),
			(SELECT pg_catalog.jsonb_agg(pg_catalog.jsonb_build_array(i.indexrelid,
				pg_catalog.pg_get_indexdef(i.indexrelid),i.indisvalid,i.indisready) ORDER BY i.indexrelid)
				FROM pg_catalog.pg_index i WHERE i.indrelid=c.oid),
			(SELECT pg_catalog.jsonb_agg(pg_catalog.jsonb_build_array(t.oid,t.tgenabled,
				pg_catalog.pg_get_triggerdef(t.oid)) ORDER BY t.oid)
				FROM pg_catalog.pg_trigger t WHERE t.tgrelid=c.oid AND NOT t.tgisinternal)
		)::text,1048577)
			FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
			WHERE n.nspname=$1 AND c.relname=$2";

/// Whether deleting rows could change other tables through a cascading or setting foreign key
/// (`postgresHasMutatingDeleteCascades`); an unreadable answer counts as yes.
pub(crate) async fn mutating_delete_cascades(client: &Client, object: &Object) -> bool {
    let answer = raw_rows(
        client,
        "SELECT EXISTS (
		SELECT 1 FROM pg_catalog.pg_constraint f
		JOIN pg_catalog.pg_class c ON c.oid=f.confrelid
		JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
		WHERE n.nspname=$1 AND c.relname=$2 AND f.contype='f' AND f.confdeltype NOT IN ('a','r')
	)",
        &[&object.schema, &object.name],
    )
    .await;
    !matches!(answer, Ok((_, rows)) if rows.first().and_then(|row| raw(row, 0)) == Some(&[0]))
}

#[derive(Serialize)]
pub(crate) struct DataReply<'a> {
    pub(crate) native_data_snapshot: &'a Snapshot,
}

/// `native-data-snapshot` for a table of the connection.
pub async fn data_snapshot(source: &Source, object: &Object) -> Result<Snapshot, DataIssue> {
    if object.kind != "table" || !valid_identifier(&object.schema) || !valid_identifier(&object.name) {
        return Err(DataIssue::InvalidRequest);
    }
    if source.engine == "mysql" {
        return crate::mysql_data::data_snapshot(source, object).await;
    }
    if source.engine == "sqlserver" {
        return crate::sqlserver_data::data_snapshot(source, object).await;
    }
    postgres::with_session(source, BUDGET, async |session| {
        let client = &session.client;
        client.batch_execute("begin isolation level repeatable read read only").await.map_err(unavailable)?;
        let (catalog, key) = inventory(client, object).await?;
        let (columns, primary) = data_columns(&catalog, &key, false)?;
        let rows = collect_rows(client, object, &columns, &primary).await?;
        let mut snapshot = Snapshot { layout_revision: String::new(), columns, rows, deletion_supported: false };
        snapshot.layout_revision = layout(client, source, object, &snapshot.columns).await.unwrap_or_default();
        // Deletions are offered only once the current metadata supports them; the write repeats this under its locks.
        if !snapshot.layout_revision.is_empty() {
            snapshot.deletion_supported = !mutating_delete_cascades(client, object).await;
        } else {
            for row in &mut snapshot.rows {
                row.revision.clear();
            }
        }
        client.batch_execute("rollback").await.map_err(|_| DataIssue::Failed)?;
        Ok(snapshot)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_print_as_go_g() {
        for (number, want) in [
            (1_234_567.5, "1.2345675e+06"),
            (100_000.0, "100000"),
            (1_000_000.0, "1e+06"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (-0.0, "-0"),
            (f64::from(0.1f32), "0.10000000149011612"),
            (1e300, "1e+300"),
        ] {
            assert_eq!(format_g(number), want, "{number}");
        }
    }

    #[test]
    fn decimals_reduce_to_digits_and_exponent() {
        for (text, want) in [("12.50", "125e-1"), ("-0.001", "-1e-3"), ("100", "1e2"), ("0", "0e0"), ("-0.00", "0e0"), ("1e5", "1e5"), ("007.0700", "707e-2")] {
            assert_eq!(decimal_identity(text).unwrap(), want, "{text}");
        }
        for (text, valid) in [("12.5", true), ("-0", true), ("01", false), ("1.", false), ("NaN", false), ("1e+5", true), ("", false)] {
            assert_eq!(json_number(text), valid, "{text}");
        }
    }

    #[test]
    fn displays_cut_as_in_go() {
        assert_eq!(display("abc"), Value { kind: "text", text: "abc".into() });
        assert_eq!(display("a\0b"), Value { kind: "truncated", text: "a…".into() });
        let long = format!("{}é", "x".repeat(191));
        assert_eq!(display(&long), Value { kind: "truncated", text: format!("{}…", "x".repeat(191)) });
    }

    fn cell(kind: &str, oid: u32, raw: Option<&[u8]>) -> Cell {
        fingerprint(kind, oid, raw).unwrap().0
    }

    /// The PostgreSQL cases of `TestNativeDataDigestUsesExactTypedValuesBeyondTheDisplay` in `native_data_test.go`.
    #[test]
    fn go_digests_use_exact_values_beyond_the_display() {
        let head = "é".repeat(97);
        let (a, b) = (cell("text", 25, Some(format!("{head}one").as_bytes())), cell("text", 25, Some(format!("{head}two").as_bytes())));
        assert!(a.digest != b.digest && a.display == b.display && a.display.kind == "truncated" && a.display.text.len() == 195);
        let (blob_a, mut blob_b) = (vec![0u8; 65], vec![0u8; 65]);
        blob_b[64] = 0xFF;
        let (a, b) = (cell("binary", 17, Some(&blob_a)), cell("binary", 17, Some(&blob_b)));
        assert!(a.digest != b.digest && a.display == b.display && a.display.kind == "blob" && a.display.text.len() == 131);
        let exact = cell("decimal", 1700, Some(b"9007199254740993.2500"));
        let same = cell("decimal", 1700, Some(b"9007199254740993.25"));
        assert!(same.digest == exact.digest && same.display != exact.display);
        assert_ne!(cell("decimal", 1700, Some(b"9007199254740993.2501")).digest, exact.digest);
        assert_eq!(cell("integer", 20, Some(b"18446744073709551615")).digest, digest("integer", b"18446744073709551615"));
        let distinct = [
            cell("text", 25, None),
            cell("text", 25, Some(b"")),
            cell("binary", 17, Some(b"")),
            cell("integer", 23, Some(b"0")),
            cell("boolean", 16, Some(&[0])),
        ];
        for (index, left) in distinct.iter().enumerate() {
            for right in &distinct[index + 1..] {
                assert_ne!(left.digest, right.digest);
            }
        }
        let escaped = cell("text", 25, Some(b"a\0b"));
        assert_eq!(escaped.display, Value { kind: "truncated", text: "a…".into() });
        assert_ne!(escaped.digest, cell("text", 25, Some(b"a")).digest);
        assert_eq!(fingerprint("binary", 17, Some(&vec![0; MAX_CELL_BYTES + 1])).unwrap_err(), DataIssue::Limit);
    }

    /// `TestNativeDataRequiresCompleteDeclaredComparableCompositeKey` in `native_data_test.go`, with PostgreSQL types.
    #[test]
    fn go_composite_keys_must_be_complete_and_comparable() {
        let column = |name: &str, kind: &str, nullable: &str| CatalogColumn {
            name: name.into(),
            data_type: kind.into(),
            comparison_type: kind.into(),
            nullable: nullable.into(),
        };
        let columns = || vec![column("id", "integer", "NO"), column("note", "text", "YES"), column("tenant", "integer", "NO")];
        let declared = vec!["tenant".to_owned(), "id".to_owned()];
        let (shape, key) = data_columns(&columns(), &declared, false).unwrap();
        assert_eq!(key, [2, 0]);
        assert_eq!([shape[0].primary_key, shape[1].primary_key, shape[2].primary_key], [2, 0, 1]);
        for unavailable in [vec![], vec!["tenant", "missing"], vec!["tenant", "tenant"], vec!["tenant", "note"]] {
            let unavailable: Vec<String> = unavailable.into_iter().map(String::from).collect();
            assert_eq!(data_columns(&columns(), &unavailable, false).unwrap_err(), DataIssue::UnsupportedKey, "{unavailable:?}");
        }
        for kind in ["double precision", "json", "inet"] {
            let mut modified = columns();
            modified[0] = column("id", kind, "NO");
            assert_eq!(data_columns(&modified, &declared, false).unwrap_err(), DataIssue::UnsupportedKey, "{kind}");
        }
        let mut odd = columns();
        odd[1] = column("note", "inet", "YES");
        assert_eq!(data_columns(&odd, &declared, false).unwrap_err(), DataIssue::UnsupportedType);
        let wide: Vec<CatalogColumn> = (0..=MAX_COLUMNS).map(|index| column(&format!("c{index}"), "integer", "NO")).collect();
        assert_eq!(data_columns(&wide, &declared, false).unwrap_err(), DataIssue::Limit);
    }

    /// Pinned while the Go build still matched it byte for byte in the live tests.
    #[test]
    fn the_review_digest_is_pinned() {
        let source: Source = serde_json::from_value(serde_json::json!({
            "engine": "postgres", "host": "db.example.com", "port": 5433, "database": "app", "user": "reviewer",
            "password": "secret", "read_only": true,
            "ca_certificate_pem": "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n",
        }))
        .unwrap();
        let object: Object = serde_json::from_value(serde_json::json!({"schema": "şema", "name": "tablö", "kind": "table"})).unwrap();
        let columns = [
            DataColumn { name: "id".into(), data_type: "integer".into(), kind: "number", primary_key: 1 },
            DataColumn { name: "isim".into(), data_type: "text".into(), kind: "text", primary_key: 0 },
        ];
        let definition = r#"[["id","integer"],["isim","text"]]"#;
        assert_eq!(
            layout_digest(&source, &object, Some("16385".into()), definition, &columns).unwrap(),
            "025b373493e8c8a19b51470db63bdab5c6e652ca9cb239308028c2b5cff81fd3"
        );
    }
}
