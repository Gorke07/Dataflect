//! `native-data-scan` and `native-data-probe` (`native_data_scan.go`, `native_data_probe.go`, `native_data_key.go`):
//! the rows of a table in primary-key order a page at a time, and the current revision of chosen rows, both by an
//! integer primary key with an ordered index; on PostgreSQL the key may also hold UUIDs, on MySQL unsigned integers.

use std::cmp::Ordering;
use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use crate::browse::Object;
use crate::data::{self, Client, DataColumn, DataIssue, LayoutSource};
use crate::postgres;
use crate::source::Source;

/// The rows a scan page may hold (`nativeDataScanMaxRows`).
const MAX_PAGE_ROWS: i64 = 1024;
/// The parts a key may have (`nativeDataScanMaxKey`).
pub(crate) const MAX_KEY_PARTS: usize = 16;
/// The reply a scan may produce (`nativeDataScanOutputLimit`).
const OUTPUT_LIMIT: usize = 4 << 20;
/// The keys a probe may ask for (`nativeDataTransferMaxRows`).
const MAX_PROBE_KEYS: usize = 50;

/// One part of a primary key (`nativeDataKeyPart`): a signed integer, a canonical UUID (PostgreSQL) or an unsigned
/// 64-bit integer (MySQL).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyPart {
    Integer(i64),
    Uuid(String),
    Unsigned(u64),
}

impl Serialize for KeyPart {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        match self {
            Self::Integer(number) => serializer.serialize_i64(*number),
            Self::Uuid(uuid) => {
                let mut part = serializer.serialize_struct("uuid", 1)?;
                part.serialize_field("uuid", uuid)?;
                part.end()
            }
            Self::Unsigned(number) => {
                let mut part = serializer.serialize_struct("unsigned", 1)?;
                part.serialize_field("unsigned", &number.to_string())?;
                part.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for KeyPart {
    /// An integer, or an object with exactly one of `uuid` (canonical) and `unsigned` (decimal without a leading
    /// zero), as `nativeDataKeyPart.UnmarshalJSON` takes it.
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let invalid = || serde::de::Error::custom("Invalid indexed primary key component.");
        match serde_json::Value::deserialize(deserializer)? {
            serde_json::Value::Number(number) => number.as_i64().map(Self::Integer).ok_or_else(invalid),
            serde_json::Value::Object(fields) if fields.len() == 1 => match fields.into_iter().next() {
                Some((name, serde_json::Value::String(uuid))) if name == "uuid" && canonical_uuid(&uuid) => Ok(Self::Uuid(uuid)),
                Some((name, serde_json::Value::String(text))) if name == "unsigned" => match text.parse::<u64>() {
                    Ok(number) if number.to_string() == text => Ok(Self::Unsigned(number)),
                    _ => Err(invalid()),
                },
                _ => Err(invalid()),
            },
            _ => Err(invalid()),
        }
    }
}

/// A primary key (`nativeDataKey`).
pub type Key = Vec<KeyPart>;

/// `canonicalNativeDataUUID`: lower-case hexadecimal in the hyphenated layout.
pub(crate) fn canonical_uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte),
        })
}

/// `validNativeTransferDigest`.
fn valid_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// `validNativeTransferTable`.
fn valid_table(object: &Object) -> bool {
    object.kind == "table" && data::valid_identifier(&object.schema) && data::valid_identifier(&object.name)
}

/// `sameShape`: the same number of parts, each of the same type.
pub(crate) fn same_shape(left: &Key, right: &Key) -> bool {
    left.len() == right.len() && left.iter().zip(right).all(|(a, b)| std::mem::discriminant(a) == std::mem::discriminant(b))
}

/// `supportsEngine`: UUID parts only on PostgreSQL, unsigned ones only on MySQL. SQL Server keys are integers only:
/// its uniqueidentifier orders by bytes, not by its text, and its unsigned integers are not a part kind.
pub(crate) fn supports(key: &Key, engine: &str) -> bool {
    key.iter().all(|part| match part {
        KeyPart::Uuid(_) => engine == "postgres",
        KeyPart::Unsigned(_) => engine == "mysql",
        KeyPart::Integer(_) => true,
    })
}

/// `compareNativeDataKeys`: part by part, then by length.
fn compare(left: &Key, right: &Key) -> Ordering {
    for (a, b) in left.iter().zip(right) {
        let order = match (a, b) {
            (KeyPart::Uuid(a), b) => a.as_str().cmp(uuid_text(b)),
            (a, KeyPart::Uuid(b)) => uuid_text(a).cmp(b.as_str()),
            (KeyPart::Unsigned(a), b) => a.cmp(&unsigned(b)),
            (a, KeyPart::Unsigned(b)) => unsigned(a).cmp(b),
            (KeyPart::Integer(a), KeyPart::Integer(b)) => a.cmp(b),
        };
        if order != Ordering::Equal {
            return order;
        }
    }
    left.len().cmp(&right.len())
}

/// The UUID text Go compares a part by, empty for an integer.
fn uuid_text(part: &KeyPart) -> &str {
    match part {
        KeyPart::Uuid(uuid) => uuid,
        _ => "",
    }
}

/// The unsigned value Go compares a part by, zero for a signed one.
fn unsigned(part: &KeyPart) -> u64 {
    match part {
        KeyPart::Unsigned(number) => *number,
        _ => 0,
    }
}

/// `identity`: the key digests joined, as the walk computes them from the row.
pub(crate) fn identity(key: &Key) -> String {
    key.iter()
        .map(|part| match part {
            KeyPart::Uuid(uuid) => data::digest("uuid", uuid.as_bytes()),
            KeyPart::Unsigned(number) => data::digest("integer", number.to_string().as_bytes()),
            KeyPart::Integer(number) => data::digest("integer", number.to_string().as_bytes()),
        })
        .collect()
}

/// The range a key column's values take (`nativeDataKeyBounds`).
#[derive(Clone, Copy)]
pub(crate) enum Bound {
    Integer {
        min: i64,
        max: i64,
    },
    Uuid,
    /// MySQL's `bigint unsigned`, whose values are unsigned key parts.
    Unsigned,
}

/// `nativeDataScanKeyBounds` for MySQL: the range of an integer column spelled `tinyint` to `bigint`, with an optional
/// display width and `unsigned`.
pub(crate) fn mysql_bound(field: &DataColumn) -> Option<Bound> {
    if field.kind != "integer" {
        return None;
    }
    let (spelling, unsigned) = match field.data_type.strip_suffix(" unsigned") {
        Some(spelling) => (spelling, true),
        None => (field.data_type.as_str(), false),
    };
    let spelling = match spelling.split_once('(') {
        Some((name, width)) => {
            crate::mysql_schema::type_number(width.strip_suffix(')')?, 1, 255)?;
            name
        }
        None => spelling,
    };
    let bits = match spelling {
        "tinyint" => 8,
        "smallint" => 16,
        "mediumint" => 24,
        "int" => 32,
        "bigint" => 64,
        _ => return None,
    };
    Some(match (unsigned, bits) {
        (true, 64) => Bound::Unsigned,
        (true, _) => Bound::Integer { min: 0, max: (1 << bits) - 1 },
        (false, _) => {
            let max = i64::MAX >> (64 - bits);
            Bound::Integer { min: -max - 1, max }
        }
    })
}

/// `nativeDataKeyFields`: the key's column names and ranges. PostgreSQL keys are `smallint`, `integer`, `bigint` or
/// `uuid` columns; MySQL keys are integer columns.
pub(crate) fn key_fields(columns: &[DataColumn], primary: &[usize]) -> Result<(Vec<String>, Vec<Bound>), DataIssue> {
    engine_key_fields(columns, primary, false)
}

pub(crate) fn engine_key_fields(columns: &[DataColumn], primary: &[usize], mysql: bool) -> Result<(Vec<String>, Vec<Bound>), DataIssue> {
    if primary.is_empty() || primary.len() > MAX_KEY_PARTS {
        return Err(DataIssue::UnsupportedKey);
    }
    let mut names = Vec::with_capacity(primary.len());
    let mut bounds = Vec::with_capacity(primary.len());
    for &position in primary {
        let field = &columns[position];
        names.push(field.name.clone());
        if mysql {
            bounds.push(mysql_bound(field).ok_or(DataIssue::UnsupportedKey)?);
            continue;
        }
        bounds.push(match (field.kind, field.data_type.as_str()) {
            ("uuid", "uuid") => Bound::Uuid,
            ("integer", "smallint") => Bound::Integer { min: i64::from(i16::MIN), max: i64::from(i16::MAX) },
            ("integer", "integer") => Bound::Integer { min: i64::from(i32::MIN), max: i64::from(i32::MAX) },
            ("integer", "bigint") => Bound::Integer { min: i64::MIN, max: i64::MAX },
            _ => return Err(DataIssue::UnsupportedKey),
        });
    }
    Ok((names, bounds))
}

/// `nativeDataScanKeyFits`.
pub(crate) fn fits(key: &Key, bounds: &[Bound]) -> bool {
    key.len() == bounds.len()
        && key.iter().zip(bounds).all(|(part, bound)| match (part, bound) {
            (KeyPart::Uuid(uuid), Bound::Uuid) => canonical_uuid(uuid),
            (KeyPart::Integer(number), Bound::Integer { min, max }) => min <= number && number <= max,
            (KeyPart::Unsigned(_), Bound::Unsigned) => true,
            _ => false,
        })
}

/// `nativeDataReadKeyPart`: a key part from the server's text value.
fn read_part(value: Option<String>, bound: Bound) -> Option<KeyPart> {
    let value = value?;
    match bound {
        Bound::Uuid => canonical_uuid(&value).then_some(KeyPart::Uuid(value)),
        Bound::Integer { min, max } => value.parse::<i64>().ok().filter(|number| min <= *number && *number <= max).map(KeyPart::Integer),
        Bound::Unsigned => value.parse::<u64>().ok().map(KeyPart::Unsigned),
    }
}

/// `nativeDataReadKeyPart` for a value of MySQL's binary protocol: an integer, or the text go-sql-driver gives an
/// unsigned value beyond `int64`.
fn read_value_part(value: &crate::mysql::Value, bound: Bound) -> Option<KeyPart> {
    use crate::mysql::Value;
    match (value, bound) {
        (Value::Int(number), Bound::Integer { min, max }) => (min <= *number && *number <= max).then_some(KeyPart::Integer(*number)),
        (Value::Int(number), Bound::Unsigned) => u64::try_from(*number).ok().map(KeyPart::Unsigned),
        (Value::Bytes(bytes), _) => read_part(String::from_utf8(bytes.clone()).ok(), bound),
        _ => None,
    }
}

/// `verifyPostgresNativeScanIndex`: the primary key is a valid, standard ascending btree over its columns' own types.
pub(crate) async fn verify_index(client: &Client, object: &Object, parts: usize) -> Result<(), DataIssue> {
    const QUERY: &str = "SELECT count(*)=$3 AND COALESCE(bool_and(
		am.amname='btree' AND op.opcdefault AND op.opcintype=a.atttypid AND a.atttypid IN (
			'pg_catalog.int2'::pg_catalog.regtype,'pg_catalog.int4'::pg_catalog.regtype,
			'pg_catalog.int8'::pg_catalog.regtype,'pg_catalog.uuid'::pg_catalog.regtype
		) AND
		op.opcnamespace='pg_catalog'::pg_catalog.regnamespace AND i.indoption[(k.pos-1)::int]=0
	),false)
	FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class t ON t.oid=i.indrelid
	JOIN pg_catalog.pg_namespace n ON n.oid=t.relnamespace
	JOIN pg_catalog.pg_class ix ON ix.oid=i.indexrelid
	JOIN pg_catalog.pg_am am ON am.oid=ix.relam
	CROSS JOIN LATERAL pg_catalog.unnest(i.indkey) WITH ORDINALITY k(attnum,pos)
	JOIN pg_catalog.pg_attribute a ON a.attrelid=t.oid AND a.attnum=k.attnum
	JOIN pg_catalog.pg_opclass op ON op.oid=i.indclass[(k.pos-1)::int]
	WHERE n.nspname=$1 AND t.relname=$2 AND i.indisprimary AND i.indisvalid AND i.indisready
	  AND i.indislive AND i.indisunique AND k.pos<=i.indnkeyatts";
    let parts = parts.to_string();
    let (_, rows) = data::raw_rows(client, QUERY, &[&object.schema, &object.name, &parts]).await.map_err(data::unavailable)?;
    match rows.first().and_then(|row| data::raw(row, 0)) {
        Some([1]) => Ok(()),
        Some([0]) => Err(DataIssue::UnsupportedKey),
        _ => Err(DataIssue::TargetUnavailable),
    }
}

/// Bind parameters as `dataBindings` adds them: numbered text for PostgreSQL, typed `?` values for MySQL.
struct Binds {
    mysql: bool,
    text: Vec<String>,
    typed: Vec<crate::parameters::Typed>,
}

impl Binds {
    fn new(mysql: bool) -> Self {
        Self { mysql, text: Vec::new(), typed: Vec::new() }
    }

    fn add(&mut self, text: String, typed: crate::parameters::Typed) -> String {
        if self.mysql {
            self.typed.push(typed);
            return "?".into();
        }
        self.text.push(text);
        format!("${}", self.text.len())
    }

    fn integer(&mut self, number: i64) -> String {
        self.add(number.to_string(), crate::parameters::Typed::Integer(number))
    }

    /// `bind` for a key part: a UUID stays a text parameter cast at the column, so the index is used; an unsigned
    /// part keeps the binary protocol's unsigned flag.
    fn part(&mut self, part: &KeyPart) -> String {
        use crate::parameters::Typed;
        match part {
            KeyPart::Uuid(uuid) => format!("{}::pg_catalog.text::pg_catalog.uuid", self.add(uuid.clone(), Typed::Text(uuid.clone()))),
            KeyPart::Integer(number) => self.integer(*number),
            KeyPart::Unsigned(number) => self.add(number.to_string(), Typed::Unsigned(*number)),
        }
    }

    fn params(&self) -> Vec<Option<&str>> {
        self.text.iter().map(|value| Some(value.as_str())).collect()
    }
}

/// `nativeDataScanBound`: the keys past `values` by `compare`, and by `last` at the final part. PostgreSQL compares
/// rows; MySQL and MariaDB use the primary index fully only for prefix equalities ending in one inequality.
fn scan_bound(binds: &mut Binds, keys: &[String], values: &Key, compare: &str, last: &str) -> String {
    if keys.len() == 1 {
        return format!("{}{last}{}", keys[0], binds.part(&values[0]));
    }
    if !binds.mysql {
        let params: Vec<String> = values.iter().map(|part| binds.part(part)).collect();
        return format!("({}){last}({})", keys.join(","), params.join(","));
    }
    let mut terms = Vec::with_capacity(keys.len());
    for (index, name) in keys.iter().enumerate() {
        let mut prefix: Vec<String> = (0..index).map(|earlier| format!("{}={}", keys[earlier], binds.part(&values[earlier]))).collect();
        let operator = if index == keys.len() - 1 { last } else { compare };
        prefix.push(format!("{name}{operator}{}", binds.part(&values[index])));
        terms.push(format!("({})", prefix.join(" AND ")));
    }
    format!("({})", terms.join(" OR "))
}

/// The engine's `nativeDataSelect`, and on MySQL the primary index the key order needs (`nativeMySQLScanIndex`).
fn select(mysql: bool, object: &Object, columns: &[DataColumn]) -> String {
    if mysql { format!("{} FORCE INDEX (`PRIMARY`)", crate::mysql_data::select(object, columns)) } else { data::select(object, columns) }
}

/// The quoted key columns.
fn quoted(mysql: bool, names: &[String]) -> Vec<String> {
    names.iter().map(|name| if mysql { crate::mysql::quote(name) } else { data::quote(name) }).collect()
}

/// `nativeDataKeyLookup`: the rows with the given keys, at most one more than asked for.
fn lookup_statement(binds: &mut Binds, object: &Object, columns: &[DataColumn], names: &[String], selected: &[Key], lock: bool) -> String {
    let keys = quoted(binds.mysql, names);
    let matches: Vec<String> = selected
        .iter()
        .map(|key| {
            let parts: Vec<String> = keys.iter().zip(key).map(|(name, part)| format!("{name}={}", binds.part(part))).collect();
            format!("({})", parts.join(" AND "))
        })
        .collect();
    let limit = binds.integer(selected.len() as i64 + 1);
    let mut statement = format!("{} WHERE {} LIMIT {limit}", select(binds.mysql, object, columns), matches.join(" OR "));
    if lock {
        statement.push_str(" FOR UPDATE");
    }
    statement
}

/// `nativeDataKeyLookup` for MySQL, and the statement's arguments.
pub(crate) fn mysql_key_lookup(
    object: &Object,
    columns: &[DataColumn],
    names: &[String],
    selected: &[Key],
    lock: bool,
) -> (String, Vec<crate::parameters::Typed>) {
    let mut binds = Binds::new(true);
    let statement = lookup_statement(&mut binds, object, columns, names, selected, lock);
    (statement, binds.typed)
}

/// `nativeDataKeyLookup` for PostgreSQL, and the statement's parameters.
pub(crate) fn key_lookup(object: &Object, columns: &[DataColumn], names: &[String], selected: &[Key], lock: bool) -> (String, Vec<String>) {
    let mut binds = Binds::new(false);
    let statement = lookup_statement(&mut binds, object, columns, names, selected, lock);
    (statement, binds.text)
}

/// `nativeDataScanStatement`: the page's rows after `after` through `through` in key order, one more than the page.
fn scan_statement(binds: &mut Binds, object: &Object, columns: &[DataColumn], keys: &[String], after: Option<&Key>, through: &Key, limit: i64) -> String {
    let mut conditions = Vec::new();
    if let Some(after) = after {
        conditions.push(scan_bound(binds, keys, after, ">", ">"));
    }
    conditions.push(scan_bound(binds, keys, through, "<", "<="));
    let limit = binds.integer(limit + 1);
    format!("{} WHERE {} ORDER BY {} LIMIT {limit}", select(binds.mysql, object, columns), conditions.join(" AND "), keys.join(","))
}

/// The scan request (`nativeDataScanRequest`): the page size, and after the first page the range still to read and
/// the shape it was read with.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScanInput {
    limit: i64,
    #[serde(default)]
    after: Option<Key>,
    #[serde(default)]
    through: Option<Key>,
    #[serde(default)]
    shape: Option<String>,
}

impl ScanInput {
    /// The request decodes in Go: either all of the cursor or none of it, each key one to sixteen parts and the shape
    /// a digest. Anything else is left to the Go build.
    pub fn decodes(&self) -> bool {
        match (&self.after, &self.through, &self.shape) {
            (None, None, None) => true,
            (Some(after), Some(through), Some(shape)) => {
                (1..=MAX_KEY_PARTS).contains(&after.len()) && (1..=MAX_KEY_PARTS).contains(&through.len()) && valid_digest(shape)
            }
            _ => false,
        }
    }

    /// `validNativeDataScan` for the scan's own fields.
    fn valid(&self, engine: &str) -> bool {
        if !(1..=MAX_PAGE_ROWS).contains(&self.limit) {
            return false;
        }
        match (&self.after, &self.through, &self.shape) {
            (None, None, None) => true,
            (Some(after), Some(through), Some(shape)) => {
                same_shape(after, through) && supports(after, engine) && compare(after, through) == Ordering::Less && valid_digest(shape)
            }
            _ => false,
        }
    }
}

/// `nativeDataScan`.
#[derive(Debug, Serialize)]
pub struct Scan {
    columns: Vec<DataColumn>,
    shape: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    layout_revision: String,
    through: Option<Key>,
    has_more: bool,
    rows: Vec<ScanRow>,
}

#[derive(Debug, Serialize)]
struct ScanRow {
    key: Key,
    revision: String,
}

#[derive(Serialize)]
struct ScanReply<'a> {
    native_data_scan: &'a Scan,
}

/// The digest of the table's columns as this connection reads them (`migrationHash` of the scan shape).
fn shape(source: &Source, object: &Object, columns: &[DataColumn]) -> Result<String, DataIssue> {
    #[derive(Serialize)]
    #[allow(non_snake_case)]
    struct Shape<'a> {
        Version: i64,
        Source: LayoutSource<'a>,
        Object: &'a Object,
        Columns: &'a [DataColumn],
    }
    use sha2::Digest;
    let encoded = crate::json::go_encode(&Shape { Version: 1, Source: LayoutSource::of(source, source.read_only), Object: object, Columns: columns })
        .map_err(|_| DataIssue::Failed)?;
    Ok(sha2::Sha256::digest(encoded.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect())
}

/// The page as the walk fills it: each key must follow the last and stay within `through`, and one row past the
/// page only marks that more follow.
struct PageFill<'a> {
    page: &'a mut Scan,
    last: Option<Key>,
    through: Key,
    size: usize,
}

impl PageFill<'_> {
    fn accept(&mut self, key: Key, revision: String) -> Result<(), DataIssue> {
        if self.last.as_ref().is_some_and(|last| compare(last, &key) != Ordering::Less)
            || compare(&key, &self.through) == Ordering::Greater
            || self.page.has_more
        {
            return Err(DataIssue::UnsupportedKey);
        }
        self.last = Some(key.clone());
        if self.page.rows.len() == self.size {
            self.page.has_more = true;
        } else {
            self.page.rows.push(ScanRow { key, revision });
        }
        Ok(())
    }
}

/// The first page of a table that fits on it must end at the high-water key it was read through.
fn first_page_complete(input: &ScanInput, page: &Scan) -> Result<(), DataIssue> {
    if input.after.is_none()
        && let Some(through) = &page.through
        && !page.has_more
        && page.rows.last().is_none_or(|row| row.key != *through)
    {
        return Err(DataIssue::UnsupportedKey);
    }
    Ok(())
}

/// The range to read: from the table's high-water key for a first page, else the request's, which must fit the key.
fn checked_range(input: &ScanInput, high_water: Option<Key>, bounds: &[Bound]) -> Result<Option<Key>, DataIssue> {
    match &input.after {
        None => {
            if high_water.as_ref().is_some_and(|through| !fits(through, bounds)) {
                return Err(DataIssue::UnsupportedKey);
            }
            Ok(high_water)
        }
        Some(after) => {
            if !fits(after, bounds) || !input.through.as_ref().is_some_and(|through| fits(through, bounds)) {
                return Err(DataIssue::InvalidRequest);
            }
            Ok(input.through.clone())
        }
    }
}

/// The inventory of a continued scan whose table no longer has a usable key or types is `stale`.
fn scan_inventory_issue(input: &ScanInput, issue: DataIssue) -> DataIssue {
    match issue {
        DataIssue::UnsupportedKey | DataIssue::UnsupportedType | DataIssue::Limit if input.shape.is_some() => DataIssue::Stale,
        issue => issue,
    }
}

/// `native-data-scan` for a table of a read-only PostgreSQL, MySQL or SQL Server connection.
pub async fn scan(source: &Source, object: &Object, input: &ScanInput) -> Result<Scan, DataIssue> {
    if !valid_table(object) || !input.valid(&source.engine) {
        return Err(DataIssue::InvalidRequest);
    }
    let page = match source.engine.as_str() {
        "mysql" => scan_mysql(source, object, input).await?,
        "sqlserver" => scan_sqlserver(source, object, input).await?,
        _ => scan_postgres(source, object, input).await?,
    };
    if crate::json::go_encoded_len(&ScanReply { native_data_scan: &page }) > OUTPUT_LIMIT {
        return Err(DataIssue::Limit);
    }
    Ok(page)
}

async fn scan_postgres(source: &Source, object: &Object, input: &ScanInput) -> Result<Scan, DataIssue> {
    postgres::settings(source).map_err(|_| DataIssue::TargetUnavailable)?;
    postgres::with_session(source, data::BUDGET, async |session| {
        let client = &session.client;
        client.batch_execute("begin isolation level repeatable read read only").await.map_err(data::unavailable)?;
        let (columns, primary) = data::inventory(client, object)
            .await
            .and_then(|(catalog, key)| data::data_columns(&catalog, &key, false))
            .map_err(|issue| scan_inventory_issue(input, issue))?;
        let shape = shape(source, object, &columns)?;
        if input.shape.as_ref().is_some_and(|expected| *expected != shape) {
            return Err(DataIssue::Stale);
        }
        let (names, bounds) = key_fields(&columns, &primary)?;
        verify_index(client, object, names.len()).await?;
        let keys = quoted(false, &names);
        let high_water = if input.after.is_none() { high_water(client, object, &keys, &bounds).await? } else { None };
        let through = checked_range(input, high_water, &bounds)?;
        let mut page = Scan { columns: columns.clone(), shape, layout_revision: String::new(), through: through.clone(), has_more: false, rows: Vec::new() };
        if let Some(through) = through {
            let mut binds = Binds::new(false);
            let statement = scan_statement(&mut binds, object, &columns, &keys, input.after.as_ref(), &through, input.limit);
            let size = usize::try_from(input.limit).unwrap_or_default();
            let mut fill = PageFill { page: &mut page, last: input.after.clone(), through, size };
            data::walk(client, &statement, &binds.params(), &columns, &primary, &mut |_, row, values| {
                let mut key = Vec::with_capacity(primary.len());
                for (index, &position) in primary.iter().enumerate() {
                    key.push(read_part(data::text(values, position), bounds[index]).ok_or(DataIssue::UnsupportedKey)?);
                }
                fill.accept(key, row.revision)
            })
            .await?;
        }
        first_page_complete(input, &page)?;
        if input.after.is_none() {
            // Optional evidence for a later transfer, from the same snapshot; unreadable metadata leaves it out.
            page.layout_revision = data::layout(client, source, object, &columns).await.unwrap_or_default();
        }
        client.batch_execute("rollback").await.map_err(|_| DataIssue::Failed)?;
        Ok(page)
    })
    .await
}

async fn scan_mysql(source: &Source, object: &Object, input: &ScanInput) -> Result<Scan, DataIssue> {
    use crate::mysql::Conn;
    let deadline = std::time::Instant::now() + data::BUDGET;
    crate::mysql::run_conn(source, data::BUDGET, deadline, true, async |conn: &mut Conn| {
        crate::mysql_catalog::begin_read_only(conn).await.map_err(begin_issue)?;
        // The inventory reads the ordered primary key the range proof needs, under the same metadata lock.
        let (columns, primary) = crate::mysql_data::inventory(conn, object, true)
            .await
            .and_then(|(catalog, key)| data::data_columns(&catalog, &key, true))
            .map_err(|issue| scan_inventory_issue(input, issue))?;
        let shape = shape(source, object, &columns)?;
        if input.shape.as_ref().is_some_and(|expected| *expected != shape) {
            return Err(DataIssue::Stale);
        }
        let (names, bounds) = engine_key_fields(&columns, &primary, true)?;
        let keys = quoted(true, &names);
        let high_water = if input.after.is_none() { mysql_high_water(conn, object, &keys, &bounds).await? } else { None };
        let through = checked_range(input, high_water, &bounds)?;
        let mut page = Scan { columns: columns.clone(), shape, layout_revision: String::new(), through: through.clone(), has_more: false, rows: Vec::new() };
        if let Some(through) = through {
            let mut binds = Binds::new(true);
            let statement = scan_statement(&mut binds, object, &columns, &keys, input.after.as_ref(), &through, input.limit);
            let size = usize::try_from(input.limit).unwrap_or_default();
            let mut fill = PageFill { page: &mut page, last: input.after.clone(), through, size };
            crate::mysql_data::walk(conn, &statement, &binds.typed, &columns, &primary, &mut |_, row, values| {
                let mut key = Vec::with_capacity(primary.len());
                for (index, &position) in primary.iter().enumerate() {
                    key.push(read_value_part(&values[position], bounds[index]).ok_or(DataIssue::UnsupportedKey)?);
                }
                fill.accept(key, row.revision)
            })
            .await?;
        }
        first_page_complete(input, &page)?;
        if input.after.is_none() {
            page.layout_revision = crate::mysql_data::layout(conn, source, object, &columns).await.unwrap_or_default();
        }
        conn.exec("ROLLBACK").await.map_err(DataIssue::from)?;
        Ok(page)
    })
    .await
}

/// A failure to begin the transaction is `target_unavailable`, unless the budget ran out.
fn begin_issue(error: crate::mysql::Error) -> DataIssue {
    if error == crate::mysql::Error::Timeout { DataIssue::Cancelled } else { DataIssue::TargetUnavailable }
}

/// `nativeDataScanHighWater`: the last key in index order, or none for an empty table.
async fn high_water(client: &Client, object: &Object, keys: &[String], bounds: &[Bound]) -> Result<Option<Key>, DataIssue> {
    let descending: Vec<String> = keys.iter().map(|key| format!("{key} DESC")).collect();
    let statement = format!("SELECT {} FROM ONLY {} ORDER BY {} LIMIT 1", keys.join(","), data::qualified(object), descending.join(","));
    let (_, rows) = data::raw_rows(client, &statement, &[]).await.map_err(data::unavailable)?;
    let Some(row) = rows.first() else { return Ok(None) };
    let mut key = Vec::with_capacity(bounds.len());
    for (index, &bound) in bounds.iter().enumerate() {
        key.push(read_part(data::text(row, index), bound).ok_or(DataIssue::UnsupportedKey)?);
    }
    Ok(Some(key))
}

/// `nativeDataScanHighWater` for MySQL, through the primary index.
async fn mysql_high_water(conn: &mut crate::mysql::Conn, object: &Object, keys: &[String], bounds: &[Bound]) -> Result<Option<Key>, DataIssue> {
    let descending: Vec<String> = keys.iter().map(|key| format!("{key} DESC")).collect();
    let statement =
        format!("SELECT {} FROM {} FORCE INDEX (`PRIMARY`) ORDER BY {} LIMIT 1", keys.join(","), crate::mysql_catalog::qualified(object), descending.join(","));
    let (rows, _) = crate::mysql::catalog_rows(conn, &statement, &[], 1).await.map_err(|_| DataIssue::TargetUnavailable)?;
    let Some(row) = rows.into_iter().next() else { return Ok(None) };
    let mut key = Vec::with_capacity(bounds.len());
    for (value, &bound) in row.into_iter().zip(bounds) {
        key.push(read_part(value, bound).ok_or(DataIssue::UnsupportedKey)?);
    }
    Ok(Some(key))
}

/// The probe request (`nativeDataProbeRequest`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProbeInput {
    layout_revision: String,
    keys: Vec<Key>,
}

impl ProbeInput {
    /// The request decodes in Go: a digest and one to fifty keys of one to sixteen parts.
    pub fn decodes(&self) -> bool {
        valid_digest(&self.layout_revision)
            && (1..=MAX_PROBE_KEYS).contains(&self.keys.len())
            && self.keys.iter().all(|key| (1..=MAX_KEY_PARTS).contains(&key.len()))
    }

    /// `nativeDataProbeKeys`: keys of one shape the engine supports, each once, in the order asked.
    fn identities(&self, engine: &str) -> Option<Vec<String>> {
        let first = self.keys.first()?;
        let mut order = Vec::with_capacity(self.keys.len());
        for key in &self.keys {
            if !same_shape(key, first) || !supports(key, engine) {
                return None;
            }
            let identity = identity(key);
            if order.contains(&identity) {
                return None;
            }
            order.push(identity);
        }
        Some(order)
    }
}

/// `nativeDataProbe`.
#[derive(Debug, Serialize)]
pub struct Probe {
    revisions: Vec<Option<String>>,
}

/// `nativeTransferInventoryIssue` for a probe's layout: an oversized shape stays `limit`.
fn probe_layout_issue(issue: DataIssue) -> DataIssue {
    match issue {
        DataIssue::Limit | DataIssue::Conflict | DataIssue::InvalidRequest | DataIssue::Cancelled => issue,
        _ => DataIssue::TargetUnavailable,
    }
}

/// The inventory of a probed table that no longer has a usable key or types is `stale`.
fn probe_inventory_issue(issue: DataIssue) -> DataIssue {
    match issue {
        DataIssue::UnsupportedKey | DataIssue::UnsupportedType => DataIssue::Stale,
        issue => issue,
    }
}

/// `native-data-probe` for a table of a read-only PostgreSQL or MySQL connection.
pub async fn probe(source: &Source, object: &Object, input: &ProbeInput) -> Result<Probe, DataIssue> {
    let order = match input.identities(&source.engine) {
        Some(order) if valid_table(object) && valid_digest(&input.layout_revision) => order,
        _ => return Err(DataIssue::InvalidRequest),
    };
    let mut captured: HashMap<String, String> = HashMap::new();
    let mut capture = |identity: &str, revision: String| {
        if !order.iter().any(|wanted| wanted == identity) {
            return Err(DataIssue::Conflict);
        }
        captured.insert(identity.to_owned(), revision);
        Ok(())
    };
    match source.engine.as_str() {
        "mysql" => probe_mysql(source, object, input, &mut capture).await?,
        "sqlserver" => probe_sqlserver(source, object, input, &mut capture).await?,
        _ => probe_postgres(source, object, input, &mut capture).await?,
    }
    Ok(Probe { revisions: order.iter().map(|identity| captured.get(identity).cloned()).collect() })
}

type Capture<'a> = dyn FnMut(&str, String) -> Result<(), DataIssue> + 'a;

async fn probe_postgres(source: &Source, object: &Object, input: &ProbeInput, capture: &mut Capture<'_>) -> Result<(), DataIssue> {
    postgres::settings(source).map_err(|_| DataIssue::TargetUnavailable)?;
    postgres::with_session(source, data::BUDGET, async |session| {
        let client = &session.client;
        client.batch_execute("begin isolation level repeatable read read only").await.map_err(data::unavailable)?;
        let (columns, primary) =
            data::inventory(client, object).await.and_then(|(catalog, key)| data::data_columns(&catalog, &key, false)).map_err(probe_inventory_issue)?;
        let layout = data::layout(client, source, object, &columns).await.map_err(probe_layout_issue)?;
        if layout != input.layout_revision {
            return Err(DataIssue::Stale);
        }
        let (names, bounds) = key_fields(&columns, &primary)?;
        verify_index(client, object, names.len()).await?;
        if !input.keys.iter().all(|key| fits(key, &bounds)) {
            return Err(DataIssue::InvalidRequest);
        }
        let mut binds = Binds::new(false);
        let statement = lookup_statement(&mut binds, object, &columns, &names, &input.keys, false);
        data::walk(client, &statement, &binds.params(), &columns, &primary, &mut |identity, row, _| capture(identity, row.revision)).await?;
        client.batch_execute("rollback").await.map_err(|_| DataIssue::Failed)?;
        Ok(())
    })
    .await
}

async fn probe_mysql(source: &Source, object: &Object, input: &ProbeInput, capture: &mut Capture<'_>) -> Result<(), DataIssue> {
    use crate::mysql::Conn;
    let deadline = std::time::Instant::now() + data::BUDGET;
    crate::mysql::run_conn(source, data::BUDGET, deadline, true, async |conn: &mut Conn| {
        crate::mysql_catalog::begin_read_only(conn).await.map_err(begin_issue)?;
        let (columns, primary) = crate::mysql_data::inventory(conn, object, false)
            .await
            .and_then(|(catalog, key)| data::data_columns(&catalog, &key, true))
            .map_err(probe_inventory_issue)?;
        let layout = crate::mysql_data::layout(conn, source, object, &columns).await.map_err(probe_layout_issue)?;
        if layout != input.layout_revision {
            return Err(DataIssue::Stale);
        }
        // `nativeDataIndexedPrimary`: the lookup relies on the primary index being ordered by the key.
        let (names, bounds) = engine_key_fields(&columns, &primary, true)?;
        let ordered = crate::mysql_schema::primary_key(conn, object, true).await.map_err(|_| DataIssue::UnsupportedKey)?;
        if ordered != names {
            return Err(DataIssue::UnsupportedKey);
        }
        if !input.keys.iter().all(|key| fits(key, &bounds)) {
            return Err(DataIssue::InvalidRequest);
        }
        let mut binds = Binds::new(true);
        let statement = lookup_statement(&mut binds, object, &columns, &names, &input.keys, false);
        crate::mysql_data::walk(conn, &statement, &binds.typed, &columns, &primary, &mut |identity, row, _| capture(identity, row.revision)).await?;
        conn.exec("ROLLBACK").await.map_err(DataIssue::from)?;
        Ok(())
    })
    .await
}

/// The session of a SQL Server scan or probe: serializable, so the rows a page or a probe reads keep their state until
/// the transaction ends. Its range locks cover the keys read and the gaps between them, so writers outside the range
/// are not held up, as a table lock would hold them; schema stability makes DDL wait for the transaction.
const SQLSERVER_SESSION: &str =
    "SET XACT_ABORT ON; SET LOCK_TIMEOUT 4000; SET TEXTSIZE 2147483647; SET TRANSACTION ISOLATION LEVEL SERIALIZABLE; BEGIN TRANSACTION";

/// The bounds of a SQL Server key: one to sixteen integer columns, each spelled exactly as `tinyint` (0 to 255),
/// `smallint`, `int` or `bigint`. An alias type has another name and is refused, and a decimal, uuid or text key
/// would not compare as its digest does.
pub(crate) fn sqlserver_key_fields(columns: &[DataColumn], primary: &[usize]) -> Result<(Vec<String>, Vec<Bound>), DataIssue> {
    if primary.is_empty() || primary.len() > MAX_KEY_PARTS {
        return Err(DataIssue::UnsupportedKey);
    }
    let mut names = Vec::with_capacity(primary.len());
    let mut bounds = Vec::with_capacity(primary.len());
    for &position in primary {
        let field = &columns[position];
        bounds.push(match (field.kind, field.data_type.as_str()) {
            ("integer", "tinyint") => Bound::Integer { min: 0, max: i64::from(u8::MAX) },
            ("integer", "smallint") => Bound::Integer { min: i64::from(i16::MIN), max: i64::from(i16::MAX) },
            ("integer", "int") => Bound::Integer { min: i64::from(i32::MIN), max: i64::from(i32::MAX) },
            ("integer", "bigint") => Bound::Integer { min: i64::MIN, max: i64::MAX },
            _ => return Err(DataIssue::UnsupportedKey),
        });
        names.push(field.name.clone());
    }
    Ok((names, bounds))
}

/// The parameters of a key, named `prefix` and the part's index, for the statements of [`sqlserver_range`].
pub(crate) fn sqlserver_bind(prefix: &str, key: &Key) -> Vec<(String, i64)> {
    key.iter()
        .enumerate()
        .filter_map(|(index, part)| match part {
            KeyPart::Integer(number) => Some((format!("{prefix}{index}"), *number)),
            KeyPart::Uuid(_) | KeyPart::Unsigned(_) => None,
        })
        .collect()
}

/// The arguments of [`sqlserver_bind`] as the query takes them.
pub(crate) fn sqlserver_arguments(bound: &[(String, i64)]) -> Vec<(&str, crate::tds::Param<'_>)> {
    bound.iter().map(|(name, number)| (name.as_str(), crate::tds::Param::Int(*number))).collect()
}

/// The keys past `after` by `compare`, and by `last` at the final part. T-SQL has no row comparison, so there is one
/// term per part, with the parts before it equal, as MySQL writes it. Each part is compared as its column's own type,
/// so the index is used and no implicit conversion of the column happens.
fn sqlserver_range(keys: &[String], types: &[&str], prefix: &str, compare: &str, last: &str) -> String {
    let terms: Vec<String> = (0..keys.len())
        .map(|index| {
            let mut parts: Vec<String> = (0..index).map(|earlier| format!("{}=CONVERT({},@{prefix}{earlier})", keys[earlier], types[earlier])).collect();
            let operator = if index + 1 == keys.len() { last } else { compare };
            parts.push(format!("{}{operator}CONVERT({},@{prefix}{index})", keys[index], types[index]));
            format!("({})", parts.join(" AND "))
        })
        .collect();
    format!("({})", terms.join(" OR "))
}

/// The key of a row, from its key columns, when every part is an integer within its range.
pub(crate) fn sqlserver_key_of(primary: &[usize], values: &[crate::tds::Value], bounds: &[Bound]) -> Result<Key, DataIssue> {
    let key: Option<Key> = primary
        .iter()
        .map(|&position| match &values[position] {
            crate::tds::Value::Int(number) => Some(KeyPart::Integer(*number)),
            _ => None,
        })
        .collect();
    key.filter(|key| fits(key, bounds)).ok_or(DataIssue::UnsupportedKey)
}

/// The high-water key of a SQL Server table: its last key in key order, or none for an empty table.
async fn sqlserver_high_water(conn: &mut crate::tds::Conn, object: &Object, keys: &[String], bounds: &[Bound]) -> Result<Option<Key>, DataIssue> {
    let descending: Vec<String> = keys.iter().map(|key| format!("{key} DESC")).collect();
    let statement = format!(
        "SELECT TOP (1) {} FROM {}.{} ORDER BY {}",
        keys.join(","),
        crate::sqlserver::quote(&object.schema),
        crate::sqlserver::quote(&object.name),
        descending.join(",")
    );
    let (found, _) = crate::sqlserver::rows(conn, &statement, &[], 1).await.map_err(crate::sqlserver_data::unavailable)?;
    let Some(row) = found.first() else { return Ok(None) };
    let key: Option<Key> = row
        .iter()
        .map(|value| match value {
            crate::tds::Value::Int(number) => Some(KeyPart::Integer(*number)),
            _ => None,
        })
        .collect();
    key.filter(|key| key.len() == bounds.len() && fits(key, bounds)).map(Some).ok_or(DataIssue::UnsupportedKey)
}

/// The scan page of a SQL Server table on a verified session, in one serializable transaction. The rows, the layout
/// and the high-water key describe one state, and a continued page reads the range its first page fixed.
async fn sqlserver_scan_page(conn: &mut crate::tds::Conn, source: &Source, object: &Object, input: &ScanInput) -> Result<Scan, DataIssue> {
    use crate::sqlserver_data;
    sqlserver_data::exec(conn, SQLSERVER_SESSION).await.map_err(sqlserver_data::unavailable)?;
    // The first statement takes schema stability on the table, which DDL waits for until the transaction ends.
    let pin = format!("SELECT TOP (1) 1 FROM {}.{}", crate::sqlserver::quote(&object.schema), crate::sqlserver::quote(&object.name));
    sqlserver_data::exec(conn, &pin).await.map_err(sqlserver_data::unavailable)?;
    let table = sqlserver_data::read_table(conn, object).await?;
    let catalog = sqlserver_data::read_columns(conn, &table).await?;
    let (columns, primary, reads) = sqlserver_data::shape(&catalog).map_err(|issue| scan_inventory_issue(input, issue))?;
    let shape = shape(source, object, &columns)?;
    if input.shape.as_ref().is_some_and(|expected| *expected != shape) {
        return Err(DataIssue::Stale);
    }
    let (names, bounds) = sqlserver_key_fields(&columns, &primary)?;
    let keys: Vec<String> = names.iter().map(|name| crate::sqlserver::quote(name)).collect();
    let types: Vec<&str> = primary.iter().map(|&position| columns[position].data_type.as_str()).collect();
    let high_water = if input.after.is_none() { sqlserver_high_water(conn, object, &keys, &bounds).await? } else { None };
    let through = checked_range(input, high_water, &bounds)?;
    let mut page = Scan { columns: columns.clone(), shape, layout_revision: String::new(), through: through.clone(), has_more: false, rows: Vec::new() };
    if let Some(through) = through {
        let limit = usize::try_from(input.limit).unwrap_or_default();
        let mut conditions = Vec::with_capacity(2);
        let mut bound = Vec::new();
        if let Some(after) = &input.after {
            conditions.push(sqlserver_range(&keys, &types, "a", ">", ">"));
            bound.extend(sqlserver_bind("a", after));
        }
        conditions.push(sqlserver_range(&keys, &types, "t", "<", "<="));
        bound.extend(sqlserver_bind("t", &through));
        let tail = format!(" WHERE {} ORDER BY {}", conditions.join(" AND "), keys.join(","));
        let statement = sqlserver_data::select_rows(object, &catalog, &reads, limit + 1, "", &tail);
        let arguments = sqlserver_arguments(&bound);
        let mut fill = PageFill { page: &mut page, last: input.after.clone(), through, size: limit };
        sqlserver_data::walk_rows(conn, &statement, &arguments, &columns, &reads, &primary, limit + 1, &mut |row, values| {
            let key = sqlserver_key_of(&primary, values, &bounds)?;
            fill.accept(key, row.revision)
        })
        .await?;
    }
    first_page_complete(input, &page)?;
    if input.after.is_none() {
        // Optional evidence for a later transfer, from the same transaction; unreadable metadata leaves it out.
        page.layout_revision = sqlserver_data::layout(conn, source, object, &table, &catalog, &columns).await.unwrap_or_default();
    }
    sqlserver_data::exec(conn, "IF @@TRANCOUNT>0 ROLLBACK").await.map_err(|_| DataIssue::Failed)?;
    Ok(page)
}

/// `native-data-scan` for a SQL Server table, on SQL Server 2022 or later.
async fn scan_sqlserver(source: &Source, object: &Object, input: &ScanInput) -> Result<Scan, DataIssue> {
    if !crate::sqlserver::valid_identifier(&object.schema) || !crate::sqlserver::valid_identifier(&object.name) {
        return Err(DataIssue::InvalidRequest);
    }
    sqlserver_outcome(
        crate::sqlserver::with_session(source, "native-data-scan", async |session, _| {
            if !crate::sqlserver_schema::supported(&session.version) {
                return Ok(Err(DataIssue::TargetUnavailable));
            }
            Ok(sqlserver_scan_page(&mut session.conn, source, object, input).await)
        })
        .await,
    )
}

/// The outcome of a SQL Server operation: its own issue, or a budget or cancellation, else an unavailable target as
/// PostgreSQL reports a connection that cannot be opened and verified.
fn sqlserver_outcome<T>(outcome: Result<Result<T, DataIssue>, crate::issue::Issue>) -> Result<T, DataIssue> {
    match outcome {
        Ok(result) => result,
        Err(crate::issue::Issue::Timeout | crate::issue::Issue::Cancelled) => Err(DataIssue::Cancelled),
        Err(_) => Err(DataIssue::TargetUnavailable),
    }
}

/// The rows of a SQL Server probe on a verified session: each requested key's current revision, read under the same
/// layout proof and serializable locks that keep an absent key absent until the transaction ends.
async fn sqlserver_probe_page(
    conn: &mut crate::tds::Conn,
    source: &Source,
    object: &Object,
    input: &ProbeInput,
    capture: &mut Capture<'_>,
) -> Result<(), DataIssue> {
    use crate::sqlserver_data;
    sqlserver_data::exec(conn, SQLSERVER_SESSION).await.map_err(sqlserver_data::unavailable)?;
    let pin = format!("SELECT TOP (1) 1 FROM {}.{}", crate::sqlserver::quote(&object.schema), crate::sqlserver::quote(&object.name));
    sqlserver_data::exec(conn, &pin).await.map_err(sqlserver_data::unavailable)?;
    let table = sqlserver_data::read_table(conn, object).await?;
    let catalog = sqlserver_data::read_columns(conn, &table).await?;
    let (columns, primary, reads) = sqlserver_data::shape(&catalog).map_err(probe_inventory_issue)?;
    let layout = sqlserver_data::layout(conn, source, object, &table, &catalog, &columns).await.map_err(probe_layout_issue)?;
    if layout != input.layout_revision {
        return Err(DataIssue::Stale);
    }
    let (names, bounds) = sqlserver_key_fields(&columns, &primary)?;
    if !input.keys.iter().all(|key| fits(key, &bounds)) {
        return Err(DataIssue::InvalidRequest);
    }
    let keys: Vec<String> = names.iter().map(|name| crate::sqlserver::quote(name)).collect();
    let types: Vec<&str> = primary.iter().map(|&position| columns[position].data_type.as_str()).collect();
    let mut bound = Vec::new();
    let mut terms = Vec::with_capacity(input.keys.len());
    for (index, key) in input.keys.iter().enumerate() {
        let prefix = format!("q{index}x");
        let parts: Vec<String> = keys.iter().zip(&types).enumerate().map(|(part, (name, kind))| format!("{name}=CONVERT({kind},@{prefix}{part})")).collect();
        terms.push(format!("({})", parts.join(" AND ")));
        bound.extend(sqlserver_bind(&prefix, key));
    }
    let statement = sqlserver_data::select_rows(object, &catalog, &reads, input.keys.len() + 1, "", &format!(" WHERE {}", terms.join(" OR ")));
    let arguments = sqlserver_arguments(&bound);
    sqlserver_data::walk_rows(conn, &statement, &arguments, &columns, &reads, &primary, input.keys.len() + 1, &mut |row, _| {
        let identity = row.key.concat();
        capture(&identity, row.revision)
    })
    .await?;
    sqlserver_data::exec(conn, "IF @@TRANCOUNT>0 ROLLBACK").await.map_err(|_| DataIssue::Failed)?;
    Ok(())
}

/// `native-data-probe` for a SQL Server table, on SQL Server 2022 or later.
async fn probe_sqlserver(source: &Source, object: &Object, input: &ProbeInput, capture: &mut Capture<'_>) -> Result<(), DataIssue> {
    if !crate::sqlserver::valid_identifier(&object.schema) || !crate::sqlserver::valid_identifier(&object.name) {
        return Err(DataIssue::InvalidRequest);
    }
    sqlserver_outcome(
        crate::sqlserver::with_session(source, "native-data-probe", async |session, _| {
            if !crate::sqlserver_schema::supported(&session.version) {
                return Ok(Err(DataIssue::TargetUnavailable));
            }
            Ok(sqlserver_probe_page(&mut session.conn, source, object, input, capture).await)
        })
        .await,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_key_parts() {
        let parse = |text: &str| serde_json::from_str::<Key>(text);
        assert_eq!(parse(r#"[1,{"uuid":"00000000-0000-0000-0000-00000000000a"}]"#).unwrap()[1], KeyPart::Uuid("00000000-0000-0000-0000-00000000000a".into()));
        assert!(parse(r#"[{"uuid":"00000000-0000-0000-0000-00000000000A"}]"#).is_err());
        assert!(parse(r#"[{"unsigned":"01"}]"#).is_err());
        assert!(parse(r#"[{"unsigned":"18446744073709551615"}]"#).is_ok());
        assert!(parse(r#"[{"uuid":"00000000-0000-0000-0000-00000000000a","unsigned":"1"}]"#).is_err());
        assert!(parse("[1.5]").is_err());
        assert_eq!(
            crate::json::go_encode(&parse(r#"[-3,{"uuid":"00000000-0000-0000-0000-00000000000a"}]"#).unwrap()).unwrap(),
            r#"[-3,{"uuid":"00000000-0000-0000-0000-00000000000a"}]"#
        );
        let key = |numbers: &[i64]| numbers.iter().map(|&number| KeyPart::Integer(number)).collect::<Key>();
        assert_eq!(compare(&key(&[1, 2]), &key(&[1, 3])), Ordering::Less);
        assert_eq!(compare(&key(&[2]), &key(&[1, 3])), Ordering::Greater);
        assert_eq!(compare(&key(&[1]), &key(&[1, 0])), Ordering::Less);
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
        assert_eq!(shape(&source, &object, &columns).unwrap(), "c4e9a73f862c025fbe10f4070f995e9cc8a0e1f5b3db7c5bff6cba8ce3b8cae9");
    }

    fn sqlserver_column(name: &str, kind: &'static str, data_type: &str, primary_key: usize) -> DataColumn {
        DataColumn { name: name.into(), data_type: data_type.into(), kind, primary_key }
    }

    #[test]
    fn sqlserver_keys_are_integers_of_the_four_exact_types() {
        let bounds = |data_type: &str| {
            let columns = [sqlserver_column("k", "integer", data_type, 1)];
            sqlserver_key_fields(&columns, &[0]).map(|(_, bounds)| bounds)
        };
        let fits_at = |data_type: &str, number: i64| bounds(data_type).is_ok_and(|bounds| fits(&vec![KeyPart::Integer(number)], &bounds));
        // tinyint is unsigned; the other three are signed and as wide as their type.
        assert!(fits_at("tinyint", 0) && fits_at("tinyint", 255));
        assert!(!fits_at("tinyint", -1) && !fits_at("tinyint", 256));
        assert!(fits_at("smallint", -32_768) && !fits_at("smallint", 32_768));
        assert!(fits_at("int", i64::from(i32::MIN)) && !fits_at("int", i64::from(i32::MAX) + 1));
        assert!(fits_at("bigint", i64::MIN) && fits_at("bigint", i64::MAX));
        // An alias type, a decimal, a bit and a float are not keys here.
        for data_type in ["dbo.myint", "decimal(10,0)", "numeric(10,0)", "money", "real", "uniqueidentifier"] {
            assert_eq!(bounds(data_type).err(), Some(DataIssue::UnsupportedKey), "{data_type}");
        }
        let bit = [sqlserver_column("k", "boolean", "bit", 1)];
        assert_eq!(sqlserver_key_fields(&bit, &[0]).err(), Some(DataIssue::UnsupportedKey));
        let pair = [sqlserver_column("a", "integer", "int", 2), sqlserver_column("b", "integer", "bigint", 1)];
        let (names, _) = sqlserver_key_fields(&pair, &[1, 0]).unwrap();
        assert_eq!(names, ["b", "a"]);
    }

    #[test]
    fn sqlserver_ranges_expand_keys_as_tsql_terms() {
        let keys = ["[a]".to_owned(), "[b]".to_owned()];
        assert_eq!(sqlserver_range(&keys, &["int", "bigint"], "a", ">", ">"), "(([a]>CONVERT(int,@a0)) OR ([a]=CONVERT(int,@a0) AND [b]>CONVERT(bigint,@a1)))");
        assert_eq!(
            sqlserver_range(&keys, &["int", "bigint"], "t", "<", "<="),
            "(([a]<CONVERT(int,@t0)) OR ([a]=CONVERT(int,@t0) AND [b]<=CONVERT(bigint,@t1)))"
        );
        assert_eq!(sqlserver_range(&keys[..1], &["tinyint"], "t", "<", "<="), "(([a]<=CONVERT(tinyint,@t0)))");
        let key = vec![KeyPart::Integer(3), KeyPart::Integer(-4)];
        assert_eq!(sqlserver_bind("q1x", &key), [("q1x0".to_owned(), 3), ("q1x1".to_owned(), -4)]);
    }

    #[test]
    fn sqlserver_keys_are_integers_on_scan_and_probe() {
        let uuid = Key::from([KeyPart::Uuid("00000000-0000-0000-0000-00000000000a".into())]);
        let unsigned = Key::from([KeyPart::Unsigned(1)]);
        let integer = Key::from([KeyPart::Integer(1)]);
        assert!(supports(&integer, "sqlserver") && !supports(&uuid, "sqlserver") && !supports(&unsigned, "sqlserver"));
        assert!(supports(&uuid, "postgres") && supports(&unsigned, "mysql") && !supports(&unsigned, "postgres"));
        let probe = |keys: Vec<Key>| ProbeInput { layout_revision: "a".repeat(64), keys };
        assert!(probe(vec![integer.clone(), Key::from([KeyPart::Integer(2)])]).identities("sqlserver").is_some());
        assert!(probe(vec![uuid]).identities("sqlserver").is_none());
        let scan = ScanInput { limit: 10, after: Some(unsigned.clone()), through: Some(Key::from([KeyPart::Unsigned(2)])), shape: Some("a".repeat(64)) };
        assert!(!scan.valid("sqlserver") && scan.valid("mysql"));
    }
}
