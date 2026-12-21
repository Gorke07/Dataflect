//! The SQL Server side of `native-sql-write-review` and `native-sql-write-apply`: the statement parsed in
//! [`crate::sql_write`], run against a table that a SQL Server row edit could also change.
//!
//! The table must pass the row edit's proofs (no trigger, foreign key, check constraint, computed column, security
//! predicate or schema-bound dependent, and a primary key). A statement assigns and compares only columns whose value
//! is read and bound exactly: an integer, `bit`, `decimal`/`numeric` or `nvarchar(1..4000)`. Columns of most other
//! types are fingerprinted with SHA-256, so that a change to them after the review is a conflict. The review digests the
//! table's proof, the compiled statement and every matched row. The apply locks the table in a serializable
//! transaction, proves and digests it all again and writes only when the digest is the reviewed one, the policy still
//! grants it and the statement changes exactly the reviewed number of rows.

use std::collections::BTreeMap;

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::browse::Object;
use crate::import_values::Raw;
use crate::parameters::Parameter;
use crate::source::Source;
use crate::sql_write::{BUDGET, Field, Input, Literal, MAX_ROWS, Outcome, Receipt, Statement, Stop};
use crate::sqlserver::{Failure, quote};
// The row edit's proofs: what the session may see, and an ordinary user table nothing else reacts to or depends on.
use crate::sqlserver_edit::{PERMISSION_PROOF, table_proof};
use crate::tds::{self, Conn, Param, Token, Value};

/// The types a write can read and bind exactly, by system type id.
pub(crate) const TINYINT: i64 = 48;
pub(crate) const SMALLINT: i64 = 52;
pub(crate) const INT: i64 = 56;
pub(crate) const BIGINT: i64 = 127;
pub(crate) const BIT: i64 = 104;
pub(crate) const DECIMAL: i64 = 106;
pub(crate) const NUMERIC: i64 = 108;
pub(crate) const NVARCHAR: i64 = 231;
pub(crate) const ROWVERSION: i64 = 189;

/// The most columns a written table may have.
const MAX_COLUMNS: usize = 256;

impl From<tds::Error> for Stop {
    fn from(error: tds::Error) -> Self {
        Failure::from(error).issue().into()
    }
}

impl From<Failure> for Stop {
    fn from(failure: Failure) -> Self {
        failure.issue().into()
    }
}

/// One column of the table, as its proof reads it.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[allow(non_snake_case)]
pub(crate) struct Column {
    pub(crate) Name: String,
    pub(crate) ID: i64,
    pub(crate) Type: i64,
    pub(crate) Length: i64,
    pub(crate) Precision: i64,
    pub(crate) Scale: i64,
    pub(crate) Nullable: bool,
    pub(crate) Identity: bool,
    pub(crate) Default: bool,
    pub(crate) Primary: bool,
    pub(crate) Indexed: bool,
    /// Whether values of this column are read and bound exactly, so that a statement may assign or compare it.
    /// Any other column is only fingerprinted in the preimages.
    pub(crate) Exact: bool,
    #[serde(skip)]
    pub(crate) writable: bool,
}

impl Column {
    /// The type a value is converted to before it meets the column.
    pub(crate) fn sql_type(&self) -> String {
        match self.Type {
            TINYINT => "tinyint".into(),
            SMALLINT => "smallint".into(),
            INT => "int".into(),
            BIGINT => "bigint".into(),
            BIT => "bit".into(),
            DECIMAL | NUMERIC => format!("decimal({},{})", self.Precision, self.Scale),
            _ => format!("nvarchar({})", self.Length / 2),
        }
    }

    /// How a preimage reads the column: text as its exact UTF-16 bytes, a decimal as its text, and a column of any
    /// other type as the SHA-256 of its stored bytes.
    fn witness(&self) -> String {
        let name = quote(&self.Name);
        if !self.Exact {
            return format!("HASHBYTES('SHA2_256',CONVERT(varbinary(max),{name}))");
        }
        match self.Type {
            NVARCHAR => format!("CONVERT(varbinary(8000),{name})"),
            DECIMAL | NUMERIC => format!("CONVERT(varchar(82),{name})"),
            _ => name,
        }
    }
}

/// The table and everything about it the write depends on.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[allow(non_snake_case)]
pub(crate) struct Table {
    ID: i64,
    Created: String,
    Modified: String,
    pub(crate) Columns: Vec<Column>,
}

impl Table {
    fn column(&self, name: &str) -> Result<&Column, Stop> {
        self.Columns.iter().find(|column| column.Name == name).ok_or(Stop::UnsupportedTarget)
    }
}

pub(crate) fn scan_int(value: &Value) -> Result<i64, Stop> {
    match value {
        Value::Int(number) => Ok(*number),
        _ => Err(Stop::Failed),
    }
}

pub(crate) fn scan_bool(value: &Value) -> Result<bool, Stop> {
    match value {
        Value::Bool(flag) => Ok(*flag),
        Value::Int(number @ (0 | 1)) => Ok(*number == 1),
        _ => Err(Stop::Failed),
    }
}

fn scan_string(value: &Value) -> Result<String, Stop> {
    match value {
        Value::Text(text) => Ok(text.clone()),
        Value::Chars(bytes) => String::from_utf8(bytes.clone()).map_err(|_| Stop::Failed),
        _ => Err(Stop::Failed),
    }
}

/// Every row of a statement's first result and the number of result sets, the reply read to its end.
pub(crate) async fn query_raw(conn: &mut Conn, sql: &str, arguments: &[(&str, Param<'_>)]) -> Result<(Vec<Vec<Value>>, usize), tds::Error> {
    conn.query(sql, arguments).await?;
    let mut rows = Vec::new();
    let mut results = 0;
    while let Some(token) = conn.next().await? {
        match token {
            Token::Columns(_) => results += 1,
            Token::Row(row) if results == 1 => rows.push(row),
            _ => {}
        }
    }
    Ok((rows, results))
}

/// Every row of a statement's only result.
async fn query(conn: &mut Conn, sql: &str, arguments: &[(&str, Param<'_>)]) -> Result<Vec<Vec<Value>>, Stop> {
    let (rows, results) = query_raw(conn, sql, arguments).await?;
    if results > 1 {
        return Err(Stop::Failed);
    }
    Ok(rows)
}

/// Every column of the table, in order, with what the session may do with it.
fn columns_proof(action: &str) -> String {
    let permission = match action {
        "insert" => "INSERT",
        "delete" => "DELETE",
        _ => "UPDATE",
    };
    format!(
        "SELECT TOP ({}) c.name,c.column_id,c.system_type_id,c.user_type_id,c.max_length,c.precision,c.scale,c.is_nullable,c.is_identity,
	CAST(CASE WHEN c.default_object_id<>0 THEN 1 ELSE 0 END AS bit),
	CAST(CASE WHEN c.is_hidden=0 AND c.is_computed=0 AND c.generated_always_type=0 AND c.encryption_type IS NULL AND c.is_masked=0
	 AND c.is_sparse=0 AND c.is_column_set=0 THEN 1 ELSE 0 END AS bit),
	CAST(CASE WHEN {} THEN 1 ELSE 0 END AS bit),
	CAST(CASE WHEN HAS_PERMS_BY_NAME(QUOTENAME(s.name)+N'.'+QUOTENAME(o.name),'OBJECT','{permission}'{})=1 THEN 1 ELSE 0 END AS bit),
	CAST(CASE WHEN EXISTS (SELECT 1 FROM sys.index_columns AS k JOIN sys.indexes AS i ON i.object_id=k.object_id AND i.index_id=k.index_id
	 WHERE k.object_id=c.object_id AND k.column_id=c.column_id AND k.key_ordinal>0 AND i.is_primary_key=1 AND i.is_disabled=0) THEN 1 ELSE 0 END AS bit),
	CAST(CASE WHEN EXISTS (SELECT 1 FROM sys.index_columns AS k WHERE k.object_id=c.object_id AND k.column_id=c.column_id AND k.index_id>0) THEN 1 ELSE 0 END AS bit)
	FROM sys.objects AS o JOIN sys.schemas AS s ON s.schema_id=o.schema_id JOIN sys.columns AS c ON c.object_id=o.object_id
	WHERE o.object_id=@object_id ORDER BY c.column_id",
        MAX_COLUMNS + 1,
        crate::sqlserver::SELECT_PERMISSION,
        // A column permission exists only for UPDATE (and SELECT); INSERT and DELETE are granted on the table.
        if permission == "UPDATE" { ",QUOTENAME(c.name),'COLUMN'" } else { "" },
    )
}

/// Whether a column's type and shape is one a write reads and binds exactly.
fn supported_shape(system_type: i64, length: i64, precision: i64, scale: i64) -> bool {
    match system_type {
        TINYINT | SMALLINT | INT | BIGINT | BIT => true,
        DECIMAL | NUMERIC => (1..=38).contains(&precision) && (0..=precision).contains(&scale),
        NVARCHAR => (2..=8000).contains(&length) && length % 2 == 0,
        ROWVERSION => length == 8,
        _ => false,
    }
}

/// Whether a column of a type a write does not bind can still be fingerprinted exactly: its value converts to the
/// bytes it is stored as. The deprecated LOB types, `sql_variant` and CLR types cannot.
fn fingerprinted(system_type: i64) -> bool {
    matches!(
        system_type,
        TINYINT | SMALLINT | INT | BIGINT | BIT | DECIMAL | NUMERIC | NVARCHAR
            // uniqueidentifier, date, time, datetime2, datetimeoffset, smalldatetime, real, money, datetime, float
            | 36 | 40 | 41 | 42 | 43 | 58 | 59 | 60 | 61 | 62
            // smallmoney, varbinary, varchar, binary, char, nchar, xml
            | 122 | 165 | 167 | 173 | 175 | 239 | 241
    )
}

/// The table's proof: a refusal is `unsupported_target`, a missing privilege `target_unavailable`.
pub(crate) async fn read_table(conn: &mut Conn, object: &Object, action: &str) -> Result<Table, Stop> {
    let permitted = query(conn, PERMISSION_PROOF, &[]).await?;
    if !scan_bool(permitted.first().and_then(|row| row.first()).ok_or(Stop::Failed)?)? {
        return Err(Stop::TargetUnavailable);
    }
    let rows = query(conn, &table_proof(), &[("schema", Param::Text(&object.schema)), ("name", Param::Text(&object.name)), ("kind", Param::Text("U"))]).await?;
    let Some(row) = rows.first() else { return Err(Stop::UnsupportedTarget) };
    let [id, created, modified, keys] = row.as_slice() else { return Err(Stop::Failed) };
    let mut table = Table { ID: scan_int(id)?, Created: scan_string(created)?, Modified: scan_string(modified)?, Columns: Vec::new() };
    if table.ID <= 0 || table.Created.is_empty() || table.Modified.is_empty() || scan_int(keys)? < 1 {
        return Err(Stop::UnsupportedTarget);
    }
    let rows = query(conn, &columns_proof(action), &[("object_id", Param::Int(table.ID))]).await?;
    if rows.len() > MAX_COLUMNS {
        return Err(Stop::Limit);
    }
    for row in rows {
        let [name, id, system_type, user_type, length, precision, scale, nullable, identity, default, ordinary, readable, writable, primary, indexed] =
            row.as_slice()
        else {
            return Err(Stop::Failed);
        };
        let mut column = Column {
            Name: scan_string(name)?,
            ID: scan_int(id)?,
            Type: scan_int(system_type)?,
            Length: scan_int(length)?,
            Precision: scan_int(precision)?,
            Scale: scan_int(scale)?,
            Nullable: scan_bool(nullable)?,
            Identity: scan_bool(identity)?,
            Default: scan_bool(default)?,
            Primary: scan_bool(primary)?,
            Indexed: scan_bool(indexed)?,
            Exact: false,
            writable: scan_bool(writable)?,
        };
        column.Exact = scan_int(user_type)? == column.Type && supported_shape(column.Type, column.Length, column.Precision, column.Scale);
        if !scan_bool(readable)? {
            return Err(Stop::TargetUnavailable);
        }
        if column.ID <= 0
            || !scan_bool(ordinary)?
            || !column.Exact && !fingerprinted(column.Type)
            || column.Name.is_empty()
            || !crate::browse::valid_column(&column.Name)
        {
            return Err(Stop::UnsupportedTarget);
        }
        table.Columns.push(column);
    }
    if table.Columns.is_empty() || !table.Columns.iter().any(|column| column.Primary) {
        return Err(Stop::UnsupportedTarget);
    }
    Ok(table)
}

/// A value as it is sent: the parameter, and the error a literal or a bound parameter that does not fit is.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Bound {
    Int(i64),
    Bool(bool),
    Text(String),
    Null,
}

impl Bound {
    pub(crate) fn param(&self) -> Param<'_> {
        match self {
            Self::Int(number) => Param::Int(*number),
            Self::Bool(flag) => Param::Bool(*flag),
            Self::Text(text) => Param::Text(text),
            Self::Null => Param::Null,
        }
    }
}

/// An exact decimal written for `decimal(precision, scale)`: its fraction padded to the scale, never rounded.
fn decimal_text(number: &str, precision: i64, scale: i64) -> Option<String> {
    if number.contains(['e', 'E']) {
        return None;
    }
    let (negative, magnitude) = match number.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, number),
    };
    let (whole, fraction) = magnitude.split_once('.').unwrap_or((magnitude, ""));
    if whole.is_empty() && fraction.is_empty() || !whole.bytes().chain(fraction.bytes()).all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let whole = whole.trim_start_matches('0');
    let fraction = fraction.trim_end_matches('0');
    if fraction.len() as i64 > scale || whole.len() as i64 > precision - scale {
        return None;
    }
    let mut text = if whole.is_empty() { "0".to_owned() } else { whole.to_owned() };
    if scale > 0 {
        text.push('.');
        text.push_str(fraction);
        text.extend(std::iter::repeat_n('0', scale as usize - fraction.len()));
    }
    let zero = text.bytes().all(|byte| byte == b'0' || byte == b'.');
    if negative && !zero {
        text.insert(0, '-');
    }
    Some(text)
}

/// A literal or bound value for a column, or `None` when it does not fit the column exactly.
fn fit(column: &Column, raw: &Raw) -> Option<Bound> {
    if *raw == Raw::Null {
        return column.Nullable.then_some(Bound::Null);
    }
    match column.Type {
        TINYINT | SMALLINT | INT | BIGINT => {
            let Raw::Number(text) = raw else { return None };
            let number = text.parse::<i64>().ok()?;
            let fits = match column.Type {
                TINYINT => u8::try_from(number).is_ok(),
                SMALLINT => i16::try_from(number).is_ok(),
                INT => i32::try_from(number).is_ok(),
                _ => true,
            };
            fits.then_some(Bound::Int(number))
        }
        BIT => match raw {
            Raw::Bool(flag) => Some(Bound::Bool(*flag)),
            Raw::Number(text) if text == "0" || text == "1" => Some(Bound::Bool(text == "1")),
            _ => None,
        },
        DECIMAL | NUMERIC => {
            let Raw::Number(text) = raw else { return None };
            decimal_text(text, column.Precision, column.Scale).map(Bound::Text)
        }
        NVARCHAR => {
            let Raw::Text(text) = raw else { return None };
            (!text.contains('\0') && text.encode_utf16().count() as i64 * 2 <= column.Length).then(|| Bound::Text(text.clone()))
        }
        _ => None,
    }
}

/// What a field's value is sent as: a literal that does not fit is unsupported SQL, a parameter invalid.
fn argument(column: &Column, literal: &Literal) -> Result<Bound, Stop> {
    let (raw, issue) = match literal {
        Literal::Value(raw) => (raw, Stop::UnsupportedSql),
        Literal::Bound(raw) => (raw, Stop::InvalidParameters),
        Literal::Parameter(_) => return Err(Stop::InvalidParameters),
    };
    fit(column, raw).ok_or(issue)
}

/// A statement ready to run, and the filter its preimages are read with.
struct Compiled {
    statement: String,
    args: Vec<Bound>,
    filter: String,
    filter_args: Vec<Bound>,
}

fn placeholder(column: &Column, index: usize) -> String {
    format!("CONVERT({},@p{index})", column.sql_type())
}

fn compile_where(predicates: &[Field], table: &Table, offset: usize) -> Result<(String, Vec<Bound>), Stop> {
    if predicates.is_empty() {
        return Err(Stop::UnsupportedSql);
    }
    let mut expressions = Vec::with_capacity(predicates.len());
    let mut args = Vec::with_capacity(predicates.len());
    for predicate in predicates {
        let column = table.column(&predicate.name)?;
        let name = quote(&column.Name);
        if predicate.op != "=" {
            expressions.push(format!("{name} {}", predicate.op));
            continue;
        }
        if column.Type == ROWVERSION || !column.Exact {
            return Err(Stop::UnsupportedTarget);
        }
        args.push(argument(column, &predicate.raw)?);
        expressions.push(format!("{name}={}", placeholder(column, offset + args.len())));
    }
    Ok((format!(" WHERE {}", expressions.join(" AND ")), args))
}

fn compile(statement: &Statement, table: &Table) -> Result<Compiled, Stop> {
    let target = format!("{}.{}", quote(&statement.object.schema), quote(&statement.object.name));
    let mut args = Vec::new();
    let (mut names, mut values) = (Vec::new(), Vec::new());
    for assignment in &statement.assignments {
        let column = table.column(&assignment.name)?;
        // Identity and rowversion values come from the server; a key or indexed column could move the row.
        if !column.writable
            || !column.Exact
            || column.Identity
            || column.Type == ROWVERSION
            || statement.action == "update" && (column.Primary || column.Indexed)
        {
            return Err(if column.writable { Stop::UnsupportedTarget } else { Stop::TargetUnavailable });
        }
        args.push(argument(column, &assignment.raw)?);
        names.push(quote(&column.Name));
        values.push(placeholder(column, args.len()));
    }
    let mut predicates = statement.predicates.clone();
    if statement.action == "insert" {
        // Without the whole key the review could not show that the row is new.
        for column in table.Columns.iter().filter(|column| column.Primary) {
            let entry = statement.assignments.iter().find(|entry| entry.name == column.Name).ok_or(Stop::UnsupportedTarget)?;
            predicates.push(Field { op: "=", ..entry.clone() });
        }
        let required = |column: &&Column| !column.Nullable && !column.Default && !column.Identity && column.Type != ROWVERSION;
        if table.Columns.iter().filter(required).any(|column| !statement.assignments.iter().any(|entry| entry.name == column.Name)) {
            return Err(Stop::UnsupportedTarget);
        }
    } else if statement.action == "delete" && !table.Columns.iter().all(|column| column.writable) {
        // For a delete each column carries the table's DELETE permission.
        return Err(Stop::TargetUnavailable);
    }
    let (filter, filter_args) = compile_where(&predicates, table, 0)?;
    let (sql, args) = match statement.action {
        "insert" => (format!("INSERT INTO {target} ({}) VALUES ({})", names.join(","), values.join(",")), args),
        "update" => {
            let sets: Vec<String> = names.iter().zip(&values).map(|(name, value)| format!("{name}={value}")).collect();
            let (filter, more) = compile_where(&predicates, table, args.len())?;
            let mut args = args;
            args.extend(more);
            (format!("UPDATE {target} SET {}{filter}", sets.join(",")), args)
        }
        _ => {
            let (filter, args) = compile_where(&predicates, table, 0)?;
            (format!("DELETE FROM {target}{filter}"), args)
        }
    };
    Ok(Compiled { statement: sql, args, filter, filter_args })
}

/// A value as a preimage records it.
fn witness_text(value: &Value) -> Result<Option<String>, Stop> {
    Ok(Some(match value {
        Value::Null => return Ok(None),
        Value::Int(number) => number.to_string(),
        Value::Bool(flag) => u8::from(*flag).to_string(),
        Value::Text(text) => text.clone(),
        Value::Chars(bytes) => String::from_utf8(bytes.clone()).map_err(|_| Stop::Failed)?,
        Value::Bytes(bytes) => bytes.iter().map(|byte| format!("{byte:02x}")).collect(),
        Value::Float(_) | Value::Time(_) => return Err(Stop::Failed),
    }))
}

/// Each row the statement matches, at most 50, as its exact values; locked until the commit for an apply.
async fn preimages(conn: &mut Conn, object: &Object, table: &Table, compiled: &Compiled, lock: bool) -> Result<Vec<String>, Stop> {
    let projection: Vec<String> = table.Columns.iter().map(Column::witness).collect();
    let hint = if lock { " WITH (TABLOCKX,HOLDLOCK)" } else { "" };
    let sql = format!("SELECT TOP ({}) {} FROM {}.{}{hint}{}", MAX_ROWS + 1, projection.join(","), quote(&object.schema), quote(&object.name), compiled.filter);
    let names: Vec<String> = (1..=compiled.filter_args.len()).map(|index| format!("p{index}")).collect();
    let arguments: Vec<(&str, Param<'_>)> = names.iter().map(String::as_str).zip(compiled.filter_args.iter().map(Bound::param)).collect();
    let rows = query(conn, &sql, &arguments).await?;
    if rows.len() > MAX_ROWS {
        return Err(Stop::Limit);
    }
    let mut revisions = Vec::with_capacity(rows.len());
    for row in rows {
        if row.len() != table.Columns.len() {
            return Err(Stop::Failed);
        }
        let values = row.iter().map(witness_text).collect::<Result<Vec<_>, _>>()?;
        revisions.push(crate::json::go_encode(&values).map_err(|_| Stop::Failed)?);
    }
    // Matching rows may come in any order.
    revisions.sort();
    Ok(revisions)
}

/// The review digest: the connection, its trust, the statement, its parameters, the table's proof, the statement
/// as it runs and the rows it matched.
fn digest(
    source: &Source,
    sql: &str,
    environment: &str,
    parameters: Option<&BTreeMap<String, Parameter>>,
    table: &Table,
    compiled: &Compiled,
    preimages: &[String],
) -> Result<String, Stop> {
    #[derive(Serialize)]
    #[allow(non_snake_case)]
    struct Identity<'a> {
        Source: crate::data::LayoutSource<'a>,
        Trust: [u8; 32],
        Table: &'a Table,
    }
    let trust: [u8; 32] = Sha256::digest(source.ca_certificate_pem.as_deref().unwrap_or_default().as_bytes()).into();
    let identity = Identity { Source: crate::data::LayoutSource::of(source, false), Trust: trust, Table: table };
    let identity = crate::json::go_encode(&identity).map_err(|_| Stop::Failed)?;
    let inner = crate::sql_write::digest(sql, environment, &identity, &compiled.statement, preimages, parameters);
    let mut hasher = Sha256::new();
    hasher.update(b"dataflect-sqlserver-sql-write-v1\0");
    hasher.update(inner.as_bytes());
    Ok(hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Permission errors: the session may not write the table.
pub(crate) fn permission_denied(error: &tds::Error) -> bool {
    matches!(error, tds::Error::Server(server) if matches!(server.number, 229 | 230 | 262 | 297 | 300))
}

#[allow(clippy::too_many_arguments)]
async fn review_or_apply(
    conn: &mut Conn,
    apply: bool,
    source: &Source,
    sql: &str,
    parameters: Option<&BTreeMap<String, Parameter>>,
    input: &Input,
    statement: &Statement,
    committing: &std::cell::Cell<bool>,
) -> Result<Receipt, Stop> {
    let object = &statement.object;
    if apply {
        query(conn, "SET XACT_ABORT ON; SET LOCK_TIMEOUT 4000", &[]).await?;
        conn.begin_serializable().await?;
    }
    let before = read_table(conn, object, statement.action).await?;
    let compiled = compile(statement, &before)?;
    let rows = preimages(conn, object, &before, &compiled, apply).await?;
    // The proof read again under the lock, or after the rows: a change in between is a conflict.
    if read_table(conn, object, statement.action).await? != before {
        return Err(Stop::Conflict);
    }
    let mut count = rows.len();
    if statement.action == "insert" {
        if count != 0 {
            return Err(Stop::Conflict);
        }
        count = 1;
    }
    let digest = digest(source, sql, &input.environment, parameters, &before, &compiled, &rows)?;
    let mut receipt = Receipt { action: statement.action, object: object.clone(), digest: None, matched_rows: None, rows: None };
    if !apply {
        receipt.digest = Some(digest);
        receipt.matched_rows = Some(count);
        return Ok(receipt);
    }
    if input.digest.as_deref() != Some(digest.as_str()) {
        return Err(Stop::Conflict);
    }
    let allowed = || crate::policy::sqlserver_row_write(source, &input.environment);
    if !allowed() {
        return Err(Stop::Denied);
    }
    let names: Vec<String> = (1..=compiled.args.len()).map(|index| format!("p{index}")).collect();
    let arguments: Vec<(&str, Param<'_>)> = names.iter().map(String::as_str).zip(compiled.args.iter().map(Bound::param)).collect();
    let written = query_raw(conn, &format!("{}; SELECT CONVERT(bigint,@@ROWCOUNT)", compiled.statement), &arguments).await;
    // A key, conversion or lock the server refused is a conflict with the reviewed state.
    let affected = match written {
        Ok((rows, 1)) => rows.first().and_then(|row| row.first()).map(scan_int).transpose()?,
        Ok(_) => return Err(Stop::Failed),
        Err(error) if permission_denied(&error) => return Err(Stop::TargetUnavailable),
        Err(tds::Error::Server(_)) => return Err(Stop::Conflict),
        Err(error) => return Err(error.into()),
    };
    if affected != Some(count as i64) {
        return Err(Stop::Conflict);
    }
    let committable = query(conn, "SELECT CONVERT(bit,CASE WHEN XACT_STATE()=1 AND @@TRANCOUNT=1 THEN 1 ELSE 0 END)", &[]).await?;
    if !scan_bool(committable.first().and_then(|row| row.first()).ok_or(Stop::Failed)?)? {
        return Err(Stop::Conflict);
    }
    // The policy is read once more before the commit.
    if !allowed() {
        return Err(Stop::Denied);
    }
    committing.set(true);
    conn.commit().await.map_err(|_| Stop::CommitUnconfirmed)?;
    receipt.rows = Some(count);
    Ok(receipt)
}

/// A review or apply on SQL Server 2022 or later, after the request checks.
pub(crate) async fn run(
    apply: bool,
    source: &Source,
    sql: &str,
    parameters: Option<&BTreeMap<String, Parameter>>,
    input: &Input,
    statement: &Statement,
) -> Outcome {
    if !crate::sqlserver::valid_direct_source(source) {
        return Outcome::Stopped(Stop::TargetUnavailable);
    }
    let deadline = std::time::Instant::now() + BUDGET;
    let mut limits = crate::postgres::Limits::new(deadline, true);
    let committing = std::cell::Cell::new(false);
    let mut session = None;
    let result = limits
        .run(async {
            session = Some(crate::sqlserver::connect_verified(source).await.map_err(Stop::from)?);
            let session = session.as_mut().ok_or(Stop::Failed)?;
            let (major, minor) = session.version.split_once('.').unzip();
            if major.and_then(|major| major.parse::<i64>().ok()).is_none_or(|major| major < 16) || minor.is_none() {
                return Err(Stop::UnsupportedTarget);
            }
            review_or_apply(&mut session.conn, apply, source, sql, parameters, input, statement, &committing).await
        })
        .await;
    let result = match result {
        Err(Stop::Cancelled) if committing.get() => Err(Stop::CommitUnconfirmed),
        result => result,
    };
    if let Some(session) = session
        && !matches!(result, Err(Stop::Cancelled | Stop::CommitUnconfirmed))
    {
        session.conn.close().await;
    }
    match result {
        Ok(receipt) => Outcome::Receipt(receipt),
        Err(stop) => Outcome::Stopped(stop),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, system_type: i64) -> Column {
        Column {
            Name: name.into(),
            ID: 1,
            Type: system_type,
            Length: if system_type == NVARCHAR { 40 } else { 8 },
            Precision: if system_type == DECIMAL { 10 } else { 0 },
            Scale: if system_type == DECIMAL { 2 } else { 0 },
            Nullable: true,
            Identity: false,
            Default: false,
            Primary: false,
            Indexed: false,
            Exact: true,
            writable: true,
        }
    }

    fn table() -> Table {
        let mut id = column("id", INT);
        (id.Primary, id.Indexed, id.Nullable) = (true, true, false);
        Table {
            ID: 7,
            Created: "c".into(),
            Modified: "m".into(),
            Columns: vec![
                id,
                column("name", NVARCHAR),
                column("price", DECIMAL),
                column("on", BIT),
                column("rv", ROWVERSION),
                Column { Exact: false, ..column("at", 42) },
            ],
        }
    }

    fn statement(sql: &str) -> Statement {
        crate::sql_write::parse(sql, crate::sql_write::Dialect::SqlServer).expect(sql)
    }

    #[test]
    fn parses_t_sql_names_and_unicode_text() {
        let parsed = statement("UPDATE [dbo].[Odd]]Name] SET [name] = N'it''s' WHERE Id = 5;");
        assert_eq!((parsed.object.schema.as_str(), parsed.object.name.as_str()), ("dbo", "Odd]Name"));
        assert_eq!(parsed.assignments[0].raw, Literal::Value(Raw::Text("it's".into())));
        assert_eq!(parsed.predicates[0].name, "Id");
        for refused in [
            "UPDATE \"dbo\".t SET a = 1 WHERE b = 2",
            "DELETE FROM [dbo.t WHERE a = 1",
            "DELETE FROM dbo.t WHERE a = X'00'",
            "DELETE FROM dbo.t WHERE a = 0x00",
        ] {
            assert!(crate::sql_write::parse(refused, crate::sql_write::Dialect::SqlServer).is_none(), "{refused}");
        }
    }

    #[test]
    fn compiles_converted_parameters() {
        let compiled = compile(&statement("UPDATE dbo.t SET name = N'x', price = 5, [on] = 1 WHERE id = 3"), &table()).unwrap();
        assert_eq!(
            compiled.statement,
            "UPDATE [dbo].[t] SET [name]=CONVERT(nvarchar(20),@p1),[price]=CONVERT(decimal(10,2),@p2),[on]=CONVERT(bit,@p3) WHERE [id]=CONVERT(int,@p4)"
        );
        assert_eq!(compiled.filter, " WHERE [id]=CONVERT(int,@p1)");
        assert!(matches!(&compiled.args[1], Bound::Text(text) if text == "5.00"));
        let insert = compile(&statement("INSERT INTO dbo.t (id, name) VALUES (9, NULL)"), &table()).unwrap();
        assert_eq!(insert.statement, "INSERT INTO [dbo].[t] ([id],[name]) VALUES (CONVERT(int,@p1),CONVERT(nvarchar(20),@p2))");
        assert_eq!(insert.filter, " WHERE [id]=CONVERT(int,@p1)");
        let delete = compile(&statement("DELETE FROM dbo.t WHERE name IS NULL AND id = 2"), &table()).unwrap();
        assert_eq!(delete.statement, "DELETE FROM [dbo].[t] WHERE [name] IS NULL AND [id]=CONVERT(int,@p1)");
    }

    #[test]
    fn refuses_what_it_cannot_write_exactly() {
        let refused = |sql: &str| compile(&statement(sql), &table()).err();
        assert_eq!(refused("UPDATE dbo.t SET id = 4 WHERE id = 3"), Some(Stop::UnsupportedTarget));
        assert_eq!(refused("UPDATE dbo.t SET rv = 1 WHERE id = 3"), Some(Stop::UnsupportedTarget));
        assert_eq!(refused("UPDATE dbo.t SET missing = 1 WHERE id = 3"), Some(Stop::UnsupportedTarget));
        assert_eq!(refused("INSERT INTO dbo.t (name) VALUES (N'x')"), Some(Stop::UnsupportedTarget));
        assert_eq!(refused("UPDATE dbo.t SET price = 1.005 WHERE id = 3"), Some(Stop::UnsupportedSql));
        assert_eq!(refused("UPDATE dbo.t SET price = 123456789 WHERE id = 3"), Some(Stop::UnsupportedSql));
        assert_eq!(refused("UPDATE dbo.t SET name = 5 WHERE id = 3"), Some(Stop::UnsupportedSql));
        assert_eq!(refused(&format!("UPDATE dbo.t SET name = N'{}' WHERE id = 3", "x".repeat(21))), Some(Stop::UnsupportedSql));
        assert_eq!(refused("UPDATE dbo.t SET name = N'x' WHERE id = 3000000000"), Some(Stop::UnsupportedSql));
        assert_eq!(refused("UPDATE dbo.t SET [on] = 2 WHERE id = 3"), Some(Stop::UnsupportedSql));
        assert_eq!(refused("DELETE FROM dbo.t WHERE rv = 1"), Some(Stop::UnsupportedTarget));
        // A column only fingerprinted is neither assigned nor compared, but may be tested for NULL.
        assert_eq!(refused("UPDATE dbo.t SET at = NULL WHERE id = 3"), Some(Stop::UnsupportedTarget));
        assert_eq!(refused("DELETE FROM dbo.t WHERE at = N'2026-01-01'"), Some(Stop::UnsupportedTarget));
        assert_eq!(refused("DELETE FROM dbo.t WHERE at IS NULL AND id = 3"), None);
        assert_eq!(table().Columns[5].witness(), "HASHBYTES('SHA2_256',CONVERT(varbinary(max),[at]))");
    }

    #[test]
    fn writes_decimals_without_rounding() {
        assert_eq!(decimal_text("5", 10, 2).as_deref(), Some("5.00"));
        assert_eq!(decimal_text("-0.10", 10, 2).as_deref(), Some("-0.10"));
        assert_eq!(decimal_text("-0", 10, 2).as_deref(), Some("0.00"));
        assert_eq!(decimal_text("007.5", 3, 1).as_deref(), Some("7.5"));
        assert_eq!(decimal_text("12", 3, 0).as_deref(), Some("12"));
        assert_eq!(decimal_text("1.25", 10, 1), None);
        assert_eq!(decimal_text("1e3", 10, 2), None);
        assert_eq!(decimal_text("1000", 5, 2), None);
    }
}
