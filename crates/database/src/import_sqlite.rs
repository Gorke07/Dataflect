//! Reviewed imports into existing local SQLite tables.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, OpenFlags, TransactionBehavior, params_from_iter};

use crate::edits::{EditFile, TableSchema, install_insert_authorizer, read_insert_schema};
use crate::{
    Cell, EditError, EditValue, ExportFormat, ImportDocument, ImportSourceValue, Preview, QueryCancellation, Relation, SqliteFileIdentity, preview_cell,
    quote_identifier,
};

const IMPORT_BUDGET: Duration = Duration::from_secs(90);
const SAMPLE_ROWS: usize = 20;
const SAMPLE_COLUMNS: usize = 20;
const FIELD_NAME_LIMIT: usize = 512;

/// A writable column the import can map to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqliteImportTargetField {
    pub name: String,
    pub data_type: String,
    pub required: bool,
}

/// An exact source field to destination column mapping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SqliteImportMapping {
    pub source: String,
    pub target: String,
}

/// Writable fields bound to the inspected destination file and table.
#[derive(Clone)]
pub struct SqliteImportInspection {
    pub target_fields: Vec<SqliteImportTargetField>,
    proof: Arc<InspectionProof>,
}

impl std::fmt::Debug for SqliteImportInspection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteImportInspection").field("target_fields", &self.target_fields).finish_non_exhaustive()
    }
}

/// An immutable, single-use import review. Clones share its apply state.
#[derive(Clone)]
pub struct SqliteImportReview {
    proof: Arc<InspectionProof>,
    document: ImportDocument,
    binding: Vec<Binding>,
    statement: Arc<str>,
    preview: Arc<Preview>,
    consumed: Arc<AtomicBool>,
}

impl std::fmt::Debug for SqliteImportReview {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SqliteImportReview").field("rows", &self.rows()).finish_non_exhaustive()
    }
}

impl SqliteImportReview {
    /// Total number of data rows validated for this review.
    pub fn rows(&self) -> usize {
        self.document.rows().len()
    }

    /// Bounded sample of the values prepared for the destination.
    pub fn preview(&self) -> &Preview {
        &self.preview
    }
}

/// A structured native import failure with no SQL or cell contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SqliteImportError {
    Cancelled,
    TargetUnavailable,
    ChangedTarget,
    InvalidMapping,
    MissingRequired,
    InvalidValue { row: usize, field: usize },
    Conflict { row: Option<usize> },
    ReviewConsumed,
    OutcomeUnknown,
    Failed,
}

impl std::fmt::Display for SqliteImportError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("The SQLite import was cancelled."),
            Self::TargetUnavailable => f.write_str("This SQLite destination is unavailable for reviewed import."),
            Self::ChangedTarget => f.write_str("The SQLite destination changed. Inspect the table again."),
            Self::InvalidMapping => f.write_str("Choose distinct source and target columns for the SQLite import."),
            Self::MissingRequired => f.write_str("Map all required SQLite destination fields."),
            Self::InvalidValue { row, field } => write!(f, "Data row {row}, source field {field} cannot be stored without loss."),
            Self::Conflict { row: Some(row) } => write!(f, "Data row {row} violates a SQLite constraint. No rows were imported."),
            Self::Conflict { row: None } => f.write_str("The SQLite import violates a constraint. No rows were imported."),
            Self::ReviewConsumed => f.write_str("This SQLite import review was already used."),
            Self::OutcomeUnknown => f.write_str("SQLite did not confirm the import commit. Reload the table and check the affected rows."),
            Self::Failed => f.write_str("The SQLite import could not finish."),
        }
    }
}

impl std::error::Error for SqliteImportError {}

struct InspectionProof {
    file: EditFile,
    relation: Relation,
    schema: TableSchema,
    fields: Vec<Destination>,
}

#[derive(Clone, Copy)]
enum Affinity {
    Integer,
    Numeric,
    Real,
    Text,
    Bytes,
}

struct Destination {
    name: String,
    affinity: Affinity,
    required: bool,
    nullable: bool,
    strict: bool,
}

#[derive(Clone, Copy)]
struct Binding {
    source: usize,
    target: usize,
}

/// Inspect a local table using a read-only connection. The result pins its
/// file identity and schema for later preview and apply.
///
/// # Errors
/// Rejects unavailable or unsafe tables, insufficient metadata and cancellation.
pub fn sqlite_import_inspect(path: &Path, relation: &Relation, cancellation: &QueryCancellation) -> Result<SqliteImportInspection, SqliteImportError> {
    inspect(path, relation, cancellation, None)
}

/// Inspect the destination only if it is still the SQLite file selected by the caller.
///
/// # Errors
/// Returns the errors of [`sqlite_import_inspect`] and reports a replaced file
/// as [`SqliteImportError::ChangedTarget`].
pub fn sqlite_import_inspect_from_identity(
    path: &Path,
    relation: &Relation,
    cancellation: &QueryCancellation,
    expected: &SqliteFileIdentity,
) -> Result<SqliteImportInspection, SqliteImportError> {
    inspect(path, relation, cancellation, Some(expected))
}

fn inspect(
    path: &Path,
    relation: &Relation,
    cancellation: &QueryCancellation,
    expected: Option<&SqliteFileIdentity>,
) -> Result<SqliteImportInspection, SqliteImportError> {
    check_cancel(cancellation)?;
    let target_error = |error| match error {
        EditError::ChangedFile => SqliteImportError::ChangedTarget,
        _ => edit_target_error(cancellation),
    };
    let file = match expected {
        Some(expected) => EditFile::resolve_from_identity(path, expected),
        None => EditFile::resolve(path),
    }
    .map_err(target_error)?;
    let verify_selected = || {
        if let Some(expected) = expected {
            file.verify_selected_identity(path, expected).map_err(target_error)?;
        }
        Ok(())
    };
    let connection = file.connect_with_budget(OpenFlags::SQLITE_OPEN_READ_ONLY, IMPORT_BUDGET, Some(cancellation));
    verify_selected()?;
    let mut connection = connection.map_err(target_error)?;
    let transaction = connection.transaction().map_err(|_| edit_target_error(cancellation))?;
    let result = read_insert_schema(&transaction, relation).and_then(|schema| {
        let (fields, target_fields) = import_fields(&transaction, relation, &schema)?;
        Ok((schema, fields, target_fields))
    });
    check_cancel(cancellation)?;
    verify_selected()?;
    let (schema, fields, target_fields) = result.map_err(target_error)?;
    file.verify().map_err(|_| SqliteImportError::ChangedTarget)?;
    drop(transaction);
    Ok(SqliteImportInspection { target_fields, proof: Arc::new(InspectionProof { file, relation: relation.clone(), schema, fields }) })
}

/// Verify an entire immutable source against the inspected table without writes.
///
/// # Errors
/// Rejects stale destinations, incomplete mappings, incompatible values and cancellation.
pub fn sqlite_import_preview(
    inspection: &SqliteImportInspection,
    document: &ImportDocument,
    mapping: &[SqliteImportMapping],
    cancellation: &QueryCancellation,
) -> Result<SqliteImportReview, SqliteImportError> {
    check_cancel(cancellation)?;
    let proof = &inspection.proof;
    proof.file.verify().map_err(|_| SqliteImportError::ChangedTarget)?;
    let mut connection =
        proof.file.connect_with_budget(OpenFlags::SQLITE_OPEN_READ_ONLY, IMPORT_BUDGET, Some(cancellation)).map_err(|_| edit_target_error(cancellation))?;
    let transaction = connection.transaction().map_err(|_| edit_target_error(cancellation))?;
    verify_destination(&transaction, proof, cancellation)?;
    let binding = resolve_mapping(proof, document, mapping)?;
    let mut names = Vec::with_capacity(binding.len());
    for bound in &binding {
        names.push(proof.fields[bound.target].name.clone());
    }
    let width = names.len().min(SAMPLE_COLUMNS);
    let mut preview = Preview {
        columns: names[..width].to_vec(),
        rows: Vec::with_capacity(document.rows().len().min(SAMPLE_ROWS)),
        hidden_columns: names.len() - width,
        more_rows: document.rows().len() > SAMPLE_ROWS,
    };
    for (row, input) in document.rows().iter().enumerate() {
        check_cancel(cancellation)?;
        let values = bind_row(proof, document.format(), &binding, input, row)?;
        if row < SAMPLE_ROWS {
            preview.rows.push(values.iter().take(width).map(preview_value).collect());
        }
    }
    check_cancel(cancellation)?;
    proof.file.verify().map_err(|_| SqliteImportError::ChangedTarget)?;
    let table = quote_identifier(&proof.relation.name);
    let fields = names.iter().map(|name| quote_identifier(name)).collect::<Vec<_>>().join(", ");
    let parameters = vec!["?"; names.len()].join(", ");
    let statement = format!("INSERT OR ABORT INTO main.{table} ({fields}) VALUES ({parameters})");
    Ok(SqliteImportReview {
        proof: proof.clone(),
        document: document.clone(),
        binding,
        statement: statement.into(),
        preview: Arc::new(preview),
        consumed: Arc::default(),
    })
}

/// Apply exactly the reviewed rows in one immediate transaction.
///
/// # Errors
/// Rejects a stale or already used review, row constraints, cancellation and
/// commit errors. An unconfirmed commit is reported separately.
pub fn sqlite_import_apply(path: &Path, review: &SqliteImportReview, cancellation: &QueryCancellation) -> Result<usize, SqliteImportError> {
    check_cancel(cancellation)?;
    if review.consumed.load(Ordering::Acquire) {
        return Err(SqliteImportError::ReviewConsumed);
    }
    let proof = &review.proof;
    let file = EditFile::resolve(path).map_err(|_| SqliteImportError::ChangedTarget)?;
    if file != proof.file {
        return Err(SqliteImportError::ChangedTarget);
    }
    let mut connection =
        file.connect_with_budget(OpenFlags::SQLITE_OPEN_READ_WRITE, IMPORT_BUDGET, Some(cancellation)).map_err(|_| edit_target_error(cancellation))?;
    install_insert_authorizer(&mut connection, &proof.relation.name).map_err(|_| edit_target_error(cancellation))?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate).map_err(|error| execution_error(error, None, cancellation))?;
    if review.consumed.swap(true, Ordering::AcqRel) {
        return Err(SqliteImportError::ReviewConsumed);
    }
    verify_destination(&transaction, proof, cancellation)?;
    {
        let mut insert = transaction.prepare(&review.statement).map_err(|error| execution_error(error, None, cancellation))?;
        for (row, input) in review.document.rows().iter().enumerate() {
            check_cancel(cancellation)?;
            let values = bind_row(proof, review.document.format(), &review.binding, input, row)?;
            let affected = insert.execute(params_from_iter(&values)).map_err(|error| execution_error(error, Some(row + 1), cancellation))?;
            if affected != 1 {
                return Err(SqliteImportError::Conflict { row: Some(row + 1) });
            }
        }
    }
    file.verify().map_err(|_| SqliteImportError::ChangedTarget)?;
    check_cancel(cancellation)?;
    transaction.commit().map_err(|error| match error.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked | ErrorCode::ConstraintViolation | ErrorCode::OperationInterrupted) => {
            execution_error(error, None, cancellation)
        }
        _ => SqliteImportError::OutcomeUnknown,
    })?;
    Ok(review.rows())
}

fn verify_destination(connection: &Connection, proof: &InspectionProof, cancellation: &QueryCancellation) -> Result<(), SqliteImportError> {
    check_cancel(cancellation)?;
    proof.file.verify().map_err(|_| SqliteImportError::ChangedTarget)?;
    let current = read_insert_schema(connection, &proof.relation).map_err(|error| {
        if cancellation.is_cancelled() {
            SqliteImportError::Cancelled
        } else if matches!(error, EditError::Unsafe(_) | EditError::Unavailable | EditError::ChangedSchema) {
            SqliteImportError::ChangedTarget
        } else {
            SqliteImportError::Failed
        }
    })?;
    if proof.schema != current {
        return Err(SqliteImportError::ChangedTarget);
    }
    Ok(())
}

fn import_fields(connection: &Connection, relation: &Relation, schema: &TableSchema) -> Result<(Vec<Destination>, Vec<SqliteImportTargetField>), EditError> {
    let mut identity = None;
    if !schema.without_rowid
        && let [only_key] = schema.key.as_slice()
        && schema.columns[*only_key].declared_type.eq_ignore_ascii_case("INTEGER")
    {
        // An explicit PRIMARY KEY DESC can create a separate primary index.
        // Only the actual INTEGER rowid alias gets automatic allocation.
        let identifier = quote_identifier(&relation.name);
        let mut query = connection.prepare(&format!("PRAGMA main.index_list({identifier})"))?;
        let mut indexes = query.query([])?;
        let mut has_primary_index = false;
        while let Some(index) = indexes.next()? {
            if index.get::<_, String>(3)? == "pk" {
                has_primary_index = true;
                break;
            }
        }
        if !has_primary_index {
            identity = Some(*only_key);
        }
    }
    let mut fields = Vec::new();
    let mut public = Vec::new();
    for (position, column) in schema.columns.iter().enumerate() {
        if column.generated {
            continue;
        }
        if column.name.is_empty() || column.name.len() > FIELD_NAME_LIMIT || column.name.contains('\0') {
            return Err(EditError::Unavailable);
        }
        let implicit_identity = identity == Some(position);
        let nullable = column.nullable && !implicit_identity;
        let required = !nullable
            && !implicit_identity
            && schema.defaults[position]
                .as_deref()
                .is_none_or(|value| value.trim_matches(|ch: char| ch.is_ascii_whitespace() || matches!(ch, '(' | ')')).eq_ignore_ascii_case("null"));
        fields.push(Destination {
            name: column.name.clone(),
            affinity: affine_type(&column.declared_type, schema.strict),
            required,
            nullable,
            strict: schema.strict && !column.declared_type.eq_ignore_ascii_case("ANY"),
        });
        let data_type = if column.declared_type.is_empty() { "BLOB".to_owned() } else { column.declared_type.clone() };
        public.push(SqliteImportTargetField { name: column.name.clone(), data_type, required });
    }
    if public.is_empty() {
        return Err(EditError::Unavailable);
    }
    Ok((fields, public))
}

fn affine_type(data_type: &str, strict: bool) -> Affinity {
    let declared = data_type.to_ascii_uppercase();
    if declared.contains("INT") {
        Affinity::Integer
    } else if ["CHAR", "CLOB", "TEXT"].iter().any(|name| declared.contains(name)) {
        Affinity::Text
    } else if declared.contains("BLOB") || declared.is_empty() || strict && declared == "ANY" {
        Affinity::Bytes
    } else if ["REAL", "FLOA", "DOUB"].iter().any(|name| declared.contains(name)) {
        Affinity::Real
    } else {
        Affinity::Numeric
    }
}

fn resolve_mapping(proof: &InspectionProof, document: &ImportDocument, mapping: &[SqliteImportMapping]) -> Result<Vec<Binding>, SqliteImportError> {
    if mapping.is_empty() || mapping.len() > proof.fields.len() {
        return Err(SqliteImportError::InvalidMapping);
    }
    let sources = document.field_names().iter().enumerate().map(|(index, name)| (name.as_str(), index)).collect::<BTreeMap<_, _>>();
    let targets = proof.fields.iter().enumerate().map(|(index, field)| (field.name.as_str(), index)).collect::<BTreeMap<_, _>>();
    let mut used_sources = BTreeSet::new();
    let mut used_targets = BTreeSet::new();
    let mut resolved = Vec::with_capacity(mapping.len());
    for pair in mapping {
        let source = *sources.get(pair.source.as_str()).ok_or(SqliteImportError::InvalidMapping)?;
        let target = *targets.get(pair.target.as_str()).ok_or(SqliteImportError::InvalidMapping)?;
        if !used_sources.insert(source) || !used_targets.insert(target) {
            return Err(SqliteImportError::InvalidMapping);
        }
        resolved.push(Binding { source, target });
    }
    for (index, field) in proof.fields.iter().enumerate() {
        if field.required && !used_targets.contains(&index) {
            return Err(SqliteImportError::MissingRequired);
        }
    }
    Ok(resolved)
}

fn bind_row(
    proof: &InspectionProof,
    format: ExportFormat,
    binding: &[Binding],
    source: &[ImportSourceValue],
    row: usize,
) -> Result<Vec<EditValue>, SqliteImportError> {
    binding
        .iter()
        .map(|binding| {
            let field = &proof.fields[binding.target];
            convert_value(&source[binding.source], field, format).ok_or(SqliteImportError::InvalidValue { row: row + 1, field: binding.source + 1 })
        })
        .collect()
}

fn convert_value(input: &ImportSourceValue, field: &Destination, format: ExportFormat) -> Option<EditValue> {
    match input {
        ImportSourceValue::Null => field.nullable.then_some(EditValue::Null),
        ImportSourceValue::Text(text) => {
            if text.contains('\0') && !matches!(field.affinity, Affinity::Text | Affinity::Bytes) {
                return None;
            }
            match field.affinity {
                Affinity::Integer | Affinity::Numeric | Affinity::Real => {
                    let text_form = text.trim_matches(|ch| matches!(ch, ' ' | '\t' | '\n' | '\u{000B}' | '\u{000C}' | '\r'));
                    match decimal_shape(text_form).ok()? {
                        Some(shape) if format == ExportFormat::Csv => convert_number(text_form, &shape, field),
                        Some(_) => None,
                        None if !field.strict => Some(EditValue::Text(text.clone())),
                        None => None,
                    }
                }
                Affinity::Bytes if field.strict => None,
                Affinity::Bytes | Affinity::Text => Some(EditValue::Text(text.clone())),
            }
        }
        ImportSourceValue::Number(text) => convert_number(text, &decimal_shape(text).ok()??, field),
        ImportSourceValue::Boolean(value) => match field.affinity {
            Affinity::Text => None,
            Affinity::Bytes if field.strict => None,
            Affinity::Real => Some(EditValue::Real(if *value { 1.0 } else { 0.0 })),
            Affinity::Integer | Affinity::Numeric | Affinity::Bytes => Some(EditValue::Integer(i64::from(*value))),
        },
        ImportSourceValue::Blob(data) => (!field.strict || matches!(field.affinity, Affinity::Bytes)).then(|| EditValue::Blob(data.clone())),
    }
}

fn convert_number(text: &str, shape: &Decimal, field: &Destination) -> Option<EditValue> {
    if matches!(field.affinity, Affinity::Text) || field.strict && matches!(field.affinity, Affinity::Bytes) {
        return None;
    }
    if !matches!(field.affinity, Affinity::Real) {
        if let Some(integer) = shape.integer() {
            return Some(EditValue::Integer(integer));
        }
        if field.strict && matches!(field.affinity, Affinity::Integer) {
            return None;
        }
    }
    let real: f64 = text.parse().ok()?;
    if real.is_finite() && decimal_shape(&real.to_string()).ok()?.as_ref() == Some(shape) {
        return Some(EditValue::Real(real));
    }
    None
}

#[derive(PartialEq, Eq)]
struct Decimal {
    digits: String,
    power: i64,
    negative: bool,
}

impl Decimal {
    fn integer(&self) -> Option<i64> {
        let zeros = usize::try_from(self.power).ok()?;
        if zeros > 19 || self.digits.len() + zeros > 19 {
            return None;
        }
        let negative = if self.negative { "-" } else { "" };
        format!("{negative}{}{}", self.digits, "0".repeat(zeros)).parse().ok()
    }
}

// Return None for nonnumeric text and Err for numeric values SQLite cannot
// store without loss. This covers the decimal syntax of SQLite affinity.
fn decimal_shape(text: &str) -> Result<Option<Decimal>, ()> {
    let (negative, unsigned) = match text.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let (mantissa, exponent) = unsigned.split_once(['e', 'E']).unwrap_or((unsigned, "0"));
    let exponent_digits = exponent.strip_prefix(['+', '-']).unwrap_or(exponent);
    let (whole, fractional) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if exponent_digits.is_empty()
        || !exponent_digits.bytes().all(|byte| byte.is_ascii_digit())
        || whole.is_empty() && fractional.is_empty()
        || !whole.bytes().chain(fractional.bytes()).all(|byte| byte.is_ascii_digit())
    {
        return Ok(None);
    }
    let mut digits = format!("{whole}{fractional}");
    let leading = digits.len() - digits.trim_start_matches('0').len();
    if leading == digits.len() {
        return Ok(Some(Decimal { digits: "0".to_owned(), power: 0, negative: false }));
    }
    let trailing = digits.len() - digits.trim_end_matches('0').len();
    digits.truncate(digits.len() - trailing);
    digits.drain(..leading);
    let precision = i64::try_from(fractional.len()).map_err(|_| ())?;
    let trailing = i64::try_from(trailing).map_err(|_| ())?;
    let power = exponent.parse::<i64>().map_err(|_| ())?.checked_sub(precision).and_then(|power| power.checked_add(trailing)).ok_or(())?;
    Ok(Some(Decimal { digits, power, negative }))
}

fn preview_value(value: &EditValue) -> Cell {
    let raw = match value {
        EditValue::Null => ValueRef::Null,
        EditValue::Integer(value) => ValueRef::Integer(*value),
        EditValue::Real(value) => ValueRef::Real(*value),
        EditValue::Text(value) => ValueRef::Text(value.as_bytes()),
        EditValue::Blob(value) => ValueRef::Blob(value),
    };
    preview_cell(raw)
}

fn check_cancel(cancellation: &QueryCancellation) -> Result<(), SqliteImportError> {
    if cancellation.is_cancelled() { Err(SqliteImportError::Cancelled) } else { Ok(()) }
}

fn edit_target_error(cancellation: &QueryCancellation) -> SqliteImportError {
    if cancellation.is_cancelled() { SqliteImportError::Cancelled } else { SqliteImportError::TargetUnavailable }
}

fn execution_error(error: rusqlite::Error, row: Option<usize>, cancellation: &QueryCancellation) -> SqliteImportError {
    if error.sqlite_error_code() == Some(ErrorCode::ConstraintViolation) {
        SqliteImportError::Conflict { row }
    } else if cancellation.is_cancelled() {
        SqliteImportError::Cancelled
    } else {
        SqliteImportError::Failed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bound_import_inspection_refuses_a_replacement_at_the_same_path() {
        let scratch = tempfile::tempdir().unwrap();
        let selected = scratch.path().join("selected.sqlite");
        let original = scratch.path().join("original.sqlite");
        let relation = Relation { name: "items".into(), kind: crate::RelationKind::Table };
        let cancellation = QueryCancellation::default();
        let create = |path: &Path| {
            Connection::open(path).unwrap().execute_batch("CREATE TABLE items(id INTEGER PRIMARY KEY, label TEXT NOT NULL)").unwrap();
        };
        create(&selected);
        let identity = SqliteFileIdentity::read(&selected).unwrap();
        sqlite_import_inspect_from_identity(&selected, &relation, &cancellation, &identity).unwrap();
        std::fs::rename(&selected, &original).unwrap();
        create(&selected);

        assert_eq!(sqlite_import_inspect_from_identity(&selected, &relation, &cancellation, &identity).unwrap_err(), SqliteImportError::ChangedTarget,);
        sqlite_import_inspect(&selected, &relation, &cancellation).unwrap();
        sqlite_import_inspect_from_identity(&original, &relation, &cancellation, &identity).unwrap();
    }

    fn value_field(affinity: Affinity, strict: bool) -> Destination {
        Destination { name: "value".into(), affinity, required: false, nullable: true, strict }
    }

    #[test]
    fn numeric_import_preserves_signed_integer_and_refuses_lossy_reals() {
        let number = ImportSourceValue::Number("9007199254740993".into());
        assert_eq!(convert_value(&number, &value_field(Affinity::Integer, true), ExportFormat::JsonLines), Some(EditValue::Integer(9_007_199_254_740_993)));
        assert_eq!(convert_value(&number, &value_field(Affinity::Real, true), ExportFormat::JsonLines), None);
        let number = ImportSourceValue::Number("0.12345678901234567890123456789".into());
        assert_eq!(convert_value(&number, &value_field(Affinity::Numeric, false), ExportFormat::JsonLines), None);
        let number = ImportSourceValue::Number("-3.0100e2".into());
        assert_eq!(convert_value(&number, &value_field(Affinity::Integer, true), ExportFormat::JsonLines), Some(EditValue::Integer(-301)));
    }

    #[test]
    fn numeric_affinity_distinguishes_csv_values_from_json_text() {
        let field = value_field(Affinity::Numeric, false);
        let text = ImportSourceValue::Text("\u{000B}+0042.0\t".into());
        assert_eq!(convert_value(&text, &field, ExportFormat::Csv), Some(EditValue::Integer(42)));
        assert_eq!(convert_value(&text, &field, ExportFormat::JsonLines), None);
        let text = ImportSourceValue::Text("not numeric".into());
        assert_eq!(convert_value(&text, &field, ExportFormat::JsonLines), Some(EditValue::Text("not numeric".into())));
        let text = ImportSourceValue::Text("00042".into());
        assert_eq!(convert_value(&text, &value_field(Affinity::Bytes, false), ExportFormat::JsonLines), Some(EditValue::Text("00042".into())));
    }

    #[test]
    fn import_can_insert_into_autoincrement_parent_with_inbound_cascades() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE parents (id INTEGER PRIMARY KEY AUTOINCREMENT, label TEXT NOT NULL UNIQUE ON CONFLICT REPLACE);
                 CREATE TABLE children (parent INT REFERENCES parents(id) ON DELETE CASCADE ON UPDATE CASCADE);
                 INSERT INTO parents(label) VALUES ('keep');
                 INSERT INTO children(parent) VALUES (1);",
            )
            .unwrap();
        let relation = Relation { name: "parents".into(), kind: crate::RelationKind::Table };
        let token = QueryCancellation::default();
        let inspection = sqlite_import_inspect(file.path(), &relation, &token).unwrap();
        assert!(!inspection.target_fields[0].required);
        let mapping = [SqliteImportMapping { source: "label".into(), target: "label".into() }];
        let source = ImportDocument::parse("label\nnew\nkeep\n", ExportFormat::Csv, &token).unwrap();
        let review = sqlite_import_preview(&inspection, &source, &mapping, &token).unwrap();
        assert_eq!(sqlite_import_apply(file.path(), &review, &token), Err(SqliteImportError::Conflict { row: Some(2) }));
        assert_eq!(sqlite_import_apply(file.path(), &review, &token), Err(SqliteImportError::ReviewConsumed));
        let values: (i64, i64) = connection
            .query_row("SELECT (SELECT id FROM parents WHERE label='keep'), (SELECT parent FROM children)", [], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap();
        assert_eq!(values, (1, 1));
        let source = ImportDocument::parse("label\nnew\n", ExportFormat::Csv, &token).unwrap();
        let review = sqlite_import_preview(&inspection, &source, &mapping, &token).unwrap();
        assert_eq!(sqlite_import_apply(file.path(), &review, &token), Ok(1));
    }
}
