//! `native-query-script` for PostgreSQL and MySQL (`native_query_script.go`): up to eight read-only statements of the
//! editor's script, each prepared first and then run in one repeatable-read, read-only transaction.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::io::Write;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::issue::Issue;
use crate::parameters::{self, Parameter, SiteError};
use crate::postgres::{self, Grid, session_issue};
use crate::source::Source;
use crate::spans::{self, Scan, Span};
use crate::sql_check::Dialect;

/// Statements a script may run (`nativeQueryScriptLimit`).
pub const STATEMENT_LIMIT: usize = 8;
/// The bytes one statement's grid may take, leaving room for its span and names (`nativeQueryScriptGridBytes`).
const GRID_BYTES: usize = (1 << 20) - 4096;
/// The longest script (`validateReadSQLSize`).
const MAX_SQL_BYTES: usize = 128 * 1024;
/// The occurrences of parameters across the script (`maxQueryParameterOccurrences`).
const MAX_OCCURRENCES: usize = 128;
/// The distinct parameter names across the script (`maxQueryParameterNames`).
const MAX_NAMES: usize = 24;
/// What the driver writes to stderr once every statement is prepared, when asked to (`queryScriptStarted`).
const STARTED: &[u8] = b"DATAFLECT_SQL_SCRIPT_STARTED\n";

/// A script run request.
pub struct ScriptRequest<'a> {
    pub sql: &'a str,
    pub spans: &'a [Span],
    pub parameters: Option<&'a BTreeMap<String, Parameter>>,
    pub row_limit: Option<i64>,
    pub timeout_seconds: Option<i64>,
}

/// `nativeQueryScriptResult`.
#[derive(Debug, Serialize)]
pub struct ScriptResult {
    sql_span: Span,
    grid: Grid,
    query_elapsed_ms: u128,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    parameter_names: Vec<String>,
}

/// `nativeQueryScriptIssue`.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct ScriptIssue {
    code: &'static str,
    #[serde(skip_serializing_if = "is_zero")]
    statement: usize,
}

fn is_zero(statement: &usize) -> bool {
    *statement == 0
}

impl ScriptIssue {
    pub(crate) fn new(code: &'static str, statement: usize) -> Self {
        Self { code, statement }
    }

    /// `queryScriptFailure`: the read issue's code, with no statement for a failure to reach or log in to the server.
    fn failure(issue: &Issue, statement: usize) -> Self {
        let code = issue.code();
        // A server that is not the named engine is refused at login, before any statement.
        let statement = if matches!(code, "authentication_failed" | "tls_failed" | "connection_failed" | "engine_mismatch" | "unsupported_server_version") {
            0
        } else {
            statement
        };
        Self { code, statement }
    }
}

/// What a script run yields.
pub enum Outcome {
    Results(Vec<ScriptResult>),
    Required(Vec<String>),
    Issue(ScriptIssue),
}

/// One statement of the script after its checks (`nativeScriptStatement`).
struct Statement {
    span: Span,
    sites: Vec<parameters::Site>,
    names: Vec<String>,
}

/// `validQueryScriptSpans`: one to eight ordered, non-empty statement ranges on character boundaries.
fn valid_spans(script: &str, spans: &[Span]) -> bool {
    if script.trim().is_empty() || script.len() > MAX_SQL_BYTES || script.contains('\0') || spans.is_empty() || spans.len() > STATEMENT_LIMIT {
        return false;
    }
    let mut previous = 0;
    for span in spans {
        if span.start < previous
            || span.start >= span.end
            || span.end > script.len()
            || !script.is_char_boundary(span.start)
            || !script.is_char_boundary(span.end)
        {
            return false;
        }
        previous = span.end;
    }
    true
}

/// `validateNativeScriptStatements`: each statement read-only on its own and the parameters within their limits.
fn statements(script: &str, spans: &[Span], dialect: Dialect) -> Result<(Vec<Statement>, Vec<String>), ScriptIssue> {
    let mut statements = Vec::with_capacity(spans.len());
    let mut required: Vec<String> = Vec::new();
    let mut occurrences = 0;
    for (index, span) in spans.iter().enumerate() {
        let original = &script[span.start..span.end];
        let unsupported = ScriptIssue::new("unsupported_statement", index + 1);
        let sites = match parameters::scan_sites_in(original, true, dialect) {
            Ok(sites) => sites,
            Err(SiteError::Occurrences) => return Err(ScriptIssue::new("invalid_parameters", 0)),
            Err(_) => return Err(unsupported),
        };
        let rewritten = if dialect == Dialect::Postgres { parameters::rewrite(original, &sites, None) } else { parameters::rewrite_marks(original, &sites) };
        if !crate::sql_check::bound_allowed_in(&rewritten, dialect) {
            return Err(unsupported);
        }
        occurrences += sites.len();
        let mut names: Vec<String> = Vec::new();
        for site in &sites {
            if !names.contains(&site.name) {
                names.push(site.name.clone());
            }
            if !required.contains(&site.name) {
                required.push(site.name.clone());
            }
        }
        if occurrences > MAX_OCCURRENCES || required.len() > MAX_NAMES {
            return Err(ScriptIssue::new("invalid_parameters", 0));
        }
        statements.push(Statement { span: *span, sites, names });
    }
    Ok((statements, required))
}

/// Whether the session still reads strings as the script was checked for.
async fn standard_strings(client: &tokio_postgres::Client) -> Result<bool, Issue> {
    let standard = client.simple_query("SHOW standard_conforming_strings").await.map_err(session_issue)?;
    Ok(standard.iter().any(|message| matches!(message, tokio_postgres::SimpleQueryMessage::Row(row) if row.get(0) == Some("on"))))
}

/// The budget and row limit of a script request, or `None` when the request is invalid.
fn limits(request: &ScriptRequest<'_>) -> Option<(Duration, usize)> {
    if !valid_spans(request.sql, request.spans) {
        return None;
    }
    let budget = match request.timeout_seconds {
        None => postgres::DEFAULT_OPERATION_TIMEOUT,
        Some(seconds @ 1..=90) => Duration::from_secs(seconds.unsigned_abs()),
        Some(_) => return None,
    };
    let row_limit = match request.row_limit {
        None => 200,
        Some(limit @ (50 | 200 | 500 | 1000)) => limit.unsigned_abs() as usize,
        Some(_) => return None,
    };
    Some((budget, row_limit))
}

/// Tell the editor every statement is prepared, when it asked to know.
fn report_started() {
    if std::env::var_os("DATAFLECT_SQL_SCRIPT_PROGRESS").is_some_and(|value| value == "1") {
        // A closed stderr must not stop an otherwise valid script.
        let _ = std::io::stderr().write_all(STARTED);
    }
}

/// `executeNativeQueryScript` for a read-only MySQL or MariaDB connection.
async fn run_mysql(source: &Source, request: &ScriptRequest<'_>) -> Outcome {
    use crate::mysql::{AnyRows, Conn, Error};
    let Some((budget, row_limit)) = limits(request) else { return Outcome::Issue(ScriptIssue::new("invalid_request", 0)) };
    let deadline = Instant::now() + budget;
    let statement = Cell::new(0);
    let result = crate::mysql::with_conn_limits(source, budget, deadline, true, async |conn: &mut Conn| {
        conn.exec("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ").await?;
        conn.exec("START TRANSACTION READ ONLY").await?;
        let session_text = |value: &Option<Vec<u8>>| value.as_deref().map(|bytes| String::from_utf8_lossy(bytes).into_owned()).ok_or(Error::Failed);
        let mut rows = conn.query("SELECT @@session.sql_mode, VERSION(), @@version_comment").await?;
        let row = rows.next().await?.ok_or(Error::Failed)?;
        rows.close().await?;
        let [mode, version, comment] = row.as_slice() else { return Err(Error::Failed) };
        let (mode, version, comment) = (session_text(mode)?, session_text(version)?, session_text(comment)?);
        if let Some(flavor) = crate::mysql::server_flavor(&version, &comment) {
            crate::mysql::set_preview_deadline(conn, flavor, deadline.into()).await?;
        }
        let dialect = Dialect::mysql(&mode);
        if spans::scan_in(request.sql, Scan::All(STATEMENT_LIMIT), dialect).ok().as_deref() != Some(request.spans) {
            return Ok(Outcome::Issue(ScriptIssue::new("invalid_script", 0)));
        }
        let (statements, required) = match statements(request.sql, request.spans, dialect) {
            Ok(checked) => checked,
            Err(issue) => return Ok(Outcome::Issue(issue)),
        };
        if request.parameters.is_none() && !required.is_empty() {
            conn.exec("ROLLBACK").await?;
            return Ok(Outcome::Required(required));
        }
        if parameters::script_values(&required, request.parameters).is_none() {
            return Ok(Outcome::Issue(ScriptIssue::new("invalid_parameters", 0)));
        }
        let mut prepared = Vec::with_capacity(statements.len());
        for (index, checked) in statements.iter().enumerate() {
            statement.set(index + 1);
            let text = parameters::rewrite_marks(&request.sql[checked.span.start..checked.span.end], &checked.sites);
            let arguments = match request.parameters {
                Some(values) => checked
                    .sites
                    .iter()
                    .map(|site| values.get(&site.name).ok_or(()).and_then(parameters::typed))
                    .collect::<Result<Vec<_>, ()>>()
                    .map_err(|()| Error::Failed)?,
                None => Vec::new(),
            };
            prepared.push((conn.prepare(&text).await?, arguments));
        }
        statement.set(1);
        report_started();
        let mut results = Vec::with_capacity(prepared.len());
        for (index, (prepared, arguments)) in prepared.iter_mut().enumerate() {
            statement.set(index + 1);
            // A function in an earlier statement may change how its session reads SQL.
            if index > 0 {
                let mut rows = conn.query("SELECT @@session.sql_mode").await?;
                let row = rows.next().await?.ok_or(Error::Failed)?;
                rows.close().await?;
                if session_text(row.first().ok_or(Error::Failed)?)? != mode {
                    return Ok(Outcome::Issue(ScriptIssue::new("invalid_script", index + 1)));
                }
            }
            let started = Instant::now();
            let rows = conn.execute(prepared, arguments).await?;
            let grid = crate::mysql::collect_grid(AnyRows::Binary(rows), row_limit, Some(GRID_BYTES)).await?;
            results.push(ScriptResult {
                sql_span: statements[index].span,
                grid,
                query_elapsed_ms: started.elapsed().as_millis(),
                parameter_names: statements[index].names.clone(),
            });
        }
        statement.set(0);
        conn.exec("ROLLBACK").await?;
        Ok(Outcome::Results(results))
    })
    .await;
    result.unwrap_or_else(|issue| Outcome::Issue(ScriptIssue::failure(&issue, statement.get())))
}

/// `executeNativeQueryScript` for a read-only PostgreSQL, MySQL or MariaDB connection.
pub async fn run(source: &Source, request: &ScriptRequest<'_>) -> Outcome {
    if source.engine == "mysql" {
        return run_mysql(source, request).await;
    }
    let invalid = Outcome::Issue(ScriptIssue::new("invalid_request", 0));
    let Some((budget, row_limit)) = limits(request) else { return invalid };
    if let Err(issue) = postgres::settings(source) {
        return Outcome::Issue(ScriptIssue::failure(&issue, 0));
    }
    // The statement a failure is reported for; the limits can stop the work at any point.
    let statement = Cell::new(0);
    let result = postgres::with_session(source, budget, async |session| {
        let client = &session.client;
        client.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY").await.map_err(session_issue)?;
        if !standard_strings(client).await? {
            return Ok(Outcome::Issue(ScriptIssue::new("invalid_script", 0)));
        }
        if spans::scan(request.sql, Scan::All(STATEMENT_LIMIT)).ok().as_deref() != Some(request.spans) {
            return Ok(Outcome::Issue(ScriptIssue::new("invalid_script", 0)));
        }
        let (statements, required) = match statements(request.sql, request.spans, Dialect::Postgres) {
            Ok(checked) => checked,
            Err(issue) => return Ok(Outcome::Issue(issue)),
        };
        if request.parameters.is_none() && !required.is_empty() {
            client.batch_execute("ROLLBACK").await.map_err(session_issue)?;
            return Ok(Outcome::Required(required));
        }
        let Some(values) = parameters::script_values(&required, request.parameters) else {
            return Ok(Outcome::Issue(ScriptIssue::new("invalid_parameters", 0)));
        };
        let mut prepared = Vec::with_capacity(statements.len());
        for (index, checked) in statements.iter().enumerate() {
            statement.set(index + 1);
            let text = parameters::rewrite(&request.sql[checked.span.start..checked.span.end], &checked.sites, request.parameters);
            let arguments: Vec<Option<String>> = checked.sites.iter().map(|site| values[&site.name].clone()).collect();
            prepared.push((client.prepare(&text).await.map_err(session_issue)?, arguments));
        }
        statement.set(1);
        report_started();
        let mut results = Vec::with_capacity(prepared.len());
        for (index, (prepared, arguments)) in prepared.iter().enumerate() {
            statement.set(index + 1);
            // A function in an earlier statement may change how its session reads strings.
            if index > 0 && !standard_strings(client).await? {
                return Ok(Outcome::Issue(ScriptIssue::new("invalid_script", index + 1)));
            }
            let arguments: Vec<Option<&str>> = arguments.iter().map(Option::as_deref).collect();
            let started = Instant::now();
            let grid = postgres::collect_prepared(client, prepared, &arguments, row_limit, Some(GRID_BYTES)).await?;
            results.push(ScriptResult {
                sql_span: statements[index].span,
                grid,
                query_elapsed_ms: started.elapsed().as_millis(),
                parameter_names: statements[index].names.clone(),
            });
        }
        statement.set(0);
        client.batch_execute("ROLLBACK").await.map_err(session_issue)?;
        Ok(Outcome::Results(results))
    })
    .await;
    result.unwrap_or_else(|issue| Outcome::Issue(ScriptIssue::failure(&issue, statement.get())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_script_spans() {
        let span = |start, end| Span { start, end };
        assert!(valid_spans("SELECT 1; SELECT 2", &[span(0, 9), span(10, 18)]));
        assert!(!valid_spans("SELECT 1; SELECT 2", &[span(10, 18), span(0, 9)]));
        assert!(!valid_spans("SELECT 1", &[span(0, 0)]));
        assert!(!valid_spans("SELECT 1", &[span(0, 9)]));
        assert!(!valid_spans("SELECT 'é'", &[span(0, 9)]));
        assert!(!valid_spans("SELECT 1", &[]));
        assert!(!valid_spans("  ", &[span(0, 1)]));
        assert!(!valid_spans("SELECT 1", &[span(0, 1); 9]));
        let script = "SELECT {{a}}, {{b}}; SELECT {{a}}";
        let (checked, required) = statements(script, &[span(0, 20), span(21, script.len())], Dialect::Postgres).unwrap();
        assert_eq!(required, ["a", "b"]);
        assert_eq!(checked[1].names, ["a"]);
        let postgres = Dialect::Postgres;
        assert_eq!(statements("SELECT $1", &[span(0, 9)], postgres).err().map(|issue| (issue.code, issue.statement)), Some(("unsupported_statement", 1)));
        assert_eq!(statements("DELETE FROM t", &[span(0, 13)], postgres).err().map(|issue| issue.code), Some("unsupported_statement"));
        let mysql = Dialect::mysql("");
        assert_eq!(statements("SELECT ?", &[span(0, 8)], mysql).err().map(|issue| issue.code), Some("unsupported_statement"));
        assert_eq!(statements("SELECT $1", &[span(0, 9)], mysql).err().map(|issue| issue.code), None);
        assert_eq!(statements("TABLE t", &[span(0, 7)], mysql).err().map(|issue| issue.code), Some("unsupported_statement"));
    }
}
