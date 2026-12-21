//! `native-migration-review` and `native-migration-apply` (`native_migration_apply.go`, `native_migration_plan.go`):
//! add the columns a source namespace has at the end of existing tables in a target namespace, when the snapshots
//! prove that nothing else differs. The MySQL path is in [`crate::mysql_migration`].

use std::cell::Cell as Flag;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::browse::Object;
use crate::issue::Issue;
use crate::postgres::{self, Failure, Interrupts};
use crate::schema::{AppendProof, Snapshot, Table};
use crate::source::Source;

/// `operationTimeout` for both operations.
pub(crate) const BUDGET: Duration = Duration::from_secs(30);
/// `nativeMigrationStepLimit`.
const STEP_LIMIT: usize = 50;

/// The `native_migration` request field (`nativeMigrationRequest`).
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub(crate) source: Source,
    #[serde(default)]
    pub(crate) source_schema: String,
    #[serde(default)]
    pub(crate) target_schema: String,
    #[serde(default)]
    pub(crate) environment: String,
    #[serde(default)]
    pub(crate) steps: Vec<Step>,
    #[serde(default)]
    pub(crate) digest: String,
}

impl Input {
    /// Whether this program connects to the source as it does to the target.
    pub fn covered(&self) -> bool {
        match self.source.engine.as_str() {
            "postgres" | "mysql" => self.source.direct_tls(),
            "sqlserver" => crate::sqlserver::valid_direct_source(&self.source),
            _ => false,
        }
    }
}

/// One added column (`nativeMigrationStep`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    #[serde(default)]
    pub(crate) table: String,
    #[serde(default)]
    pub(crate) column: String,
    #[serde(default)]
    pub(crate) add_type: String,
    #[serde(default)]
    pub(crate) data_type: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub(crate) add_default: String,
    #[serde(default)]
    pub(crate) source_witness: String,
    #[serde(default)]
    pub(crate) target_witness: String,
}

/// A review's statements and digest, or the number of statements an apply ran (`nativeMigrationReceipt`).
#[derive(Debug, Serialize)]
pub struct Receipt {
    #[serde(skip_serializing_if = "String::is_empty")]
    pub(crate) digest: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) statements: Vec<String>,
    #[serde(skip_serializing_if = "is_zero")]
    pub(crate) applied: usize,
}

fn is_zero(count: &usize) -> bool {
    *count == 0
}

/// Why a review or apply stopped: a `native_migration_issue` code, or the policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    InvalidRequest,
    TargetUnavailable,
    SourceUnavailable,
    EventTriggers,
    Stale,
    LockUnavailable,
    UnsupportedPlan,
    /// MySQL: the grants cannot prove the table's definition, or do not allow the change.
    RequiresReviewPrivileges,
    Cancelled,
    CommitUnconfirmed,
    Failed,
    /// The managed write policy refused it.
    Denied,
}

impl Stop {
    fn code(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid_request",
            Self::TargetUnavailable => "target_unavailable",
            Self::SourceUnavailable => "source_unavailable",
            Self::EventTriggers => "event_triggers",
            Self::Stale => "stale",
            Self::LockUnavailable => "lock_unavailable",
            Self::UnsupportedPlan => "unsupported_plan",
            Self::RequiresReviewPrivileges => "requires_review_privileges",
            Self::Cancelled => "cancelled",
            Self::CommitUnconfirmed => "commit_unconfirmed",
            Self::Failed | Self::Denied => "failed",
        }
    }
}

impl Serialize for Stop {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut issue = serializer.serialize_struct("Issue", 1)?;
        issue.serialize_field("code", self.code())?;
        issue.end()
    }
}

impl From<Issue> for Stop {
    /// The budget or SIGTERM ending the work, or a connection that could not be made.
    fn from(issue: Issue) -> Self {
        match issue {
            Issue::Timeout | Issue::Cancelled => Self::Cancelled,
            _ => Self::TargetUnavailable,
        }
    }
}

impl Failure for Stop {
    fn interrupted(&self) -> bool {
        *self == Self::Cancelled
    }

    /// Go opens the transaction on a new connection and reads any failure there, its own timeouts included, as an
    /// unavailable target.
    fn connect_failed(_: Issue) -> Self {
        Self::TargetUnavailable
    }
}

/// `validNativePostgresMigrationName`.
pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 63 && !name.chars().any(char::is_control)
}

/// `validNativeTransferDigest`: 64 lowercase hex digits.
pub(crate) fn valid_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// `strings.EqualFold` for the names compared here.
pub(crate) fn equal_fold(left: &str, right: &str) -> bool {
    let mut left = left.chars();
    let mut right = right.chars();
    loop {
        match (left.next(), right.next()) {
            (None, None) => return true,
            (Some(a), Some(b)) if a == b => {}
            (Some(a), Some(b)) => {
                let folded = |c: char| (c.to_lowercase().collect::<String>(), c.to_uppercase().collect::<String>());
                let ((a_lower, a_upper), (b_lower, b_upper)) = (folded(a), folded(b));
                if a_lower != b_lower && a_upper != b_upper {
                    return false;
                }
            }
            _ => return false,
        }
    }
}

/// `sameNativeTransferTarget` for two namespaces of PostgreSQL connections.
pub(crate) fn same_target(a: &Source, first: &str, b: &Source, second: &str) -> bool {
    if first != second
        || a.port != b.port
        || !equal_fold(a.ssh_bastion.as_deref().unwrap_or_default(), b.ssh_bastion.as_deref().unwrap_or_default())
        || a.ssh_jumps.len() != b.ssh_jumps.len()
        || !a.ssh_jumps.iter().zip(&b.ssh_jumps).all(|(a, b)| equal_fold(a, b))
        || a.database != b.database
    {
        return false;
    }
    let trimmed = |host: &str| host.strip_suffix('.').unwrap_or(host).to_owned();
    if equal_fold(&trimmed(&a.host), &trimmed(&b.host)) {
        return true;
    }
    match (a.host.parse::<std::net::IpAddr>(), b.host.parse::<std::net::IpAddr>()) {
        (Ok(first), Ok(second)) => first.to_canonical() == second.to_canonical(),
        _ => false,
    }
}

/// `validNativeMigration` for a request with no other field. MySQL connections are told apart by server, not by
/// database, and their steps have rules of their own.
fn valid(apply: bool, target: &Source, input: &Input) -> bool {
    let mysql = target.engine == "mysql";
    let sqlserver = target.engine == "sqlserver";
    // SQL Server names are up to 128 characters; PostgreSQL and MySQL ones up to 63 bytes.
    let name = |name: &str| if sqlserver { crate::sqlserver::valid_identifier(name) } else { valid_name(name) };
    let same = if mysql {
        let mut source = input.source.clone();
        source.database.clone_from(&target.database);
        same_target(&source, &input.source_schema, target, &input.target_schema)
    } else {
        same_target(&input.source, &input.source_schema, target, &input.target_schema)
    };
    if target.read_only == apply
        || input.source.engine != target.engine
        || !input.source.read_only
        || !name(&input.source_schema)
        || !name(&input.target_schema)
        || (input.environment != "development" && input.environment != "staging")
        || (apply && !valid_digest(&input.digest) || !apply && !input.digest.is_empty())
        || input.steps.is_empty()
        || input.steps.len() > STEP_LIMIT
        || same
    {
        return false;
    }
    if mysql {
        return crate::mysql_migration::valid(target, input);
    }
    if sqlserver {
        return crate::sqlserver_migration::valid(target, input);
    }
    let mut seen = HashSet::new();
    input.steps.iter().all(|step| {
        valid_name(&step.table)
            && valid_name(&step.column)
            && valid_digest(&step.source_witness)
            && valid_digest(&step.target_witness)
            && !step.add_type.starts_with("sqlserver_")
            && !column_type(&step.add_type, &step.data_type).is_empty()
            && (step.add_default.is_empty() || crate::schema::signed_integer(&step.add_default, &step.add_type))
            && seen.insert((step.table.as_str(), step.column.as_str()))
    })
}

/// `mysqlAppendTypeNumber`: a decimal number in its canonical spelling within the bounds.
fn type_number(text: &str, lower: i64, upper: i64) -> Option<i64> {
    let number: i64 = text.parse().ok()?;
    (number >= lower && number <= upper && number.to_string() == text).then_some(number)
}

/// `nativeMigrationColumnType`: the type the added column is declared with, or "" for a tag and type that do not
/// match.
fn column_type(tag: &str, data_type: &str) -> String {
    let simple = match tag {
        "pg_boolean" => Some(("boolean", "bool")),
        "pg_smallint" => Some(("smallint", "int2")),
        "pg_integer" => Some(("integer", "int4")),
        "pg_bigint" => Some(("bigint", "int8")),
        "pg_real" => Some(("real", "float4")),
        "pg_double_precision" => Some(("double precision", "float8")),
        "pg_bytea" => Some(("bytea", "bytea")),
        "pg_date" => Some(("date", "date")),
        "pg_uuid" => Some(("uuid", "uuid")),
        "pg_json" => Some(("json", "json")),
        "pg_jsonb" => Some(("jsonb", "jsonb")),
        _ => None,
    };
    if let Some((spelling, name)) = simple {
        return if data_type == spelling { format!("pg_catalog.{name}") } else { String::new() };
    }
    if let Some(family) = tag.strip_prefix("sqlserver_") {
        return crate::sqlserver_migration::column_type(family, data_type).unwrap_or_default();
    }
    let arguments = |text: &str, prefix: &str| text.strip_prefix(prefix).and_then(|rest| rest.strip_suffix(')')).map(str::to_owned);
    match tag {
        "pg_numeric" => {
            if let Some(args) = arguments(data_type, "numeric(")
                && let Some((precision, scale)) = args.split_once(',')
                && let Some(precision) = type_number(precision, 1, 1000)
                && type_number(scale, 0, precision).is_some()
            {
                return format!("pg_catalog.numeric({args})");
            }
        }
        "pg_timestamp" | "pg_timestamptz" => {
            let (name, suffix) = if tag == "pg_timestamptz" { ("timestamptz", " with time zone") } else { ("timestamp", " without time zone") };
            let Some(spelling) = data_type.strip_suffix(suffix) else { return String::new() };
            if spelling == "timestamp" {
                return format!("pg_catalog.{name}");
            }
            if let Some(args) = arguments(spelling, "timestamp(")
                && type_number(&args, 0, 6).is_some()
            {
                return format!("pg_catalog.{name}({args})");
            }
        }
        _ => {}
    }
    String::new()
}

/// `nativeMigrationWitness`.
pub(crate) fn witness(proof: &AppendProof) -> String {
    let mut hash = Sha256::new();
    hash.update(b"codeyard-native-migration-append-v1");
    hash.update(proof.structure.as_bytes());
    for column in &proof.columns {
        hash.update(column.declaration.as_bytes());
    }
    hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `nativeMigrationComplete`.
pub(crate) fn complete(snapshot: &Snapshot) -> bool {
    snapshot.scope_complete == Some(true) && !snapshot.relationships_limited
}

/// `nativeMigrationTableMap`: the last table of each name.
pub(crate) fn tables(snapshot: &Snapshot) -> HashMap<&str, &Table> {
    snapshot.tables.iter().map(|table| (table.object.name.as_str(), table)).collect()
}

/// `nativeMigrationSameKeys`: the same foreign keys by name, with references into the table's own namespace
/// written without it.
fn same_keys(left: &Table, right: &Table) -> bool {
    let keys = |table: &Table| {
        let mut items = HashMap::new();
        for key in &table.foreign_keys {
            let mut key = key.clone();
            if key.target_schema == table.object.schema {
                key.target_schema.clear();
            }
            items.insert(key.name.clone(), key);
        }
        items
    };
    keys(left) == keys(right)
}

/// `nativeMigrationCompatibleObjects`.
pub(crate) fn compatible(want: &Table, got: &Table) -> bool {
    want.object.kind == got.object.kind && got.limitations.is_empty() && want.limitations.is_empty() && same_keys(want, got)
}

/// `nativeMigrationTableEqual`.
fn table_equal(want: &Table, got: &Table) -> bool {
    want.columns == got.columns && want.facets == got.facets && want.migration_append == got.migration_append && want.migration_indexes == got.migration_indexes
}

/// `nativeMigrationPostimage`: every touched table of the target now matches the source.
pub(crate) fn postimage(source: &Snapshot, target: &Snapshot, touched: &[String]) -> bool {
    if !complete(source) || !complete(target) {
        return false;
    }
    let (desired, current) = (tables(source), tables(target));
    touched.iter().all(|name| match (desired.get(name.as_str()), current.get(name.as_str())) {
        (Some(want), Some(got)) => compatible(want, got) && table_equal(want, got),
        _ => false,
    })
}

/// `nativeMigrationAdditions`: the columns the source table has after the target's, when nothing else differs.
pub(crate) fn additions(want: &Table, got: &Table) -> Result<Vec<Step>, Stop> {
    let n = got.columns.len();
    let (Some(a), Some(b)) = (want.migration_append.as_ref(), got.migration_append.as_ref()) else { return Err(Stop::UnsupportedPlan) };
    if want.object.kind != "table"
        || want.columns.len() <= n
        || want.columns[..n] != got.columns[..]
        || a.structure != b.structure
        || a.columns.len() != want.columns.len()
        || b.columns.len() != n
        || a.columns[..n].iter().zip(&b.columns).any(|(a, b)| a.name != b.name || a.declaration != b.declaration)
    {
        return Err(Stop::UnsupportedPlan);
    }
    let mut facets = want.facets.clone();
    let (source_witness, target_witness) = (witness(a), witness(b));
    let mut steps = Vec::with_capacity(want.columns.len() - n);
    for (proof, column) in a.columns[n..].iter().zip(&want.columns[n..]) {
        let step = Step {
            table: want.object.name.clone(),
            column: column.name.clone(),
            add_type: proof.add_type.clone(),
            data_type: column.data_type.clone(),
            add_default: proof.add_default.clone(),
            source_witness: source_witness.clone(),
            target_witness: target_witness.clone(),
        };
        if proof.name != column.name || column_type(&step.add_type, &step.data_type).is_empty() || column.primary_key != 0 {
            return Err(Stop::UnsupportedPlan);
        }
        if !proof.add_default_constraint.is_empty() {
            let key = format!("constraint {}", proof.add_default_constraint);
            if proof.add_default.is_empty() || facets.get(&key).is_none_or(String::is_empty) {
                return Err(Stop::UnsupportedPlan);
            }
            facets.remove(&key);
        }
        if !step.add_default.is_empty() {
            if column.nullable || column.default.as_deref().is_none_or(|default| crate::schema::signed_default(default, &step.add_type) != step.add_default) {
                return Err(Stop::UnsupportedPlan);
            }
        } else if !column.nullable || column.default.is_some() {
            return Err(Stop::UnsupportedPlan);
        }
        steps.push(step);
    }
    if facets != got.facets {
        return Err(Stop::UnsupportedPlan);
    }
    Ok(steps)
}

/// `planNativeMigration`: the statements of the submitted steps, which must be exactly the additions the snapshots
/// prove, table by table in byte order.
fn plan(source: &Snapshot, target: &Snapshot, submitted: &[Step], touched: &[String]) -> Result<Vec<String>, Stop> {
    if !complete(source) || !complete(target) {
        return Err(Stop::UnsupportedPlan);
    }
    let (desired, current) = (tables(source), tables(target));
    let mut statements = Vec::with_capacity(submitted.len());
    for name in touched {
        let (Some(want), Some(got)) = (desired.get(name.as_str()), current.get(name.as_str())) else { return Err(Stop::Stale) };
        if !compatible(want, got) {
            return Err(Stop::UnsupportedPlan);
        }
        let steps = additions(want, got)?;
        let offset = statements.len();
        if steps.len() > submitted.len() - offset || steps[..] != submitted[offset..offset + steps.len()] {
            return Err(Stop::Stale);
        }
        let table = crate::data::qualified(&Object { schema: target.schema_name.clone(), name: name.clone(), kind: String::new() });
        for step in steps {
            let attributes = if step.add_default.is_empty() { String::new() } else { format!(" NOT NULL DEFAULT {}", step.add_default) };
            statements.push(format!(
                "ALTER TABLE ONLY {table} ADD COLUMN {} {}{attributes};",
                crate::data::quote(&step.column),
                column_type(&step.add_type, &step.data_type)
            ));
        }
    }
    if statements.len() != submitted.len() {
        return Err(Stop::Stale);
    }
    Ok(statements)
}

/// The catalog identity of a target table (`nativeMigrationTarget`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[allow(non_snake_case)]
struct Identity {
    Database: String,
    Namespace: String,
    Relation: String,
}

/// A connection as Go encodes `source`, without its password.
#[derive(Serialize)]
pub(crate) struct DigestSource<'a> {
    #[serde(skip_serializing_if = "str::is_empty")]
    ssh_bastion: &'a str,
    /// Only with jump hosts, so a digest without them is Go's.
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    ssh_jumps: &'a [String],
    engine: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    host: &'a str,
    #[serde(skip_serializing_if = "is_zero_port")]
    port: u16,
    #[serde(skip_serializing_if = "str::is_empty")]
    database: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    user: &'a str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    local_plaintext: bool,
    #[serde(skip_serializing_if = "str::is_empty")]
    ca_certificate_pem: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    client_certificate_pem: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub(crate) client_private_key_pem: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    mysql_session_time_zone: &'a str,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    read_only: bool,
}

fn is_zero_port(port: &u16) -> bool {
    *port == 0
}

impl<'a> DigestSource<'a> {
    pub(crate) fn of(source: &'a Source, read_only: bool) -> Self {
        Self {
            ssh_bastion: source.ssh_bastion.as_deref().unwrap_or_default(),
            ssh_jumps: &source.ssh_jumps,
            engine: &source.engine,
            host: &source.host,
            port: source.port,
            database: &source.database,
            user: &source.user,
            local_plaintext: source.local_plaintext == Some(true),
            ca_certificate_pem: source.ca_certificate_pem.as_deref().unwrap_or_default(),
            client_certificate_pem: source.client_certificate_pem.as_deref().unwrap_or_default(),
            client_private_key_pem: source.client_private_key_pem.as_deref().unwrap_or_default(),
            mysql_session_time_zone: source.session_time_zone(),
            read_only,
        }
    }
}

/// The digest that binds a reviewed batch to the table objects and both connection routes.
fn digest(target: &Source, input: &Input, statements: &[String], identities: &BTreeMap<String, Identity>) -> Result<String, Stop> {
    #[derive(Serialize)]
    #[allow(non_snake_case)]
    struct Review<'a> {
        Version: i64,
        Source: DigestSource<'a>,
        Target: DigestSource<'a>,
        SourceSchema: &'a str,
        TargetSchema: &'a str,
        Environment: &'a str,
        Steps: &'a [Step],
        Statements: &'a [String],
        Targets: &'a BTreeMap<String, Identity>,
    }
    crate::schema::go_hash(&Review {
        Version: 1,
        Source: DigestSource::of(&input.source, input.source.read_only),
        Target: DigestSource::of(target, false),
        SourceSchema: &input.source_schema,
        TargetSchema: &input.target_schema,
        Environment: &input.environment,
        Steps: &input.steps,
        Statements: statements,
        Targets: identities,
    })
    .map_err(|_| Stop::Failed)
}

/// `checkDatabaseWritePolicy` for a migration: unreadable policy files, or a policy that does not allow the target
/// in this environment, refuse it.
pub(crate) fn policy_allows(target: &Source, environment: &str) -> Result<(), Stop> {
    let policy = crate::policy::current().map_err(|_| Stop::Denied)?;
    let ssh = target.ssh_bastion.as_deref().unwrap_or_default();
    if policy.allows(&target.engine, &target.host, target.port, &target.database, ssh, &target.ssh_jumps, environment) { Ok(()) } else { Err(Stop::Denied) }
}

fn sqlstate(error: &tokio_postgres::Error) -> Option<&str> {
    error.as_db_error().map(|server| server.code().code())
}

/// `nativeMigrationLockError`.
fn lock_error(error: tokio_postgres::Error) -> Stop {
    match sqlstate(&error) {
        Some("55P03" | "40P01") => Stop::LockUnavailable,
        Some("42501") => Stop::TargetUnavailable,
        Some("42P01" | "3F000" | "42701") => Stop::Stale,
        _ => Stop::Failed,
    }
}

/// `nativeImportKnownConflict`: a commit the server certainly rolled back.
fn known_conflict(error: &tokio_postgres::Error) -> bool {
    sqlstate(error).is_some_and(|code| matches!(code, "40000" | "40001" | "40002" | "40P01") || code.len() == 5 && code.starts_with("23"))
}

/// `nativeMigrationIdentity`: `None` when no table of that name is owned by a role of the session.
async fn identity(client: &tokio_postgres::Client, schema: &str, table: &str) -> Result<Option<Identity>, tokio_postgres::Error> {
    let rows = client
        .query(
            "SELECT d.oid::text,n.oid::text,c.oid::text
  FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
  JOIN pg_catalog.pg_database d ON d.datname=pg_catalog.current_database()
  WHERE c.relkind='r' AND pg_catalog.pg_has_role(c.relowner,'USAGE')
   AND n.nspname::text COLLATE pg_catalog.\"C\"=$1 AND c.relname::text COLLATE pg_catalog.\"C\"=$2",
            &[&schema, &table],
        )
        .await?;
    let Some(row) = rows.first() else { return Ok(None) };
    Ok(Some(Identity { Database: row.try_get(0)?, Namespace: row.try_get(1)?, Relation: row.try_get(2)? }))
}

/// `nativeMigrationNoEventTriggers`, except the triggers the TimescaleDB extension installs: a trigger counts as
/// TimescaleDB's only when the trigger and the function it runs are both members of the `timescaledb` extension, which
/// only that extension's owner can arrange. Every other enabled trigger still stops the migration.
async fn no_event_triggers(client: &tokio_postgres::Client) -> Result<(), Stop> {
    let clear = client
        .query_one(
            "SELECT NOT EXISTS (SELECT 1 FROM pg_catalog.pg_event_trigger t WHERE t.evtenabled<>'D'
   AND NOT (EXISTS (SELECT 1 FROM pg_catalog.pg_depend d JOIN pg_catalog.pg_extension e ON e.oid=d.refobjid
      WHERE d.classid='pg_catalog.pg_event_trigger'::pg_catalog.regclass AND d.objid=t.oid
       AND d.refclassid='pg_catalog.pg_extension'::pg_catalog.regclass AND d.deptype='e' AND e.extname='timescaledb')
    AND EXISTS (SELECT 1 FROM pg_catalog.pg_depend d JOIN pg_catalog.pg_extension e ON e.oid=d.refobjid
      WHERE d.classid='pg_catalog.pg_proc'::pg_catalog.regclass AND d.objid=t.evtfoid
       AND d.refclassid='pg_catalog.pg_extension'::pg_catalog.regclass AND d.deptype='e' AND e.extname='timescaledb')))",
            &[],
        )
        .await
        .ok()
        .and_then(|row| row.try_get::<_, bool>(0).ok());
    if clear == Some(true) { Ok(()) } else { Err(Stop::EventTriggers) }
}

/// `readNativeSchemaSnapshot` on the source connection, in its own read-only transaction.
async fn source_snapshot(source: &Source, schema: &str) -> Result<Snapshot, Stop> {
    if postgres::settings(source).is_err() {
        return Err(Stop::SourceUnavailable);
    }
    let snapshot = postgres::with_session_interrupts(source, BUDGET, Interrupts { sigterm: true, cancel: true }, async |session| {
        let client = &session.client;
        client.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await.map_err(|_| Stop::SourceUnavailable)?;
        let snapshot = crate::schema::snapshot_in_transaction(client, schema).await.map_err(|_| Stop::SourceUnavailable);
        let _ = client.batch_execute("ROLLBACK").await;
        snapshot
    })
    .await;
    snapshot.map_err(|stop| if stop == Stop::Cancelled { stop } else { Stop::SourceUnavailable })
}

/// `runNativeMigration` for PostgreSQL, on the target connection.
async fn migrate(client: &tokio_postgres::Client, apply: bool, target: &Source, input: &Input, committing: &Flag<bool>) -> Result<Receipt, Stop> {
    let begin = if apply { "BEGIN ISOLATION LEVEL READ COMMITTED" } else { "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY" };
    client.batch_execute(begin).await.map_err(|_| Stop::TargetUnavailable)?;
    client.batch_execute("SET LOCAL search_path TO pg_catalog").await.map_err(|_| Stop::TargetUnavailable)?;
    no_event_triggers(client).await?;
    if apply {
        client.batch_execute("SET LOCAL lock_timeout = '2s'").await.map_err(|_| Stop::Failed)?;
    }
    let mut touched: Vec<String> = input.steps.iter().map(|step| step.table.clone()).collect();
    touched.sort();
    touched.dedup();
    let schema = &input.target_schema;
    let mut identities = BTreeMap::new();
    for table in &touched {
        let found = match identity(client, schema, table).await {
            Ok(Some(found)) => found,
            Ok(None) if apply => return Err(Stop::Stale),
            _ => return Err(Stop::TargetUnavailable),
        };
        if apply {
            let relation = crate::data::qualified(&Object { schema: schema.clone(), name: table.clone(), kind: String::new() });
            client.batch_execute(&format!("LOCK TABLE ONLY {relation} IN ACCESS EXCLUSIVE MODE")).await.map_err(lock_error)?;
            if !matches!(identity(client, schema, table).await, Ok(Some(fresh)) if fresh == found) {
                return Err(Stop::Stale);
            }
        }
        identities.insert(table.clone(), found);
    }
    let desired = source_snapshot(&input.source, &input.source_schema).await?;
    let current = crate::schema::snapshot_in_transaction(client, schema).await.map_err(|_| Stop::TargetUnavailable)?;
    let statements = match plan(&desired, &current, &input.steps, &touched) {
        Ok(statements) => statements,
        Err(_) if apply => return Err(Stop::Stale),
        Err(stop) => return Err(stop),
    };
    let digest = digest(target, input, &statements, &identities)?;
    if !apply {
        let _ = client.batch_execute("ROLLBACK").await;
        return Ok(Receipt { digest, statements, applied: 0 });
    }
    if digest != input.digest {
        return Err(Stop::Stale);
    }
    policy_allows(target, &input.environment)?;
    client.batch_execute("SET LOCAL search_path TO pg_catalog").await.map_err(|_| Stop::Failed)?;
    for statement in &statements {
        // Never disable administrator-installed DDL hooks.
        no_event_triggers(client).await?;
        client.batch_execute(statement).await.map_err(lock_error)?;
    }
    // The expected postimage and the original table identities protect against a namespace renamed or recreated
    // during the operation.
    let after = crate::schema::snapshot_in_transaction(client, schema).await;
    if !after.is_ok_and(|after| postimage(&desired, &after, &touched)) {
        return Err(Stop::Stale);
    }
    for table in &touched {
        if !matches!(identity(client, schema, table).await, Ok(Some(fresh)) if Some(&fresh) == identities.get(table)) {
            return Err(Stop::Stale);
        }
    }
    policy_allows(target, &input.environment)?;
    committing.set(true);
    match client.batch_execute("COMMIT").await {
        Ok(()) => Ok(Receipt { digest: String::new(), statements: Vec::new(), applied: statements.len() }),
        Err(error) if known_conflict(&error) => Err(Stop::Stale),
        Err(_) => Err(Stop::CommitUnconfirmed),
    }
}

/// `executeNativeMigration` for a PostgreSQL target and source: the request checks, the policy, then the review or
/// apply. SIGTERM cancels either, as the Go build installs its handler for every migration.
pub async fn run(apply: bool, target: &Source, input: Option<&Input>) -> Result<Receipt, Stop> {
    let Some(input) = input.filter(|input| valid(apply, target, input)) else { return Err(Stop::InvalidRequest) };
    // A SQL Server migration is granted as its writes are: only by an exact rule of a classifying machine policy.
    if target.engine == "sqlserver" {
        if !crate::policy::sqlserver_row_write(target, &input.environment) {
            return Err(Stop::Denied);
        }
        return crate::sqlserver_migration::run(apply, target, input).await;
    }
    policy_allows(target, &input.environment)?;
    if target.engine == "mysql" {
        return crate::mysql_migration::run(apply, target, input).await;
    }
    if postgres::settings(target).is_err() {
        return Err(Stop::TargetUnavailable);
    }
    let committing = Flag::new(false);
    let interrupts = Interrupts { sigterm: true, cancel: !apply };
    let result =
        postgres::with_session_interrupts(target, BUDGET, interrupts, async |session| migrate(&session.client, apply, target, input, &committing).await).await;
    match result {
        Err(Stop::Cancelled) if committing.get() => Err(Stop::CommitUnconfirmed),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Jump hosts are part of the connection: without them the encoded source is byte for byte the one before
    /// chains existed; with them it names them after the bastion, and the chain decides whether two connections
    /// reach one database, in order and with the bastion's case rule.
    #[test]
    fn jump_hosts_are_part_of_the_connection() {
        let source = |route: serde_json::Value| {
            let mut source = serde_json::json!({"engine": "postgres", "host": "db", "port": 5432, "database": "app", "user": "u", "password": "p"});
            for (key, value) in route.as_object().unwrap() {
                source[key] = value.clone();
            }
            serde_json::from_value::<Source>(source).unwrap()
        };
        let bastion = source(serde_json::json!({"ssh_bastion": "edge"}));
        assert_eq!(
            serde_json::to_string(&DigestSource::of(&bastion, true)).unwrap(),
            r#"{"ssh_bastion":"edge","engine":"postgres","host":"db","port":5432,"database":"app","user":"u","read_only":true}"#
        );
        assert_eq!(
            serde_json::to_string(&crate::data::LayoutSource::of(&bastion, true)).unwrap(),
            r#"{"ssh_bastion":"edge","engine":"postgres","host":"db","port":5432,"database":"app","user":"u","read_only":true}"#
        );
        let chain = source(serde_json::json!({"ssh_bastion": "edge", "ssh_jumps": ["a", "b"]}));
        assert_eq!(
            serde_json::to_string(&DigestSource::of(&chain, true)).unwrap(),
            r#"{"ssh_bastion":"edge","ssh_jumps":["a","b"],"engine":"postgres","host":"db","port":5432,"database":"app","user":"u","read_only":true}"#
        );
        assert_eq!(
            serde_json::to_string(&crate::data::LayoutSource::of(&chain, true)).unwrap(),
            r#"{"ssh_bastion":"edge","ssh_jumps":["a","b"],"engine":"postgres","host":"db","port":5432,"database":"app","user":"u","read_only":true}"#
        );
        assert!(same_target(&chain, "s", &source(serde_json::json!({"ssh_bastion": "EDGE", "ssh_jumps": ["A", "b"]})), "s"));
        assert!(!same_target(&chain, "s", &bastion, "s"));
        assert!(!same_target(&chain, "s", &source(serde_json::json!({"ssh_bastion": "edge", "ssh_jumps": ["b", "a"]})), "s"));
        assert!(!same_target(&chain, "s", &source(serde_json::json!({"ssh_bastion": "edge", "ssh_jumps": ["a"]})), "s"));
    }

    #[test]
    fn column_types_follow_go() {
        assert_eq!(column_type("pg_integer", "integer"), "pg_catalog.int4");
        assert_eq!(column_type("pg_integer", "bigint"), "");
        assert_eq!(column_type("pg_numeric", "numeric(10,2)"), "pg_catalog.numeric(10,2)");
        assert_eq!(column_type("pg_numeric", "numeric(10,11)"), "");
        assert_eq!(column_type("pg_numeric", "numeric(01,0)"), "");
        assert_eq!(column_type("pg_numeric", "numeric(1001,0)"), "");
        assert_eq!(column_type("pg_numeric", "numeric(+5,0)"), "");
        assert_eq!(column_type("pg_numeric", "numeric"), "");
        assert_eq!(column_type("pg_timestamp", "timestamp without time zone"), "pg_catalog.timestamp");
        assert_eq!(column_type("pg_timestamptz", "timestamp(3) with time zone"), "pg_catalog.timestamptz(3)");
        assert_eq!(column_type("pg_timestamptz", "timestamp(7) with time zone"), "");
        assert_eq!(column_type("pg_timestamp", "timestamp(3) with time zone"), "");
        assert_eq!(column_type("pg_text", "text"), "");
    }

    #[test]
    fn targets_compare_as_in_go() {
        let source = |host: &str, port: u16| {
            let mut source: Source = serde_json::from_str(r#"{"engine":"postgres"}"#).unwrap();
            (source.host, source.port) = (host.into(), port);
            source
        };
        assert!(same_target(&source("DB.example.", 5432), "a", &source("db.example", 5432), "a"));
        assert!(!same_target(&source("db.example", 5432), "a", &source("db.example", 5432), "b"));
        assert!(!same_target(&source("db.example", 5432), "a", &source("db.example", 5433), "a"));
        assert!(same_target(&source("::ffff:127.0.0.1", 1), "a", &source("127.0.0.1", 1), "a"));
        assert!(!same_target(&source("127.0.0.1", 1), "a", &source("127.0.0.2", 1), "a"));
        assert!(equal_fold("ς", "Σ") && equal_fold("K", "\u{212a}") && !equal_fold("a", "ab"));
    }

    #[test]
    fn digests_are_lowercase_hex() {
        assert!(valid_digest(&"a".repeat(64)) && !valid_digest(&"A".repeat(64)) && !valid_digest(&"g".repeat(64)) && !valid_digest(&"a".repeat(63)));
    }

    /// Pinned while the Go build still matched it byte for byte in the live tests.
    #[test]
    fn the_review_digest_is_pinned() {
        let target: Source = serde_json::from_value(serde_json::json!({
            "engine": "postgres", "host": "target.example.com", "port": 5433, "database": "app", "user": "migrator",
            "password": "secret", "ca_certificate_pem": "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n",
        }))
        .unwrap();
        let input: Input = serde_json::from_value(serde_json::json!({
            "source": {
                "engine": "postgres", "host": "source.example.com", "port": 5432, "database": "app", "user": "reader",
                "password": "secret", "read_only": true,
                "ca_certificate_pem": "-----BEGIN CERTIFICATE-----\nMIIC\n-----END CERTIFICATE-----\n",
            },
            "source_schema": "şema", "target_schema": "şema", "environment": "production",
            "steps": [{
                "table": "tablö", "column": "isim", "add_type": "column", "data_type": "text", "add_default": "'x'",
                "source_witness": "a".repeat(64), "target_witness": "b".repeat(64),
            }],
        }))
        .unwrap();
        let statements = ["ALTER TABLE \"şema\".\"tablö\" ADD COLUMN \"isim\" text DEFAULT 'x';".to_owned()];
        let identities = BTreeMap::from([("tablö".to_owned(), Identity { Database: "16384".into(), Namespace: "2200".into(), Relation: "16385".into() })]);
        assert_eq!(digest(&target, &input, &statements, &identities).unwrap(), "05ff10115ce1b8a81aaaa5bdecfe40026ae42640c56bd8d07b65e1f750bc7818");
    }
}
