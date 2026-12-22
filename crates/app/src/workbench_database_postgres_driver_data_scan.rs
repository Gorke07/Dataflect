//! Validate bounded pages of ordered primary keys and exact row revisions.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;
use std::time::Duration;

use database::QueryCancellation;
use serde::{Deserialize, Serialize};

use super::data::{DataColumn, DataKind, Digest, MAX_INDEXED_KEY_PARTS};
use super::data::{DataTransferEndpoint, MAX_DATA_TRANSFER_ROWS};
use super::data_key::{KeyPart, same_layout};
use super::{Endpoint, Engine, MAX_CA_BYTES, ProbeError, RemoteRelation, Request, driver_path, run_with_driver, valid_identifier, valid_relation};

const OPERATION: &str = "native-data-scan";
pub(in super::super) const MAX_DATA_SCAN_ROWS: usize = 1024;
const MAX_COLUMNS: usize = 128;
const MAX_TYPE_BYTES: usize = 4096;
const RESPONSE_BYTES: u64 = 4 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(32);

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(in super::super) struct DataScanCursor {
    after: Vec<KeyPart>,
    through: Vec<KeyPart>,
    shape: Digest,
}

impl DataScanCursor {
    fn valid(&self, engine: Engine) -> bool {
        (1..=MAX_INDEXED_KEY_PARTS).contains(&self.after.len())
            && same_layout(&self.after, &self.through)
            && self.after.iter().all(|part| part.supported_by(engine))
            && self.after < self.through
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct DataScanPage {
    pub(in super::super) columns: Vec<DataColumn>,
    pub(in super::super) shape: Digest,
    #[serde(default, deserialize_with = "layout_revision")]
    pub(in super::super) layout_revision: Option<Digest>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub(in super::super) through: Option<Vec<KeyPart>>,
    pub(in super::super) has_more: bool,
    pub(in super::super) rows: Vec<DataScanRow>,
}

fn layout_revision<'de, D: serde::Deserializer<'de>>(value: D) -> Result<Option<Digest>, D::Error> {
    Digest::deserialize(value).map(Some)
}

impl DataScanPage {
    pub(in super::super) fn next_cursor(&self) -> Option<DataScanCursor> {
        if !self.has_more {
            return None;
        }
        Some(DataScanCursor { after: self.rows.last()?.key.clone(), through: self.through.clone()?, shape: self.shape })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct DataScanRow {
    pub(in super::super) key: Vec<KeyPart>,
    pub(in super::super) revision: Digest,
}

#[derive(Debug, Eq, PartialEq)]
pub(in super::super) enum DataScanError {
    Driver(ProbeError),
    Issue(DataScanIssue),
}

impl From<ProbeError> for DataScanError {
    fn from(error: ProbeError) -> Self {
        Self::Driver(error)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(in super::super) enum DataScanIssue {
    InvalidRequest,
    TargetUnavailable,
    UnsupportedKey,
    UnsupportedType,
    Limit,
    Cancelled,
    Failed,
    Stale,
}

#[derive(Serialize)]
pub(super) struct Payload<'a> {
    limit: usize,
    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    cursor: Option<&'a DataScanCursor>,
}

#[derive(Serialize)]
pub(super) struct ProbePayload<'a> {
    layout_revision: Digest,
    keys: &'a [Vec<KeyPart>],
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProbeReply {
    revisions: Vec<Option<Digest>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    native_data_scan: Option<DataScanPage>,
    native_data_probe: Option<ProbeReply>,
    native_data_issue: Option<Issue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Issue {
    code: DataScanIssue,
}

pub(in super::super) fn data_scan(
    endpoint: &Endpoint,
    password: &str,
    ca: Option<&str>,
    relation: &RemoteRelation,
    limit: usize,
    cursor: Option<&DataScanCursor>,
    cancellation: &QueryCancellation,
) -> Result<DataScanPage, DataScanError> {
    if cancellation.is_cancelled() {
        return Err(ProbeError::Cancelled.into());
    }
    if !endpoint.validated()
        || relation.kind != "table"
        || !valid_relation(endpoint.engine, relation)
        || ca.is_some_and(|ca| ca.len() > MAX_CA_BYTES || ca.trim().is_empty())
        || !(1..=MAX_DATA_SCAN_ROWS).contains(&limit)
        || cursor.is_some_and(|cursor| !cursor.valid(endpoint.engine))
    {
        return Err(ProbeError::Rejected.into());
    }
    let request = scan_request(endpoint, password, ca, relation, limit, cursor);
    let reply = run_with_driver(&driver_path()?, request, cancellation, TIMEOUT, RESPONSE_BYTES)?;
    if cancellation.is_cancelled() {
        return Err(ProbeError::Cancelled.into());
    }
    parse(&reply, endpoint.engine, limit, cursor)
}

/// The scan request of one page: the table with the page's size and cursor. The driver's wire gate checks this same
/// request, so the tests can check what the app sends.
fn scan_request<'a>(
    endpoint: &'a Endpoint,
    password: &'a str,
    ca: Option<&'a str>,
    relation: &'a RemoteRelation,
    limit: usize,
    cursor: Option<&'a DataScanCursor>,
) -> Request<'a> {
    let mut request = Request::new(OPERATION, endpoint, password, ca, Some(relation));
    request.native_data_scan = Some(Payload { limit, cursor });
    request
}

/// The probe request of the keys of one layout, as [`scan_request`] builds the scan.
fn probe_request<'a>(peer: DataTransferEndpoint<'a>, layout_revision: Digest, keys: &'a [Vec<KeyPart>]) -> Request<'a> {
    let mut request = Request::new("native-data-probe", peer.endpoint, peer.password, peer.ca, Some(peer.relation));
    request.native_data_probe = Some(ProbePayload { layout_revision, keys });
    request
}

pub(in super::super) fn data_probe(
    peer: DataTransferEndpoint<'_>,
    layout_revision: Digest,
    keys: &[Vec<KeyPart>],
    cancellation: &QueryCancellation,
) -> Result<Vec<Option<Digest>>, DataScanError> {
    let layout = keys.first().map_or(&[][..], Vec::as_slice);
    let mut seen = BTreeSet::new();
    if cancellation.is_cancelled() {
        return Err(ProbeError::Cancelled.into());
    }
    if !peer.endpoint.validated()
        || peer.relation.kind != "table"
        || !valid_relation(peer.endpoint.engine, peer.relation)
        || peer.ca.is_some_and(|ca| ca.len() > MAX_CA_BYTES || ca.trim().is_empty())
        || !(1..=MAX_DATA_TRANSFER_ROWS).contains(&keys.len())
        || !(1..=MAX_INDEXED_KEY_PARTS).contains(&layout.len())
        || !layout.iter().all(|part| part.supported_by(peer.endpoint.engine))
        || keys.iter().any(|key| !same_layout(layout, key) || !seen.insert(key))
    {
        return Err(ProbeError::Rejected.into());
    }
    let request = probe_request(peer, layout_revision, keys);
    let reply = run_with_driver(&driver_path()?, request, cancellation, TIMEOUT, 8192)?;
    if cancellation.is_cancelled() {
        return Err(ProbeError::Cancelled.into());
    }
    let reply: Envelope = serde_json::from_slice(&reply).map_err(|_| ProbeError::InvalidResponse)?;
    match (reply.native_data_scan, reply.native_data_probe, reply.native_data_issue) {
        (None, Some(probe), None) if probe.revisions.len() == keys.len() => Ok(probe.revisions),
        (None, None, Some(issue)) => Err(DataScanError::Issue(issue.code)),
        _ => Err(ProbeError::InvalidResponse.into()),
    }
}

fn parse(reply: &[u8], engine: Engine, limit: usize, cursor: Option<&DataScanCursor>) -> Result<DataScanPage, DataScanError> {
    if reply.len() as u64 > RESPONSE_BYTES {
        return Err(ProbeError::InvalidResponse.into());
    }
    let reply: Envelope = serde_json::from_slice(reply).map_err(|_| ProbeError::InvalidResponse)?;
    match (reply.native_data_scan, reply.native_data_probe, reply.native_data_issue) {
        (Some(page), None, None) if page.valid(engine, limit, cursor) => Ok(page),
        (None, None, Some(issue)) => Err(DataScanError::Issue(issue.code)),
        _ => Err(ProbeError::InvalidResponse.into()),
    }
}

impl DataScanPage {
    fn valid(&self, engine: Engine, limit: usize, cursor: Option<&DataScanCursor>) -> bool {
        let Some(bounds) = key_bounds(engine, &self.columns) else { return false };
        if self.rows.len() > limit
            || cursor.is_some_and(|cursor| self.layout_revision.is_some() || self.shape != cursor.shape || self.through.as_ref() != Some(&cursor.through))
        {
            return false;
        }
        let Some(through) = &self.through else {
            return cursor.is_none() && self.rows.is_empty() && !self.has_more;
        };
        let valid_key = |key: &[KeyPart]| key.len() == bounds.len() && bounds.iter().zip(key).all(|(domain, value)| domain.contains(*value));
        if !valid_key(through) || cursor.is_some_and(|cursor| !valid_key(&cursor.after)) || self.rows.iter().any(|row| !valid_key(&row.key)) {
            return false;
        }
        let first = self.rows.first().map(|row| &row.key);
        let last = self.rows.last().map(|row| &row.key);
        if self.rows.windows(2).any(|pair| pair[0].key >= pair[1].key)
            || last.is_some_and(|last| last > through)
            || cursor.is_some_and(|cursor| first.is_some_and(|first| first <= &cursor.after))
        {
            return false;
        }
        if self.has_more { self.rows.len() == limit && last.is_some_and(|last| last < through) } else { cursor.is_some() || last == Some(through) }
    }
}

#[derive(Debug, Eq, PartialEq)]
enum KeyDomain {
    Integer(RangeInclusive<i64>),
    Uuid,
    Unsigned,
}

impl KeyDomain {
    fn contains(&self, value: KeyPart) -> bool {
        match (self, value) {
            (Self::Integer(range), KeyPart::Integer(value)) => range.contains(&value),
            (Self::Uuid, KeyPart::Uuid { .. }) => true,
            (Self::Unsigned, KeyPart::Unsigned { .. }) => true,
            _ => false,
        }
    }
}

fn key_bounds(engine: Engine, columns: &[DataColumn]) -> Option<Vec<KeyDomain>> {
    if !(1..=MAX_COLUMNS).contains(&columns.len()) {
        return None;
    }
    let mut names = BTreeSet::new();
    let mut ordinals = BTreeMap::new();
    for column in columns {
        if !valid_identifier(&column.name)
            || !names.insert(column.name.as_str())
            || column.data_type.is_empty()
            || column.data_type.len() > MAX_TYPE_BYTES
            || column.data_type.contains('\0')
        {
            return None;
        }
        if column.primary_key > 0 {
            let domain = match column.kind {
                DataKind::Integer => integer_key_domain(engine, &column.data_type)?,
                DataKind::Uuid if engine == Engine::Postgres && column.data_type == "uuid" => KeyDomain::Uuid,
                _ => return None,
            };
            if ordinals.insert(column.primary_key, domain).is_some() {
                return None;
            }
        }
    }
    let width = ordinals.len();
    ((1..=MAX_INDEXED_KEY_PARTS).contains(&width) && ordinals.keys().copied().eq(1..=width)).then(|| ordinals.into_values().collect())
}

fn integer_key_domain(engine: Engine, data_type: &str) -> Option<KeyDomain> {
    // SQL Server spells each integer type exactly; tinyint is the one unsigned type, as the driver's bounds take it.
    if engine == Engine::SqlServer {
        return match data_type {
            "tinyint" => Some(KeyDomain::Integer(0..=i64::from(u8::MAX))),
            "smallint" => Some(KeyDomain::Integer(i64::from(i16::MIN)..=i64::from(i16::MAX))),
            "int" => Some(KeyDomain::Integer(i64::from(i32::MIN)..=i64::from(i32::MAX))),
            "bigint" => Some(KeyDomain::Integer(i64::MIN..=i64::MAX)),
            _ => None,
        };
    }
    let unsigned = engine == Engine::Mysql && data_type.ends_with(" unsigned");
    let data_type = if unsigned { data_type.strip_suffix(" unsigned")? } else { data_type };
    let bits = match engine {
        // CockroachDB, ClickHouse, DuckDB and Redis have no data comparison: their companion paths refuse scans.
        Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => return None,
        Engine::Postgres => match data_type {
            "smallint" => 16,
            "integer" => 32,
            "bigint" => 64,
            _ => return None,
        },
        Engine::Mysql => {
            let base = if let Some((base, width)) = data_type.split_once('(') {
                let width = width.strip_suffix(')')?;
                let value = width.parse::<u8>().ok()?;
                if value == 0 || width != value.to_string() {
                    return None;
                }
                base
            } else {
                data_type
            };
            match base {
                "tinyint" => 8,
                "smallint" => 16,
                "mediumint" => 24,
                "int" => 32,
                "bigint" => 64,
                _ => return None,
            }
        }
        // Returned above: SQL Server's integer types are not one bit width.
        Engine::SqlServer => return None,
    };
    if unsigned {
        // Preserve the existing integer wire representation for narrower unsigned columns.
        return Some(if bits == 64 { KeyDomain::Unsigned } else { KeyDomain::Integer(0..=(1i64 << bits) - 1) });
    }
    let high = i64::MAX >> (64 - bits);
    Some(KeyDomain::Integer((-high - 1)..=high))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn reply(through: Value, has_more: bool, keys: &[[i64; 2]]) -> Value {
        json!({"native_data_scan": {
            "columns": [
                {"name":"id", "data_type":"smallint", "kind":"integer", "primary_key":2},
                {"name":"tenant", "data_type":"bigint", "kind":"integer", "primary_key":1},
                {"name":"label", "data_type":"text", "kind":"text", "primary_key":0}
            ],
            "shape":"a".repeat(64),
            "through":through,
            "has_more":has_more,
            "rows":keys.iter().map(|key| json!({"key":key,"revision":"b".repeat(64)})).collect::<Vec<_>>()
        }})
    }

    fn postgres(reply: &Value, cursor: Option<&DataScanCursor>) -> Result<DataScanPage, DataScanError> {
        parse(reply.to_string().as_bytes(), Engine::Postgres, 2, cursor)
    }

    #[test]
    fn sql_server_integer_keys_take_the_range_of_their_exact_type() {
        let domains = |data_type: &str| {
            key_bounds(Engine::SqlServer, &[DataColumn { name: "id".into(), data_type: data_type.into(), kind: DataKind::Integer, primary_key: 1 }])
        };
        let contains = |data_type: &str, value: i64| domains(data_type).is_some_and(|bounds| bounds[0].contains(KeyPart::Integer(value)));
        assert!(contains("tinyint", 0) && contains("tinyint", 255) && !contains("tinyint", -1) && !contains("tinyint", 256));
        assert!(contains("smallint", -32_768) && !contains("smallint", 32_768));
        assert!(contains("int", i64::from(i32::MIN)) && !contains("int", i64::from(i32::MAX) + 1));
        assert!(contains("bigint", i64::MIN) && contains("bigint", i64::MAX));
        // An alias type, a decimal and a bit are not keys the scan pages by.
        for data_type in ["dbo.hidden_code", "decimal(10,0)", "bit"] {
            assert!(domains(data_type).is_none(), "{data_type}");
        }
    }

    #[test]
    fn sql_server_pages_are_read_with_their_key_domains() {
        let reply = |keys: &[Value], through: Value| {
            json!({"native_data_scan": {
                "columns": [
                    {"name":"tenant", "data_type":"tinyint", "kind":"integer", "primary_key":1},
                    {"name":"id", "data_type":"bigint", "kind":"integer", "primary_key":2},
                    {"name":"label", "data_type":"nvarchar(40)", "kind":"text", "primary_key":0}
                ],
                "layout_revision":"c".repeat(64),
                "shape":"a".repeat(64),
                "through":through,
                "has_more":false,
                "rows":keys.iter().map(|key| json!({"key":key,"revision":"b".repeat(64)})).collect::<Vec<_>>()
            }})
        };
        let page = parse(reply(&[json!([0, -1]), json!([255, 9])], json!([255, 9])).to_string().as_bytes(), Engine::SqlServer, 10, None).unwrap();
        assert_eq!(page.rows.len(), 2);
        assert!(page.layout_revision.is_some());
        // A tinyint part above 255 is not a key of its column, whatever the reply says.
        assert!(parse(reply(&[json!([256, 9])], json!([256, 9])).to_string().as_bytes(), Engine::SqlServer, 10, None).is_err());
        // The same reply under PostgreSQL's key domains is not a SQL Server key either: the engines do not mix.
        assert!(parse(reply(&[json!([255, 9])], json!([255, 9])).to_string().as_bytes(), Engine::Mysql, 10, None).is_err());
    }

    #[test]
    fn sql_server_scans_and_probes_pass_the_wire_gate_only_read_only_and_direct() {
        let endpoint = Endpoint::parse_for(Engine::SqlServer, "reader@localhost:1433 fixture").unwrap();
        let relation = RemoteRelation { schema: "dbo".into(), name: "items".into(), kind: "table".into() };
        let scan = scan_request(&endpoint, "fixture-password", Some("test-ca"), &relation, 1024, None);
        // The request the comparison sends passes the SQL Server wire gate the driver run applies first.
        assert_eq!(scan.validate_wire(), Ok(()));
        let value = serde_json::to_value(&scan).unwrap();
        assert_eq!(value.as_object().unwrap().keys().collect::<Vec<_>>(), ["operation", "source", "object", "native_data_scan"]);
        assert_eq!(
            (&value["operation"], &value["source"]["engine"], &value["source"]["read_only"]),
            (&json!("native-data-scan"), &json!("sqlserver"), &json!(true))
        );
        assert_eq!(value["native_data_scan"], json!({"limit": 1024}));
        let cursor = DataScanCursor {
            after: vec![KeyPart::Integer(0), KeyPart::Integer(-5)],
            through: vec![KeyPart::Integer(255), KeyPart::Integer(9)],
            shape: Digest::from_hex(&"a".repeat(64)).unwrap(),
        };
        assert_eq!(scan_request(&endpoint, "fixture-password", Some("test-ca"), &relation, 1024, Some(&cursor)).validate_wire(), Ok(()));

        let layout = Digest::from_hex(&"c".repeat(64)).unwrap();
        let keys = vec![vec![KeyPart::Integer(0), KeyPart::Integer(5)], vec![KeyPart::Integer(255), KeyPart::Integer(9)]];
        let peer = || DataTransferEndpoint { endpoint: &endpoint, password: "fixture-password", ca: Some("test-ca"), relation: &relation };
        let probe = probe_request(peer(), layout, &keys);
        assert_eq!(probe.validate_wire(), Ok(()));
        let value = serde_json::to_value(&probe).unwrap();
        assert_eq!(value["operation"], json!("native-data-probe"));
        assert_eq!(value["native_data_probe"], json!({"layout_revision": "c".repeat(64), "keys": [[0, 5], [255, 9]]}));

        // Each change leaves a request the SQL Server driver would refuse, so the app never sends it.
        let refused_scan = |change: &dyn Fn(&mut Request<'_>)| {
            let mut request = scan_request(&endpoint, "fixture-password", Some("test-ca"), &relation, 1024, None);
            change(&mut request);
            assert_eq!(request.validate_wire(), Err(ProbeError::Rejected));
        };
        refused_scan(&|request| request.source.read_only = false);
        refused_scan(&|request| request.source.ssh_bastion = Some("bastion"));
        refused_scan(&|request| request.source.client_identity_required = true);
        refused_scan(&|request| request.object = None);
        refused_scan(&|request| request.sql = Some("SELECT 1"));
        refused_scan(&|request| request.schema_name = Some("dbo"));
        let view: &'static RemoteRelation = Box::leak(Box::new(RemoteRelation { schema: "dbo".into(), name: "items".into(), kind: "view".into() }));
        refused_scan(&|request| request.object = Some(view));
        let refused_probe = |change: &dyn Fn(&mut Request<'_>)| {
            let mut request = probe_request(peer(), layout, &keys);
            change(&mut request);
            assert_eq!(request.validate_wire(), Err(ProbeError::Rejected));
        };
        refused_probe(&|request| request.source.read_only = false);
        refused_probe(&|request| request.source.ssh_bastion = Some("bastion"));
        refused_probe(&|request| request.object = None);
        refused_probe(&|request| request.native_data_scan = Some(Payload { limit: 1, cursor: None }));
        refused_probe(&|request| request.object = Some(view));
    }

    #[test]
    fn data_scan_carries_the_exact_composite_cursor_and_allows_a_shortened_tail() {
        let first = postgres(&reply(json!([10, 0]), true, &[[-1, 10], [-1, 11]]), None).unwrap();
        let cursor = first.next_cursor().unwrap();
        assert_eq!(serde_json::to_value(Payload { limit: 2, cursor: None }).unwrap(), json!({"limit":2}));
        let continuation = serde_json::to_value(Payload { limit: 2, cursor: Some(&cursor) }).unwrap();
        assert_eq!(continuation, json!({"limit":2,"after":[-1,11],"through":[10,0],"shape":"a".repeat(64)}));

        let tail = postgres(&reply(json!([10, 0]), false, &[[5, -7]]), Some(&cursor)).unwrap();
        assert_eq!(tail.rows[0].key, [5, -7].map(KeyPart::Integer));
        assert!(tail.next_cursor().is_none());
        assert!(postgres(&reply(json!([10, 0]), false, &[]), Some(&cursor)).is_ok());
        assert!(postgres(&reply(Value::Null, false, &[]), None).is_ok());
        assert!(postgres(&reply(json!([10, 0]), false, &[[5, -7]]), None).is_err());
    }

    #[test]
    fn data_scan_validates_a_full_v13_page_and_retains_its_upper_key() {
        let keys = (0..1024).map(|key| [key, -1]).collect::<Vec<_>>();
        let wire = reply(json!([1024, 7]), true, &keys).to_string();
        let page = parse(wire.as_bytes(), Engine::Postgres, MAX_DATA_SCAN_ROWS, None).unwrap();
        assert_eq!(page.rows.len(), MAX_DATA_SCAN_ROWS);
        let cursor = page.next_cursor().unwrap();
        assert_eq!(cursor.after, [1023, -1].map(KeyPart::Integer));
        assert_eq!(cursor.through, [1024, 7].map(KeyPart::Integer));
        assert!(parse(wire.as_bytes(), Engine::Postgres, MAX_DATA_SCAN_ROWS - 1, None).is_err());
    }

    #[test]
    fn data_scan_rejects_reordered_duplicate_out_of_range_or_changed_pages() {
        let good = reply(json!([10, 0]), true, &[[-1, 10], [-1, 11]]);
        let cursor = postgres(&good, None).unwrap().next_cursor().unwrap();
        for keys in [[[-1, 11], [-1, 11]], [[5, 0], [1, 0]], [[0, 0], [11, 0]], [[0, 0], [5, 32768]]] {
            assert!(postgres(&reply(json!([10, 0]), true, &keys), None).is_err(), "{keys:?}");
        }
        assert!(postgres(&reply(json!([10, 0]), true, &[[5, 0]]), None).is_err());
        assert!(postgres(&reply(json!([10, 0]), true, &[[5, 0], [10, 0]]), None).is_err());
        assert!(postgres(&good, Some(&cursor)).is_err());
        assert!(postgres(&reply(json!([10, 1]), false, &[[5, 0]]), Some(&cursor)).is_err());
        let mut tail = reply(json!([10, 0]), false, &[[5, 0]]);
        tail["native_data_scan"]["shape"] = json!("c".repeat(64));
        assert!(postgres(&tail, Some(&cursor)).is_err());
        let mut empty = reply(Value::Null, false, &[]);
        empty["native_data_scan"].as_object_mut().unwrap().remove("through");
        assert!(postgres(&empty, None).is_err());
        assert!(matches!(postgres(&json!({"native_data_issue":{"code":"stale"}}), Some(&cursor)), Err(DataScanError::Issue(DataScanIssue::Stale))));
    }

    #[test]
    fn data_scan_layout_proof_is_optional_and_first_page_only() {
        let mut page = reply(json!([10, 0]), true, &[[-1, 10], [-1, 11]]);
        assert!(postgres(&page, None).unwrap().layout_revision.is_none());
        page["native_data_scan"]["layout_revision"] = json!("c".repeat(64));
        let page = postgres(&page, None).unwrap();
        assert!(page.layout_revision.is_some());
        let cursor = page.next_cursor().unwrap();

        let mut tail = reply(json!([10, 0]), false, &[[5, -7]]);
        assert!(postgres(&tail, Some(&cursor)).is_ok());
        tail["native_data_scan"]["layout_revision"] = json!("c".repeat(64));
        assert!(postgres(&tail, Some(&cursor)).is_err());
        tail["native_data_scan"]["layout_revision"] = Value::Null;
        assert!(postgres(&tail, Some(&cursor)).is_err());

        let mut empty = reply(Value::Null, false, &[]);
        empty["native_data_scan"]["layout_revision"] = json!("c".repeat(64));
        assert!(postgres(&empty, None).unwrap().layout_revision.is_some());
    }

    #[test]
    fn data_scan_mysql_primary_metadata_requires_exact_types_and_contiguous_ordinals() {
        let mut sample = reply(json!([0, -128]), false, &[[0, -128]]);
        sample["native_data_scan"]["columns"][0]["data_type"] = json!("tinyint(4)");
        let mysql = |sample: &Value| parse(sample.to_string().as_bytes(), Engine::Mysql, 2, None);
        assert!(mysql(&sample).is_ok());
        for bad in ["tinyint(0)", "tinyint(04)", "tinyint(256)", "bit(8)", "boolean", "bigint(020) unsigned", "tinyint unsigned zerofill"] {
            sample["native_data_scan"]["columns"][0]["data_type"] = json!(bad);
            assert!(mysql(&sample).is_err(), "{bad}");
        }
        sample["native_data_scan"]["columns"][0]["data_type"] = json!("tinyint");
        sample["native_data_scan"]["columns"][0]["primary_key"] = json!(3);
        assert!(mysql(&sample).is_err());
    }

    #[test]
    fn data_scan_mysql_unsigned_keys_validate_full_bounds_and_mixed_order() {
        for (data_type, maximum) in
            [("tinyint unsigned", 255), ("smallint(5) unsigned", 65_535), ("mediumint(8) unsigned", 16_777_215), ("int unsigned", 4_294_967_295)]
        {
            assert_eq!(integer_key_domain(Engine::Mysql, data_type), Some(KeyDomain::Integer(0..=maximum)));
            assert!(integer_key_domain(Engine::Postgres, data_type).is_none());
            let wire = |through, has_more, keys: &[[i64; 2]]| {
                let mut sample = reply(json!(through), has_more, keys);
                sample["native_data_scan"]["columns"][0]["data_type"] = json!(data_type);
                sample.to_string()
            };
            let through = [1, maximum];
            let mysql = |sample: &str, cursor: Option<&DataScanCursor>| parse(sample.as_bytes(), Engine::Mysql, 2, cursor);
            let page = mysql(&wire(through, true, &[[-1, 0], [-1, maximum]]), None).unwrap();
            let cursor = page.next_cursor().unwrap();
            assert_eq!(cursor.after, [-1, maximum].map(KeyPart::Integer));
            assert!(mysql(&wire(through, false, &[[1, 0], [1, maximum]]), Some(&cursor)).is_ok());
            assert!(mysql(&wire(through, false, &[[1, -1], [1, maximum]]), Some(&cursor)).is_err());
            assert!(mysql(&wire([1, maximum + 1], false, &[[1, maximum + 1]]), None).is_err());
            let invalid_cursor = DataScanCursor { after: vec![KeyPart::Integer(-1), KeyPart::Integer(maximum + 1)], ..cursor };
            assert!(mysql(&wire(through, false, &[[1, maximum]]), Some(&invalid_cursor)).is_err());
        }
    }

    #[test]
    fn data_scan_mysql_uint64_keys_preserve_adjacent_maximum_values_and_typed_cursors() {
        let after_signed = "9223372036854775808";
        let before_max = "18446744073709551614";
        let maximum = "18446744073709551615";
        let mut sample = reply(json!([-1, {"unsigned": maximum}]), true, &[]);
        let body = &mut sample["native_data_scan"];
        body["columns"][0]["data_type"] = json!("bigint(20) unsigned");
        body["rows"] = json!([
            {"key":[-1, {"unsigned": after_signed}], "revision":"b".repeat(64)},
            {"key":[-1, {"unsigned": before_max}], "revision":"c".repeat(64)}
        ]);
        let mysql = |sample: &Value, cursor: Option<&DataScanCursor>| parse(sample.to_string().as_bytes(), Engine::Mysql, 2, cursor);
        let page = mysql(&sample, None).unwrap();
        assert_eq!(page.rows[0].key[1], KeyPart::Unsigned { unsigned: 1 << 63 });
        assert_eq!(page.rows[1].key[1], KeyPart::Unsigned { unsigned: u64::MAX - 1 });
        let cursor = page.next_cursor().unwrap();
        assert!(cursor.valid(Engine::Mysql));
        assert!(!cursor.valid(Engine::Postgres));
        assert_eq!(serde_json::to_value(&cursor).unwrap()["after"], json!([-1, {"unsigned": before_max}]));

        let mut tail = sample.clone();
        tail["native_data_scan"]["has_more"] = json!(false);
        tail["native_data_scan"]["rows"] = json!([{"key":[-1, {"unsigned": maximum}], "revision":"d".repeat(64)}]);
        assert_eq!(mysql(&tail, Some(&cursor)).unwrap().rows[0].key[1], KeyPart::Unsigned { unsigned: u64::MAX });
        for invalid in [
            json!(0),
            json!(maximum),
            json!({"unsigned": u64::MAX}),
            json!({"unsigned": "18446744073709551616"}),
            json!({"unsigned": "01"}),
            json!({"unsigned": "+1"}),
            json!({"unsigned": "-1"}),
            json!({"unsigned": "1e0"}),
            json!({"unsigned": "1", "extra": true}),
        ] {
            let mut bad = sample.clone();
            bad["native_data_scan"]["rows"][0]["key"][1] = invalid;
            assert!(mysql(&bad, None).is_err(), "{bad}");
        }
        sample["native_data_scan"]["columns"][0]["data_type"] = json!("int unsigned");
        assert!(mysql(&sample, None).is_err());
    }

    #[test]
    fn data_scan_validates_postgres_uuid_metadata_tuples_and_cursor() {
        let low = "00000000-0000-0000-0000-000000000000";
        let high = "ffffffff-ffff-ffff-ffff-ffffffffffff";
        let mut sample = reply(json!([0, {"uuid": high}]), true, &[]);
        let body = &mut sample["native_data_scan"];
        body["columns"][0]["data_type"] = json!("uuid");
        body["columns"][0]["kind"] = json!("uuid");
        body["rows"] = json!([
            {"key":[-1, {"uuid": low}], "revision":"b".repeat(64)},
            {"key":[-1, {"uuid": high}], "revision":"c".repeat(64)}
        ]);
        let page = postgres(&sample, None).unwrap();
        assert_eq!(page.rows[0].key[1].to_string(), low);
        assert_eq!(page.rows[1].key[1].to_string(), high);
        let cursor = page.next_cursor().unwrap();
        assert!(cursor.valid(Engine::Postgres));
        assert!(!cursor.valid(Engine::Mysql));
        assert_eq!(serde_json::to_value(cursor).unwrap()["after"], json!([-1, {"uuid": high}]));

        for invalid in [json!(0), json!(low), json!({"uuid": high.to_uppercase()}), json!({"uuid": low, "extra": 0}), json!({"uuid": "invalid"})] {
            let mut bad = sample.clone();
            bad["native_data_scan"]["rows"][0]["key"][1] = invalid;
            assert!(postgres(&bad, None).is_err(), "{bad}");
        }
        sample["native_data_scan"]["rows"].as_array_mut().unwrap().swap(0, 1);
        assert!(postgres(&sample, None).is_err());
    }
}
