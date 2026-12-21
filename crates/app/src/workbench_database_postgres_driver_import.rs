//! Capture local import bytes and send an immutable reviewed import to the native companion.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use database::{Cell, ExportFormat, Preview, QueryCancellation};
use serde::{Deserialize, Serialize};

pub(in super::super) use crate::workbench::database_glue::import_file::CaptureError;
use crate::workbench::database_glue::import_file::CapturedFile;

use super::{
    Endpoint, MAX_CA_BYTES, ProbeError, RemoteRelation, Request, WriteEnvironment, driver_path, run_with_driver, run_with_driver_tracked, valid_identifier,
    valid_relation,
};

#[cfg(test)]
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ROWS: usize = 10_000;
const MAX_FIELDS: usize = 512;
const MAX_SAMPLE_ROWS: usize = 20;
const MAX_SAMPLE_COLUMNS: usize = 20;
const MAX_TYPE_BYTES: usize = 4096;
const MAX_CELL_BYTES: usize = 192;
const RESPONSE_BYTES: u64 = 2 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Clone)]
pub(in super::super) struct SourceFile {
    name: Arc<str>,
    format: ImportSourceFormat,
    contents: Arc<str>,
}

#[derive(Clone)]
enum ImportSourceFormat {
    File(ExportFormat),
    SqliteSnapshot { columns: Arc<BTreeMap<String, &'static str>>, rows: usize },
}

impl SourceFile {
    pub(in super::super) fn capture(path: &Path, cancellation: &QueryCancellation) -> Result<Self, CaptureError> {
        let file = CapturedFile::capture(path, cancellation)?;
        let contents = crate::texttools::base64_encode(&file.contents).into();
        if cancellation.is_cancelled() {
            return Err(CaptureError::Cancelled);
        }
        Ok(Self { name: file.name, format: ImportSourceFormat::File(file.format), contents })
    }

    pub(in super::super) fn name(&self) -> &str {
        &self.name
    }

    pub(in super::super) fn from_sqlite_snapshot(name: String, snapshot: &database::SqlitePostgresSnapshot) -> Result<Self, ProbeError> {
        if snapshot.rows == 0 || snapshot.rows > MAX_ROWS || snapshot.json_lines.is_empty() || snapshot.json_lines.len() > 16 * 1024 * 1024 {
            return Err(ProbeError::Rejected);
        }
        Ok(Self {
            name: name.into(),
            format: ImportSourceFormat::SqliteSnapshot {
                columns: Arc::new(snapshot.columns.iter().map(|column| (column.name.clone(), column.postgres_type)).collect()),
                rows: snapshot.rows,
            },
            contents: crate::texttools::base64_encode(&snapshot.json_lines).into(),
        })
    }

    pub(in super::super) fn is_sqlite_snapshot(&self) -> bool {
        matches!(self.format, ImportSourceFormat::SqliteSnapshot { .. })
    }

    pub(in super::super) fn snapshot_types(&self) -> Option<&Arc<BTreeMap<String, &'static str>>> {
        match &self.format {
            ImportSourceFormat::SqliteSnapshot { columns, .. } => Some(columns),
            ImportSourceFormat::File(_) => None,
        }
    }

    pub(in super::super) fn file_format(&self) -> Option<ExportFormat> {
        match self.format {
            ImportSourceFormat::File(format) => Some(format),
            ImportSourceFormat::SqliteSnapshot { .. } => None,
        }
    }
}

#[derive(Clone, Copy)]
pub(in super::super) struct ImportConnection<'a> {
    pub(in super::super) endpoint: &'a Endpoint,
    pub(in super::super) password: &'a str,
    pub(in super::super) ca: Option<&'a str>,
    pub(in super::super) environment: WriteEnvironment,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(in super::super) struct ImportMapping {
    pub(in super::super) source: String,
    pub(in super::super) target: String,
}

#[derive(Debug, Eq, PartialEq)]
pub(in super::super) struct ImportInspection {
    pub(in super::super) rows: usize,
    pub(in super::super) source_fields: Vec<String>,
    pub(in super::super) target_fields: Vec<ImportTargetField>,
}

#[derive(Debug, Eq, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct ImportTargetField {
    pub(in super::super) name: String,
    pub(in super::super) data_type: String,
    pub(in super::super) required: bool,
}

pub(in super::super) struct ImportReview {
    pub(in super::super) inspection: ImportInspection,
    pub(in super::super) preview: Preview,
    endpoint: Endpoint,
    ca: Option<String>,
    environment: WriteEnvironment,
    relation: RemoteRelation,
    file: SourceFile,
    mapping: Vec<ImportMapping>,
    digest: String,
    already_matches: bool,
    started: AtomicBool,
}

#[derive(Debug, Eq, PartialEq)]
pub(in super::super) enum ImportError {
    Driver(ProbeError),
    Issue(ImportIssue),
    SnapshotColumnType { name: String, expected: &'static str, actual: String },
}

impl From<ProbeError> for ImportError {
    fn from(error: ProbeError) -> Self {
        Self::Driver(error)
    }
}

impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Driver(error) => error.fmt(f),
            Self::Issue(issue) => issue.fmt(f),
            Self::SnapshotColumnType { name, expected, actual } => write!(f, "Column {name} requires {expected} in PostgreSQL, found {actual}."),
        }
    }
}

impl std::error::Error for ImportError {}

#[derive(Debug, Eq, PartialEq)]
pub(in super::super) enum ImportApplyError {
    NotStarted(ImportError),
    Rejected(ImportIssue),
    OutcomeUnknown,
}

impl fmt::Display for ImportApplyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotStarted(error) => error.fmt(f),
            Self::Rejected(issue) => issue.fmt(f),
            Self::OutcomeUnknown => f.write_str("The import commit could not be confirmed. Check the destination before retrying."),
        }
    }
}

impl std::error::Error for ImportApplyError {}

#[derive(Serialize)]
pub(super) struct Payload<'a> {
    format: &'static str,
    contents: &'a str,
    environment: WriteEnvironment,
    #[serde(skip_serializing_if = "Option::is_none")]
    source_types: Option<&'a BTreeMap<String, &'static str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mapping: Option<&'a [ImportMapping]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    digest: Option<&'a str>,
}

impl Payload<'_> {
    /// Whether the payload is exactly what a SQL Server import sends for the operation: a CSV or JSON Lines document
    /// (never a SQLite copy), a mapping onto SQL Server column names except for an inspection, and a digest only to
    /// apply. Source names are document fields, not SQL Server names, so only the shared bounds apply to them.
    pub(super) fn valid_for_sqlserver(&self, operation: &str) -> bool {
        matches!(self.format, "csv" | "jsonl")
            && self.source_types.is_none()
            && match operation {
                "native-import-inspect" => self.mapping.is_none(),
                "native-import-preview" | "native-import-apply" => {
                    self.mapping.is_some_and(|mapping| valid_mapping(mapping) && mapping.iter().all(|field| super::valid_sql_server_identifier(&field.target)))
                }
                _ => false,
            }
            && self.digest.is_some() == (operation == "native-import-apply")
    }
}

fn request<'a>(
    operation: &'static str,
    connection: ImportConnection<'a>,
    relation: &'a RemoteRelation,
    file: &'a SourceFile,
    mapping: Option<&'a [ImportMapping]>,
    digest: Option<&'a str>,
    cancellation: &QueryCancellation,
) -> Result<Request<'a>, ProbeError> {
    if cancellation.is_cancelled() {
        return Err(ProbeError::Cancelled);
    }
    // SQL Server imports files only; a SQLite copy stays PostgreSQL's.
    if !(connection.endpoint.engine.supports_full_workspace() || connection.endpoint.engine == super::Engine::SqlServer)
        || (file.is_sqlite_snapshot() && connection.endpoint.engine != super::Engine::Postgres)
        || relation.kind != "table"
        || !valid_relation(connection.endpoint.engine, relation)
        || connection.ca.is_some_and(|ca| ca.len() > MAX_CA_BYTES || ca.trim().is_empty())
        || mapping.is_some_and(|mapping| !valid_mapping(mapping))
    {
        return Err(ProbeError::Rejected);
    }
    let mut request = Request::new(operation, connection.endpoint, connection.password, connection.ca, Some(relation));
    request.source.read_only = digest.is_none();
    let format = match file.format {
        ImportSourceFormat::File(ExportFormat::Csv) => "csv",
        ImportSourceFormat::File(ExportFormat::JsonLines) => "jsonl",
        ImportSourceFormat::SqliteSnapshot { .. } => "sqlite-jsonl",
    };
    request.native_import = Some(Payload {
        format,
        contents: &file.contents,
        environment: connection.environment,
        source_types: file.snapshot_types().map(Arc::as_ref),
        mapping,
        digest,
    });
    Ok(request)
}

fn valid_mapping(mapping: &[ImportMapping]) -> bool {
    let mut sources = BTreeSet::new();
    let mut targets = BTreeSet::new();
    !mapping.is_empty()
        && mapping.len() <= MAX_FIELDS
        && mapping.iter().all(|field| {
            valid_identifier(&field.source) && valid_identifier(&field.target) && sources.insert(field.source.as_str()) && targets.insert(field.target.as_str())
        })
}

#[derive(Debug, Eq, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct ImportIssue {
    pub(in super::super) code: ImportIssueCode,
    pub(in super::super) row: Option<usize>,
    pub(in super::super) field: Option<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(in super::super) enum ImportIssueCode {
    InvalidRequest,
    InvalidDocument,
    InvalidMapping,
    TargetUnavailable,
    InvalidValue,
    MissingRequired,
    ReviewChanged,
    Conflict,
    Limit,
    Cancelled,
    Failed,
    CommitUnconfirmed,
}

impl fmt::Display for ImportIssue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use ImportIssueCode::*;
        f.write_str(match self.code {
            InvalidRequest => "The import request was rejected.",
            InvalidDocument => "The import file format is invalid.",
            InvalidMapping => "The import column mapping is invalid.",
            TargetUnavailable => "The destination table is no longer available for import.",
            InvalidValue => "A value cannot be imported into the mapped column.",
            MissingRequired => "Map every required destination column.",
            ReviewChanged => "The file or destination metadata differs from the review.",
            Conflict => "A destination constraint rejected the import.",
            Limit => "The import exceeds a supported limit.",
            Cancelled => "Import cancelled.",
            Failed => "The database could not complete the import.",
            CommitUnconfirmed => "The import commit could not be confirmed.",
        })?;
        if let Some(row) = self.row {
            write!(f, " Data row {row}.")?;
        }
        if let Some(field) = self.field {
            write!(f, " Source field {field}.")?;
        }
        Ok(())
    }
}

impl ImportReview {
    pub(in super::super) fn already_matches(&self) -> bool {
        self.already_matches
    }

    pub(in super::super) fn rows(&self) -> usize {
        self.inspection.rows
    }
}

pub(in super::super) fn inspect_import(
    connection: ImportConnection<'_>,
    relation: &RemoteRelation,
    file: &SourceFile,
    cancellation: &QueryCancellation,
) -> Result<ImportInspection, ImportError> {
    let request = request("native-import-inspect", connection, relation, file, None, None, cancellation)?;
    let data = read_review_response(request, cancellation)?;
    if data.digest.is_some() || data.preview.is_some() || data.already_matches {
        return Err(ProbeError::InvalidResponse.into());
    }
    let inspection = data.into_inspection()?;
    check_snapshot_target(file, &inspection, None)?;
    Ok(inspection)
}

fn check_snapshot_target(file: &SourceFile, inspection: &ImportInspection, mapping: Option<&[ImportMapping]>) -> Result<(), ImportError> {
    let ImportSourceFormat::SqliteSnapshot { columns, rows } = &file.format else { return Ok(()) };
    let invalid = || ImportError::Issue(ImportIssue { code: ImportIssueCode::InvalidMapping, row: None, field: None });
    if inspection.rows != *rows || inspection.source_fields.len() != columns.len() || inspection.source_fields.iter().any(|name| !columns.contains_key(name)) {
        return Err(ProbeError::InvalidResponse.into());
    }
    let targets: BTreeMap<_, _> = inspection.target_fields.iter().map(|field| (&field.name, field.data_type.as_str())).collect();
    if targets.len() != columns.len() {
        return Err(invalid());
    }
    if let Some(mapping) = mapping {
        if mapping.len() != columns.len() || !valid_mapping(mapping) {
            return Err(invalid());
        }
        for pair in mapping {
            let expected = *columns.get(&pair.source).ok_or_else(invalid)?;
            let actual = *targets.get(&pair.target).ok_or_else(invalid)?;
            if !actual.eq_ignore_ascii_case(expected) {
                return Err(ImportError::SnapshotColumnType { name: pair.source.clone(), expected, actual: actual.to_owned() });
            }
        }
    } else {
        let mut available = BTreeMap::new();
        for actual in targets.values() {
            *available.entry(actual.to_ascii_uppercase()).or_insert(0usize) += 1;
        }
        for (name, &expected) in columns.iter() {
            let count = available.entry(expected.to_owned()).or_default();
            if *count == 0 {
                if let Some(&actual) = targets.get(name)
                    && !actual.eq_ignore_ascii_case(expected)
                {
                    return Err(ImportError::SnapshotColumnType { name: name.clone(), expected, actual: actual.to_owned() });
                }
                return Err(invalid());
            }
            *count -= 1;
        }
    }
    Ok(())
}

pub(in super::super) fn preview_import(
    connection: ImportConnection<'_>,
    relation: &RemoteRelation,
    file: &SourceFile,
    mapping: &[ImportMapping],
    cancellation: &QueryCancellation,
) -> Result<ImportReview, ImportError> {
    let request = request("native-import-preview", connection, relation, file, Some(mapping), None, cancellation)?;
    let mut data = read_review_response(request, cancellation)?;
    let digest = data.digest.take().filter(|digest| valid_digest(digest)).ok_or(ProbeError::InvalidResponse)?;
    let sample = data.preview.take().ok_or(ProbeError::InvalidResponse)?;
    let already_matches = data.already_matches;
    if already_matches && !file.is_sqlite_snapshot() {
        return Err(ProbeError::InvalidResponse.into());
    }
    let inspection = data.into_inspection()?;
    check_snapshot_target(file, &inspection, Some(mapping))?;
    if !inspection.accepts(mapping) {
        return Err(ProbeError::InvalidResponse.into());
    }
    Ok(ImportReview {
        preview: sample.into_preview(inspection.rows, mapping)?,
        inspection,
        endpoint: connection.endpoint.clone(),
        ca: connection.ca.map(str::to_owned),
        environment: connection.environment,
        relation: relation.clone(),
        file: file.clone(),
        mapping: mapping.to_vec(),
        digest,
        already_matches,
        started: AtomicBool::new(false),
    })
}

pub(in super::super) fn apply_import(
    connection: ImportConnection<'_>,
    review: &ImportReview,
    cancellation: &QueryCancellation,
) -> Result<usize, ImportApplyError> {
    let not_started = |error| ImportApplyError::NotStarted(ImportError::Driver(error));
    if connection.endpoint != &review.endpoint || connection.ca != review.ca.as_deref() || connection.environment != review.environment {
        return Err(not_started(ProbeError::Rejected));
    }
    let request = request("native-import-apply", connection, &review.relation, &review.file, Some(&review.mapping), Some(&review.digest), cancellation)
        .map_err(not_started)?;
    let path = driver_path().map_err(not_started)?;
    if cancellation.is_cancelled() {
        return Err(not_started(ProbeError::Cancelled));
    }
    if review.started.swap(true, Ordering::Relaxed) {
        return Err(not_started(ProbeError::Rejected));
    }
    let result = run_with_driver_tracked(&path, request, cancellation, TIMEOUT, RESPONSE_BYTES)
        .map_err(|error| error.not_started().map_or(ImportApplyError::OutcomeUnknown, not_started))
        .and_then(|response| parse_apply_response(&response, review.rows()));
    if matches!(result, Err(ImportApplyError::NotStarted(_) | ImportApplyError::Rejected(_))) {
        review.started.store(false, Ordering::Relaxed);
    }
    result
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

fn read_review_response(request: Request<'_>, cancellation: &QueryCancellation) -> Result<ReceiptData, ImportError> {
    let reply = run_with_driver(&driver_path()?, request, cancellation, TIMEOUT, RESPONSE_BYTES)?;
    match parse_receipt(&reply)? {
        Receipt::Data(data) => Ok(data),
        Receipt::Issue(issue) => Err(ImportError::Issue(issue)),
        Receipt::OutcomeUnknown => Err(ProbeError::InvalidResponse.into()),
    }
}

fn parse_apply_response(response: &[u8], expected_rows: usize) -> Result<usize, ImportApplyError> {
    match parse_receipt(response) {
        Ok(Receipt::Data(data))
            if data.rows == expected_rows
                && data.source_fields.is_empty()
                && data.target_fields.is_empty()
                && data.digest.is_none()
                && data.preview.is_none() =>
        {
            Ok(data.rows)
        }
        Ok(Receipt::Issue(issue)) => Err(ImportApplyError::Rejected(issue)),
        _ => Err(ImportApplyError::OutcomeUnknown),
    }
}

enum Receipt {
    Data(ReceiptData),
    Issue(ImportIssue),
    OutcomeUnknown,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    native_import: Option<ReceiptData>,
    native_import_issue: Option<ImportIssue>,
    #[serde(default)]
    change_outcome_unknown: bool,
}

fn parse_receipt(response: &[u8]) -> Result<Receipt, ProbeError> {
    if response.len() as u64 > RESPONSE_BYTES {
        return Err(ProbeError::InvalidResponse);
    }
    let reply: Envelope = serde_json::from_slice(response).map_err(|_| ProbeError::InvalidResponse)?;
    match (reply.native_import, reply.native_import_issue, reply.change_outcome_unknown) {
        (Some(data), None, false) if data.rows <= MAX_ROWS => Ok(Receipt::Data(data)),
        (None, Some(issue), false)
            if issue.code != ImportIssueCode::CommitUnconfirmed
                && issue.row.is_none_or(|row| (1..=MAX_ROWS + 1).contains(&row))
                && issue.field.is_none_or(|field| (1..=MAX_FIELDS + 1).contains(&field)) =>
        {
            Ok(Receipt::Issue(issue))
        }
        (None, Some(issue), true) if issue.code == ImportIssueCode::CommitUnconfirmed && issue.row.is_none() && issue.field.is_none() => {
            Ok(Receipt::OutcomeUnknown)
        }
        _ => Err(ProbeError::InvalidResponse),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiptData {
    #[serde(default)]
    already_matches: bool,
    rows: usize,
    source_fields: Vec<String>,
    target_fields: Vec<ImportTargetField>,
    preview: Option<Sample>,
    digest: Option<String>,
}

impl ReceiptData {
    fn into_inspection(self) -> Result<ImportInspection, ProbeError> {
        if self.source_fields.is_empty()
            || self.source_fields.len() > MAX_FIELDS
            || self.target_fields.is_empty()
            || self.target_fields.len() > MAX_FIELDS
            || !valid_unique_names(self.source_fields.iter().map(String::as_str))
            || !valid_unique_names(self.target_fields.iter().map(|field| field.name.as_str()))
            || self.target_fields.iter().any(|field| field.data_type.is_empty() || field.data_type.len() > MAX_TYPE_BYTES || field.data_type.contains('\0'))
        {
            return Err(ProbeError::InvalidResponse);
        }
        Ok(ImportInspection { rows: self.rows, source_fields: self.source_fields, target_fields: self.target_fields })
    }
}

fn valid_unique_names<'a>(names: impl Iterator<Item = &'a str>) -> bool {
    let mut seen = BTreeSet::new();
    names.into_iter().all(|name| valid_identifier(name) && seen.insert(name))
}

impl ImportInspection {
    fn accepts(&self, mapping: &[ImportMapping]) -> bool {
        let sources = self.source_fields.iter().map(String::as_str).collect::<BTreeSet<_>>();
        let targets = self.target_fields.iter().map(|field| field.name.as_str()).collect::<BTreeSet<_>>();
        let mapped = mapping.iter().map(|field| field.target.as_str()).collect::<BTreeSet<_>>();
        mapping.iter().all(|field| sources.contains(field.source.as_str()) && targets.contains(field.target.as_str()))
            && self.target_fields.iter().all(|field| !field.required || mapped.contains(field.name.as_str()))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Sample {
    columns: Vec<String>,
    rows: Vec<Vec<SampleValue>>,
    more_rows: bool,
    hidden_columns: usize,
}

impl Sample {
    fn into_preview(self, num_rows: usize, mapping: &[ImportMapping]) -> Result<Preview, ProbeError> {
        if !self.columns.iter().map(String::as_str).eq(mapping.iter().take(MAX_SAMPLE_COLUMNS).map(|field| field.target.as_str()))
            || self.hidden_columns != mapping.len() - self.columns.len()
            || self.rows.len() != num_rows.min(MAX_SAMPLE_ROWS)
            || self.more_rows != (num_rows > self.rows.len())
            || self.rows.iter().any(|row| row.len() != self.columns.len())
        {
            return Err(ProbeError::InvalidResponse);
        }
        let rows: Result<_, _> = self.rows.into_iter().map(|row| row.into_iter().map(SampleValue::into_cell).collect()).collect();
        Ok(Preview { columns: self.columns, rows: rows?, more_rows: self.more_rows, hidden_columns: self.hidden_columns })
    }
}

#[derive(Deserialize)]
#[serde(tag = "kind", content = "text", rename_all = "lowercase", deny_unknown_fields)]
enum SampleValue {
    Null(String),
    Text(String),
    Number(String),
    Boolean(String),
    Blob(String),
    Truncated(String),
}

impl SampleValue {
    fn into_cell(self) -> Result<Cell, ProbeError> {
        use super::GridValue;
        match self {
            Self::Null(text) => GridValue::Null(text).into_cell(),
            Self::Blob(text) => GridValue::Blob(text).into_cell(),
            Self::Truncated(text) if text.len() <= MAX_CELL_BYTES + '…'.len_utf8() => GridValue::Truncated(text).into_cell(),
            Self::Text(value) if value.len() <= MAX_CELL_BYTES => Ok(Cell::Text { value, complete: true }),
            Self::Boolean(value) if matches!(value.as_str(), "true" | "false") => Ok(Cell::Text { value, complete: true }),
            Self::Number(value) if valid_number(&value) => Ok(Cell::Text { value, complete: true }),
            _ => Err(ProbeError::InvalidResponse),
        }
    }
}

fn valid_number(text: &str) -> bool {
    if text.len() > MAX_CELL_BYTES {
        return false;
    }
    let mut parts = text.splitn(2, ['e', 'E']);
    let mantissa = parts.next().unwrap_or_default();
    let mantissa = mantissa.strip_prefix('-').unwrap_or(mantissa);
    let (integer, fraction) = mantissa.split_once('.').map_or((mantissa, None), |(integer, fraction)| (integer, Some(fraction)));
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit());
    digits(integer)
        && (integer.len() == 1 || !integer.starts_with('0'))
        && fraction.is_none_or(digits)
        && parts.next().is_none_or(|exponent| {
            let digits = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
            !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
        })
}

#[cfg(test)]
mod tests {
    use super::super::Engine;
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn native_import_captures_once_and_preserves_payload_bytes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("Customer Export.CSV");
        let text = "\u{feff}name,qty\r\n“quoted”,1\r\n";
        std::fs::write(&path, text.as_bytes()).unwrap();
        let token = QueryCancellation::default();
        let file = SourceFile::capture(&path, &token).unwrap();
        assert_eq!(file.name(), "Customer Export.CSV");
        assert_eq!(file.file_format(), Some(ExportFormat::Csv));

        std::fs::write(&path, "replaced").unwrap();
        let endpoint = Endpoint::parse_for(Engine::Postgres, "reader@localhost:5432 db").unwrap();
        let connection = ImportConnection { endpoint: &endpoint, password: "fixture-password", ca: None, environment: WriteEnvironment::Development };
        let relation = RemoteRelation { schema: "public".into(), name: "items".into(), kind: "table".into() };
        let mapping = [ImportMapping { source: "name".into(), target: "label".into() }];
        let inspect = request("native-import-inspect", connection, &relation, &file, None, None, &token).unwrap();
        let preview = request("native-import-preview", connection, &relation, &file, Some(&mapping), None, &token).unwrap();
        let digest = "a".repeat(64);
        let apply = request("native-import-apply", connection, &relation, &file, Some(&mapping), Some(&digest), &token).unwrap();
        let requests = [inspect, preview, apply].map(|request| serde_json::to_value(request).unwrap());
        for value in &requests {
            assert!(value.get("transfer").is_none() && value["source"].get("path").is_none());
            assert_eq!(value["native_import"]["contents"], crate::texttools::base64_encode(text));
            assert_eq!(value["native_import"]["format"], "csv");
            assert_eq!(value["native_import"]["environment"], "development");
        }
        assert_eq!(requests[0]["source"]["read_only"], true);
        assert!(requests[0]["native_import"].get("mapping").is_none());
        assert_eq!(requests[1]["source"]["read_only"], true);
        assert_eq!(requests[1]["native_import"]["mapping"][0]["target"], "label");
        assert_eq!(requests[2]["source"]["read_only"], false);
        assert_eq!(requests[2]["native_import"]["digest"], digest);
    }

    #[test]
    fn sql_server_imports_pass_the_wire_gate_with_exact_read_only_flags() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("items.csv");
        std::fs::write(&path, "id,caption\n1,a\n").unwrap();
        let token = QueryCancellation::default();
        let file = SourceFile::capture(&path, &token).unwrap();
        let endpoint = Endpoint::parse_for(Engine::SqlServer, "operator@localhost:1433 fixture").unwrap();
        let connection = ImportConnection { endpoint: &endpoint, password: "fixture-password", ca: Some("test-ca"), environment: WriteEnvironment::Staging };
        let relation = RemoteRelation { schema: "dbo".into(), name: "items".into(), kind: "table".into() };
        let mapping = [ImportMapping { source: "id".into(), target: "id".into() }, ImportMapping { source: "caption".into(), target: "label".into() }];
        let digest = "a".repeat(64);
        let build = |operation, mapping: Option<&'static [ImportMapping]>, digest: Option<&'static str>| {
            request(operation, connection, &relation, &file, mapping, digest, &token).unwrap()
        };
        let mapping: &'static [ImportMapping] = Box::leak(Box::new(mapping));
        let digest: &'static str = Box::leak(digest.into_boxed_str());
        let requests = [
            build("native-import-inspect", None, None),
            build("native-import-preview", Some(mapping), None),
            build("native-import-apply", Some(mapping), Some(digest)),
        ];
        for (request, read_only) in requests.iter().zip([true, true, false]) {
            // Every request passes the SQL Server wire gate the driver run applies before the companion starts.
            assert_eq!(request.validate_wire(), Ok(()), "{}", request.operation);
            let value = serde_json::to_value(request).unwrap();
            assert_eq!((&value["source"]["engine"], &value["source"]["read_only"]), (&json!("sqlserver"), &json!(read_only)));
            assert_eq!((&value["native_import"]["format"], &value["native_import"]["environment"]), (&json!("csv"), &json!("staging")));
            assert_eq!(value["object"], json!({"schema":"dbo","name":"items","kind":"table"}));
        }

        // Each change below leaves a request the SQL Server driver would refuse, so the app never sends it.
        let refused = |change: &dyn Fn(&mut Request<'_>)| {
            for operation in ["native-import-inspect", "native-import-preview", "native-import-apply"] {
                let (mapping, digest) = match operation {
                    "native-import-inspect" => (None, None),
                    "native-import-preview" => (Some(mapping), None),
                    _ => (Some(mapping), Some(digest)),
                };
                let mut request = build(operation, mapping, digest);
                change(&mut request);
                assert_eq!(request.validate_wire(), Err(ProbeError::Rejected), "{operation}");
            }
        };
        refused(&|request| request.source.read_only = !request.source.read_only);
        refused(&|request| request.source.ssh_bastion = Some("bastion"));
        refused(&|request| request.source.client_identity_required = true);
        refused(&|request| request.source.ca_certificate_pem = Some(" "));
        refused(&|request| request.object = None);
        refused(&|request| request.native_import = None);
        refused(&|request| request.sql = Some("SELECT 1"));
        let view: &'static RemoteRelation = Box::leak(Box::new(RemoteRelation { schema: "dbo".into(), name: "items".into(), kind: "view".into() }));
        refused(&|request| request.object = Some(view));
        let long: &'static RemoteRelation = Box::leak(Box::new(RemoteRelation { schema: "dbo".into(), name: "n".repeat(129), kind: "table".into() }));
        refused(&|request| request.object = Some(long));
        // A SQLite copy stays PostgreSQL's, even if a payload claimed one.
        refused(&|request| request.native_import.as_mut().unwrap().format = "sqlite-jsonl");
        let types: &'static BTreeMap<String, &'static str> = Box::leak(Box::new(BTreeMap::from([("id".to_owned(), "INTEGER")])));
        refused(&|request| request.native_import.as_mut().unwrap().source_types = Some(types));
        let long_target: &'static [ImportMapping] = Box::leak(Box::new([ImportMapping { source: "id".into(), target: "t".repeat(129) }]));
        let mut preview = build("native-import-preview", Some(long_target), None);
        assert_eq!(preview.validate_wire(), Err(ProbeError::Rejected));
        // Only an inspection goes without a mapping, and only an apply carries a digest.
        preview.native_import.as_mut().unwrap().mapping = None;
        assert_eq!(preview.validate_wire(), Err(ProbeError::Rejected));
        let mut inspect = build("native-import-inspect", None, None);
        inspect.native_import.as_mut().unwrap().mapping = Some(mapping);
        assert_eq!(inspect.validate_wire(), Err(ProbeError::Rejected));
        let mut preview = build("native-import-preview", Some(mapping), None);
        preview.native_import.as_mut().unwrap().digest = Some(digest);
        assert_eq!(preview.validate_wire(), Err(ProbeError::Rejected));
        let mut apply = build("native-import-apply", Some(mapping), Some(digest));
        apply.native_import.as_mut().unwrap().digest = None;
        assert_eq!(apply.validate_wire(), Err(ProbeError::Rejected));
        // An import payload belongs to the import operations only.
        let mut other = build("native-import-inspect", None, None);
        other.operation = "objects";
        other.object = None;
        assert_eq!(other.validate_wire(), Err(ProbeError::Rejected));

        let snapshot = database::SqlitePostgresSnapshot {
            rows: 1,
            columns: vec![database::SqlitePostgresColumn { name: "id".into(), declared_type: "INTEGER".into(), postgres_type: "BIGINT" }],
            json_lines: "{\"id\":1}\n".into(),
        };
        let copy = SourceFile::from_sqlite_snapshot("source".into(), &snapshot).unwrap();
        assert!(matches!(request("native-import-inspect", connection, &relation, &copy, None, None, &token), Err(ProbeError::Rejected)));

        // JSON Lines passes the gate as CSV does.
        let lines = directory.path().join("items.jsonl");
        std::fs::write(&lines, "{\"id\":1,\"caption\":\"a\"}\n").unwrap();
        let lines = SourceFile::capture(&lines, &token).unwrap();
        for (operation, mapping, digest) in
            [("native-import-inspect", None, None), ("native-import-preview", Some(mapping), None), ("native-import-apply", Some(mapping), Some(digest))]
        {
            let request = request(operation, connection, &relation, &lines, mapping, digest, &token).unwrap();
            assert_eq!(request.native_import.as_ref().unwrap().format, "jsonl");
            assert_eq!(request.validate_wire(), Ok(()), "{operation}");
        }
    }

    #[test]
    fn snapshot_checks_postgres_catalog_types_even_when_all_values_are_null() {
        let snapshot = database::SqlitePostgresSnapshot {
            rows: 1,
            columns: vec![database::SqlitePostgresColumn { name: "payload".into(), declared_type: "BLOB".into(), postgres_type: "BYTEA" }],
            json_lines: "{\"payload\":null}\n".into(),
        };
        let file = SourceFile::from_sqlite_snapshot("source".into(), &snapshot).unwrap();
        let mut inspection = ImportInspection {
            rows: 1,
            source_fields: vec!["payload".into()],
            target_fields: vec![ImportTargetField { name: "payload".into(), data_type: "bytea".into(), required: false }],
        };
        assert!(check_snapshot_target(&file, &inspection, None).is_ok());
        inspection.target_fields[0].name = "archived_payload".into();
        let mapping = [ImportMapping { source: "payload".into(), target: "archived_payload".into() }];
        assert!(check_snapshot_target(&file, &inspection, None).is_ok());
        assert!(check_snapshot_target(&file, &inspection, Some(&mapping)).is_ok());
        assert!(check_snapshot_target(&file, &inspection, Some(&[])).is_err());
        inspection.target_fields[0].data_type = "text".into();
        assert!(check_snapshot_target(&file, &inspection, None).is_err());
        assert!(matches!(check_snapshot_target(&file, &inspection, Some(&mapping)), Err(ImportError::SnapshotColumnType { expected: "BYTEA", .. })));
        inspection.rows = 0;
        assert_eq!(check_snapshot_target(&file, &inspection, None), Err(ImportError::Driver(ProbeError::InvalidResponse)));
    }

    #[test]
    fn native_import_refuses_oversize_invalid_utf8_and_cancelled_files() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("payload.jsonl");
        let token = QueryCancellation::default();
        let sparse = std::fs::File::create(&path).unwrap();
        sparse.set_len(MAX_FILE_BYTES + 1).unwrap();
        assert!(matches!(SourceFile::capture(&path, &token), Err(CaptureError::TooLarge)));
        std::fs::write(&path, [0xff]).unwrap();
        assert!(matches!(SourceFile::capture(&path, &token), Err(CaptureError::InvalidEncoding)));
        std::fs::write(&path, []).unwrap();
        assert!(matches!(SourceFile::capture(&path, &token), Err(CaptureError::InvalidFile)));
        token.cancel();
        assert!(matches!(SourceFile::capture(&path, &token), Err(CaptureError::Cancelled)));
    }

    #[cfg(unix)]
    #[test]
    fn native_import_rejects_a_final_symlink_and_nonregular_file() {
        let directory = tempfile::tempdir().unwrap();
        let original = directory.path().join("original.csv");
        std::fs::write(&original, b"name\na\n").unwrap();
        let alias = directory.path().join("alias.csv");
        std::os::unix::fs::symlink(&original, &alias).unwrap();
        let folder = directory.path().join("not-a-file.csv");
        std::fs::create_dir(&folder).unwrap();
        let token = QueryCancellation::default();
        for path in [alias, folder] {
            assert!(matches!(SourceFile::capture(&path, &token), Err(CaptureError::InvalidFile)));
        }
    }

    #[test]
    fn native_import_receipts_require_exact_count_and_commit_state() {
        let success = br#"{"native_import":{"rows":2,"source_fields":[],"target_fields":[]}}"#;
        assert_eq!(parse_apply_response(success, 2), Ok(2));
        assert_eq!(parse_apply_response(success, 1), Err(ImportApplyError::OutcomeUnknown));
        let issue = br#"{"native_import_issue":{"code":"invalid_value","row":3,"field":2}}"#;
        assert_eq!(
            parse_apply_response(issue, 2),
            Err(ImportApplyError::Rejected(ImportIssue { code: ImportIssueCode::InvalidValue, row: Some(3), field: Some(2) }))
        );
        for uncertain in [
            br#"{"native_import_issue":{"code":"commit_unconfirmed"},"change_outcome_unknown":true}"#.as_slice(),
            br#"{"native_import_issue":{"code":"conflict"},"change_outcome_unknown":true}"#,
            br#"{"native_import_issue":{"code":"commit_unconfirmed"}}"#,
            br#"{"native_import_issue":{"code":"conflict","row":0}}"#,
            br#"{"native_import":{"rows":2,"source_fields":[],"target_fields":[]},"native_import_issue":{"code":"failed"}}"#,
            br#"{malformed"#,
        ] {
            assert_eq!(parse_apply_response(uncertain, 2), Err(ImportApplyError::OutcomeUnknown));
        }
    }

    fn sample() -> Value {
        json!({
            "rows":1,
            "source_fields":["from","amount","flag"],
            "target_fields":[
                {"name":"to","data_type":"BYTEA","required":true},
                {"name":"numeric","data_type":"NUMERIC","required":false},
                {"name":"active","data_type":"BOOL","required":false}
            ],
            "preview":{
                "columns":["numeric","active","to"],
                "rows":[[
                    {"kind":"number","text":"18446744073709551615"},
                    {"kind":"boolean","text":"true"},
                    {"kind":"blob","text":"00ff"}
                ]],
                "more_rows":false,
                "hidden_columns":0
            },
            "digest":"c".repeat(64)
        })
    }

    #[test]
    fn native_import_review_validates_mapping_order_and_keeps_exact_scalar_previews() {
        let names = [("amount", "numeric"), ("flag", "active"), ("from", "to")];
        let mapping = names.map(|(source, target)| ImportMapping { source: source.into(), target: target.into() });
        let mut data: ReceiptData = serde_json::from_value(sample()).unwrap();
        assert!(valid_digest(data.digest.as_deref().unwrap()));
        let preview = data.preview.take().unwrap().into_preview(data.rows, &mapping).unwrap();
        let inspection = data.into_inspection().unwrap();
        assert!(inspection.accepts(&mapping));
        assert!(!inspection.accepts(&mapping[..2]));
        assert_eq!(preview.columns, ["numeric", "active", "to"]);
        assert_eq!(preview.rows[0][0], Cell::Text { value: "18446744073709551615".into(), complete: true });
        assert_eq!(preview.rows[0][2], Cell::Blob { length: 2, prefix: vec![0, 255] });

        let mut bad = sample();
        bad["preview"]["columns"].as_array_mut().unwrap().reverse();
        let bad: ReceiptData = serde_json::from_value(bad).unwrap();
        assert_eq!(bad.preview.unwrap().into_preview(1, &mapping), Err(ProbeError::InvalidResponse));
    }
}
