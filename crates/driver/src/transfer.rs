//! `native-data-transfer` for PostgreSQL and MySQL (`native_data_transfer.go`, `native_data_transfer_write.go`,
//! `native_data_transfer_lookup.go`), and for SQL Server in [`sqlserver`]: chosen rows of a table on one connection
//! copied to the same table on another, as reviewed statements or applied in one transaction, each row checked
//! against the revisions the user saw.

use std::cell::Cell as Flag;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::browse::Object;
use crate::changes::Column;
use crate::data::{self, DataColumn, DataIssue};
use crate::data_scan::{self, Key, KeyPart};
use crate::issue::Issue;
use crate::postgres::{self, Failure, Interrupts};
use crate::source::Source;

/// `operationTimeout` of the transfer, which bounds every connection it opens.
const BUDGET: Duration = Duration::from_secs(90);
/// The statement budget of a read-only connection (`operationTimeout(nativeDataOperation)`).
const READ_BUDGET: Duration = Duration::from_secs(30);
/// `nativeDataTransferMaxRows`.
const MAX_ROWS: usize = 50;
/// `nativeDataTransferMaxSQLBytes`: the reviewed statements together.
const MAX_SQL_BYTES: usize = 512 << 10;
/// `nativeDataMaxColumns`.
const MAX_COLUMNS: usize = 128;
/// The largest request Go reads for a transfer.
pub const REQUEST_LIMIT: usize = 2 << 20;

/// The `native_data_transfer` request field (`nativeDataTransferRequest`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    source: Source,
    #[serde(default)]
    object: Option<Object>,
    #[serde(default)]
    environment: String,
    #[serde(default)]
    source_layout: String,
    #[serde(default)]
    target_layout: String,
    #[serde(default)]
    rows: Vec<Selection>,
    #[serde(default)]
    review: bool,
}

/// A row to transfer (`nativeDataTransferSelection`): its key in one of three forms, and its revisions on each side.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Selection {
    #[serde(default)]
    key: Option<Vec<String>>,
    #[serde(default)]
    signed_key: Option<Vec<i64>>,
    #[serde(default)]
    typed_key: Option<Key>,
    #[serde(default)]
    source_revision: Option<String>,
    #[serde(default)]
    target_revision: Option<String>,
}

impl Selection {
    /// The request decodes in Go (`nativeDataTransferSelection.UnmarshalJSON`): one key form, and a signed or typed
    /// key of one to sixteen parts.
    fn decodes(&self) -> bool {
        let parts = 1..=data_scan::MAX_KEY_PARTS;
        match (&self.key, &self.signed_key, &self.typed_key) {
            (None, None, Some(key)) => parts.contains(&key.len()),
            (None, Some(key), None) => parts.contains(&key.len()),
            (_, None, None) => true,
            _ => false,
        }
    }

    /// The typed form of an indexed key (`nativeDataKeyFromInts` for a signed one).
    fn indexed_key(&self) -> Option<Key> {
        match (&self.typed_key, &self.signed_key) {
            (Some(key), _) => Some(key.clone()),
            (None, Some(numbers)) => Some(numbers.iter().map(|&number| KeyPart::Integer(number)).collect()),
            _ => None,
        }
    }

    /// `identity`: the key digests joined.
    fn identity(&self) -> String {
        match self.indexed_key() {
            Some(key) => data_scan::identity(&key),
            None => self.key.as_deref().unwrap_or_default().concat(),
        }
    }
}

impl Input {
    /// Whether Go decodes the request: every row's key in one form.
    pub fn decodes(&self) -> bool {
        self.rows.iter().all(Selection::decodes)
    }

    /// Whether the connection read from is one this program answers for.
    pub fn covered(&self) -> bool {
        self.source.direct_tls()
    }

    fn indexed(&self) -> bool {
        self.rows.first().is_some_and(|first| first.signed_key.is_some() || first.typed_key.is_some())
    }
}

/// `nativeDataTransferResult`.
#[derive(Debug, Serialize)]
pub struct Receipt {
    rows: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    statements: Vec<String>,
    /// A SQL Server review whose inserts set the target's identity column explicitly (`SET IDENTITY_INSERT`), which
    /// can move the table's identity counter even if the transfer is rolled back. Never present for PostgreSQL or
    /// MySQL, whose replies stay Go's.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    identity_insert: bool,
}

/// Why a transfer stopped: an issue code, or the policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    Issue(&'static str),
    Denied,
}

/// A connection that could not be made, which each side reports as its own unavailability.
const CONNECT_FAILED: Stop = Stop::Issue("connect_failed");
const CANCELLED: Stop = Stop::Issue("cancelled");

impl Stop {
    pub fn code(self) -> Option<&'static str> {
        match self {
            Self::Issue(code) => Some(code),
            Self::Denied => None,
        }
    }

    /// Whether the outcome of the commit is unknown.
    pub fn outcome_unknown(self) -> bool {
        self == Self::Issue("commit_unconfirmed")
    }

    /// The side's own code for a connection that could not be made.
    fn on_side(self, unavailable: &'static str) -> Self {
        if self == CONNECT_FAILED { Self::Issue(unavailable) } else { self }
    }
}

impl Serialize for Stop {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut issue = serializer.serialize_struct("nativeDataIssue", 1)?;
        issue.serialize_field("code", self.code().unwrap_or_default())?;
        issue.end()
    }
}

impl From<Issue> for Stop {
    /// The budget or SIGTERM ending the work: Go reports any failure after its context ended as `cancelled`.
    fn from(issue: Issue) -> Self {
        match issue {
            Issue::Timeout | Issue::Cancelled => CANCELLED,
            _ => CONNECT_FAILED,
        }
    }
}

impl Failure for Stop {
    fn interrupted(&self) -> bool {
        *self == CANCELLED
    }

    fn connect_failed(_: Issue) -> Self {
        CONNECT_FAILED
    }
}

fn issue(code: &'static str) -> Stop {
    Stop::Issue(code)
}

/// `nativeTransferInventoryIssue`: a data issue as the transfer reports it.
fn inventory_issue(unavailable: &'static str) -> impl Fn(DataIssue) -> Stop {
    move |problem| match problem {
        DataIssue::Limit => issue("limit"),
        DataIssue::Conflict => issue("conflict"),
        DataIssue::InvalidRequest => issue("invalid_request"),
        DataIssue::UnsupportedKey | DataIssue::UnsupportedType => issue("incompatible"),
        DataIssue::Cancelled => CANCELLED,
        _ => issue(unavailable),
    }
}

/// `validNativeTransferTable`.
fn valid_table(object: &Object) -> bool {
    object.kind == "table" && data::valid_identifier(&object.schema) && data::valid_identifier(&object.name)
}

/// `validNativeTransferDigest`.
fn valid_digest(digest: &str) -> bool {
    crate::migration::valid_digest(digest)
}

/// `sameNativeTransferTarget`: the same table on the same server, where a PostgreSQL or SQL Server database is a
/// namespace of its own and a MySQL one is not.
fn same_target(target: &Source, object: &Object, source: &Source, from: &Object) -> bool {
    if object != from {
        return false;
    }
    if matches!(target.engine.as_str(), "postgres" | "sqlserver") {
        return crate::migration::same_target(target, "", source, "");
    }
    let mut source = source.clone();
    source.database.clone_from(&target.database);
    crate::migration::same_target(target, "", &source, "")
}

/// `validateNativeDataTransfer` for a request with no other field.
fn validate(target: &Source, object: Option<&Object>, input: &Input) -> Result<(), Stop> {
    let invalid = Err(issue("invalid_request"));
    let (Some(object), Some(from)) = (object, input.object.as_ref()) else { return invalid };
    if input.source.engine != target.engine
        || target.read_only != input.review
        || !input.source.read_only
        || !valid_table(object)
        || !valid_table(from)
        || same_target(target, object, &input.source, from)
        || !matches!(input.environment.as_str(), "development" | "staging")
        || !valid_digest(&input.source_layout)
        || !valid_digest(&input.target_layout)
        || input.rows.is_empty()
    {
        return invalid;
    }
    if input.rows.len() > MAX_ROWS {
        return Err(issue("limit"));
    }
    let first = &input.rows[0];
    let indexed = input.indexed();
    let mut seen = HashSet::new();
    for row in &input.rows {
        if row.signed_key.is_some() != first.signed_key.is_some()
            || row.typed_key.is_some() != first.typed_key.is_some()
            || (row.source_revision.is_none() && row.target_revision.is_none())
            || row.source_revision.as_deref().is_some_and(|revision| !valid_digest(revision))
            || row.target_revision.as_deref().is_some_and(|revision| !valid_digest(revision))
        {
            return invalid;
        }
        if indexed {
            if row.key.is_some() || row.signed_key.is_some() && row.typed_key.is_some() || row.source_revision.is_none() {
                return invalid;
            }
            if let Some(key) = &row.typed_key {
                let typed = key.iter().any(|part| !matches!(part, KeyPart::Integer(_)));
                if !typed
                    || !data_scan::supports(key, &target.engine)
                    || key.len() > data_scan::MAX_KEY_PARTS
                    || !data_scan::same_shape(key, first.typed_key.as_ref().expect("same form"))
                {
                    return invalid;
                }
            } else {
                let length = row.signed_key.as_ref().map_or(0, Vec::len);
                if length == 0 || length > data_scan::MAX_KEY_PARTS || length != first.signed_key.as_ref().map_or(0, Vec::len) {
                    return invalid;
                }
            }
        } else {
            let key = row.key.as_deref().unwrap_or_default();
            if key.is_empty() || key.len() > MAX_COLUMNS || !key.iter().all(|digest| valid_digest(digest)) {
                return invalid;
            }
        }
        if !seen.insert(row.identity()) {
            return invalid;
        }
    }
    Ok(())
}

/// A captured row (`nativeDataCapture`): its revision, its cell digests and, when kept, each value as the text
/// parameter that writes it back (PostgreSQL) or as the binary protocol gave it (MySQL).
struct Capture {
    revision: String,
    digests: Vec<String>,
    values: Vec<Option<String>>,
    raw: Vec<crate::mysql::Value>,
}

/// `nativeTransferPostgresValue`: the text the server reads back as the same value.
fn parameter(kind: &str, raw: Option<&[u8]>) -> Option<String> {
    let raw = raw?;
    Some(match kind {
        "binary" => format!("\\x{}", raw.iter().map(|byte| format!("{byte:02x}")).collect::<String>()),
        "float" => match raw.len() {
            4 => data::format_g(f64::from(f32::from_be_bytes(raw.try_into().ok()?))),
            _ => data::format_g(f64::from_be_bytes(raw.try_into().ok()?)),
        },
        "boolean" => (raw == [1]).to_string(),
        _ => String::from_utf8_lossy(raw).into_owned(),
    })
}

/// `nativeDataLookup`: a statement reading the selected rows, with its parameters when it reads them by key.
struct Lookup {
    statement: String,
    params: Option<Vec<String>>,
}

/// `nativeDataTransferLookup` for PostgreSQL: every row for digest keys, or the selected rows by an indexed key.
async fn lookup(client: &data::Client, object: &Object, columns: &[DataColumn], primary: &[usize], input: &Input, lock: bool) -> Result<Lookup, DataIssue> {
    if !input.indexed() {
        return Ok(Lookup { statement: format!("{} LIMIT {}", data::select(object, columns), data::MAX_ROWS + 1), params: None });
    }
    let keys: Vec<Key> = input.rows.iter().filter_map(Selection::indexed_key).collect();
    let (names, bounds) = data_scan::key_fields(columns, primary)?;
    data_scan::verify_index(client, object, names.len()).await?;
    if !keys.iter().all(|key| data_scan::fits(key, &bounds)) {
        return Err(DataIssue::InvalidRequest);
    }
    let (statement, params) = data_scan::key_lookup(object, columns, &names, &keys, lock);
    Ok(Lookup { statement, params: Some(params) })
}

/// `captureNativeDataRows`: the selected rows the lookup finds. A keyed lookup finding another row is a conflict.
async fn capture(
    client: &data::Client,
    lookup: &Lookup,
    columns: &[DataColumn],
    primary: &[usize],
    keys: &HashSet<String>,
    keep: bool,
) -> Result<HashMap<String, Capture>, DataIssue> {
    let params: Vec<Option<&str>> = lookup.params.iter().flatten().map(|param| Some(param.as_str())).collect();
    let mut captured = HashMap::with_capacity(keys.len());
    data::walk(client, &lookup.statement, &params, columns, primary, &mut |identity, row, values| {
        if keys.contains(identity) {
            let values =
                if keep { columns.iter().enumerate().map(|(index, column)| parameter(column.kind, data::raw(values, index))).collect() } else { Vec::new() };
            let digests = row.cells.iter().map(|cell| cell.digest.clone()).collect();
            captured.insert(identity.to_owned(), Capture { revision: row.revision, digests, values, raw: Vec::new() });
        } else if lookup.params.is_some() {
            return Err(DataIssue::Conflict);
        }
        Ok(())
    })
    .await?;
    Ok(captured)
}

/// The sessions' shared limits: the transfer's deadline and whether SIGTERM cancels instead of ending the process.
#[derive(Clone, Copy)]
struct Limits {
    deadline: Instant,
    sigterm: bool,
}

/// `nativeDataTransferSource`: the source table's columns and the selected rows, checked against the reviewed
/// layout and revisions, in a read-only snapshot of their own.
async fn read_source(input: &Input, keys: &HashSet<String>, keep: bool, limits: Limits) -> Result<(Vec<DataColumn>, HashMap<String, Capture>), Stop> {
    let source = &input.source;
    let object = input.object.as_ref().expect("validated");
    if postgres::settings(source).is_err() {
        return Err(issue("source_unavailable"));
    }
    let unavailable = inventory_issue("source_unavailable");
    let interrupts = Interrupts { sigterm: limits.sigterm, cancel: true };
    let result = postgres::with_session_until(source, READ_BUDGET, limits.deadline, interrupts, async |session| {
        let client = &session.client;
        client.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await.map_err(|_| issue("source_unavailable"))?;
        let (catalog, key) = data::inventory(client, object).await.map_err(&unavailable)?;
        let (columns, primary) = data::data_columns(&catalog, &key, false).map_err(&unavailable)?;
        let layout = data::layout(client, source, object, &columns).await.map_err(&unavailable)?;
        if layout != input.source_layout {
            return Err(issue("conflict"));
        }
        let lookup = lookup(client, object, &columns, &primary, input, false).await.map_err(&unavailable)?;
        let rows = capture(client, &lookup, &columns, &primary, keys, keep).await.map_err(&unavailable)?;
        for selection in &input.rows {
            let key = selection.identity();
            if !keys.contains(&key) {
                continue;
            }
            let row = rows.get(&key);
            if selection.source_revision.is_some() != row.is_some() || row.is_some_and(|row| Some(&row.revision) != selection.source_revision.as_ref()) {
                return Err(issue("conflict"));
            }
        }
        client.batch_execute("ROLLBACK").await.map_err(|_| issue("source_unavailable"))?;
        Ok((columns, rows))
    })
    .await;
    result.map_err(|stop| stop.on_side("source_unavailable"))
}

/// `nativeDataTransferPositions`: for each target column, the source column with the same name and shape.
fn positions(source: &[DataColumn], target: &[DataColumn], metadata: &[Column]) -> Result<Vec<usize>, Stop> {
    if source.len() != target.len() || metadata.len() != target.len() {
        return Err(issue("incompatible"));
    }
    let by_name: HashMap<&str, usize> = source.iter().enumerate().map(|(index, field)| (field.name.as_str(), index)).collect();
    let mut positions = Vec::with_capacity(target.len());
    for (field, column) in target.iter().zip(metadata) {
        match by_name.get(field.name.as_str()) {
            Some(&position) if *field == source[position] && column.Name == field.name => {
                if column.Generated {
                    return Err(issue("unsupported_target"));
                }
                positions.push(position);
            }
            _ => return Err(issue("incompatible")),
        }
    }
    Ok(positions)
}

/// `nativeDataMutation`: an insert (no original), an update (both) or a delete (no source), and the columns set.
struct Mutation<'a> {
    original: Option<&'a Capture>,
    source: Option<&'a Capture>,
    columns: Vec<usize>,
}

/// What the target needs to know about one table to write it.
struct Table<'a> {
    object: &'a Object,
    columns: &'a [DataColumn],
    metadata: &'a [Column],
    positions: &'a [usize],
    primary: &'a [usize],
}

/// `nativeDataTransferMutations`: the change each selected row needs, with whether any is an update and which keys
/// are deleted.
fn mutations<'a>(
    input: &Input,
    table: &Table<'_>,
    source_rows: &'a HashMap<String, Capture>,
    target_rows: &'a HashMap<String, Capture>,
) -> Result<(Vec<Mutation<'a>>, bool, HashSet<String>), Stop> {
    let mut changes = Vec::with_capacity(input.rows.len());
    let mut deletes = HashSet::new();
    let mut updates = false;
    for selection in &input.rows {
        let key = selection.identity();
        let from = source_rows.get(&key);
        let to = target_rows.get(&key);
        let stale = match (to, &selection.target_revision) {
            (Some(to), Some(revision)) => *revision != to.revision || from.is_some_and(|from| to.revision == from.revision),
            (None, None) => false,
            _ => true,
        };
        if stale {
            return Err(issue("conflict"));
        }
        let Some(from) = from else {
            deletes.insert(key);
            changes.push(Mutation { original: to, source: None, columns: Vec::new() });
            continue;
        };
        updates |= to.is_some();
        let mut change = Mutation { original: to, source: Some(from), columns: Vec::new() };
        for index in 0..table.metadata.len() {
            if to.is_none_or(|to| from.digests[table.positions[index]] != to.digests[index]) {
                if to.is_some() && (table.metadata[index].Identity || table.columns[index].primary_key != 0) {
                    return Err(issue("unsupported_target"));
                }
                change.columns.push(index);
            }
        }
        changes.push(change);
    }
    Ok((changes, updates, deletes))
}

/// `checkNativeDataProtectedColumns` for PostgreSQL: no update sets a column a cascading or setting foreign key
/// refers to.
async fn check_protected(client: &data::Client, table: &Table<'_>, changes: &[Mutation<'_>]) -> Result<(), Stop> {
    let unsupported = issue("unsupported_target");
    let rows = client
        .query(
            "SELECT DISTINCT a.attname
			FROM pg_catalog.pg_constraint f
			JOIN pg_catalog.pg_class c ON c.oid=f.confrelid
			JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
			JOIN pg_catalog.pg_attribute a ON a.attrelid=c.oid AND a.attnum=ANY(f.confkey)
			WHERE n.nspname=$1 AND c.relname=$2 AND f.contype='f' AND f.confupdtype NOT IN ('a','r')",
            &[&table.object.schema, &table.object.name],
        )
        .await
        .map_err(|_| unsupported)?;
    if rows.len() >= 8192 {
        return Err(unsupported);
    }
    let mut protected = HashSet::new();
    for row in &rows {
        if let Some(name) = row.try_get::<_, Option<String>>(0).map_err(|_| unsupported)? {
            protected.insert(name);
        }
    }
    for change in changes.iter().filter(|change| change.original.is_some()) {
        if change.columns.iter().any(|&index| protected.contains(&table.columns[index].name)) {
            return Err(unsupported);
        }
    }
    Ok(())
}

/// `nativeDataMutationSQL` for PostgreSQL: the statement and its text parameters.
fn mutation_sql(table: &Table<'_>, change: &Mutation<'_>) -> (String, Vec<Option<String>>) {
    let mut params = Vec::with_capacity(change.columns.len() + table.primary.len());
    let mut bind = |field: &Column, value: &Option<String>| {
        params.push(value.clone());
        format!("CAST(${}::text AS {})", params.len(), field.ComparisonType)
    };
    let mut names = Vec::with_capacity(change.columns.len());
    let mut values = Vec::with_capacity(change.columns.len());
    for &index in &change.columns {
        let source = change.source.expect("a change sets columns from the source");
        values.push(bind(&table.metadata[index], &source.values[table.positions[index]]));
        names.push(data::quote(&table.metadata[index].Name));
    }
    let target = data::qualified(table.object);
    let statement = match change.original {
        None => format!("INSERT INTO {target} ({}) VALUES ({})", names.join(","), values.join(",")),
        Some(original) => {
            let assignments: Vec<String> = names.iter().zip(&values).map(|(name, value)| format!("{name}={value}")).collect();
            let predicates: Vec<String> = table
                .primary
                .iter()
                .map(|&index| format!("{}={}", data::quote(&table.metadata[index].Name), bind(&table.metadata[index], &original.values[index])))
                .collect();
            match change.source {
                None => format!("DELETE FROM ONLY {target} WHERE {}", predicates.join(" AND ")),
                Some(_) => format!("UPDATE ONLY {target} SET {} WHERE {}", assignments.join(","), predicates.join(" AND ")),
            }
        }
    };
    (statement, params)
}

/// `checkDatabaseWritePolicy` for the target: whether the policy classifies endpoints, or a refusal.
fn policy_classified(target: &Source, environment: &str) -> Result<bool, Stop> {
    let policy = crate::policy::current().map_err(|_| Stop::Denied)?;
    let ssh = target.ssh_bastion.as_deref().unwrap_or_default();
    if !policy.allows(&target.engine, &target.host, target.port, &target.database, ssh, environment) {
        return Err(Stop::Denied);
    }
    Ok(policy.classified())
}

/// The target's part of `runNativeDataTransfer`, with `previewNativeDataTransfer` and `finishNativeDataTransfer`.
#[allow(clippy::too_many_arguments)]
async fn on_target(
    client: &data::Client,
    target: &Source,
    object: &Object,
    input: &Input,
    keys: &HashSet<String>,
    source_columns: &[DataColumn],
    source_rows: &HashMap<String, Capture>,
    limits: Limits,
    committing: &Flag<bool>,
) -> Result<Vec<String>, Stop> {
    let review = input.review;
    let begin = if review { "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY" } else { "BEGIN ISOLATION LEVEL READ COMMITTED" };
    client.batch_execute(begin).await.map_err(|_| issue("target_unavailable"))?;
    let (_, metadata) =
        crate::import::lock_target(client, object, !review).await.map_err(|denied| issue(if denied { "target_unavailable" } else { "unsupported_target" }))?;
    let unavailable = inventory_issue("target_unavailable");
    let (catalog, key) = data::inventory(client, object).await.map_err(&unavailable)?;
    let (columns, primary) = data::data_columns(&catalog, &key, false).map_err(&unavailable)?;
    let layout = data::layout(client, target, object, &columns).await.map_err(&unavailable)?;
    if layout != input.target_layout {
        return Err(issue("conflict"));
    }
    let positions = positions(source_columns, &columns, &metadata)?;
    let lookup = lookup(client, object, &columns, &primary, input, !review).await.map_err(&unavailable)?;
    let target_rows = capture(client, &lookup, &columns, &primary, keys, true).await.map_err(&unavailable)?;
    let table = Table { object, columns: &columns, metadata: &metadata, positions: &positions, primary: &primary };
    let (changes, updates, deletes) = mutations(input, &table, source_rows, &target_rows)?;
    if updates {
        check_protected(client, &table, &changes).await?;
    }
    if review {
        let mut statements = Vec::with_capacity(changes.len());
        let mut remaining = MAX_SQL_BYTES as isize;
        for change in &changes {
            let (statement, _) = mutation_sql(&table, change);
            remaining -= statement.len() as isize;
            if remaining < 0 {
                return Err(issue("limit"));
            }
            statements.push(statement);
        }
        return Ok(statements);
    }
    let classified = policy_classified(target, &input.environment)?;
    if classified && !crate::import::classified_target_safe(client, object, &metadata).await {
        return Err(Stop::Denied);
    }
    if !deletes.is_empty() && data::mutating_delete_cascades(client, object).await {
        return Err(issue("delete_dependencies"));
    }
    for change in &changes {
        let (statement, params) = mutation_sql(&table, change);
        let values: Vec<&(dyn tokio_postgres::types::ToSql + Sync)> = params.iter().map(|param| param as &(dyn tokio_postgres::types::ToSql + Sync)).collect();
        match client.execute(&statement, &values).await {
            Ok(1) => {}
            Ok(_) => return Err(issue("conflict")),
            Err(error) if crate::import::sqlstate(&error) == Some("42501") => return Err(issue("target_unavailable")),
            Err(_) => return Err(issue("conflict")),
        }
    }
    // Every selected postimage, including fields the database may have converted, before the commit.
    let written = capture(client, &lookup, &columns, &primary, keys, false).await.map_err(&unavailable)?;
    for key in keys {
        let from = source_rows.get(key);
        let row = written.get(key);
        if from.is_some() != row.is_some() || row.zip(from).is_some_and(|(row, from)| row.revision != from.revision) {
            return Err(issue("conflict"));
        }
    }
    // The source again, as late as possible, for absent rows or rows read by key.
    if !deletes.is_empty() {
        read_source(input, &deletes, false, limits).await?;
    } else if input.indexed() {
        read_source(input, keys, false, limits).await?;
    }
    // `enforceClassifiedDatabaseCommit`: the policy may not have started classifying endpoints since.
    if policy_classified(target, &input.environment)? && !classified {
        return Err(Stop::Denied);
    }
    committing.set(true);
    match client.batch_execute("COMMIT").await {
        Ok(()) => Ok(Vec::new()),
        Err(error) if crate::import::known_conflict(&error) => Err(issue("conflict")),
        Err(_) => Err(issue("commit_unconfirmed")),
    }
}

/// `native-data-transfer` into a PostgreSQL table: the policy, the request checks, the source rows, then the review
/// or the write. SIGTERM cancels a review, or any transfer through an SSH hop; otherwise it ends the process, as it
/// does the Go driver.
pub async fn run(target: &Source, object: Option<&Object>, input: &Input) -> Result<Receipt, Stop> {
    if target.engine == "sqlserver" {
        return sqlserver::run(target, object, input).await;
    }
    policy_classified(target, &input.environment)?;
    validate(target, object, input)?;
    let object = object.expect("validated");
    if target.engine == "mysql" {
        return mysql::run(target, object, input).await;
    }
    let ssh = |source: &Source| source.ssh_bastion.as_deref().is_some_and(|ssh| !ssh.is_empty());
    let limits = Limits { deadline: Instant::now() + BUDGET, sigterm: target.read_only || ssh(target) || ssh(&input.source) };
    let keys: HashSet<String> = input.rows.iter().map(Selection::identity).collect();
    let (source_columns, source_rows) = read_source(input, &keys, true, limits).await?;
    if postgres::settings(target).is_err() {
        return Err(issue("target_unavailable"));
    }
    let budget = if input.review { READ_BUDGET } else { BUDGET };
    let interrupts = Interrupts { sigterm: limits.sigterm, cancel: target.read_only };
    let committing = Flag::new(false);
    let result = postgres::with_session_until(target, budget, limits.deadline, interrupts, async |session| {
        on_target(&session.client, target, object, input, &keys, &source_columns, &source_rows, limits, &committing).await
    })
    .await
    .map_err(|stop| stop.on_side("target_unavailable"));
    match result {
        Ok(statements) => Ok(Receipt { rows: input.rows.len(), statements, identity_insert: false }),
        Err(CANCELLED) if committing.get() => Err(issue("commit_unconfirmed")),
        Err(stop) => Err(stop),
    }
}

/// The MySQL side: the same transfer over go-sql-driver's binary protocol, with InnoDB's record and gap locks held
/// in a repeatable-read transaction instead of a table lock.
mod mysql {
    use super::*;
    use crate::mysql::{Conn, Error, Value};
    use crate::parameters::Typed;

    /// The read budget of the source and of a review (`operationTimeout(nativeDataOperation)`).
    fn budget(review: bool) -> Duration {
        if review { READ_BUDGET } else { BUDGET }
    }

    /// `nativeImportPermissionDenied` for MySQL.
    fn denied(number: Option<u16>) -> bool {
        matches!(number, Some(1044 | 1045 | 1142 | 1143 | 1227 | 1370))
    }

    /// `BeginTx` at repeatable read, read-only when asked.
    async fn begin(conn: &mut Conn, read_only: bool) -> Result<(), Error> {
        conn.exec("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ").await?;
        conn.exec(if read_only { "START TRANSACTION READ ONLY" } else { "START TRANSACTION" }).await
    }

    /// A statement reading the selected rows, with its arguments when it reads them by key.
    struct Lookup {
        statement: String,
        arguments: Option<Vec<Typed>>,
    }

    /// `nativeDataTransferLookup` for MySQL: every row for digest keys, or the selected rows by the primary index.
    async fn lookup(conn: &mut Conn, object: &Object, columns: &[DataColumn], primary: &[usize], input: &Input, lock: bool) -> Result<Lookup, DataIssue> {
        if !input.indexed() {
            let mut statement = format!("{} LIMIT {}", crate::mysql_data::select(object, columns), data::MAX_ROWS + 1);
            if lock {
                statement.push_str(" FOR UPDATE");
            }
            return Ok(Lookup { statement, arguments: None });
        }
        let keys: Vec<Key> = input.rows.iter().filter_map(Selection::indexed_key).collect();
        let (names, bounds) = data_scan::engine_key_fields(columns, primary, true)?;
        // `nativeDataIndexedPrimary`: the index must still be the key, in key order.
        match crate::mysql_schema::primary_key(conn, object, true).await {
            Ok(index) if index == names => {}
            _ => return Err(DataIssue::UnsupportedKey),
        }
        if !keys.iter().all(|key| data_scan::fits(key, &bounds)) {
            return Err(DataIssue::InvalidRequest);
        }
        let (statement, arguments) = data_scan::mysql_key_lookup(object, columns, &names, &keys, lock);
        Ok(Lookup { statement, arguments: Some(arguments) })
    }

    /// `captureNativeDataRows`: the selected rows the lookup finds. A keyed lookup finding another row is a conflict.
    async fn capture(
        conn: &mut Conn,
        lookup: &Lookup,
        columns: &[DataColumn],
        primary: &[usize],
        keys: &HashSet<String>,
        keep: bool,
    ) -> Result<HashMap<String, Capture>, DataIssue> {
        let mut captured = HashMap::with_capacity(keys.len());
        let arguments = lookup.arguments.as_deref().unwrap_or_default();
        crate::mysql_data::walk(conn, &lookup.statement, arguments, columns, primary, &mut |identity, row, values| {
            if keys.contains(identity) {
                let digests = row.cells.iter().map(|cell| cell.digest.clone()).collect();
                let raw = if keep { values.to_vec() } else { Vec::new() };
                captured.insert(identity.to_owned(), Capture { revision: row.revision, digests, values: Vec::new(), raw });
            } else if lookup.arguments.is_some() {
                return Err(DataIssue::Conflict);
            }
            Ok(())
        })
        .await?;
        Ok(captured)
    }

    /// `nativeDataTransferSource` for MySQL.
    pub(super) async fn read_source(
        input: &Input,
        keys: &HashSet<String>,
        keep: bool,
        limits: Limits,
    ) -> Result<(Vec<DataColumn>, HashMap<String, Capture>), Stop> {
        let source = &input.source;
        let object = input.object.as_ref().expect("validated");
        if crate::mysql::settings(source).is_err() {
            return Err(issue("source_unavailable"));
        }
        let unavailable = inventory_issue("source_unavailable");
        let result = crate::mysql::run_conn(source, READ_BUDGET, limits.deadline, limits.sigterm, async |conn: &mut Conn| {
            begin(conn, true).await.map_err(|_| issue("source_unavailable"))?;
            let (catalog, key) = crate::mysql_data::inventory(conn, object, false).await.map_err(&unavailable)?;
            let (columns, primary) = data::data_columns(&catalog, &key, true).map_err(&unavailable)?;
            let layout = crate::mysql_data::layout(conn, source, object, &columns).await.map_err(&unavailable)?;
            if layout != input.source_layout {
                return Err(issue("conflict"));
            }
            let lookup = lookup(conn, object, &columns, &primary, input, false).await.map_err(&unavailable)?;
            let rows = capture(conn, &lookup, &columns, &primary, keys, keep).await.map_err(&unavailable)?;
            for selection in &input.rows {
                let key = selection.identity();
                if !keys.contains(&key) {
                    continue;
                }
                let row = rows.get(&key);
                if selection.source_revision.is_some() != row.is_some() || row.is_some_and(|row| Some(&row.revision) != selection.source_revision.as_ref()) {
                    return Err(issue("conflict"));
                }
            }
            conn.exec("ROLLBACK").await.map_err(|_| issue("source_unavailable"))?;
            Ok((columns, rows))
        })
        .await;
        result.map_err(|stop| stop.on_side("source_unavailable"))
    }

    /// `nativeDataUnsignedValue`.
    fn unsigned(value: &Typed) -> Option<u64> {
        match value {
            Typed::Unsigned(number) => Some(*number),
            Typed::Integer(number) => u64::try_from(*number).ok(),
            Typed::Bytes(bytes) => {
                let text = std::str::from_utf8(bytes).ok()?;
                text.parse::<u64>().ok().filter(|number| number.to_string() == text)
            }
            _ => None,
        }
    }

    /// The argument that writes a captured value back, as database/sql converts it: a FLOAT widened to double, BIT
    /// as the unsigned number it holds, and a `bigint unsigned` value as an unsigned number.
    fn argument(field: &Column, raw: &Value) -> Result<Typed, Stop> {
        let mut value = match raw {
            Value::Null => return Ok(Typed::Null),
            Value::Int(number) => Typed::Integer(*number),
            Value::Float32(number) => Typed::Real(f64::from(*number)),
            Value::Float64(number) => Typed::Real(*number),
            Value::Bytes(bytes) => Typed::Bytes(bytes.clone()),
        };
        if let Typed::Bytes(bits) = &value
            && crate::import_values::engine_base_type(field, true) == "BIT"
        {
            if bits.len() > 8 {
                return Err(issue("incompatible"));
            }
            value = Typed::Unsigned(bits.iter().fold(0, |number, &part| number << 8 | u64::from(part)));
        }
        let data_type = field.Type.strip_suffix(" zerofill").unwrap_or(&field.Type).to_owned();
        let shape = DataColumn { name: String::new(), data_type, kind: "integer", primary_key: 0 };
        if matches!(data_scan::mysql_bound(&shape), Some(data_scan::Bound::Unsigned)) {
            value = Typed::Unsigned(unsigned(&value).ok_or(issue("incompatible"))?);
        }
        Ok(value)
    }

    /// `nativeDataMutationSQL` for MySQL: the statement and its arguments.
    fn mutation_sql(table: &Table<'_>, change: &Mutation<'_>) -> Result<(String, Vec<Typed>), Stop> {
        let mut arguments = Vec::with_capacity(change.columns.len() + table.primary.len());
        let mut names = Vec::with_capacity(change.columns.len());
        for &index in &change.columns {
            let source = change.source.expect("a change sets columns from the source");
            arguments.push(argument(&table.metadata[index], &source.raw[table.positions[index]])?);
            names.push(crate::mysql::quote(&table.metadata[index].Name));
        }
        let target = crate::mysql_catalog::qualified(table.object);
        let statement = match change.original {
            None => format!("INSERT INTO {target} ({}) VALUES ({})", names.join(","), vec!["?"; names.len()].join(",")),
            Some(original) => {
                let mut predicates = Vec::with_capacity(table.primary.len());
                for &index in table.primary {
                    arguments.push(argument(&table.metadata[index], &original.raw[index])?);
                    predicates.push(format!("{}=?", crate::mysql::quote(&table.metadata[index].Name)));
                }
                match change.source {
                    None => format!("DELETE FROM {target} WHERE {}", predicates.join(" AND ")),
                    Some(_) => {
                        let assignments: Vec<String> = names.iter().map(|name| format!("{name}=?")).collect();
                        format!("UPDATE {target} SET {} WHERE {}", assignments.join(","), predicates.join(" AND "))
                    }
                }
            }
        };
        Ok((statement, arguments))
    }

    /// `checkNativeDataProtectedColumns` for MySQL: no update sets an indexed column, and no column changes on update.
    async fn check_protected(conn: &mut Conn, table: &Table<'_>, changes: &[Mutation<'_>]) -> Result<(), Stop> {
        let unsupported = issue("unsupported_target");
        let protected = crate::mysql_sql_write::protected_columns(conn, table.object, table.columns).await.map_err(|_| unsupported)?;
        for change in changes.iter().filter(|change| change.original.is_some()) {
            if change.columns.iter().any(|&index| protected.contains(&table.columns[index].name)) {
                return Err(unsupported);
            }
        }
        Ok(())
    }

    /// `verifyNativeTransferDelete` for MySQL: no foreign key in the global dictionary refers to the table.
    async fn verify_delete(conn: &mut Conn, object: &Object) -> Result<(), Stop> {
        match crate::mysql_data::has_inbound_foreign_key(conn, object).await {
            Ok(false) => Ok(()),
            Ok(true) => Err(issue("delete_dependencies")),
            Err(_) => Err(issue("delete_verification")),
        }
    }

    /// A failure outside the checks that name their own issue: `cancelled` once the budget is spent, else `failed`.
    fn failed(error: Error) -> Stop {
        if error == Error::Timeout { CANCELLED } else { issue("failed") }
    }

    /// `execNativeDataMutation` for MySQL: one row written, without a warning.
    async fn execute(conn: &mut Conn, statement: &str, arguments: &[Typed]) -> Result<(), Stop> {
        // database/sql prepares a statement with arguments and runs one without them as text.
        let written = if arguments.is_empty() {
            conn.exec(statement).await
        } else {
            match conn.prepare(statement).await {
                Ok(mut prepared) => {
                    let result = match conn.execute(&mut prepared, arguments).await {
                        Ok(rows) => rows.close().await,
                        Err(error) => Err(error),
                    };
                    let _ = conn.close_statement(prepared).await;
                    result
                }
                Err(error) => Err(error),
            }
        };
        match written {
            Err(Error::Timeout) => return Err(CANCELLED),
            Err(Error::Server { number, .. }) if denied(Some(number)) => return Err(issue("target_unavailable")),
            Err(_) => return Err(issue("conflict")),
            Ok(()) if conn.affected_rows() != 1 => return Err(issue("conflict")),
            Ok(()) => {}
        }
        let warnings = crate::mysql_catalog::row(conn, "SHOW COUNT(*) WARNINGS", &[])
            .await
            .map_err(|error| if error.interrupted() { CANCELLED } else { issue("failed") })?;
        match warnings.first().cloned().flatten().and_then(|count| count.parse::<u64>().ok()) {
            Some(0) => Ok(()),
            Some(_) => Err(issue("conflict")),
            None => Err(issue("failed")),
        }
    }

    /// The target's part of `runNativeDataTransfer` for MySQL.
    #[allow(clippy::too_many_arguments)]
    async fn on_target(
        conn: &mut Conn,
        target: &Source,
        object: &Object,
        input: &Input,
        keys: &HashSet<String>,
        source_columns: &[DataColumn],
        source_rows: &HashMap<String, Capture>,
        limits: Limits,
        committing: &Flag<bool>,
    ) -> Result<Vec<String>, Stop> {
        let review = input.review;
        begin(conn, review).await.map_err(|_| issue("target_unavailable"))?;
        // Oracle MySQL fences incoming foreign keys under the target's write lock; MariaDB cannot.
        if !review && input.rows.iter().any(|row| row.source_revision.is_none()) && !crate::mysql_data::delete_topology_lock_supported(conn).await {
            return Err(issue("delete_verification"));
        }
        let (_, metadata, _) = crate::mysql_sql_write::lock_target(conn, object, !review)
            .await
            .map_err(|error| issue(if denied(error.error.mysql_number()) { "target_unavailable" } else { "unsupported_target" }))?;
        let unavailable = inventory_issue("target_unavailable");
        let (catalog, key) = crate::mysql_data::inventory(conn, object, false).await.map_err(&unavailable)?;
        let (columns, primary) = data::data_columns(&catalog, &key, true).map_err(&unavailable)?;
        let layout = crate::mysql_data::layout(conn, target, object, &columns).await.map_err(&unavailable)?;
        if layout != input.target_layout {
            return Err(issue("conflict"));
        }
        let positions = positions(source_columns, &columns, &metadata)?;
        let lookup = lookup(conn, object, &columns, &primary, input, !review).await.map_err(&unavailable)?;
        let target_rows = capture(conn, &lookup, &columns, &primary, keys, true).await.map_err(&unavailable)?;
        let table = Table { object, columns: &columns, metadata: &metadata, positions: &positions, primary: &primary };
        let (changes, updates, deletes) = mutations(input, &table, source_rows, &target_rows)?;
        if updates {
            check_protected(conn, &table, &changes).await?;
        }
        if review {
            let mut statements = Vec::with_capacity(changes.len());
            let mut remaining = MAX_SQL_BYTES as isize;
            for change in &changes {
                let (statement, _) = mutation_sql(&table, change)?;
                remaining -= statement.len() as isize;
                if remaining < 0 {
                    return Err(issue("limit"));
                }
                statements.push(statement);
            }
            return Ok(statements);
        }
        // Checked keys, strict values and literal zeros in AUTO_INCREMENT columns, whatever the session had.
        conn.exec("SET SESSION foreign_key_checks=1, unique_checks=1").await.map_err(failed)?;
        conn.exec("SET SESSION sql_mode = CONCAT_WS(',',NULLIF(@@session.sql_mode,''),'STRICT_ALL_TABLES'), sql_notes = 1").await.map_err(failed)?;
        conn.exec("SET SESSION sql_mode=CONCAT_WS(',',NULLIF(@@session.sql_mode,''),'NO_AUTO_VALUE_ON_ZERO')").await.map_err(failed)?;
        // A policy that classifies endpoints needs nothing more: the write is scoped to the reviewed rows.
        policy_classified(target, &input.environment)?;
        if !deletes.is_empty() {
            verify_delete(conn, object).await?;
        }
        for change in &changes {
            let (statement, arguments) = mutation_sql(&table, change)?;
            execute(conn, &statement, &arguments).await?;
        }
        // Every selected postimage, including fields the database may have converted, before the commit.
        let written = capture(conn, &lookup, &columns, &primary, keys, false).await.map_err(&unavailable)?;
        for key in keys {
            let from = source_rows.get(key);
            let row = written.get(key);
            if from.is_some() != row.is_some() || row.zip(from).is_some_and(|(row, from)| row.revision != from.revision) {
                return Err(issue("conflict"));
            }
        }
        if !deletes.is_empty() {
            // The dependency inventory must still allow the deletion under this transaction's locks.
            verify_delete(conn, object).await?;
            read_source(input, &deletes, false, limits).await?;
        } else if input.indexed() {
            read_source(input, keys, false, limits).await?;
        }
        // `enforceClassifiedDatabaseCommit`: the policy once more.
        policy_classified(target, &input.environment)?;
        committing.set(true);
        match conn.exec("COMMIT").await {
            Ok(()) => Ok(Vec::new()),
            Err(Error::Server { state, .. })
                if matches!(state.as_str(), "40000" | "40001" | "40002" | "40P01") || state.len() == 5 && state.starts_with("23") =>
            {
                committing.set(false);
                Err(issue("conflict"))
            }
            Err(_) => Err(issue("commit_unconfirmed")),
        }
    }

    /// `native-data-transfer` into a MySQL table, after the policy and request checks. Go listens for SIGTERM only
    /// with an SSH hop on either side.
    pub(super) async fn run(target: &Source, object: &Object, input: &Input) -> Result<Receipt, Stop> {
        let ssh = |source: &Source| source.ssh_bastion.as_deref().is_some_and(|ssh| !ssh.is_empty());
        let limits = Limits { deadline: Instant::now() + BUDGET, sigterm: ssh(target) || ssh(&input.source) };
        let keys: HashSet<String> = input.rows.iter().map(Selection::identity).collect();
        let (source_columns, source_rows) = read_source(input, &keys, true, limits).await?;
        if crate::mysql::settings(target).is_err() {
            return Err(issue("target_unavailable"));
        }
        let committing = Flag::new(false);
        let result = crate::mysql::run_conn(target, budget(input.review), limits.deadline, limits.sigterm, async |conn: &mut Conn| {
            let result = on_target(conn, target, object, input, &keys, &source_columns, &source_rows, limits, &committing).await;
            if result.is_err() && !committing.get() {
                let _ = conn.exec("ROLLBACK").await;
            }
            result
        })
        .await
        .map_err(|stop| stop.on_side("target_unavailable"));
        match result {
            Ok(statements) => Ok(Receipt { rows: input.rows.len(), statements, identity_insert: false }),
            Err(CANCELLED) if committing.get() => Err(issue("commit_unconfirmed")),
            Err(stop) => Err(stop),
        }
    }
}

#[path = "sqlserver_transfer.rs"]
mod sqlserver;

impl From<crate::mysql::Error> for Stop {
    fn from(error: crate::mysql::Error) -> Self {
        if error == crate::mysql::Error::Timeout { CANCELLED } else { CONNECT_FAILED }
    }
}

impl crate::mysql::ConnFailure for Stop {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parameters_read_back_as_the_same_value() {
        assert_eq!(parameter("binary", Some(&[0, 0xab])), Some("\\x00ab".into()));
        assert_eq!(parameter("float", Some(&0.1f32.to_be_bytes())), Some("0.10000000149011612".into()));
        assert_eq!(parameter("float", Some(&(-0.0f64).to_be_bytes())), Some("-0".into()));
        assert_eq!(parameter("boolean", Some(&[1])), Some("true".into()));
        assert_eq!(parameter("text", Some(b"x")), Some("x".into()));
        assert_eq!(parameter("text", None), None);
    }

    #[test]
    fn sqlserver_transfers_name_tables_by_database_and_integer_keys() {
        let digest = "a".repeat(64);
        let input = |database: &str, rows: serde_json::Value| -> Input {
            serde_json::from_value(serde_json::json!({
                "source": {"engine": "sqlserver", "host": "db.example", "port": 1433, "database": database, "user": "u", "password": "p", "read_only": true},
                "object": {"schema": "dbo", "name": "t", "kind": "table"},
                "environment": "staging", "source_layout": digest, "target_layout": digest, "review": true, "rows": rows,
            }))
            .unwrap()
        };
        let target: Source = serde_json::from_value(serde_json::json!({
            "engine": "sqlserver", "host": "DB.example.", "port": 1433, "database": "sales", "user": "u", "password": "p", "read_only": true,
        }))
        .unwrap();
        let object = Object { schema: "dbo".into(), name: "t".into(), kind: "table".into() };
        let signed = serde_json::json!([{"signed_key": [1, 2], "source_revision": digest}]);
        // The same schema and table in another database of the server is another table; in the same database it is
        // the table itself.
        assert_eq!(validate(&target, Some(&object), &input("archive", signed.clone())), Ok(()));
        assert_eq!(validate(&target, Some(&object), &input("sales", signed)), Err(issue("invalid_request")));
        // Keys are integers only, as a scan and a probe read them.
        let uuid = serde_json::json!([{"typed_key": [{"uuid": "6f9619ff-8b86-d011-b42d-00c04fc964ff"}], "source_revision": digest}]);
        assert_eq!(validate(&target, Some(&object), &input("archive", uuid)), Err(issue("invalid_request")));
        let unsigned = serde_json::json!([{"typed_key": [{"unsigned": "1"}], "source_revision": digest}]);
        assert_eq!(validate(&target, Some(&object), &input("archive", unsigned)), Err(issue("invalid_request")));
    }
}
