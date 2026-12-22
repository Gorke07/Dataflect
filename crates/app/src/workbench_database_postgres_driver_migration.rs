//! Review and apply typed, append-only server migrations.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use database::QueryCancellation;
use serde::{Deserialize, Serialize, Serializer};

use super::super::schema_migration_preview::{postgres_column_script, quote_identifier};
use super::schema::AppendType;
use super::{Endpoint, Engine, MAX_CA_BYTES, ProbeError, Request, Source, WriteEnvironment, driver_path, run_with_driver, run_with_driver_tracked};

const REVIEW_OPERATION: &str = "native-migration-review";
const APPLY_OPERATION: &str = "native-migration-apply";
const MAX_IDENTIFIER_BYTES: usize = 63;
const RESPONSE_BYTES: u64 = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(35);

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub(in super::super) struct MigrationStep {
    pub(in super::super) table: String,
    pub(in super::super) column: String,
    #[serde(serialize_with = "serialize_add_type")]
    pub(in super::super) add_type: AppendType,
    pub(in super::super) data_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in super::super) add_default: Option<String>,
    pub(in super::super) source_witness: String,
    pub(in super::super) target_witness: String,
}

fn serialize_add_type<S: Serializer>(kind: &AppendType, serializer: S) -> Result<S::Ok, S::Error> {
    if *kind == AppendType::MysqlInteger { serializer.serialize_str("int") } else { kind.serialize(serializer) }
}

impl MigrationStep {
    pub(in super::super) const MAX_STEPS: usize = 50;

    pub(in super::super) fn valid_count(count: usize) -> bool {
        (1..=Self::MAX_STEPS).contains(&count)
    }

    pub(in super::super) fn valid_batch(engine: Engine, steps: &[Self]) -> bool {
        if !Self::valid_count(steps.len()) {
            return false;
        }
        match engine {
            Engine::Postgres => {
                let mut names = BTreeSet::new();
                steps.iter().all(|step| names.insert((&step.table, &step.column)))
            }
            Engine::Mysql => {
                let first = &steps[0];
                let mut columns = BTreeSet::new();
                steps.iter().all(|step| {
                    step.table == first.table
                        && step.source_witness == first.source_witness
                        && step.target_witness == first.target_witness
                        && columns.insert(step.column.to_lowercase())
                })
            }
            Engine::SqlServer => {
                // The driver plans the touched tables in byte order and each table's columns in append order, and
                // names a column once per table regardless of case.
                let mut columns = BTreeSet::new();
                steps.windows(2).all(|pair| pair[0].table <= pair[1].table)
                    && steps.iter().all(|step| step.add_default.is_none() && columns.insert((step.table.to_lowercase(), step.column.to_lowercase())))
            }
            // CockroachDB, ClickHouse, DuckDB and Redis have no migrations: their companion paths refuse them.
            Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => false,
        }
    }

    pub(in super::super) fn mysql_instant_statement(steps: &[Self], schema: &str) -> Option<String> {
        let first = steps.first()?;
        if !Self::valid_batch(Engine::Mysql, steps) || !mysql_dictionary_name(schema) || !mysql_dictionary_name(&first.table) {
            return None;
        }
        let schema = migration_identifier(Engine::Mysql, schema)?;
        let table = migration_identifier(Engine::Mysql, &first.table)?;
        let mut sql = format!("ALTER TABLE {schema}.{table} ");
        for step in steps {
            if step.add_type != AppendType::MysqlInteger
                || step.data_type != "int"
                || step.add_default.is_some()
                || !valid_digest(&step.source_witness)
                || !valid_digest(&step.target_witness)
            {
                return None;
            }
            let column = migration_identifier(Engine::Mysql, &step.column)?;
            sql.push_str(&format!("ADD COLUMN {column} INT NULL DEFAULT NULL, "));
        }
        sql.push_str("ALGORITHM=INSTANT;");
        Some(sql)
    }

    pub(in super::super) fn sql(&self, engine: Engine, schema: &str) -> Option<String> {
        if engine == Engine::Mysql {
            return Self::mysql_instant_statement(std::slice::from_ref(self), schema);
        }
        if !valid_digest(&self.source_witness) || !valid_digest(&self.target_witness) {
            return None;
        }
        let schema = migration_identifier(engine, schema)?;
        let table = migration_identifier(engine, &self.table)?;
        let column = migration_identifier(engine, &self.column)?;
        if engine == Engine::SqlServer {
            // The driver declares the catalog spelling, which must already be the canonical one.
            let kind = self.add_type.sql_for(Engine::SqlServer, &self.data_type).filter(|kind| *kind == self.data_type)?;
            return self.add_default.is_none().then(|| format!("ALTER TABLE {schema}.{table} ADD {column} {kind} NULL;"));
        }
        let kind = self.add_type.sql_for(Engine::Postgres, &self.data_type)?;
        let mut sql = format!("ALTER TABLE ONLY {schema}.{table} ADD COLUMN {column} {kind}");
        if let Some(default) = &self.add_default {
            let value: i64 = default.parse().ok()?;
            if *default != value.to_string() || !self.add_type.accepts_signed_integer(Engine::Postgres, value) {
                return None;
            }
            sql.push_str(&format!(" NOT NULL DEFAULT {value}"));
        }
        sql.push(';');
        Some(sql)
    }
}

#[derive(Clone, Copy)]
pub(in super::super) struct MigrationEndpoint<'a> {
    pub(in super::super) endpoint: &'a Endpoint,
    pub(in super::super) password: &'a str,
    pub(in super::super) ca: Option<&'a str>,
    pub(in super::super) schema: &'a str,
}

struct Scope {
    endpoint: Endpoint,
    ca: Option<String>,
    schema: String,
}

impl Scope {
    fn capture(peer: MigrationEndpoint<'_>) -> Self {
        Self { endpoint: peer.endpoint.clone(), ca: peer.ca.map(str::to_owned), schema: peer.schema.to_owned() }
    }

    fn matches(&self, peer: MigrationEndpoint<'_>) -> bool {
        self.endpoint == *peer.endpoint && self.ca.as_deref() == peer.ca && self.schema == peer.schema
    }
}

/// Exact typed instructions and SQL verified in the review receipt, without login secrets.
pub(in super::super) struct ReviewedMigration {
    source: Scope,
    target: Scope,
    environment: WriteEnvironment,
    steps: Vec<MigrationStep>,
    digest: String,
    sql: String,
    started: AtomicBool,
}

impl ReviewedMigration {
    pub(in super::super) fn sql(&self) -> &str {
        &self.sql
    }

    pub(in super::super) fn change_count(&self) -> usize {
        self.steps.len()
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(in super::super) enum MigrationReviewError {
    Driver(ProbeError),
    Issue(MigrationIssue),
}

impl From<ProbeError> for MigrationReviewError {
    fn from(error: ProbeError) -> Self {
        Self::Driver(error)
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(in super::super) enum MigrationApplyError {
    NotStarted(ProbeError),
    Conflict,
    Rejected(MigrationIssue),
    OutcomeUnknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(in super::super) enum MigrationIssue {
    InvalidRequest,
    UnsupportedPlan,
    SourceUnavailable,
    TargetUnavailable,
    Stale,
    LockUnavailable,
    EventTriggers,
    RequiresReviewPrivileges,
    Cancelled,
    Failed,
    CommitUnconfirmed,
}

#[derive(Serialize)]
pub(super) struct Payload<'a> {
    source: Source<'a>,
    source_schema: &'a str,
    target_schema: &'a str,
    environment: WriteEnvironment,
    steps: &'a [MigrationStep],
    #[serde(skip_serializing_if = "Option::is_none")]
    digest: Option<&'a str>,
}

impl<'a> Payload<'a> {
    pub(super) fn source(&self) -> &Source<'a> {
        &self.source
    }
}

pub(in super::super) fn review_migration(
    source: MigrationEndpoint<'_>,
    target: MigrationEndpoint<'_>,
    environment: WriteEnvironment,
    steps: &[MigrationStep],
    cancellation: &QueryCancellation,
) -> Result<ReviewedMigration, MigrationReviewError> {
    if cancellation.is_cancelled() {
        return Err(ProbeError::Cancelled.into());
    }
    let engine = target.endpoint.engine;
    if matches!(engine, Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb) {
        return Err(ProbeError::Rejected.into());
    }
    let expected = expected_statements(engine, steps, target.schema)?;
    let request = request(source, target, environment, steps, None)?;
    let reply = run_with_driver(&driver_path()?, request, cancellation, TIMEOUT, RESPONSE_BYTES)?;
    if cancellation.is_cancelled() {
        return Err(ProbeError::Cancelled.into());
    }
    let digest = parse_review(&reply, &expected)?;
    Ok(ReviewedMigration {
        source: Scope::capture(source),
        target: Scope::capture(target),
        environment,
        steps: steps.to_vec(),
        digest,
        sql: match engine {
            Engine::Postgres => postgres_column_script(&expected),
            Engine::Mysql | Engine::SqlServer | Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => {
                expected.join("\n")
            }
        },
        started: AtomicBool::new(false),
    })
}

pub(in super::super) fn apply_migration(
    source: MigrationEndpoint<'_>,
    target: MigrationEndpoint<'_>,
    environment: WriteEnvironment,
    review: &ReviewedMigration,
    cancellation: &QueryCancellation,
) -> Result<usize, MigrationApplyError> {
    let not_started = MigrationApplyError::NotStarted;
    if cancellation.is_cancelled() {
        return Err(not_started(ProbeError::Cancelled));
    }
    if !review.source.matches(source) || !review.target.matches(target) || review.environment != environment {
        return Err(not_started(ProbeError::Rejected));
    }
    let apply = request(source, target, environment, &review.steps, Some(&review.digest)).map_err(not_started)?;
    let path = driver_path().map_err(not_started)?;
    if cancellation.is_cancelled() {
        return Err(not_started(ProbeError::Cancelled));
    }
    if review.started.swap(true, Ordering::Relaxed) {
        return Err(not_started(ProbeError::Rejected));
    }
    let result = run_with_driver_tracked(&path, apply, cancellation, TIMEOUT, RESPONSE_BYTES)
        .map_err(|error| error.not_started().map_or(MigrationApplyError::OutcomeUnknown, not_started))
        .and_then(|reply| parse_apply(&reply, review.change_count()));
    if matches!(result, Err(MigrationApplyError::NotStarted(_))) {
        review.started.store(false, Ordering::Relaxed);
    }
    result
}

fn request<'a>(
    source: MigrationEndpoint<'a>,
    target: MigrationEndpoint<'a>,
    environment: WriteEnvironment,
    steps: &'a [MigrationStep],
    digest: Option<&'a str>,
) -> Result<Request<'a>, ProbeError> {
    let engine = target.endpoint.engine;
    let valid = |peer: MigrationEndpoint<'_>| {
        peer.endpoint.validated()
            && migration_identifier(engine, peer.schema).is_some()
            && peer.ca.is_none_or(|ca| ca.len() <= MAX_CA_BYTES && !ca.trim().is_empty())
            // The MySQL and SQL Server drivers connect directly.
            && (engine == Engine::Postgres || peer.endpoint.ssh_bastion().is_none())
    };
    if source.endpoint.engine != engine
        || !valid(source)
        || !valid(target)
        || source.endpoint == target.endpoint && source.schema == target.schema
        || !MigrationStep::valid_batch(engine, steps)
        || digest.is_some_and(|digest| !valid_digest(digest))
    {
        return Err(ProbeError::Rejected);
    }
    let operation = if digest.is_some() { APPLY_OPERATION } else { REVIEW_OPERATION };
    let from = Request::new(operation, source.endpoint, source.password, source.ca, None).source;
    let mut request = Request::new(operation, target.endpoint, target.password, target.ca, None);
    request.source.read_only = digest.is_none();
    request.native_migration = Some(Payload { source: from, source_schema: source.schema, target_schema: target.schema, environment, steps, digest });
    Ok(request)
}

fn expected_statements(engine: Engine, steps: &[MigrationStep], schema: &str) -> Result<Vec<String>, ProbeError> {
    if engine == Engine::Mysql {
        return MigrationStep::mysql_instant_statement(steps, schema).map(|sql| vec![sql]).ok_or(ProbeError::Rejected);
    }
    if !MigrationStep::valid_batch(engine, steps) {
        return Err(ProbeError::Rejected);
    }
    steps.iter().map(|step| step.sql(engine, schema).ok_or(ProbeError::Rejected)).collect()
}

fn migration_identifier(engine: Engine, name: &str) -> Option<String> {
    // SQL Server names are up to 128 UTF-16 units, which `quote_identifier` checks.
    if engine != Engine::SqlServer && name.len() > MAX_IDENTIFIER_BYTES {
        return None;
    }
    quote_identifier(engine, name)
}

fn mysql_dictionary_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    native_migration: Option<Receipt>,
    native_migration_issue: Option<Issue>,
    #[serde(default)]
    change_outcome_unknown: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    digest: Option<String>,
    statements: Option<Vec<String>>,
    applied: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Issue {
    code: MigrationIssue,
}

fn parse_review(reply: &[u8], expected: &[String]) -> Result<String, MigrationReviewError> {
    if reply.len() as u64 > RESPONSE_BYTES {
        return Err(ProbeError::InvalidResponse.into());
    }
    let reply: Envelope = serde_json::from_slice(reply).map_err(|_| ProbeError::InvalidResponse)?;
    match (reply.native_migration, reply.native_migration_issue, reply.change_outcome_unknown) {
        (Some(Receipt { digest: Some(digest), statements: Some(statements), applied: None }), None, false)
            if valid_digest(&digest) && statements == expected =>
        {
            Ok(digest)
        }
        (None, Some(Issue { code }), false) if code != MigrationIssue::CommitUnconfirmed => Err(MigrationReviewError::Issue(code)),
        _ => Err(ProbeError::InvalidResponse.into()),
    }
}

fn parse_apply(reply: &[u8], count: usize) -> Result<usize, MigrationApplyError> {
    if reply.len() as u64 > RESPONSE_BYTES {
        return Err(MigrationApplyError::OutcomeUnknown);
    }
    let reply: Envelope = serde_json::from_slice(reply).map_err(|_| MigrationApplyError::OutcomeUnknown)?;
    match (reply.native_migration, reply.native_migration_issue, reply.change_outcome_unknown) {
        (Some(Receipt { digest: None, statements: None, applied: Some(applied) }), None, false) if applied == count => Ok(applied),
        (None, Some(Issue { code: MigrationIssue::Stale }), false) => Err(MigrationApplyError::Conflict),
        (None, Some(Issue { code }), false) if code != MigrationIssue::CommitUnconfirmed => Err(MigrationApplyError::Rejected(code)),
        _ => Err(MigrationApplyError::OutcomeUnknown),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn step() -> MigrationStep {
        MigrationStep {
            table: "quoted \"table\"".into(),
            column: "new column".into(),
            add_type: AppendType::PgBigint,
            data_type: "bigint".into(),
            add_default: Some(i64::MIN.to_string()),
            source_witness: "a".repeat(64),
            target_witness: "b".repeat(64),
        }
    }

    #[test]
    fn migration_request_contains_only_typed_operations_and_scoped_credentials() {
        let endpoint = |database| Endpoint::parse_for(Engine::Postgres, &format!("fixture@localhost:5432 {database}")).unwrap();
        let source = endpoint("source");
        let target = endpoint("target");
        let source = MigrationEndpoint { endpoint: &source, password: "source password", ca: None, schema: "Source.Schema" };
        let target = MigrationEndpoint { endpoint: &target, password: "target password", ca: Some("CA"), schema: "Target.Schema" };
        let steps = [step()];
        let digest = "f".repeat(64);
        for (operation, proof) in [(REVIEW_OPERATION, None), (APPLY_OPERATION, Some(digest.as_str()))] {
            let request = request(source, target, WriteEnvironment::Staging, &steps, proof).unwrap();
            let value = serde_json::to_value(request).unwrap();
            assert_eq!(value["operation"], operation);
            assert!(value.get("sql").is_none());
            assert!(value.get("object").is_none());
            assert_eq!(value["source"]["database"], "target");
            assert_eq!(value["source"]["read_only"], proof.is_none());
            let payload = &value["native_migration"];
            assert_eq!(payload["source"]["database"], "source");
            assert_eq!(payload["source"]["read_only"], true);
            assert_eq!(payload["source_schema"], "Source.Schema");
            assert_eq!(payload["target_schema"], "Target.Schema");
            assert_eq!(payload["environment"], "staging");
            assert_eq!(payload["steps"][0]["add_type"], "pg_bigint");
            assert_eq!(payload["steps"][0]["add_default"], i64::MIN.to_string());
            assert_eq!(payload["steps"][0]["source_witness"], "a".repeat(64));
            assert_eq!(payload["steps"][0]["target_witness"], "b".repeat(64));
            assert_eq!(payload["digest"].as_str(), proof);
        }

        let scope = Scope::capture(target);
        assert!(scope.matches(target));
        assert!(!scope.matches(MigrationEndpoint { schema: "target.schema", ..target }));
        assert!(!scope.matches(MigrationEndpoint { ca: None, ..target }));
        assert!(!scope.matches(MigrationEndpoint { endpoint: source.endpoint, ..target }));
    }

    /// Both sides of a PostgreSQL migration keep their jump hosts, in order, through the real builder and the wire gate;
    /// the MySQL driver, which connects directly, never gets them.
    #[test]
    fn migration_requests_carry_jump_hosts_on_both_sides() {
        let chain = |engine, names: &[&str]| {
            Endpoint::parse_for(engine, "fixture@localhost:5432 app")
                .unwrap()
                .with_ssh_bastion(Some("edge"))
                .unwrap()
                .with_ssh_jumps(&names.iter().map(|name| (*name).to_owned()).collect::<Vec<_>>())
                .unwrap()
        };
        let (origin, destination) = (chain(Engine::Postgres, &["outer", "inner"]), chain(Engine::Postgres, &["inner", "outer"]));
        let source = MigrationEndpoint { endpoint: &origin, password: "source password", ca: None, schema: "src" };
        let target = MigrationEndpoint { endpoint: &destination, password: "target password", ca: None, schema: "dst" };
        let steps = [step()];
        let built = request(source, target, WriteEnvironment::Staging, &steps, None).unwrap();
        assert_eq!(built.validate_wire(), Ok(()));
        let value = serde_json::to_value(built).unwrap();
        assert_eq!(value["source"]["ssh_jumps"], json!(["inner", "outer"]));
        assert_eq!(value["native_migration"]["source"]["ssh_jumps"], json!(["outer", "inner"]));
        assert!(!Scope::capture(target).matches(MigrationEndpoint { endpoint: &origin, ..target }), "the order is part of the target");

        let mysql = chain(Engine::Mysql, &["outer"]);
        let mysql = MigrationEndpoint { endpoint: &mysql, password: "target password", ca: None, schema: "dst" };
        assert_eq!(request(mysql, mysql, WriteEnvironment::Staging, &steps, None).err(), Some(ProbeError::Rejected));
    }

    #[test]
    fn migration_review_refuses_unvalidated_types_and_mismatching_returned_sql() {
        let step = step();
        let sql = expected_statements(Engine::Postgres, std::slice::from_ref(&step), "Target.Schema").unwrap();
        assert_eq!(
            sql,
            [r#"ALTER TABLE ONLY "Target.Schema"."quoted ""table""" ADD COLUMN "new column" pg_catalog.int8 NOT NULL DEFAULT -9223372036854775808;"#]
        );
        let digest = "d".repeat(64);
        let reply = |statements| json!({ "native_migration": { "digest": digest, "statements": statements }}).to_string();
        assert_eq!(parse_review(reply(sql.clone()).as_bytes(), &sql), Ok(digest.clone()));
        assert_eq!(parse_review(reply(vec!["DROP TABLE quoted".into()]).as_bytes(), &sql), Err(ProbeError::InvalidResponse.into()));
        assert_eq!(expected_statements(Engine::Postgres, &[step.clone(), step.clone()], "Target.Schema"), Err(ProbeError::Rejected));
        assert_eq!(expected_statements(Engine::Postgres, std::slice::from_ref(&step), &"x".repeat(64)), Err(ProbeError::Rejected));

        let unsigned = MigrationStep { add_type: AppendType::MysqlBigint, ..step.clone() };
        let overflowing = MigrationStep { add_default: Some("9223372036854775808".into()), ..step.clone() };
        let command = MigrationStep { data_type: "bigint; DROP TABLE t".into(), ..step };
        for invalid in [unsigned, overflowing, command] {
            assert_eq!(expected_statements(Engine::Postgres, &[invalid], "Target.Schema"), Err(ProbeError::Rejected));
        }
    }

    #[test]
    fn mysql_migration_requires_the_exact_single_instant_statement_and_normalized_type() {
        let step = MigrationStep { table: "Target_Table".into(), add_type: AppendType::MysqlInteger, data_type: "int".into(), add_default: None, ..step() };
        let expected = expected_statements(Engine::Mysql, std::slice::from_ref(&step), "exact_schema").unwrap();
        assert_eq!(expected, ["ALTER TABLE `exact_schema`.`Target_Table` ADD COLUMN `new column` INT NULL DEFAULT NULL, ALGORITHM=INSTANT;"]);
        assert!(expected_statements(Engine::Mysql, std::slice::from_ref(&step), "exact`schema").is_err());
        let digest = "d".repeat(64);
        let receipt = |sql: &str| json!({ "native_migration": { "digest": digest, "statements": [sql] }}).to_string();
        assert_eq!(parse_review(receipt(&expected[0]).as_bytes(), &expected), Ok(digest.clone()));
        assert_eq!(parse_review(receipt(&expected[0].replace(", ALGORITHM=INSTANT", "")).as_bytes(), &expected), Err(ProbeError::InvalidResponse.into()));
        let wire = serde_json::to_value(&step).unwrap();
        assert_eq!(wire["add_type"], "int");
        assert_eq!(wire["data_type"], "int");
        assert!(wire.get("add_default").is_none());
        assert!(expected_statements(Engine::Mysql, &[step.clone(), step.clone()], "exact").is_err());
        let display_width = MigrationStep { data_type: "int(11)".into(), ..step.clone() };
        let constant = MigrationStep { add_default: Some("0".into()), ..step };
        for unsupported in [display_width, constant] {
            assert!(expected_statements(Engine::Mysql, &[unsupported], "exact").is_err());
        }
        assert_eq!(
            parse_apply(br#"{"native_migration_issue":{"code":"requires_review_privileges"}}"#, 1),
            Err(MigrationApplyError::Rejected(MigrationIssue::RequiresReviewPrivileges))
        );
    }

    #[test]
    fn mysql_migration_groups_ordered_columns_in_one_statement_with_shared_proof() {
        let first = MigrationStep {
            table: "items".into(),
            column: "tag".into(),
            add_type: AppendType::MysqlInteger,
            data_type: "int".into(),
            add_default: None,
            ..step()
        };
        let second = MigrationStep { column: "rank_hint".into(), ..first.clone() };
        let expected = expected_statements(Engine::Mysql, &[first.clone(), second.clone()], "target").unwrap();
        assert_eq!(
            expected,
            [concat!(
                "ALTER TABLE `target`.`items` ADD COLUMN `tag` INT NULL DEFAULT NULL, ",
                "ADD COLUMN `rank_hint` INT NULL DEFAULT NULL, ALGORITHM=INSTANT;"
            )]
        );
        let split = [&first, &second].map(|step| step.sql(Engine::Mysql, "target").unwrap());
        let wrong = json!({"native_migration": {"digest": "a".repeat(64), "statements": split}}).to_string();
        assert_eq!(parse_review(wrong.as_bytes(), &expected), Err(ProbeError::InvalidResponse.into()));
        for bad in [
            MigrationStep { column: "TAG".into(), ..second.clone() },
            MigrationStep { table: "other".into(), ..second.clone() },
            MigrationStep { source_witness: "e".repeat(64), ..second.clone() },
            MigrationStep { target_witness: "f".repeat(64), ..second.clone() },
            MigrationStep { data_type: "bigint".into(), ..second },
        ] {
            assert!(expected_statements(Engine::Mysql, &[first.clone(), bad], "target").is_err());
        }
        let overflow = (0..=MigrationStep::MAX_STEPS).map(|i| MigrationStep { column: format!("col_{i}"), ..first.clone() }).collect::<Vec<_>>();
        assert!(expected_statements(Engine::Mysql, &overflow, "target").is_err());
    }

    #[test]
    fn migration_apply_never_marks_malformed_or_unconfirmed_receipts_committed() {
        let parse = |reply: &str| parse_apply(reply.as_bytes(), 2);
        assert_eq!(parse(r#"{"native_migration":{"applied":2}}"#), Ok(2));
        assert_eq!(parse(r#"{"native_migration_issue":{"code":"stale"}}"#), Err(MigrationApplyError::Conflict));
        assert_eq!(parse(r#"{"native_migration_issue":{"code":"event_triggers"}}"#), Err(MigrationApplyError::Rejected(MigrationIssue::EventTriggers)));
        for unknown in [
            r#"{"native_migration":{"applied":1}}"#,
            r#"{"native_migration":{"applied":2},"native_migration_issue":{"code":"stale"}}"#,
            r#"{"native_migration_issue":{"code":"stale"},"change_outcome_unknown":true}"#,
            r#"{"native_migration_issue":{"code":"commit_unconfirmed"},"change_outcome_unknown":true}"#,
            r#"{"native_migration_issue":{"code":"commit_unconfirmed"}}"#,
            "{",
        ] {
            assert_eq!(parse(unknown), Err(MigrationApplyError::OutcomeUnknown), "{unknown}");
        }
    }

    fn sqlserver_step(table: &str, column: &str, add_type: AppendType, data_type: &str) -> MigrationStep {
        MigrationStep {
            table: table.into(),
            column: column.into(),
            add_type,
            data_type: data_type.into(),
            add_default: None,
            source_witness: "a".repeat(64),
            target_witness: "b".repeat(64),
        }
    }

    #[test]
    fn sqlserver_migration_request_is_typed_direct_and_takes_sql_server_names() {
        let endpoint = |database| Endpoint::parse_for(Engine::SqlServer, &format!("fixture@localhost:1433 {database}")).unwrap();
        let (source, target) = (endpoint("source"), endpoint("target"));
        let long = "ş".repeat(128);
        let source = MigrationEndpoint { endpoint: &source, password: "source password", ca: None, schema: "msrc" };
        let target = MigrationEndpoint { endpoint: &target, password: "target password", ca: Some("CA"), schema: &long };
        let steps = [sqlserver_step("or]ders", "note", AppendType::SqlserverNvarchar, "nvarchar(40)")];
        let digest = "f".repeat(64);
        for (operation, proof) in [(REVIEW_OPERATION, None), (APPLY_OPERATION, Some(digest.as_str()))] {
            let wire = request(source, target, WriteEnvironment::Staging, &steps, proof).unwrap();
            assert_eq!(wire.validate_wire(), Ok(()), "the SQL Server wire gate admits the migration");
            let mut flipped = request(source, target, WriteEnvironment::Staging, &steps, proof).unwrap();
            flipped.source.read_only = !flipped.source.read_only;
            assert_eq!(flipped.validate_wire(), Err(ProbeError::Rejected), "only the apply connects without the read-only flag");
            let value = serde_json::to_value(wire).unwrap();
            assert_eq!(value["operation"], operation);
            assert_eq!((&value["source"]["engine"], &value["source"]["database"]), (&json!("sqlserver"), &json!("target")));
            assert_eq!(value["source"]["read_only"], proof.is_none());
            let payload = &value["native_migration"];
            assert_eq!((&payload["source"]["database"], &payload["source"]["read_only"]), (&json!("source"), &json!(true)));
            assert_eq!((&payload["source_schema"], &payload["target_schema"]), (&json!("msrc"), &json!(long)));
            assert_eq!(payload["steps"][0]["add_type"], "sqlserver_nvarchar");
            assert_eq!(payload["steps"][0]["data_type"], "nvarchar(40)");
            assert!(payload["steps"][0].get("add_default").is_none());
            assert_eq!(payload["digest"].as_str(), proof);
        }

        let too_long = format!("{long}x");
        assert_eq!(
            request(source, MigrationEndpoint { schema: &too_long, ..target }, WriteEnvironment::Staging, &steps, None).err(),
            Some(ProbeError::Rejected)
        );
        let mut routed = target.endpoint.clone();
        routed.ssh_bastion = Some("bastion".into());
        assert_eq!(
            request(source, MigrationEndpoint { endpoint: &routed, ..target }, WriteEnvironment::Staging, &steps, None).err(),
            Some(ProbeError::Rejected),
            "the SQL Server driver refuses an SSH route"
        );
        let defaulted = [MigrationStep { add_default: Some("0".into()), ..steps[0].clone() }];
        assert_eq!(request(source, target, WriteEnvironment::Staging, &defaulted, None).err(), Some(ProbeError::Rejected));
    }

    #[test]
    fn sqlserver_migration_review_expects_the_driver_statements_in_its_table_order() {
        let first = sqlserver_step("Audit", "tag", AppendType::SqlserverVarbinary, "varbinary(max)");
        let second = sqlserver_step("or]ders", "pa]id", AppendType::SqlserverDecimal, "decimal(10,2)");
        let third = sqlserver_step("or]ders", "at", AppendType::SqlserverDatetime2, "datetime2(3)");
        let steps = [first.clone(), second.clone(), third.clone()];
        let sql = expected_statements(Engine::SqlServer, &steps, "dst]x").unwrap();
        assert_eq!(
            sql,
            [
                "ALTER TABLE [dst]]x].[Audit] ADD [tag] varbinary(max) NULL;",
                "ALTER TABLE [dst]]x].[or]]ders] ADD [pa]]id] decimal(10,2) NULL;",
                "ALTER TABLE [dst]]x].[or]]ders] ADD [at] datetime2(3) NULL;",
            ]
        );
        let digest = "d".repeat(64);
        let reply = |statements: &[String]| json!({ "native_migration": { "digest": digest, "statements": statements }}).to_string();
        assert_eq!(parse_review(reply(&sql).as_bytes(), &sql), Ok(digest.clone()));
        let mut reordered = sql.clone();
        reordered.swap(1, 2);
        assert_eq!(parse_review(reply(&reordered).as_bytes(), &sql), Err(ProbeError::InvalidResponse.into()));
        let postgres_style = sql.iter().map(|statement| statement.replace(" ADD ", " ADD COLUMN ")).collect::<Vec<_>>();
        assert_eq!(parse_review(reply(&postgres_style).as_bytes(), &sql), Err(ProbeError::InvalidResponse.into()));

        for invalid in [
            // Tables out of byte order, or split around another table.
            vec![second.clone(), first.clone()],
            vec![second.clone(), first.clone(), third.clone()],
            // A column named twice, in any case.
            vec![second.clone(), MigrationStep { column: "PA]ID".into(), ..third.clone() }],
            vec![MigrationStep { add_default: Some("1".into()), ..first.clone() }],
            vec![MigrationStep { add_type: AppendType::PgBytea, data_type: "bytea".into(), ..first.clone() }],
            vec![MigrationStep { data_type: "decimal(010,2)".into(), ..second.clone() }],
            vec![MigrationStep { data_type: "nvarchar(40)".into(), ..second.clone() }],
            vec![MigrationStep { table: "x".repeat(129), ..first.clone() }],
        ] {
            assert_eq!(expected_statements(Engine::SqlServer, &invalid, "dst"), Err(ProbeError::Rejected), "{invalid:?}");
        }
        let overflow = (0..=MigrationStep::MAX_STEPS).map(|i| MigrationStep { column: format!("c{i}"), ..first.clone() }).collect::<Vec<_>>();
        assert_eq!(expected_statements(Engine::SqlServer, &overflow, "dst"), Err(ProbeError::Rejected));
        // A name longer than PostgreSQL's 63 bytes is a valid SQL Server name.
        let long = MigrationStep { column: "ç".repeat(64), ..first };
        assert!(expected_statements(Engine::SqlServer, &[long], &"ş".repeat(64)).is_ok());
    }

    #[test]
    fn sqlserver_migration_apply_confirms_one_receipt_for_the_whole_transaction() {
        let parse = |reply: &str| parse_apply(reply.as_bytes(), 3);
        assert_eq!(parse(r#"{"native_migration":{"applied":3}}"#), Ok(3));
        assert_eq!(parse(r#"{"native_migration":{"applied":1}}"#), Err(MigrationApplyError::OutcomeUnknown));
        for (code, issue) in [
            ("requires_review_privileges", MigrationIssue::RequiresReviewPrivileges),
            ("event_triggers", MigrationIssue::EventTriggers),
            ("lock_unavailable", MigrationIssue::LockUnavailable),
            ("unsupported_plan", MigrationIssue::UnsupportedPlan),
        ] {
            assert_eq!(parse(&json!({"native_migration_issue": {"code": code}}).to_string()), Err(MigrationApplyError::Rejected(issue)));
        }
        assert_eq!(parse(r#"{"native_migration_issue":{"code":"stale"}}"#), Err(MigrationApplyError::Conflict));
        assert_eq!(
            parse(r#"{"native_migration_issue":{"code":"commit_unconfirmed"},"change_outcome_unknown":true}"#),
            Err(MigrationApplyError::OutcomeUnknown)
        );
    }
}
