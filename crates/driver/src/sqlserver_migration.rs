//! `native-migration-review` and `native-migration-apply` for SQL Server: the nullable columns a source table has
//! after the target's, added to the target table when the two snapshots prove that nothing else differs.
//!
//! The migration is granted as a SQL Server write is: only by an exact rule of a classifying machine policy, checked
//! before the driver connects, before the first statement and before the commit. An apply locks each table, takes the
//! target's snapshot in the same serializable transaction, runs the statements the review showed, and commits only
//! when the target's tables then match the source's. Any enabled DDL trigger stops it, as do triggers the login
//! cannot rule out.

use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use serde::Serialize;

use crate::migration::{DigestSource, Input, Receipt, Step, Stop, additions, compatible, complete, postimage, tables, valid_digest};
use crate::schema::Snapshot;
use crate::source::Source;
use crate::sqlserver::{quote, valid_direct_source, valid_identifier};
use crate::sqlserver_schema::SnapshotError;
use crate::tds::{self, Conn, Param, Token, Value};

/// The source's snapshot, two of the target's and the statements, within one budget that ends before the app's
/// 35-second deadline for a migration.
const BUDGET: Duration = Duration::from_secs(30);

/// The session every statement runs under: errors end the transaction, locks wait 2 s, and columns are declared
/// with the settings a snapshot expects.
pub(crate) const SESSION: &str = "SET XACT_ABORT ON; SET LOCK_TIMEOUT 2000; SET ANSI_PADDING ON; SET ANSI_NULLS ON; SET ANSI_WARNINGS ON;
	SET QUOTED_IDENTIFIER ON; SET CONCAT_NULL_YIELDS_NULL ON; SET ARITHABORT ON; SET NUMERIC_ROUNDABORT OFF";

/// Whether enabled DDL triggers exist, and whether the login can see every one of them: database triggers need
/// `VIEW DEFINITION` on the database, server triggers `VIEW ANY DEFINITION`. Logon triggers do not fire on DDL.
const DDL_TRIGGERS: &str = "SELECT CAST(CASE WHEN HAS_PERMS_BY_NAME(NULL,NULL,'VIEW ANY DEFINITION')=1
	 AND HAS_PERMS_BY_NAME(NULL,'DATABASE','VIEW DEFINITION')=1 THEN 1 ELSE 0 END AS bit),
	CAST(CASE WHEN EXISTS(SELECT 1 FROM sys.triggers WHERE parent_class=0 AND is_disabled=0)
	 OR EXISTS(SELECT 1 FROM sys.server_triggers AS t WHERE t.is_disabled=0
	  AND EXISTS(SELECT 1 FROM sys.server_trigger_events AS e WHERE e.object_id=t.object_id AND e.type_desc<>'LOGON'))
	THEN 1 ELSE 0 END AS bit)";

const IDENTITY: &str = "SELECT o.object_id,CONVERT(varchar(33),o.create_date,126) FROM sys.objects AS o
	JOIN sys.schemas AS s ON s.schema_id=o.schema_id WHERE o.type='U'
	AND CONVERT(varbinary(256),s.name)=CONVERT(varbinary(256),@schema) AND CONVERT(varbinary(256),o.name)=CONVERT(varbinary(256),@name)";

/// The database by name and by its broker GUID, which no other database shares, with its default collation.
pub(crate) const DATABASE: &str = "SELECT DB_NAME(),CONVERT(varchar(36),d.service_broker_guid),CONVERT(varchar(33),d.create_date,126),
	CONVERT(nvarchar(128),DATABASEPROPERTYEX(DB_NAME(),'Collation')) FROM sys.databases AS d WHERE d.database_id=DB_ID()";

/// The type a column of `family` is added with, from the catalog spelling: built-in types only, sizes in their
/// canonical decimal spelling within SQL Server's bounds.
pub(crate) fn column_type(family: &str, data_type: &str) -> Option<String> {
    let number = |text: &str, lower: i64, upper: i64| text.parse::<i64>().ok().filter(|value| (lower..=upper).contains(value) && value.to_string() == text);
    let arguments = data_type.strip_prefix(family).and_then(|rest| rest.strip_prefix('(')).and_then(|rest| rest.strip_suffix(')'));
    let valid = match family {
        "tinyint" | "smallint" | "int" | "bigint" | "bit" | "float" | "real" | "money" | "smallmoney" | "date" | "datetime" | "smalldatetime"
        | "uniqueidentifier" => data_type == family,
        "decimal" | "numeric" => arguments
            .and_then(|args| args.split_once(','))
            .is_some_and(|(precision, scale)| number(precision, 1, 38).is_some_and(|precision| number(scale, 0, precision).is_some())),
        "time" | "datetime2" | "datetimeoffset" => arguments.is_some_and(|args| number(args, 0, 7).is_some()),
        "varchar" | "varbinary" => arguments.is_some_and(|args| args == "max" || number(args, 1, 8000).is_some()),
        "char" | "binary" => arguments.is_some_and(|args| number(args, 1, 8000).is_some()),
        "nvarchar" => arguments.is_some_and(|args| args == "max" || number(args, 1, 4000).is_some()),
        "nchar" => arguments.is_some_and(|args| number(args, 1, 4000).is_some()),
        _ => false,
    };
    valid.then(|| data_type.to_owned())
}

/// Character and binary types, whose declaration depends on ANSI_PADDING.
pub(crate) fn padded(family: &str) -> bool {
    matches!(family, "varchar" | "char" | "nvarchar" | "nchar" | "varbinary" | "binary")
}

/// Character types, which take the database's default collation when added.
fn collated(family: &str) -> bool {
    matches!(family, "varchar" | "char" | "nvarchar" | "nchar")
}

/// The steps a SQL Server request may carry: tables and columns SQL Server can name, witnesses, and nullable columns
/// of a type this driver adds, each once.
pub(crate) fn valid(target: &Source, input: &Input) -> bool {
    if !valid_direct_source(target) || !valid_direct_source(&input.source) {
        return false;
    }
    let mut seen = HashSet::new();
    input.steps.iter().all(|step| {
        valid_identifier(&step.table)
            && valid_identifier(&step.column)
            && valid_digest(&step.source_witness)
            && valid_digest(&step.target_witness)
            && step.add_type.strip_prefix("sqlserver_").is_some_and(|family| column_type(family, &step.data_type).is_some())
            && step.add_default.is_empty()
            && seen.insert((step.table.to_lowercase(), step.column.to_lowercase()))
    })
}

/// A table of the target as the digest records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[allow(non_snake_case)]
struct Identity {
    ObjectID: i64,
    Created: String,
}

/// The target database as the digest records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[allow(non_snake_case)]
struct Database {
    Name: String,
    Broker: String,
    Created: String,
    #[serde(skip)]
    collation: String,
}

/// Every row of a statement's first result, the reply read to its end.
async fn query(conn: &mut Conn, sql: &str, arguments: &[(&str, Param<'_>)]) -> Result<Vec<Vec<Value>>, tds::Error> {
    conn.query(sql, arguments).await?;
    let mut rows = Vec::new();
    let mut results = 0;
    while let Some(token) = conn.next().await? {
        match token {
            Token::Columns(_) => results += 1,
            Token::Row(row) if results == 1 => rows.push(row),
            _ => {}
        }
    }
    Ok(rows)
}

/// A lock wait that ran out or a deadlock.
pub(crate) fn lock_error(error: &tds::Error) -> bool {
    matches!(error, tds::Error::Server(server) if matches!(server.number, 1222 | 1205))
}

fn text(value: &Value) -> Result<String, Stop> {
    crate::sqlserver::nullable_text(value).ok().flatten().ok_or(Stop::Failed)
}

/// No enabled DDL trigger can run code during the change, and the login can see every trigger that might.
async fn no_ddl_triggers(conn: &mut Conn) -> Result<(), Stop> {
    let rows = query(conn, DDL_TRIGGERS, &[]).await.map_err(|_| Stop::TargetUnavailable)?;
    let [visible, present] = rows.first().map(Vec::as_slice).ok_or(Stop::Failed)? else { return Err(Stop::Failed) };
    let flag = |value: &Value| crate::sqlserver::flag(value).map_err(|_| Stop::Failed);
    if !flag(visible)? {
        return Err(Stop::RequiresReviewPrivileges);
    }
    if flag(present)? {
        return Err(Stop::EventTriggers);
    }
    Ok(())
}

/// Whether the login may alter the table, as `ALTER TABLE` needs.
async fn may_alter(conn: &mut Conn, schema: &str, table: &str) -> Result<bool, Stop> {
    let name = format!("{}.{}", quote(schema), quote(table));
    let rows = query(conn, "SELECT CAST(CASE WHEN HAS_PERMS_BY_NAME(@name,'OBJECT','ALTER')=1 THEN 1 ELSE 0 END AS bit)", &[("name", Param::Text(&name))])
        .await
        .map_err(|_| Stop::TargetUnavailable)?;
    crate::sqlserver::flag(rows.first().and_then(|row| row.first()).ok_or(Stop::Failed)?).map_err(|_| Stop::Failed)
}

async fn identity(conn: &mut Conn, schema: &str, table: &str) -> Result<Option<Identity>, Stop> {
    let rows = query(conn, IDENTITY, &[("schema", Param::Text(schema)), ("name", Param::Text(table))]).await.map_err(|_| Stop::TargetUnavailable)?;
    match rows.as_slice() {
        [] => Ok(None),
        [row] => {
            let [id, created] = row.as_slice() else { return Err(Stop::Failed) };
            let id = crate::sqlserver::int(id).map_err(|_| Stop::Failed)?;
            Ok(Some(Identity { ObjectID: id, Created: text(created)? }))
        }
        _ => Err(Stop::Failed),
    }
}

async fn read_database(conn: &mut Conn) -> Result<Database, Stop> {
    let rows = query(conn, DATABASE, &[]).await.map_err(|_| Stop::TargetUnavailable)?;
    let [name, broker, created, collation] = rows.first().map(Vec::as_slice).ok_or(Stop::Failed)? else { return Err(Stop::Failed) };
    Ok(Database { Name: text(name)?, Broker: text(broker)?, Created: text(created)?, collation: text(collation)? })
}

/// The statements of the submitted steps, which must be exactly the additions the snapshots prove, table by table in
/// byte order. A character column must carry the target database's default collation, which it takes when added.
fn plan(desired: &Snapshot, current: &Snapshot, submitted: &[Step], touched: &[String], schema: &str, collation: &str) -> Result<Vec<String>, Stop> {
    if !complete(desired) || !complete(current) {
        return Err(Stop::UnsupportedPlan);
    }
    let (wanted, found) = (tables(desired), tables(current));
    let mut statements = Vec::with_capacity(submitted.len());
    for name in touched {
        let (Some(want), Some(got)) = (wanted.get(name.as_str()), found.get(name.as_str())) else { return Err(Stop::Stale) };
        if !compatible(want, got) {
            return Err(Stop::UnsupportedPlan);
        }
        let steps = additions(want, got)?;
        let offset = statements.len();
        if steps.len() > submitted.len() - offset || steps[..] != submitted[offset..offset + steps.len()] {
            return Err(Stop::Stale);
        }
        for (step, column) in steps.iter().zip(&want.columns[got.columns.len()..]) {
            let family = step.add_type.strip_prefix("sqlserver_").ok_or(Stop::UnsupportedPlan)?;
            let data_type = column_type(family, &step.data_type).ok_or(Stop::UnsupportedPlan)?;
            let options: [String; 3] = serde_json::from_str(&column.options).map_err(|_| Stop::UnsupportedPlan)?;
            if !options[0].is_empty() || !options[1].is_empty() || collated(family) != !options[2].is_empty() || collated(family) && options[2] != collation {
                return Err(Stop::UnsupportedPlan);
            }
            statements.push(format!("ALTER TABLE {}.{} ADD {} {data_type} NULL;", quote(schema), quote(name), quote(&step.column)));
        }
    }
    if statements.len() != submitted.len() {
        return Err(Stop::Stale);
    }
    Ok(statements)
}

/// The digest that binds a reviewed batch to the target database, its tables and both connection routes.
fn digest(target: &Source, input: &Input, statements: &[String], database: &Database, identities: &BTreeMap<String, Identity>) -> Result<String, Stop> {
    #[derive(Serialize)]
    #[allow(non_snake_case)]
    struct Review<'a> {
        Version: &'static str,
        Source: DigestSource<'a>,
        Target: DigestSource<'a>,
        SourceSchema: &'a str,
        TargetSchema: &'a str,
        Environment: &'a str,
        Steps: &'a [Step],
        Statements: &'a [String],
        Database: &'a Database,
        Targets: &'a BTreeMap<String, Identity>,
    }
    crate::schema::go_hash(&Review {
        Version: "dataflect-sqlserver-migration-v1",
        Source: DigestSource::of(&input.source, input.source.read_only),
        Target: DigestSource::of(target, false),
        SourceSchema: &input.source_schema,
        TargetSchema: &input.target_schema,
        Environment: &input.environment,
        Steps: &input.steps,
        Statements: statements,
        Database: database,
        Targets: identities,
    })
    .map_err(|_| Stop::Failed)
}

fn allowed(target: &Source, input: &Input) -> Result<(), Stop> {
    if crate::policy::sqlserver_row_write(target, &input.environment) { Ok(()) } else { Err(Stop::Denied) }
}

async fn target_snapshot(conn: &mut Conn, schema: &str) -> Result<Snapshot, Stop> {
    crate::sqlserver_schema::snapshot_on(conn, schema).await.map_err(|error| match error {
        SnapshotError::Issue(crate::issue::Issue::Timeout | crate::issue::Issue::Cancelled) => Stop::Cancelled,
        _ => Stop::TargetUnavailable,
    })
}

/// The review or apply on the target's session, with the source's snapshot already taken.
async fn migrate(conn: &mut Conn, apply: bool, target: &Source, input: &Input, desired: &Snapshot, committing: &Cell<bool>) -> Result<Receipt, Stop> {
    query(conn, SESSION, &[]).await.map_err(|_| Stop::TargetUnavailable)?;
    if apply {
        conn.begin_serializable().await.map_err(|_| Stop::TargetUnavailable)?;
    }
    no_ddl_triggers(conn).await?;
    let mut touched: Vec<String> = input.steps.iter().map(|step| step.table.clone()).collect();
    touched.sort();
    touched.dedup();
    let schema = &input.target_schema;
    let database = read_database(conn).await?;
    let mut identities = BTreeMap::new();
    for table in &touched {
        let found = match identity(conn, schema, table).await? {
            Some(found) => found,
            None if apply => return Err(Stop::Stale),
            None => return Err(Stop::TargetUnavailable),
        };
        // A review the apply could not carry out says so now.
        if !may_alter(conn, schema, table).await? {
            return Err(Stop::RequiresReviewPrivileges);
        }
        if apply {
            let lock = format!("SELECT TOP (1) 1 FROM {}.{} WITH (TABLOCKX,HOLDLOCK)", quote(schema), quote(table));
            query(conn, &lock, &[]).await.map_err(|error| if lock_error(&error) { Stop::LockUnavailable } else { Stop::TargetUnavailable })?;
            if identity(conn, schema, table).await?.as_ref() != Some(&found) {
                return Err(Stop::Stale);
            }
        }
        identities.insert(table.clone(), found);
    }
    let current = target_snapshot(conn, schema).await?;
    let statements = match plan(desired, &current, &input.steps, &touched, schema, &database.collation) {
        Ok(statements) => statements,
        Err(_) if apply => return Err(Stop::Stale),
        Err(stop) => return Err(stop),
    };
    let digest = digest(target, input, &statements, &database, &identities)?;
    if !apply {
        return Ok(Receipt { digest, statements, applied: 0 });
    }
    if digest != input.digest {
        return Err(Stop::Stale);
    }
    allowed(target, input)?;
    for statement in &statements {
        no_ddl_triggers(conn).await?;
        query(conn, statement, &[]).await.map_err(|error| if lock_error(&error) { Stop::LockUnavailable } else { Stop::Failed })?;
    }
    // The target's tables now match the source's, and they are still the tables the review named.
    let after = target_snapshot(conn, schema).await;
    if !after.is_ok_and(|after| postimage(desired, &after, &touched)) {
        return Err(Stop::Stale);
    }
    for table in &touched {
        if identity(conn, schema, table).await?.as_ref() != identities.get(table) {
            return Err(Stop::Stale);
        }
    }
    if read_database(conn).await? != database {
        return Err(Stop::Stale);
    }
    let rows = query(conn, "SELECT CONVERT(bit,CASE WHEN XACT_STATE()=1 AND @@TRANCOUNT=1 THEN 1 ELSE 0 END)", &[]).await.map_err(|_| Stop::Failed)?;
    if !rows.first().and_then(|row| row.first()).is_some_and(|value| crate::sqlserver::flag(value).unwrap_or(false)) {
        return Err(Stop::Failed);
    }
    // The policy is read once more before the commit.
    allowed(target, input)?;
    committing.set(true);
    conn.commit().await.map_err(|_| Stop::CommitUnconfirmed)?;
    Ok(Receipt { digest: String::new(), statements: Vec::new(), applied: statements.len() })
}

/// The source schema's snapshot, on a session of its own that ends before the target's begins. A schema the login
/// cannot see is empty, and its tables are then missing from the plan.
async fn source_snapshot(source: &Source, schema: &str) -> Result<Snapshot, Stop> {
    let mut session = crate::sqlserver::connect_verified(source).await.map_err(|_| Stop::SourceUnavailable)?;
    if !crate::sqlserver_schema::supported(&session.version) {
        session.conn.close().await;
        return Err(Stop::UnsupportedPlan);
    }
    let snapshot = crate::sqlserver_schema::snapshot_on(&mut session.conn, schema).await.map_err(|error| match error {
        SnapshotError::Issue(crate::issue::Issue::Timeout | crate::issue::Issue::Cancelled) => Stop::Cancelled,
        _ => Stop::SourceUnavailable,
    });
    session.conn.close().await;
    snapshot
}

/// A review or apply between two SQL Server 2022 connections, after the request checks and the policy.
pub(crate) async fn run(apply: bool, target: &Source, input: &Input) -> Result<Receipt, Stop> {
    let deadline = std::time::Instant::now() + BUDGET;
    let mut limits = crate::postgres::Limits::new(deadline, true);
    let committing = Cell::new(false);
    let mut session = None;
    let result = limits
        .run(async {
            let desired = source_snapshot(&input.source, &input.source_schema).await?;
            session = Some(crate::sqlserver::connect_verified(target).await.map_err(|_| Stop::TargetUnavailable)?);
            let session = session.as_mut().ok_or(Stop::Failed)?;
            if !crate::sqlserver_schema::supported(&session.version) {
                return Err(Stop::UnsupportedPlan);
            }
            migrate(&mut session.conn, apply, target, input, &desired, &committing).await
        })
        .await;
    let result = match result {
        Err(Stop::Cancelled) if committing.get() => Err(Stop::CommitUnconfirmed),
        result => result,
    };
    // A failed apply ends with its session, which rolls the transaction back.
    if let Some(session) = session
        && !matches!(result, Err(Stop::Cancelled | Stop::CommitUnconfirmed))
    {
        session.conn.close().await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn column_types_are_built_in_and_canonical() {
        assert_eq!(column_type("int", "int").as_deref(), Some("int"));
        assert_eq!(column_type("int", "bigint"), None);
        assert_eq!(column_type("decimal", "decimal(10,2)").as_deref(), Some("decimal(10,2)"));
        assert_eq!(column_type("decimal", "decimal(10,11)"), None);
        assert_eq!(column_type("decimal", "decimal(39,0)"), None);
        assert_eq!(column_type("decimal", "decimal(010,2)"), None);
        assert_eq!(column_type("datetime2", "datetime2(7)").as_deref(), Some("datetime2(7)"));
        assert_eq!(column_type("datetime2", "datetime2(8)"), None);
        assert_eq!(column_type("nvarchar", "nvarchar(max)").as_deref(), Some("nvarchar(max)"));
        assert_eq!(column_type("nvarchar", "nvarchar(4001)"), None);
        assert_eq!(column_type("nchar", "nchar(max)"), None);
        assert_eq!(column_type("varbinary", "varbinary(8000)").as_deref(), Some("varbinary(8000)"));
        assert_eq!(column_type("xml", "xml"), None);
        assert_eq!(column_type("money", "money").as_deref(), Some("money"));
        assert_eq!(column_type("datetime", "datetime").as_deref(), Some("datetime"));
        assert_eq!(column_type("datetime", "datetime(3)"), None);
        assert_eq!(column_type("int", "dbo.int"), None);
        assert!(collated("nvarchar") && !collated("varbinary") && padded("varbinary"));
    }
}
