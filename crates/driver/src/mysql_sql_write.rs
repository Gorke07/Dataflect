//! The MySQL and MariaDB side of `native-sql-write-review` and `native-sql-write-apply` (`runNativeSQLWrite`,
//! `mysqlNativeImportTarget`, `applyNativeSQLWrite`): the statement checked and parsed in [`crate::sql_write`], run
//! against a visible InnoDB table without triggers whose definition, session settings, layout and matched rows the
//! digest covers.

use std::cell::Cell as Flag;
use std::collections::{BTreeMap, HashSet};

use crate::changes::{Column, WriteError};
use crate::data::{DataColumn, DataIssue};
use crate::import_values::Bound;
use crate::mysql::{self, Conn, Error};
use crate::mysql_catalog as catalog;
use crate::parameters::{Parameter, Typed};
use crate::source::Source;
use crate::sql_write::{BUDGET, Input, MAX_ROWS, Outcome, Receipt, Statement, Stop, compile, digest, policy_allows};

impl From<Error> for Stop {
    /// A connection or statement that failed outside the checks that name their own issue.
    fn from(error: Error) -> Self {
        if error == Error::Timeout { Self::Cancelled } else { Self::TargetUnavailable }
    }
}

impl mysql::ConnFailure for Stop {}

/// `nativeImportPermissionDenied` for MySQL.
fn permission_denied(number: Option<u16>) -> bool {
    matches!(number, Some(1044 | 1045 | 1142 | 1143 | 1227 | 1370))
}

fn server_number(error: &Error) -> Option<u16> {
    match error {
        Error::Server { number, .. } => Some(*number),
        _ => None,
    }
}

fn typed(args: &[Bound]) -> Vec<Typed> {
    args.iter().map(Bound::typed).collect()
}

/// A review or apply on MySQL, after the request checks.
pub(crate) async fn run(
    apply: bool,
    source: &Source,
    sql: &str,
    parameters: Option<&BTreeMap<String, Parameter>>,
    input: &Input,
    statement: &Statement,
) -> Outcome {
    if mysql::settings(source).is_err() {
        return Outcome::Stopped(Stop::TargetUnavailable);
    }
    let committing = Flag::new(false);
    let deadline = std::time::Instant::now() + BUDGET;
    let result = mysql::run_conn(source, BUDGET, deadline, false, async |conn: &mut Conn| {
        // `BeginTx` with `LevelRepeatableRead`, read-only for a review.
        conn.exec("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ").await.map_err(|_| Stop::TargetUnavailable)?;
        conn.exec(if apply { "START TRANSACTION" } else { "START TRANSACTION READ ONLY" }).await.map_err(|_| Stop::TargetUnavailable)?;
        let result = transaction(conn, apply, source, sql, parameters, input, statement, &committing).await;
        if result.is_err() && !committing.get() {
            let _ = conn.exec("ROLLBACK").await;
        }
        result
    })
    .await;
    match result {
        Ok(receipt) => Outcome::Receipt(receipt),
        Err(Stop::Cancelled) if committing.get() => Outcome::Stopped(Stop::CommitUnconfirmed),
        Err(stop) => Outcome::Stopped(stop),
    }
}

#[allow(clippy::too_many_arguments)]
async fn transaction(
    conn: &mut Conn,
    apply: bool,
    source: &Source,
    sql: &str,
    parameters: Option<&BTreeMap<String, Parameter>>,
    input: &Input,
    statement: &Statement,
    committing: &Flag<bool>,
) -> Result<Receipt, Stop> {
    let object = &statement.object;
    let (identity, fields, _) = lock_target(conn, object, apply).await.map_err(|error| target_failure(&error))?;
    let target_issue = |issue: DataIssue| if issue == DataIssue::Limit { Stop::Limit } else { Stop::UnsupportedTarget };
    let (catalog_columns, key) = crate::mysql_data::inventory(conn, object, false).await.map_err(target_issue)?;
    let (columns, primary) = crate::data::data_columns(&catalog_columns, &key, true).map_err(target_issue)?;
    let layout = crate::mysql_data::layout(conn, source, object, &columns).await.map_err(|_| Stop::UnsupportedTarget)?;
    let compiled = compile(statement, &fields, &columns, &primary, true)?;
    guard_effects(conn, statement, &columns, &fields).await?;
    let mut preimages = preimages(conn, object, &columns, &primary, &compiled.filter, &compiled.predicate_args, apply).await?;
    let mut count = preimages.len();
    if statement.action == "insert" {
        if count != 0 {
            return Err(Stop::Conflict);
        }
        count = 1;
    }
    // Matching rows may come in any order.
    preimages.sort();
    let digest = digest(sql, &input.environment, &identity, &layout, &preimages, parameters);
    let mut receipt = Receipt { action: statement.action, object: object.clone(), digest: None, matched_rows: None, rows: None };
    if !apply {
        conn.exec("ROLLBACK").await.map_err(|_| Stop::Failed)?;
        receipt.digest = Some(digest);
        receipt.matched_rows = Some(count);
        return Ok(receipt);
    }
    if input.digest.as_deref() != Some(digest.as_str()) {
        return Err(Stop::Conflict);
    }
    // `applyNativeSQLWrite`: checked keys, strict values and literal zeros in AUTO_INCREMENT columns.
    let failed = |_| Stop::Failed;
    conn.exec("SET SESSION foreign_key_checks=1, unique_checks=1").await.map_err(failed)?;
    conn.exec("SET SESSION sql_mode = CONCAT_WS(',',NULLIF(@@session.sql_mode,''),'STRICT_ALL_TABLES'), sql_notes = 1").await.map_err(failed)?;
    conn.exec("SET SESSION sql_mode=CONCAT_WS(',',NULLIF(@@session.sql_mode,''),'NO_AUTO_VALUE_ON_ZERO')").await.map_err(failed)?;
    let classified = policy_allows(source, &input.environment)?;
    // Classified deletes prove the absence of inbound foreign-key actions under the write transaction.
    let proven_delete = classified && statement.action == "delete";
    if proven_delete && !crate::mysql_data::classified_delete_proven(conn, object).await {
        return Err(Stop::Denied);
    }
    let mut prepared = conn.prepare(&compiled.statement).await.map_err(|_| Stop::TargetUnavailable)?;
    let written = match conn.execute(&mut prepared, &typed(&compiled.args)).await {
        Ok(rows) => rows.close().await,
        Err(error) => Err(error),
    };
    let affected = conn.affected_rows();
    let closed = conn.close_statement(prepared).await;
    written.map_err(|error| if permission_denied(server_number(&error)) { Stop::TargetUnavailable } else { Stop::Conflict })?;
    if affected != count as u64 {
        return Err(Stop::Conflict);
    }
    let warnings = catalog::row(conn, "SHOW COUNT(*) WARNINGS", &[]).await.map_err(|_| Stop::Failed)?;
    if warnings.first().cloned().flatten().and_then(|count| count.parse::<u64>().ok()).ok_or(Stop::Failed)? != 0 {
        return Err(Stop::Conflict);
    }
    closed.map_err(|_| Stop::Failed)?;
    if proven_delete && !crate::mysql_data::classified_delete_proven(conn, object).await {
        return Err(Stop::Denied);
    }
    // `enforceClassifiedDatabaseCommit`: the policy is read once more; a delete it newly classifies was not proven.
    if policy_allows(source, &input.environment)? && !classified && statement.action == "delete" {
        return Err(Stop::Denied);
    }
    committing.set(true);
    match conn.exec("COMMIT").await {
        Ok(()) => {
            receipt.rows = Some(count);
            Ok(receipt)
        }
        // `nativeImportKnownConflict`: a rollback the server reported, or an integrity failure.
        Err(Error::Server { state, .. }) if matches!(state.as_str(), "40000" | "40001" | "40002" | "40P01") || state.len() == 5 && state.starts_with("23") => {
            committing.set(false);
            Err(Stop::Conflict)
        }
        Err(_) => Err(Stop::CommitUnconfirmed),
    }
}

/// How `runNativeSQLWrite` reads a failure to lock the target: a missing permission or row is unavailable, anything
/// else unsupported.
fn target_failure(error: &WriteError) -> Stop {
    if permission_denied(error.error.mysql_number()) || error.error.text("") == "sql: no rows in result set" {
        Stop::TargetUnavailable
    } else {
        Stop::UnsupportedTarget
    }
}

/// `mysqlNativeImportTarget`: the table's identity as edits see it, with the session settings that change how values
/// are written, its columns as they are listed and defined, and the session's fixed offset, if it has one.
pub(crate) async fn lock_target(conn: &mut Conn, object: &crate::browse::Object, apply: bool) -> Result<(String, Vec<Column>, Option<i64>), WriteError> {
    let identity = crate::mysql_changes::identity(conn, object, apply).await?;
    let mut fields = crate::mysql_changes::columns(conn, object).await?;
    for field in &mut fields {
        field.Nullable = match field.Nullable.to_uppercase().as_str() {
            "YES" => "Yes".into(),
            "NO" => "No".into(),
            _ => return Err(WriteError::text("The destination returned invalid nullability metadata.")),
        };
    }
    let (ansi_quotes, escape) = catalog::ddl_mode(conn).await?;
    let definition = catalog::create_table(conn, object).await.ok().filter(|definition| definition.len() <= catalog::DDL_BYTE_LIMIT);
    let Some(definition) = definition else { return Err(WriteError::text("The destination definition is unavailable.")) };
    let (_, names) = catalog::create_table_fields(&definition, ansi_quotes, escape);
    if names.is_empty() || names.len() != fields.len() || names.iter().zip(&fields).any(|(name, field)| *name != field.Name) {
        return Err(WriteError::text("The destination column metadata is incomplete."));
    }
    let session = catalog::row(conn, "SELECT @@session.sql_mode, @@session.time_zone, @@system_time_zone, @@session.character_set_connection", &[]).await?;
    let session: Vec<String> = session.iter().map(catalog::text).collect::<Result<_, _>>()?;
    if session.len() != 4 {
        return Err(WriteError::text("sql: expected 4 destination arguments in Scan"));
    }
    if session[0].split(',').any(|option| matches!(option, "NO_FIELD_OPTIONS" | "NO_KEY_OPTIONS" | "NO_TABLE_OPTIONS")) {
        return Err(WriteError::text("The destination metadata is incomplete in this SQL mode."));
    }
    let (schema, name) = (object.schema.as_str(), object.name.as_str());
    let created = catalog::row(
        conn,
        "SELECT CAST(CREATE_TIME AS CHAR) FROM INFORMATION_SCHEMA.TABLES
		WHERE TABLE_SCHEMA=? AND TABLE_NAME=? AND BINARY TABLE_SCHEMA=BINARY ? AND BINARY TABLE_NAME=BINARY ?",
        &[schema, name, schema, name],
    )
    .await?;
    let created = created.first().cloned().flatten().unwrap_or_default();
    let details = [identity, created, session[0].clone(), session[1].clone(), session[2].clone(), session[3].clone()];
    let zone = crate::source::mysql_fixed_zone(&session[1]);
    let details = crate::json::go_encode(&details).map_err(|_| WriteError::text("json: unsupported value"))?;
    Ok((details, fields, zone))
}

/// `guardNativeSQLWriteEffects` for MySQL: an update must not reach a column that could change something it does not
/// name.
async fn guard_effects(conn: &mut Conn, statement: &Statement, columns: &[DataColumn], fields: &[Column]) -> Result<(), Stop> {
    if statement.action != "update" {
        return Ok(());
    }
    // Generated and indexed columns can change without a SET item.
    if fields.iter().any(|field| field.Generated) {
        return Err(Stop::UnsupportedTarget);
    }
    let protected = protected_columns(conn, &statement.object, columns).await.map_err(|_| Stop::UnsupportedTarget)?;
    if statement.assignments.iter().any(|assignment| protected.contains(&assignment.name)) {
        return Err(Stop::UnsupportedTarget);
    }
    Ok(())
}

/// `nativeDataProtectedColumns` for MySQL: every indexed column, since an inbound foreign key can be hidden by
/// privileges, after refusing a table with an `ON UPDATE` column (`verifyNativeDataMySQLColumns`).
pub(crate) async fn protected_columns(conn: &mut Conn, object: &crate::browse::Object, columns: &[DataColumn]) -> Result<HashSet<String>, Error> {
    let table = catalog::qualified(object);
    let header = |names: &[mysql::Column], want: &str| names.iter().position(|column| column.name.eq_ignore_ascii_case(want));
    {
        let mut rows = conn.query(&format!("SHOW FULL COLUMNS FROM {table}")).await?;
        let found = header(&rows.columns, "Field").zip(header(&rows.columns, "Extra"));
        let checked = async {
            let (field, extras) = found.ok_or(Error::Failed)?;
            for column in columns {
                let row = rows.next().await?.ok_or(Error::Failed)?;
                let (Some(name), Some(extra)) = (&row[field], &row[extras]) else { return Err(Error::Failed) };
                if name.as_slice() != column.name.as_bytes() || String::from_utf8_lossy(extra).to_lowercase().contains("on update") {
                    return Err(Error::Failed);
                }
            }
            if rows.next().await?.is_some() {
                return Err(Error::Failed);
            }
            Ok(())
        }
        .await;
        match checked {
            Ok(()) => rows.close().await?,
            Err(error) => {
                let _ = rows.close().await;
                return Err(error);
            }
        }
    }
    let mut rows = conn.query(&format!("SHOW INDEX FROM {table}")).await?;
    let mut protected = HashSet::new();
    let listed = async {
        let field = header(&rows.columns, "Column_name").ok_or(Error::Failed)?;
        for _ in 0..8192 {
            let Some(row) = rows.next().await? else { return Ok(()) };
            if let Some(name) = &row[field] {
                protected.insert(String::from_utf8_lossy(name).into_owned());
            }
        }
        // "index metadata limit"
        Err(Error::Failed)
    }
    .await;
    match listed {
        Ok(()) => rows.close().await?,
        Err(error) => {
            let _ = rows.close().await;
            return Err(error);
        }
    }
    Ok(protected)
}

/// `readNativeSQLWritePreimages`: the revision of each row the statement matches, at most 50, locked for an apply.
async fn preimages(
    conn: &mut Conn,
    object: &crate::browse::Object,
    columns: &[DataColumn],
    primary: &[usize],
    filter: &str,
    args: &[Bound],
    apply: bool,
) -> Result<Vec<String>, Stop> {
    let mut query = format!("{}{filter} LIMIT {}", crate::mysql_data::select(object, columns), MAX_ROWS + 1);
    if apply {
        query.push_str(" FOR UPDATE");
    }
    let mut revisions = Vec::new();
    crate::mysql_data::walk(conn, &query, &typed(args), columns, primary, &mut |_, row, _| {
        if revisions.len() == MAX_ROWS {
            return Err(DataIssue::Limit);
        }
        revisions.push(row.revision);
        Ok(())
    })
    .await
    .map_err(|issue| if issue == DataIssue::Limit { Stop::Limit } else { Stop::TargetUnavailable })?;
    Ok(revisions)
}
