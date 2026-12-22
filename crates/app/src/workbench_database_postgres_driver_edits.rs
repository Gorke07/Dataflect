//! Reviewed, parameterized edits to native server tables.

use std::collections::{BTreeMap, HashSet};
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use database::{Cell, Preview, QueryCancellation};
use serde::{Deserialize, Serialize};

use super::{Endpoint, Engine, PROBE_TIMEOUT, ProbeError, RemoteRelation, Request, driver_path, run, run_with_driver_tracked, valid_relation};

#[path = "workbench_database_postgres_driver_mysql_edits.rs"]
mod mysql;

const MAX_CELL_BYTES: usize = 1024;
const MAX_EDITS: usize = 50;
const REQUEST_BYTES: usize = 512 * 1024;
const MAX_REVIEW_SQL_BYTES: usize = 24_000;
const REVIEW_RESPONSE_BYTES: u64 = 256 * 1024;
const APPLY_RESPONSE_BYTES: u64 = 4096;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum WriteEnvironment {
    Development,
    Staging,
}

#[derive(Serialize)]
#[serde(transparent)]
pub(crate) struct UpdateDraft(Draft);

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Draft {
    Update { column: String, original: BTreeMap<String, WireCell>, replacement: WireCell },
    Insert { values: BTreeMap<String, WireCell> },
    Delete { original: BTreeMap<String, WireCell> },
}

impl UpdateDraft {
    pub(crate) fn new(preview: &Preview, row: usize, column: usize, replacement: Option<&str>) -> Result<Self, ProbeError> {
        let column = preview.columns.get(column).ok_or(ProbeError::Rejected)?.clone();
        let original = original_row(preview, row)?;
        let existing = original.get(&column).ok_or(ProbeError::Rejected)?;
        let replacement = WireCell::draft(replacement.map(str::to_owned))?;
        if existing == &replacement {
            return Err(ProbeError::Rejected);
        }
        Ok(Self(Draft::Update { column, original, replacement }))
    }

    pub(crate) fn insert(values: BTreeMap<String, Option<String>>) -> Result<Self, ProbeError> {
        if values.len() > super::VISIBLE_COLUMNS || values.keys().any(|name| !super::valid_identifier(name)) {
            return Err(ProbeError::Rejected);
        }
        let values = values.into_iter().map(|(name, input)| WireCell::draft(input).map(|value| (name, value))).collect::<Result<_, _>>()?;
        Ok(Self(Draft::Insert { values }))
    }

    pub(crate) fn delete(preview: &Preview, row: usize) -> Result<Self, ProbeError> {
        if preview.hidden_columns != 0 || preview.columns.is_empty() {
            return Err(ProbeError::Rejected);
        }
        let original = original_row(preview, row)?;
        if original.len() != preview.columns.len() {
            return Err(ProbeError::Rejected);
        }
        Ok(Self(Draft::Delete { original }))
    }
}

fn original_row(preview: &Preview, row: usize) -> Result<BTreeMap<String, WireCell>, ProbeError> {
    let values = preview.rows.get(row).filter(|row| row.len() == preview.columns.len()).ok_or(ProbeError::Rejected)?;
    let mut names = HashSet::new();
    if preview.columns.len() > super::VISIBLE_COLUMNS || preview.columns.iter().any(|name| !super::valid_identifier(name) || !names.insert(name)) {
        return Err(ProbeError::Rejected);
    }
    Ok(preview
        .columns
        .iter()
        .zip(values)
        .filter_map(|(name, value)| {
            let value = match value {
                Cell::Null => WireCell::Null(String::new()),
                Cell::Text { value, complete: true } if fits(value) => WireCell::Text(value.clone()),
                _ => return None,
            };
            Some((name.clone(), value))
        })
        .collect())
}

fn fits(text: &str) -> bool {
    text.len() <= MAX_CELL_BYTES && !text.contains('\0')
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "text", rename_all = "lowercase", deny_unknown_fields)]
enum WireCell {
    Null(String),
    Text(String),
}

impl WireCell {
    fn draft(input: Option<String>) -> Result<Self, ProbeError> {
        match input {
            None => Ok(Self::Null(String::new())),
            Some(text) if fits(&text) => Ok(Self::Text(text)),
            Some(_) => Err(ProbeError::Rejected),
        }
    }

    fn arg(&self) -> Option<&str> {
        match self {
            Self::Null(_) => None,
            Self::Text(text) => Some(text),
        }
    }
}

pub(crate) struct ReviewedUpdate {
    pub(crate) statements: Vec<ReviewedStatement>,
    endpoint: Endpoint,
    ca: Option<String>,
    environment: WriteEnvironment,
    relation: RemoteRelation,
    drafts: Vec<UpdateDraft>,
    digest: String,
    started: AtomicBool,
}

pub(crate) struct ReviewedStatement {
    pub(crate) sql: String,
    pub(crate) guard_sql: String,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum ApplyError {
    NotStarted(ProbeError),
    Rejected,
    OutcomeUnknown,
}

pub(crate) fn check_row_edits(
    endpoint: Endpoint,
    password: String,
    ca: Option<&str>,
    environment: WriteEnvironment,
    relation: &RemoteRelation,
    cancellation: &QueryCancellation,
) -> Result<bool, ProbeError> {
    if endpoint.engine != Engine::Mysql || relation.kind != "table" || !valid_relation(endpoint.engine, relation) {
        return Err(ProbeError::Rejected);
    }
    let mut request = Request::new("check-row-edits", &endpoint, &password, ca, Some(relation));
    request.native_review = Some(environment);
    let check: EditCapability = run(request, cancellation, APPLY_RESPONSE_BYTES)?;
    if check.editable { Ok(check.has_primary_key) } else { Err(ProbeError::InvalidResponse) }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditCapability {
    editable: bool,
    has_primary_key: bool,
}

pub(crate) fn plan_update(
    endpoint: Endpoint,
    password: String,
    ca: Option<&str>,
    environment: WriteEnvironment,
    relation: &RemoteRelation,
    drafts: Vec<UpdateDraft>,
    cancellation: &QueryCancellation,
) -> Result<ReviewedUpdate, ProbeError> {
    if relation.kind != "table" || !valid_relation(endpoint.engine, relation) || !(1..=MAX_EDITS).contains(&drafts.len()) {
        return Err(ProbeError::Rejected);
    }
    let mut request = Request::new("plan", &endpoint, &password, ca, Some(relation));
    // The digest includes the same source policy as apply. The Go plan always runs in a read-only transaction.
    request.source.read_only = false;
    set_row_write_environment(&mut request, endpoint.engine, environment)?;
    request.changes = Some(&drafts);
    // The subsequent apply includes the digest in addition to the same edits.
    check_request_size(&request, REQUEST_BYTES - 128)?;
    let plan: PlanReply = run(request, cancellation, REVIEW_RESPONSE_BYTES)?;
    let (statements, digest) = plan.verify(endpoint.engine, relation, &drafts)?;
    Ok(ReviewedUpdate {
        statements,
        endpoint,
        ca: ca.map(str::to_owned),
        environment,
        relation: relation.clone(),
        drafts,
        digest,
        started: AtomicBool::new(false),
    })
}

pub(crate) fn apply_update(
    endpoint: Endpoint,
    password: String,
    ca: Option<&str>,
    environment: WriteEnvironment,
    review: &ReviewedUpdate,
    cancellation: &QueryCancellation,
) -> Result<(), ApplyError> {
    if cancellation.is_cancelled() {
        return Err(ApplyError::NotStarted(ProbeError::Cancelled));
    }
    if endpoint != review.endpoint || ca != review.ca.as_deref() || environment != review.environment {
        return Err(ApplyError::NotStarted(ProbeError::Rejected));
    }
    let mut request = Request::new("apply", &endpoint, &password, ca, Some(&review.relation));
    request.source.read_only = false;
    set_row_write_environment(&mut request, endpoint.engine, environment).map_err(ApplyError::NotStarted)?;
    request.changes = Some(&review.drafts);
    request.reviewed_change_digest = Some(&review.digest);
    check_request_size(&request, REQUEST_BYTES).map_err(ApplyError::NotStarted)?;
    let driver = driver_path().map_err(ApplyError::NotStarted)?;
    if review.started.swap(true, Ordering::Relaxed) {
        return Err(ApplyError::NotStarted(ProbeError::Rejected));
    }
    let result = run_with_driver_tracked(&driver, request, cancellation, PROBE_TIMEOUT, APPLY_RESPONSE_BYTES)
        .map_err(|error| error.not_started().map_or(ApplyError::OutcomeUnknown, ApplyError::NotStarted))
        .and_then(|reply| apply_receipt(&reply));
    if matches!(result, Err(ApplyError::NotStarted(_) | ApplyError::Rejected)) {
        review.started.store(false, Ordering::Relaxed);
    }
    result
}

fn set_row_write_environment(request: &mut Request<'_>, engine: Engine, environment: WriteEnvironment) -> Result<(), ProbeError> {
    match engine {
        Engine::Postgres => request.write_environment = Some(environment),
        Engine::Mysql => request.native_review = Some(environment),
        // CockroachDB, ClickHouse, DuckDB and Redis row edits are not offered: their companion paths refuse `plan` and `apply`.
        Engine::SqlServer | Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => return Err(ProbeError::Rejected),
    }
    Ok(())
}

fn check_request_size(request: &Request<'_>, limit: usize) -> Result<(), ProbeError> {
    struct Budget(usize);

    impl Write for Budget {
        fn write(&mut self, chunk: &[u8]) -> io::Result<usize> {
            self.0 = self.0.checked_sub(chunk.len()).ok_or(io::ErrorKind::InvalidData)?;
            Ok(chunk.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    serde_json::to_writer(Budget(limit), request).map_err(|_| ProbeError::Rejected)
}

fn apply_receipt(reply: &[u8]) -> Result<(), ApplyError> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Applied {}

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Rejected {
        error: String,
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Receipt {
        Applied(Applied),
        Rejected(Rejected),
    }

    if reply.len() as u64 > APPLY_RESPONSE_BYTES || reply.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return Err(ApplyError::OutcomeUnknown);
    }
    match serde_json::from_slice::<Receipt>(reply) {
        Ok(Receipt::Applied(_)) => Ok(()),
        Ok(Receipt::Rejected(rejection)) if !rejection.error.is_empty() => Err(ApplyError::Rejected),
        // An unconfirmed commit includes change_outcome_unknown in the Go response.
        _ => Err(ApplyError::OutcomeUnknown),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_row_write_policy_scopes_postgres_without_changing_mysql_review_wire() {
        for (engine, environment) in [(Engine::Postgres, WriteEnvironment::Staging), (Engine::Mysql, WriteEnvironment::Development)] {
            let endpoint = Endpoint::parse_for(engine, "reader@host database").unwrap();
            for operation in ["plan", "apply"] {
                let mut request = Request::new(operation, &endpoint, "fixture", None, None);
                set_row_write_environment(&mut request, engine, environment).unwrap();
                let request = serde_json::to_value(request).unwrap();
                match engine {
                    Engine::Postgres => {
                        assert_eq!(request["write_environment"], "staging");
                        assert!(request.get("native_review").is_none());
                    }
                    Engine::Mysql => {
                        assert_eq!(request["native_review"], "development");
                        assert!(request.get("write_environment").is_none());
                    }
                    Engine::SqlServer | Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => unreachable!(),
                }
            }
        }
    }

    fn relation() -> RemoteRelation {
        RemoteRelation { schema: "public".into(), name: "test".into(), kind: "table".into() }
    }

    fn preview() -> Preview {
        Preview {
            columns: vec!["id".into(), "note".into(), "unrelated".into()],
            rows: vec![vec![
                Cell::Text { value: "9".into(), complete: true },
                Cell::Text { value: "old note".into(), complete: true },
                Cell::Text { value: "clipped".into(), complete: false },
            ]],
            more_rows: false,
            hidden_columns: 0,
        }
    }

    #[test]
    fn saved_drafts_include_exact_scalar_snapshot_and_keep_null_distinct() {
        let preview = preview();
        let draft = UpdateDraft::new(&preview, 0, 1, None).unwrap();
        assert_eq!(
            serde_json::to_value(&draft).unwrap(),
            serde_json::json!({"kind":"update","column":"note",
            "original":{"id":{"kind":"text","text":"9"},"note":{"kind":"text","text":"old note"}},
            "replacement":{"kind":"null","text":""}})
        );
        assert!(UpdateDraft::new(&preview, 0, 2, Some("new")).is_err());
        let empty = UpdateDraft::new(&preview, 0, 1, Some("")).unwrap();
        assert_eq!(serde_json::to_value(empty).unwrap()["replacement"], serde_json::json!({"kind":"text","text":""}));
    }

    #[test]
    fn insert_omits_default_columns_and_delete_requires_complete_rows() {
        let edited = UpdateDraft::insert(BTreeMap::from([("nullable".into(), None), ("blank".into(), Some(String::new()))])).unwrap();
        assert_eq!(
            serde_json::to_value(edited).unwrap(),
            serde_json::json!({"kind":"insert","values":{
            "nullable":{"kind":"null","text":""},"blank":{"kind":"text","text":""}}})
        );
        let defaults = UpdateDraft::insert(BTreeMap::new()).unwrap();
        assert_eq!(serde_json::to_value(defaults).unwrap(), serde_json::json!({"kind":"insert","values":{}}));

        let mut row = preview();
        assert!(UpdateDraft::delete(&row, 0).is_err());
        row.rows[0][2] = Cell::Null;
        row.hidden_columns = 1;
        assert!(UpdateDraft::delete(&row, 0).is_err());
        row.hidden_columns = 0;
        let deletion = UpdateDraft::delete(&row, 0).unwrap();
        assert_eq!(serde_json::to_value(deletion).unwrap()["original"].as_object().unwrap().len(), 3);
    }

    #[test]
    fn mixed_plan_rejects_delete_with_partial_guard_and_insert_with_guard() {
        let mut row = preview();
        row.rows[0][2] = Cell::Null;
        let drafts = [UpdateDraft::insert(BTreeMap::new()).unwrap(), UpdateDraft::delete(&row, 0).unwrap()];
        let deletion = serde_json::to_value(&drafts[1]).unwrap();
        let mut response = serde_json::json!({"change_digest":"b".repeat(64),"updates":[
            {"sql":"INSERT INTO test DEFAULT VALUES","args":[]},
            {"sql":"DELETE FROM test WHERE id=$1","args":["9"],"guard":{
                "sql":"SELECT * FROM test WHERE id=$1 FOR UPDATE","args":["9"],"original":deletion["original"]}}
        ]});
        let good: PlanReply = serde_json::from_value(response.clone()).unwrap();
        let (statements, _) = good.verify(Engine::Postgres, &relation(), &drafts).unwrap();
        assert!(statements[0].guard_sql.is_empty());
        assert!(statements[1].guard_sql.ends_with("FOR UPDATE"));

        response["updates"][0]["guard"] = response["updates"][1]["guard"].clone();
        let inserted_guard: PlanReply = serde_json::from_value(response.clone()).unwrap();
        assert!(matches!(inserted_guard.verify(Engine::Postgres, &relation(), &drafts), Err(ProbeError::InvalidResponse)));
        response["updates"][0].as_object_mut().unwrap().remove("guard");
        response["updates"][1]["guard"]["original"].as_object_mut().unwrap().remove("unrelated");
        let incomplete_delete: PlanReply = serde_json::from_value(response).unwrap();
        assert!(matches!(incomplete_delete.verify(Engine::Postgres, &relation(), &drafts), Err(ProbeError::InvalidResponse)));
    }

    #[test]
    fn plan_requires_ordered_exact_arguments_and_guard_values() {
        let first = UpdateDraft::new(&preview(), 0, 1, None).unwrap();
        let second = UpdateDraft::new(&preview(), 0, 1, Some("replacement")).unwrap();
        let planned = |value: Option<&str>| {
            serde_json::json!({"sql":"UPDATE test SET note=$1 WHERE id=$2", "args":[value, "9", "old note"],
            "guard":{"sql":"SELECT id,note FROM test WHERE id=$1 FOR UPDATE", "args":["9"], "original":{
                "id":{"kind":"text","text":"9"}, "note":{"kind":"text","text":"old note"}}}})
        };
        let mut response = serde_json::json!({"updates":[planned(None), planned(Some("replacement"))],"change_digest":"a".repeat(64)});
        let drafts = [first, second];
        let good: PlanReply = serde_json::from_value(response.clone()).unwrap();
        assert!(good.verify(Engine::Postgres, &relation(), &drafts).is_ok());
        response["updates"].as_array_mut().unwrap().swap(0, 1);
        let wrong_order: PlanReply = serde_json::from_value(response).unwrap();
        assert!(matches!(wrong_order.verify(Engine::Postgres, &relation(), &drafts), Err(ProbeError::InvalidResponse)));
    }

    #[test]
    fn apply_classifies_only_explicit_receipts() {
        assert_eq!(apply_receipt(b"{}\n"), Ok(()));
        assert_eq!(apply_receipt(br#"{"error":"db details"}"#), Err(ApplyError::Rejected));
        assert_eq!(apply_receipt(br#"{"error":"commit error","change_outcome_unknown":true}"#), Err(ApplyError::OutcomeUnknown));
        assert_eq!(apply_receipt(b"[]"), Err(ApplyError::OutcomeUnknown));
        assert_eq!(apply_receipt(b"{}{}"), Err(ApplyError::OutcomeUnknown));
    }

    #[test]
    fn mysql_capability_requires_primary_key_status_and_write_marker_is_explicit() {
        let accepted: EditCapability = serde_json::from_str(r#"{"editable":true,"has_primary_key":false}"#).unwrap();
        assert!(accepted.editable && !accepted.has_primary_key);
        assert!(serde_json::from_str::<EditCapability>(r#"{"editable":true}"#).is_err());
        assert_eq!(serde_json::to_value(WriteEnvironment::Development).unwrap(), "development");
        assert_eq!(serde_json::to_value(WriteEnvironment::Staging).unwrap(), "staging");
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlanReply {
    updates: Vec<PlannedUpdate>,
    change_digest: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlannedUpdate {
    sql: String,
    args: Vec<Option<PlannedArg>>,
    guard: Option<PlannedGuard>,
    #[serde(default, deserialize_with = "present_columns")]
    insert_columns: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PlannedGuard {
    sql: String,
    args: Vec<Option<PlannedArg>>,
    original: BTreeMap<String, WireCell>,
    #[serde(default, deserialize_with = "present_columns")]
    key_columns: Option<Vec<String>>,
    #[serde(default, deserialize_with = "present_columns")]
    float32_keys: Option<Vec<String>>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(untagged)]
enum PlannedArg {
    Text(String),
    Number(serde_json::Number),
}

fn present_columns<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Vec<String>>, D::Error> {
    Vec::deserialize(deserializer).map(Some)
}

fn text_args(args: &[Option<PlannedArg>]) -> Result<Vec<Option<&str>>, ProbeError> {
    args.iter()
        .map(|arg| match arg {
            None => Ok(None),
            Some(PlannedArg::Text(text)) => Ok(Some(text.as_str())),
            Some(PlannedArg::Number(_)) => Err(ProbeError::InvalidResponse),
        })
        .collect()
}

impl PlanReply {
    fn verify(self, engine: Engine, relation: &RemoteRelation, drafts: &[UpdateDraft]) -> Result<(Vec<ReviewedStatement>, String), ProbeError> {
        let digest = self.change_digest;
        if self.updates.len() != drafts.len() || digest.len() != 64 || !digest.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f')) {
            return Err(ProbeError::InvalidResponse);
        }
        let statements: Vec<_> = self
            .updates
            .into_iter()
            .zip(drafts)
            .map(|(update, draft)| match engine {
                Engine::Postgres => update.verify_postgres(draft),
                Engine::Mysql => mysql::verify(update, relation, draft),
                Engine::SqlServer | Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => Err(ProbeError::Rejected),
            })
            .collect::<Result<_, _>>()?;
        if statements.iter().map(|step| step.sql.len() + step.guard_sql.len()).sum::<usize>() > MAX_REVIEW_SQL_BYTES {
            return Err(ProbeError::Rejected);
        }
        Ok((statements, digest))
    }
}

impl PlannedUpdate {
    fn verify_postgres(self, draft: &UpdateDraft) -> Result<ReviewedStatement, ProbeError> {
        if self.insert_columns.is_some() || self.guard.as_ref().is_some_and(|guard| guard.key_columns.is_some() || guard.float32_keys.is_some()) {
            return Err(ProbeError::InvalidResponse);
        }
        let args = text_args(&self.args)?;
        let (prefix, guard_sql) = match (&draft.0, self.guard) {
            (Draft::Update { column, original, replacement }, Some(guard)) => {
                let old = original.get(column).ok_or(ProbeError::InvalidResponse)?;
                let guard_args = text_args(&guard.args)?;
                if !guard.is_locking_select()
                    || guard.original.get(column) != Some(old)
                    || guard.original.iter().any(|(key, value)| original.get(key) != Some(value))
                    || !same_binds(guard_args.iter().copied(), guard.original.iter().filter(|(key, _)| *key != column).map(|(_, cell)| cell.arg()))
                {
                    return Err(ProbeError::InvalidResponse);
                }
                let expected = std::iter::once(replacement.arg()).chain(guard_args).chain(std::iter::once(old.arg()));
                if !args.into_iter().eq(expected) {
                    return Err(ProbeError::InvalidResponse);
                }
                ("UPDATE ", guard.sql)
            }
            (Draft::Insert { values }, None) => {
                if values.is_empty() != self.sql.ends_with(" DEFAULT VALUES") || !same_binds(args.into_iter(), values.values().map(WireCell::arg)) {
                    return Err(ProbeError::InvalidResponse);
                }
                ("INSERT INTO ", String::new())
            }
            (Draft::Delete { original }, Some(guard)) => {
                if !guard.is_locking_select() || !guard.sql.starts_with("SELECT * FROM ") || guard.original != *original || self.args != guard.args {
                    return Err(ProbeError::InvalidResponse);
                }
                let mut available = original.values().filter_map(WireCell::arg).collect::<Vec<_>>();
                for value in text_args(&guard.args)?.into_iter().flatten() {
                    let match_index = available.iter().position(|candidate| *candidate == value).ok_or(ProbeError::InvalidResponse)?;
                    available.swap_remove(match_index);
                }
                ("DELETE FROM ", guard.sql)
            }
            _ => return Err(ProbeError::InvalidResponse),
        };
        if !self.sql.starts_with(prefix) {
            return Err(ProbeError::InvalidResponse);
        }
        Ok(ReviewedStatement { sql: self.sql, guard_sql })
    }
}

impl PlannedGuard {
    fn is_locking_select(&self) -> bool {
        self.sql.starts_with("SELECT ") && self.sql.ends_with(" FOR UPDATE") && !self.args.is_empty() && self.args.iter().all(Option::is_some)
    }
}

fn same_binds<'a>(left: impl Iterator<Item = Option<&'a str>>, right: impl Iterator<Item = Option<&'a str>>) -> bool {
    let mut left = left.collect::<Vec<_>>();
    let mut right = right.collect::<Vec<_>>();
    left.sort_unstable();
    right.sort_unstable();
    left == right
}
