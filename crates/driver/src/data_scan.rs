//! `native-data-scan` and `native-data-probe` for PostgreSQL (`native_data_scan.go`, `native_data_probe.go`,
//! `native_data_key.go`): the rows of a table in primary-key order a page at a time, and the current revision of
//! chosen rows, both by an integer or UUID primary key with a standard btree index.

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

/// One part of a primary key (`nativeDataKeyPart`): a signed integer or a canonical UUID. Unsigned parts belong to
/// MySQL; a request with one is refused here as Go refuses it for PostgreSQL.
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

/// `supportsEngine` for PostgreSQL: no unsigned part.
pub(crate) fn postgres_key(key: &Key) -> bool {
    !key.iter().any(|part| matches!(part, KeyPart::Unsigned(_)))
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
    Integer { min: i64, max: i64 },
    Uuid,
}

/// `nativeDataKeyFields` for PostgreSQL: the key's column names and ranges, for a key of `smallint`, `integer`,
/// `bigint` or `uuid` columns.
pub(crate) fn key_fields(columns: &[DataColumn], primary: &[usize]) -> Result<(Vec<String>, Vec<Bound>), DataIssue> {
    if primary.is_empty() || primary.len() > MAX_KEY_PARTS {
        return Err(DataIssue::UnsupportedKey);
    }
    let mut names = Vec::with_capacity(primary.len());
    let mut bounds = Vec::with_capacity(primary.len());
    for &position in primary {
        let field = &columns[position];
        names.push(field.name.clone());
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
            _ => false,
        })
}

/// `nativeDataReadKeyPart`: a key part from the server's text value.
fn read_part(value: Option<String>, bound: Bound) -> Option<KeyPart> {
    let value = value?;
    match bound {
        Bound::Uuid => canonical_uuid(&value).then_some(KeyPart::Uuid(value)),
        Bound::Integer { min, max } => value.parse::<i64>().ok().filter(|number| min <= *number && *number <= max).map(KeyPart::Integer),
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

/// Bind parameters numbered as `dataBindings` numbers them.
#[derive(Default)]
struct Binds {
    values: Vec<String>,
}

impl Binds {
    fn add(&mut self, value: String) -> String {
        self.values.push(value);
        format!("${}", self.values.len())
    }

    /// `bind` for a key part: a UUID stays a text parameter cast at the column, so the index is used.
    fn part(&mut self, part: &KeyPart) -> String {
        match part {
            KeyPart::Uuid(uuid) => format!("{}::pg_catalog.text::pg_catalog.uuid", self.add(uuid.clone())),
            KeyPart::Integer(number) => self.add(number.to_string()),
            KeyPart::Unsigned(number) => self.add(number.to_string()),
        }
    }

    fn params(&self) -> Vec<Option<&str>> {
        self.values.iter().map(|value| Some(value.as_str())).collect()
    }
}

/// `nativeDataScanBound` for PostgreSQL: a row comparison for a composite key.
fn scan_bound(binds: &mut Binds, keys: &[String], values: &Key, operator: &str) -> String {
    if keys.len() == 1 {
        return format!("{}{operator}{}", keys[0], binds.part(&values[0]));
    }
    let params: Vec<String> = values.iter().map(|part| binds.part(part)).collect();
    format!("({}){operator}({})", keys.join(","), params.join(","))
}

/// `nativeDataKeyLookup` for PostgreSQL: the rows with the given keys, at most one more than asked for, and the
/// statement's parameters.
pub(crate) fn key_lookup(object: &Object, columns: &[DataColumn], names: &[String], selected: &[Key], lock: bool) -> (String, Vec<String>) {
    let keys: Vec<String> = names.iter().map(|name| data::quote(name)).collect();
    let mut binds = Binds::default();
    let matches: Vec<String> = selected
        .iter()
        .map(|key| {
            let parts: Vec<String> = keys.iter().zip(key).map(|(name, part)| format!("{name}={}", binds.part(part))).collect();
            format!("({})", parts.join(" AND "))
        })
        .collect();
    let limit = binds.add((selected.len() + 1).to_string());
    let mut statement = format!("{} WHERE {} LIMIT {limit}", data::select(object, columns), matches.join(" OR "));
    if lock {
        statement.push_str(" FOR UPDATE");
    }
    (statement, binds.values)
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
    fn valid(&self) -> bool {
        if !(1..=MAX_PAGE_ROWS).contains(&self.limit) {
            return false;
        }
        match (&self.after, &self.through, &self.shape) {
            (None, None, None) => true,
            (Some(after), Some(through), Some(shape)) => {
                same_shape(after, through) && postgres_key(after) && compare(after, through) == Ordering::Less && valid_digest(shape)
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

/// `native-data-scan` for a table of a read-only PostgreSQL connection.
pub async fn scan(source: &Source, object: &Object, input: &ScanInput) -> Result<Scan, DataIssue> {
    if !valid_table(object) || !input.valid() {
        return Err(DataIssue::InvalidRequest);
    }
    postgres::settings(source).map_err(|_| DataIssue::TargetUnavailable)?;
    let page = postgres::with_session(source, data::BUDGET, async |session| {
        let client = &session.client;
        client.batch_execute("begin isolation level repeatable read read only").await.map_err(data::unavailable)?;
        let continuing = input.shape.is_some();
        let (columns, primary) = match data::inventory(client, object).await.and_then(|(catalog, key)| data::data_columns(&catalog, &key, false)) {
            Ok(inventory) => inventory,
            Err(DataIssue::UnsupportedKey | DataIssue::UnsupportedType | DataIssue::Limit) if continuing => return Err(DataIssue::Stale),
            Err(issue) => return Err(issue),
        };
        let shape = shape(source, object, &columns)?;
        if input.shape.as_ref().is_some_and(|expected| *expected != shape) {
            return Err(DataIssue::Stale);
        }
        let (names, bounds) = key_fields(&columns, &primary)?;
        verify_index(client, object, names.len()).await?;
        let keys: Vec<String> = names.iter().map(|name| data::quote(name)).collect();
        let mut page =
            Scan { columns: columns.clone(), shape, layout_revision: String::new(), through: input.through.clone(), has_more: false, rows: Vec::new() };
        match &input.after {
            None => {
                page.through = high_water(client, object, &keys, &bounds).await?;
                if page.through.as_ref().is_some_and(|through| !fits(through, &bounds)) {
                    return Err(DataIssue::UnsupportedKey);
                }
            }
            Some(after) => {
                if !fits(after, &bounds) || !input.through.as_ref().is_some_and(|through| fits(through, &bounds)) {
                    return Err(DataIssue::InvalidRequest);
                }
            }
        }
        if let Some(through) = page.through.clone() {
            let mut binds = Binds::default();
            let mut conditions = Vec::new();
            if let Some(after) = &input.after {
                conditions.push(scan_bound(&mut binds, &keys, after, ">"));
            }
            conditions.push(scan_bound(&mut binds, &keys, &through, "<="));
            let limit = binds.add((input.limit + 1).to_string());
            let statement = format!("{} WHERE {} ORDER BY {} LIMIT {limit}", data::select(object, &columns), conditions.join(" AND "), keys.join(","));
            let mut last = input.after.clone();
            let page_size = usize::try_from(input.limit).unwrap_or_default();
            let (rows, has_more) = (&mut page.rows, &mut page.has_more);
            data::walk(client, &statement, &binds.params(), &columns, &primary, &mut |_, row, values| {
                let mut key = Vec::with_capacity(primary.len());
                for (index, &position) in primary.iter().enumerate() {
                    key.push(read_part(data::text(values, position), bounds[index]).ok_or(DataIssue::UnsupportedKey)?);
                }
                if last.as_ref().is_some_and(|last| compare(last, &key) != Ordering::Less) || compare(&key, &through) == Ordering::Greater || *has_more {
                    return Err(DataIssue::UnsupportedKey);
                }
                last = Some(key.clone());
                if rows.len() == page_size {
                    *has_more = true;
                } else {
                    rows.push(ScanRow { key, revision: row.revision });
                }
                Ok(())
            })
            .await?;
        }
        if input.after.is_none() {
            if let Some(through) = &page.through
                && !page.has_more
                && page.rows.last().is_none_or(|row| row.key != *through)
            {
                return Err(DataIssue::UnsupportedKey);
            }
            // Optional evidence for a later transfer, from the same snapshot; unreadable metadata leaves it out.
            page.layout_revision = data::layout(client, source, object, &columns).await.unwrap_or_default();
        }
        client.batch_execute("rollback").await.map_err(|_| DataIssue::Failed)?;
        Ok(page)
    })
    .await?;
    if crate::json::go_encoded_len(&ScanReply { native_data_scan: &page }) > OUTPUT_LIMIT {
        return Err(DataIssue::Limit);
    }
    Ok(page)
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

    /// `nativeDataProbeKeys`: keys of one shape, each once, in the order asked.
    fn identities(&self) -> Option<Vec<String>> {
        let first = self.keys.first()?;
        let mut order = Vec::with_capacity(self.keys.len());
        for key in &self.keys {
            if !same_shape(key, first) || !postgres_key(key) {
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

/// `native-data-probe` for a table of a read-only PostgreSQL connection.
pub async fn probe(source: &Source, object: &Object, input: &ProbeInput) -> Result<Probe, DataIssue> {
    let order = match input.identities() {
        Some(order) if valid_table(object) && valid_digest(&input.layout_revision) => order,
        _ => return Err(DataIssue::InvalidRequest),
    };
    postgres::settings(source).map_err(|_| DataIssue::TargetUnavailable)?;
    postgres::with_session(source, data::BUDGET, async |session| {
        let client = &session.client;
        client.batch_execute("begin isolation level repeatable read read only").await.map_err(data::unavailable)?;
        let (columns, primary) = match data::inventory(client, object).await.and_then(|(catalog, key)| data::data_columns(&catalog, &key, false)) {
            Ok(inventory) => inventory,
            Err(DataIssue::UnsupportedKey | DataIssue::UnsupportedType) => return Err(DataIssue::Stale),
            Err(issue) => return Err(issue),
        };
        let layout = data::layout(client, source, object, &columns).await.ok_or(DataIssue::TargetUnavailable)?;
        if layout != input.layout_revision {
            return Err(DataIssue::Stale);
        }
        let (names, bounds) = key_fields(&columns, &primary)?;
        verify_index(client, object, names.len()).await?;
        if !input.keys.iter().all(|key| fits(key, &bounds)) {
            return Err(DataIssue::InvalidRequest);
        }
        let (statement, params) = key_lookup(object, &columns, &names, &input.keys, false);
        let params: Vec<Option<&str>> = params.iter().map(|param| Some(param.as_str())).collect();
        let mut captured: HashMap<String, String> = HashMap::new();
        data::walk(client, &statement, &params, &columns, &primary, &mut |identity, row, _| {
            if !order.iter().any(|wanted| wanted == identity) {
                return Err(DataIssue::Conflict);
            }
            captured.insert(identity.to_owned(), row.revision);
            Ok(())
        })
        .await?;
        client.batch_execute("rollback").await.map_err(|_| DataIssue::Failed)?;
        Ok(Probe { revisions: order.iter().map(|identity| captured.get(identity).cloned()).collect() })
    })
    .await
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
}
