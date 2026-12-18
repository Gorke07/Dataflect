//! `plan` and `apply` of staged row edits for PostgreSQL (`changes.go`, `change_table.go`): the review of each
//! update, insert and delete as a parameterized statement with a guard on the loaded row, and the change digest that
//! ties an apply to the reviewed plan.
//!
//! Only an unclassified write policy is handled here: a policy that classifies endpoints asks for checks that are
//! still in the Go build, so such an apply goes there before any server work.

use std::cell::Cell as Flag;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::browse::Object;
use crate::data::LayoutSource;
use crate::issue::Issue;
use crate::postgres::{self, Failure, Interrupts};
use crate::schema::{self, SchemaError};
use crate::source::Source;

/// The most edits a batch holds (`stagedChangeLimit`).
pub(crate) const MAX_CHANGES: usize = 50;
/// The longest edit value (`stagedValueLimit`).
const MAX_VALUE: usize = 1024;

/// A cell as the grid loaded it or as the user typed it (`value`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Cell {
    #[serde(default)]
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) text: String,
}

/// A staged edit (`change`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    #[serde(default)]
    pub(crate) kind: String,
    #[serde(default)]
    pub(crate) column: String,
    #[serde(default)]
    pub(crate) original: BTreeMap<String, Cell>,
    #[serde(default)]
    pub(crate) replacement: Cell,
    #[serde(default)]
    pub(crate) values: BTreeMap<String, Cell>,
}

/// A bound value of a planned statement, as Go holds it in `[]any` and encodes it in the plan and its digest.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Arg {
    Null,
    Text(String),
    Integer(i64),
    Unsigned(u64),
    /// A float64, which `encoding/json` writes in its own number format.
    Float(f64),
}

impl Arg {
    fn from_text(value: Option<String>) -> Self {
        value.map_or(Self::Null, Self::Text)
    }

    /// The value as go-sql-driver binds it.
    pub(crate) fn typed(&self) -> crate::parameters::Typed {
        use crate::parameters::Typed;
        match self {
            Self::Null => Typed::Null,
            Self::Text(text) => Typed::Text(text.clone()),
            Self::Integer(number) => Typed::Integer(*number),
            Self::Unsigned(number) => Typed::Unsigned(*number),
            Self::Float(number) => Typed::Real(*number),
        }
    }
}

impl Serialize for Arg {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Null => serializer.serialize_none(),
            Self::Text(text) => serializer.serialize_str(text),
            Self::Integer(number) => serializer.serialize_i64(*number),
            Self::Unsigned(number) => serializer.serialize_u64(*number),
            Self::Float(number) => {
                let text = crate::export::json_float(*number).map_err(|_| serde::ser::Error::custom("json: unsupported value"))?;
                serde_json::value::RawValue::from_string(text).map_err(serde::ser::Error::custom)?.serialize(serializer)
            }
        }
    }
}

/// A planned statement (`update`).
#[derive(Debug, Serialize)]
pub struct Update {
    pub(crate) sql: String,
    pub(crate) args: Vec<Arg>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) guard: Option<Guard>,
    /// The columns a native MySQL insert names.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) insert_columns: Vec<String>,
}

/// The check that the row is still as loaded (`rowGuard`).
#[derive(Debug, Serialize)]
pub(crate) struct Guard {
    pub(crate) sql: String,
    pub(crate) args: Vec<Arg>,
    pub(crate) original: BTreeMap<String, Cell>,
    /// Of a native MySQL edit: the FLOAT key columns, then every key column in key order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) float32_keys: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) key_columns: Vec<String>,
}

/// A column as `listColumns` reads it, encoded with Go's field names for the digest.
#[derive(Debug, Serialize)]
#[allow(non_snake_case)]
pub(crate) struct Column {
    pub(crate) Name: String,
    pub(crate) Type: String,
    pub(crate) Nullable: String,
    pub(crate) Default: NullString,
    pub(crate) Primary: i64,
    pub(crate) Generated: bool,
    pub(crate) Identity: bool,
    pub(crate) ComparisonType: String,
}

/// Go's `sql.NullString`.
#[derive(Debug, Serialize)]
#[allow(non_snake_case)]
pub(crate) struct NullString {
    pub(crate) String: String,
    pub(crate) Valid: bool,
}

/// A reviewed plan.
#[derive(Debug)]
pub struct Plan {
    pub updates: Vec<Update>,
    pub digest: String,
}

/// A failed plan or apply: its text, or a policy denial, and whether a commit was left unconfirmed.
#[derive(Debug)]
pub struct WriteError {
    pub error: SchemaError,
    pub denied: bool,
    pub outcome_unknown: bool,
}

impl WriteError {
    pub(crate) fn text(text: impl Into<String>) -> Self {
        Self { error: SchemaError::new(text), denied: false, outcome_unknown: false }
    }

    pub(crate) fn denied() -> Self {
        Self { denied: true, ..Self::text(crate::policy::DENIED) }
    }
}

impl From<Issue> for WriteError {
    fn from(issue: Issue) -> Self {
        Self { error: SchemaError::from(issue), denied: false, outcome_unknown: false }
    }
}

impl From<SchemaError> for WriteError {
    fn from(error: SchemaError) -> Self {
        Self { error, denied: false, outcome_unknown: false }
    }
}

impl Failure for WriteError {
    fn interrupted(&self) -> bool {
        self.error.interrupted()
    }
}

fn server(error: tokio_postgres::Error) -> WriteError {
    schema::server_error(error).into()
}

/// The checks before any server work (`validateWriteEnvironment`, and for an apply `enforceDatabaseWritePolicy`):
/// a failure is a policy denial.
fn preflight(source: &Source, environment: &str, apply: bool, digest: Option<&str>) -> Result<(), WriteError> {
    let digest = digest.unwrap_or_default();
    let valid_digest = digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    if !matches!(environment, "development" | "staging") || source.read_only || if apply { !valid_digest } else { !digest.is_empty() } {
        return Err(WriteError::denied());
    }
    if apply {
        policy_allows(source, environment)?;
    }
    Ok(())
}

/// `checkDatabaseWritePolicy` for an apply: whether the policy classifies endpoints, or a denial.
pub(crate) fn policy_allows(source: &Source, environment: &str) -> Result<bool, WriteError> {
    let policy = crate::policy::current().map_err(|_| WriteError::denied())?;
    let ssh = source.ssh_bastion.as_deref().unwrap_or_default();
    if !policy.allows(&source.engine, &source.host, source.port, &source.database, ssh, environment) {
        return Err(WriteError::denied());
    }
    Ok(policy.classified())
}

/// The columns the edits update, and whether any edit deletes a row.
pub(crate) fn edited(changes: &[Change]) -> (Vec<&str>, bool) {
    let updated = changes.iter().filter(|change| matches!(change.kind.as_str(), "" | "update")).map(|change| change.column.as_str()).collect();
    (updated, changes.iter().any(|change| change.kind == "delete"))
}

/// `protectClassifiedRowEdits` for PostgreSQL: under a classifying policy the table is locked as an import locks it,
/// must hold only supported types and no unsafe operators, a delete must not cascade into another table, and no
/// update may set a generated column or one a cascading foreign key references.
async fn protect_classified(client: &tokio_postgres::Client, object: &Object, changes: &[Change]) -> Result<(), WriteError> {
    let (_, fields) = crate::import::lock_target(client, object, true).await.map_err(|_| WriteError::denied())?;
    if !crate::import::classified_target_safe(client, object, &fields).await {
        return Err(WriteError::denied());
    }
    let (updated, deletes) = edited(changes);
    if deletes && crate::data::mutating_delete_cascades(client, object).await {
        return Err(WriteError::denied());
    }
    if updated.is_empty() {
        return Ok(());
    }
    if fields.iter().any(|field| field.Generated) {
        return Err(WriteError::denied());
    }
    let protected = crate::sql_write::protected_columns(client, object).await.ok_or_else(WriteError::denied)?;
    if updated.iter().any(|name| protected.iter().any(|field| field == name)) {
        return Err(WriteError::denied());
    }
    Ok(())
}

/// `plan` or `apply` as the request names it: a plan for a review, nothing for an applied batch.
pub async fn run(
    apply: bool,
    source: &Source,
    object: Option<&Object>,
    changes: Option<&[Change]>,
    environment: Option<&str>,
    digest: Option<&str>,
) -> Result<Option<Plan>, WriteError> {
    let (Some(object), Some(changes), Some(environment)) = (object, changes, environment) else {
        return Err(WriteError::text("Choose a table and stage between one and 50 edits."));
    };
    preflight(source, environment, apply, digest)?;
    if apply {
        self::apply(source, object, changes, environment, digest.unwrap_or_default()).await.map(|()| None)
    } else {
        plan(source, object, changes, environment).await.map(Some)
    }
}

/// SIGTERM ends a write as it ends the Go driver: through a bastion the driver listens for it, otherwise it dies.
fn interrupts(source: &Source) -> Interrupts {
    Interrupts { sigterm: source.ssh_bastion.as_deref().is_some_and(|ssh| !ssh.is_empty()), cancel: false }
}

/// `plan`: review the edits in a read-only transaction.
pub async fn plan(source: &Source, object: &Object, changes: &[Change], environment: &str) -> Result<Plan, WriteError> {
    postgres::settings(source)?;
    postgres::with_session_interrupts(source, postgres::DEFAULT_OPERATION_TIMEOUT, interrupts(source), async |session| {
        let client = &session.client;
        client.batch_execute("BEGIN READ ONLY").await.map_err(server)?;
        let result = plan_changes(client, source, object, changes, environment).await;
        // database/sql rolls back in a deferred call and ignores its result.
        let _ = client.batch_execute("ROLLBACK").await;
        result
    })
    .await
}

/// `apply`: plan again under a lock, check that the plan is the reviewed one, verify each row and write it.
pub async fn apply(source: &Source, object: &Object, changes: &[Change], environment: &str, digest: &str) -> Result<(), WriteError> {
    postgres::settings(source)?;
    let committing = Flag::new(false);
    let result = postgres::with_session_interrupts(source, postgres::DEFAULT_OPERATION_TIMEOUT, interrupts(source), async |session| {
        let client = &session.client;
        client.batch_execute("BEGIN").await.map_err(server)?;
        let result = apply_changes(client, source, object, changes, environment, digest, &committing).await;
        if result.is_err() && !committing.get() {
            let _ = client.batch_execute("ROLLBACK").await;
        }
        result
    })
    .await;
    // An interrupt or a failure while the commit was in flight leaves its outcome unknown
    // (`changeCommitError`).
    result.map_err(|mut error| {
        if committing.get() && !error.denied {
            error.outcome_unknown = true;
            error.error = SchemaError::new(format!("The database did not confirm commit: {}", error.error.text("")));
        }
        error
    })
}

async fn apply_changes(
    client: &tokio_postgres::Client,
    source: &Source,
    object: &Object,
    changes: &[Change],
    environment: &str,
    digest: &str,
    committing: &Flag<bool>,
) -> Result<(), WriteError> {
    if object.kind == "table" && !changes.is_empty() && changes.len() <= MAX_CHANGES {
        client.batch_execute(&format!("LOCK TABLE {} IN ROW EXCLUSIVE MODE", crate::data::qualified(object))).await.map_err(server)?;
    }
    let plan = plan_changes(client, source, object, changes, environment).await?;
    if digest != plan.digest {
        return Err(WriteError::text("The staged plan changed after review. Review it again before applying."));
    }
    let classified = policy_allows(source, environment)?;
    if classified {
        protect_classified(client, object, changes).await?;
    }
    for update in &plan.updates {
        if let Some(guard) = &update.guard {
            verify_guard(client, guard).await?;
        }
        if execute(client, &update.sql, &update.args).await? != 1 {
            return Err(conflict());
        }
    }
    // `enforceClassifiedDatabaseCommit`: the policy is read once more, and may not have started classifying.
    if policy_allows(source, environment)? && !classified {
        return Err(WriteError::denied());
    }
    committing.set(true);
    client.batch_execute("COMMIT").await.map_err(server)
}

pub(crate) fn conflict() -> WriteError {
    WriteError::text("A row changed since it was loaded. The transaction was rolled back.")
}

/// The PostgreSQL arguments as text, which every planned PostgreSQL value is.
fn params(args: &[Arg]) -> Vec<Option<&str>> {
    args.iter()
        .map(|arg| match arg {
            Arg::Text(text) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

/// Run a write statement and return the rows it changed.
async fn execute(client: &tokio_postgres::Client, sql: &str, args: &[Arg]) -> Result<u64, WriteError> {
    let statement = client.prepare(sql).await.map_err(server)?;
    let formats = vec![0; statement.columns().len()];
    let rows = client.query_raw_with_result_formats_nullable(&statement, &params(args), &formats).await.map_err(server)?;
    let mut rows = std::pin::pin!(rows);
    while let Some(row) = std::future::poll_fn(|context| futures_util::Stream::poll_next(rows.as_mut(), context)).await {
        row.map_err(server)?;
    }
    Ok(rows.rows_affected().unwrap_or_default())
}

/// `verifyMutationGuard`: the locked row must still show the loaded values, as the grid shows them.
async fn verify_guard(client: &tokio_postgres::Client, guard: &Guard) -> Result<(), WriteError> {
    let statement = client.prepare(&guard.sql).await.map_err(server)?;
    let types: Vec<u32> = statement.columns().iter().map(|column| column.type_().oid()).collect();
    let names: Vec<&str> = statement.columns().iter().map(tokio_postgres::Column::name).collect();
    let formats: Vec<i16> = types.iter().map(|&oid| crate::values::result_format(oid)).collect();
    let rows = client.query_raw_with_result_formats_nullable(&statement, &params(&guard.args), &formats).await.map_err(server)?;
    let mut rows = std::pin::pin!(rows);
    let mut next = async || std::future::poll_fn(|context| futures_util::Stream::poll_next(rows.as_mut(), context)).await.transpose().map_err(server);
    let first = next().await?;
    let Some(row) = first.filter(|_| names.len() == guard.original.len()) else { return Err(conflict()) };
    for (index, name) in names.iter().enumerate() {
        let raw = crate::data::raw(&row, index);
        let expected = guard.original.get(*name).cloned().unwrap_or_default();
        if !matches_cell(types[index], raw, &expected) {
            return Err(conflict());
        }
    }
    if next().await?.is_some() {
        return Err(conflict());
    }
    Ok(())
}

/// `matchesCanonicalCell`: text and the values database/sql hands over as bytes must be valid UTF-8, and the
/// cell must read as the loaded one.
fn matches_cell(oid: u32, raw: Option<&[u8]>, expected: &Cell) -> bool {
    let binary = crate::values::result_format(oid) == 1 && oid != 17;
    if let Some(raw) = raw
        && !binary
        && std::str::from_utf8(raw).is_err()
    {
        return false;
    }
    crate::values::cell(oid, raw).is_ok_and(|cell| cell.kind == expected.kind && cell.text == expected.text)
}

/// Bind parameters numbered as `dataBindings` numbers them.
#[derive(Default)]
struct Binds {
    args: Vec<Arg>,
}

impl Binds {
    fn add(&mut self, value: Option<String>) -> String {
        self.args.push(Arg::from_text(value));
        format!("${}", self.args.len())
    }
}

/// `mutationValue`.
pub(crate) fn mutation_value(cell: &Cell, null_allowed: bool) -> Result<Option<String>, WriteError> {
    match cell.kind.as_str() {
        "null" => {
            if !null_allowed {
                return Err(WriteError::text("A primary key value is missing or NULL."));
            }
            if !cell.text.is_empty() {
                return Err(WriteError::text("A NULL value cannot contain text."));
            }
            Ok(None)
        }
        "text" => {
            if cell.text.len() > MAX_VALUE {
                return Err(WriteError::text("The edit value is over 1,024 bytes."));
            }
            if cell.text.contains('\0') {
                return Err(WriteError::text("Use UTF-8 values without NUL bytes."));
            }
            Ok(Some(cell.text.clone()))
        }
        _ => Err(WriteError::text("Binary and truncated values cannot be edited.")),
    }
}

/// `mutationParameter` for PostgreSQL: the value as text, cast to the column's type without its modifier so the
/// assignment enforces the modifier.
fn mutation_parameter(binds: &mut Binds, field: &Column, cell: &Cell, null_allowed: bool) -> Result<String, WriteError> {
    let value = mutation_value(cell, null_allowed)?;
    Ok(format!("CAST({}::text AS {})", binds.add(value), field.ComparisonType))
}

/// `changeKeyPredicate`: the primary key as loaded.
fn key_predicate(keys: &[&Column], original: &BTreeMap<String, Cell>) -> (String, Vec<Arg>) {
    let mut binds = Binds::default();
    let clauses: Vec<String> = keys
        .iter()
        .map(|key| {
            let text = original.get(&key.Name).map(|cell| cell.text.clone()).unwrap_or_default();
            format!("{} = CAST({}::text AS {})", quote(&key.Name), binds.add(Some(text)), key.ComparisonType)
        })
        .collect();
    (format!(" WHERE {}", clauses.join(" AND ")), binds.args)
}

fn quote(name: &str) -> String {
    crate::data::quote(name)
}

/// `%q` of a column name.
pub(crate) fn go_quoted(name: &str) -> String {
    crate::go_text::quote(name)
}

/// The columns of the table (`listColumns`).
pub(crate) async fn columns(client: &tokio_postgres::Client, object: &Object) -> Result<Vec<Column>, WriteError> {
    let (rows, _) = schema::rows(client, crate::browse::COLUMNS, &[&object.schema, &object.name], usize::MAX).await?;
    let unreadable = || WriteError::text("sql: Scan error: unexpected NULL");
    rows.into_iter()
        .map(|row| {
            let text = |index: usize| row.get(index).cloned().flatten().ok_or_else(unreadable);
            let flag = |index: usize| text(index).map(|value| value == "t");
            Ok(Column {
                Name: text(0)?,
                Type: text(1)?,
                Nullable: text(2)?,
                Default: row
                    .get(3)
                    .cloned()
                    .flatten()
                    .map_or(NullString { String: String::new(), Valid: false }, |text| NullString { String: text, Valid: true }),
                Primary: text(4)?.parse().map_err(|_| unreadable())?,
                Generated: flag(5)?,
                Identity: flag(6)?,
                ComparisonType: text(7)?,
            })
        })
        .collect()
}

/// `planChanges` for PostgreSQL without a native review.
async fn plan_changes(client: &tokio_postgres::Client, source: &Source, object: &Object, changes: &[Change], environment: &str) -> Result<Plan, WriteError> {
    if object.kind != "table" || changes.is_empty() || changes.len() > MAX_CHANGES {
        return Err(WriteError::text("Choose a table and stage between one and 50 edits."));
    }
    let (rows, _) = schema::rows(
        client,
        "SELECT c.oid::text FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
			WHERE n.nspname=$1 AND c.relname=$2 AND c.relkind IN ('r','p')",
        &[&object.schema, &object.name],
        1,
    )
    .await?;
    let identity = match rows.first() {
        Some(row) => row.first().cloned().flatten().ok_or_else(|| WriteError::text("sql: Scan error: unexpected NULL"))?,
        None => return Err(WriteError::text("Choose a writable database table for staged changes.")),
    };
    let fields = columns(client, object).await?;
    if fields.is_empty() {
        return Err(WriteError::text("The table has no available column metadata."));
    }
    let keys: Vec<&Column> = fields.iter().filter(|field| field.Primary > 0).collect();
    let table = crate::data::qualified(object);
    let mut updates = Vec::with_capacity(changes.len());
    let mut seen_keys: std::collections::HashMap<String, bool> = std::collections::HashMap::new();
    let mut seen_cells = std::collections::HashSet::new();
    for change in changes {
        let update = match change.kind.as_str() {
            "" | "update" => plan_update(&table, &keys, &fields, change)?,
            "insert" => plan_insert(&table, &fields, change)?,
            "delete" => plan_delete(&table, &fields, &keys, change)?,
            _ => return Err(WriteError::text("Choose insert, delete or update for each staged row.")),
        };
        if let Some(guard) = &update.guard {
            let key = crate::json::go_encode(&guard.args).map_err(|_| WriteError::text("json: unsupported value"))?;
            let deleting = change.kind == "delete";
            if let Some(&previous) = seen_keys.get(&key)
                && (deleting || previous)
            {
                return Err(WriteError::text(
                    "A staged delete overlaps another staged edit for the same primary key. Remove the conflicting edit and review again.",
                ));
            }
            seen_keys.insert(key.clone(), deleting);
            if !deleting && !seen_cells.insert((key, change.column.clone())) {
                return Err(WriteError::text("A cell is updated more than once in this batch. Keep one update for that cell and review again."));
            }
        }
        updates.push(update);
    }
    let digest = digest(source, object, environment, &identity, &fields, &updates)?;
    Ok(Plan { updates, digest })
}

/// `planUpdate`.
fn plan_update(table: &str, keys: &[&Column], fields: &[Column], change: &Change) -> Result<Update, WriteError> {
    if keys.is_empty() {
        return Err(WriteError::text("This table needs a primary key before cells can be edited."));
    }
    let Some(field) = fields.iter().find(|field| field.Name == change.column).filter(|field| field.Primary == 0 && !field.Generated) else {
        return Err(WriteError::text("Select a writable non-key column."));
    };
    if change.replacement.kind == "null" && field.Nullable.eq_ignore_ascii_case("no") {
        return Err(WriteError::text(format!("Column {} requires a value.", go_quoted(&field.Name))));
    }
    let mut binds = Binds::default();
    let replacement = mutation_parameter(&mut binds, field, &change.replacement, true)?;
    let missing = Cell::default();
    let mut clauses = Vec::with_capacity(keys.len() + 1);
    for key in keys {
        let argument = mutation_parameter(&mut binds, key, change.original.get(&key.Name).unwrap_or(&missing), false)?;
        clauses.push(format!("{} = {argument}", quote(&key.Name)));
    }
    let old = mutation_parameter(&mut binds, field, change.original.get(&field.Name).unwrap_or(&missing), true)?;
    clauses.push(format!("{} IS NOT DISTINCT FROM {old}", quote(&field.Name)));
    let sql = format!("UPDATE {table} SET {} = {replacement} WHERE {}", quote(&field.Name), clauses.join(" AND "));
    let (predicate, guard_args) = key_predicate(keys, &change.original);
    let mut projection: Vec<String> = keys.iter().map(|key| quote(&key.Name)).collect();
    projection.push(quote(&field.Name));
    let mut original = BTreeMap::new();
    for name in keys.iter().map(|key| &key.Name).chain([&field.Name]) {
        original.insert(name.clone(), change.original.get(name).cloned().unwrap_or_default());
    }
    let guard = Guard {
        sql: format!("SELECT {} FROM {table}{predicate} FOR UPDATE", projection.join(", ")),
        args: guard_args,
        original,
        float32_keys: Vec::new(),
        key_columns: Vec::new(),
    };
    Ok(Update { sql, args: binds.args, guard: Some(guard), insert_columns: Vec::new() })
}

/// `planInsert`.
fn plan_insert(table: &str, fields: &[Column], change: &Change) -> Result<Update, WriteError> {
    let mut binds = Binds::default();
    let mut names = Vec::new();
    let mut parameters = Vec::new();
    for field in fields {
        let Some(cell) = change.values.get(&field.Name) else { continue };
        if field.Generated {
            return Err(WriteError::text(format!("Omit generated column {} to use its database value.", go_quoted(&field.Name))));
        }
        if cell.kind == "null" && field.Primary == 0 && field.Nullable.eq_ignore_ascii_case("no") {
            return Err(WriteError::text(format!("Column {} requires a value.", go_quoted(&field.Name))));
        }
        let parameter = mutation_parameter(&mut binds, field, cell, field.Primary == 0)
            .map_err(|error| WriteError::text(format!("Column {}: {}", go_quoted(&field.Name), error.error.text(""))))?;
        names.push(quote(&field.Name));
        parameters.push(parameter);
    }
    if names.len() != change.values.len() {
        return Err(WriteError::text("An insert contains an unknown column."));
    }
    let sql = if names.is_empty() {
        format!("INSERT INTO {table} DEFAULT VALUES")
    } else {
        format!("INSERT INTO {table} ({}) VALUES ({})", names.join(", "), parameters.join(", "))
    };
    Ok(Update { sql, args: binds.args, guard: None, insert_columns: Vec::new() })
}

/// `planDelete`.
fn plan_delete(table: &str, fields: &[Column], keys: &[&Column], change: &Change) -> Result<Update, WriteError> {
    if keys.is_empty() {
        return Err(WriteError::text("This table needs a primary key before a row can be deleted."));
    }
    let incomplete = || WriteError::text("Deleting a row requires every column from the loaded row.");
    if change.original.len() != fields.len() {
        return Err(incomplete());
    }
    for field in fields {
        let cell = change.original.get(&field.Name).ok_or_else(incomplete)?;
        mutation_value(cell, field.Primary == 0).map_err(|error| WriteError::text(format!("Column {}: {}", go_quoted(&field.Name), error.error.text(""))))?;
    }
    let (predicate, args) = key_predicate(keys, &change.original);
    let guard = Guard {
        sql: format!("SELECT * FROM {table}{predicate} FOR UPDATE"),
        args: args.clone(),
        original: change.original.clone(),
        float32_keys: Vec::new(),
        key_columns: Vec::new(),
    };
    Ok(Update { sql: format!("DELETE FROM {table}{predicate}"), args, guard: Some(guard), insert_columns: Vec::new() })
}

/// `digestChanges`: everything the apply must find unchanged, without credentials.
fn digest(source: &Source, object: &Object, environment: &str, identity: &str, fields: &[Column], updates: &[Update]) -> Result<String, WriteError> {
    #[derive(Serialize)]
    #[allow(non_snake_case)]
    struct Review<'a> {
        Version: i64,
        WriteEnvironment: &'a str,
        Source: LayoutSource<'a>,
        Object: &'a Object,
        Identity: &'a str,
        Fields: &'a [Column],
        Updates: &'a [Update],
    }
    let encoded = crate::json::go_encode(&Review {
        Version: 1,
        WriteEnvironment: environment,
        Source: LayoutSource::of(source, source.read_only),
        Object: object,
        Identity: identity,
        Fields: fields,
        Updates: updates,
    })
    .map_err(|_| WriteError::text("json: unsupported value"))?;
    Ok(Sha256::digest(encoded.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pinned while the Go build still matched it byte for byte in the live tests.
    #[test]
    fn the_review_digest_is_pinned() {
        let source: Source = serde_json::from_value(serde_json::json!({
            "engine": "postgres", "host": "db.example.com", "port": 5433, "database": "app", "user": "reviewer",
            "password": "secret", "ca_certificate_pem": "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n",
        }))
        .unwrap();
        let object: Object = serde_json::from_value(serde_json::json!({"schema": "şema", "name": "tablö", "kind": "table"})).unwrap();
        let fields = [Column {
            Name: "id".into(),
            Type: "integer".into(),
            Nullable: "NO".into(),
            Default: NullString { String: "0".into(), Valid: true },
            Primary: 1,
            Generated: false,
            Identity: true,
            ComparisonType: "integer".into(),
        }];
        let original = BTreeMap::from([("id".to_owned(), Cell { kind: "number".into(), text: "1".into() })]);
        let updates = [Update {
            sql: "UPDATE \"şema\".\"tablö\" SET \"name\" = $1 WHERE \"id\" = $2".into(),
            args: vec![Arg::Text("Zoë".into()), Arg::Integer(1), Arg::Null, Arg::Float(1.5)],
            guard: Some(Guard {
                sql: "SELECT * FROM \"şema\".\"tablö\" WHERE \"id\" = $1 FOR UPDATE".into(),
                args: vec![Arg::Integer(1)],
                original,
                float32_keys: Vec::new(),
                key_columns: Vec::new(),
            }),
            insert_columns: Vec::new(),
        }];
        assert_eq!(
            digest(&source, &object, "production", "identity-1", &fields, &updates).unwrap(),
            "87f40aa1b57bea53642429105b2b7bdabe82c58cb1aa81de51e182cfe468146f"
        );
    }
}
