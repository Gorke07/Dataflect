//! `diagnose-query` for PostgreSQL (`diagnosePostgresSQL` in `native_sql_diagnosis.go`): whether the editor's
//! statement would parse and resolve, found by preparing it in a read-only transaction and never running it.

use serde::Serialize;

use crate::issue::Issue;
use crate::parameters::{self, Site};
use crate::postgres::{self, DEFAULT_OPERATION_TIMEOUT, session_issue};
use crate::source::Source;
use crate::sql_check::{self, Rejection};

/// The longest SQL a diagnosis looks at (`validateReadSQLSize`).
const MAX_SQL_BYTES: usize = 128 * 1024;

/// `sqlDiagnosis`.
#[derive(Debug, Serialize)]
pub struct Diagnosis {
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    position: Option<usize>,
}

impl Diagnosis {
    fn kind(kind: &'static str) -> Self {
        Self { kind, position: None }
    }
}

/// `prepareDiagnosisText`: the statement with `$N` in place of each `{{name}}`, checked as a query plan would be.
fn prepare_text(statement: &str) -> Result<(String, Vec<Site>), Rejection> {
    let mut sites = Vec::new();
    let mut text = statement.to_owned();
    if statement.contains("{{") {
        sites = parameters::sites(statement)?;
        text = parameters::discover(statement, &sites)?;
    }
    sql_check::explain_check(&text)?;
    Ok((text, sites))
}

/// `sqlDiagnosisPosition`: PostgreSQL counts characters from one, the editor addresses UTF-8 bytes.
fn byte_position(statement: &str, position: u32) -> Option<usize> {
    let position = usize::try_from(position).ok()?.checked_sub(1)?;
    statement.char_indices().map(|(offset, _)| offset).chain(std::iter::once(statement.len())).nth(position)
}

/// `originalDiagnosisPosition`: the position in the editor's text, where a position inside `$N` points at the start of
/// its `{{name}}`.
fn original_position(rewritten: &str, sites: &[Site], position: u32) -> Option<usize> {
    let position = byte_position(rewritten, position)?;
    let mut removed = 0;
    for (index, site) in sites.iter().enumerate() {
        let start = site.start - removed;
        if position < start {
            break;
        }
        let marker = parameters::marker(index).len();
        if position < start + marker {
            return Some(site.start);
        }
        removed += site.end - site.start - marker;
    }
    Some(position + removed)
}

/// `diagnose-query` for a read-only PostgreSQL connection.
pub async fn diagnose(source: &Source, sql: &str) -> Result<Diagnosis, Issue> {
    // The Go driver diagnoses only PostgreSQL and answers any other engine without connecting.
    if source.engine != "postgres" || sql.trim().is_empty() || sql.len() > MAX_SQL_BYTES || sql.contains('\0') {
        return Ok(Diagnosis::kind("unsupported"));
    }
    let (statement, sites) = match prepare_text(sql) {
        Ok(prepared) => prepared,
        Err(Rejection::Lexical) => return Ok(Diagnosis::kind("syntax")),
        Err(Rejection::Other) => return Ok(Diagnosis::kind("unsupported")),
    };
    postgres::settings(source)?;
    postgres::with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| {
        let client = &session.client;
        client.batch_execute("BEGIN READ ONLY").await.map_err(session_issue)?;
        let standard = client.simple_query("SHOW standard_conforming_strings").await.map_err(session_issue)?;
        let on = standard.iter().any(|message| match message {
            tokio_postgres::SimpleQueryMessage::Row(row) => row.get(0) == Some("on"),
            _ => false,
        });
        if !on {
            return Ok(Diagnosis::kind("unsupported"));
        }
        // Parse and Describe only: the statement is never bound or run.
        let diagnosis = match client.prepare(&statement).await {
            Ok(_) => Diagnosis::kind("valid"),
            Err(error) => {
                let Some(server) = error.as_db_error() else { return Err(session_issue(error)) };
                let kind = match server.code().code() {
                    "42601" => "syntax",
                    "42P01" => "unknown_table",
                    "42703" => "unknown_column",
                    "42P18" | "42P08" => "indeterminate_parameter",
                    _ => return Err(session_issue(error)),
                };
                let position = match server.position() {
                    Some(tokio_postgres::error::ErrorPosition::Original(position)) => original_position(&statement, &sites, *position),
                    _ => None,
                };
                Diagnosis { kind, position }
            }
        };
        // The Go driver rolls back in a deferred call and ignores its result.
        let _ = client.batch_execute("ROLLBACK").await;
        Ok(diagnosis)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_diagnosis_positions() {
        assert_eq!(byte_position("SELECT é, x", 1), Some(0));
        assert_eq!(byte_position("SELECT é, x", 9), Some(9));
        assert_eq!(byte_position("SELECT é, x", 12), Some(12));
        assert_eq!(byte_position("SELECT é, x", 13), None);
        assert_eq!(byte_position("SELECT", 0), None);
        let original = "SELECT {{long_name}}, nope";
        let (rewritten, sites) = prepare_text(original).unwrap();
        assert_eq!(rewritten, "SELECT $1, nope");
        // Inside `$1` points at `{{long_name}}`; after it, the offset grows by what the marker replaced.
        assert_eq!(original_position(&rewritten, &sites, 8), Some(7));
        assert_eq!(original_position(&rewritten, &sites, 9), Some(7));
        assert_eq!(original_position(&rewritten, &sites, 12), Some(original.find("nope").unwrap()));
        assert_eq!(original_position(&rewritten, &sites, 3), Some(2));
    }
}
