//! Reviewed writes to an existing local SQLite table.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use rusqlite::config::DbConfig;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, TransactionBehavior, params_from_iter};

use super::{
    Cell, ExactCell, InspectablePreview, MAX_OBJECTS, MAX_SQL_BYTES, QUERY_TIMEOUT, QueryCancellation, Relation, RelationKind, SqliteFileIdentity,
    quote_identifier,
};

const CHANGE_LIMIT: usize = 50;
const COLUMN_LIMIT: usize = 256;
const VALUE_LIMIT: usize = 64 * 1024;
const BATCH_BYTE_LIMIT: usize = 1024 * 1024;
const REVIEW_USED: &str = "This SQLite review was already used. Review the edits again.";

/// A complete SQLite value. Text and BLOBs retain their exact bytes.
#[derive(Clone, Debug, PartialEq)]
pub enum EditValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl EditValue {
    /// Read an exact original from the captured preview, if its type and size are supported.
    pub fn from_preview(preview: &InspectablePreview, row: usize, column: usize) -> Option<Self> {
        let value = match preview.preview.rows.get(row)?.get(column)? {
            Cell::Null => Self::Null,
            Cell::Integer(value) => Self::Integer(*value),
            Cell::Real(value) => Self::Real(*value),
            Cell::Text { .. } | Cell::Blob { .. } => match preview.exact_cell(row, column)? {
                ExactCell::Text(value) => Self::Text(value.to_owned()),
                ExactCell::Blob(value) => Self::Blob(value.to_vec()),
            },
        };
        value.checked_size().ok()?;
        Some(value)
    }

    fn checked_size(&self) -> Result<usize, EditError> {
        let size = match self {
            Self::Text(value) => value.len(),
            Self::Blob(value) => value.len(),
            Self::Real(value) if !value.is_finite() => return Err(EditError::Invalid("Use a finite SQLite real value.")),
            Self::Null | Self::Integer(_) | Self::Real(_) => 8,
        };
        if size > VALUE_LIMIT {
            return Err(EditError::Invalid("A SQLite edit value exceeds 64 KiB."));
        }
        Ok(size)
    }

    fn matches(&self, raw: ValueRef<'_>) -> bool {
        match (self, raw) {
            (Self::Null, ValueRef::Null) => true,
            (Self::Integer(expected), ValueRef::Integer(actual)) => *expected == actual,
            (Self::Real(expected), ValueRef::Real(actual)) => expected.to_bits() == actual.to_bits(),
            (Self::Text(expected), ValueRef::Text(actual)) => expected.as_bytes() == actual,
            (Self::Blob(expected), ValueRef::Blob(actual)) => expected == actual,
            _ => false,
        }
    }
}

impl rusqlite::ToSql for EditValue {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        use rusqlite::types::ToSqlOutput;
        Ok(match self {
            Self::Null => ToSqlOutput::Owned(Value::Null),
            Self::Integer(value) => ToSqlOutput::Owned(Value::Integer(*value)),
            Self::Real(value) => ToSqlOutput::Owned(Value::Real(*value)),
            Self::Text(value) => ToSqlOutput::Borrowed(ValueRef::Text(value.as_bytes())),
            Self::Blob(value) => ToSqlOutput::Borrowed(ValueRef::Blob(value)),
        })
    }
}

/// One pending table edit. Originals must come from a captured table preview.
#[derive(Clone, Debug, PartialEq)]
pub enum RowEdit {
    Update { original: BTreeMap<String, EditValue>, column: String, value: EditValue },
    Insert { values: BTreeMap<String, EditValue> },
    Delete { original: BTreeMap<String, EditValue> },
}

/// Metadata for an editable table column.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditColumn {
    pub name: String,
    pub declared_type: String,
    pub primary_key: bool,
    pub nullable: bool,
    pub generated: bool,
}

/// A validated table's columns. A keyless table permits inserts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EditCapabilities {
    pub columns: Vec<EditColumn>,
}

impl EditCapabilities {
    /// Whether the table declares a primary key.
    pub fn has_primary_key(&self) -> bool {
        self.columns.iter().any(|column| column.primary_key)
    }
}

/// SQL and bound arguments for a single reviewed action.
#[derive(Clone, Debug, PartialEq)]
pub struct ReviewedStatement {
    pub sql: String,
    pub args: Vec<EditValue>,
    pub guard: Option<String>,
    pub guard_args: Vec<EditValue>,
}

/// An immutable review bound to one file, table schema and edit batch.
#[derive(Clone)]
pub struct ReviewedEdits {
    file: EditFile,
    relation: Relation,
    schema: TableSchema,
    statements: Vec<ReviewedStatement>,
    originals: Vec<Vec<EditValue>>,
    consumed: Arc<AtomicBool>,
}

impl std::fmt::Debug for ReviewedEdits {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("ReviewedEdits").field("statement_count", &self.statements.len()).finish_non_exhaustive()
    }
}

/// Current state of the first stale change in a rolled-back batch.
#[derive(Debug, PartialEq)]
pub struct EditConflict {
    pub change_index: usize,
    pub current: ConflictRow,
}

/// Only a complete row with the original key can supply a new edit guard.
#[derive(Debug, PartialEq)]
pub enum ConflictRow {
    Present(BTreeMap<String, EditValue>),
    Missing,
    Unavailable,
}

impl ReviewedEdits {
    /// Re-read the guarded columns by primary key after an optimistic write conflict.
    ///
    /// # Errors
    /// Returns an error if the reviewed file or schema changed or SQLite cannot read it.
    pub fn first_conflict(&self) -> Result<Option<EditConflict>, EditError> {
        let mut connection = self.file.connect(OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let transaction = connection.transaction()?;
        if read_schema(&transaction, &self.relation)? != self.schema {
            return Err(EditError::ChangedSchema);
        }
        for (change_index, (statement, expected)) in self.statements.iter().zip(&self.originals).enumerate() {
            let Some(guard) = &statement.guard else { continue };
            let mut query = transaction.prepare(guard)?;
            let names = query.column_names().map(str::to_owned).collect::<Vec<_>>();
            let mut rows = query.query(params_from_iter(&statement.guard_args))?;
            let current = if let Some(row) = rows.next()? {
                let mut matches = true;
                for (index, value) in expected.iter().enumerate() {
                    matches &= value.matches(row.get_ref(index)?);
                }
                if matches {
                    continue;
                }
                let mut values = BTreeMap::new();
                let mut bytes = 0;
                for (index, name) in names.iter().enumerate() {
                    let raw = row.get_ref(index)?;
                    let value = match raw {
                        ValueRef::Null => EditValue::Null,
                        ValueRef::Integer(value) => EditValue::Integer(value),
                        ValueRef::Real(value) if value.is_finite() => EditValue::Real(value),
                        ValueRef::Text(text) if text.len() <= VALUE_LIMIT => {
                            let Ok(text) = std::str::from_utf8(text) else { break };
                            EditValue::Text(text.to_owned())
                        }
                        ValueRef::Blob(bytes) if bytes.len() <= VALUE_LIMIT => EditValue::Blob(bytes.to_vec()),
                        _ => break,
                    };
                    bytes += value.checked_size()?;
                    if bytes > BATCH_BYTE_LIMIT {
                        break;
                    }
                    values.insert(name.clone(), value);
                }
                if values.len() == names.len()
                    && self.schema.key.iter().zip(&statement.guard_args).all(|(index, key)| values.get(&self.schema.columns[*index].name) == Some(key))
                {
                    ConflictRow::Present(values)
                } else {
                    ConflictRow::Unavailable
                }
            } else {
                ConflictRow::Missing
            };
            self.file.verify()?;
            return Ok(Some(EditConflict { change_index, current }));
        }
        self.file.verify()?;
        Ok(None)
    }

    /// Statements and their arguments in application order.
    pub fn statements(&self) -> &[ReviewedStatement] {
        &self.statements
    }
}

/// A local SQLite reviewed-write operation failed.
#[derive(Debug)]
pub enum EditError {
    Unavailable,
    Invalid(&'static str),
    ChangedSchema,
    ChangedFile,
    ChangedRow,
    Unsafe(&'static str),
    OutcomeUnknown,
    Sqlite(rusqlite::Error),
    Io(std::io::Error),
}

impl std::fmt::Display for EditError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable => f.write_str("The selected SQLite file or table is unavailable for edits."),
            Self::Invalid(message) | Self::Unsafe(message) => f.write_str(message),
            Self::ChangedSchema => f.write_str("The SQLite file or schema changed after review. Review the edits again."),
            Self::ChangedFile => f.write_str("The SQLite file changed. Open it again."),
            Self::ChangedRow => f.write_str("A SQLite row changed since it was loaded. The batch was rolled back."),
            Self::OutcomeUnknown => f.write_str("SQLite did not confirm the commit outcome. Reload the table before trying again."),
            Self::Sqlite(error) => error.fmt(f),
            Self::Io(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for EditError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Sqlite(error) => Some(error),
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<rusqlite::Error> for EditError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<std::io::Error> for EditError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct EditFile {
    path: PathBuf,
    identity: FileIdentity,
}

#[cfg(unix)]
type FileIdentity = (u64, u64, Option<std::time::SystemTime>);
#[cfg(windows)]
type FileIdentity = std::sync::Arc<same_file::Handle>;

impl EditFile {
    pub(super) fn resolve(path: &Path) -> Result<Self, EditError> {
        let path = fs::canonicalize(path)?;
        let metadata = fs::symlink_metadata(&path)?;
        if !metadata.is_file() || metadata.permissions().readonly() {
            return Err(EditError::Unavailable);
        }
        #[cfg(unix)]
        let identity = {
            use std::os::unix::fs::MetadataExt as _;
            (metadata.dev(), metadata.ino(), metadata.created().ok())
        };
        #[cfg(windows)]
        let identity = std::sync::Arc::new(same_file::Handle::from_file(fs::OpenOptions::new().read(true).write(true).open(&path)?)?);
        Ok(Self { path, identity })
    }

    pub(super) fn resolve_from_identity(path: &Path, expected: &SqliteFileIdentity) -> Result<Self, EditError> {
        ensure_identity(path, expected)?;
        let resolved = Self::resolve(path);
        ensure_identity(path, expected)?;
        let resolved = resolved?;
        resolved.verify_selected_identity(path, expected)?;
        Ok(resolved)
    }

    pub(super) fn verify_selected_identity(&self, source: &Path, expected: &SqliteFileIdentity) -> Result<(), EditError> {
        ensure_identity(source, expected)?;
        if self.path != source {
            ensure_identity(&self.path, expected)?;
        }
        Ok(())
    }

    pub(super) fn verify(&self) -> Result<(), EditError> {
        if Self::resolve(&self.path).ok().as_ref() != Some(self) {
            return Err(EditError::ChangedSchema);
        }
        Ok(())
    }

    fn connect(&self, access: OpenFlags) -> Result<Connection, EditError> {
        self.connect_with_budget(access, QUERY_TIMEOUT, None)
    }

    pub(super) fn connect_with_budget(&self, access: OpenFlags, budget: Duration, cancellation: Option<&QueryCancellation>) -> Result<Connection, EditError> {
        let mut connection = Connection::open_with_flags(&self.path, access | OpenFlags::SQLITE_OPEN_NO_MUTEX | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
        if access == OpenFlags::SQLITE_OPEN_READ_WRITE && connection.is_readonly("main")? {
            return Err(EditError::Unavailable);
        }
        connection.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
        connection.set_db_config(DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA, false)?;
        connection.set_db_config(DbConfig::SQLITE_DBCONFIG_DQS_DML, false)?;
        connection.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, true)?;
        connection.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
        let deadline = Instant::now() + budget;
        let cancellation = cancellation.cloned();
        let cancellable = cancellation.is_some();
        let should_stop = move || Instant::now() >= deadline || cancellation.as_ref().is_some_and(QueryCancellation::is_cancelled);
        if cancellable {
            let should_stop = should_stop.clone();
            connection.busy_handler(Some(move |attempt| {
                const RETRY: Duration = Duration::from_millis(10);
                if RETRY.saturating_mul(u32::try_from(attempt).unwrap_or(u32::MAX)) >= QUERY_TIMEOUT || should_stop() {
                    return false;
                }
                std::thread::sleep(RETRY);
                !should_stop()
            }))?;
        } else {
            connection.busy_timeout(QUERY_TIMEOUT)?;
        }
        connection.progress_handler(1_000, Some(should_stop))?;
        self.verify()?;
        Ok(connection)
    }
}

fn ensure_identity(path: &Path, expected: &SqliteFileIdentity) -> Result<(), EditError> {
    if SqliteFileIdentity::read(path).is_ok_and(|actual| actual == *expected) { Ok(()) } else { Err(EditError::ChangedFile) }
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct TableSchema {
    version: i64,
    root_page: i64,
    definition: String,
    pub(super) columns: Vec<EditColumn>,
    pub(super) defaults: Vec<Option<String>>,
    pub(super) key: Vec<usize>,
    pub(super) without_rowid: bool,
    pub(super) strict: bool,
}

/// Inspect an existing SQLite table for reviewed writes using a read-only connection.
///
/// # Errors
/// Rejects inaccessible, unsupported or unsafe tables and files.
pub fn sqlite_edit_capabilities(path: &Path, relation: &Relation) -> Result<EditCapabilities, EditError> {
    let file = EditFile::resolve(path)?;
    edit_capabilities(&file, relation)
}

/// Inspect the table only while the supplied path still identifies the opened SQLite file.
///
/// # Errors
/// Also returns `ChangedFile` if the selected file was replaced.
pub fn sqlite_edit_capabilities_from_identity(path: &Path, relation: &Relation, expected: &SqliteFileIdentity) -> Result<EditCapabilities, EditError> {
    let file = EditFile::resolve_from_identity(path, expected)?;
    let result = edit_capabilities(&file, relation);
    file.verify_selected_identity(path, expected)?;
    result
}

fn edit_capabilities(file: &EditFile, relation: &Relation) -> Result<EditCapabilities, EditError> {
    let mut connection = file.connect(OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let transaction = connection.transaction()?;
    Ok(EditCapabilities { columns: read_schema(&transaction, relation)?.columns })
}

/// Build an immutable batch for review without writing to the database.
///
/// # Errors
/// Rejects unsafe files and tables, unsupported edits, missing original values and oversized batches.
pub fn sqlite_plan_edits(path: &Path, relation: &Relation, changes: &[RowEdit]) -> Result<ReviewedEdits, EditError> {
    plan_edits(path, relation, changes, None)
}

/// Review changes only for the same SQLite file that supplied the table preview.
///
/// # Errors
/// Also returns `ChangedFile` if the selected file was replaced.
pub fn sqlite_plan_edits_from_identity(
    path: &Path,
    relation: &Relation,
    changes: &[RowEdit],
    expected: &SqliteFileIdentity,
) -> Result<ReviewedEdits, EditError> {
    plan_edits(path, relation, changes, Some(expected))
}

fn plan_edits(path: &Path, relation: &Relation, changes: &[RowEdit], expected: Option<&SqliteFileIdentity>) -> Result<ReviewedEdits, EditError> {
    if changes.is_empty() || changes.len() > CHANGE_LIMIT {
        return Err(EditError::Invalid("Stage between one and 50 SQLite row edits."));
    }
    let file = match expected {
        Some(expected) => EditFile::resolve_from_identity(path, expected)?,
        None => EditFile::resolve(path)?,
    };
    let connection = file.connect(OpenFlags::SQLITE_OPEN_READ_ONLY);
    if let Some(expected) = expected {
        file.verify_selected_identity(path, expected)?;
    }
    let mut connection = connection?;
    let transaction = connection.transaction()?;
    let schema = read_schema(&transaction, relation)?;
    let mut statements = Vec::<ReviewedStatement>::with_capacity(changes.len());
    let mut originals = Vec::with_capacity(changes.len());
    let mut staged_bytes = 0;
    let target = format!("main.{}", quote_identifier(&relation.name));
    for change in changes {
        let (statement, original) = plan_statement(&schema, &target, change)?;
        if statement.guard.is_some() {
            let edited_column = match change {
                RowEdit::Update { column, .. } => Some(column),
                RowEdit::Delete { .. } => None,
                RowEdit::Insert { .. } => unreachable!("an insert has no original row guard"),
            };
            for (previous, other) in statements.iter().zip(changes) {
                if previous.guard_args != statement.guard_args {
                    continue;
                }
                match (edited_column, other) {
                    (Some(column), RowEdit::Update { column: other, .. }) if column != other => {}
                    _ => return Err(EditError::Invalid("The SQLite batch contains overlapping edits to one row.")),
                }
            }
        }
        staged_bytes += statement.sql.len() + statement.guard.as_ref().map_or(0, String::len);
        for value in statement.args.iter().chain(&statement.guard_args).chain(&original) {
            staged_bytes += value.checked_size()?;
        }
        if staged_bytes > BATCH_BYTE_LIMIT {
            return Err(EditError::Invalid("The SQLite edit batch exceeds 1 MiB."));
        }
        statements.push(statement);
        originals.push(original);
    }
    drop(transaction);
    if let Some(expected) = expected {
        file.verify_selected_identity(path, expected)?;
    }
    Ok(ReviewedEdits { file, relation: relation.clone(), schema, statements, originals, consumed: Arc::default() })
}

/// Apply exactly the reviewed changes in an immediate SQLite transaction.
///
/// # Errors
/// Rejects changed files, schemas and original rows. Any failure before commit
/// rolls back the batch. An ambiguous commit is reported separately. After
/// starting a transaction, applying again requires a new review.
pub fn sqlite_apply_edits(path: &Path, review: &ReviewedEdits) -> Result<usize, EditError> {
    if review.consumed.load(Ordering::Acquire) {
        return Err(EditError::Invalid(REVIEW_USED));
    }
    let file = EditFile::resolve(path).map_err(|_| EditError::ChangedSchema)?;
    if file != review.file {
        return Err(EditError::ChangedSchema);
    }
    let mut connection = file.connect(OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    install_write_authorizer(&mut connection, &review.relation.name)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    if review.consumed.swap(true, Ordering::AcqRel) {
        return Err(EditError::Invalid(REVIEW_USED));
    }
    file.verify()?;
    let schema = read_schema(&transaction, &review.relation).map_err(|error| match error {
        EditError::Unavailable => EditError::ChangedSchema,
        error => error,
    })?;
    if schema != review.schema {
        return Err(EditError::ChangedSchema);
    }

    for (statement, original) in review.statements.iter().zip(&review.originals) {
        if let Some(guard) = &statement.guard {
            check_original(&transaction, guard, &statement.guard_args, original)?;
        }
        if transaction.execute(&statement.sql, params_from_iter(&statement.args))? != 1 {
            return Err(EditError::ChangedRow);
        }
    }
    file.verify()?;
    transaction.commit().map_err(|error| match error.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked | ErrorCode::ConstraintViolation | ErrorCode::OperationInterrupted) => {
            EditError::Sqlite(error)
        }
        _ => EditError::OutcomeUnknown,
    })?;
    Ok(review.statements.len())
}

fn read_schema(connection: &Connection, relation: &Relation) -> Result<TableSchema, EditError> {
    let schema = read_insert_schema(connection, relation)?;
    verify_foreign_key_actions(connection, &relation.name)?;
    Ok(schema)
}

pub(super) fn read_insert_schema(connection: &Connection, relation: &Relation) -> Result<TableSchema, EditError> {
    if relation.kind != RelationKind::Table || relation.name.len() > MAX_SQL_BYTES || relation.name.contains('\0') {
        return Err(EditError::Unavailable);
    }
    let version = connection.query_row("PRAGMA main.schema_version", [], |row| row.get(0))?;
    let mode: String = connection.query_row("PRAGMA main.journal_mode", [], |row| row.get(0))?;
    if !matches!(mode.as_str(), "delete" | "truncate" | "persist" | "wal") {
        return Err(EditError::Unsafe("The SQLite journal mode does not support durable reviewed writes."));
    }
    let identifier = quote_identifier(&relation.name);
    let (kind, without_rowid, strict): (String, bool, bool) = connection
        .query_row(&format!("PRAGMA main.table_list({identifier})"), [], |row| Ok((row.get(2)?, row.get(4)?, row.get(5)?)))
        .optional()?
        .ok_or(EditError::Unavailable)?;
    if kind != "table" {
        return Err(EditError::Unavailable);
    }
    let (root_page, definition): (i64, String) = connection
        .query_row(
            "SELECT rootpage, sql FROM main.sqlite_schema
             WHERE type='table' AND name=?1 COLLATE BINARY AND name NOT GLOB 'sqlite_*' AND rootpage>0",
            [&relation.name],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or(EditError::Unavailable)?;
    if definition.len() > MAX_SQL_BYTES {
        return Err(EditError::Unsafe("The SQLite table definition is too large to review."));
    }
    let has_trigger: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM main.sqlite_schema WHERE type='trigger' AND tbl_name=?1 COLLATE NOCASE)",
        [&relation.name],
        |row| row.get(0),
    )?;
    if has_trigger {
        return Err(EditError::Unsafe("Reviewed SQLite edits require a table without triggers."));
    }
    let mut statement = connection.prepare(&format!("PRAGMA main.table_xinfo({identifier})"))?;
    let mut rows = statement.query([])?;
    let mut columns = Vec::new();
    let mut defaults = Vec::new();
    let mut ordered_keys = Vec::new();
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        let declared_type: String = row.get(2)?;
        let not_null: bool = row.get(3)?;
        let primary_rank = usize::try_from(row.get::<_, i64>(5)?).map_err(|_| EditError::Unsafe("The SQLite table has an invalid primary key ordinal."))?;
        let hidden: u8 = row.get(6)?;
        if columns.len() == COLUMN_LIMIT || name.len() > 1024 || declared_type.len() > 1024 || !matches!(hidden, 0 | 2 | 3) {
            return Err(EditError::Unsafe("The SQLite table has unsupported or oversized column metadata."));
        }
        if primary_rank != 0 {
            ordered_keys.push((primary_rank, columns.len()));
        }
        defaults.push(row.get(4)?);
        columns.push(EditColumn {
            name,
            declared_type,
            primary_key: primary_rank != 0,
            nullable: !(not_null || primary_rank != 0 && (without_rowid || strict)),
            generated: hidden != 0,
        });
    }
    if columns.is_empty() {
        return Err(EditError::Unavailable);
    }
    ordered_keys.sort_unstable();
    let key = ordered_keys.into_iter().map(|(_, position)| position).collect();
    Ok(TableSchema { version, root_page, definition, columns, defaults, key, without_rowid, strict })
}

fn verify_foreign_key_actions(connection: &Connection, target: &str) -> Result<(), EditError> {
    let mut tables = connection.prepare("PRAGMA main.table_list")?;
    let mut rows = tables.query([])?;
    let mut count = 0;
    while let Some(row) = rows.next()? {
        if row.get::<_, String>(2)? != "table" {
            continue;
        }
        let name: String = row.get(1)?;
        if name.starts_with("sqlite_") {
            continue;
        }
        count += 1;
        if count > MAX_OBJECTS {
            return Err(EditError::Unsafe("The SQLite catalog is too large to verify foreign key actions."));
        }
        let mut keys = connection.prepare(&format!("PRAGMA main.foreign_key_list({})", quote_identifier(&name)))?;
        let mut refs = keys.query([])?;
        while let Some(reference) = refs.next()? {
            let parent: String = reference.get(2)?;
            if parent.eq_ignore_ascii_case(target) {
                let on_update: String = reference.get(5)?;
                let on_delete: String = reference.get(6)?;
                if !matches!(on_update.as_str(), "NO ACTION" | "RESTRICT") || !matches!(on_delete.as_str(), "NO ACTION" | "RESTRICT") {
                    return Err(EditError::Unsafe("Reviewed SQLite edits require foreign keys without cascading actions on this table."));
                }
            }
        }
    }
    Ok(())
}

fn install_write_authorizer(connection: &mut Connection, target: &str) -> Result<(), EditError> {
    authorize_table_writes(connection, target, false)
}

pub(super) fn install_insert_authorizer(connection: &mut Connection, target: &str) -> Result<(), EditError> {
    authorize_table_writes(connection, target, true)
}

fn authorize_table_writes(connection: &mut Connection, target: &str, insert_only: bool) -> Result<(), EditError> {
    let target = target.to_owned();
    connection.authorizer(Some(move |context: AuthContext<'_>| {
        if context.accessor.is_some() {
            return Authorization::Deny;
        }
        match context.action {
            AuthAction::Insert { table_name } if table_name == target && context.database_name == Some("main") => Authorization::Allow,
            AuthAction::Update { table_name, .. } | AuthAction::Delete { table_name }
                if !insert_only && table_name == target && context.database_name == Some("main") =>
            {
                Authorization::Allow
            }
            AuthAction::Read { .. } if context.database_name == Some("main") || context.database_name.is_none() => Authorization::Allow,
            AuthAction::Select | AuthAction::Recursive | AuthAction::Transaction { .. } => Authorization::Allow,
            AuthAction::Pragma { pragma_name: "schema_version" | "journal_mode", pragma_value: None }
            | AuthAction::Pragma { pragma_name: "table_list" | "table_xinfo" | "foreign_key_list", .. }
                if context.database_name == Some("main") =>
            {
                Authorization::Allow
            }
            AuthAction::Function { function_name } if !function_name.eq_ignore_ascii_case("load_extension") => Authorization::Allow,
            _ => Authorization::Deny,
        }
    }))?;
    Ok(())
}

fn plan_statement(schema: &TableSchema, table: &str, change: &RowEdit) -> Result<(ReviewedStatement, Vec<EditValue>), EditError> {
    if let RowEdit::Insert { values } = change {
        let mut names = Vec::with_capacity(values.len().min(COLUMN_LIMIT));
        let mut args = Vec::with_capacity(names.capacity());
        if values.len() > schema.columns.len() {
            return Err(EditError::Invalid("A SQLite insert contains an unknown column."));
        }
        for column in &schema.columns {
            if let Some(value) = values.get(&column.name) {
                if column.generated {
                    return Err(EditError::Invalid("Omit generated SQLite columns from an insert."));
                }
                verify_replacement(column, value)?;
                names.push(quote_identifier(&column.name));
                args.push(value.clone());
            }
        }
        if names.len() != values.len() {
            return Err(EditError::Invalid("A SQLite insert contains an unknown column."));
        }
        let sql = if names.is_empty() {
            format!("INSERT OR ABORT INTO {table} DEFAULT VALUES")
        } else {
            let parameters = vec!["?"; names.len()].join(", ");
            format!("INSERT OR ABORT INTO {table} ({}) VALUES ({parameters})", names.join(", "))
        };
        return Ok((ReviewedStatement { sql, args, guard: None, guard_args: Vec::new() }, Vec::new()));
    }
    if schema.key.is_empty() {
        return Err(EditError::Invalid("Updating or deleting SQLite rows requires a declared primary key."));
    }
    let mut key_columns = Vec::with_capacity(schema.key.len());
    let mut guard_args = Vec::with_capacity(schema.key.len());
    let original = match change {
        RowEdit::Update { original, .. } | RowEdit::Delete { original } => original,
        RowEdit::Insert { .. } => unreachable!("inserts are handled before constructing a guard"),
    };
    for index in &schema.key {
        let column = &schema.columns[*index];
        let value = original
            .get(&column.name)
            .filter(|value| !matches!(value, EditValue::Null))
            .ok_or(EditError::Invalid("The loaded SQLite row does not have a complete non-NULL primary key."))?;
        value.checked_size()?;
        key_columns.push(quote_identifier(&column.name));
        guard_args.push(value.clone());
    }
    let predicate = key_columns.iter().map(|key| format!("{key} IS ?")).collect::<Vec<_>>().join(" AND ");
    let (sql, args, selected, expected) = match change {
        RowEdit::Update { column, value, .. } => {
            let field = schema
                .columns
                .iter()
                .find(|field| &field.name == column && !field.primary_key && !field.generated)
                .ok_or(EditError::Invalid("Choose a writable SQLite column outside the primary key."))?;
            verify_replacement(field, value)?;
            let old = original.get(column).ok_or(EditError::Invalid("The loaded SQLite cell has no complete original value."))?;
            old.checked_size()?;
            let field = quote_identifier(&field.name);
            let mut args = vec![value.clone()];
            args.extend_from_slice(&guard_args);
            let mut projection = key_columns;
            projection.push(field.clone());
            let mut expected = guard_args.clone();
            expected.push(old.clone());
            (format!("UPDATE OR ABORT {table} SET {field} = ? WHERE {predicate}"), args, projection, expected)
        }
        RowEdit::Delete { .. } => {
            if original.len() != schema.columns.len() {
                return Err(EditError::Invalid("A SQLite delete requires the complete loaded row."));
            }
            let mut projection = Vec::with_capacity(schema.columns.len());
            let mut expected = Vec::with_capacity(schema.columns.len());
            for column in &schema.columns {
                let value = original.get(&column.name).ok_or(EditError::Invalid("A SQLite delete requires the complete loaded row."))?;
                value.checked_size()?;
                projection.push(quote_identifier(&column.name));
                expected.push(value.clone());
            }
            (format!("DELETE FROM {table} WHERE {predicate}"), guard_args.clone(), projection, expected)
        }
        RowEdit::Insert { .. } => unreachable!("inserts are handled before constructing a guard"),
    };
    let guard = format!("SELECT {} FROM {table} WHERE {predicate} LIMIT 2", selected.join(", "));
    Ok((ReviewedStatement { sql, args, guard: Some(guard), guard_args }, expected))
}

fn verify_replacement(column: &EditColumn, value: &EditValue) -> Result<(), EditError> {
    if matches!(value, EditValue::Null) && !column.nullable {
        return Err(EditError::Invalid("The selected SQLite column requires a non-NULL value."));
    }
    value.checked_size()?;
    Ok(())
}

fn check_original(connection: &Connection, guard: &str, args: &[EditValue], expected: &[EditValue]) -> Result<(), EditError> {
    let mut statement = connection.prepare(guard)?;
    let mut rows = statement.query(params_from_iter(args))?;
    let row = rows.next()?.ok_or(EditError::ChangedRow)?;
    for (index, expected) in expected.iter().enumerate() {
        if !expected.matches(row.get_ref(index)?) {
            return Err(EditError::ChangedRow);
        }
    }
    if rows.next()?.is_some() {
        return Err(EditError::ChangedRow);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reviewed_default_insert_is_single_use_across_clones() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let connection = Connection::open(file.path()).unwrap();
        connection.execute_batch("CREATE TABLE additions(value TEXT DEFAULT 'item')").unwrap();
        let relation = Relation { name: "additions".to_owned(), kind: RelationKind::Table };
        let changes = [RowEdit::Insert { values: BTreeMap::new() }];
        let review = sqlite_plan_edits(file.path(), &relation, &changes).unwrap();
        let clone = review.clone();

        assert_eq!(sqlite_apply_edits(file.path(), &review).unwrap(), 1);
        assert!(matches!(sqlite_apply_edits(file.path(), &clone), Err(EditError::Invalid(REVIEW_USED))));
        let count: u32 = connection.query_row("SELECT count(*) FROM additions", [], |row| row.get(0)).unwrap();
        assert_eq!(count, 1);
    }
}
