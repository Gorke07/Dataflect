//! Review and apply a single supported write by an exact, scoped receipt.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use database::QueryCancellation;

use crate::workbench::database_glue::postgres::Engine;
use serde::{Deserialize, Serialize};

use super::{
    Endpoint, MAX_CA_BYTES, MAX_SQL_BYTES, ProbeError, RemoteRelation, Request, WriteEnvironment, driver_path, run_with_driver, run_with_driver_tracked,
    valid_parameter_names, valid_relation, wire_parameters,
};
use crate::workbench::database_glue::sql_parameters::Bindings;

const REVIEW_OPERATION: &str = "native-sql-write-review";
const APPLY_OPERATION: &str = "native-sql-write-apply";
const MAX_ROWS: usize = 50;
const RESPONSE_BYTES: u64 = 4096;
// The companion itself enforces a 30-second database deadline.
const TIMEOUT: Duration = Duration::from_secs(35);

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub(in super::super) enum SqlWriteAction {
    Insert,
    Update,
    Delete,
}

/// One exact reviewed statement, bound to its verified endpoint and decision.
pub(in super::super) struct ReviewedSqlWrite {
    pub(in super::super) action: SqlWriteAction,
    pub(in super::super) object: RemoteRelation,
    pub(in super::super) matched_rows: usize,
    endpoint: Endpoint,
    ca: Option<String>,
    environment: WriteEnvironment,
    sql: String,
    digest: String,
    bindings: Option<Bindings>,
    started: AtomicBool,
}

impl ReviewedSqlWrite {
    pub(in super::super) fn sql(&self) -> &str {
        &self.sql
    }

    pub(in super::super) fn bindings(&self) -> Option<&Bindings> {
        self.bindings.as_ref()
    }

    fn matches(&self, endpoint: &Endpoint, ca: Option<&str>, environment: WriteEnvironment) -> bool {
        self.endpoint == *endpoint && self.ca.as_deref() == ca && self.environment == environment
    }
}

pub(in super::super) enum SqlWriteReviewOutcome {
    Reviewed(Box<ReviewedSqlWrite>),
    Parameters(Vec<String>),
}

#[derive(Debug, Eq, PartialEq)]
pub(in super::super) enum SqlWriteError {
    Driver(ProbeError),
    Issue(SqlWriteIssue),
}

impl From<ProbeError> for SqlWriteError {
    fn from(error: ProbeError) -> Self {
        Self::Driver(error)
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(in super::super) enum SqlWriteApplyError {
    NotStarted(ProbeError),
    Conflict,
    Rejected(SqlWriteIssue),
    OutcomeUnknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub(in super::super) enum SqlWriteIssue {
    InvalidRequest,
    InvalidParameters,
    UnsupportedSql,
    UnsupportedTarget,
    TargetUnavailable,
    Limit,
    Conflict,
    Cancelled,
    Failed,
    CommitUnconfirmed,
}

#[derive(Serialize)]
pub(super) struct Payload<'a> {
    environment: WriteEnvironment,
    #[serde(skip_serializing_if = "Option::is_none")]
    digest: Option<&'a str>,
}

pub(in super::super) fn review_sql_write(
    endpoint: Endpoint,
    password: String,
    ca: Option<&str>,
    environment: WriteEnvironment,
    sql: &str,
    bindings: Option<Bindings>,
    cancellation: &QueryCancellation,
) -> Result<SqlWriteReviewOutcome, SqlWriteError> {
    if cancellation.is_cancelled() {
        return Err(ProbeError::Cancelled.into());
    }
    let request = review_request(&endpoint, &password, ca, environment, sql, bindings.as_ref())?;
    let response = run_with_driver(&driver_path()?, request, cancellation, TIMEOUT, RESPONSE_BYTES)?;
    if cancellation.is_cancelled() {
        return Err(ProbeError::Cancelled.into());
    }
    parse_review_response(&response, endpoint, ca, environment, sql, bindings)
}

fn review_request<'a>(
    endpoint: &'a Endpoint,
    password: &'a str,
    ca: Option<&'a str>,
    environment: WriteEnvironment,
    sql: &'a str,
    bindings: Option<&'a Bindings>,
) -> Result<Request<'a>, ProbeError> {
    if !(endpoint.engine.supports_full_workspace() || endpoint.engine == Engine::SqlServer)
        || sql.trim().is_empty()
        || sql.len() > MAX_SQL_BYTES
        || sql.contains('\0')
        || ca.is_some_and(|ca| ca.len() > MAX_CA_BYTES || ca.trim().is_empty())
    {
        return Err(ProbeError::Rejected);
    }
    let mut request = Request::new(REVIEW_OPERATION, endpoint, password, ca, None);
    request.sql = Some(sql);
    request.native_sql_write = Some(Payload { environment, digest: None });
    if let Some(bindings) = bindings {
        if !valid_parameter_names(&bindings.names)
            || bindings.names.len() != bindings.values.len()
            || bindings.names.iter().any(|name| !bindings.values.contains_key(name))
        {
            return Err(ProbeError::Rejected);
        }
        request.parameters = Some(wire_parameters(&bindings.values)?);
    }
    Ok(request)
}

pub(in super::super) fn apply_sql_write(
    endpoint: Endpoint,
    password: String,
    ca: Option<&str>,
    environment: WriteEnvironment,
    review: &ReviewedSqlWrite,
    cancellation: &QueryCancellation,
) -> Result<usize, SqlWriteApplyError> {
    let not_started = SqlWriteApplyError::NotStarted;
    if cancellation.is_cancelled() {
        return Err(not_started(ProbeError::Cancelled));
    }
    let request = apply_request(&endpoint, &password, ca, environment, review).map_err(not_started)?;
    let path = driver_path().map_err(not_started)?;
    if cancellation.is_cancelled() {
        return Err(not_started(ProbeError::Cancelled));
    }
    if review.started.swap(true, Ordering::Relaxed) {
        return Err(not_started(ProbeError::Rejected));
    }
    let result = run_with_driver_tracked(&path, request, cancellation, TIMEOUT, RESPONSE_BYTES)
        .map_err(|error| error.not_started().map_or(SqlWriteApplyError::OutcomeUnknown, not_started))
        .and_then(|response| parse_apply_response(&response, review));
    if matches!(result, Err(SqlWriteApplyError::NotStarted(_) | SqlWriteApplyError::Rejected(_))) {
        review.started.store(false, Ordering::Relaxed);
    }
    result
}

fn apply_request<'a>(
    endpoint: &'a Endpoint,
    password: &'a str,
    ca: Option<&'a str>,
    environment: WriteEnvironment,
    review: &'a ReviewedSqlWrite,
) -> Result<Request<'a>, ProbeError> {
    if !(endpoint.engine.supports_full_workspace() || endpoint.engine == Engine::SqlServer) || !review.matches(endpoint, ca, environment) {
        return Err(ProbeError::Rejected);
    }
    let mut request = Request::new(APPLY_OPERATION, endpoint, password, ca, Some(&review.object));
    request.source.read_only = false;
    request.sql = Some(review.sql());
    request.native_sql_write = Some(Payload { environment, digest: Some(&review.digest) });
    request.parameters = review.bindings.as_ref().map(|bindings| wire_parameters(&bindings.values)).transpose()?;
    Ok(request)
}

fn parse_review_response(
    response: &[u8],
    endpoint: Endpoint,
    ca: Option<&str>,
    environment: WriteEnvironment,
    sql: &str,
    bindings: Option<Bindings>,
) -> Result<SqlWriteReviewOutcome, SqlWriteError> {
    let receipt = match parse_receipt(response)? {
        Receipt::Write(progress) => progress,
        Receipt::Parameters(names) if bindings.is_none() => return Ok(SqlWriteReviewOutcome::Parameters(names)),
        Receipt::Rejected(issue) => return Err(SqlWriteError::Issue(issue)),
        Receipt::Parameters(_) | Receipt::OutcomeUnknown => return Err(ProbeError::InvalidResponse.into()),
    };
    let (Some(matched_rows), Some(digest), None) = (receipt.matched_rows, receipt.digest, receipt.rows) else {
        return Err(ProbeError::InvalidResponse.into());
    };
    if receipt.object.kind != "table"
        || !valid_relation(endpoint.engine, &receipt.object)
        || matched_rows > MAX_ROWS
        || receipt.action == SqlWriteAction::Insert && matched_rows != 1
        || !valid_digest(&digest)
    {
        return Err(ProbeError::InvalidResponse.into());
    }
    Ok(SqlWriteReviewOutcome::Reviewed(Box::new(ReviewedSqlWrite {
        action: receipt.action,
        object: receipt.object,
        matched_rows,
        endpoint,
        ca: ca.map(str::to_owned),
        environment,
        sql: sql.to_owned(),
        digest,
        bindings,
        started: AtomicBool::new(false),
    })))
}

fn parse_apply_response(response: &[u8], review: &ReviewedSqlWrite) -> Result<usize, SqlWriteApplyError> {
    match parse_receipt(response) {
        Ok(Receipt::Write(receipt))
            if receipt.action == review.action
                && receipt.object == review.object
                && receipt.rows == Some(review.matched_rows)
                && receipt.matched_rows.is_none()
                && receipt.digest.is_none() =>
        {
            Ok(review.matched_rows)
        }
        Ok(Receipt::Rejected(SqlWriteIssue::Conflict)) => Err(SqlWriteApplyError::Conflict),
        Ok(Receipt::Rejected(issue)) => Err(SqlWriteApplyError::Rejected(issue)),
        _ => Err(SqlWriteApplyError::OutcomeUnknown),
    }
}

enum Receipt {
    Write(WriteReceipt),
    Parameters(Vec<String>),
    Rejected(SqlWriteIssue),
    OutcomeUnknown,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Response {
    Discovery(Discovery),
    Write(Envelope),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Discovery {
    required_parameters: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    native_sql_write: Option<WriteReceipt>,
    native_sql_write_issue: Option<IssueReceipt>,
    #[serde(default)]
    change_outcome_unknown: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteReceipt {
    action: SqlWriteAction,
    object: RemoteRelation,
    digest: Option<String>,
    matched_rows: Option<usize>,
    rows: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IssueReceipt {
    code: SqlWriteIssue,
}

fn parse_receipt(response: &[u8]) -> Result<Receipt, ProbeError> {
    if response.len() as u64 > RESPONSE_BYTES {
        return Err(ProbeError::InvalidResponse);
    }
    let response = serde_json::from_slice::<Response>(response).map_err(|_| ProbeError::InvalidResponse)?;
    let reply = match response {
        Response::Discovery(discovery) if valid_parameter_names(&discovery.required_parameters) => {
            return Ok(Receipt::Parameters(discovery.required_parameters));
        }
        Response::Discovery(_) => return Err(ProbeError::InvalidResponse),
        Response::Write(reply) => reply,
    };
    match (reply.native_sql_write, reply.native_sql_write_issue, reply.change_outcome_unknown) {
        (Some(receipt), None, false) => Ok(Receipt::Write(receipt)),
        (None, Some(issue), false) if issue.code != SqlWriteIssue::CommitUnconfirmed => Ok(Receipt::Rejected(issue.code)),
        (None, Some(issue), true) if issue.code == SqlWriteIssue::CommitUnconfirmed => Ok(Receipt::OutcomeUnknown),
        _ => Err(ProbeError::InvalidResponse),
    }
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::super::Engine;
    use super::*;
    use database::SqlParameter;
    use serde_json::{Value, json};

    fn endpoint(engine: Engine) -> Endpoint {
        Endpoint::parse_for(engine, "operator@localhost:5432 fixture").unwrap()
    }

    fn object() -> Value {
        json!({"schema":"Odd.Schema","name":"a\"b","kind":"table"})
    }

    fn review_receipt(action: &str, rows: usize) -> Value {
        json!({"native_sql_write":{"action":action,"object":object(),"digest":"abc".repeat(21)+"d","matched_rows":rows}})
    }

    fn review() -> ReviewedSqlWrite {
        let SqlWriteReviewOutcome::Reviewed(review) = parse_review_response(
            &serde_json::to_vec(&review_receipt("update", 2)).unwrap(),
            endpoint(Engine::Postgres),
            Some("test-ca"),
            WriteEnvironment::Development,
            " /* retained */ UPDATE \"Odd.Schema\".\"a\"\"b\" SET flag = TRUE WHERE id = 7;\r\n",
            None,
        )
        .unwrap() else {
            panic!("expected a reviewed SQL statement");
        };
        *review
    }

    #[test]
    fn sql_write_review_and_apply_keep_identical_sql_and_exact_scope() {
        let review = review();
        let endpoint = endpoint(Engine::Postgres);
        let reviewed = review_request(&endpoint, "credential", Some("test-ca"), WriteEnvironment::Development, review.sql(), None).unwrap();
        let applied = apply_request(&endpoint, "credential", Some("test-ca"), WriteEnvironment::Development, &review).unwrap();
        let reviewed = serde_json::to_value(reviewed).unwrap();
        let applied = serde_json::to_value(applied).unwrap();
        assert_eq!(reviewed["operation"], REVIEW_OPERATION);
        assert_eq!(applied["operation"], APPLY_OPERATION);
        assert_eq!(reviewed["source"]["read_only"], true);
        assert_eq!(applied["source"]["read_only"], false);
        assert_eq!(reviewed["sql"], review.sql());
        assert_eq!(applied["sql"], reviewed["sql"]);
        assert_eq!(applied["object"], object());
        assert!(reviewed.get("object").is_none());
        assert!(reviewed.get("parameters").is_none());
        assert!(applied.get("parameters").is_none());
        assert!(reviewed["native_sql_write"].get("digest").is_none());
        assert_eq!(applied["native_sql_write"]["digest"], "abc".repeat(21) + "d");
        assert_eq!(applied["native_sql_write"]["environment"], "development");
        assert!(matches!(apply_request(&endpoint, "credential", Some("changed-ca"), WriteEnvironment::Development, &review), Err(ProbeError::Rejected)));
        assert!(matches!(apply_request(&endpoint, "credential", Some("test-ca"), WriteEnvironment::Staging, &review), Err(ProbeError::Rejected)));
        let mut other_endpoint = endpoint.clone();
        other_endpoint.database = "another".into();
        assert!(matches!(apply_request(&other_endpoint, "credential", Some("test-ca"), WriteEnvironment::Development, &review), Err(ProbeError::Rejected)));
    }

    #[test]
    fn sql_server_writes_are_reviewed_and_applied_like_the_others() {
        let endpoint = Endpoint::parse_for(Engine::SqlServer, "operator@localhost:1433 fixture").unwrap();
        let sql = "UPDATE [dbo].[t] SET [name] = N'x' WHERE [id] = 1";
        let reviewed = review_request(&endpoint, "credential", Some("test-ca"), WriteEnvironment::Staging, sql, None).unwrap();
        // The SQL Server wire gate, which every request passes before the driver starts, admits it.
        assert_eq!(reviewed.validate_wire(), Ok(()));
        let reviewed = serde_json::to_value(reviewed).unwrap();
        assert_eq!(
            (&reviewed["operation"], &reviewed["source"]["engine"], &reviewed["source"]["read_only"]),
            (&json!(REVIEW_OPERATION), &json!("sqlserver"), &json!(true))
        );
        let receipt =
            json!({"native_sql_write":{"action":"update","object":{"schema":"dbo","name":"t","kind":"table"},"digest":"a".repeat(64),"matched_rows":1}});
        let SqlWriteReviewOutcome::Reviewed(review) =
            parse_review_response(&serde_json::to_vec(&receipt).unwrap(), endpoint.clone(), Some("test-ca"), WriteEnvironment::Staging, sql, None).unwrap()
        else {
            panic!("expected a reviewed SQL statement");
        };
        let applied = apply_request(&endpoint, "credential", Some("test-ca"), WriteEnvironment::Staging, &review).unwrap();
        assert_eq!(applied.validate_wire(), Ok(()));
        let applied = serde_json::to_value(applied).unwrap();
        assert_eq!((&applied["operation"], &applied["source"]["read_only"], &applied["sql"]), (&json!(APPLY_OPERATION), &json!(false), &json!(sql)));
        assert_eq!(applied["native_sql_write"]["digest"], "a".repeat(64));
    }

    #[test]
    fn sql_write_review_refuses_incomplete_or_unexpected_receipts() {
        let parse = |value: Value| {
            parse_review_response(
                &serde_json::to_vec(&value).unwrap(),
                endpoint(Engine::Postgres),
                None,
                WriteEnvironment::Staging,
                "DELETE FROM public.t",
                None,
            )
        };
        assert!(matches!(parse(review_receipt("delete", 0)), Ok(SqlWriteReviewOutcome::Reviewed(review)) if review.matched_rows == 0));
        for invalid in [
            review_receipt("insert", 0),
            review_receipt("update", MAX_ROWS + 1),
            review_receipt("truncate", 1),
            json!({"native_sql_write":{"action":"update","object":object(),"matched_rows":1}}),
            json!({"native_sql_write":{"action":"update","object":object(),"digest":"a".repeat(64),"matched_rows":1,"rows":1}}),
            json!({"native_sql_write":{"action":"update","object":{"schema":"public","name":"v","kind":"view"},"digest":"a".repeat(64),"matched_rows":1}}),
        ] {
            assert!(matches!(parse(invalid), Err(SqlWriteError::Driver(ProbeError::InvalidResponse))));
        }
        assert!(matches!(parse(json!({"native_sql_write_issue":{"code":"unsupported_sql"}})), Err(SqlWriteError::Issue(SqlWriteIssue::UnsupportedSql))));
    }

    #[test]
    fn sql_write_parameter_discovery_requires_an_exclusive_valid_receipt() {
        let parse = |response: &[u8], bindings| {
            parse_review_response(response, endpoint(Engine::Postgres), None, WriteEnvironment::Staging, "UPDATE public.t SET x={{first}}", bindings)
        };
        let discovery = br#"{"required_parameters":["first","second"]}"#;
        assert!(matches!(parse(discovery, None), Ok(SqlWriteReviewOutcome::Parameters(names)) if names == ["first", "second"]));
        let bindings = Bindings { names: vec!["first".into()], values: BTreeMap::from([("first".into(), SqlParameter::Null)]) };
        assert!(matches!(parse(discovery, Some(bindings)), Err(SqlWriteError::Driver(ProbeError::InvalidResponse))));
        for receipt in [
            br#"{"required_parameters":[]}"#.as_slice(),
            br#"{"required_parameters":["item","item"]}"#,
            br#"{"required_parameters":["9bad"]}"#,
            br#"{"required_parameters":["item"],"required_parameters":["other"]}"#,
            br#"{"required_parameters":["item"],"native_sql_write":null}"#,
            br#"{"required_parameters":["item"],"native_sql_write_issue":{"code":"failed"}}"#,
            br#"{"required_parameters":["item"],"change_outcome_unknown":false}"#,
        ] {
            assert!(matches!(parse(receipt, None), Err(SqlWriteError::Driver(ProbeError::InvalidResponse))));
        }
        assert!(matches!(
            parse(br#"{"native_sql_write_issue":{"code":"invalid_parameters"}}"#, None),
            Err(SqlWriteError::Issue(SqlWriteIssue::InvalidParameters))
        ));
    }

    #[test]
    fn sql_write_apply_reuses_only_the_reviewed_typed_bindings() {
        let endpoint = endpoint(Engine::Postgres);
        let sql = "UPDATE \"Odd.Schema\".\"a\"\"b\" SET flag={{flag}}, label={{label}}, rank={{rank}}, ratio={{ratio}} WHERE id={{id}}";
        let bindings = Bindings {
            names: ["flag", "label", "rank", "ratio", "id"].into_iter().map(str::to_owned).collect(),
            values: BTreeMap::from([
                ("flag".into(), SqlParameter::Boolean(true)),
                ("label".into(), SqlParameter::Text("literal '; DROP TABLE".into())),
                ("rank".into(), SqlParameter::Integer(i64::MIN)),
                ("ratio".into(), SqlParameter::Real(-0.125)),
                ("id".into(), SqlParameter::Null),
            ]),
        };
        let review = review_request(&endpoint, "credential", None, WriteEnvironment::Development, sql, Some(&bindings)).unwrap();
        let review = serde_json::to_value(review).unwrap();
        let outcome = parse_review_response(
            &serde_json::to_vec(&review_receipt("update", 2)).unwrap(),
            endpoint.clone(),
            None,
            WriteEnvironment::Development,
            sql,
            Some(bindings),
        );
        let Ok(SqlWriteReviewOutcome::Reviewed(receipt)) = outcome else {
            panic!("expected a reviewed SQL statement");
        };
        let apply = apply_request(&endpoint, "credential", None, WriteEnvironment::Development, &receipt).unwrap();
        let apply = serde_json::to_value(apply).unwrap();
        assert_eq!(apply["sql"], sql);
        assert_eq!(apply["parameters"], review["parameters"]);
        assert_eq!(
            apply["parameters"],
            json!({
                "flag": {"kind":"boolean", "text":"true"},
                "label": {"kind":"text", "text":"literal '; DROP TABLE"},
                "rank": {"kind":"integer", "text":i64::MIN.to_string()},
                "ratio": {"kind":"real", "text":"-1.25e-1"},
                "id": {"kind":"null"},
            })
        );
        assert_eq!(receipt.bindings().unwrap().names, ["flag", "label", "rank", "ratio", "id"]);
        assert_eq!(parse_apply_response(br#"{"required_parameters":["flag"]}"#, &receipt), Err(SqlWriteApplyError::OutcomeUnknown));
        assert_eq!(
            parse_apply_response(br#"{"native_sql_write_issue":{"code":"invalid_parameters"}}"#, &receipt),
            Err(SqlWriteApplyError::Rejected(SqlWriteIssue::InvalidParameters))
        );
    }

    #[test]
    fn sql_write_apply_checks_receipt_count_and_never_hides_uncertain_commit() {
        let review = review();
        let applied = json!({"native_sql_write":{"action":"update","object":object(),"rows":2}});
        let parse = |value: Value| parse_apply_response(&serde_json::to_vec(&value).unwrap(), &review);
        assert_eq!(parse(applied.clone()), Ok(2));
        assert_eq!(parse(json!({"native_sql_write_issue":{"code":"conflict"}})), Err(SqlWriteApplyError::Conflict));
        assert_eq!(parse(json!({"native_sql_write_issue":{"code":"unsupported_target"}})), Err(SqlWriteApplyError::Rejected(SqlWriteIssue::UnsupportedTarget)));
        for (field, invalid) in [("action", json!("delete")), ("rows", json!(1)), ("object", json!({"schema":"other","name":"a\"b","kind":"table"}))] {
            let mut receipt = applied.clone();
            receipt["native_sql_write"][field] = invalid;
            assert_eq!(parse(receipt), Err(SqlWriteApplyError::OutcomeUnknown));
        }
        for invalid in [
            json!({"native_sql_write_issue":{"code":"commit_unconfirmed"},"change_outcome_unknown":true}),
            json!({"native_sql_write_issue":{"code":"conflict"},"change_outcome_unknown":true}),
            json!({"native_sql_write_issue":{"code":"commit_unconfirmed"}}),
        ] {
            assert_eq!(parse(invalid), Err(SqlWriteApplyError::OutcomeUnknown));
        }
        assert_eq!(parse_apply_response(b"{partial", &review), Err(SqlWriteApplyError::OutcomeUnknown));
    }
}
