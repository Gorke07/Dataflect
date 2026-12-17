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
            Engine::SqlServer => false,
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
        if !engine.supports_full_workspace() {
            return None;
        }
        if engine == Engine::Mysql {
            return Self::mysql_instant_statement(std::slice::from_ref(self), schema);
        }
        if !valid_digest(&self.source_witness) || !valid_digest(&self.target_witness) {
            return None;
        }
        let schema = migration_identifier(engine, schema)?;
        let table = migration_identifier(engine, &self.table)?;
        let column = migration_identifier(engine, &self.column)?;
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
            Engine::Mysql => expected.join("\n"),
            Engine::SqlServer => return Err(ProbeError::Rejected.into()),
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
            && (engine != Engine::Mysql || peer.endpoint.ssh_bastion().is_none())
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
    if name.len() > MAX_IDENTIFIER_BYTES {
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
}
