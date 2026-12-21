//! `native-migration-review` and `native-migration-apply` for MySQL and MariaDB (`native_migration_apply_mysql.go`):
//! nullable `INT` columns that one table of the source database has at its end, added to the same table of the target
//! database with one `ALTER TABLE … ALGORITHM=INSTANT`, when the definitions prove nothing else differs.
//!
//! The source stays in a read-only transaction that pins the table's metadata until the target answers. A review reads
//! the target in its own read-only transaction; an apply holds `LOCK TABLES … WRITE` on a session that is closed
//! afterwards, since `START TRANSACTION` would release the lock.

use std::cell::Cell as Flag;
use std::collections::HashSet;

use serde::Serialize;

use crate::browse::Object;
use crate::issue::Issue;
use crate::migration::{BUDGET, DigestSource, Input, Receipt, Step, Stop, compatible, policy_allows, valid_name, witness};
use crate::mysql::{self, Conn, Error};
use crate::mysql_catalog as catalog;
use crate::schema::{SchemaError, Table};
use crate::source::Source;

/// A failure before it is read as an issue: one already named, the budget or SIGTERM, or a database error with the
/// server's error number when it gave one.
enum Fail {
    Stop(Stop),
    Interrupted,
    Database(Option<u16>),
}

impl From<Error> for Fail {
    fn from(error: Error) -> Self {
        match error {
            Error::Timeout => Self::Interrupted,
            Error::Server { number, .. } => Self::Database(Some(number)),
            _ => Self::Database(None),
        }
    }
}

impl From<SchemaError> for Fail {
    fn from(error: SchemaError) -> Self {
        if crate::postgres::Failure::interrupted(&error) { Self::Interrupted } else { Self::Database(error.mysql_number()) }
    }
}

impl From<Stop> for Fail {
    fn from(stop: Stop) -> Self {
        Self::Stop(stop)
    }
}

impl From<Issue> for Fail {
    fn from(issue: Issue) -> Self {
        match issue {
            Issue::Timeout | Issue::Cancelled => Self::Interrupted,
            _ => Self::Database(None),
        }
    }
}

impl crate::postgres::Failure for Fail {
    fn interrupted(&self) -> bool {
        matches!(self, Self::Interrupted)
    }

    fn connect_failed(_: Issue) -> Self {
        Self::Database(None)
    }
}

impl mysql::ConnFailure for Fail {}

/// `mysqlMigrationFailure`: the issue of a failure, `fallback` when nothing names it. Once the statement was sent, an
/// unnamed failure may hide its implicit commit.
fn failure(fail: Fail, fallback: Stop, submitted: bool) -> Stop {
    let unknown = if submitted { Stop::CommitUnconfirmed } else { fallback };
    match fail {
        Fail::Stop(stop) => stop,
        Fail::Interrupted => {
            if submitted {
                Stop::CommitUnconfirmed
            } else {
                Stop::Cancelled
            }
        }
        Fail::Database(Some(1044 | 1142 | 1143 | 1227)) => Stop::RequiresReviewPrivileges,
        Fail::Database(Some(1054 | 1060 | 1146)) => Stop::Stale,
        Fail::Database(Some(1205 | 1213)) => Stop::LockUnavailable,
        Fail::Database(Some(1845 | 1846)) => Stop::UnsupportedPlan,
        Fail::Database(_) => unknown,
    }
}

fn target_failure(fail: Fail) -> Stop {
    failure(fail, Stop::TargetUnavailable, false)
}

/// `mysqlMigrationSourceFailure`: the source's grants are not the user's to fix here.
fn source_failure(fail: Fail) -> Stop {
    match failure(fail, Stop::SourceUnavailable, false) {
        Stop::RequiresReviewPrivileges => Stop::SourceUnavailable,
        stop => stop,
    }
}

/// `validNativeMySQLMigration`: nullable `INT` columns added to one table, over direct connections.
pub(crate) fn valid(target: &Source, input: &Input) -> bool {
    let ssh = Source::uses_ssh;
    let plaintext = |source: &Source| source.local_plaintext == Some(true);
    if plaintext(target) || plaintext(&input.source) || ssh(target) || ssh(&input.source) {
        return false;
    }
    let first = &input.steps[0];
    if !valid_name(&first.table) || !crate::migration::valid_digest(&first.source_witness) || !crate::migration::valid_digest(&first.target_witness) {
        return false;
    }
    let mut seen = HashSet::new();
    input.steps.iter().all(|step| {
        step.table == first.table
            && step.source_witness == first.source_witness
            && step.target_witness == first.target_witness
            && valid_name(&step.column)
            && step.add_type == "int"
            && step.data_type == "int"
            && step.add_default.is_empty()
            && seen.insert(step.column.to_lowercase())
    })
}

/// The server a table lives on (`mysqlMigrationServer`), as the digest records it.
#[derive(Serialize)]
#[allow(non_snake_case)]
struct Server {
    Flavor: String,
    Version: String,
    ID: String,
    CaseMode: i64,
}

/// `nativeMySQLMigrationServer`: MySQL 8.4 or MariaDB 10.11, 11.4 or 11.8 without Galera, identified by its UUID; a
/// target must be writable and take InnoDB table locks.
async fn server(conn: &mut Conn, target: bool) -> Result<Server, Fail> {
    let row = catalog::row(
        conn,
        "SELECT VERSION(),@@version_comment,@@lower_case_table_names,
		@@global.read_only,@@session.innodb_table_locks",
        &[],
    )
    .await?;
    let value = |index: usize| row.get(index).cloned().flatten().ok_or(Fail::Database(None));
    let (version, comment) = (value(0)?, value(1)?);
    let number = |text: String| text.parse::<i64>().map_err(|_| Fail::Database(None));
    // database/sql reads a Boolean from "1" or "0".
    let flag = |text: String| match text.as_str() {
        "1" | "t" | "T" | "true" | "TRUE" | "True" => Ok(true),
        "0" | "f" | "F" | "false" | "FALSE" | "False" => Ok(false),
        _ => Err(Fail::Database(None)),
    };
    let case_mode = number(value(2)?)?;
    let (read_only, table_locks) = (flag(value(3)?)?, flag(value(4)?)?);
    let flavor = mysql::server_flavor(&version, &comment).unwrap_or_default().to_owned();
    let release = mysql::backup_version(&version, &flavor);
    if !(0..=2).contains(&case_mode) || target && (read_only || !table_locks) {
        return Err(Stop::UnsupportedPlan.into());
    }
    let id = if flavor == "mysql" && release.starts_with("8.4.") {
        let row = catalog::row(conn, "SELECT @@global.server_uuid", &[]).await?;
        row.first().cloned().flatten().ok_or(Fail::Database(None))?
    } else if flavor == "mariadb" && ["10.11.", "11.4.", "11.8."].iter().any(|line| release.starts_with(line)) {
        // Every long-term line has the identity (`server_uid`), the Galera switch and the InnoDB dictionary view
        // (`INNODB_SYS_TABLES`) this reads, and plans the same `ADD COLUMN` under `LOCK TABLES`.
        let row = catalog::row(conn, "SELECT @@global.server_uid,@@global.wsrep_provider", &[]).await?;
        let (id, provider) = (row.first().cloned().flatten(), row.get(1).cloned().flatten());
        let (Some(id), Some(provider)) = (id, provider) else { return Err(Fail::Database(None)) };
        if provider != "none" {
            return Err(Stop::UnsupportedPlan.into());
        }
        id
    } else {
        return Err(Stop::UnsupportedPlan.into());
    };
    if id.is_empty() || id.len() > 128 {
        return Err(Stop::UnsupportedPlan.into());
    }
    Ok(Server { Flavor: flavor, Version: version, ID: id, CaseMode: case_mode })
}

/// `mysqlMigrationCatalogScope`: a visible InnoDB base table outside the system databases; gone is stale.
async fn scope(conn: &mut Conn, object: &Object) -> Result<(), Fail> {
    let statement = format!(
        "SELECT TABLE_TYPE,COALESCE(ENGINE,'')
		FROM INFORMATION_SCHEMA.TABLES WHERE TABLE_SCHEMA=? AND TABLE_NAME=?
		AND BINARY TABLE_SCHEMA=BINARY ? AND BINARY TABLE_NAME=BINARY ? AND {} AND LOWER(TABLE_SCHEMA) NOT IN ('information_schema','mysql','performance_schema','sys')",
        crate::mysql_data::CURRENT_SCHEMA
    );
    let (schema, name) = (object.schema.as_str(), object.name.as_str());
    let (rows, _) = catalog::rows(conn, &statement, &[schema, name, schema, name], 1).await?;
    let Some(row) = rows.first() else { return Err(Stop::Stale.into()) };
    let (Some(kind), Some(engine)) = (&row[0], &row[1]) else { return Err(Fail::Database(None)) };
    if kind != "BASE TABLE" || engine != "InnoDB" {
        return Err(Stop::UnsupportedPlan.into());
    }
    Ok(())
}

/// `holdMySQLMigrationTable`: a read that holds the table's metadata lock until the transaction ends.
async fn hold(conn: &mut Conn, object: &Object) -> Result<(), Fail> {
    let rows = conn.query(&format!("SELECT 1 FROM {} LIMIT 0", catalog::qualified(object))).await?;
    rows.close().await?;
    Ok(())
}

/// `mysqlMigrationTableProof`: the table's catalog entry, verified against its definition, with an append proof and
/// neither foreign keys nor triggers.
async fn table_proof(conn: &mut Conn, object: &Object, server: &Server, target: bool) -> Result<Table, Fail> {
    let grants = crate::mysql_schema::read_grants(conn, &object.schema, target).await?;
    if !grants.has(&object.name, "SELECT")
        || !grants.has(&object.name, "TRIGGER")
        || target && (!grants.has(&object.name, "ALTER") || !grants.on_schema("LOCK TABLES"))
    {
        return Err(Stop::RequiresReviewPrivileges.into());
    }
    let present: HashSet<String> = if server.Flavor == "mysql" {
        ["STATISTICS.IS_VISIBLE", "STATISTICS.EXPRESSION"].map(str::to_owned).into()
    } else {
        ["STATISTICS.IGNORED".to_owned()].into()
    };
    let queries = crate::mysql_schema::catalog_queries(&present, true);
    let mut reader = crate::mysql_schema::TableReader { conn, schema: &object.schema, name: &object.name };
    let snapshot = crate::schema::collect(&mut reader, "mysql", vec![object.clone()], &queries).await?;
    let (ansi_quotes, escape) = catalog::ddl_mode(conn).await?;
    let dialect = crate::mysql_schema::migration_dialect(conn).await?;
    let Some(mut table) = snapshot.tables.into_iter().next() else { return Err(Fail::Database(None)) };
    let mut budget = crate::schema::BYTE_LIMIT as isize;
    let settings = crate::mysql_schema::DdlSettings { ansi_quotes, escape, dialect: &dialect };
    // Outgoing foreign keys are not followed while the target is locked.
    crate::mysql_schema::verify_table(conn, &grants, &mut table, &HashSet::new(), &settings, &mut budget, false).await?;
    if table.migration_append.is_none() || !table.foreign_keys.is_empty() || table.facets.keys().any(|facet| facet.starts_with("trigger ")) {
        return Err(Stop::UnsupportedPlan.into());
    }
    Ok(table)
}

/// `mysqlMigrationTableID`: the InnoDB dictionary's id for the table, matched only by a unique plain spelling.
async fn table_id(conn: &mut Conn, object: &Object, server: &Server) -> Result<String, Fail> {
    let dictionary = if server.Flavor == "mariadb" { "INNODB_SYS_TABLES" } else { "INNODB_TABLES" };
    let name = format!("{}/{}", object.schema, object.name);
    let lower = name.to_lowercase();
    let (matching, arguments): (&str, Vec<&str>) = if server.CaseMode == 0 {
        ("NAME=? AND BINARY NAME=BINARY ?", vec![&name, &name])
    } else {
        ("(NAME=? OR NAME=LOWER(?)) AND BINARY LOWER(CONVERT(NAME USING utf8mb4))=BINARY ?", vec![&name, &name, &lower])
    };
    let statement = format!("SELECT TABLE_ID FROM INFORMATION_SCHEMA.{dictionary} WHERE {matching} LIMIT 2");
    let (rows, _) = catalog::rows(conn, &statement, &arguments, 2).await?;
    let id = match rows.first() {
        // Scanning NULL into a string fails.
        Some(row) => row[0].clone().ok_or(Fail::Database(None))?,
        None => String::new(),
    };
    if rows.len() > 1 || id.is_empty() || id == "0" {
        return Err(Stop::UnsupportedPlan.into());
    }
    Ok(id)
}

/// `mysqlMigrationPlainDictionaryName`: letters, digits and underscores, which the dictionary stores unescaped.
fn plain_dictionary_name(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|byte| byte == b'_' || byte.is_ascii_alphanumeric())
}

/// `enforceMySQLMigrationPolicy`: the profile's database, and the target database it resolves to.
fn enforce_policy(target: &Source, input: &Input) -> Result<(), Stop> {
    policy_allows(target, &input.environment)?;
    if target.database != input.target_schema {
        let mut scoped = target.clone();
        scoped.database.clone_from(&input.target_schema);
        policy_allows(&scoped, &input.environment)?;
    }
    Ok(())
}

/// `planMySQLNativeMigration`: the one statement adding the submitted columns, which must be exactly what the source
/// table has after the target's.
fn plan(want: &Table, got: &Table, steps: &[Step], flavor: &str) -> Result<String, Stop> {
    if steps.is_empty() {
        return Err(Stop::UnsupportedPlan);
    }
    let witness_of = |table: &Table| table.migration_append.as_ref().map(witness).unwrap_or_default();
    if witness_of(want) != steps[0].source_witness || witness_of(got) != steps[0].target_witness {
        return Err(Stop::Stale);
    }
    let n = got.columns.len();
    let (Some(a), Some(b)) = (want.migration_append.as_ref(), got.migration_append.as_ref()) else { return Err(Stop::UnsupportedPlan) };
    if want.columns.len() != n + steps.len()
        || a.columns.len() != n + steps.len()
        || b.columns.len() != n
        || !compatible(want, got)
        || a.structure != b.structure
        || want.columns[..n] != got.columns[..]
        || a.columns[..n] != b.columns[..]
    {
        return Err(Stop::UnsupportedPlan);
    }
    let data_type = if flavor == "mariadb" { "int(11)" } else { "int" };
    let mut clauses = Vec::with_capacity(steps.len() + 1);
    for (index, step) in steps.iter().enumerate() {
        let (column, proof) = (&want.columns[n + index], &a.columns[n + index]);
        if column.name != step.column
            || proof.name != step.column
            || column.data_type != data_type
            || !column.nullable
            || column.primary_key != 0
            || column.default.as_deref().is_some_and(|default| default != "NULL")
            || proof.add_type != "mysql_integer"
            || !proof.add_default.is_empty()
            || !proof.add_default_constraint.is_empty()
        {
            return Err(Stop::UnsupportedPlan);
        }
        clauses.push(format!("ADD COLUMN {} INT NULL DEFAULT NULL", mysql::quote(&step.column)));
    }
    clauses.push("ALGORITHM=INSTANT".into());
    Ok(format!("ALTER TABLE {} {};", catalog::qualified(&got.object), clauses.join(", ")))
}

/// The digest binding a reviewed statement to both routes, both servers and the target table's dictionary id.
#[allow(clippy::too_many_arguments)]
fn digest(target: &Source, input: &Input, statement: &str, source_server: &Server, target_server: &Server, id: &str) -> Result<String, Stop> {
    #[derive(Serialize)]
    #[allow(non_snake_case)]
    struct Review<'a> {
        Kind: &'a str,
        Source: DigestSource<'a>,
        Target: DigestSource<'a>,
        SourceSchema: &'a str,
        TargetSchema: &'a str,
        Environment: &'a str,
        Step: &'a Step,
        #[serde(skip_serializing_if = "<[Step]>::is_empty")]
        AdditionalSteps: &'a [Step],
        Statement: &'a str,
        SourceServer: &'a Server,
        TargetServer: &'a Server,
        TargetTableID: &'a str,
    }
    let mut source = DigestSource::of(&input.source, input.source.read_only);
    let mut target = DigestSource::of(target, false);
    // Neither the passwords nor the client keys are part of the route.
    source.client_private_key_pem = "";
    target.client_private_key_pem = "";
    crate::schema::go_hash(&Review {
        Kind: "mysql-native-migration-append-instant-v1",
        Source: source,
        Target: target,
        SourceSchema: &input.source_schema,
        TargetSchema: &input.target_schema,
        Environment: &input.environment,
        Step: &input.steps[0],
        AdditionalSteps: &input.steps[1..],
        Statement: statement,
        SourceServer: source_server,
        TargetServer: target_server,
        TargetTableID: id,
    })
    .map_err(|_| Stop::Failed)
}

/// The target's part: its server, the lock or snapshot, the plan and, for an apply, the statement.
#[allow(clippy::too_many_arguments)]
async fn on_target(
    conn: &mut Conn,
    source_conn: &mut Conn,
    apply: bool,
    target: &Source,
    input: &Input,
    objects: (&Object, &Object),
    desired: &Table,
    source_server: &Server,
    committing: &Flag<bool>,
) -> Result<Receipt, Stop> {
    let (src, dst) = objects;
    let target_server = server(conn, true).await.map_err(target_failure)?;
    if source_server.Flavor != target_server.Flavor || source_server.ID == target_server.ID && src == dst {
        return Err(Stop::UnsupportedPlan);
    }
    if apply {
        // START TRANSACTION would release the table lock: the one ALTER and every recheck stay on this session.
        conn.exec("SET SESSION autocommit=0, lock_wait_timeout=2, innodb_lock_wait_timeout=2").await.map_err(|error| target_failure(error.into()))?;
        scope(conn, dst).await.map_err(target_failure)?;
        conn.exec(&format!("LOCK TABLES {} WRITE", catalog::qualified(dst))).await.map_err(|error| target_failure(error.into()))?;
    } else {
        catalog::begin_read_only(conn).await.map_err(|error| target_failure(error.into()))?;
        scope(conn, dst).await.map_err(target_failure)?;
        hold(conn, dst).await.map_err(target_failure)?;
    }
    scope(conn, dst).await.map_err(target_failure)?;
    let id = table_id(conn, dst, &target_server).await.map_err(target_failure)?;
    let current = table_proof(conn, dst, &target_server, true).await.map_err(target_failure)?;
    let statement = plan(desired, &current, &input.steps, &target_server.Flavor)?;
    let digest = digest(target, input, &statement, source_server, &target_server, &id)?;
    if !apply {
        return Ok(Receipt { digest, statements: vec![statement], applied: 0 });
    }
    if digest != input.digest {
        return Err(Stop::Stale);
    }
    catalog::row(source_conn, "SELECT 1", &[]).await.map_err(|error| source_failure(error.into()))?;
    enforce_policy(target, input)?;
    committing.set(true);
    match conn.exec(statement.strip_suffix(';').unwrap_or(&statement)).await {
        // A full OK acknowledges the implicit commit, whatever happens to the connection afterwards.
        Ok(()) => Ok(Receipt { digest: String::new(), statements: Vec::new(), applied: input.steps.len() }),
        Err(error) => Err(failure(error.into(), Stop::Failed, true)),
    }
}

/// `runNativeMySQLMigration`, after the request checks and the policy.
pub(crate) async fn run(apply: bool, target: &Source, input: &Input) -> Result<Receipt, Stop> {
    let table = &input.steps[0].table;
    let src = Object { schema: input.source_schema.clone(), name: table.clone(), kind: "table".into() };
    let dst = Object { schema: input.target_schema.clone(), name: table.clone(), kind: "table".into() };
    if !plain_dictionary_name(&dst.schema) || !plain_dictionary_name(&dst.name) {
        return Err(Stop::UnsupportedPlan);
    }
    enforce_policy(target, input)?;
    if mysql::settings(&input.source).is_err() {
        return Err(Stop::SourceUnavailable);
    }
    let deadline = std::time::Instant::now() + BUDGET;
    let committing = Flag::new(false);
    let result = mysql::run_conn(&input.source, BUDGET, deadline, true, async |source_conn: &mut Conn| {
        catalog::begin_read_only(source_conn).await.map_err(|_| Stop::SourceUnavailable)?;
        let source_server = server(source_conn, false).await.map_err(source_failure)?;
        scope(source_conn, &src).await.map_err(source_failure)?;
        // This read pins the source table's metadata until the target answers; ordinary writes stay allowed.
        hold(source_conn, &src).await.map_err(source_failure)?;
        let desired = table_proof(source_conn, &src, &source_server, false).await.map_err(source_failure)?;
        if mysql::settings(target).is_err() {
            return Err(Fail::Stop(Stop::TargetUnavailable));
        }
        let receipt = mysql::run_conn(target, BUDGET, deadline, true, async |conn: &mut Conn| {
            on_target(conn, source_conn, apply, target, input, (&src, &dst), &desired, &source_server, &committing).await.map_err(Fail::Stop)
        })
        .await;
        receipt.map_err(|fail| Fail::Stop(target_failure(fail)))
    })
    .await;
    let stop = match result {
        Ok(receipt) => return Ok(receipt),
        Err(Fail::Stop(stop)) => stop,
        Err(Fail::Interrupted) => Stop::Cancelled,
        // Only the source's connection fails outside the work.
        Err(Fail::Database(_)) => Stop::SourceUnavailable,
    };
    Err(if stop == Stop::Cancelled && committing.get() { Stop::CommitUnconfirmed } else { stop })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pinned while the Go build still matched it byte for byte in the live tests.
    #[test]
    fn the_review_digest_is_pinned() {
        let target: Source = serde_json::from_value(serde_json::json!({
            "engine": "mysql", "host": "target.example.com", "port": 3307, "database": "app", "user": "migrator",
            "password": "secret", "ca_certificate_pem": "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n",
            "client_certificate_pem": "-----BEGIN CERTIFICATE-----\nMIID\n-----END CERTIFICATE-----\n",
            "client_private_key_pem": "-----BEGIN PRIVATE KEY-----\nMIIE\n-----END PRIVATE KEY-----\n",
            "mysql_session_time_zone": "+03:00",
        }))
        .unwrap();
        let step = |column: &str| {
            serde_json::json!({
                "table": "tablö", "column": column, "add_type": "column", "data_type": "varchar(20)",
                "source_witness": "a".repeat(64), "target_witness": "b".repeat(64),
            })
        };
        let input: Input = serde_json::from_value(serde_json::json!({
            "source": {
                "engine": "mysql", "host": "source.example.com", "port": 3306, "database": "app", "user": "reader",
                "password": "secret", "read_only": true,
                "ca_certificate_pem": "-----BEGIN CERTIFICATE-----\nMIIC\n-----END CERTIFICATE-----\n",
            },
            "source_schema": "şema", "target_schema": "şema", "environment": "production",
            "steps": [step("isim"), step("soyad")],
        }))
        .unwrap();
        let server = |id: &str| Server { Flavor: "mysql".into(), Version: "8.4.3".into(), ID: id.into(), CaseMode: 0 };
        let statement = "ALTER TABLE `şema`.`tablö` ADD COLUMN `isim` varchar(20), ADD COLUMN `soyad` varchar(20), ALGORITHM=INSTANT;";
        let (source_server, target_server) = (server("3e11fa47-71ca-11e1-9e33-c80aa9429562"), server("4f22fb58-82db-22f2-af44-d91bb0530673"));
        assert_eq!(
            digest(&target, &input, statement, &source_server, &target_server, "1234").unwrap(),
            "52b5eee5e2fb52c4f70c51084408d3854721664f9ce874b1fbd94da317c09238"
        );
    }
}
