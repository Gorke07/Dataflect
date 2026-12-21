//! Validate complete script receipts from the companion driver.

use super::{
    Endpoint, Grid, MAX_SQL_BYTES, Preview, ProbeError, QUERY_ROWS, QueryCancellation, Request, SqlSpan, run_reporting, valid_parameter_names, wire_parameters,
};
use crate::workbench::database_glue::sql_parameters::Bindings;
use futures::channel::oneshot;
use serde::Deserialize;
use std::ops::Range;

const SCRIPT_RESPONSE_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(in super::super) enum ScriptError {
    Driver(ProbeError),
    Issue(ScriptIssueCode, Option<usize>),
}

impl From<ProbeError> for ScriptError {
    fn from(error: ProbeError) -> Self {
        Self::Driver(error)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(in super::super) enum ScriptIssueCode {
    InvalidRequest,
    InvalidScript,
    InvalidParameters,
    UnsupportedStatement,
    Failed,
    Cancelled,
    Timeout,
    AuthenticationFailed,
    PermissionDenied,
    TlsFailed,
    ConnectionFailed,
    SyntaxError,
    /// A PostgreSQL connection that reached CockroachDB: refused at login, before any statement.
    EngineMismatch,
    UnsupportedServerVersion,
    TransactionRetry,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptReply {
    #[serde(default, deserialize_with = "present")]
    query_script: Option<Vec<ScriptGrid>>,
    #[serde(default, deserialize_with = "present")]
    query_script_issue: Option<ScriptIssue>,
    #[serde(default, deserialize_with = "present")]
    required_parameters: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptGrid {
    sql_span: SqlSpan,
    grid: Grid,
    #[serde(rename = "query_elapsed_ms")]
    _elapsed_ms: u64,
    #[serde(default, deserialize_with = "present")]
    parameter_names: Option<Vec<String>>,
}

fn present<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(deserializer: D) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

#[derive(Debug)]
pub(in super::super) struct ScriptResult {
    pub(in super::super) preview: Preview,
    pub(in super::super) parameter_names: Vec<String>,
}

#[derive(Debug)]
pub(in super::super) enum ScriptOutcome {
    Results(Vec<ScriptResult>),
    Parameters(Vec<String>),
}

pub(in super::super) struct SqlScript<'a> {
    pub(in super::super) sql: &'a str,
    pub(in super::super) ranges: &'a [Range<usize>],
    pub(in super::super) bindings: Option<&'a Bindings>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptIssue {
    code: ScriptIssueCode,
    statement: Option<usize>,
}

pub(in super::super) fn query_script(
    endpoint: Endpoint,
    password: String,
    ca: Option<&str>,
    input: SqlScript<'_>,
    cancellation: &QueryCancellation,
    started: oneshot::Sender<()>,
) -> Result<ScriptOutcome, ScriptError> {
    let SqlScript { sql, ranges, bindings } = input;
    if cancellation.is_cancelled() {
        return Err(ProbeError::Cancelled.into());
    }
    if sql.len() > MAX_SQL_BYTES || sql.contains('\0') || ranges.is_empty() || ranges.len() > database::MAX_SCRIPT_STATEMENTS {
        return Err(ScriptError::Issue(ScriptIssueCode::InvalidScript, None));
    }
    let spans: Vec<_> = ranges.iter().map(|range| SqlSpan { start: range.start, end: range.end }).collect();
    let mut request = Request::new("native-query-script", &endpoint, &password, ca, None);
    request.sql = Some(sql);
    request.sql_script = Some(&spans);
    request.parameters = bindings.map(|bindings| wire_parameters(&bindings.values)).transpose()?;
    let reply: ScriptReply = run_reporting(request, cancellation, SCRIPT_RESPONSE_BYTES, Some(started))?;
    reply.into_outcome(&spans, bindings.map(|bindings| bindings.names.as_slice()))
}

impl ScriptReply {
    fn into_outcome(self, spans: &[SqlSpan], submitted: Option<&[String]>) -> Result<ScriptOutcome, ScriptError> {
        match (self.query_script, self.query_script_issue, self.required_parameters) {
            (Some(results), None, None) if results.len() == spans.len() => {
                let mut union = Vec::new();
                let mut previews = Vec::with_capacity(results.len());
                for (result, span) in results.into_iter().zip(spans) {
                    if result.sql_span != *span || result.parameter_names.as_ref().is_some_and(|names| !valid_parameter_names(names) || submitted.is_none()) {
                        return Err(ProbeError::InvalidResponse.into());
                    }
                    let parameter_names = result.parameter_names.unwrap_or_default();
                    for name in &parameter_names {
                        if !union.contains(name) {
                            union.push(name.clone());
                        }
                    }
                    previews.push(ScriptResult { preview: result.grid.into_preview(QUERY_ROWS, true)?, parameter_names });
                }
                if union != submitted.unwrap_or_default() {
                    return Err(ProbeError::InvalidResponse.into());
                }
                Ok(ScriptOutcome::Results(previews))
            }
            (None, None, Some(names)) if submitted.is_none() && valid_parameter_names(&names) => Ok(ScriptOutcome::Parameters(names)),
            (None, Some(issue), None)
                if issue.statement.is_none_or(|ordinal| issue.code != ScriptIssueCode::InvalidParameters && (1..=spans.len()).contains(&ordinal)) =>
            {
                Err(ScriptError::Issue(issue.code, issue.statement))
            }
            _ => Err(ProbeError::InvalidResponse.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn script_receipts_bind_every_grid_to_the_expected_byte_span() {
        let spans = [SqlSpan { start: 0, end: 8 }, SqlSpan { start: 10, end: 18 }];
        let receipt = |start: usize, end: usize| serde_json::json!({"sql_span":{"start":start,"end":end},"grid":{"columns":["value"],"rows":[],"more_rows":false,"hidden_columns":0},"query_elapsed_ms":0});
        let parse = |json| serde_json::from_value::<ScriptReply>(json).unwrap().into_outcome(&spans, None);
        assert!(matches!(parse(serde_json::json!({"query_script":[receipt(0,8),receipt(10,18)]})), Ok(ScriptOutcome::Results(results)) if results.len() == 2));
        for results in [vec![receipt(0, 8)], vec![receipt(10, 18), receipt(0, 8)], vec![receipt(0, 8), receipt(10, 17)]] {
            assert_eq!(parse(serde_json::json!({"query_script":results})).unwrap_err(), ScriptError::Driver(ProbeError::InvalidResponse));
        }
        assert_eq!(
            parse(serde_json::json!({"query_script_issue":{"code":"unsupported_statement","statement":2}})).unwrap_err(),
            ScriptError::Issue(ScriptIssueCode::UnsupportedStatement, Some(2))
        );
        for issue in [serde_json::json!({"code":"failed","statement":0}), serde_json::json!({"code":"failed","statement":3})] {
            assert_eq!(parse(serde_json::json!({"query_script_issue":issue})).unwrap_err(), ScriptError::Driver(ProbeError::InvalidResponse));
        }
        assert_eq!(
            parse(serde_json::json!({"query_script":[receipt(0,8),receipt(10,18)],"query_script_issue":{"code":"failed"}})).unwrap_err(),
            ScriptError::Driver(ProbeError::InvalidResponse)
        );
    }

    #[test]
    fn script_parameter_receipts_require_ordered_discovery_and_the_exact_bound_union() {
        use serde_json::json;

        let spans = [SqlSpan { start: 0, end: 8 }, SqlSpan { start: 10, end: 18 }];
        let names = ["first", "optional", "next"].map(String::from);
        let parse = |json, submitted: Option<&[String]>| {
            serde_json::from_value::<ScriptReply>(json).map_err(|_| ProbeError::InvalidResponse)?.into_outcome(&spans, submitted)
        };
        let result = |start, end, names| {
            json!({"sql_span":{"start":start,"end":end},"grid":{"columns":["value"],"rows":[],"more_rows":false,"hidden_columns":0},
                   "query_elapsed_ms":0,"parameter_names":names})
        };
        let first = result(0, 8, json!(["first", "optional"]));
        let second = result(10, 18, json!(["optional", "next"]));
        assert!(matches!(parse(json!({"required_parameters":names}), None), Ok(ScriptOutcome::Parameters(found)) if found == names));
        let Ok(ScriptOutcome::Results(results)) = parse(json!({"query_script":[first, second]}), Some(&names)) else { panic!("bound results required") };
        assert_eq!(results[0].parameter_names, ["first", "optional"]);
        assert_eq!(results[1].parameter_names, ["optional", "next"]);

        let invalid = ScriptError::Driver(ProbeError::InvalidResponse);
        for receipt in [
            json!({"required_parameters":[]}),
            json!({"required_parameters":["first","first"]}),
            json!({"required_parameters":["1invalid"]}),
            json!({"required_parameters":null}),
            json!({"required_parameters":["first"],"query_script":null}),
            json!({"required_parameters":["first"],"query_script":[first,second]}),
            json!({"required_parameters":["first"],"query_script_issue":{"code":"failed"}}),
            json!({"query_script":[first,second]}),
        ] {
            assert_eq!(parse(receipt, None).unwrap_err(), invalid);
        }
        for receipt in [
            json!({"required_parameters":names}),
            json!({"query_script":[first,result(10,18,json!(["first"]))]}),
            json!({"query_script":[first,result(10,18,json!(["next","next"]))]}),
            json!({"query_script":[first,result(10,18,json!(["next","unexpected"]))]}),
            json!({"query_script":[result(0,8,json!(["optional","first"])),second]}),
            json!({"query_script":[result(0,8,json!(null)),second]}),
            json!({"query_script":[first,second],"query_script_issue":{"code":"failed"}}),
            json!({"query_script_issue":{"code":"invalid_parameters","statement":1}}),
        ] {
            assert_eq!(parse(receipt, Some(&names)).unwrap_err(), invalid);
        }
        assert_eq!(
            parse(json!({"query_script_issue":{"code":"invalid_parameters"}}), Some(&names)).unwrap_err(),
            ScriptError::Issue(ScriptIssueCode::InvalidParameters, None)
        );
    }
}
