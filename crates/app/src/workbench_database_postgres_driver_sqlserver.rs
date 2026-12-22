//! The fixed native protocol surface for SQL Server reads and reviewed row edits.

use std::sync::atomic::{AtomicBool, Ordering};

use super::*;

const EDIT_REVIEW: &str = "native-sqlserver-row-review";
const EDIT_APPLY: &str = "native-sqlserver-row-apply";
const SNAPSHOT: &str = "native-schema-snapshot";
const SQL_WRITE_REVIEW: &str = "native-sql-write-review";
const SQL_WRITE_APPLY: &str = "native-sql-write-apply";
const MIGRATION_REVIEW: &str = "native-migration-review";
const MIGRATION_APPLY: &str = "native-migration-apply";
const IMPORT_INSPECT: &str = "native-import-inspect";
const IMPORT_PREVIEW: &str = "native-import-preview";
const IMPORT_APPLY: &str = "native-import-apply";
const DATA_SNAPSHOT: &str = "native-data-snapshot";
const DATA_SCAN: &str = "native-data-scan";
const DATA_PROBE: &str = "native-data-probe";
const DATA_TRANSFER: &str = "native-data-transfer";
const EDIT_RESPONSE_BYTES: u64 = 4096;
const EDIT_BATCH_REVIEW_BYTES: u64 = 32 * 1024;
const EDIT_TIMEOUT: Duration = Duration::from_secs(32);
const MAX_EDIT_TEXT_BYTES: usize = 4096;
pub(crate) const MAX_ROW_EDIT_CELLS: usize = 8;

pub(in super::super) fn valid_sql_server_identifier(part: &str) -> bool {
    valid_identifier(part) && part.encode_utf16().count() <= 128
}

impl BrowseRequest {
    fn valid_sql_server(&self) -> bool {
        self.page <= 1_000_000
            && self.search.as_ref().is_none_or(|term| !term.is_empty() && term.len() <= 256 && !term.contains('\0'))
            && self.filters.len() <= 5
            && self.sorts.len() <= 5
            && self.filters.iter().all(|filter| {
                valid_sql_server_identifier(&filter.column) && !filter.value.is_empty() && filter.value.len() <= 256 && !filter.value.contains('\0')
            })
            && self
                .sorts
                .iter()
                .enumerate()
                .all(|(index, sort)| valid_sql_server_identifier(&sort.column) && !self.sorts[..index].iter().any(|previous| previous.column == sort.column))
    }
}

impl Request<'_> {
    pub(super) fn validate_wire(&self) -> Result<(), ProbeError> {
        self.source.validate_wire_options()?;
        let row_edit = matches!(self.operation, EDIT_REVIEW | EDIT_APPLY);
        if row_edit != self.native_sqlserver_edit.is_some() || row_edit && self.source.engine != "sqlserver" {
            return Err(ProbeError::Rejected);
        }
        // CockroachDB has its own fixed surface: reads only (`driver_cockroach.rs`).
        if self.source.engine == "cockroach" {
            return self.validate_cockroach_wire();
        }
        // ClickHouse has its own fixed surface: reads only (`driver_clickhouse.rs`).
        if self.source.engine == "clickhouse" {
            return self.validate_clickhouse_wire();
        }
        // DuckDB has its own fixed surface: reads of a local file only (`driver_duckdb.rs`).
        if self.source.engine == "duckdb" {
            return self.validate_duckdb_wire();
        }
        // Redis has its own fixed surface: reads of keys and allowlisted console commands only (`driver_redis.rs`).
        if self.source.engine == "redis" {
            return self.validate_redis_wire();
        }
        // MongoDB has its own fixed surface: reads of collections and allowlisted console commands only
        // (`driver_mongodb.rs`).
        if self.source.engine == "mongodb" {
            return self.validate_mongodb_wire();
        }
        if self.source.engine != "sqlserver" {
            return Ok(());
        }
        let source = &self.source;
        let migration = matches!(self.operation, MIGRATION_REVIEW | MIGRATION_APPLY);
        let sql_write = matches!(self.operation, SQL_WRITE_REVIEW | SQL_WRITE_APPLY);
        let import = matches!(self.operation, IMPORT_INSPECT | IMPORT_PREVIEW | IMPORT_APPLY);
        let transfer = self.operation == DATA_TRANSFER;
        // A data transfer reviews through the read-only connection and applies through a writable one.
        let transfer_apply = transfer && self.native_data_transfer.as_ref().is_some_and(|payload| !payload.review());
        // Only a row edit, SQL write, migration, import or transfer apply writes, and only those connect without the
        // read-only flag.
        if source.read_only == (matches!(self.operation, EDIT_APPLY | SQL_WRITE_APPLY | MIGRATION_APPLY | IMPORT_APPLY) || transfer_apply)
            || !direct_source(source)
            || self.sql_cursor.is_some()
            || self.sql_span.is_some()
            || self.sql_script.is_some()
            || self.changes.is_some()
            || self.reviewed_change_digest.is_some()
            || self.native_review.is_some()
            || self.write_environment.is_some()
            || self.schema_name.is_some() != (self.operation == SNAPSHOT)
            || self.native_import.is_some() != import
            || self.native_data_transfer.is_some() != transfer
            || self.native_data_scan.is_some() != (self.operation == DATA_SCAN)
            || self.native_data_probe.is_some() != (self.operation == DATA_PROBE)
            || self.native_sql_write.is_some() != sql_write
            || self.native_migration.is_some() != migration
        {
            return Err(ProbeError::Rejected);
        }
        if self.object_search.is_some() != (self.operation == "search-objects") {
            return Err(ProbeError::Rejected);
        }
        let export = matches!(self.operation, "native-export-csv" | "native-export-jsonl");
        let accepts_sql = matches!(self.operation, "query" | "explain") || export || sql_write;
        if (!accepts_sql && self.sql.is_some())
            || self.parameters.as_ref().is_some_and(|values| !accepts_sql || self.sql.is_none() || !valid_sql_server_parameters(values))
        {
            return Err(ProbeError::Rejected);
        }
        let relation = |relation| valid_relation(Engine::SqlServer, relation);
        let sql = self.sql.is_some_and(|sql| sql.len() <= MAX_SQL_BYTES && !sql.trim().is_empty() && !sql.contains('\0'));
        let allowed = match self.operation {
            "verify-profile" | "connection-diagnostics" | "objects" | "native-schema-names" => self.object.is_none() && self.browse.is_none(),
            SNAPSHOT => self.object.is_none() && self.browse.is_none() && self.schema_name.is_some_and(valid_sql_server_identifier),
            // The source of a migration is read through its own read-only direct connection.
            MIGRATION_REVIEW | MIGRATION_APPLY => {
                self.object.is_none()
                    && self.browse.is_none()
                    && self.native_migration.as_ref().is_some_and(|payload| payload.source().read_only && direct_source(payload.source()))
                    && source.ca_certificate_pem.is_none_or(|ca| !ca.trim().is_empty() && ca.len() <= MAX_CA_BYTES)
            }
            "search-objects" => {
                self.object.is_none()
                    && self.browse.is_none()
                    && self.object_search.as_ref().is_some_and(|s| !s.query.is_empty() && s.query.len() <= 1024 && !s.query.contains('\0'))
            }
            "lookup-object" => {
                self.object.is_some_and(|key| key.kind.is_empty() && valid_sql_server_identifier(&key.schema) && valid_sql_server_identifier(&key.name))
                    && self.browse.is_none()
            }
            "sql-catalog" => self.object.is_none_or(relation) && self.browse.is_none(),
            "open-object" => self.object.is_some_and(relation) && self.browse.is_none_or(BrowseRequest::valid_sql_server),
            "relation-structure" => self.object.is_some_and(relation) && self.browse.is_none(),
            "object-relationships" => self.object.is_some_and(|object| object.kind == "table" && relation(object)) && self.browse.is_none(),
            EDIT_REVIEW | EDIT_APPLY => {
                self.object.is_some_and(|object| {
                    object.kind == "table" && relation(object) && self.native_sqlserver_edit.as_ref().is_some_and(|edit| edit.valid_for(self.operation, object))
                }) && self.browse.is_none()
                    && source.ca_certificate_pem.is_none_or(|ca| !ca.trim().is_empty() && ca.len() <= MAX_CA_BYTES)
            }
            "query" | "explain" => self.object.is_none() && self.browse.is_none() && sql,
            // An apply names the table its review found; the driver proves it again.
            SQL_WRITE_REVIEW | SQL_WRITE_APPLY => {
                self.object.is_none_or(|object| object.kind == "table" && relation(object))
                    && (self.operation == SQL_WRITE_APPLY || self.object.is_none())
                    && self.browse.is_none()
                    && sql
                    && source.ca_certificate_pem.is_none_or(|ca| !ca.trim().is_empty() && ca.len() <= MAX_CA_BYTES)
            }
            // An import names the table it fills; the driver proves the table and every mapped column itself.
            IMPORT_INSPECT | IMPORT_PREVIEW | IMPORT_APPLY => {
                self.object.is_some_and(|object| object.kind == "table" && relation(object))
                    && self.browse.is_none()
                    && self.native_import.as_ref().is_some_and(|payload| payload.valid_for_sqlserver(self.operation))
                    && source.ca_certificate_pem.is_none_or(|ca| !ca.trim().is_empty() && ca.len() <= MAX_CA_BYTES)
            }
            // A transfer writes one table from another table of SQL Server, read through its own read-only direct
            // connection; the driver proves both tables, their columns and every reviewed row itself.
            DATA_TRANSFER => {
                self.object.is_some_and(|object| object.kind == "table" && relation(object))
                    && self.browse.is_none()
                    && self.native_data_transfer.as_ref().is_some_and(|payload| {
                        let peer = payload.source();
                        peer.engine == "sqlserver"
                            && peer.read_only
                            && direct_source(peer)
                            && peer.ca_certificate_pem.is_none_or(|ca| !ca.trim().is_empty() && ca.len() <= MAX_CA_BYTES)
                            && payload.object().kind == "table"
                            && relation(payload.object())
                    })
                    && source.ca_certificate_pem.is_none_or(|ca| !ca.trim().is_empty() && ca.len() <= MAX_CA_BYTES)
            }
            // A data comparison, a page of its scan or a probe reads one table through the read-only connection.
            DATA_SNAPSHOT | DATA_SCAN | DATA_PROBE => self.object.is_some_and(|object| object.kind == "table" && relation(object)) && self.browse.is_none(),
            "native-export-csv" | "native-export-jsonl" if self.sql.is_some() => self.object.is_none() && self.browse.is_none() && sql,
            "native-export-csv" | "native-export-jsonl" => {
                self.object.is_some_and(|object| object.kind == "table" && relation(object))
                    && self.browse.is_none_or(|browse| browse.page == 0 && browse.valid_sql_server())
            }
            _ => false,
        };
        if allowed { Ok(()) } else { Err(ProbeError::Rejected) }
    }
}

/// A direct SQL Server connection with a SQL login, as the driver accepts one.
fn direct_source(source: &Source<'_>) -> bool {
    source.ssh_bastion.is_none()
        && source.ssh_jumps.is_empty()
        && source.ssh_auth.is_empty()
        && source.ssh_master.is_none()
        && !source.client_identity_required
        && source.client_certificate_pem.is_none()
        && source.client_private_key_pem.is_none()
        && super::super::valid_endpoint_host(source.host)
        && source.port != 0
        && !source.user.contains('\\')
        && [source.user, source.database, source.password].into_iter().all(valid_sql_server_identifier)
}

fn valid_sql_server_parameters(values: &BTreeMap<&str, Parameter<'_>>) -> bool {
    let mut total = 0;
    (1..=24).contains(&values.len())
        && values.iter().all(|(name, parameter)| {
            if !valid_parameter_name(name) {
                return false;
            }
            let text = match parameter {
                Parameter::Text(text) | Parameter::Boolean(text) => *text,
                Parameter::Integer(text) | Parameter::Real(text) => text.as_str(),
                Parameter::Null => "",
            };
            total += text.len();
            text.len() <= 4096 && !text.contains('\0') && total <= 48 * 1024
        })
}

#[derive(Clone, Copy, Debug)]
enum SignedWidth {
    Small,
    Standard,
    Big,
}

impl SignedWidth {
    fn from_sql_type(data_type: &str) -> Option<Self> {
        match data_type {
            "smallint" => Some(Self::Small),
            "int" => Some(Self::Standard),
            "bigint" => Some(Self::Big),
            _ => None,
        }
    }

    fn fits(self, value: i64) -> bool {
        match self {
            Self::Small => i16::try_from(value).is_ok(),
            Self::Standard => i32::try_from(value).is_ok(),
            Self::Big => true,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Nvarchar {
    capacity: usize,
    nullable: bool,
}

impl Nvarchar {
    fn from_sql_type(data_type: &str, nullable: bool) -> Option<Self> {
        let digits = data_type.strip_prefix("nvarchar(")?.strip_suffix(')')?;
        if digits.starts_with('0') || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let capacity = digits.parse().ok()?;
        (1..=4000).contains(&capacity).then_some(Self { capacity, nullable })
    }

    fn fits(self, value: Option<&str>) -> bool {
        match value {
            Some(value) => value.len() <= MAX_EDIT_TEXT_BYTES && !value.contains('\0') && value.encode_utf16().count() <= self.capacity,
            None => self.nullable,
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Decimal {
    precision: usize,
    scale: usize,
    nullable: bool,
}

impl Decimal {
    fn from_sql_type(data_type: &str, nullable: bool) -> Option<Self> {
        let digits = data_type.strip_prefix("decimal(").or_else(|| data_type.strip_prefix("numeric("))?.strip_suffix(')')?;
        let (precision, scale) = digits.split_once(',')?;
        fn parameter(digits: &str) -> Option<usize> {
            if (digits.len() > 1 && digits.starts_with('0')) || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            digits.parse().ok()
        }
        let (precision, scale) = (parameter(precision)?, parameter(scale)?);
        (1..=38).contains(&precision).then_some(())?;
        (scale <= precision).then_some(Self { precision, scale, nullable })
    }

    fn normalize(self, value: &str) -> Option<String> {
        let negative = value.starts_with('-');
        let digits = value.strip_prefix(['-', '+']).unwrap_or(value);
        let (whole, fraction) = match digits.split_once('.') {
            Some((whole, fraction)) if !fraction.is_empty() => (whole, fraction),
            Some(_) => return None,
            None => (digits, ""),
        };
        if whole.is_empty() || fraction.len() > self.scale || !whole.bytes().chain(fraction.bytes()).all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let whole = whole.trim_start_matches('0');
        if whole.len() > self.precision - self.scale {
            return None;
        }
        let mut normalized = String::with_capacity(self.precision + 3);
        if negative && (!whole.is_empty() || fraction.bytes().any(|byte| byte != b'0')) {
            normalized.push('-');
        }
        normalized.push_str(if whole.is_empty() { "0" } else { whole });
        if self.scale != 0 {
            normalized.push('.');
            normalized.push_str(fraction);
            normalized.extend(std::iter::repeat_n('0', self.scale - fraction.len()));
        }
        Some(normalized)
    }
}

#[derive(Clone, Copy, Debug)]
enum EditColumn {
    Integer(SignedWidth),
    Text(Nvarchar),
    Decimal(Decimal),
}

enum EditCell<'a> {
    Integer { width: SignedWidth, before: i64 },
    Text { kind: Nvarchar, before: Option<&'a str> },
    Decimal { kind: Decimal, before: Option<&'a str> },
}

/// The input modes supported for a verified cell in the displayed SQL Server row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowEditCellKind {
    Integer,
    Text { nullable: bool },
    Decimal { nullable: bool },
}

/// Visible catalog evidence for a candidate SQL Server edit target.
#[derive(Clone, Debug)]
pub(crate) struct RowEditTarget {
    relation: RemoteRelation,
    key_column: String,
    key_width: SignedWidth,
    rowversion_column: String,
    editable_columns: BTreeMap<String, EditColumn>,
}

impl RowEditTarget {
    /// Finds one signed integer primary key, one rowversion and eligible value columns.
    pub(crate) fn from_structure(structure: &RelationStructure) -> Result<Self, ProbeError> {
        let mut names = HashSet::new();
        if structure.relation.kind != "table"
            || !valid_relation(Engine::SqlServer, &structure.relation)
            || !structure.is_complete()
            || structure.columns.iter().any(|column| column.generated || !valid_sql_server_identifier(&column.name) || !names.insert(&column.name))
            || structure.constraints.iter().any(|constraint| matches!(constraint.kind.as_str(), "Check" | "Foreign key"))
        {
            return Err(ProbeError::Rejected);
        }
        let mut key_columns = structure.columns.iter().filter(|column| column.primary_key != 0);
        let key = key_columns.next().ok_or(ProbeError::Rejected)?;
        let key_width = SignedWidth::from_sql_type(&key.data_type).ok_or(ProbeError::Rejected)?;
        let mut versions = structure.columns.iter().filter(|column| matches!(column.data_type.as_str(), "rowversion" | "timestamp"));
        let version = versions.next().ok_or(ProbeError::Rejected)?;
        let indexed = |name: &str| {
            let quoted = quote_identifier(name);
            structure.indexes.iter().any(|part| part.key_part.text == quoted)
        };
        if key.primary_key != 1 || key.nullable || key_columns.next().is_some() || version.nullable || indexed(&version.name) || versions.next().is_some() {
            return Err(ProbeError::Rejected);
        }
        let editable_columns: BTreeMap<_, _> = structure
            .columns
            .iter()
            .filter(|column| column.primary_key == 0 && !column.identity && !indexed(&column.name))
            .filter_map(|column| {
                let kind = SignedWidth::from_sql_type(&column.data_type)
                    .map(EditColumn::Integer)
                    .or_else(|| Nvarchar::from_sql_type(&column.data_type, column.nullable).map(EditColumn::Text))
                    .or_else(|| Decimal::from_sql_type(&column.data_type, column.nullable).map(EditColumn::Decimal))?;
                Some((column.name.clone(), kind))
            })
            .collect();
        if editable_columns.is_empty() {
            return Err(ProbeError::Rejected);
        }
        Ok(Self { relation: structure.relation.clone(), key_column: key.name.clone(), key_width, rowversion_column: version.name.clone(), editable_columns })
    }

    /// Checks whether the displayed row supplies a complete, compatible edit witness.
    pub(crate) fn can_edit_cell(&self, preview: &Preview, row: usize, column: usize) -> bool {
        self.cell(preview, row, column).is_ok()
    }

    /// Reports the input mode when the selected cell has a complete and compatible preimage.
    pub(crate) fn cell_kind(&self, preview: &Preview, row: usize, column: usize) -> Option<RowEditCellKind> {
        match self.cell(preview, row, column).ok()?.1 {
            EditCell::Integer { .. } => Some(RowEditCellKind::Integer),
            EditCell::Text { kind, .. } => Some(RowEditCellKind::Text { nullable: kind.nullable }),
            EditCell::Decimal { kind, .. } => Some(RowEditCellKind::Decimal { nullable: kind.nullable }),
        }
    }

    /// Binds a replacement of the displayed value to the selected key and rowversion.
    pub(crate) fn draft(&self, preview: &Preview, row: usize, column: usize, after: i64) -> Result<RowEditDraft, ProbeError> {
        let (name, EditCell::Integer { width, before }, witness) = self.cell(preview, row, column)? else { return Err(ProbeError::Rejected) };
        if after == before || !width.fits(after) {
            return Err(ProbeError::Rejected);
        }
        Ok(self.make_draft(name, witness, EditValues::Integer { before, after }))
    }

    /// Binds exact text or SQL NULL to the displayed preimage and observed rowversion.
    pub(crate) fn draft_text(&self, preview: &Preview, row: usize, column: usize, after: Option<&str>) -> Result<RowEditDraft, ProbeError> {
        let (name, EditCell::Text { kind, before }, witness) = self.cell(preview, row, column)? else { return Err(ProbeError::Rejected) };
        if after == before || !kind.fits(after) {
            return Err(ProbeError::Rejected);
        }
        Ok(self.make_draft(name, witness, EditValues::Text { before: before.map(str::to_owned), after: after.map(str::to_owned) }))
    }

    /// Binds a decimal at the column's exact scale or SQL NULL to the displayed rowversion.
    pub(crate) fn draft_decimal(&self, preview: &Preview, row: usize, column: usize, after: Option<&str>) -> Result<RowEditDraft, ProbeError> {
        let (name, EditCell::Decimal { kind, before }, witness) = self.cell(preview, row, column)? else { return Err(ProbeError::Rejected) };
        let after = match after {
            Some(value) => Some(kind.normalize(value).ok_or(ProbeError::Rejected)?),
            None if kind.nullable => None,
            None => return Err(ProbeError::Rejected),
        };
        if before == after.as_deref() {
            return Err(ProbeError::Rejected);
        }
        Ok(self.make_draft(name, witness, EditValues::Decimal { before: before.map(str::to_owned), after }))
    }

    fn make_draft(&self, name: &str, witness: RowWitness, values: EditValues) -> RowEditDraft {
        RowEditDraft {
            relation: self.relation.clone(),
            key_column: self.key_column.clone(),
            column: name.to_owned(),
            rowversion_column: self.rowversion_column.clone(),
            witness,
            values,
        }
    }

    fn cell<'a>(&self, preview: &'a Preview, row: usize, column: usize) -> Result<(&'a str, EditCell<'a>, RowWitness), ProbeError> {
        let name = preview.columns.get(column).ok_or(ProbeError::Rejected)?;
        let kind = self.editable_columns.get(name).ok_or(ProbeError::Rejected)?;
        let (witness, value) = RowWitness::from_preview(preview, row, column, &self.key_column, &self.rowversion_column)?;
        if !self.key_width.fits(witness.key) {
            return Err(ProbeError::Rejected);
        }
        let cell = match *kind {
            EditColumn::Integer(width) => {
                let before = preview_integer(value)?;
                if !width.fits(before) {
                    return Err(ProbeError::Rejected);
                }
                EditCell::Integer { width, before }
            }
            EditColumn::Text(kind) => {
                let before = complete_preview_text(value)?;
                if !kind.fits(before) {
                    return Err(ProbeError::Rejected);
                }
                EditCell::Text { kind, before }
            }
            EditColumn::Decimal(kind) => {
                let before = complete_preview_text(value)?;
                let valid = match before {
                    Some(value) => kind.normalize(value).as_deref() == Some(value),
                    None => kind.nullable,
                };
                if !valid {
                    return Err(ProbeError::Rejected);
                }
                EditCell::Decimal { kind, before }
            }
        };
        Ok((name, cell, witness))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RowWitness {
    key: i64,
    rowversion: [u8; 8],
}

impl RowWitness {
    fn from_preview<'a>(preview: &'a Preview, row: usize, column: usize, key_column: &str, rowversion_column: &str) -> Result<(Self, &'a Cell), ProbeError> {
        let mut names = HashSet::new();
        let cells = preview.rows.get(row).filter(|cells| cells.len() == preview.columns.len()).ok_or(ProbeError::Rejected)?;
        if preview.columns.iter().any(|name| !names.insert(name)) {
            return Err(ProbeError::Rejected);
        }
        let key_index = preview.columns.iter().position(|name| name == key_column).ok_or(ProbeError::Rejected)?;
        let version_index = preview.columns.iter().position(|name| name == rowversion_column).ok_or(ProbeError::Rejected)?;
        let Cell::Blob { prefix, length: 8 } = &cells[version_index] else { return Err(ProbeError::Rejected) };
        let rowversion = prefix.as_slice().try_into().map_err(|_| ProbeError::Rejected)?;
        let key = preview_integer(&cells[key_index])?;
        let value = cells.get(column).ok_or(ProbeError::Rejected)?;
        Ok((Self { key, rowversion }, value))
    }
}

fn preview_integer(cell: &Cell) -> Result<i64, ProbeError> {
    let value = match cell {
        Cell::Integer(value) => return Ok(*value),
        Cell::Text { value, complete: true } => value,
        _ => return Err(ProbeError::Rejected),
    };
    let parsed = value.parse::<i64>().map_err(|_| ProbeError::Rejected)?;
    if parsed.to_string() == *value { Ok(parsed) } else { Err(ProbeError::Rejected) }
}

fn complete_preview_text(cell: &Cell) -> Result<Option<&str>, ProbeError> {
    match cell {
        Cell::Text { value, complete: true } => Ok(Some(value)),
        Cell::Null => Ok(None),
        _ => Err(ProbeError::Rejected),
    }
}

#[derive(Clone)]
enum EditValues {
    Integer { before: i64, after: i64 },
    Text { before: Option<String>, after: Option<String> },
    Decimal { before: Option<String>, after: Option<String> },
}

/// One bounded edit and its displayed preimage.
#[derive(Clone)]
pub(crate) struct RowEditDraft {
    relation: RemoteRelation,
    key_column: String,
    column: String,
    rowversion_column: String,
    witness: RowWitness,
    values: EditValues,
}

impl RowEditDraft {
    /// Returns the observed and replacement values for an integer edit.
    pub(crate) fn integer_values(&self) -> Option<(i64, i64)> {
        match self.values {
            EditValues::Integer { before, after } => Some((before, after)),
            _ => None,
        }
    }

    /// Returns the observed and replacement values for a text edit, including SQL NULL.
    pub(crate) fn text_values(&self) -> Option<(Option<&str>, Option<&str>)> {
        match &self.values {
            EditValues::Text { before, after } => Some((before.as_deref(), after.as_deref())),
            _ => None,
        }
    }

    /// Returns the observed and replacement values at the column's declared scale.
    pub(crate) fn decimal_values(&self) -> Option<(Option<&str>, Option<&str>)> {
        match &self.values {
            EditValues::Decimal { before, after } => Some((before.as_deref(), after.as_deref())),
            _ => None,
        }
    }

    fn valid(&self) -> bool {
        [&self.key_column, &self.column, &self.rowversion_column].into_iter().all(|name| valid_sql_server_identifier(name))
            && self.key_column != self.column
            && self.rowversion_column != self.column
            && self.key_column != self.rowversion_column
    }
}

fn quote_identifier(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

#[derive(Serialize)]
struct NullableValuePayload<'a> {
    before: Option<&'a str>,
    after: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum EditValuePayload<'a> {
    Integer { before: String, after: String },
    Text { text_values: NullableValuePayload<'a> },
    Decimal { decimal_values: NullableValuePayload<'a> },
}

#[derive(Serialize)]
struct EditChangePayload<'a> {
    column: &'a str,
    #[serde(flatten)]
    values: EditValuePayload<'a>,
}

impl<'a> From<&'a RowEditDraft> for EditChangePayload<'a> {
    fn from(draft: &'a RowEditDraft) -> Self {
        let values = match &draft.values {
            EditValues::Integer { before, after } => EditValuePayload::Integer { before: before.to_string(), after: after.to_string() },
            EditValues::Text { before, after } => {
                EditValuePayload::Text { text_values: NullableValuePayload { before: before.as_deref(), after: after.as_deref() } }
            }
            EditValues::Decimal { before, after } => {
                EditValuePayload::Decimal { decimal_values: NullableValuePayload { before: before.as_deref(), after: after.as_deref() } }
            }
        };
        Self { column: &draft.column, values }
    }
}

#[derive(Serialize)]
#[serde(untagged)]
enum EditChangesPayload<'a> {
    Single(EditChangePayload<'a>),
    Batch { changes: Vec<EditChangePayload<'a>> },
}

#[derive(Serialize)]
pub(super) struct RowEditPayload<'a> {
    environment: WriteEnvironment,
    key_column: &'a str,
    rowversion_column: &'a str,
    key: String,
    #[serde(flatten)]
    changes: EditChangesPayload<'a>,
    rowversion: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    digest: Option<&'a str>,
    #[serde(skip)]
    relation: &'a RemoteRelation,
}

impl<'a> RowEditPayload<'a> {
    fn new(environment: WriteEnvironment, drafts: &'a [RowEditDraft], digest: Option<&'a str>) -> Result<Self, ProbeError> {
        let first = validate_edit_batch(drafts)?;
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let rowversion = first.witness.rowversion.into_iter().flat_map(|byte| [HEX[(byte >> 4) as usize] as char, HEX[(byte & 15) as usize] as char]).collect();
        let changes = if drafts.len() == 1 {
            EditChangesPayload::Single(first.into())
        } else {
            EditChangesPayload::Batch { changes: drafts.iter().map(EditChangePayload::from).collect() }
        };
        Ok(Self {
            environment,
            key_column: &first.key_column,
            rowversion_column: &first.rowversion_column,
            key: first.witness.key.to_string(),
            changes,
            rowversion,
            digest,
            relation: &first.relation,
        })
    }

    fn valid_for(&self, operation: &str, relation: &RemoteRelation) -> bool {
        self.relation == relation && if operation == EDIT_APPLY { self.digest.is_some_and(valid_edit_digest) } else { self.digest.is_none() }
    }
}

fn validate_edit_batch(drafts: &[RowEditDraft]) -> Result<&RowEditDraft, ProbeError> {
    let first = drafts.first().filter(|_| drafts.len() <= MAX_ROW_EDIT_CELLS).ok_or(ProbeError::Rejected)?;
    for (index, draft) in drafts.iter().enumerate() {
        if !draft.valid()
            || draft.relation != first.relation
            || draft.key_column != first.key_column
            || draft.rowversion_column != first.rowversion_column
            || draft.witness != first.witness
        {
            return Err(ProbeError::Rejected);
        }
        if drafts.len() > 1
            && ([&first.key_column, &first.rowversion_column].into_iter().any(|name| edit_names_equal(name, &draft.column))
                || drafts[..index].iter().any(|item| edit_names_equal(&item.column, &draft.column)))
        {
            return Err(ProbeError::Rejected);
        }
    }
    Ok(first)
}

fn edit_names_equal(left: &str, right: &str) -> bool {
    if left.is_ascii() && right.is_ascii() {
        return left.eq_ignore_ascii_case(right);
    }
    // The companion compares identifiers with Unicode simple case folding.
    regex::Regex::new(&format!(r"(?i)\A{}\z", regex::escape(left))).is_ok_and(|pattern| pattern.is_match(right))
}

fn edit_placeholder_sql(drafts: &[RowEditDraft], first: &RowEditDraft) -> String {
    let schema = quote_identifier(&first.relation.schema);
    let table = quote_identifier(&first.relation.name);
    let key = quote_identifier(&first.key_column);
    let version = quote_identifier(&first.rowversion_column);
    let mut assignments = Vec::with_capacity(drafts.len());
    let mut outputs = Vec::with_capacity(drafts.len());
    for (index, draft) in drafts.iter().enumerate() {
        let value = quote_identifier(&draft.column);
        assignments.push(if drafts.len() == 1 { format!("{value}=@value") } else { format!("{value}=@value{index}") });
        outputs.push(match &draft.values {
            EditValues::Integer { .. } => format!("INSERTED.{value}"),
            EditValues::Text { .. } => format!("CONVERT(varbinary(8000),INSERTED.{value})"),
            EditValues::Decimal { .. } => format!("CONVERT(varchar(82),INSERTED.{value})"),
        });
    }
    let assignments = assignments.join(",");
    let outputs = outputs.join(",");
    format!("UPDATE {schema}.{table} SET {assignments} OUTPUT INSERTED.{key},{outputs},INSERTED.{version} WHERE {key}=@key AND {version}=@rowversion")
}

fn valid_edit_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

/// A verified SQL statement and the immutable inputs covered by its review digest.
pub(crate) struct ReviewedRowEdit {
    endpoint: Endpoint,
    ca: Option<String>,
    environment: WriteEnvironment,
    relation: RemoteRelation,
    drafts: Vec<RowEditDraft>,
    statement: String,
    digest: String,
    started: AtomicBool,
}

impl ReviewedRowEdit {
    /// Returns the exact generated statement with named placeholders for display.
    pub(crate) fn statement(&self) -> &str {
        &self.statement
    }

    /// Returns the number of cells covered by this review.
    pub(crate) fn count(&self) -> usize {
        self.drafts.len()
    }
}

/// A companion-confirmed rejection that made no database change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RowEditIssue {
    InvalidRequest,
    Stale,
    Unsupported,
    RequiresReviewPrivileges,
    Rejected,
    Cancelled,
}

/// A failed read-only review.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum RowEditError {
    Driver(ProbeError),
    Rejected(RowEditIssue),
}

/// A failed apply with an explicit statement about whether a commit is possible.
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum RowEditApplyError {
    NotStarted(ProbeError),
    Rejected(RowEditIssue),
    OutcomeUnknown,
}

/// Reviews all selected changes against the same row and rowversion.
pub(crate) fn review_row_edits(
    endpoint: Endpoint,
    password: &str,
    ca: Option<&str>,
    environment: WriteEnvironment,
    relation: &RemoteRelation,
    drafts: Vec<RowEditDraft>,
    cancellation: &QueryCancellation,
) -> Result<ReviewedRowEdit, RowEditError> {
    let mut request = Request::new(EDIT_REVIEW, &endpoint, password, ca, Some(relation));
    request.native_sqlserver_edit = Some(RowEditPayload::new(environment, &drafts, None).map_err(RowEditError::Driver)?);
    let expected_statement = edit_placeholder_sql(&drafts, &drafts[0]);
    let response_bytes = if drafts.len() == 1 { EDIT_RESPONSE_BYTES } else { EDIT_BATCH_REVIEW_BYTES };
    let reply: EditReply<ReviewReceipt> = run(request, cancellation, response_bytes).map_err(RowEditError::Driver)?;
    let checked = match reply {
        EditReply::Success { native_sqlserver_edit }
            if valid_edit_digest(&native_sqlserver_edit.digest) && native_sqlserver_edit.statement == expected_statement =>
        {
            native_sqlserver_edit
        }
        EditReply::Failure(failure) => match failure.into_outcome() {
            Err(RowEditApplyError::Rejected(issue)) => return Err(RowEditError::Rejected(issue)),
            _ => return Err(RowEditError::Driver(ProbeError::InvalidResponse)),
        },
        _ => return Err(RowEditError::Driver(ProbeError::InvalidResponse)),
    };
    Ok(ReviewedRowEdit {
        endpoint,
        ca: ca.map(str::to_owned),
        environment,
        relation: relation.clone(),
        drafts,
        statement: checked.statement,
        digest: checked.digest,
        started: AtomicBool::new(false),
    })
}

/// Submits the exact reviewed edit once and preserves ambiguity after submission.
pub(crate) fn apply_row_edit(
    endpoint: &Endpoint,
    password: &str,
    ca: Option<&str>,
    environment: WriteEnvironment,
    review: &ReviewedRowEdit,
    cancellation: &QueryCancellation,
) -> Result<(), RowEditApplyError> {
    use RowEditApplyError::{NotStarted, OutcomeUnknown, Rejected};

    if cancellation.is_cancelled() {
        return Err(NotStarted(ProbeError::Cancelled));
    }
    if endpoint != &review.endpoint || ca != review.ca.as_deref() || environment != review.environment {
        return Err(NotStarted(ProbeError::Rejected));
    }
    let mut request = Request::new(EDIT_APPLY, endpoint, password, ca, Some(&review.relation));
    request.source.read_only = false;
    request.native_sqlserver_edit = Some(RowEditPayload::new(environment, &review.drafts, Some(&review.digest)).map_err(NotStarted)?);
    request.validate_wire().map_err(NotStarted)?;
    let path = driver_path().map_err(NotStarted)?;
    if review.started.swap(true, Ordering::Relaxed) {
        return Err(NotStarted(ProbeError::Rejected));
    }
    let outcome = run_with_driver_tracked(&path, request, cancellation, EDIT_TIMEOUT, EDIT_RESPONSE_BYTES)
        .map_err(|error| error.not_started().map_or(OutcomeUnknown, NotStarted))
        .and_then(|bytes| parse_apply_receipt(&bytes));
    if matches!(outcome, Err(NotStarted(_) | Rejected(_))) {
        review.started.store(false, Ordering::Relaxed);
    }
    outcome
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum EditReply<T> {
    Success { native_sqlserver_edit: T },
    Failure(EditFailure),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewReceipt {
    digest: String,
    statement: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApplyReceipt {
    applied: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditFailure {
    native_sqlserver_edit_issue: EditCode,
    #[serde(default)]
    change_outcome_unknown: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditCode {
    code: String,
}

impl EditFailure {
    fn into_outcome(self) -> Result<(), RowEditApplyError> {
        use RowEditApplyError::{OutcomeUnknown, Rejected};

        let issue = match (self.native_sqlserver_edit_issue.code.as_str(), self.change_outcome_unknown) {
            ("invalid_request", false) => RowEditIssue::InvalidRequest,
            ("stale", false) => RowEditIssue::Stale,
            ("unsupported", false) => RowEditIssue::Unsupported,
            ("requires_review_privileges", false) => RowEditIssue::RequiresReviewPrivileges,
            ("rejected", false) => RowEditIssue::Rejected,
            ("cancelled", false) => RowEditIssue::Cancelled,
            _ => return Err(OutcomeUnknown),
        };
        Err(Rejected(issue))
    }
}

fn parse_apply_receipt(bytes: &[u8]) -> Result<(), RowEditApplyError> {
    if bytes.len() as u64 > EDIT_RESPONSE_BYTES {
        return Err(RowEditApplyError::OutcomeUnknown);
    }
    match serde_json::from_slice::<EditReply<ApplyReceipt>>(bytes) {
        Ok(EditReply::Success { native_sqlserver_edit: ApplyReceipt { applied: true } }) => Ok(()),
        Ok(EditReply::Failure(failure)) => failure.into_outcome(),
        _ => Err(RowEditApplyError::OutcomeUnknown),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn endpoint() -> Endpoint {
        Endpoint::parse_for(Engine::SqlServer, "reader@localhost:1433 fixture").unwrap()
    }

    #[test]
    fn native_sql_server_serializes_only_approved_read_shapes() {
        let endpoint = endpoint();
        for operation in ["verify-profile", "connection-diagnostics", "objects", "native-schema-names", "sql-catalog"] {
            let request = Request::new(operation, &endpoint, "fixture:password", Some("fixture CA"), None);
            let mut written = Vec::new();
            send_request(&mut written, &request).unwrap();
            let wire: serde_json::Value = serde_json::from_slice(&written).unwrap();
            assert_eq!(wire["operation"], operation);
            assert_eq!(wire["source"]["engine"], "sqlserver");
            assert_eq!(wire["source"]["read_only"], true);
            assert_eq!(wire["source"]["port"], 1433);
            assert_eq!(wire["source"]["ca_certificate_pem"], "fixture CA");
            assert!(wire.get("sql").is_none());
        }

        let table = RemoteRelation { schema: "sales".into(), name: "Items]21".into(), kind: "table".into() };
        let browse = BrowseRequest {
            filters: vec![BrowseFilter { column: "label".into(), value: "O'Brien_%".into() }],
            sorts: vec![BrowseSort { column: "label".into(), descending: true }],
            page: 2,
            search: Some("B%'_".into()),
            ..BrowseRequest::default()
        };
        let mut request = Request::new("open-object", &endpoint, "fixture:password", None, Some(&table));
        request.browse = Some(&browse);
        let mut written = Vec::new();
        send_request(&mut written, &request).unwrap();
        let wire: serde_json::Value = serde_json::from_slice(&written).unwrap();
        assert_eq!(wire["object"]["name"], "Items]21");
        assert_eq!(wire["browse"]["filters"][0]["value"], "O'Brien_%");
        assert_eq!(wire["browse"]["sorts"][0]["descending"], true);
        assert_eq!(wire["browse"]["page"], 2);
        assert_eq!(wire["browse"]["search"], "B%'_");

        let mut written = Vec::new();
        send_request(&mut written, &Request::new("relation-structure", &endpoint, "fixture:password", None, Some(&table))).unwrap();
        let wire: serde_json::Value = serde_json::from_slice(&written).unwrap();
        assert_eq!(wire["operation"], "relation-structure");
        assert_eq!(wire["source"]["read_only"], true);
        assert_eq!(wire["object"], serde_json::to_value(&table).unwrap());
        assert!(wire.get("sql").is_none() && wire.get("browse").is_none());

        let browse = BrowseRequest { page: 0, ..browse };
        let mut export = Request::new("native-export-csv", &endpoint, "fixture:password", None, Some(&table));
        export.browse = Some(&browse);
        let mut written = Vec::new();
        send_request(&mut written, &export).unwrap();
        let wire: serde_json::Value = serde_json::from_slice(&written).unwrap();
        assert_eq!(wire["browse"]["page"], 0);
        assert_eq!(wire["browse"]["filters"][0]["value"], "O'Brien_%");
        assert_eq!(wire["browse"]["search"], "B%'_");
        assert!(wire.get("sql").is_none());

        let mut export = build_export_query(&endpoint);
        let mut written = Vec::new();
        send_request(&mut written, &export).unwrap();
        let wire: serde_json::Value = serde_json::from_slice(&written).unwrap();
        assert_eq!(wire["sql"], "SELECT [label] FROM [sales].[Items]]21]");
        assert!(wire.get("object").is_none());
        export.object = Some(&table);
        assert_eq!(send_request(Vec::new(), &export), Err(ProbeError::Rejected));
    }

    #[test]
    fn invalid_sql_server_requests_send_no_bytes_and_stop_before_companion_launch() {
        let endpoint = endpoint();
        let build = |operation| Request::new(operation, &endpoint, "fixture-only", None, None);
        let blocked = |request| {
            let mut written = Vec::new();
            assert_eq!(send_request(&mut written, &request), Err(ProbeError::Rejected));
            assert!(written.is_empty());
            let result = run_with_driver_tracked(Path::new(""), request, &QueryCancellation::default(), PROBE_TIMEOUT, PROBE_RESPONSE_BYTES);
            assert_eq!(result, Err(DriverRunError::BeforeRequest(ProbeError::Rejected)));
        };
        for operation in [
            "query",
            "explain",
            "native-query-script",
            "plan",
            "apply",
            "native-postgres-backup",
            "native-export-csv",
            "native-export-jsonl",
            "native-schema-snapshot",
            "open-object",
            "relation-structure",
        ] {
            blocked(build(operation));
        }
        for mutate in [
            |request: &mut Request<'_>| request.source.read_only = false,
            |request: &mut Request<'_>| request.source.ssh_bastion = Some("fixture"),
            |request: &mut Request<'_>| request.source.client_identity_required = true,
            |request: &mut Request<'_>| request.source.user = "domain\\reader",
            |request: &mut Request<'_>| request.source.password = "",
            |request: &mut Request<'_>| request.sql = Some("SELECT 1"),
            |request: &mut Request<'_>| request.write_environment = Some(WriteEnvironment::Development),
        ] as [fn(&mut Request<'_>); 7]
        {
            let mut request = build("verify-profile");
            mutate(&mut request);
            blocked(request);
        }
        // A schema snapshot names exactly one valid schema, and only a snapshot names one.
        let mut snapshot = build("native-schema-snapshot");
        snapshot.schema_name = Some("msrc");
        assert_eq!(snapshot.validate_wire(), Ok(()));
        snapshot.schema_name = Some("");
        blocked(snapshot);
        let mut request = build("objects");
        request.schema_name = Some("msrc");
        blocked(request);
        for operation in ["native-migration-review", "native-migration-apply"] {
            blocked(build(operation));
        }
        let table = RemoteRelation { schema: "sales".into(), name: "items".into(), kind: "table".into() };
        let browse = BrowseRequest { page: 1_000_001, ..BrowseRequest::default() };
        let mut request = Request::new("open-object", &endpoint, "fixture-only", None, Some(&table));
        request.browse = Some(&browse);
        blocked(request);
        let mut request = Request::new("relation-structure", &endpoint, "fixture-only", None, Some(&table));
        request.browse = Some(&browse);
        blocked(request);
    }

    #[test]
    fn sql_server_relationship_request_is_exactly_one_read_only_table() {
        let endpoint = endpoint();
        let table = RemoteRelation { schema: "sales".into(), name: "items".into(), kind: "table".into() };
        let mut request = Request::new("object-relationships", &endpoint, "fixture-only", None, Some(&table));
        let mut written = Vec::new();
        send_request(&mut written, &request).unwrap();
        let wire: Value = serde_json::from_slice(&written).unwrap();
        assert_eq!(wire.as_object().unwrap().len(), 3);
        assert_eq!(wire["operation"], "object-relationships");
        assert_eq!(wire["object"], serde_json::to_value(&table).unwrap());
        assert_eq!(wire["source"]["read_only"], true);

        let browse = BrowseRequest::default();
        request.browse = Some(&browse);
        assert_eq!(send_request(Vec::new(), &request), Err(ProbeError::Rejected));
        let view = RemoteRelation { kind: "view".into(), ..table.clone() };
        assert_eq!(send_request(Vec::new(), &Request::new("object-relationships", &endpoint, "fixture-only", None, Some(&view))), Err(ProbeError::Rejected),);
    }

    #[test]
    fn sql_server_typed_parameters_are_scoped_to_query_text() {
        let endpoint = endpoint();
        let query = "SELECT [label] FROM [sales].[Items]]21] WHERE [id] >= {{key}} AND [label] <> {{label}}";
        let values = BTreeMap::from([("key".into(), SqlParameter::Integer(i64::MIN)), ("label".into(), SqlParameter::Text("O'Brien".into()))]);
        let table = RemoteRelation { schema: "sales".into(), name: "items".into(), kind: "table".into() };
        let oversized = "x".repeat(4097);
        let total = "x".repeat(4096);
        let names: Vec<_> = (0..13).map(|index| format!("value{index}")).collect();
        let mut request = Request::new("query", &endpoint, "fixture-only", None, None);
        request.sql = Some(query);
        request.parameters = Some(wire_parameters(&values).unwrap());
        for operation in ["query", "explain"] {
            request.operation = operation;
            let mut written = Vec::new();
            send_request(&mut written, &request).unwrap();
            let wire: Value = serde_json::from_slice(&written).unwrap();
            assert_eq!(wire["operation"], operation);
            assert_eq!(wire["sql"], query);
            assert_eq!(wire["source"]["read_only"], true);
            assert_eq!(wire["parameters"], json!({"key":{"kind":"integer","text":"-9223372036854775808"},"label":{"kind":"text","text":"O'Brien"}}));
            assert!(wire.get("sql_cursor").is_none() && wire.get("sql_span").is_none());
        }

        request.sql = None;
        for operation in ["verify-profile", "sql-catalog", "open-object", "explain", "native-query-script"] {
            request.operation = operation;
            assert_eq!(send_request(Vec::new(), &request), Err(ProbeError::Rejected));
        }
        request.operation = "native-export-jsonl";
        request.object = Some(&table);
        assert_eq!(send_request(Vec::new(), &request), Err(ProbeError::Rejected));

        request.operation = "query";
        request.sql = Some(query);
        request.object = None;
        for parameters in [
            BTreeMap::new(),
            BTreeMap::from([("bad-name", Parameter::Null)]),
            BTreeMap::from([("label", Parameter::Text("a\0b"))]),
            BTreeMap::from([("label", Parameter::Text(&oversized))]),
            names.iter().map(|name| (name.as_str(), Parameter::Text(&total))).collect(),
        ] {
            request.parameters = Some(parameters);
            assert_eq!(send_request(Vec::new(), &request), Err(ProbeError::Rejected));
        }
    }

    fn build_export_query(endpoint: &Endpoint) -> Request<'_> {
        let mut request = Request::new("native-export-jsonl", endpoint, "fixture:password", None, None);
        request.sql = Some("SELECT [label] FROM [sales].[Items]]21]");
        request
    }

    fn edit_structure() -> RelationStructure {
        serde_json::from_value(json!({
            "relation": {"schema":"sales", "name":"Items]21", "kind":"table"},
            "columns": [
                {"name":"rv", "data_type":"timestamp", "nullable":false, "primary_key":0, "identity":false, "generated":false},
                {"name":"id", "data_type":"int", "nullable":false, "primary_key":1, "identity":true, "generated":false},
                {"name":"qty] --", "data_type":"smallint", "nullable":true, "primary_key":0, "identity":false, "generated":false},
                {"name":"label", "data_type":"nvarchar(30)", "nullable":false, "primary_key":0, "identity":false, "generated":false}
            ],
            "constraints":[], "indexes":[], "columns_truncated":false, "constraints_truncated":false, "indexes_truncated":false
        }))
        .unwrap()
    }

    fn edit_preview() -> Preview {
        let grid: Grid = serde_json::from_value(json!({
            "columns": ["id", "qty] --", "rv", "label"],
            "rows": [[{"kind":"text", "text":"-42"}, {"kind":"text", "text":"10"}, {"kind":"blob", "text":"0001020380feff0a"}, {"kind":"text", "text":"101"}]],
            "more_rows": false, "hidden_columns": 0
        }))
        .unwrap();
        grid.into_preview(PAGE_ROWS, false).unwrap()
    }

    #[test]
    fn sql_server_row_edit_requires_exact_catalog_and_binary_witness() {
        let mut structure = edit_structure();
        let target = RowEditTarget::from_structure(&structure).unwrap();
        let mut preview = edit_preview();
        assert!(target.can_edit_cell(&preview, 0, 1));
        assert!(!target.can_edit_cell(&preview, 0, 0));
        assert!(!target.can_edit_cell(&preview, 0, 2));
        assert_eq!(target.cell_kind(&preview, 0, 3), Some(RowEditCellKind::Text { nullable: false }));
        assert!(target.draft(&preview, 0, 1, 10).is_err());
        assert!(target.draft(&preview, 0, 1, i64::from(i16::MAX) + 1).is_err());
        assert_eq!(target.draft(&preview, 0, 1, -32).unwrap().witness.rowversion, [0, 1, 2, 3, 128, 254, 255, 10]);
        for cell in [
            Cell::Text { value: "0001020380feff0a".into(), complete: true },
            Cell::Blob { prefix: vec![0; 8], length: 9 },
            Cell::Blob { prefix: vec![0; 7], length: 8 },
            Cell::Null,
        ] {
            preview.rows[0][2] = cell;
            assert!(!target.can_edit_cell(&preview, 0, 1));
        }
        preview = edit_preview();
        preview.rows[0][0] = Cell::Text { value: "-042".into(), complete: true };
        assert!(!target.can_edit_cell(&preview, 0, 1));
        preview = edit_preview();
        preview.columns[3] = "rv".into();
        assert!(!target.can_edit_cell(&preview, 0, 1));

        structure.columns_truncated = true;
        assert!(RowEditTarget::from_structure(&structure).is_err());
        structure.columns_truncated = false;
        structure.columns[2].primary_key = 2;
        assert!(RowEditTarget::from_structure(&structure).is_err());
        structure.columns[2].primary_key = 0;
        structure.columns[0].data_type = "binary(8)".into();
        assert!(RowEditTarget::from_structure(&structure).is_err());
    }

    #[test]
    fn sql_server_row_edit_requires_complete_bounded_nvarchar_values() {
        let mut structure = edit_structure();
        let mut preview = edit_preview();
        structure.columns[3].data_type = "nvarchar(3)".into();
        let target = RowEditTarget::from_structure(&structure).unwrap();
        assert_eq!(target.cell_kind(&preview, 0, 1), Some(RowEditCellKind::Integer));
        assert_eq!(target.draft_text(&preview, 0, 3, Some("😀 ")).unwrap().text_values(), Some((Some("101"), Some("😀 "))));
        assert!(target.draft_text(&preview, 0, 3, Some("😀  ")).is_err());
        assert!(target.draft_text(&preview, 0, 3, Some("1\0")).is_err());
        assert!(target.draft_text(&preview, 0, 3, None).is_err());
        assert!(target.draft_text(&preview, 0, 3, Some("101")).is_err());
        assert!(target.draft_text(&preview, 0, 1, Some("abc")).is_err());
        assert!(target.draft(&preview, 0, 3, 23).is_err());
        preview.rows[0][3] = Cell::Text { value: "10…".into(), complete: false };
        assert_eq!(target.cell_kind(&preview, 0, 3), None);
        preview.rows[0][3] = Cell::Null;
        assert_eq!(target.cell_kind(&preview, 0, 3), None);

        structure.columns[3].nullable = true;
        structure.columns[3].data_type = "nvarchar(4000)".into();
        let target = RowEditTarget::from_structure(&structure).unwrap();
        assert_eq!(target.cell_kind(&preview, 0, 3), Some(RowEditCellKind::Text { nullable: true }));
        assert!(target.draft_text(&preview, 0, 3, None).is_err());
        assert_eq!(target.draft_text(&preview, 0, 3, Some("")).unwrap().text_values(), Some((None, Some(""))));
        assert!(target.draft_text(&preview, 0, 3, Some(&"😀".repeat(1024))).is_ok());
        assert!(target.draft_text(&preview, 0, 3, Some(&"😀".repeat(1025))).is_err());
        for unsupported in
            ["nvarchar(max)", "nvarchar(4001)", "nvarchar(0)", "nvarchar(03)", "nvarchar(+3)", "nvarchar( 3)", "[sales].[nvarchar(3)]", "varchar(3)", "sysname"]
        {
            structure.columns[3].data_type = unsupported.into();
            assert_eq!(RowEditTarget::from_structure(&structure).unwrap().cell_kind(&preview, 0, 3), None, "{unsupported}");
        }
    }

    #[test]
    fn sql_server_row_edit_wires_exact_nullable_nvarchar_values() {
        let endpoint = endpoint();
        let mut structure = edit_structure();
        structure.columns[3].nullable = true;
        let target = RowEditTarget::from_structure(&structure).unwrap();
        let mut preview = edit_preview();
        let digest = "a".repeat(64);
        for (before_cell, after, expected) in [
            (Cell::Text { value: "😀  ".into(), complete: true }, None, json!({"before":"😀  ", "after":null})),
            (Cell::Null, Some(""), json!({"before":null, "after":""})),
            (Cell::Text { value: "".into(), complete: true }, Some("e\u{301}  "), json!({"before":"", "after":"e\u{301}  "})),
        ] {
            preview.rows[0][3] = before_cell;
            let draft = target.draft_text(&preview, 0, 3, after).unwrap();
            assert_eq!(draft.integer_values(), None);
            assert_eq!(
                edit_placeholder_sql(std::slice::from_ref(&draft), &draft),
                "UPDATE [sales].[Items]]21] SET [label]=@value OUTPUT INSERTED.[id],CONVERT(varbinary(8000),INSERTED.[label]),INSERTED.[rv] WHERE [id]=@key AND [rv]=@rowversion"
            );
            for operation in [EDIT_REVIEW, EDIT_APPLY] {
                let mut request = Request::new(operation, &endpoint, "fixture:password", Some("fixture CA"), Some(&structure.relation));
                request.source.read_only = operation == EDIT_REVIEW;
                request.native_sqlserver_edit = Some(
                    RowEditPayload::new(WriteEnvironment::Staging, std::slice::from_ref(&draft), (operation == EDIT_APPLY).then_some(digest.as_str())).unwrap(),
                );
                let mut bytes = Vec::new();
                send_request(&mut bytes, &request).unwrap();
                let wire: Value = serde_json::from_slice(&bytes).unwrap();
                let mut payload = json!({"environment":"staging", "key_column":"id", "column":"label", "rowversion_column":"rv",
                    "key":"-42", "text_values":expected, "rowversion":"0001020380feff0a"});
                if operation == EDIT_APPLY {
                    payload["digest"] = json!(digest);
                }
                assert_eq!(wire["native_sqlserver_edit"], payload);
            }
        }
    }

    #[test]
    fn sql_server_row_edit_requires_complete_exact_decimal_values() {
        let mut structure = edit_structure();
        let mut preview = edit_preview();
        structure.columns[3].data_type = "numeric(5,2)".into();
        preview.rows[0][3] = Cell::Text { value: "0.00".into(), complete: true };
        let target = RowEditTarget::from_structure(&structure).unwrap();
        assert_eq!(target.cell_kind(&preview, 0, 3), Some(RowEditCellKind::Decimal { nullable: false }));
        let edit = target.draft_decimal(&preview, 0, 3, Some("+0001.2")).unwrap();
        assert_eq!(edit.decimal_values(), Some((Some("0.00"), Some("1.20"))));
        assert!(target.draft_text(&preview, 0, 3, Some("1.20")).is_err());
        assert!(target.draft_decimal(&preview, 0, 3, None).is_err());
        for invalid in ["-000.0", "1000", "1.200", ".9", "1.", "1e2", "1,2", " 1", "1 ", "١", ""] {
            assert!(target.draft_decimal(&preview, 0, 3, Some(invalid)).is_err(), "{invalid:?}");
        }
        for cell in [
            Cell::Null,
            Cell::Integer(0),
            Cell::Text { value: "0.00".into(), complete: false },
            Cell::Text { value: "1.2".into(), complete: true },
            Cell::Text { value: "-0.00".into(), complete: true },
            Cell::Text { value: "01.20".into(), complete: true },
        ] {
            preview.rows[0][3] = cell;
            assert_eq!(target.cell_kind(&preview, 0, 3), None);
        }

        structure.columns[3].nullable = true;
        preview.rows[0][3] = Cell::Null;
        for unsupported in ["decimal(39,0)", "decimal(0,0)", "decimal(2,3)", "decimal(04,2)", "numeric(4,02)", "decimal(4, 2)", "[sales].[numeric]", "money"] {
            structure.columns[3].data_type = unsupported.into();
            assert_eq!(RowEditTarget::from_structure(&structure).unwrap().cell_kind(&preview, 0, 3), None, "{unsupported}");
        }

        structure.columns[3].data_type = "decimal(38,0)".into();
        let target = RowEditTarget::from_structure(&structure).unwrap();
        let maximum = "9".repeat(38);
        assert_eq!(target.draft_decimal(&preview, 0, 3, Some(&maximum)).unwrap().decimal_values(), Some((None, Some(maximum.as_str()))));
        assert!(target.draft_decimal(&preview, 0, 3, Some(&"9".repeat(39))).is_err());
        assert!(target.draft_decimal(&preview, 0, 3, Some("1.0")).is_err());

        structure.columns[3].data_type = "decimal(2,2)".into();
        let target = RowEditTarget::from_structure(&structure).unwrap();
        assert_eq!(target.draft_decimal(&preview, 0, 3, Some("-000.1")).unwrap().decimal_values(), Some((None, Some("-0.10"))));
        assert_eq!(target.draft_decimal(&preview, 0, 3, Some("-000.0")).unwrap().decimal_values(), Some((None, Some("0.00"))));
        assert!(target.draft_decimal(&preview, 0, 3, Some("1")).is_err());
    }

    #[test]
    fn sql_server_row_edit_wires_only_canonical_nullable_decimal_values() {
        let endpoint = endpoint();
        let mut structure = edit_structure();
        structure.columns[3].nullable = true;
        structure.columns[3].data_type = "decimal(8,2)".into();
        let target = RowEditTarget::from_structure(&structure).unwrap();
        let mut preview = edit_preview();
        let digest = "a".repeat(64);
        for (before_cell, after, expected) in [
            (Cell::Text { value: "-1.20".into(), complete: true }, None, json!({"before":"-1.20", "after":null})),
            (Cell::Null, Some("+00012.9"), json!({"before":null, "after":"12.90"})),
        ] {
            preview.rows[0][3] = before_cell;
            let draft = target.draft_decimal(&preview, 0, 3, after).unwrap();
            assert_eq!(draft.integer_values(), None);
            assert_eq!(draft.text_values(), None);
            assert_eq!(
                edit_placeholder_sql(std::slice::from_ref(&draft), &draft),
                "UPDATE [sales].[Items]]21] SET [label]=@value OUTPUT INSERTED.[id],CONVERT(varchar(82),INSERTED.[label]),INSERTED.[rv] WHERE [id]=@key AND [rv]=@rowversion"
            );
            for operation in [EDIT_REVIEW, EDIT_APPLY] {
                let mut request = Request::new(operation, &endpoint, "fixture:password", Some("fixture CA"), Some(&structure.relation));
                request.source.read_only = operation == EDIT_REVIEW;
                request.native_sqlserver_edit = Some(
                    RowEditPayload::new(WriteEnvironment::Staging, std::slice::from_ref(&draft), (operation == EDIT_APPLY).then_some(digest.as_str())).unwrap(),
                );
                let mut bytes = Vec::new();
                send_request(&mut bytes, &request).unwrap();
                let wire: Value = serde_json::from_slice(&bytes).unwrap();
                let mut payload = json!({"environment":"staging", "key_column":"id", "column":"label", "rowversion_column":"rv",
                    "key":"-42", "decimal_values":expected, "rowversion":"0001020380feff0a"});
                if operation == EDIT_APPLY {
                    payload["digest"] = json!(digest);
                }
                assert_eq!(wire["native_sqlserver_edit"], payload);
            }
        }
    }

    #[test]
    fn sql_server_row_edit_wires_only_the_exact_typed_request() {
        let endpoint = endpoint();
        let structure = edit_structure();
        let draft = RowEditTarget::from_structure(&structure).unwrap().draft(&edit_preview(), 0, 1, -32).unwrap();
        let other_relation = RemoteRelation { name: "items]21".into(), ..structure.relation.clone() };
        let digest = "a".repeat(64);
        assert_eq!(
            edit_placeholder_sql(std::slice::from_ref(&draft), &draft),
            "UPDATE [sales].[Items]]21] SET [qty]] --]=@value OUTPUT INSERTED.[id],INSERTED.[qty]] --],INSERTED.[rv] WHERE [id]=@key AND [rv]=@rowversion"
        );
        for operation in [EDIT_REVIEW, EDIT_APPLY] {
            let mut request = Request::new(operation, &endpoint, "fixture:password", Some("fixture CA"), Some(&structure.relation));
            request.source.read_only = operation == EDIT_REVIEW;
            request.native_sqlserver_edit = Some(
                RowEditPayload::new(WriteEnvironment::Staging, std::slice::from_ref(&draft), (operation == EDIT_APPLY).then_some(digest.as_str())).unwrap(),
            );
            let mut bytes = Vec::new();
            send_request(&mut bytes, &request).unwrap();
            let wire: Value = serde_json::from_slice(&bytes).unwrap();
            let mut expected = json!({"environment":"staging", "key_column":"id", "column":"qty] --", "rowversion_column":"rv",
                "key":"-42", "before":"10", "after":"-32", "rowversion":"0001020380feff0a"});
            if operation == EDIT_APPLY {
                expected["digest"] = json!(digest);
            }
            assert_eq!(wire["native_sqlserver_edit"], expected);
            assert_eq!(wire["source"]["read_only"], operation == EDIT_REVIEW);
            assert!(wire.get("sql").is_none());
            request.object = Some(&other_relation);
            let mut blocked = Vec::new();
            assert_eq!(send_request(&mut blocked, &request), Err(ProbeError::Rejected));
            assert!(blocked.is_empty());
            request.object = Some(&structure.relation);
            request.source.read_only = !request.source.read_only;
            assert_eq!(send_request(Vec::new(), &request), Err(ProbeError::Rejected));
            request.source.read_only = operation == EDIT_REVIEW;
            request.source.engine = "postgres";
            assert_eq!(send_request(Vec::new(), &request), Err(ProbeError::Rejected));
            request.source.engine = "sqlserver";
            request.operation = "open-object";
            assert_eq!(send_request(Vec::new(), &request), Err(ProbeError::Rejected));
        }
    }

    #[test]
    fn sql_server_row_edit_wires_one_ordered_mixed_batch_and_statement() {
        let endpoint = endpoint();
        let mut structure = edit_structure();
        let mut preview = edit_preview();
        let mut decimal = structure.columns[3].clone();
        decimal.name = "amount".into();
        decimal.data_type = "decimal(7,2)".into();
        decimal.nullable = true;
        structure.columns.push(decimal);
        preview.columns.push("amount".into());
        preview.rows[0].push(Cell::Null);
        let target = RowEditTarget::from_structure(&structure).unwrap();
        let drafts = [
            target.draft_text(&preview, 0, 3, Some("dé  ")).unwrap(),
            target.draft(&preview, 0, 1, 11).unwrap(),
            target.draft_decimal(&preview, 0, 4, Some("1.2")).unwrap(),
        ];
        let digest = "a".repeat(64);
        assert_eq!(
            edit_placeholder_sql(&drafts, &drafts[0]),
            "UPDATE [sales].[Items]]21] SET [label]=@value0,[qty]] --]=@value1,[amount]=@value2 OUTPUT INSERTED.[id],CONVERT(varbinary(8000),INSERTED.[label]),INSERTED.[qty]] --],CONVERT(varchar(82),INSERTED.[amount]),INSERTED.[rv] WHERE [id]=@key AND [rv]=@rowversion"
        );
        for operation in [EDIT_REVIEW, EDIT_APPLY] {
            let mut request = Request::new(operation, &endpoint, "fixture:password", Some("fixture CA"), Some(&structure.relation));
            request.source.read_only = operation == EDIT_REVIEW;
            request.native_sqlserver_edit =
                Some(RowEditPayload::new(WriteEnvironment::Staging, &drafts, (operation == EDIT_APPLY).then_some(digest.as_str())).unwrap());
            let mut bytes = Vec::new();
            send_request(&mut bytes, &request).unwrap();
            let wire: Value = serde_json::from_slice(&bytes).unwrap();
            let mut expected = json!({
                "environment":"staging", "key_column":"id", "rowversion_column":"rv", "key":"-42", "rowversion":"0001020380feff0a",
                "changes":[
                    {"column":"label", "text_values":{"before":"101", "after":"dé  "}},
                    {"column":"qty] --", "before":"10", "after":"11"},
                    {"column":"amount", "decimal_values":{"before":null, "after":"1.20"}}
                ]
            });
            if operation == EDIT_APPLY {
                expected["digest"] = json!(digest);
            }
            assert_eq!(wire["native_sqlserver_edit"], expected);
            assert!(wire.get("sql").is_none());
        }
    }

    #[test]
    fn sql_server_row_edit_refuses_mismatched_batch_witnesses_and_duplicate_names() {
        let structure = edit_structure();
        let preview = edit_preview();
        let target = RowEditTarget::from_structure(&structure).unwrap();
        let quantity = target.draft(&preview, 0, 1, 11).unwrap();
        let label = target.draft_text(&preview, 0, 3, Some("new")).unwrap();
        let valid = |drafts: &[RowEditDraft]| RowEditPayload::new(WriteEnvironment::Staging, drafts, None).is_ok();
        assert!(valid(&[quantity.clone(), label.clone()]));
        assert!(!valid(&[]));
        assert!(!valid(&[quantity.clone(), quantity.clone()]));

        let distinct: Vec<_> = (0..=MAX_ROW_EDIT_CELLS).map(|index| RowEditDraft { column: format!("column{index}"), ..quantity.clone() }).collect();
        assert!(valid(&distinct[..MAX_ROW_EDIT_CELLS]));
        assert!(!valid(&distinct));
        for invalid in [
            RowEditDraft { column: "QTY] --".into(), ..label.clone() },
            RowEditDraft { column: "ID".into(), ..label.clone() },
            RowEditDraft { column: "RV".into(), ..label.clone() },
            RowEditDraft { key_column: "ID".into(), ..label.clone() },
            RowEditDraft { rowversion_column: "RV".into(), ..label.clone() },
            RowEditDraft { relation: RemoteRelation { name: "other".into(), ..label.relation.clone() }, ..label.clone() },
            RowEditDraft { witness: RowWitness { key: 7, ..label.witness }, ..label.clone() },
            RowEditDraft { witness: RowWitness { rowversion: [1; 8], ..label.witness }, ..label.clone() },
        ] {
            assert!(!valid(&[quantity.clone(), invalid]));
        }
        assert!(!valid(&[RowEditDraft { column: "Σ".into(), ..quantity }, RowEditDraft { column: "ς".into(), ..label }]));
    }

    #[test]
    fn sql_server_row_edit_requires_an_unambiguous_commit_receipt() {
        for (json, expected) in [
            (r#"{"native_sqlserver_edit":{"applied":true}}"#, Ok(())),
            (r#"{"native_sqlserver_edit_issue":{"code":"stale"}}"#, Err(RowEditApplyError::Rejected(RowEditIssue::Stale))),
            (r#"{"native_sqlserver_edit_issue":{"code":"cancelled"}}"#, Err(RowEditApplyError::Rejected(RowEditIssue::Cancelled))),
            (r#"{"change_outcome_unknown":true,"native_sqlserver_edit_issue":{"code":"commit_unconfirmed"}}"#, Err(RowEditApplyError::OutcomeUnknown)),
            (r#"{"native_sqlserver_edit":{"applied":false}}"#, Err(RowEditApplyError::OutcomeUnknown)),
            (r#"{"native_sqlserver_edit":{"applied":true},"native_sqlserver_edit_issue":{"code":"stale"}}"#, Err(RowEditApplyError::OutcomeUnknown)),
            (r#"{"native_sqlserver_edit":{"applied":true},"change_outcome_unknown":true}"#, Err(RowEditApplyError::OutcomeUnknown)),
            (r#"{"native_sqlserver_edit":{"applied":true,"unexpected":null}}"#, Err(RowEditApplyError::OutcomeUnknown)),
            (r#"{"native_sqlserver_edit_issue":{"code":"future"}}"#, Err(RowEditApplyError::OutcomeUnknown)),
            (r#"{}"#, Err(RowEditApplyError::OutcomeUnknown)),
        ] {
            assert_eq!(parse_apply_receipt(json.as_bytes()), expected, "{json}");
        }
    }
}
