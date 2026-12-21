//! The SQL Server side of `native-import-inspect`, `native-import-preview` and `native-import-apply`: a CSV or JSON
//! Lines document, read by the shared walker in [`crate::import`], inserted row by row into a table that a SQL Server
//! row write could also change.
//!
//! The table must pass the SQL write's proof (an ordinary user table with a primary key and no trigger, foreign key,
//! check constraint, computed column, security predicate or schema-bound dependent). A document field fills only a
//! column whose value is bound exactly: an integer, `bit`, `decimal`/`numeric` or `nvarchar(1..4000)`, never an
//! identity or rowversion column. Every other column must be one an INSERT may leave out. Values are converted
//! without rounding or truncation, or refused.
//!
//! The import is granted as a SQL Server write is: only by an exact rule of a classifying machine policy, read before
//! the driver connects (for an inspection and a preview too), before the first INSERT and before the commit. An apply
//! locks the table in one serializable transaction, proves and digests it again, and commits only when every
//! single-row INSERT added exactly one row.

use std::cell::Cell;

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::browse::Object;
use crate::import::{self, APPLY, INSPECT, ImportIssue, Input, Mapping, Receipt, SAMPLE_LIMIT, Stop, TargetField, Visit, stop};
use crate::import_values::Raw;
use crate::postgres::Grid;
use crate::source::Source;
use crate::sqlserver::quote;
use crate::sqlserver_sql_write::{BIGINT, BIT, Bound, Column, DECIMAL, INT, NUMERIC, NVARCHAR, ROWVERSION, SMALLINT, TINYINT, Table};
use crate::tds::{self, Conn, Param, Value};

/// The digest's version, which keeps a SQL Server review from ever matching a PostgreSQL or MySQL one.
const VERSION: &str = "dataflect-sqlserver-import-v1";

/// A failure of the SQL write's proof, as an import reports it: a table it cannot write, or cannot read now. The
/// budget and SIGTERM drop the work without passing here, so the proof's `Cancelled` is a lock wait that ran out on
/// the catalog, which leaves the target unavailable as the table's own lock does.
fn proof_stop(failure: crate::sql_write::Stop) -> Stop {
    match failure {
        crate::sql_write::Stop::Failed => stop("failed"),
        _ => stop("target_unavailable"),
    }
}

/// A statement the server refused, or a connection that broke, outside the INSERTs: the target cannot be read. The
/// budget and SIGTERM end the work before any such error, as cancelled.
fn tds_stop(_: tds::Error) -> Stop {
    stop("target_unavailable")
}

/// Whether a document field may fill the column: a type bound exactly, a value the server does not generate, and
/// the INSERT permission.
fn insertable(column: &Column) -> bool {
    column.Exact && column.writable && !column.Identity && column.Type != ROWVERSION
}

/// Whether an INSERT must name the column: the server has no value of its own for it.
fn required(column: &Column) -> bool {
    !column.Nullable && !column.Default && !column.Identity && column.Type != ROWVERSION
}

/// The columns the document can fill. A table the session may not insert into, or with a required column no field
/// can fill, cannot take an import.
fn target_fields(table: &Table) -> Result<Vec<TargetField>, ImportIssue> {
    let unavailable = ImportIssue::new("target_unavailable");
    if table.Columns.len() > import::MAX_FIELDS || table.Columns.iter().any(|column| !column.writable) {
        return Err(unavailable);
    }
    let mut fields = Vec::new();
    for column in &table.Columns {
        if insertable(column) {
            fields.push(TargetField { name: column.Name.clone(), data_type: column.sql_type(), required: required(column) });
        } else if required(column) {
            return Err(unavailable);
        }
    }
    if fields.is_empty() {
        return Err(unavailable);
    }
    Ok(fields)
}

/// An integer of the column's type from a JSON number, as the PostgreSQL import reads one: `1.0e1` is 10, `1.5`
/// is not an integer. `tinyint` is unsigned.
fn integer(system_type: i64, number: &str) -> Option<i64> {
    let (bits, unsigned) = match system_type {
        TINYINT => (8, true),
        SMALLINT => (16, false),
        INT => (32, false),
        BIGINT => (64, false),
        _ => return None,
    };
    let shape = crate::import_values::decimal_shape(number).ok()?;
    shape.integer_text(bits, unsigned).ok()?.parse().ok()
}

/// A JSON number as the exact text of `decimal(precision, scale)`: the fraction padded to the scale and never
/// rounded, an exponent written out. A number with more fraction digits or integer digits than the type holds is
/// refused, as the PostgreSQL import's scale check refuses it.
fn decimal(number: &str, precision: i64, scale: i64) -> Option<String> {
    let shape = crate::import_values::decimal_shape(number).ok()?;
    let digits = shape.digits.as_str();
    let length = digits.len() as i64;
    // Significant digits carry no trailing zeros, so `-exponent` is the length of the fraction.
    let (whole, fraction) = if digits == "0" {
        (String::new(), String::new())
    } else {
        if -shape.exponent > scale || length + shape.exponent > precision - scale {
            return None;
        }
        // Both bounds keep every length below 39 digits from here on.
        let point = length + shape.exponent;
        if shape.exponent >= 0 {
            (format!("{digits}{}", "0".repeat(shape.exponent as usize)), String::new())
        } else if point > 0 {
            (digits[..point as usize].to_owned(), digits[point as usize..].to_owned())
        } else {
            (String::new(), format!("{}{digits}", "0".repeat(-point as usize)))
        }
    };
    let mut text = if whole.is_empty() { "0".to_owned() } else { whole };
    if scale > 0 {
        text.push('.');
        text.push_str(&fraction);
        text.extend(std::iter::repeat_n('0', scale as usize - fraction.len()));
    }
    if shape.negative && digits != "0" {
        text.insert(0, '-');
    }
    Some(text)
}

/// A document value as it is sent for the column, or `None` when it does not fit the column exactly. Text goes only
/// to text, numbers only to numbers and Booleans only to `bit`, as the PostgreSQL import binds them.
fn convert(column: &Column, item: &Raw) -> Option<Bound> {
    if *item == Raw::Null {
        return column.Nullable.then_some(Bound::Null);
    }
    match (column.Type, item) {
        (TINYINT | SMALLINT | INT | BIGINT, Raw::Number(number)) => integer(column.Type, number).map(Bound::Int),
        (BIT, Raw::Bool(flag)) => Some(Bound::Bool(*flag)),
        (DECIMAL | NUMERIC, Raw::Number(number)) => decimal(number, column.Precision, column.Scale).map(Bound::Text),
        // The declared length counts UTF-16 code units, two bytes each.
        (NVARCHAR, Raw::Text(text)) => (!text.contains('\0') && text.encode_utf16().count() as i64 * 2 <= column.Length).then(|| Bound::Text(text.clone())),
        _ => None,
    }
}

/// `nativeImportCSVType` for SQL Server: a CSV cell is a number for a numeric column and `true` or `false`, in any
/// case, for `bit`.
fn csv_type(column: &Column, item: Raw) -> Option<Raw> {
    let Raw::Text(text) = item else { return Some(item) };
    match column.Type {
        TINYINT | SMALLINT | INT | BIGINT | DECIMAL | NUMERIC => import::json_number(&text).then_some(Raw::Number(text)),
        BIT => match text.to_lowercase().as_str() {
            "true" => Some(Raw::Bool(true)),
            "false" => Some(Raw::Bool(false)),
            _ => None,
        },
        _ => Some(Raw::Text(text)),
    }
}

/// The review state a walk fills in: for each mapped column, its index in the table and the document field it takes;
/// the preview cells; and for an apply the values to insert.
struct Review<'a> {
    format: &'a str,
    mapping: &'a [Mapping],
    table: &'a Table,
    apply: bool,
    binding: Vec<(usize, usize)>,
    preview: Option<Grid>,
    args: Vec<Vec<Bound>>,
}

impl Visit for Review<'_> {
    /// `resolveNativeImportMapping`: each pair names a field and a column it can fill, each once, and every required
    /// column is filled.
    fn fields(&mut self, names: &[String]) -> Result<(), ImportIssue> {
        let columns = &self.table.Columns;
        let (mut used_source, mut used_target) = (std::collections::HashSet::new(), std::collections::HashSet::new());
        for pair in self.mapping {
            let index = names.iter().position(|name| *name == pair.source);
            let field = columns.iter().position(|column| column.Name == pair.target && insertable(column));
            let (Some(index), Some(field)) = (index, field) else {
                return Err(ImportIssue::at("invalid_mapping", 0, index.map_or(0, |index| index + 1)));
            };
            if !used_source.insert(index) || !used_target.insert(field) {
                return Err(ImportIssue::at("invalid_mapping", 0, index + 1));
            }
            self.binding.push((field, index));
        }
        if (0..columns.len()).any(|field| required(&columns[field]) && !used_target.contains(&field)) {
            return Err(ImportIssue::new("missing_required"));
        }
        if !self.apply {
            let shown: Vec<String> = self.binding.iter().take(SAMPLE_LIMIT).map(|(field, _)| columns[*field].Name.clone()).collect();
            let hidden = self.binding.len() - shown.len();
            self.preview = Some(Grid { columns: shown, rows: Vec::new(), more_rows: false, hidden_columns: hidden });
        }
        Ok(())
    }

    fn row(&mut self, row: usize, values: &[Raw]) -> Result<(), ImportIssue> {
        let mut args = Vec::with_capacity(self.binding.len());
        let mut sample = (!self.apply && row <= SAMPLE_LIMIT).then(Vec::new);
        for (field, index) in &self.binding {
            let column = &self.table.Columns[*field];
            let invalid = ImportIssue::at("invalid_value", row, index + 1);
            let mut item = values[*index].clone();
            if self.format == "csv" {
                item = csv_type(column, item).ok_or(invalid)?;
            }
            args.push(convert(column, &item).ok_or(invalid)?);
            if let Some(sample) = sample.as_mut().filter(|sample| sample.len() < SAMPLE_LIMIT) {
                sample.push(import::sample_cell(&item));
            }
        }
        if let (Some(sample), Some(preview)) = (sample, self.preview.as_mut()) {
            preview.rows.push(sample);
        }
        if self.apply {
            self.args.push(args);
        }
        Ok(())
    }
}

/// The target database as the digest records it: its name and the broker GUID no other database shares.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[allow(non_snake_case)]
struct Database {
    Name: String,
    Broker: String,
    Created: String,
}

fn text(value: &Value) -> Result<String, Stop> {
    crate::sqlserver::nullable_text(value).ok().flatten().ok_or(stop("failed"))
}

async fn read_database(conn: &mut Conn) -> Result<Database, Stop> {
    let (rows, _) = crate::sqlserver_sql_write::query_raw(conn, crate::sqlserver_migration::DATABASE, &[]).await.map_err(tds_stop)?;
    let [name, broker, created, _collation] = rows.first().map(Vec::as_slice).ok_or(stop("failed"))? else { return Err(stop("failed")) };
    Ok(Database { Name: text(name)?, Broker: text(broker)?, Created: text(created)? })
}

/// The review digest: the document and everything the review read about the target, which a preview and an apply
/// read alike. It binds the connection and its trust, the database, and the table's identity and column layout.
fn digest(source: &Source, object: &Object, input: &Input, data: &[u8], database: &Database, table: &Table) -> Result<String, Stop> {
    #[derive(Serialize)]
    #[allow(non_snake_case)]
    struct Metadata<'a> {
        Version: &'static str,
        Target: crate::data::LayoutSource<'a>,
        Trust: [u8; 32],
        Object: &'a Object,
        Format: &'a str,
        Environment: &'a str,
        Mapping: &'a Option<Vec<Mapping>>,
        Database: &'a Database,
        Table: &'a Table,
    }
    let trust: [u8; 32] = Sha256::digest(source.ca_certificate_pem.as_deref().unwrap_or_default().as_bytes()).into();
    let metadata = crate::json::go_encode(&Metadata {
        Version: VERSION,
        Target: crate::data::LayoutSource::of(source, false),
        Trust: trust,
        Object: object,
        Format: &input.format,
        Environment: &input.environment,
        Mapping: &input.mapping,
        Database: database,
        Table: table,
    })
    .map_err(|_| stop("failed"))?;
    let mut hash = Sha256::new();
    hash.update(VERSION.as_bytes());
    hash.update([0]);
    hash.update(data);
    hash.update([0]);
    hash.update(metadata.as_bytes());
    Ok(hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect())
}

fn allowed(source: &Source, input: &Input) -> Result<(), Stop> {
    if crate::policy::sqlserver_row_write(source, &input.environment) { Ok(()) } else { Err(Stop::Denied) }
}

/// The statement every row is inserted with: each value converted to the column's exact type, then the number of
/// rows it added.
fn insert_statement(object: &Object, table: &Table, binding: &[(usize, usize)]) -> String {
    let columns = binding.iter().map(|(field, _)| &table.Columns[*field]);
    let names: Vec<String> = columns.clone().map(|column| quote(&column.Name)).collect();
    let values: Vec<String> = columns.enumerate().map(|(index, column)| format!("CONVERT({},@p{})", column.sql_type(), index + 1)).collect();
    format!(
        "INSERT INTO {}.{} ({}) VALUES ({}); SELECT CONVERT(bigint,@@ROWCOUNT)",
        quote(&object.schema),
        quote(&object.name),
        names.join(","),
        values.join(",")
    )
}

/// The inspection, preview or apply on a verified session.
async fn on_database(
    conn: &mut Conn,
    operation: &str,
    source: &Source,
    object: &Object,
    input: &Input,
    data: &[u8],
    committing: &Cell<bool>,
) -> Result<Receipt, Stop> {
    let apply = operation == APPLY;
    crate::sqlserver_sql_write::query_raw(conn, crate::sqlserver_migration::SESSION, &[]).await.map_err(tds_stop)?;
    if apply {
        conn.begin_serializable().await.map_err(tds_stop)?;
    }
    let table = crate::sqlserver_sql_write::read_table(conn, object, "insert").await.map_err(proof_stop)?;
    let target_fields = target_fields(&table)?;
    if apply {
        // Writers and DDL wait until the commit; the proof read again under the lock must be the one read before.
        // TOP (0) would take no lock.
        let lock = format!("SELECT TOP (1) 1 FROM {}.{} WITH (TABLOCKX,HOLDLOCK)", quote(&object.schema), quote(&object.name));
        crate::sqlserver_sql_write::query_raw(conn, &lock, &[]).await.map_err(|error| {
            // The import has no code of its own for a lock it could not take: like a PostgreSQL or MySQL table that
            // cannot be locked, the target is unavailable for now.
            if crate::sqlserver_migration::lock_error(&error) { stop("target_unavailable") } else { tds_stop(error) }
        })?;
        if crate::sqlserver_sql_write::read_table(conn, object, "insert").await.map_err(proof_stop)? != table {
            return Err(stop("review_changed"));
        }
    }
    if operation == INSPECT {
        let (source_fields, rows) = import::walk(&input.format, data, &mut import::Count)?;
        return Ok(Receipt::reviewed(rows, source_fields, target_fields, None, String::new()));
    }
    let database = read_database(conn).await?;
    let digest = digest(source, object, input, data, &database, &table)?;
    if apply && digest != input.digest {
        return Err(stop("review_changed"));
    }
    let mapping = input.mapping.as_deref().unwrap_or_default();
    let mut review = Review { format: &input.format, mapping, table: &table, apply, binding: Vec::new(), preview: None, args: Vec::new() };
    let (source_fields, rows) = import::walk(&input.format, data, &mut review)?;
    if !apply {
        let mut preview = review.preview.take().expect("a walk with rows resolved the mapping");
        preview.more_rows = rows > preview.rows.len();
        return Ok(Receipt::reviewed(rows, source_fields, target_fields, Some(preview), digest));
    }
    allowed(source, input)?;
    let insert = insert_statement(object, &table, &review.binding);
    let names: Vec<String> = (1..=review.binding.len()).map(|index| format!("p{index}")).collect();
    for (index, args) in review.args.iter().enumerate() {
        let row = index + 1;
        let arguments: Vec<(&str, Param<'_>)> = names.iter().map(String::as_str).zip(args.iter().map(Bound::param)).collect();
        // XACT_ABORT has rolled the transaction back after any refused row, so the import stops at the first one.
        let affected = match crate::sqlserver_sql_write::query_raw(conn, &insert, &arguments).await {
            Ok((rows, 1)) => rows.first().and_then(|row| row.first()).map(crate::sqlserver_sql_write::scan_int).transpose().map_err(|_| stop("failed"))?,
            Ok(_) => return Err(stop("failed")),
            Err(error) if crate::sqlserver_sql_write::permission_denied(&error) => return Err(stop("target_unavailable")),
            // A key, conversion or lock the server refused conflicts with the table.
            Err(tds::Error::Server(_)) => return Err(Stop::Issue(ImportIssue::at("conflict", row, 0))),
            Err(error) => return Err(tds_stop(error)),
        };
        if affected != Some(1) {
            return Err(Stop::Issue(ImportIssue::at("conflict", row, 0)));
        }
    }
    let (committable, _) = crate::sqlserver_sql_write::query_raw(conn, "SELECT CONVERT(bit,CASE WHEN XACT_STATE()=1 AND @@TRANCOUNT=1 THEN 1 ELSE 0 END)", &[])
        .await
        .map_err(tds_stop)?;
    if !committable.first().and_then(|row| row.first()).is_some_and(|value| crate::sqlserver_sql_write::scan_bool(value).unwrap_or(false)) {
        return Err(stop("failed"));
    }
    // The policy is read once more before the commit.
    allowed(source, input)?;
    committing.set(true);
    conn.commit().await.map_err(|_| stop("commit_unconfirmed"))?;
    Ok(Receipt::applied(rows))
}

/// An import into a SQL Server 2022 or later table, after the shared request checks: the policy, then one session.
/// SIGTERM and the budget end the session, which rolls an apply back unless its commit was already sent.
pub(crate) async fn run(operation: &str, source: &Source, object: &Object, input: &Input, data: &[u8]) -> Result<Receipt, Stop> {
    if !crate::sqlserver::valid_direct_source(source)
        || !crate::sqlserver::valid_identifier(&object.schema)
        || !crate::sqlserver::valid_identifier(&object.name)
    {
        return Err(stop("invalid_request"));
    }
    allowed(source, input)?;
    let deadline = std::time::Instant::now() + import::BUDGET;
    let mut limits = crate::postgres::Limits::new(deadline, true);
    let committing = Cell::new(false);
    let mut session = None;
    let result = limits
        .run(async {
            // As the PostgreSQL import does, a connection that cannot be made is an unavailable target.
            session = Some(crate::sqlserver::connect_verified(source).await.map_err(|_| stop("target_unavailable"))?);
            let session = session.as_mut().ok_or(stop("failed"))?;
            let (major, minor) = session.version.split_once('.').unzip();
            if major.and_then(|major| major.parse::<i64>().ok()).is_none_or(|major| major < 16) || minor.is_none() {
                return Err(stop("target_unavailable"));
            }
            on_database(&mut session.conn, operation, source, object, input, data, &committing).await
        })
        .await;
    let result = match result {
        Err(stopped) if stopped == stop("cancelled") && committing.get() => Err(stop("commit_unconfirmed")),
        result => result,
    };
    // A failed apply ends with its session, which rolls the transaction back.
    if let Some(session) = session
        && !matches!(result, Err(Stop::Issue(issue)) if issue == ImportIssue::new("cancelled") || issue.outcome_unknown())
    {
        session.conn.close().await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(system_type: i64) -> Column {
        let (length, precision, scale) = match system_type {
            NVARCHAR => (8, 0, 0),
            DECIMAL | NUMERIC => (9, 6, 2),
            _ => (8, 0, 0),
        };
        Column {
            Name: "c".into(),
            ID: 1,
            Type: system_type,
            Length: length,
            Precision: precision,
            Scale: scale,
            Nullable: false,
            Identity: false,
            Default: false,
            Primary: false,
            Indexed: false,
            Exact: true,
            writable: true,
        }
    }

    fn number(system_type: i64, text: &str) -> Option<Bound> {
        convert(&column(system_type), &Raw::Number(text.into()))
    }

    #[test]
    fn integers_fit_their_type_exactly() {
        assert_eq!(number(TINYINT, "255"), Some(Bound::Int(255)));
        assert_eq!(number(TINYINT, "256"), None);
        assert_eq!(number(TINYINT, "-1"), None);
        assert_eq!(number(SMALLINT, "-32768"), Some(Bound::Int(-32768)));
        assert_eq!(number(SMALLINT, "32768"), None);
        assert_eq!(number(INT, "2147483647"), Some(Bound::Int(i64::from(i32::MAX))));
        assert_eq!(number(INT, "-2147483649"), None);
        assert_eq!(number(BIGINT, "-9223372036854775808"), Some(Bound::Int(i64::MIN)));
        assert_eq!(number(BIGINT, "9223372036854775808"), None);
        // As the PostgreSQL import reads them: an exponent that leaves an integer is one, a fraction is not.
        assert_eq!(number(INT, "1.0e1"), Some(Bound::Int(10)));
        assert_eq!(number(INT, "1.50e1"), Some(Bound::Int(15)));
        assert_eq!(number(INT, "1.55e1"), None);
        assert_eq!(number(INT, "1.5"), None);
        assert_eq!(number(INT, "-0"), Some(Bound::Int(0)));
        assert_eq!(convert(&column(INT), &Raw::Text("1".into())), None);
        assert_eq!(convert(&column(INT), &Raw::Bool(true)), None);
    }

    #[test]
    fn decimals_are_never_rounded() {
        let text = |value: &str| match number(DECIMAL, value) {
            Some(Bound::Text(text)) => Some(text),
            _ => None,
        };
        // decimal(6,2)
        assert_eq!(text("1234.5").as_deref(), Some("1234.50"));
        assert_eq!(text("-0.10").as_deref(), Some("-0.10"));
        assert_eq!(text("-0").as_deref(), Some("0.00"));
        assert_eq!(text("0.000").as_deref(), Some("0.00"));
        assert_eq!(text("007.5").as_deref(), Some("7.50"));
        assert_eq!(text("1.25e2").as_deref(), Some("125.00"));
        assert_eq!(text("125e-2").as_deref(), Some("1.25"));
        assert_eq!(text("5E-2").as_deref(), Some("0.05"));
        assert_eq!(text("9999.99").as_deref(), Some("9999.99"));
        assert_eq!(text("1.005"), None);
        assert_eq!(text("10000"), None);
        assert_eq!(text("1e4"), None);
        assert_eq!(text("1e-3"), None);
        assert_eq!(text("1e-400"), None);
        assert_eq!(text("1e400"), None);
        assert_eq!(decimal("12", 3, 0).as_deref(), Some("12"));
        assert_eq!(decimal("-12345678901234567890123456789012345678", 38, 0).as_deref(), Some("-12345678901234567890123456789012345678"));
        assert_eq!(decimal("0.1", 38, 38).as_deref(), Some(format!("0.1{}", "0".repeat(37))).as_deref());
        assert_eq!(decimal("1", 38, 38), None);
        assert_eq!(number(NUMERIC, "1.5"), Some(Bound::Text("1.50".into())));
        assert_eq!(convert(&column(DECIMAL), &Raw::Text("1.5".into())), None);
    }

    #[test]
    fn text_counts_utf16_units() {
        // nvarchar(4)
        let text = |value: &str| convert(&column(NVARCHAR), &Raw::Text(value.into()));
        assert_eq!(text("abcd"), Some(Bound::Text("abcd".into())));
        assert_eq!(text("abcde"), None);
        assert_eq!(text("çğüş"), Some(Bound::Text("çğüş".into())));
        // An emoji is two UTF-16 units.
        assert_eq!(text("ab😀"), Some(Bound::Text("ab😀".into())));
        assert_eq!(text("abc😀"), None);
        assert_eq!(text(""), Some(Bound::Text(String::new())));
        assert_eq!(text("a\0"), None);
        assert_eq!(convert(&column(NVARCHAR), &Raw::Number("1".into())), None);
        assert_eq!(convert(&column(NVARCHAR), &Raw::Bytes(vec![1])), None);
    }

    #[test]
    fn bits_and_nulls() {
        assert_eq!(convert(&column(BIT), &Raw::Bool(true)), Some(Bound::Bool(true)));
        assert_eq!(convert(&column(BIT), &Raw::Number("1".into())), None);
        assert_eq!(convert(&column(BIT), &Raw::Text("true".into())), None);
        assert_eq!(csv_type(&column(BIT), Raw::Text("TRUE".into())), Some(Raw::Bool(true)));
        assert_eq!(csv_type(&column(BIT), Raw::Text("False".into())), Some(Raw::Bool(false)));
        assert_eq!(csv_type(&column(BIT), Raw::Text("1".into())), None);
        assert_eq!(csv_type(&column(INT), Raw::Text("12".into())), Some(Raw::Number("12".into())));
        assert_eq!(csv_type(&column(INT), Raw::Text(" 12".into())), None);
        assert_eq!(csv_type(&column(DECIMAL), Raw::Text("1.".into())), None);
        assert_eq!(csv_type(&column(NVARCHAR), Raw::Text("12".into())), Some(Raw::Text("12".into())));
        assert_eq!(csv_type(&column(INT), Raw::Null), Some(Raw::Null));
        assert_eq!(convert(&column(INT), &Raw::Null), None);
        assert_eq!(convert(&Column { Nullable: true, ..column(INT) }, &Raw::Null), Some(Bound::Null));
    }

    fn table(columns: Vec<Column>) -> Table {
        let mut table = Table::default();
        table.Columns = columns;
        table
    }

    #[test]
    fn target_fields_leave_out_what_the_server_fills() {
        let identity = Column { Name: "id".into(), Identity: true, ..column(INT) };
        let version = Column { Name: "rv".into(), Type: ROWVERSION, ..column(INT) };
        let dated = Column { Name: "at".into(), Exact: false, Nullable: true, ..column(42) };
        let name = Column { Name: "name".into(), ..column(NVARCHAR) };
        let fields = target_fields(&table(vec![identity.clone(), version.clone(), dated.clone(), name.clone()])).unwrap();
        let shown: Vec<(&str, &str, bool)> = fields.iter().map(|field| (field.name.as_str(), field.data_type.as_str(), field.required)).collect();
        assert_eq!(shown, [("name", "nvarchar(4)", true)]);
        // A required column no field can fill, or a table the session may not insert into.
        let required_date = Column { Nullable: false, ..dated };
        assert!(target_fields(&table(vec![name.clone(), required_date])).is_err());
        assert!(target_fields(&table(vec![Column { writable: false, ..name.clone() }])).is_err());
        assert!(target_fields(&table(vec![identity, version])).is_err());
        let statement = insert_statement(
            &Object { schema: "dbo".into(), name: "t]x".into(), kind: "table".into() },
            &table(vec![name, column(DECIMAL)]),
            &[(1, 0), (0, 1)],
        );
        assert_eq!(
            statement,
            "INSERT INTO [dbo].[t]]x] ([c],[name]) VALUES (CONVERT(decimal(6,2),@p1),CONVERT(nvarchar(4),@p2)); SELECT CONVERT(bigint,@@ROWCOUNT)"
        );
    }
}
