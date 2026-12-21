//! Authenticate and validate bounded, read-only table data snapshot receipts.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use database::QueryCancellation;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de, ser::SerializeStruct};

use super::data_key::{KeyPart, same_layout};

use super::{
    Endpoint, Engine, MAX_CA_BYTES, ProbeError, RemoteRelation, Request, Source, WriteEnvironment, driver_path, run_with_driver, run_with_driver_tracked,
    valid_identifier, valid_relation,
};

const RESPONSE_BYTES: u64 = 32 * 1024 * 1024 + 64;
const MAX_ROWS: usize = 10_000;
const MAX_COLUMNS: usize = 128;
const MAX_TYPE_BYTES: usize = 4096;
const MAX_DISPLAY_TEXT_BYTES: usize = 192;
const MAX_DISPLAY_HEX_BYTES: usize = 128;
const TIMEOUT: Duration = Duration::from_secs(30);

/// A validated snapshot from one completed read-only transaction.
#[derive(Debug)]
pub(in super::super) struct DataSnapshot {
    pub(in super::super) engine: Engine,
    pub(in super::super) layout_revision: Option<Digest>,
    pub(in super::super) deletion_supported: bool,
    pub(in super::super) columns: Vec<DataColumn>,
    pub(in super::super) rows: Vec<DataRow>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct DataColumn {
    pub(in super::super) name: String,
    pub(in super::super) data_type: String,
    pub(in super::super) kind: DataKind,
    pub(in super::super) primary_key: usize,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(in super::super) enum DataKind {
    Integer,
    Decimal,
    Float,
    Boolean,
    Text,
    Binary,
    Date,
    Time,
    Datetime,
    Timestamp,
    Uuid,
    Json,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct DataRow {
    pub(in super::super) key: Vec<Digest>,
    #[serde(default)]
    pub(in super::super) revision: Option<Digest>,
    pub(in super::super) cells: Vec<DataCell>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct DataCell {
    pub(in super::super) digest: Digest,
    #[serde(deserialize_with = "display_value")]
    pub(in super::super) display: DisplayValue,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in super::super) enum DisplayValue {
    Null,
    Text { value: String, truncated: bool },
    Blob { hex: String, truncated: bool },
}

impl DisplayValue {
    pub(in super::super) fn display_bytes(&self) -> usize {
        match self {
            Self::Null => 0,
            Self::Text { value, .. } => value.len(),
            Self::Blob { hex, .. } => hex.len(),
        }
    }
}

/// A digest of the entire canonical scalar and its type, independent of display.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(in super::super) struct Digest([u8; 32]);

impl<'de> Deserialize<'de> for Digest {
    fn deserialize<D: Deserializer<'de>>(value: D) -> Result<Self, D::Error> {
        let raw: &str = Deserialize::deserialize(value)?;
        Self::from_hex(raw).ok_or_else(|| de::Error::custom("invalid comparison digest"))
    }
}

impl Digest {
    pub(in super::super) fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub(in super::super) fn bytes(self) -> [u8; 32] {
        self.0
    }

    pub(in super::super) fn from_hex(raw: &str) -> Option<Self> {
        if raw.len() != 64 || !valid_hex(raw) {
            return None;
        }
        let mut decoded = [0; 32];
        let (pairs, _) = raw.as_bytes().as_chunks::<2>();
        for (output, digits) in decoded.iter_mut().zip(pairs) {
            let hex = |byte: u8| if byte.is_ascii_digit() { byte - b'0' } else { byte - b'a' + 10 };
            *output = (hex(digits[0]) << 4) | hex(digits[1]);
        }
        Some(Self(decoded))
    }

    pub(in super::super) fn hex(self) -> String {
        self.0.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

impl Serialize for Digest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut encoded = [0; 64];
        for (byte, pair) in self.0.iter().zip(encoded.as_chunks_mut::<2>().0) {
            pair[0] = HEX[usize::from(byte >> 4)];
            pair[1] = HEX[usize::from(byte & 15)];
        }
        let text = std::str::from_utf8(&encoded).map_err(serde::ser::Error::custom)?;
        serializer.serialize_str(text)
    }
}

fn valid_hex(value: &str) -> bool {
    value.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn display_value<'de, D: Deserializer<'de>>(value: D) -> Result<DisplayValue, D::Error> {
    #[derive(Deserialize)]
    #[serde(tag = "kind", content = "text", rename_all = "lowercase", deny_unknown_fields)]
    enum Wire {
        Null(String),
        Text(String),
        Truncated(String),
        Blob(String),
    }
    match Wire::deserialize(value)? {
        Wire::Null(value) if value.is_empty() => Ok(DisplayValue::Null),
        Wire::Text(value) if value.len() <= MAX_DISPLAY_TEXT_BYTES => Ok(DisplayValue::Text { value, truncated: false }),
        Wire::Truncated(mut value) if value.len() <= MAX_DISPLAY_TEXT_BYTES + '…'.len_utf8() && value.ends_with('…') => {
            value.pop();
            Ok(DisplayValue::Text { value, truncated: true })
        }
        Wire::Blob(mut hex) => {
            let truncated = hex.ends_with('…');
            if truncated {
                hex.pop();
            }
            if hex.len() > MAX_DISPLAY_HEX_BYTES || hex.len() % 2 != 0 || !valid_hex(&hex) || truncated && hex.len() != MAX_DISPLAY_HEX_BYTES {
                return Err(de::Error::custom("invalid binary comparison preview"));
            }
            Ok(DisplayValue::Blob { hex, truncated })
        }
        _ => Err(de::Error::custom("invalid comparison preview")),
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(in super::super) enum DataSnapshotError {
    Driver(ProbeError),
    Issue(DataSnapshotIssue),
}

impl From<ProbeError> for DataSnapshotError {
    fn from(error: ProbeError) -> Self {
        Self::Driver(error)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(in super::super) enum DataSnapshotIssue {
    InvalidRequest,
    TargetUnavailable,
    UnsupportedKey,
    UnsupportedType,
    Limit,
    Cancelled,
    Failed,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    native_data_snapshot: Option<Snapshot>,
    native_data_issue: Option<Issue>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Issue {
    code: DataSnapshotIssue,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    #[serde(default)]
    layout_revision: Option<Digest>,
    #[serde(default)]
    deletion_supported: bool,
    columns: Vec<DataColumn>,
    rows: Vec<DataRow>,
}

pub(in super::super) fn data_snapshot(
    endpoint: Endpoint,
    password: String,
    ca: Option<&str>,
    relation: &RemoteRelation,
    cancellation: &QueryCancellation,
) -> Result<DataSnapshot, DataSnapshotError> {
    if cancellation.is_cancelled() {
        return Err(ProbeError::Cancelled.into());
    }
    if relation.kind != "table" || !valid_relation(endpoint.engine, relation) || ca.is_some_and(|ca| ca.len() > MAX_CA_BYTES || ca.trim().is_empty()) {
        return Err(ProbeError::Rejected.into());
    }
    let request = snapshot_request(&endpoint, &password, ca, relation);
    let response = run_with_driver(&driver_path()?, request, cancellation, TIMEOUT, RESPONSE_BYTES)?;
    if cancellation.is_cancelled() {
        return Err(ProbeError::Cancelled.into());
    }
    parse(&response, endpoint.engine)
}

/// The snapshot request: the table through the profile's read-only connection, and nothing else.
fn snapshot_request<'a>(endpoint: &'a Endpoint, password: &'a str, ca: Option<&'a str>, relation: &'a RemoteRelation) -> Request<'a> {
    Request::new("native-data-snapshot", endpoint, password, ca, Some(relation))
}

fn parse(response: &[u8], engine: Engine) -> Result<DataSnapshot, DataSnapshotError> {
    if response.len() as u64 > RESPONSE_BYTES {
        return Err(ProbeError::InvalidResponse.into());
    }
    let Envelope { native_data_snapshot, native_data_issue } = serde_json::from_slice(response).map_err(|_| ProbeError::InvalidResponse)?;
    match (native_data_snapshot, native_data_issue) {
        (Some(snapshot), None) => snapshot.validate(engine).map_err(DataSnapshotError::from),
        (None, Some(issue)) => Err(DataSnapshotError::Issue(issue.code)),
        _ => Err(ProbeError::InvalidResponse.into()),
    }
}

impl Snapshot {
    fn validate(self, engine: Engine) -> Result<DataSnapshot, ProbeError> {
        if self.columns.is_empty() || self.columns.len() > MAX_COLUMNS || self.rows.len() > MAX_ROWS {
            return Err(ProbeError::InvalidResponse);
        }
        let mut names = BTreeSet::new();
        let mut primary = Vec::new();
        for (index, column) in self.columns.iter().enumerate() {
            if !valid_identifier(&column.name)
                || !names.insert(column.name.as_str())
                || column.data_type.is_empty()
                || column.data_type.len() > MAX_TYPE_BYTES
                || column.data_type.contains('\0')
                || column.primary_key > 0 && matches!(column.kind, DataKind::Json | DataKind::Float)
            {
                return Err(ProbeError::InvalidResponse);
            }
            if column.primary_key > 0 {
                primary.push((column.primary_key, index));
            }
        }
        primary.sort_unstable();
        if primary.is_empty() || !primary.iter().map(|(ordinal, _)| *ordinal).eq(1..=primary.len()) {
            return Err(ProbeError::InvalidResponse);
        }
        let mut keys = BTreeSet::new();
        for row in &self.rows {
            if row.cells.len() != self.columns.len()
                || row.key.len() != primary.len()
                || self.layout_revision.is_some() != row.revision.is_some()
                || !row.key.iter().zip(&primary).all(|(key, (_, column))| {
                    let cell = &row.cells[*column];
                    *key == cell.digest && cell.display != DisplayValue::Null
                })
                || !row.cells.iter().zip(&self.columns).all(|(cell, column)| match cell.display {
                    DisplayValue::Null => true,
                    DisplayValue::Blob { .. } => column.kind == DataKind::Binary,
                    DisplayValue::Text { .. } => column.kind != DataKind::Binary,
                })
                || !keys.insert(&row.key)
            {
                return Err(ProbeError::InvalidResponse);
            }
        }
        Ok(DataSnapshot { engine, layout_revision: self.layout_revision, deletion_supported: self.deletion_supported, columns: self.columns, rows: self.rows })
    }
}

pub(in super::super) const MAX_DATA_TRANSFER_ROWS: usize = 50;
pub(super) const MAX_INDEXED_KEY_PARTS: usize = 16;
const TRANSFER_RESPONSE_BYTES: u64 = 4096;
const TRANSFER_REVIEW_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;
const TRANSFER_REVIEW_SQL_BYTES: usize = 512 * 1024;
// The companion enforces its own 90-second database deadline.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(92);

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct TransferRow {
    pub(in super::super) key: Vec<Digest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in super::super) source_revision: Option<Digest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in super::super) target_revision: Option<Digest>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in super::super) struct IndexedTransferRow {
    pub(in super::super) key: Vec<KeyPart>,
    pub(in super::super) source_revision: Digest,
    pub(in super::super) target_revision: Option<Digest>,
}

impl Serialize for IndexedTransferRow {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let key_name = if self.key.iter().any(|part| part.is_tagged()) { "typed_key" } else { "signed_key" };
        let mut row = serializer.serialize_struct("IndexedTransferRow", 2 + usize::from(self.target_revision.is_some()))?;
        row.serialize_field(key_name, &self.key)?;
        row.serialize_field("source_revision", &self.source_revision)?;
        if let Some(revision) = self.target_revision {
            row.serialize_field("target_revision", &revision)?;
        }
        row.end()
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum TransferRows {
    Digests(Vec<TransferRow>),
    Indexed(Vec<IndexedTransferRow>),
}

impl TransferRows {
    fn len(&self) -> usize {
        match self {
            Self::Digests(rows) => rows.len(),
            Self::Indexed(rows) => rows.len(),
        }
    }

    fn valid(&self) -> bool {
        if !(1..=MAX_DATA_TRANSFER_ROWS).contains(&self.len()) {
            return false;
        }
        match self {
            Self::Digests(rows) => {
                let mut keys = BTreeSet::new();
                rows.iter().all(|row| {
                    (1..=MAX_COLUMNS).contains(&row.key.len())
                        && keys.insert(row.key.as_slice())
                        && (row.source_revision.is_some() || row.target_revision.is_some())
                })
            }
            Self::Indexed(rows) => {
                let layout = &rows[0].key;
                let mut keys = BTreeSet::new();
                (1..=MAX_INDEXED_KEY_PARTS).contains(&layout.len()) && rows.iter().all(|row| same_layout(layout, &row.key) && keys.insert(row.key.as_slice()))
            }
        }
    }

    fn valid_engine(&self, engine: Engine) -> bool {
        match self {
            Self::Digests(_) => true,
            Self::Indexed(rows) => rows.first().is_some_and(|row| row.key.iter().all(|part| part.supported_by(engine))),
        }
    }
}

/// Exact reviewed source and destination revisions. The plan is single-use
/// once applied or once a commit cannot be confirmed.
pub(in super::super) struct DataTransferPlan {
    source_layout: Digest,
    target_layout: Digest,
    rows: TransferRows,
    started: AtomicBool,
}

impl DataTransferPlan {
    pub(in super::super) fn indexed_witness(&self) -> Option<(Digest, Digest, &[IndexedTransferRow])> {
        let TransferRows::Indexed(rows) = &self.rows else { return None };
        Some((self.source_layout, self.target_layout, rows))
    }

    pub(in super::super) fn new(source_layout: Digest, target_layout: Digest, rows: Vec<TransferRow>) -> Self {
        Self { source_layout, target_layout, rows: TransferRows::Digests(rows), started: AtomicBool::new(false) }
    }

    pub(in super::super) fn new_indexed(source_layout: Digest, target_layout: Digest, rows: Vec<IndexedTransferRow>) -> Option<Self> {
        let rows = TransferRows::Indexed(rows);
        rows.valid().then_some(Self { source_layout, target_layout, rows, started: AtomicBool::new(false) })
    }

    pub(in super::super) fn inserted(&self) -> usize {
        match &self.rows {
            TransferRows::Digests(rows) => rows.iter().filter(|row| row.source_revision.is_some() && row.target_revision.is_none()).count(),
            TransferRows::Indexed(rows) => rows.iter().filter(|row| row.target_revision.is_none()).count(),
        }
    }

    pub(in super::super) fn updated(&self) -> usize {
        match &self.rows {
            TransferRows::Digests(rows) => rows.iter().filter(|row| row.source_revision.is_some() && row.target_revision.is_some()).count(),
            TransferRows::Indexed(rows) => rows.iter().filter(|row| row.target_revision.is_some()).count(),
        }
    }

    pub(in super::super) fn deleted(&self) -> usize {
        match &self.rows {
            TransferRows::Digests(rows) => rows.iter().filter(|row| row.source_revision.is_none() && row.target_revision.is_some()).count(),
            TransferRows::Indexed(_) => 0,
        }
    }

    #[cfg(test)]
    pub(in super::super) fn rows(&self) -> &[TransferRow] {
        let TransferRows::Digests(rows) = &self.rows else { panic!("expected digest-key transfer rows") };
        rows
    }
}

#[derive(Clone, Copy)]
pub(in super::super) struct DataTransferEndpoint<'a> {
    pub(in super::super) endpoint: &'a Endpoint,
    pub(in super::super) password: &'a str,
    pub(in super::super) ca: Option<&'a str>,
    pub(in super::super) relation: &'a RemoteRelation,
}

#[derive(Debug, Eq, PartialEq)]
pub(in super::super) struct DataTransferSummary {
    pub(in super::super) inserted: usize,
    pub(in super::super) updated: usize,
    pub(in super::super) deleted: usize,
}

/// The reviewed statements of a transfer, one per row, and whether the apply inserts explicit values into an identity
/// column (SQL Server only): the identity counter of the target table may then advance, even if the apply rolls back.
#[derive(Debug, Eq, PartialEq)]
pub(in super::super) struct DataTransferReview {
    pub(in super::super) statements: Vec<String>,
    pub(in super::super) identity_insert: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub(in super::super) enum DataTransferError {
    NotStarted(ProbeError),
    Conflict,
    Rejected(DataTransferIssue),
    OutcomeUnknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(in super::super) enum DataTransferIssue {
    InvalidRequest,
    TargetUnavailable,
    SourceUnavailable,
    Incompatible,
    UnsupportedTarget,
    DeleteDependencies,
    DeleteVerification,
    Conflict,
    Limit,
    Cancelled,
    Failed,
    CommitUnconfirmed,
}

#[derive(Serialize)]
pub(super) struct TransferPayload<'a> {
    source: Source<'a>,
    object: &'a RemoteRelation,
    environment: WriteEnvironment,
    source_layout: Digest,
    target_layout: Digest,
    rows: &'a TransferRows,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    review: bool,
}

impl<'a> TransferPayload<'a> {
    pub(super) fn source(&self) -> &Source<'a> {
        &self.source
    }

    pub(super) fn object(&self) -> &'a RemoteRelation {
        self.object
    }

    pub(super) fn review(&self) -> bool {
        self.review
    }
}

pub(in super::super) fn review_data_transfer(
    source: DataTransferEndpoint<'_>,
    target: DataTransferEndpoint<'_>,
    environment: WriteEnvironment,
    plan: &DataTransferPlan,
    cancellation: &QueryCancellation,
) -> Result<DataTransferReview, DataTransferError> {
    let not_started = DataTransferError::NotStarted;
    let mut request = transfer_request(source, target, environment, plan).map_err(not_started)?;
    request.source.read_only = true;
    request.native_data_transfer.as_mut().ok_or_else(|| not_started(ProbeError::Rejected))?.review = true;
    let path = driver_path().map_err(not_started)?;
    let response = run_with_driver_tracked(&path, request, cancellation, TRANSFER_TIMEOUT, TRANSFER_REVIEW_RESPONSE_BYTES)
        .map_err(|error| not_started(error.not_started().unwrap_or(ProbeError::DriverFailed)))?;
    parse_transfer_review(&response, plan)
}

pub(in super::super) fn apply_data_transfer(
    source: DataTransferEndpoint<'_>,
    target: DataTransferEndpoint<'_>,
    environment: WriteEnvironment,
    plan: &DataTransferPlan,
    cancellation: &QueryCancellation,
) -> Result<DataTransferSummary, DataTransferError> {
    let not_started = DataTransferError::NotStarted;
    if cancellation.is_cancelled() {
        return Err(not_started(ProbeError::Cancelled));
    }
    let request = transfer_request(source, target, environment, plan).map_err(not_started)?;
    let path = driver_path().map_err(not_started)?;
    if cancellation.is_cancelled() {
        return Err(not_started(ProbeError::Cancelled));
    }
    if plan.started.swap(true, Ordering::Relaxed) {
        return Err(not_started(ProbeError::Rejected));
    }
    let result = run_with_driver_tracked(&path, request, cancellation, TRANSFER_TIMEOUT, TRANSFER_RESPONSE_BYTES)
        .map_err(|error| error.not_started().map_or(DataTransferError::OutcomeUnknown, not_started))
        .and_then(|response| parse_transfer_response(&response, plan));
    if matches!(result, Err(DataTransferError::NotStarted(_) | DataTransferError::Rejected(_))) {
        plan.started.store(false, Ordering::Relaxed);
    }
    result
}

fn transfer_request<'a>(
    source: DataTransferEndpoint<'a>,
    target: DataTransferEndpoint<'a>,
    environment: WriteEnvironment,
    plan: &'a DataTransferPlan,
) -> Result<Request<'a>, ProbeError> {
    const OPERATION: &str = "native-data-transfer";
    let valid = |peer: DataTransferEndpoint<'_>| {
        peer.relation.kind == "table"
            && valid_relation(peer.endpoint.engine, peer.relation)
            && peer.ca.is_none_or(|ca| ca.len() <= MAX_CA_BYTES && !ca.trim().is_empty())
    };
    // SQL Server transfers copy rows between tables of SQL Server alone, as PostgreSQL and MySQL transfers do.
    if !(target.endpoint.engine.supports_full_workspace() || target.endpoint.engine == Engine::SqlServer)
        || source.endpoint.engine != target.endpoint.engine
        || source.endpoint == target.endpoint && source.relation == target.relation
        || !valid(source)
        || !valid(target)
        || !plan.rows.valid()
        || !plan.rows.valid_engine(target.endpoint.engine)
    {
        return Err(ProbeError::Rejected);
    }
    let mut request = Request::new(OPERATION, target.endpoint, target.password, target.ca, Some(target.relation));
    request.source.read_only = false;
    request.native_data_transfer = Some(TransferPayload {
        source: Request::new(OPERATION, source.endpoint, source.password, source.ca, None).source,
        object: source.relation,
        environment,
        source_layout: plan.source_layout,
        target_layout: plan.target_layout,
        rows: &plan.rows,
        review: false,
    });
    Ok(request)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TransferEnvelope {
    native_data_transfer: Option<TransferReceipt>,
    native_data_transfer_issue: Option<TransferIssueReceipt>,
    #[serde(default)]
    change_outcome_unknown: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TransferReceipt {
    rows: usize,
    statements: Option<Vec<String>>,
    /// Sent by SQL Server only, when the transfer inserts into an identity column.
    #[serde(default)]
    identity_insert: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TransferIssueReceipt {
    code: DataTransferIssue,
}

fn parse_transfer_response(response: &[u8], plan: &DataTransferPlan) -> Result<DataTransferSummary, DataTransferError> {
    if response.len() as u64 > TRANSFER_RESPONSE_BYTES {
        return Err(DataTransferError::OutcomeUnknown);
    }
    let reply: TransferEnvelope = serde_json::from_slice(response).map_err(|_| DataTransferError::OutcomeUnknown)?;
    match (reply.native_data_transfer, reply.native_data_transfer_issue, reply.change_outcome_unknown) {
        (Some(receipt), None, false) if receipt.rows == plan.rows.len() && receipt.statements.is_none() => {
            Ok(DataTransferSummary { inserted: plan.inserted(), updated: plan.updated(), deleted: plan.deleted() })
        }
        (None, Some(issue), false) if issue.code == DataTransferIssue::Conflict => Err(DataTransferError::Conflict),
        (None, Some(issue), false) if issue.code != DataTransferIssue::CommitUnconfirmed => Err(DataTransferError::Rejected(issue.code)),
        _ => Err(DataTransferError::OutcomeUnknown),
    }
}

fn parse_transfer_review(response: &[u8], plan: &DataTransferPlan) -> Result<DataTransferReview, DataTransferError> {
    let invalid = || DataTransferError::NotStarted(ProbeError::InvalidResponse);
    if response.len() as u64 > TRANSFER_REVIEW_RESPONSE_BYTES {
        return Err(invalid());
    }
    let reply: TransferEnvelope = serde_json::from_slice(response).map_err(|_| invalid())?;
    match (reply.native_data_transfer, reply.native_data_transfer_issue, reply.change_outcome_unknown) {
        (Some(receipt), None, false) if receipt.rows == plan.rows.len() => {
            let statements = receipt.statements.ok_or_else(invalid)?;
            if statements.len() != receipt.rows
                || statements.iter().any(|statement| statement.trim().is_empty() || statement.contains('\0'))
                || statements.iter().map(String::len).sum::<usize>() > TRANSFER_REVIEW_SQL_BYTES
            {
                return Err(invalid());
            }
            Ok(DataTransferReview { statements, identity_insert: receipt.identity_insert })
        }
        (None, Some(issue), false) if issue.code == DataTransferIssue::Conflict => Err(DataTransferError::Conflict),
        (None, Some(issue), false) if issue.code != DataTransferIssue::CommitUnconfirmed => Err(DataTransferError::Rejected(issue.code)),
        _ => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn sql_server_snapshots_pass_the_wire_gate_only_read_only_and_direct() {
        let endpoint = Endpoint::parse_for(Engine::SqlServer, "reader@localhost:1433 fixture").unwrap();
        let relation = RemoteRelation { schema: "dbo".into(), name: "items".into(), kind: "table".into() };
        let request = snapshot_request(&endpoint, "fixture-password", Some("test-ca"), &relation);
        // The request the comparison sends passes the SQL Server wire gate the driver run applies first.
        assert_eq!(request.validate_wire(), Ok(()));
        let value = serde_json::to_value(&request).unwrap();
        assert_eq!(value.as_object().unwrap().keys().collect::<Vec<_>>(), ["operation", "source", "object"]);
        assert_eq!(
            (&value["operation"], &value["source"]["engine"], &value["source"]["read_only"]),
            (&json!("native-data-snapshot"), &json!("sqlserver"), &json!(true))
        );
        assert_eq!(value["object"], json!({"schema":"dbo","name":"items","kind":"table"}));

        // Each change below leaves a request the SQL Server driver would refuse, so the app never sends it.
        let refused = |change: &dyn Fn(&mut Request<'_>)| {
            let mut request = snapshot_request(&endpoint, "fixture-password", Some("test-ca"), &relation);
            change(&mut request);
            assert_eq!(request.validate_wire(), Err(ProbeError::Rejected));
        };
        refused(&|request| request.source.read_only = false);
        refused(&|request| request.source.ssh_bastion = Some("bastion"));
        refused(&|request| request.source.client_identity_required = true);
        refused(&|request| request.object = None);
        refused(&|request| request.sql = Some("SELECT 1"));
        refused(&|request| request.schema_name = Some("dbo"));
        let browse: &'static super::super::BrowseRequest = Box::leak(Box::default());
        refused(&|request| request.browse = Some(browse));
        let view: &'static RemoteRelation = Box::leak(Box::new(RemoteRelation { schema: "dbo".into(), name: "items".into(), kind: "view".into() }));
        refused(&|request| request.object = Some(view));
        let long: &'static RemoteRelation = Box::leak(Box::new(RemoteRelation { schema: "dbo".into(), name: "n".repeat(129), kind: "table".into() }));
        refused(&|request| request.object = Some(long));
    }

    /// A transfer between two routed PostgreSQL databases sends each side its own chain through the real builder.
    #[test]
    fn transfers_carry_each_side_its_jump_hosts() {
        let chain = |database: &str, names: &[&str]| {
            Endpoint::parse_for(Engine::Postgres, &format!("writer@localhost:5432 {database}"))
                .unwrap()
                .with_ssh_bastion(Some("edge"))
                .unwrap()
                .with_ssh_jumps(&names.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>())
                .unwrap()
        };
        let (origin_endpoint, target_endpoint) = (chain("origin", &["outer", "inner"]), chain("destination", &["only"]));
        let relation = RemoteRelation { schema: "public".into(), name: "items".into(), kind: "table".into() };
        let source = DataTransferEndpoint { endpoint: &origin_endpoint, password: "read", ca: Some("test-ca"), relation: &relation };
        let target = DataTransferEndpoint { endpoint: &target_endpoint, password: "write", ca: Some("test-ca"), relation: &relation };
        let plan = DataTransferPlan::new(
            Digest([1; 32]),
            Digest([2; 32]),
            vec![TransferRow { key: vec![Digest([5; 32])], source_revision: None, target_revision: Some(Digest([6; 32])) }],
        );
        let request = transfer_request(source, target, WriteEnvironment::Staging, &plan).unwrap();
        assert_eq!(request.validate_wire(), Ok(()));
        let value = serde_json::to_value(request).unwrap();
        assert_eq!((&value["source"]["ssh_bastion"], &value["source"]["ssh_jumps"]), (&json!("edge"), &json!(["only"])));
        assert_eq!(value["native_data_transfer"]["source"]["ssh_jumps"], json!(["outer", "inner"]));
    }

    #[test]
    fn sql_server_transfers_pass_the_wire_gate_as_reviews_and_applies_of_direct_connections() {
        let endpoint = |database: &str| Endpoint::parse_for(Engine::SqlServer, &format!("writer@localhost:1433 {database}")).unwrap();
        let (origin_endpoint, target_endpoint) = (endpoint("origin"), endpoint("destination"));
        let origin = RemoteRelation { schema: "dbo".into(), name: "items".into(), kind: "table".into() };
        let destination = RemoteRelation { schema: "sales".into(), name: "items".into(), kind: "table".into() };
        let source = DataTransferEndpoint { endpoint: &origin_endpoint, password: "read", ca: Some("test-ca"), relation: &origin };
        let target = DataTransferEndpoint { endpoint: &target_endpoint, password: "write", ca: Some("test-ca"), relation: &destination };
        let row = |key, target_revision| IndexedTransferRow { key: vec![KeyPart::Integer(key)], source_revision: Digest([3; 32]), target_revision };
        let indexed = DataTransferPlan::new_indexed(Digest([1; 32]), Digest([2; 32]), vec![row(-7, None), row(9, Some(Digest([4; 32])))]).unwrap();
        let digests = DataTransferPlan::new(
            Digest([1; 32]),
            Digest([2; 32]),
            vec![TransferRow { key: vec![Digest([5; 32])], source_revision: None, target_revision: Some(Digest([6; 32])) }],
        );
        // The review and the apply the transfer flow builds, as review_data_transfer and apply_data_transfer send them.
        let review = |plan| {
            let mut request = transfer_request(source, target, WriteEnvironment::Staging, plan).unwrap();
            request.source.read_only = true;
            request.native_data_transfer.as_mut().unwrap().review = true;
            request
        };
        let apply = |plan| transfer_request(source, target, WriteEnvironment::Staging, plan).unwrap();
        for plan in [&indexed, &digests] {
            assert_eq!(review(plan).validate_wire(), Ok(()));
            assert_eq!(apply(plan).validate_wire(), Ok(()));
        }
        let value = serde_json::to_value(apply(&indexed)).unwrap();
        assert_eq!((&value["source"]["engine"], &value["source"]["read_only"]), (&json!("sqlserver"), &json!(false)));
        assert_eq!(value["native_data_transfer"]["source"]["read_only"], true);
        assert_eq!(value["native_data_transfer"]["rows"][0]["signed_key"], json!([-7]));

        // Each change below leaves a request the SQL Server driver would refuse, so the app never sends it.
        let refused = |request: &mut Request<'_>, change: &dyn Fn(&mut Request<'_>)| {
            change(request);
            assert_eq!(request.validate_wire(), Err(ProbeError::Rejected));
        };
        refused(&mut review(&indexed), &|request| request.source.read_only = false);
        refused(&mut apply(&indexed), &|request| request.source.read_only = true);
        refused(&mut apply(&indexed), &|request| request.native_data_transfer.as_mut().unwrap().review = true);
        refused(&mut review(&indexed), &|request| request.native_data_transfer.as_mut().unwrap().review = false);
        refused(&mut apply(&indexed), &|request| request.source.ssh_bastion = Some("bastion"));
        refused(&mut apply(&indexed), &|request| request.source.client_identity_required = true);
        refused(&mut apply(&indexed), &|request| request.native_data_transfer.as_mut().unwrap().source.read_only = false);
        refused(&mut apply(&indexed), &|request| request.native_data_transfer.as_mut().unwrap().source.ssh_bastion = Some("bastion"));
        refused(&mut apply(&indexed), &|request| request.native_data_transfer.as_mut().unwrap().source.ca_certificate_pem = Some(" "));
        refused(&mut apply(&indexed), &|request| request.native_data_transfer.as_mut().unwrap().source.engine = "postgres");
        refused(&mut apply(&indexed), &|request| request.native_data_transfer = None);
        refused(&mut apply(&indexed), &|request| request.object = None);
        refused(&mut apply(&indexed), &|request| request.sql = Some("SELECT 1"));
        let view: &'static RemoteRelation = Box::leak(Box::new(RemoteRelation { schema: "dbo".into(), name: "items".into(), kind: "view".into() }));
        refused(&mut apply(&indexed), &|request| request.object = Some(view));
        refused(&mut apply(&indexed), &|request| request.native_data_transfer.as_mut().unwrap().object = view);
        let long: &'static RemoteRelation = Box::leak(Box::new(RemoteRelation { schema: "dbo".into(), name: "n".repeat(129), kind: "table".into() }));
        refused(&mut apply(&indexed), &|request| request.native_data_transfer.as_mut().unwrap().object = long);
        // A transfer payload is admitted by no other SQL Server operation.
        refused(&mut review(&indexed), &|request| request.operation = "native-data-snapshot");

        // No transfer is built between engines, and SQL Server keys are integers.
        let postgres = Endpoint::parse_for(Engine::Postgres, "writer@localhost:5432 origin").unwrap();
        let mixed = DataTransferEndpoint { endpoint: &postgres, ..source };
        assert!(matches!(transfer_request(mixed, target, WriteEnvironment::Staging, &indexed), Err(ProbeError::Rejected)));
        let uuid = IndexedTransferRow { key: vec![KeyPart::Uuid { uuid: uuid::Uuid::nil() }], source_revision: Digest([3; 32]), target_revision: None };
        let uuid = DataTransferPlan::new_indexed(Digest([1; 32]), Digest([2; 32]), vec![uuid]).unwrap();
        assert!(matches!(transfer_request(source, target, WriteEnvironment::Staging, &uuid), Err(ProbeError::Rejected)));
    }

    #[test]
    fn sql_server_reviews_carry_whether_an_identity_counter_may_advance() {
        let plan = DataTransferPlan::new(
            Digest([1; 32]),
            Digest([2; 32]),
            vec![TransferRow { key: vec![Digest([5; 32])], source_revision: Some(Digest([6; 32])), target_revision: None }],
        );
        let review = |json: &str| parse_transfer_review(json.as_bytes(), &plan);
        let statement = "INSERT INTO [dbo].[auto] ([id]) VALUES (CONVERT(int,@p1))";
        assert_eq!(
            review(&format!(r#"{{"native_data_transfer":{{"rows":1,"statements":["{statement}"],"identity_insert":true}}}}"#)),
            Ok(DataTransferReview { statements: vec![statement.into()], identity_insert: true })
        );
        // PostgreSQL and MySQL replies carry no such field.
        assert_eq!(
            review(&format!(r#"{{"native_data_transfer":{{"rows":1,"statements":["{statement}"]}}}}"#)),
            Ok(DataTransferReview { statements: vec![statement.into()], identity_insert: false })
        );
        assert_eq!(
            review(r#"{"native_data_transfer":{"rows":1,"statements":["x"],"identity_insert":"yes"}}"#),
            Err(DataTransferError::NotStarted(ProbeError::InvalidResponse))
        );
        assert_eq!(
            parse_transfer_response(br#"{"native_data_transfer":{"rows":1,"identity_insert":true}}"#, &plan),
            Ok(DataTransferSummary { inserted: 1, updated: 0, deleted: 0 })
        );
    }

    #[test]
    fn signed_transfer_rows_form_a_single_bounded_insert_update_batch() {
        let row = |key: Vec<i64>, target_revision| IndexedTransferRow {
            key: key.into_iter().map(KeyPart::Integer).collect(),
            source_revision: Digest([3; 32]),
            target_revision,
        };
        let create = |rows| DataTransferPlan::new_indexed(Digest([1; 32]), Digest([2; 32]), rows);
        let insert = row(vec![i64::MIN, 2], None);
        let update = row(vec![i64::MIN, 7], Some(Digest([4; 32])));
        let plan = create(vec![insert.clone(), update.clone()]).unwrap();
        assert_eq!((plan.inserted(), plan.updated(), plan.deleted()), (1, 1, 0));
        let wire = serde_json::to_value(&plan.rows).unwrap();
        assert_eq!(
            wire,
            json!([
                {"signed_key": [i64::MIN, 2], "source_revision": "03".repeat(32)},
                {"signed_key": [i64::MIN, 7], "source_revision": "03".repeat(32), "target_revision": "04".repeat(32)}
            ])
        );
        assert_eq!(parse_transfer_response(br#"{"native_data_transfer":{"rows":2}}"#, &plan), Ok(DataTransferSummary { inserted: 1, updated: 1, deleted: 0 }));
        for invalid in [
            Vec::new(),
            vec![insert.clone(), insert],
            vec![update, row(vec![1], None)],
            vec![row(vec![0; MAX_INDEXED_KEY_PARTS + 1], None)],
            (0..=MAX_DATA_TRANSFER_ROWS).map(|key| row(vec![key as i64], None)).collect(),
        ] {
            assert!(create(invalid).is_none());
        }
    }

    #[test]
    fn uuid_transfer_rows_preserve_wire_types_and_reject_mixed_layouts() {
        let high = "ffffffff-ffff-ffff-ffff-ffffffffffff";
        let row = IndexedTransferRow {
            key: vec![KeyPart::Integer(-5), KeyPart::Uuid { uuid: uuid::Uuid::parse_str(high).unwrap() }],
            source_revision: Digest([3; 32]),
            target_revision: None,
        };
        let plan = DataTransferPlan::new_indexed(Digest([1; 32]), Digest([2; 32]), vec![row.clone()]).unwrap();
        assert_eq!(serde_json::to_value(&plan.rows).unwrap(), json!([{"typed_key": [-5, {"uuid": high}], "source_revision": "03".repeat(32)}]));
        assert!(plan.rows.valid_engine(Engine::Postgres));
        assert!(!plan.rows.valid_engine(Engine::Mysql));
        let shifted = IndexedTransferRow { key: row.key.iter().copied().rev().collect(), ..row.clone() };
        assert!(DataTransferPlan::new_indexed(Digest([1; 32]), Digest([2; 32]), vec![row, shifted]).is_none());
    }

    #[test]
    fn uint64_transfer_rows_are_tagged_even_below_the_signed_limit() {
        let row = |unsigned| IndexedTransferRow {
            key: vec![KeyPart::Integer(-1), KeyPart::Unsigned { unsigned }],
            source_revision: Digest([3; 32]),
            target_revision: None,
        };
        let plan = DataTransferPlan::new_indexed(Digest([1; 32]), Digest([2; 32]), vec![row(0), row(u64::MAX)]).unwrap();
        let wire = serde_json::to_value(&plan.rows).unwrap();
        assert_eq!(wire[0]["typed_key"], json!([-1, {"unsigned": "0"}]));
        assert_eq!(wire[1]["typed_key"], json!([-1, {"unsigned": "18446744073709551615"}]));
        assert!(plan.rows.valid_engine(Engine::Mysql));
        assert!(!plan.rows.valid_engine(Engine::Postgres));
    }

    fn fixture() -> Value {
        json!({"native_data_snapshot":{
            "columns":[
                {"name":"tenant.id","data_type":"integer","kind":"integer","primary_key":2},
                {"name":"Odd\"key","data_type":"text","kind":"text","primary_key":1},
                {"name":"bytes","data_type":"bytea","kind":"binary","primary_key":0}
            ],
            "rows":[{
                "key":["b".repeat(64),"a".repeat(64)],
                "cells":[
                    {"digest":"a".repeat(64),"display":{"kind":"text","text":"73"}},
                    {"digest":"b".repeat(64),"display":{"kind":"text","text":"x"}},
                    {"digest":"c".repeat(64),"display":{"kind":"blob","text":"00ff"}}
                ]
            }]
        }})
    }

    fn parse_fixture(value: &Value) -> Result<DataSnapshot, DataSnapshotError> {
        parse(&serde_json::to_vec(value).unwrap(), Engine::Postgres)
    }

    #[test]
    fn table_data_snapshot_validates_complete_composite_key_and_binary_preview() {
        let value = fixture();
        let snapshot = parse_fixture(&value).unwrap();
        assert_eq!(snapshot.columns[1].name, "Odd\"key");
        assert_eq!(snapshot.rows[0].key, [snapshot.rows[0].cells[1].digest, snapshot.rows[0].cells[0].digest]);
        assert_eq!(snapshot.rows[0].cells[2].display, DisplayValue::Blob { hex: "00ff".into(), truncated: false });

        let cases = [
            ("/native_data_snapshot/columns/0/primary_key", json!(3)),
            ("/native_data_snapshot/columns/0/name", json!("Odd\"key")),
            ("/native_data_snapshot/rows/0/cells/0/display", json!({"kind":"null","text":""})),
            ("/native_data_snapshot/rows/0/cells/2/display/text", json!("24…")),
            ("/native_data_snapshot/rows/0/key/1", json!("d".repeat(64))),
            ("/native_data_snapshot/rows/0/cells/2/digest", json!("uppercase")),
        ];
        for (pointer, replacement) in cases {
            let mut bad = value.clone();
            *bad.pointer_mut(pointer).unwrap() = replacement;
            assert!(matches!(parse_fixture(&bad), Err(DataSnapshotError::Driver(ProbeError::InvalidResponse))), "{pointer}");
        }
        let mut duplicate = value.clone();
        let rows = duplicate["native_data_snapshot"]["rows"].as_array_mut().unwrap();
        rows.push(rows[0].clone());
        assert!(matches!(parse_fixture(&duplicate), Err(DataSnapshotError::Driver(ProbeError::InvalidResponse))));
    }

    #[test]
    fn table_data_snapshot_keeps_known_issue_distinct_from_malformed_response() {
        let issue = br#"{"native_data_issue":{"code":"unsupported_key"}}"#;
        assert!(matches!(parse(issue, Engine::Mysql), Err(DataSnapshotError::Issue(DataSnapshotIssue::UnsupportedKey))));
        let mut both = fixture();
        both["native_data_issue"] = json!({"code":"limit"});
        assert!(matches!(parse_fixture(&both), Err(DataSnapshotError::Driver(ProbeError::InvalidResponse))));
    }

    #[test]
    fn table_transfer_checks_complete_receipt_and_never_misclassifies_unknown_commit() {
        let proof = |byte| Digest([byte; 32]);
        let plan = DataTransferPlan::new(
            proof(1),
            proof(2),
            vec![
                TransferRow { key: vec![proof(3), proof(4)], source_revision: Some(proof(5)), target_revision: None },
                TransferRow { key: vec![proof(3), proof(6)], source_revision: Some(proof(7)), target_revision: Some(proof(8)) },
                TransferRow { key: vec![proof(3), proof(9)], source_revision: None, target_revision: Some(proof(10)) },
            ],
        );
        let response = |json: &str| parse_transfer_response(json.as_bytes(), &plan);
        assert_eq!(response(r#"{"native_data_transfer":{"rows":3}}"#), Ok(DataTransferSummary { inserted: 1, updated: 1, deleted: 1 }));
        assert_eq!(response(r#"{"native_data_transfer_issue":{"code":"conflict"}}"#), Err(DataTransferError::Conflict));
        assert_eq!(
            response(r#"{"native_data_transfer_issue":{"code":"delete_dependencies"}}"#),
            Err(DataTransferError::Rejected(DataTransferIssue::DeleteDependencies))
        );
        assert_eq!(
            response(r#"{"native_data_transfer_issue":{"code":"delete_verification"}}"#),
            Err(DataTransferError::Rejected(DataTransferIssue::DeleteVerification))
        );
        assert_eq!(
            response(r#"{"native_data_transfer_issue":{"code":"unsupported_target"}}"#),
            Err(DataTransferError::Rejected(DataTransferIssue::UnsupportedTarget))
        );
        for unknown in [
            r#"{"native_data_transfer":{"rows":1}}"#,
            r#"{"native_data_transfer_issue":{"code":"commit_unconfirmed"},"change_outcome_unknown":true}"#,
            r#"{"native_data_transfer_issue":{"code":"conflict"},"change_outcome_unknown":true}"#,
            r#"{"native_data_transfer_issue":{"code":"commit_unconfirmed"}}"#,
            r#"{"native_data_transfer":{"rows":3},"native_data_transfer_issue":{"code":"conflict"}}"#,
            r#"{malformed"#,
        ] {
            assert_eq!(response(unknown), Err(DataTransferError::OutcomeUnknown));
        }
    }

    #[test]
    fn table_transfer_wire_binds_exact_revisions_and_read_only_source() {
        let endpoint = |database: &str| Endpoint::parse_for(Engine::Postgres, &format!("fixture@localhost:5432 {database}")).unwrap();
        let relation = |schema: &str| RemoteRelation { schema: schema.into(), name: "odd.\"table".into(), kind: "table".into() };
        let (source, target) = (endpoint("source"), endpoint("target"));
        let (origin, destination) = (relation("Source.Schema"), relation("Target.Schema"));
        let source = DataTransferEndpoint { endpoint: &source, password: "read", ca: None, relation: &origin };
        let target = DataTransferEndpoint { endpoint: &target, password: "write", ca: None, relation: &destination };
        let plan = DataTransferPlan::new(
            Digest([10; 32]),
            Digest([11; 32]),
            vec![
                TransferRow { key: vec![Digest([12; 32])], source_revision: Some(Digest([13; 32])), target_revision: None },
                TransferRow { key: vec![Digest([14; 32])], source_revision: None, target_revision: Some(Digest([15; 32])) },
            ],
        );
        let request = transfer_request(source, target, WriteEnvironment::Staging, &plan).unwrap();
        let value = serde_json::to_value(request).unwrap();
        assert_eq!(value["operation"], "native-data-transfer");
        assert_eq!(value["source"]["database"], "target");
        assert_eq!(value["source"]["read_only"], false);
        assert_eq!(value["object"]["schema"], "Target.Schema");
        let payload = &value["native_data_transfer"];
        assert_eq!(payload["source"]["database"], "source");
        assert_eq!(payload["source"]["read_only"], true);
        assert_eq!(payload["object"]["schema"], "Source.Schema");
        assert_eq!(payload["environment"], "staging");
        assert_eq!(payload["source_layout"], "0a".repeat(32));
        assert_eq!(payload["target_layout"], "0b".repeat(32));
        assert_eq!(payload["rows"][0]["key"][0], "0c".repeat(32));
        assert_eq!(payload["rows"][0]["source_revision"], "0d".repeat(32));
        assert!(payload["rows"][0].get("target_revision").is_none());
        assert_eq!(payload["rows"][1]["key"][0], "0e".repeat(32));
        assert!(payload["rows"][1].get("source_revision").is_none());
        assert_eq!(payload["rows"][1]["target_revision"], "0f".repeat(32));
    }

    #[test]
    fn table_transfer_accepts_target_only_proof_but_rejects_missing_both_revisions() {
        let proof = |byte| Digest([byte; 32]);
        for engine in [Engine::Postgres, Engine::Mysql] {
            let endpoint = |database| Endpoint::parse_for(engine, &format!("fixture@localhost:5432 {database}")).unwrap();
            let relation = |schema: &str| RemoteRelation { schema: schema.into(), name: "fixture".into(), kind: "table".into() };
            let (source, target) = (endpoint("origin"), endpoint("destination"));
            let (origin, destination) = (relation("origin"), relation("destination"));
            let source = DataTransferEndpoint { endpoint: &source, password: "read", ca: None, relation: &origin };
            let target = DataTransferEndpoint { endpoint: &target, password: "write", ca: None, relation: &destination };
            let plan =
                |target_revision| DataTransferPlan::new(proof(1), proof(2), vec![TransferRow { key: vec![proof(5)], source_revision: None, target_revision }]);
            let deletion = plan(Some(proof(4)));
            let request = transfer_request(source, target, WriteEnvironment::Staging, &deletion).unwrap();
            let value = serde_json::to_value(request).unwrap();
            let row = &value["native_data_transfer"]["rows"][0];
            assert!(row.get("source_revision").is_none());
            assert_eq!(row["target_revision"], "04".repeat(32));

            assert!(matches!(transfer_request(source, target, WriteEnvironment::Staging, &plan(None)), Err(ProbeError::Rejected)));
        }
    }

    #[test]
    fn table_snapshot_rejects_partially_present_transfer_evidence() {
        let mut fixture = fixture();
        let snapshot = &mut fixture["native_data_snapshot"];
        snapshot["layout_revision"] = json!("1".repeat(64));
        let result = parse_fixture(&fixture);
        assert!(matches!(result, Err(DataSnapshotError::Driver(ProbeError::InvalidResponse))));
        fixture["native_data_snapshot"]["rows"][0]["revision"] = json!("2".repeat(64));
        let complete = parse_fixture(&fixture).unwrap();
        assert!(complete.layout_revision.is_some() && complete.rows[0].revision.is_some());
    }

    #[test]
    fn table_snapshot_requires_explicit_deletion_capability() {
        let mut fixture = fixture();
        assert!(!parse_fixture(&fixture).unwrap().deletion_supported);
        for supported in [false, true] {
            fixture["native_data_snapshot"]["deletion_supported"] = json!(supported);
            assert_eq!(parse_fixture(&fixture).unwrap().deletion_supported, supported);
        }
        fixture["native_data_snapshot"]["deletion_supported"] = Value::Null;
        assert!(matches!(parse_fixture(&fixture), Err(DataSnapshotError::Driver(ProbeError::InvalidResponse))));
    }
}
