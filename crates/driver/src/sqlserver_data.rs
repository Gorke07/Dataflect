//! `native-data-snapshot` for SQL Server 2022 and later: every row of an ordinary table with a primary key, with the
//! same receipt as PostgreSQL and MySQL (a digest per cell, a revision per row and a layout revision), so the app
//! compares two SQL Server tables exactly as it compares two PostgreSQL or two MySQL tables.
//!
//! Consistency: the read takes a shared table lock (`TABLOCK,HOLDLOCK`) in a transaction before it reads the catalog,
//! so the rows, the columns and the layout describe one state and DDL waits until the snapshot ends. SNAPSHOT
//! isolation would not block writers, but it is opt-in per database and does not version metadata, so it cannot be
//! relied on. The lock makes writers wait for one bounded read (at most 10,001 rows, 32 MiB and the 30-second budget);
//! a lock that is not granted within `LOCK_TIMEOUT` makes the table unavailable instead of waiting.
//!
//! Canonical values: every cell is digested as its exact stored value in the PostgreSQL encoding of its kind.
//! - integers as decimal text, `bit` as a boolean, `decimal`/`numeric`/`money`/`smallmoney` as their digits and power
//!   of ten (so `12.50` and `12.5000` are equal), `float`/`real` as the bits of the `f64` (keys may not be floats);
//! - `nvarchar`/`nchar` as their UTF-16 code units, decoded strictly: an unpaired surrogate is `unsupported_type`,
//!   never replaced;
//! - `varchar`/`char` as the Unicode text of their bytes in the column's code page, but only when that text converts
//!   back to the very same bytes; otherwise two stored values could share a digest, so the table is
//!   `unsupported_type`. Equal text in two databases with different code pages is equal;
//! - `binary`/`varbinary`/`rowversion` as their bytes, `uniqueidentifier` as lowercase hyphenated text;
//! - `date`, `time`, `datetime2`/`datetime`/`smalldatetime` and `datetimeoffset` as ISO text without trailing
//!   fractional zeros (so the declared scale does not matter); a `datetimeoffset` keeps its offset, which is stored.
//!
//! The deprecated LOB types (`text`, `ntext`, `image`), `xml`, `sql_variant`, CLR types and anything newer are
//! `unsupported_type`, as PostgreSQL and MySQL refuse types they cannot digest exactly. A column the login cannot
//! read in full (no SELECT permission, masked, hidden, or of a type it cannot see) makes the table
//! `target_unavailable`. A `rowversion` is digested as its bytes: it is a per-database counter, so it differs between
//! any two databases and marks every row of such a table as changed.
//!
//! Keys are digested like any cell, so text keys compare byte for byte: under a case- or accent-insensitive
//! collation `'a'` and `'A'`, or `'a'` and `'a '`, are the same key to SQL Server but different rows to the
//! comparison. Rows are returned in the order of their key digests, the order in which the app pairs them; the
//! server's collation order never matters.

use serde::Serialize;

use crate::browse::Object;
use crate::data::{self, Cell, DataColumn, DataIssue, DataReply, DataRow, MAX_CELL_BYTES, MAX_COLUMNS, MAX_ROWS, Snapshot};
use crate::issue::Issue;
use crate::source::Source;
use crate::sqlserver::{self, EXACT_OBJECT, LOCAL_TABLE_JOIN, ORDINARY_TABLE, USER_RELATIONS, quote};
use crate::tds::{self, Conn, Param, Token, Value};

/// The session of a snapshot: errors end the transaction, a lock is waited for at most four seconds, and long
/// values are returned in full (the length guards below keep them bounded).
const SESSION: &str = "SET XACT_ABORT ON; SET LOCK_TIMEOUT 4000; SET TEXTSIZE 2147483647; SET TRANSACTION ISOLATION LEVEL READ COMMITTED; BEGIN TRANSACTION";

/// How a column is read and digested, by system type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Read {
    Integer,
    Bit,
    Decimal,
    Float,
    Real,
    Date,
    Time,
    Datetime,
    Offset,
    Uuid,
    Binary,
    Unicode,
    CodePage,
}

impl Read {
    /// The read of a system type id, or `None` for a type whose stored value cannot be digested exactly.
    pub(crate) fn of(system_type: i64) -> Option<Self> {
        Some(match system_type {
            // tinyint, smallint, int, bigint
            48 | 52 | 56 | 127 => Self::Integer,
            104 => Self::Bit,
            // decimal, numeric, money, smallmoney: exact decimal text from the wire.
            106 | 108 | 60 | 122 => Self::Decimal,
            62 => Self::Float,
            59 => Self::Real,
            40 => Self::Date,
            41 => Self::Time,
            // datetime2, smalldatetime, datetime
            42 | 58 | 61 => Self::Datetime,
            43 => Self::Offset,
            36 => Self::Uuid,
            // varbinary, binary, rowversion
            165 | 173 | 189 => Self::Binary,
            // nvarchar, nchar
            231 | 239 => Self::Unicode,
            // varchar, char
            167 | 175 => Self::CodePage,
            _ => return None,
        })
    }

    /// The comparison kind, as the app knows it.
    pub(crate) fn kind(self) -> &'static str {
        match self {
            Self::Integer => "integer",
            Self::Bit => "boolean",
            Self::Decimal => "decimal",
            Self::Float | Self::Real => "float",
            Self::Date => "date",
            Self::Time => "time",
            Self::Datetime => "datetime",
            Self::Offset => "timestamp",
            Self::Uuid => "uuid",
            Self::Binary => "binary",
            Self::Unicode | Self::CodePage => "text",
        }
    }
}

/// A table's identity: its object id and creation time, and the time of its last DDL.
pub(crate) struct Table {
    id: i64,
    created: String,
    modified: String,
}

/// One column as the catalog describes it; the layout revision digests all of it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[allow(non_snake_case)]
pub(crate) struct Column {
    pub(crate) Name: String,
    ID: i64,
    pub(crate) SystemType: i64,
    pub(crate) UserType: i64,
    pub(crate) DataType: String,
    pub(crate) Length: i64,
    pub(crate) Precision: i64,
    pub(crate) Scale: i64,
    Nullable: bool,
    pub(crate) Collation: Option<String>,
    pub(crate) Identity: bool,
    pub(crate) Computed: bool,
    /// The position in the primary key from 1, or 0.
    pub(crate) Key: usize,
    /// Whether the login reads the column's stored values in full.
    #[serde(skip)]
    readable: bool,
    /// Whether the column holds plain values: not encrypted, not a column set and not a graph column.
    #[serde(skip)]
    plain: bool,
}

#[cfg(test)]
impl Column {
    /// A readable, plain column of a built-in type for tests elsewhere in the crate.
    pub(crate) fn for_test(name: &str, system_type: i64, data_type: &str, key: usize) -> Self {
        let collated = matches!(system_type, 167 | 175 | 231 | 239);
        Self {
            Name: name.into(),
            ID: 1,
            SystemType: system_type,
            UserType: system_type,
            DataType: data_type.into(),
            Length: 4,
            Precision: 10,
            Scale: 0,
            Nullable: key == 0,
            Collation: collated.then(|| "Turkish_CI_AS".into()),
            Identity: false,
            Computed: false,
            Key: key,
            readable: true,
            plain: true,
        }
    }
}

/// A failure while setting up or reading the catalog, as the PostgreSQL snapshot reports one.
pub(crate) fn unavailable<E>(_: E) -> DataIssue {
    DataIssue::TargetUnavailable
}

fn text(value: &Value) -> Result<String, DataIssue> {
    sqlserver::nullable_text(value).ok().flatten().ok_or(DataIssue::TargetUnavailable)
}

fn number(value: &Value) -> Result<i64, DataIssue> {
    sqlserver::int(value).map_err(unavailable)
}

fn flag(value: &Value) -> Result<bool, DataIssue> {
    sqlserver::flag(value).map_err(unavailable)
}

/// Runs a batch and reads its reply to the end.
pub(crate) async fn exec(conn: &mut Conn, sql: &str) -> Result<(), tds::Error> {
    conn.batch(sql).await?;
    while conn.next().await?.is_some() {}
    Ok(())
}

/// The ordinary, readable table the request names.
pub(crate) async fn read_table(conn: &mut Conn, object: &Object) -> Result<Table, DataIssue> {
    let sql = format!(
        "SELECT o.object_id,CONVERT(varchar(33),o.create_date,126),CONVERT(varchar(33),o.modify_date,126)
	{LOCAL_TABLE_JOIN}{USER_RELATIONS}{EXACT_OBJECT}{ORDINARY_TABLE} AND o.is_node=0 AND o.is_edge=0"
    );
    let arguments = [("schema", Param::Text(&object.schema)), ("name", Param::Text(&object.name)), ("kind", Param::Text("U"))];
    let (found, more) = sqlserver::rows(conn, &sql, &arguments, 1).await.map_err(unavailable)?;
    let [id, created, modified] = found.first().map(Vec::as_slice).ok_or(DataIssue::TargetUnavailable)? else { return Err(DataIssue::TargetUnavailable) };
    let table = Table { id: number(id)?, created: text(created)?, modified: text(modified)? };
    if more || table.id <= 0 {
        return Err(DataIssue::TargetUnavailable);
    }
    Ok(table)
}

/// Every column of the table in order, one more than the limit at most. A column whose type the login cannot see
/// is still listed, as unreadable, so it is never left out of the snapshot. A masked column is unreadable even with
/// UNMASK, which SQL Server 2022 can also grant or deny per column.
fn columns_sql() -> String {
    format!(
        "SELECT TOP ({}) c.name,c.column_id,c.system_type_id,c.user_type_id,ISNULL(TYPE_NAME(c.user_type_id),N''),
	CAST(ISNULL(t.is_user_defined,0) AS bit),ISNULL(SCHEMA_NAME(t.schema_id),N''),
	TYPE_NAME(c.system_type_id),c.max_length,c.precision,c.scale,c.is_nullable,c.collation_name,c.is_identity,c.is_computed,
	CAST(CASE WHEN c.is_hidden=0 AND c.is_masked=0 AND t.user_type_id IS NOT NULL AND {} THEN 1 ELSE 0 END AS bit),
	CAST(CASE WHEN c.encryption_type IS NULL AND c.is_column_set=0 AND c.graph_type IS NULL THEN 1 ELSE 0 END AS bit),
	CONVERT(int,ISNULL((SELECT k.key_ordinal FROM sys.indexes AS i JOIN sys.index_columns AS k ON k.object_id=i.object_id AND k.index_id=i.index_id
	 WHERE i.object_id=o.object_id AND i.is_primary_key=1 AND i.is_disabled=0 AND i.is_hypothetical=0 AND k.column_id=c.column_id AND k.key_ordinal>0),0))
	FROM sys.objects AS o JOIN sys.schemas AS s ON s.schema_id=o.schema_id JOIN sys.columns AS c ON c.object_id=o.object_id
	LEFT JOIN sys.types AS t ON t.user_type_id=c.user_type_id
	WHERE o.object_id=@object_id ORDER BY c.column_id",
        MAX_COLUMNS + 1,
        sqlserver::SELECT_PERMISSION
    )
}

pub(crate) async fn read_columns(conn: &mut Conn, table: &Table) -> Result<Vec<Column>, DataIssue> {
    let (found, _) = sqlserver::rows(conn, &columns_sql(), &[("object_id", Param::Int(table.id))], usize::MAX).await.map_err(unavailable)?;
    let mut columns = Vec::with_capacity(found.len());
    for row in &found {
        let [
            name,
            id,
            system_type,
            user_type,
            type_name,
            user_defined,
            type_schema,
            system_name,
            length,
            precision,
            scale,
            nullable,
            collation,
            identity,
            computed,
            readable,
            plain,
            key,
        ] = row.as_slice()
        else {
            return Err(DataIssue::TargetUnavailable);
        };
        let (length, precision, scale) = (number(length)?, number(precision)?, number(scale)?);
        // A CLR type has no system type name: it is spelled by its own name, then refused by its type id.
        let type_name = text(type_name)?;
        let system_name = sqlserver::nullable_text(system_name).map_err(unavailable)?.unwrap_or_else(|| type_name.clone());
        let data_type = crate::sqlserver_schema::type_text(&type_name, flag(user_defined)?, &text(type_schema)?, &system_name, length, precision, scale);
        columns.push(Column {
            Name: text(name)?,
            ID: number(id)?,
            SystemType: number(system_type)?,
            UserType: number(user_type)?,
            DataType: data_type,
            Length: length,
            Precision: precision,
            Scale: scale,
            Nullable: flag(nullable)?,
            Collation: sqlserver::nullable_text(collation).map_err(unavailable)?,
            Identity: flag(identity)?,
            Computed: flag(computed)?,
            Key: usize::try_from(number(key)?).map_err(unavailable)?,
            readable: flag(readable)?,
            plain: flag(plain)?,
        });
    }
    Ok(columns)
}

/// The snapshot columns, the position of each key column and the read of every column, with the refusals of
/// `nativeDataColumns`: an unreadable column first, then the column limit, then the key, then each column's type.
pub(crate) fn shape(columns: &[Column]) -> Result<(Vec<DataColumn>, Vec<usize>, Vec<Read>), DataIssue> {
    if columns.is_empty() || columns.iter().any(|column| !column.readable) {
        return Err(DataIssue::TargetUnavailable);
    }
    if columns.len() > MAX_COLUMNS {
        return Err(DataIssue::Limit);
    }
    let key_length = columns.iter().filter(|column| column.Key != 0).count();
    if key_length == 0 {
        return Err(DataIssue::UnsupportedKey);
    }
    let mut positions = vec![None; key_length];
    let mut shaped = Vec::with_capacity(columns.len());
    let mut reads = Vec::with_capacity(columns.len());
    for (index, column) in columns.iter().enumerate() {
        if !data::valid_identifier(&column.Name)
            || column.DataType.is_empty()
            || column.DataType.len() > 4096
            || column.DataType.contains('\0')
            || columns[..index].iter().any(|seen| seen.Name == column.Name)
        {
            return Err(DataIssue::TargetUnavailable);
        }
        let read = Read::of(column.SystemType).filter(|_| column.plain);
        if column.Key != 0 {
            let slot = positions.get_mut(column.Key - 1).ok_or(DataIssue::UnsupportedKey)?;
            if slot.is_some() || column.Nullable || read.is_none_or(|read| matches!(read, Read::Float | Read::Real)) {
                return Err(DataIssue::UnsupportedKey);
            }
            *slot = Some(index);
        }
        let read = read.ok_or(DataIssue::UnsupportedType)?;
        // The round trip of a single-byte column names its collation in the statement.
        if read == Read::CodePage && !column.Collation.as_deref().is_some_and(plain_name) {
            return Err(DataIssue::TargetUnavailable);
        }
        shaped.push(DataColumn { name: column.Name.clone(), data_type: column.DataType.clone(), kind: read.kind(), primary_key: column.Key });
        reads.push(read);
    }
    let positions = positions.into_iter().collect::<Option<Vec<_>>>().ok_or(DataIssue::UnsupportedKey)?;
    Ok((shaped, positions, reads))
}

/// A collation name as the catalog spells one, safe to write into a statement.
fn plain_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 128 && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// The statement reading every row: each column as its read needs it, then whether a value was too long to read
/// (`limit`) and whether a single-byte text did not survive its round trip through Unicode (`unsupported_type`).
fn select(object: &Object, columns: &[Column], reads: &[Read]) -> String {
    select_rows(object, columns, reads, MAX_ROWS + 1, " WITH (TABLOCK,HOLDLOCK)", "")
}

/// The statement of [`select`] with its row limit, its table hint (with its leading space) and a tail after the table.
pub(crate) fn select_rows(object: &Object, columns: &[Column], reads: &[Read], top: usize, hint: &str, tail: &str) -> String {
    select_with_images(object, columns, reads, top, hint, tail, false)
}

/// The value a transfer writes a column back from, after the two flags of [`select_rows`]: a float or real as the
/// number itself (SQL Server converts no binary to a float), single-byte text as its UTF-16 text (binary converted to
/// `varchar` would be read in the database's code page, not the column's), and any other value as the bytes of its
/// stored type, which convert back to the same declared type exactly.
fn image(column: &Column, read: Read) -> String {
    let name = quote(&column.Name);
    match read {
        Read::Float | Read::Real => name,
        Read::CodePage => format!("CONVERT(varbinary(max),CONVERT(nvarchar(max),{name}))"),
        _ => format!("CONVERT(varbinary(max),{name})"),
    }
}

/// The statement of [`select_rows`], followed by each column's [`image`] when `images` is set.
pub(crate) fn select_with_images(object: &Object, columns: &[Column], reads: &[Read], top: usize, hint: &str, tail: &str, images: bool) -> String {
    let mut projection = Vec::with_capacity(2 * columns.len() + 2);
    let mut guards = Vec::new();
    let mut inexact = Vec::new();
    let mut written = Vec::new();
    for (column, read) in columns.iter().zip(reads) {
        let name = quote(&column.Name);
        let unbounded = column.Length == -1;
        let mut expression = match read {
            Read::Uuid => format!("CONVERT(char(36),{name})"),
            Read::Unicode => format!("CONVERT(varbinary(max),{name})"),
            Read::CodePage => format!("CONVERT(varbinary(max),CONVERT(nvarchar(max),{name}))"),
            _ => name.clone(),
        };
        // UTF-8 never takes fewer bytes than a code page and at least half the bytes of UTF-16, so a longer value
        // is surely over the cell limit; the exact UTF-8 length is checked once the value is read.
        let guard = match read {
            Read::Binary | Read::CodePage if unbounded => Some(format!("DATALENGTH({name})>{MAX_CELL_BYTES}")),
            Read::Unicode if unbounded => Some(format!("DATALENGTH({name})>{}", 2 * MAX_CELL_BYTES)),
            _ => None,
        };
        if images {
            // A value too long for its cell is never written: the guard's flag refuses the row.
            written.push(match &guard {
                Some(guard) => format!("CASE WHEN {guard} THEN NULL ELSE {} END", image(column, *read)),
                None => image(column, *read),
            });
        }
        if let Some(guard) = &guard {
            expression = format!("CASE WHEN {guard} THEN NULL ELSE {expression} END");
            guards.push(guard.clone());
        }
        if *read == Read::CodePage {
            let collation = column.Collation.as_deref().unwrap_or_default();
            let skip = guard.map_or_else(String::new, |guard| format!("WHEN {guard} THEN 0 "));
            inexact.push(format!(
                "CASE {skip}WHEN {name} IS NULL THEN 0 WHEN CONVERT(varbinary(max),CONVERT(varchar(max),CONVERT(nvarchar(max),{name}) COLLATE {collation}))=CONVERT(varbinary(max),{name}) THEN 0 ELSE 1 END=1"
            ));
        }
        projection.push(format!("{expression} AS {name}"));
    }
    let any = |conditions: &[String]| {
        if conditions.is_empty() { "CONVERT(bit,0)".to_owned() } else { format!("CONVERT(bit,CASE WHEN {} THEN 1 ELSE 0 END)", conditions.join(" OR ")) }
    };
    projection.push(any(&guards));
    projection.push(any(&inexact));
    projection.extend(written);
    format!("SELECT TOP ({top}) {} FROM {}.{}{hint}{tail}", projection.join(","), quote(&object.schema), quote(&object.name))
}

/// The date of a wall clock, `YYYY-MM-DD`.
fn date_text(time: &tds::Time) -> String {
    let (year, month, day) = crate::values::civil_from_days(i128::from(time.seconds.div_euclid(86_400)));
    format!("{year:04}-{month:02}-{day:02}")
}

/// The time of day of a wall clock, `HH:MM:SS` and the fraction without trailing zeros.
fn time_text(time: &tds::Time) -> String {
    let seconds = time.seconds.rem_euclid(86_400);
    let mut text = format!("{:02}:{:02}:{:02}", seconds / 3600, seconds % 3600 / 60, seconds % 60);
    if time.nanos != 0 {
        text.push('.');
        text.push_str(format!("{:09}", time.nanos).trim_end_matches('0'));
    }
    text
}

/// The offset of a `datetimeoffset`, as SQL Server writes it: ` +HH:MM`.
fn offset_text(time: &tds::Time) -> String {
    let minutes = time.offset.unsigned_abs() / 60;
    format!(" {}{:02}:{:02}", if time.offset < 0 { '-' } else { '+' }, minutes / 60, minutes % 60)
}

/// UTF-16LE text decoded strictly: an odd length is a broken reply, an unpaired surrogate a value with no exact text.
fn utf16_text(bytes: &[u8]) -> Result<String, DataIssue> {
    let (units, rest) = bytes.as_chunks::<2>();
    if !rest.is_empty() {
        return Err(DataIssue::Failed);
    }
    String::from_utf16(&units.iter().map(|pair| u16::from_le_bytes(*pair)).collect::<Vec<_>>()).map_err(|_| DataIssue::UnsupportedType)
}

/// A cell's digest and display and the value bytes it counts, from the value the statement read.
fn fingerprint(read: Read, value: &Value) -> Result<(Cell, usize), DataIssue> {
    let kind = read.kind();
    let bad = DataIssue::UnsupportedType;
    match (read, value) {
        (_, Value::Null) => data::fingerprint(kind, 0, None),
        (Read::Integer, Value::Int(number)) => data::fingerprint(kind, 0, Some(number.to_string().as_bytes())),
        (Read::Bit, Value::Bool(flag)) => data::fingerprint(kind, 0, Some(&[u8::from(*flag)])),
        (Read::Decimal, Value::Bytes(digits)) => data::fingerprint(kind, 0, Some(digits)),
        (Read::Float, Value::Float(number)) => data::float_cell(*number, data::format_g(*number)),
        // A real arrives widened to f64 exactly; it is shown with the digits of an f32, as MySQL shows a FLOAT.
        (Read::Real, Value::Float(number)) => data::float_cell(*number, data::format_g32(*number as f32)),
        (Read::Date, Value::Time(time)) => data::fingerprint(kind, 0, Some(date_text(time).as_bytes())),
        (Read::Time, Value::Time(time)) => data::fingerprint(kind, 0, Some(time_text(time).as_bytes())),
        (Read::Datetime, Value::Time(time)) => data::fingerprint(kind, 0, Some(format!("{} {}", date_text(time), time_text(time)).as_bytes())),
        (Read::Offset, Value::Time(time)) => {
            data::fingerprint(kind, 0, Some(format!("{} {}{}", date_text(time), time_text(time), offset_text(time)).as_bytes()))
        }
        (Read::Uuid, Value::Text(text)) if text.len() == 36 => data::fingerprint(kind, 0, Some(text.to_ascii_lowercase().as_bytes())),
        (Read::Binary, Value::Bytes(bytes)) => data::fingerprint(kind, 17, Some(bytes)),
        (Read::Unicode | Read::CodePage, Value::Bytes(bytes)) => data::fingerprint(kind, 0, Some(utf16_text(bytes)?.as_bytes())),
        _ => Err(bad),
    }
}

/// A row as [`walk_rows`] hands it over: the fingerprinted row and the values the statement returned for it.
pub(crate) type RowVisit<'a> = dyn FnMut(DataRow, &[Value]) -> Result<(), DataIssue> + 'a;

/// A row as [`walk_images`] hands it over: the fingerprinted row, its values and the image of each column.
pub(crate) type ImageVisit<'a> = dyn FnMut(DataRow, &[Value], &[Value]) -> Result<(), DataIssue> + 'a;

/// Runs `statement` (a [`select_rows`] statement over `columns`) and fingerprints each row in reply order, within the
/// value limits, with a complete and unique key. A row past `max_rows` is `limit`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn walk_rows(
    conn: &mut Conn,
    statement: &str,
    arguments: &[(&str, Param<'_>)],
    columns: &[DataColumn],
    reads: &[Read],
    primary: &[usize],
    max_rows: usize,
    visit: &mut RowVisit<'_>,
) -> Result<(), DataIssue> {
    walk(conn, statement, arguments, columns, reads, primary, max_rows, false, &mut |row, values, _| visit(row, values)).await
}

/// [`walk_rows`] over a [`select_with_images`] statement that reads the images.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn walk_images(
    conn: &mut Conn,
    statement: &str,
    arguments: &[(&str, Param<'_>)],
    columns: &[DataColumn],
    reads: &[Read],
    primary: &[usize],
    max_rows: usize,
    visit: &mut ImageVisit<'_>,
) -> Result<(), DataIssue> {
    walk(conn, statement, arguments, columns, reads, primary, max_rows, true, visit).await
}

#[allow(clippy::too_many_arguments)]
async fn walk(
    conn: &mut Conn,
    statement: &str,
    arguments: &[(&str, Param<'_>)],
    columns: &[DataColumn],
    reads: &[Read],
    primary: &[usize],
    max_rows: usize,
    images: bool,
    visit: &mut ImageVisit<'_>,
) -> Result<(), DataIssue> {
    let width = columns.len() + 2 + if images { columns.len() } else { 0 };
    let mut order: Vec<usize> = (0..columns.len()).collect();
    order.sort_by(|&a, &b| columns[a].name.cmp(&columns[b].name));
    let mut seen_keys = std::collections::HashSet::new();
    let (mut raw_bytes, mut headed, mut count) = (0, false, 0usize);
    conn.query(statement, arguments).await.map_err(unavailable)?;
    while let Some(token) = conn.next().await.map_err(|_| DataIssue::Failed)? {
        let values = match token {
            Token::Columns(header) if !headed => {
                if header.len() != width || header.iter().zip(columns).any(|(found, column)| found.name != column.name) {
                    return Err(DataIssue::TargetUnavailable);
                }
                headed = true;
                continue;
            }
            Token::Columns(_) => return Err(DataIssue::Failed),
            Token::Row(values) => values,
            _ => continue,
        };
        if !headed || values.len() != width {
            return Err(DataIssue::Failed);
        }
        if count == max_rows {
            return Err(DataIssue::Limit);
        }
        count += 1;
        for (flag, issue) in [(&values[columns.len()], DataIssue::Limit), (&values[columns.len() + 1], DataIssue::UnsupportedType)] {
            match flag {
                Value::Bool(false) => {}
                Value::Bool(true) => return Err(issue),
                _ => return Err(DataIssue::Failed),
            }
        }
        let mut cells = Vec::with_capacity(columns.len());
        for (index, column) in columns.iter().enumerate() {
            if values[index] == Value::Null && column.primary_key != 0 {
                return Err(DataIssue::UnsupportedKey);
            }
            let (cell, size) = fingerprint(reads[index], &values[index])?;
            raw_bytes += size;
            if raw_bytes > data::RAW_LIMIT {
                return Err(DataIssue::Limit);
            }
            cells.push(cell);
        }
        let key: Vec<String> = primary.iter().map(|&position| cells[position].digest.clone()).collect();
        if !seen_keys.insert(key.concat()) {
            return Err(DataIssue::UnsupportedKey);
        }
        let row = DataRow { revision: data::row_revision(columns, &cells, &order), key, cells };
        visit(row, &values[..columns.len()], &values[columns.len() + 2..])?;
    }
    Ok(())
}

/// Every row in key order, within the row, value and reply limits, with a complete and unique key.
async fn collect_rows(conn: &mut Conn, statement: &str, columns: &[DataColumn], reads: &[Read], primary: &[usize]) -> Result<Vec<DataRow>, DataIssue> {
    let head = Snapshot { layout_revision: "0".repeat(64), columns: columns.to_vec(), rows: Vec::new(), deletion_supported: false };
    let mut wire_bytes = crate::json::go_encoded_len(&DataReply { native_data_snapshot: &head }) + 1;
    let mut rows: Vec<DataRow> = Vec::new();
    walk_rows(conn, statement, &[], columns, reads, primary, MAX_ROWS, &mut |row, _| {
        wire_bytes += crate::json::go_encoded_len(&row) + usize::from(!rows.is_empty());
        if wire_bytes > data::OUTPUT_LIMIT {
            return Err(DataIssue::Limit);
        }
        rows.push(row);
        Ok(())
    })
    .await?;
    // Lowercase hexadecimal digests sort as their bytes: the order of the app's key map.
    rows.sort_by(|left, right| left.key.cmp(&right.key));
    Ok(rows)
}

/// The layout revision: the connection, the database's identity and collation, the table's object id and creation
/// time, the time of its last DDL and every column as the catalog describes it.
pub(crate) async fn layout(
    conn: &mut Conn,
    source: &Source,
    object: &Object,
    table: &Table,
    catalog: &[Column],
    columns: &[DataColumn],
) -> Result<String, DataIssue> {
    #[derive(Serialize)]
    #[allow(non_snake_case)]
    struct Definition<'a> {
        Database: [String; 4],
        Modified: &'a str,
        Columns: &'a [Column],
    }
    let (found, _) = sqlserver::rows(conn, crate::sqlserver_migration::DATABASE, &[], 1).await.map_err(unavailable)?;
    let [name, broker, created, collation] = found.first().map(Vec::as_slice).ok_or(DataIssue::TargetUnavailable)? else {
        return Err(DataIssue::TargetUnavailable);
    };
    let database = [text(name)?, text(broker)?, text(created)?, text(collation)?];
    let definition = crate::json::go_encode(&Definition { Database: database, Modified: &table.modified, Columns: catalog }).map_err(|_| DataIssue::Failed)?;
    data::layout_digest(source, object, Some(format!("{} {}", table.id, table.created)), &definition, columns)
}

/// Whether a reviewed transfer may offer to delete rows of the table: no foreign key refers to it, as far as a login
/// that can see every foreign key of the database tells. A transfer proves the whole table again before it deletes.
async fn deletable(conn: &mut Conn, table: &Table) -> bool {
    const SQL: &str = "SELECT CONVERT(bit,CASE WHEN HAS_PERMS_BY_NAME(NULL,'DATABASE','VIEW DEFINITION')=1
	AND NOT EXISTS (SELECT 1 FROM sys.foreign_keys AS f WHERE f.referenced_object_id=@object_id) THEN 1 ELSE 0 END)";
    match sqlserver::rows(conn, SQL, &[("object_id", Param::Int(table.id))], 1).await {
        Ok((found, false)) => matches!(found.first().map(Vec::as_slice), Some([Value::Bool(true)])),
        _ => false,
    }
}

/// The snapshot on a verified session, inside the shared table lock.
async fn read(conn: &mut Conn, source: &Source, object: &Object) -> Result<Snapshot, DataIssue> {
    exec(conn, SESSION).await.map_err(unavailable)?;
    // TOP (0) would take no lock. A table that is missing, not readable or locked past the timeout is unavailable.
    let lock = format!("SELECT TOP (1) 1 FROM {}.{} WITH (TABLOCK,HOLDLOCK)", quote(&object.schema), quote(&object.name));
    exec(conn, &lock).await.map_err(unavailable)?;
    let table = read_table(conn, object).await?;
    let catalog = read_columns(conn, &table).await?;
    let (columns, primary, reads) = shape(&catalog)?;
    let rows = collect_rows(conn, &select(object, &catalog, &reads), &columns, &reads, &primary).await?;
    let mut snapshot = Snapshot { layout_revision: String::new(), columns, rows, deletion_supported: false };
    snapshot.layout_revision = layout(conn, source, object, &table, &catalog, &snapshot.columns).await.unwrap_or_default();
    if snapshot.layout_revision.is_empty() {
        for row in &mut snapshot.rows {
            row.revision.clear();
        }
    } else {
        snapshot.deletion_supported = deletable(conn, &table).await;
    }
    exec(conn, "IF @@TRANCOUNT>0 ROLLBACK").await.map_err(|_| DataIssue::Failed)?;
    Ok(snapshot)
}

/// `native-data-snapshot` for a SQL Server table, on SQL Server 2022 or later.
pub(crate) async fn data_snapshot(source: &Source, object: &Object) -> Result<Snapshot, DataIssue> {
    if !sqlserver::valid_identifier(&object.schema) || !sqlserver::valid_identifier(&object.name) {
        return Err(DataIssue::InvalidRequest);
    }
    let outcome = sqlserver::with_session(source, "native-data-snapshot", async |session, _| {
        if !crate::sqlserver_schema::supported(&session.version) {
            return Ok(Err(DataIssue::TargetUnavailable));
        }
        Ok(read(&mut session.conn, source, object).await)
    })
    .await;
    match outcome {
        Ok(result) => result,
        Err(Issue::Timeout | Issue::Cancelled) => Err(DataIssue::Cancelled),
        // As for PostgreSQL, a connection that cannot be opened and verified leaves the target unavailable.
        Err(_) => Err(DataIssue::TargetUnavailable),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn time(seconds: i64, nanos: u32, offset: i32) -> Value {
        Value::Time(tds::Time { seconds, nanos, offset })
    }

    fn cell(read: Read, value: &Value) -> Cell {
        fingerprint(read, value).unwrap().0
    }

    fn display(read: Read, value: &Value) -> String {
        serde_json::to_value(cell(read, value)).unwrap()["display"]["text"].as_str().unwrap().to_owned()
    }

    fn utf16(text: &str) -> Value {
        Value::Bytes(tds::utf16(text))
    }

    #[test]
    fn values_digest_as_their_postgres_kind() {
        assert_eq!(cell(Read::Integer, &Value::Int(-42)).digest, data::digest("integer", b"-42"));
        assert_eq!(cell(Read::Bit, &Value::Bool(true)).digest, data::digest("boolean", b"true"));
        assert_eq!(cell(Read::Bit, &Value::Bool(false)).digest, data::digest("boolean", b"false"));
        // A decimal is its digits and power of ten: money's four places and a decimal's scale do not matter.
        assert_eq!(cell(Read::Decimal, &Value::Bytes(b"12.3400".to_vec())).digest, data::digest("decimal", b"1234e-2"));
        assert_eq!(cell(Read::Decimal, &Value::Bytes(b"12.34".to_vec())).digest, cell(Read::Decimal, &Value::Bytes(b"12.3400".to_vec())).digest);
        assert_ne!(cell(Read::Decimal, &Value::Bytes(b"12.3401".to_vec())).digest, cell(Read::Decimal, &Value::Bytes(b"12.34".to_vec())).digest);
        assert_eq!(cell(Read::Decimal, &Value::Bytes(b"-0.0000".to_vec())).digest, data::digest("decimal", b"0e0"));
        assert_eq!(cell(Read::Binary, &Value::Bytes(vec![0xDE, 0xAD])).digest, data::digest("binary", &[0xDE, 0xAD]));
        assert_eq!(cell(Read::Unicode, &utf16("Ğüş 日本 😀")).digest, data::digest("text", "Ğüş 日本 😀".as_bytes()));
        // Text from a code page is digested as its Unicode text, equal to the same nvarchar text.
        assert_eq!(cell(Read::CodePage, &utf16("café")).digest, cell(Read::Unicode, &utf16("café")).digest);
        assert_eq!(
            cell(Read::Uuid, &Value::Text("6F9619FF-8B86-D011-B42D-00C04FC964FF".into())).digest,
            data::digest("uuid", b"6f9619ff-8b86-d011-b42d-00c04fc964ff")
        );
        // A real is widened exactly: its digest is its f64's, its display its f32's digits.
        let real = Value::Float(f64::from(1.1f32));
        assert_eq!(cell(Read::Real, &real).digest, data::digest("float", &f64::from(1.1f32).to_bits().to_be_bytes()));
        assert_eq!(display(Read::Real, &real), "1.1");
        assert_eq!(display(Read::Float, &Value::Float(1234567.5)), "1.2345675e+06");
        let nulls = [Read::Integer, Read::Unicode, Read::Binary, Read::Offset].map(|read| cell(read, &Value::Null).digest);
        assert!(nulls.iter().all(|digest| *digest == data::digest("null", &[])));
    }

    #[test]
    fn keys_digest_as_the_scan_and_probe_identify_them() {
        // A scan or probe names a row by the identity of its key parts; the snapshot names it by its key cells.
        for number in [0, -1, 255, i64::from(i32::MIN), i64::MAX] {
            let cell = cell(Read::Integer, &Value::Int(number));
            assert_eq!(cell.digest, crate::data_scan::identity(&vec![crate::data_scan::KeyPart::Integer(number)]), "{number}");
        }
    }

    #[test]
    fn date_and_time_values_are_iso_text_without_trailing_zeros() {
        // 2024-02-29 13:45:56.1234567 and the same instant at a lower scale.
        let day = 19_782 * 86_400;
        let clock = 13 * 3600 + 45 * 60 + 56;
        assert_eq!(cell(Read::Datetime, &time(day + clock, 123_456_700, 0)).digest, data::digest("datetime", b"2024-02-29 13:45:56.1234567"));
        assert_eq!(cell(Read::Datetime, &time(day + clock, 120_000_000, 0)).digest, data::digest("datetime", b"2024-02-29 13:45:56.12"));
        assert_eq!(cell(Read::Datetime, &time(day, 0, 0)).digest, data::digest("datetime", b"2024-02-29 00:00:00"));
        assert_eq!(cell(Read::Date, &time(day, 0, 0)).digest, data::digest("date", b"2024-02-29"));
        // A time of day arrives on 0001-01-01.
        assert_eq!(cell(Read::Time, &time(-719_162 * 86_400 + clock, 500_000_000, 0)).digest, data::digest("time", b"13:45:56.5"));
        assert_eq!(cell(Read::Date, &time(-719_162 * 86_400, 0, 0)).digest, data::digest("date", b"0001-01-01"));
        // A datetimeoffset keeps its local clock and its offset: the same instant elsewhere is another value.
        let east = time(day + clock + 3 * 3600, 0, 3 * 3600);
        assert_eq!(cell(Read::Offset, &east).digest, data::digest("timestamp", b"2024-02-29 16:45:56 +03:00"));
        let west = time(day + clock - 5 * 3600 - 1800, 0, -(5 * 3600 + 1800));
        assert_eq!(display(Read::Offset, &west), "2024-02-29 08:15:56 -05:30");
        assert_ne!(cell(Read::Offset, &east).digest, cell(Read::Offset, &time(day + clock, 0, 0)).digest);
    }

    #[test]
    fn text_without_an_exact_value_is_refused() {
        // An unpaired surrogate has no exact text; a lossy decoding would share a digest with U+FFFD.
        assert_eq!(fingerprint(Read::Unicode, &Value::Bytes(vec![0x00, 0xD8])).unwrap_err(), DataIssue::UnsupportedType);
        assert_eq!(fingerprint(Read::Unicode, &Value::Bytes(vec![0x41])).unwrap_err(), DataIssue::Failed);
        assert_eq!(fingerprint(Read::Integer, &Value::Text("1".into())).unwrap_err(), DataIssue::UnsupportedType);
        assert_eq!(fingerprint(Read::Uuid, &Value::Text("x".into())).unwrap_err(), DataIssue::UnsupportedType);
        let long = "x".repeat(MAX_CELL_BYTES + 1);
        assert_eq!(fingerprint(Read::Unicode, &utf16(&long)).unwrap_err(), DataIssue::Limit);
        assert_eq!(fingerprint(Read::Binary, &Value::Bytes(vec![0; MAX_CELL_BYTES + 1])).unwrap_err(), DataIssue::Limit);
    }

    fn column(name: &str, system_type: i64, key: usize) -> Column {
        Column {
            Name: name.into(),
            ID: 1,
            SystemType: system_type,
            UserType: system_type,
            DataType: "int".into(),
            Length: 4,
            Precision: 10,
            Scale: 0,
            Nullable: key == 0,
            Collation: (system_type == 167).then(|| "Latin1_General_CI_AS".into()),
            Identity: false,
            Computed: false,
            Key: key,
            readable: true,
            plain: true,
        }
    }

    #[test]
    fn keys_and_types_are_refused_as_postgres_refuses_them() {
        let columns = vec![column("id", 56, 2), column("note", 231, 0), column("tenant", 127, 1)];
        let (shape, key, reads) = shape(&columns).unwrap();
        assert_eq!(key, [2, 0]);
        assert_eq!(shape.iter().map(|column| (column.kind, column.primary_key)).collect::<Vec<_>>(), [("integer", 2), ("text", 0), ("integer", 1)]);
        assert_eq!(reads, [Read::Integer, Read::Unicode, Read::Integer]);
        for (index, system_type, want) in [(0, 62, DataIssue::UnsupportedKey), (0, 241, DataIssue::UnsupportedKey), (1, 241, DataIssue::UnsupportedType)] {
            let mut modified = columns.clone();
            modified[index].SystemType = system_type;
            assert_eq!(super::shape(&modified).unwrap_err(), want, "{system_type}");
        }
        // text, ntext, image, sql_variant and CLR types have no exact digest.
        for system_type in [35, 99, 34, 98, 240] {
            let mut modified = columns.clone();
            modified[1].SystemType = system_type;
            assert_eq!(super::shape(&modified).unwrap_err(), DataIssue::UnsupportedType, "{system_type}");
        }
        let mut keyless = columns.clone();
        keyless.iter_mut().for_each(|column| column.Key = 0);
        assert_eq!(super::shape(&keyless).unwrap_err(), DataIssue::UnsupportedKey);
        let mut encrypted = columns.clone();
        encrypted[1].plain = false;
        assert_eq!(super::shape(&encrypted).unwrap_err(), DataIssue::UnsupportedType);
        let mut hidden = columns.clone();
        hidden[1].readable = false;
        assert_eq!(super::shape(&hidden).unwrap_err(), DataIssue::TargetUnavailable);
        let wide: Vec<Column> = (0..=MAX_COLUMNS).map(|index| column(&format!("c{index}"), 56, usize::from(index == 0))).collect();
        assert_eq!(super::shape(&wide).unwrap_err(), DataIssue::Limit);
        let mut odd = columns;
        odd[1].SystemType = 167;
        odd[1].Collation = Some("Latin1]; DROP".into());
        assert_eq!(super::shape(&odd).unwrap_err(), DataIssue::TargetUnavailable);
    }

    #[test]
    fn the_statement_guards_long_values_and_proves_code_page_text() {
        let mut columns = vec![column("id", 56, 1), column("n", 231, 0), column("v", 167, 0), column("b", 165, 0), column("g", 36, 0)];
        columns[1].Length = -1;
        columns[2].Length = 30;
        columns[3].Length = -1;
        let reads: Vec<Read> = columns.iter().map(|column| Read::of(column.SystemType).unwrap()).collect();
        let object = Object { schema: "s]".into(), name: "t".into(), kind: "table".into() };
        assert_eq!(
            select(&object, &columns, &reads),
            "SELECT TOP (10001) [id] AS [id],\
             CASE WHEN DATALENGTH([n])>2097152 THEN NULL ELSE CONVERT(varbinary(max),[n]) END AS [n],\
             CONVERT(varbinary(max),CONVERT(nvarchar(max),[v])) AS [v],\
             CASE WHEN DATALENGTH([b])>1048576 THEN NULL ELSE [b] END AS [b],\
             CONVERT(char(36),[g]) AS [g],\
             CONVERT(bit,CASE WHEN DATALENGTH([n])>2097152 OR DATALENGTH([b])>1048576 THEN 1 ELSE 0 END),\
             CONVERT(bit,CASE WHEN CASE WHEN [v] IS NULL THEN 0 WHEN CONVERT(varbinary(max),CONVERT(varchar(max),CONVERT(nvarchar(max),[v]) COLLATE Latin1_General_CI_AS))=CONVERT(varbinary(max),[v]) THEN 0 ELSE 1 END=1 THEN 1 ELSE 0 END) \
             FROM [s]]].[t] WITH (TABLOCK,HOLDLOCK)"
        );
    }

    #[test]
    fn a_transfer_reads_the_image_each_value_is_written_back_from() {
        let mut columns = vec![column("id", 56, 1), column("v", 167, 0), column("f", 62, 0), column("b", 165, 0)];
        columns[3].Length = -1;
        let reads: Vec<Read> = columns.iter().map(|column| Read::of(column.SystemType).unwrap()).collect();
        let object = Object { schema: "dbo".into(), name: "t".into(), kind: "table".into() };
        let plain = select_rows(&object, &columns, &reads, 3, "", " WHERE [id]=1");
        let imaged = select_with_images(&object, &columns, &reads, 3, "", " WHERE [id]=1", true);
        let (head, tail) = plain.split_once(" FROM ").unwrap();
        // The images follow the two flags; a float is its own value and a long value is never imaged.
        assert_eq!(
            imaged,
            format!(
                "{head},CONVERT(varbinary(max),[id]),CONVERT(varbinary(max),CONVERT(nvarchar(max),[v])),[f],\
                 CASE WHEN DATALENGTH([b])>1048576 THEN NULL ELSE CONVERT(varbinary(max),[b]) END FROM {tail}"
            )
        );
        assert_eq!(select_with_images(&object, &columns, &reads, 3, "", " WHERE [id]=1", false), plain);
    }
}
