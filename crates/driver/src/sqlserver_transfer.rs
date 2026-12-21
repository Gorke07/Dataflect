//! `native-data-transfer` between two SQL Server 2022 or later tables: the rows the user chose, read from the source
//! table and written to a table of the same shape, as reviewed statements or applied in one transaction.
//!
//! The request and its limits are PostgreSQL's and MySQL's (at most 50 rows, a 30-second review and a 90-second
//! apply); the keys are integer columns only, as a scan or probe reads them. The write is granted as any SQL Server
//! write is: only by an exact rule of a classifying machine policy, read before the driver connects (for a review
//! too), before the first statement and before the commit.
//!
//! Values are copied, not reinterpreted. Every target column must declare exactly the source column's type: the same
//! built-in type, length, precision, scale and collation, never an alias or CLR type. The source reads each value as
//! the bytes of its stored type and the target converts those bytes back to the same declared type, with two
//! exceptions SQL Server forces: a `float` or `real` is bound as the number itself, because no binary value converts
//! to a float, and `char`/`varchar` text travels as its UTF-16 text and is converted under the column's collation,
//! because binary converted to `varchar` takes the database's code page, not the column's. The snapshot already
//! refuses single-byte text that does not convert back to the very same bytes, so the target stores the source's
//! bytes.
//!
//! The target must pass a SQL Server write's proof (an ordinary user table with a primary key, and no trigger, foreign
//! key, check constraint, computed column, security predicate or schema-bound dependent). A `rowversion` column is
//! refused: it counts per database, so no copy can make it equal. An insert into a table with an identity column sets
//! that column explicitly under `SET IDENTITY_INSERT`, which needs ALTER on the table and can move the table's
//! identity counter even when the transfer rolls back; the review says so. An update never changes a key or identity
//! column.
//!
//! The apply locks the target table (`TABLOCKX,HOLDLOCK`) in one serializable transaction, proves its layout (the
//! database, the table and every column) again, writes each row with one statement that must change exactly one row,
//! reads every selected row back with the snapshot's encoding and compares each cell with the source's, reads the
//! source again, and commits only when all of it holds. Any failure ends the session, which rolls the transaction back.

use std::cell::Cell as Flag;
use std::collections::{HashMap, HashSet};
use std::time::Instant;

use super::{BUDGET, CANCELLED, Input, MAX_SQL_BYTES, READ_BUDGET, Receipt, Selection, Stop, inventory_issue, issue, validate};
use crate::browse::Object;
use crate::data::{self, DataColumn};
use crate::data_scan::{self, Bound, Key};
use crate::source::Source;
use crate::sqlserver::{quote, valid_direct_source, valid_identifier};
use crate::sqlserver_data::{self, Column, Read};
use crate::sqlserver_migration::{SESSION, column_type, lock_error};
use crate::sqlserver_sql_write::{ROWVERSION, permission_denied, query_raw};
use crate::tds::{self, Conn, Param, Value};

/// The source's session: one serializable transaction that only reads, so the rows it reads keep their state until
/// it ends; a lock is waited for at most two seconds, and long values are read in full.
const SOURCE_SESSION: &str =
    "SET XACT_ABORT ON; SET LOCK_TIMEOUT 2000; SET TEXTSIZE 2147483647; SET TRANSACTION ISOLATION LEVEL SERIALIZABLE; BEGIN TRANSACTION";

/// The target's session: the migration's (errors end the transaction, a lock is waited for at most two seconds, and
/// the ANSI settings), with long values read in full.
fn target_session() -> String {
    format!("{SESSION}; SET TEXTSIZE 2147483647")
}

/// The table, its snapshot columns and its key as one side reads them, under that side's lock.
struct Shape {
    catalog: Vec<Column>,
    columns: Vec<DataColumn>,
    primary: Vec<usize>,
    reads: Vec<Read>,
    keys: Vec<String>,
    bounds: Vec<Bound>,
    layout: String,
}

impl Shape {
    /// The quoted key columns and their types, in key order.
    fn key_terms(&self) -> impl Iterator<Item = (String, &str)> {
        self.keys.iter().zip(&self.primary).map(|(name, &position)| (quote(name), self.columns[position].data_type.as_str()))
    }
}

/// A selected row as one side holds it: its revision, its cell digests, its key and, when read, the image each column
/// is written back from.
struct Captured {
    revision: String,
    digests: Vec<String>,
    key: Key,
    images: Vec<Value>,
}

/// The table's columns, key and layout revision, with the refusals of a snapshot: an unsupported column type or a key
/// that is not made of integer columns is `incompatible`, a column the login cannot read leaves the side unavailable.
async fn inventory(conn: &mut Conn, source: &Source, object: &Object, unavailable: &'static str) -> Result<Shape, Stop> {
    let refused = inventory_issue(unavailable);
    let table = sqlserver_data::read_table(conn, object).await.map_err(&refused)?;
    let catalog = sqlserver_data::read_columns(conn, &table).await.map_err(&refused)?;
    let (columns, primary, reads) = sqlserver_data::shape(&catalog).map_err(&refused)?;
    let (keys, bounds) = data_scan::sqlserver_key_fields(&columns, &primary).map_err(&refused)?;
    let layout = sqlserver_data::layout(conn, source, object, &table, &catalog, &columns).await.map_err(&refused)?;
    Ok(Shape { catalog, columns, primary, reads, keys, bounds, layout })
}

/// The statement reading the selected rows and its key arguments: every row (at most one more than a snapshot reads)
/// for digest keys, or the selected keys for integer keys. `hint` is the table hint with its leading space.
fn lookup(object: &Object, shape: &Shape, input: &Input, images: bool, hint: &str) -> Result<(String, Vec<(String, i64)>), Stop> {
    if !input.indexed() {
        let statement = sqlserver_data::select_with_images(object, &shape.catalog, &shape.reads, data::MAX_ROWS + 1, hint, "", images);
        return Ok((statement, Vec::new()));
    }
    let selected: Vec<Key> = input.rows.iter().filter_map(Selection::indexed_key).collect();
    if !selected.iter().all(|key| key.len() == shape.keys.len() && data_scan::fits(key, &shape.bounds)) {
        return Err(issue("invalid_request"));
    }
    let mut bound = Vec::new();
    let mut terms = Vec::with_capacity(selected.len());
    for (index, key) in selected.iter().enumerate() {
        let prefix = format!("q{index}x");
        let parts: Vec<String> = shape.key_terms().enumerate().map(|(part, (name, kind))| format!("{name}=CONVERT({kind},@{prefix}{part})")).collect();
        terms.push(format!("({})", parts.join(" AND ")));
        bound.extend(data_scan::sqlserver_bind(&prefix, key));
    }
    let tail = format!(" WHERE {}", terms.join(" OR "));
    Ok((sqlserver_data::select_with_images(object, &shape.catalog, &shape.reads, selected.len() + 1, hint, &tail, images), bound))
}

/// The selected rows the lookup finds, with their images when it reads them. A keyed lookup finding another row is
/// a conflict.
async fn capture(
    conn: &mut Conn,
    (statement, bound): &(String, Vec<(String, i64)>),
    shape: &Shape,
    keys: &HashSet<String>,
    images: bool,
    unavailable: &'static str,
) -> Result<HashMap<String, Captured>, Stop> {
    let keyed = !bound.is_empty();
    let arguments = data_scan::sqlserver_arguments(bound);
    let mut captured = HashMap::with_capacity(keys.len());
    let mut visit = |row: data::DataRow, values: &[Value], written: &[Value]| {
        let identity = row.key.concat();
        if keys.contains(&identity) {
            let key = data_scan::sqlserver_key_of(&shape.primary, values, &shape.bounds)?;
            let digests = row.cells.iter().map(|cell| cell.digest.clone()).collect();
            captured.insert(identity, Captured { revision: row.revision, digests, key, images: written.to_vec() });
        } else if keyed {
            return Err(data::DataIssue::Conflict);
        }
        Ok(())
    };
    let walked = if images {
        sqlserver_data::walk_images(conn, statement, &arguments, &shape.columns, &shape.reads, &shape.primary, data::MAX_ROWS + 1, &mut visit).await
    } else {
        let mut plain = |row, values: &[Value]| visit(row, values, &[]);
        sqlserver_data::walk_rows(conn, statement, &arguments, &shape.columns, &shape.reads, &shape.primary, data::MAX_ROWS + 1, &mut plain).await
    };
    walked.map_err(inventory_issue(unavailable))?;
    Ok(captured)
}

/// Runs a batch and reads its reply to the end.
async fn exec(conn: &mut Conn, sql: &str) -> Result<(), tds::Error> {
    query_raw(conn, sql, &[]).await.map(|_| ())
}

/// The source's columns and selected rows on a verified session, checked against the layout and revisions the user
/// reviewed. Digest keys read the whole table under a shared table lock; integer keys read only their rows, whose
/// key-range locks keep them as they are until the read ends.
async fn source_rows(conn: &mut Conn, input: &Input, keys: &HashSet<String>, images: bool) -> Result<(Shape, HashMap<String, Captured>), Stop> {
    let unavailable = issue("source_unavailable");
    let object = input.object.as_ref().expect("validated");
    exec(conn, SOURCE_SESSION).await.map_err(|_| unavailable)?;
    // The first statement takes schema stability on the table, which DDL waits for until the read ends. TOP (0) would
    // take no lock.
    let hint = if input.indexed() { "" } else { " WITH (TABLOCK,HOLDLOCK)" };
    exec(conn, &format!("SELECT TOP (1) 1 FROM {}.{}{hint}", quote(&object.schema), quote(&object.name))).await.map_err(|_| unavailable)?;
    let shape = inventory(conn, &input.source, object, "source_unavailable").await?;
    if shape.layout != input.source_layout {
        return Err(issue("conflict"));
    }
    let lookup = lookup(object, &shape, input, images, hint)?;
    let rows = capture(conn, &lookup, &shape, keys, images, "source_unavailable").await?;
    for selection in &input.rows {
        let key = selection.identity();
        if !keys.contains(&key) {
            continue;
        }
        let row = rows.get(&key);
        if selection.source_revision.is_some() != row.is_some() || row.is_some_and(|row| Some(&row.revision) != selection.source_revision.as_ref()) {
            return Err(issue("conflict"));
        }
    }
    exec(conn, "IF @@TRANCOUNT>0 ROLLBACK").await.map_err(|_| unavailable)?;
    Ok((shape, rows))
}

/// The source side in a session of its own, within the read budget: its columns and the selected rows, each still
/// at the revision the user reviewed, with their images when `images` is set.
async fn read_source(input: &Input, keys: &HashSet<String>, images: bool) -> Result<(Shape, HashMap<String, Captured>), Stop> {
    let read = async {
        let mut session = crate::sqlserver::connect_verified(&input.source).await.map_err(|_| issue("source_unavailable"))?;
        let result = if crate::sqlserver_schema::supported(&session.version) {
            source_rows(&mut session.conn, input, keys, images).await
        } else {
            Err(issue("source_unavailable"))
        };
        // Closing the session rolls back whatever it left open.
        session.conn.close().await;
        result
    };
    tokio::time::timeout(READ_BUDGET, read).await.unwrap_or(Err(CANCELLED))
}

/// The declared type a value is converted to before it meets the column: a built-in type in its canonical spelling,
/// as a migration adds one, or `None` for an alias, CLR or any other type.
fn write_type(column: &Column) -> Option<String> {
    if column.UserType != column.SystemType || column.SystemType == ROWVERSION {
        return None;
    }
    let family = column.DataType.split('(').next()?;
    column_type(family, &column.DataType)
}

/// Whether two columns declare exactly the same type: the built-in type, its length, precision and scale, the
/// collation of text, and whether the value is computed.
fn same_declaration(source: &Column, target: &Column) -> bool {
    source.SystemType == target.SystemType
        && source.UserType == target.UserType
        && source.Length == target.Length
        && source.Precision == target.Precision
        && source.Scale == target.Scale
        && source.Collation == target.Collation
        && source.Computed == target.Computed
        && write_type(source).is_some()
        && write_type(target).is_some()
}

/// For each target column, the position of the source column with the same name, snapshot column and declaration.
fn positions(source: &Shape, target: &Shape) -> Result<Vec<usize>, Stop> {
    let incompatible = issue("incompatible");
    if source.catalog.len() != target.catalog.len() {
        return Err(incompatible);
    }
    let mut positions = Vec::with_capacity(target.catalog.len());
    for (field, column) in target.columns.iter().zip(&target.catalog) {
        let position = source.columns.iter().position(|found| found.name == field.name).ok_or(incompatible)?;
        if *field != source.columns[position] || !same_declaration(&source.catalog[position], column) {
            return Err(incompatible);
        }
        positions.push(position);
    }
    Ok(positions)
}

/// The change one selected row needs: an insert (no original), an update (both) or a delete (no source), and the
/// target columns it sets.
struct Change<'a> {
    original: Option<&'a Captured>,
    source: Option<&'a Captured>,
    columns: Vec<usize>,
}

/// The change each selected row needs, refused when the target is not at the revision the user reviewed or an update
/// would change a key or identity column.
fn mutations<'a>(
    input: &Input,
    target: &Shape,
    positions: &[usize],
    source_rows: &'a HashMap<String, Captured>,
    target_rows: &'a HashMap<String, Captured>,
) -> Result<Vec<Change<'a>>, Stop> {
    let mut changes = Vec::with_capacity(input.rows.len());
    for selection in &input.rows {
        let key = selection.identity();
        let from = source_rows.get(&key);
        let to = target_rows.get(&key);
        let stale = match (to, &selection.target_revision) {
            (Some(to), Some(revision)) => *revision != to.revision || from.is_some_and(|from| to.revision == from.revision),
            (None, None) => false,
            _ => true,
        };
        if stale {
            return Err(issue("conflict"));
        }
        let Some(from) = from else {
            changes.push(Change { original: to, source: None, columns: Vec::new() });
            continue;
        };
        let mut change = Change { original: to, source: Some(from), columns: Vec::new() };
        for (index, column) in target.catalog.iter().enumerate() {
            if to.is_none_or(|to| from.digests[positions[index]] != to.digests[index]) {
                // SQL Server cannot update an identity column, and a changed key would be another row.
                if to.is_some() && (column.Identity || column.Key != 0) {
                    return Err(issue("unsupported_target"));
                }
                change.columns.push(index);
            }
        }
        changes.push(change);
    }
    Ok(changes)
}

/// The parameter that writes a source image back, with the read that produced it.
fn parameter(read: Read, image: &Value) -> Result<Param<'_>, Stop> {
    Ok(match (read, image) {
        (_, Value::Null) => Param::Null,
        (Read::Float, Value::Float(number)) => Param::Float(*number),
        // A real arrives widened to f64 exactly, so narrowing it again loses nothing.
        (Read::Real, Value::Float(number)) => Param::Real(*number as f32),
        (Read::Float | Read::Real, _) => return Err(issue("failed")),
        (_, Value::Bytes(bytes)) => Param::Bytes(bytes),
        _ => return Err(issue("failed")),
    })
}

/// The expression converting parameter `name` to the column's declared type: single-byte text through Unicode under
/// the column's own collation, any other value straight from its image.
fn placeholder(column: &Column, read: Read, name: &str) -> String {
    let kind = write_type(column).unwrap_or_default();
    match read {
        Read::CodePage => format!("CONVERT({kind},CONVERT(nvarchar(max),@{name}) COLLATE {})", column.Collation.as_deref().unwrap_or_default()),
        _ => format!("CONVERT({kind},@{name})"),
    }
}

/// A change's statement and its parameters: the values from the source's images, the key from the target's row.
fn statement<'a>(object: &Object, target: &Shape, positions: &[usize], change: &Change<'a>) -> Result<(String, Vec<(String, Param<'a>)>), Stop> {
    let table = format!("{}.{}", quote(&object.schema), quote(&object.name));
    let mut arguments = Vec::with_capacity(change.columns.len() + target.keys.len());
    let mut names = Vec::with_capacity(change.columns.len());
    let mut values = Vec::with_capacity(change.columns.len());
    if let Some(source) = change.source {
        for &index in &change.columns {
            let column = &target.catalog[index];
            let read = target.reads[index];
            let name = format!("p{}", arguments.len() + 1);
            values.push(placeholder(column, read, &name));
            names.push(quote(&column.Name));
            arguments.push((name, parameter(read, &source.images[positions[index]])?));
        }
    }
    let Some(original) = change.original else {
        return Ok((format!("INSERT INTO {table} ({}) VALUES ({})", names.join(","), values.join(",")), arguments));
    };
    let mut predicates = Vec::with_capacity(target.keys.len());
    for ((name, kind), part) in target.key_terms().zip(&original.key) {
        let data_scan::KeyPart::Integer(number) = part else { return Err(issue("failed")) };
        let parameter = format!("k{}", predicates.len() + 1);
        predicates.push(format!("{name}=CONVERT({kind},@{parameter})"));
        arguments.push((parameter, Param::Int(*number)));
    }
    let filter = predicates.join(" AND ");
    Ok(match change.source {
        None => (format!("DELETE FROM {table} WHERE {filter}"), arguments),
        Some(_) => {
            let assignments: Vec<String> = names.iter().zip(&values).map(|(name, value)| format!("{name}={value}")).collect();
            (format!("UPDATE {table} SET {} WHERE {filter}", assignments.join(",")), arguments)
        }
    })
}

/// A failure of the SQL write's proof: a table no SQL Server write may change, or one the login cannot read now.
fn proof_stop(failure: crate::sql_write::Stop) -> Stop {
    match failure {
        crate::sql_write::Stop::UnsupportedTarget => issue("unsupported_target"),
        crate::sql_write::Stop::Limit => issue("limit"),
        crate::sql_write::Stop::Failed => issue("failed"),
        _ => issue("target_unavailable"),
    }
}

/// Whether the login may alter the table, which `SET IDENTITY_INSERT` needs.
async fn may_alter(conn: &mut Conn, object: &Object) -> Result<bool, Stop> {
    let name = format!("{}.{}", quote(&object.schema), quote(&object.name));
    let (rows, _) =
        query_raw(conn, "SELECT CAST(CASE WHEN HAS_PERMS_BY_NAME(@name,'OBJECT','ALTER')=1 THEN 1 ELSE 0 END AS bit)", &[("name", Param::Text(&name))])
            .await
            .map_err(|_| issue("target_unavailable"))?;
    match rows.first().map(Vec::as_slice) {
        Some([Value::Bool(flag)]) => Ok(*flag),
        _ => Err(issue("failed")),
    }
}

/// Runs one change, which must change exactly one row. A lock wait that ran out, a deadlock or a missing permission
/// leaves the target unavailable; any other refusal (a key, a NULL, a conversion) conflicts with the table.
async fn write(conn: &mut Conn, statement: &str, arguments: &[(String, Param<'_>)]) -> Result<(), Stop> {
    let sql = format!("{statement}; SELECT CONVERT(bigint,@@ROWCOUNT)");
    let arguments: Vec<(&str, Param<'_>)> = arguments.iter().map(|(name, param)| (name.as_str(), *param)).collect();
    match query_raw(conn, &sql, &arguments).await {
        Ok((rows, 1)) => match rows.as_slice() {
            [row] if row.as_slice() == [Value::Int(1)] => Ok(()),
            [row] if matches!(row.as_slice(), [Value::Int(_)]) => Err(issue("conflict")),
            _ => Err(issue("failed")),
        },
        Ok(_) => Err(issue("failed")),
        Err(error) if lock_error(&error) || permission_denied(&error) => Err(issue("target_unavailable")),
        Err(tds::Error::Server(_)) => Err(issue("conflict")),
        Err(_) => Err(issue("target_unavailable")),
    }
}

/// Whether a written image is the source's: floats by their bits, any other value as it is.
fn same_image(written: &Value, source: &Value) -> bool {
    match (written, source) {
        (Value::Float(left), Value::Float(right)) => left.to_bits() == right.to_bits(),
        _ => written == source,
    }
}

fn allowed(target: &Source, environment: &str) -> Result<(), Stop> {
    if crate::policy::sqlserver_row_write(target, environment) { Ok(()) } else { Err(Stop::Denied) }
}

/// The target's part on a verified session: the review's statements, or the applied and verified write.
#[allow(clippy::too_many_arguments)]
async fn on_target(
    conn: &mut Conn,
    target: &Source,
    object: &Object,
    input: &Input,
    keys: &HashSet<String>,
    source: &Shape,
    source_rows: &HashMap<String, Captured>,
    committing: &Flag<bool>,
) -> Result<(Vec<String>, bool), Stop> {
    let review = input.review;
    let unavailable = issue("target_unavailable");
    exec(conn, &target_session()).await.map_err(|_| unavailable)?;
    if review {
        exec(conn, "SET TRANSACTION ISOLATION LEVEL SERIALIZABLE; BEGIN TRANSACTION").await.map_err(|_| unavailable)?;
    } else {
        conn.begin_serializable().await.map_err(|_| unavailable)?;
    }
    // A review holds writers off for its own bounded read; an apply holds every other session off until it ends. A
    // table that is missing, unreadable or locked past the timeout is unavailable. TOP (0) would take no lock.
    let hint = if review { "TABLOCK,HOLDLOCK" } else { "TABLOCKX,HOLDLOCK" };
    exec(conn, &format!("SELECT TOP (1) 1 FROM {}.{} WITH ({hint})", quote(&object.schema), quote(&object.name))).await.map_err(|_| unavailable)?;
    let shape = inventory(conn, target, object, "target_unavailable").await?;
    if shape.layout != input.target_layout {
        return Err(issue("conflict"));
    }
    if shape.catalog.iter().any(|column| column.SystemType == ROWVERSION) {
        return Err(issue("unsupported_target"));
    }
    let proof = crate::sqlserver_sql_write::read_table(conn, object, "insert").await.map_err(proof_stop)?;
    let positions = positions(source, &shape)?;
    let lookup_rows = lookup(object, &shape, input, false, "")?;
    let target_rows = capture(conn, &lookup_rows, &shape, keys, false, "target_unavailable").await?;
    let changes = mutations(input, &shape, &positions, source_rows, &target_rows)?;

    // Each kind of change needs its own permission: INSERT and DELETE on the table, UPDATE on each column set.
    let inserts = changes.iter().any(|change| change.original.is_none());
    if inserts && !proof.Columns.iter().all(|column| column.writable) {
        return Err(unavailable);
    }
    if changes.iter().any(|change| change.original.is_some() && change.source.is_some()) {
        let updatable = crate::sqlserver_sql_write::read_table(conn, object, "update").await.map_err(proof_stop)?;
        let writable = |name: &str| updatable.Columns.iter().any(|column| column.Name == name && column.writable);
        let updates = changes.iter().filter(|change| change.original.is_some() && change.source.is_some());
        if !updates.flat_map(|change| &change.columns).all(|&index| writable(&shape.catalog[index].Name)) {
            return Err(unavailable);
        }
    }
    if changes.iter().any(|change| change.source.is_none()) {
        let deletable = crate::sqlserver_sql_write::read_table(conn, object, "delete").await.map_err(proof_stop)?;
        if !deletable.Columns.iter().all(|column| column.writable) {
            return Err(unavailable);
        }
    }
    let identity_insert = inserts && shape.catalog.iter().any(|column| column.Identity);
    if identity_insert && !may_alter(conn, object).await? {
        return Err(unavailable);
    }

    let mut statements = Vec::with_capacity(changes.len());
    let mut remaining = MAX_SQL_BYTES;
    for change in &changes {
        let (text, arguments) = statement(object, &shape, &positions, change)?;
        remaining = remaining.checked_sub(text.len()).ok_or(issue("limit"))?;
        statements.push((text, arguments));
    }
    if review {
        exec(conn, "IF @@TRANCOUNT>0 ROLLBACK").await.map_err(|_| unavailable)?;
        return Ok((statements.into_iter().map(|(text, _)| text).collect(), identity_insert));
    }

    allowed(target, &input.environment)?;
    let table = format!("{}.{}", quote(&object.schema), quote(&object.name));
    if identity_insert {
        exec(conn, &format!("SET IDENTITY_INSERT {table} ON")).await.map_err(|_| unavailable)?;
    }
    for (text, arguments) in &statements {
        write(conn, text, arguments).await?;
    }
    if identity_insert {
        exec(conn, &format!("SET IDENTITY_INSERT {table} OFF")).await.map_err(|_| unavailable)?;
    }

    // Every selected row read back as the snapshot encodes it, before the commit: each cell and image must be the
    // source's, and a deleted row must be gone.
    let written_rows = lookup(object, &shape, input, true, "")?;
    let written = capture(conn, &written_rows, &shape, keys, true, "target_unavailable").await?;
    for key in keys {
        let verified = match (source_rows.get(key), written.get(key)) {
            (None, None) => true,
            (Some(from), Some(row)) => {
                row.revision == from.revision
                    && positions
                        .iter()
                        .enumerate()
                        .all(|(index, &position)| row.digests[index] == from.digests[position] && same_image(&row.images[index], &from.images[position]))
            }
            _ => false,
        };
        if !verified {
            return Err(issue("conflict"));
        }
    }
    // The table's layout once more, then the source as late as possible: still at the reviewed revisions.
    if inventory(conn, target, object, "target_unavailable").await?.layout != input.target_layout {
        return Err(issue("conflict"));
    }
    read_source(input, keys, false).await?;
    let (rows, _) = query_raw(conn, "SELECT CONVERT(bit,CASE WHEN XACT_STATE()=1 AND @@TRANCOUNT=1 THEN 1 ELSE 0 END)", &[]).await.map_err(|_| unavailable)?;
    if !matches!(rows.first().map(Vec::as_slice), Some([Value::Bool(true)])) {
        return Err(issue("failed"));
    }
    // The policy is read once more before the commit.
    allowed(target, &input.environment)?;
    committing.set(true);
    conn.commit().await.map_err(|_| issue("commit_unconfirmed"))?;
    Ok((Vec::new(), false))
}

/// `native-data-transfer` into a SQL Server 2022 or later table: the policy before anything else, the request checks,
/// the source rows in a session of their own, then the target. SIGTERM and the budget end the work, which rolls an
/// apply back unless its commit was already sent.
pub(super) async fn run(target: &Source, object: Option<&Object>, input: &Input) -> Result<Receipt, Stop> {
    allowed(target, &input.environment)?;
    validate(target, object, input)?;
    let object = object.expect("validated");
    let from = input.object.as_ref().expect("validated");
    if !valid_direct_source(target)
        || !valid_direct_source(&input.source)
        || ![&object.schema, &object.name, &from.schema, &from.name].into_iter().all(|name| valid_identifier(name))
    {
        return Err(issue("invalid_request"));
    }
    let keys: HashSet<String> = input.rows.iter().map(Selection::identity).collect();
    let budget = if input.review { READ_BUDGET } else { BUDGET };
    let mut limits = crate::postgres::Limits::new(Instant::now() + budget, true);
    let committing = Flag::new(false);
    let mut session = None;
    let result = limits
        .run(async {
            let (source, source_rows) = read_source(input, &keys, true).await?;
            // As the PostgreSQL transfer does, a target that cannot be connected is unavailable.
            session = Some(crate::sqlserver::connect_verified(target).await.map_err(|_| issue("target_unavailable"))?);
            let session = session.as_mut().ok_or(issue("failed"))?;
            if !crate::sqlserver_schema::supported(&session.version) {
                return Err(issue("target_unavailable"));
            }
            on_target(&mut session.conn, target, object, input, &keys, &source, &source_rows, &committing).await
        })
        .await;
    let result = match result {
        Err(CANCELLED) if committing.get() => Err(issue("commit_unconfirmed")),
        result => result,
    };
    // A failed apply ends with its session, which rolls the transaction back.
    if let Some(session) = session
        && !matches!(result, Err(stop) if stop == CANCELLED || stop.outcome_unknown())
    {
        session.conn.close().await;
    }
    let (statements, identity_insert) = result?;
    Ok(Receipt { rows: input.rows.len(), statements, identity_insert })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, system_type: i64, data_type: &str, key: usize) -> Column {
        Column::for_test(name, system_type, data_type, key)
    }

    fn shape(catalog: Vec<Column>) -> Shape {
        let reads: Vec<Read> = catalog.iter().map(|column| Read::of(column.SystemType).unwrap()).collect();
        let columns = catalog
            .iter()
            .zip(&reads)
            .map(|(column, read)| DataColumn { name: column.Name.clone(), data_type: column.DataType.clone(), kind: read.kind(), primary_key: column.Key })
            .collect::<Vec<_>>();
        let primary: Vec<usize> = (0..catalog.len()).filter(|&index| catalog[index].Key != 0).collect();
        let (keys, bounds) = data_scan::sqlserver_key_fields(&columns, &primary).unwrap();
        Shape { catalog, columns, primary, reads, keys, bounds, layout: String::new() }
    }

    fn row(key: i64, images: Vec<Value>) -> Captured {
        Captured { revision: String::new(), digests: Vec::new(), key: vec![data_scan::KeyPart::Integer(key)], images }
    }

    #[test]
    fn only_built_in_types_of_the_same_declaration_are_written() {
        assert_eq!(write_type(&column("v", 167, "varchar(30)", 0)).as_deref(), Some("varchar(30)"));
        assert_eq!(write_type(&column("v", 42, "datetime2(7)", 0)).as_deref(), Some("datetime2(7)"));
        assert_eq!(write_type(&column("v", 62, "float", 0)).as_deref(), Some("float"));
        assert_eq!(write_type(&column("v", 189, "timestamp", 0)), None);
        let with = |column: &Column, change: &dyn Fn(&mut Column)| {
            let mut changed = column.clone();
            change(&mut changed);
            changed
        };
        let alias = with(&column("v", 231, "nvarchar(12)", 0), &|column| {
            column.UserType = 257;
            column.DataType = "dbo.code".into();
        });
        assert_eq!(write_type(&alias), None);
        let text = column("v", 167, "varchar(30)", 0);
        assert!(same_declaration(&text, &text.clone()));
        assert!(!same_declaration(&text, &with(&text, &|column| column.Collation = Some("Latin1_General_CI_AS".into()))));
        assert!(!same_declaration(
            &text,
            &with(&text, &|column| {
                column.Length = 31;
                column.DataType = "varchar(31)".into();
            })
        ));
        let number = column("n", 106, "decimal(10,2)", 0);
        assert!(!same_declaration(
            &number,
            &with(&number, &|column| {
                column.Scale = 3;
                column.DataType = "decimal(10,3)".into();
            })
        ));
        assert!(!same_declaration(&number, &with(&number, &|column| column.Computed = true)));
        assert!(!same_declaration(&alias, &alias.clone()));
    }

    #[test]
    fn target_columns_match_source_columns_by_name() {
        let source = shape(vec![column("id", 56, "int", 1), column("a", 231, "nvarchar(20)", 0), column("b", 106, "decimal(10,2)", 0)]);
        let target = shape(vec![column("b", 106, "decimal(10,2)", 0), column("id", 56, "int", 1), column("a", 231, "nvarchar(20)", 0)]);
        assert_eq!(positions(&source, &target).ok(), Some(vec![2, 0, 1]));
        let narrower = shape(vec![column("id", 56, "int", 1), column("a", 231, "nvarchar(10)", 0), column("b", 106, "decimal(10,2)", 0)]);
        assert_eq!(positions(&source, &narrower).err(), Some(issue("incompatible")));
        let fewer = shape(vec![column("id", 56, "int", 1), column("a", 231, "nvarchar(20)", 0)]);
        assert_eq!(positions(&source, &fewer).err(), Some(issue("incompatible")));
    }

    #[test]
    fn statements_convert_each_image_to_the_declared_type() {
        let mut identity = column("id", 56, "int", 1);
        identity.Identity = true;
        let target = shape(vec![identity, column("v", 167, "varchar(30)", 0), column("f", 62, "float", 0), column("r", 59, "real", 0)]);
        let positions = [0, 1, 2, 3];
        let object = Object { schema: "dbo".into(), name: "t]".into(), kind: "table".into() };
        let source = row(5, vec![Value::Bytes(vec![0, 0, 0, 5]), Value::Bytes(vec![0x1F, 0x01]), Value::Float(0.1), Value::Float(f64::from(1.1f32))]);
        let insert = Change { original: None, source: Some(&source), columns: vec![0, 1, 2, 3] };
        let (text, arguments) = statement(&object, &target, &positions, &insert).unwrap();
        assert_eq!(
            text,
            "INSERT INTO [dbo].[t]]] ([id],[v],[f],[r]) VALUES (CONVERT(int,@p1),CONVERT(varchar(30),CONVERT(nvarchar(max),@p2) COLLATE Turkish_CI_AS),CONVERT(float,@p3),CONVERT(real,@p4))"
        );
        let arguments: Vec<_> = arguments.into_iter().map(|(name, param)| (name, format!("{param:?}"))).collect();
        assert_eq!(arguments[2], ("p3".to_owned(), format!("{:?}", Param::Float(0.1))));
        assert_eq!(arguments[3], ("p4".to_owned(), format!("{:?}", Param::Real(1.1))));
        let original = row(5, Vec::new());
        let update = Change { original: Some(&original), source: Some(&source), columns: vec![1] };
        let (text, arguments) = statement(&object, &target, &positions, &update).unwrap();
        assert_eq!(text, "UPDATE [dbo].[t]]] SET [v]=CONVERT(varchar(30),CONVERT(nvarchar(max),@p1) COLLATE Turkish_CI_AS) WHERE [id]=CONVERT(int,@k1)");
        assert_eq!(arguments.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>(), ["p1", "k1"]);
        let delete = Change { original: Some(&original), source: None, columns: Vec::new() };
        assert_eq!(statement(&object, &target, &positions, &delete).unwrap().0, "DELETE FROM [dbo].[t]]] WHERE [id]=CONVERT(int,@k1)");
        // NULL goes as NULL; an image of the wrong kind is never written.
        assert!(matches!(parameter(Read::Decimal, &Value::Null), Ok(Param::Null)));
        assert_eq!(parameter(Read::Float, &Value::Bytes(vec![0; 8])).err(), Some(issue("failed")));
        assert_eq!(parameter(Read::Integer, &Value::Int(5)).err(), Some(issue("failed")));
    }

    #[test]
    fn updates_never_change_keys_or_identity_columns() {
        let mut identity = column("serial", 56, "int", 0);
        identity.Identity = true;
        let target = shape(vec![column("id", 56, "int", 1), identity, column("v", 231, "nvarchar(20)", 0)]);
        let positions = [0, 1, 2];
        let captured = |revision: &str, digests: [&str; 3]| Captured {
            revision: revision.into(),
            digests: digests.map(str::to_owned).to_vec(),
            key: vec![data_scan::KeyPart::Integer(1)],
            images: Vec::new(),
        };
        let input = |target_revision: &str| -> Input {
            serde_json::from_value(serde_json::json!({
                "source": {"engine": "sqlserver", "host": "h", "port": 1, "database": "d", "user": "u", "password": "p", "read_only": true},
                "rows": [{"signed_key": [1], "source_revision": "a".repeat(64), "target_revision": target_revision}],
            }))
            .unwrap()
        };
        let key = data_scan::identity(&vec![data_scan::KeyPart::Integer(1)]);
        let sources = HashMap::from([(key.clone(), captured(&"a".repeat(64), ["k", "s", "new"]))]);
        let targets = HashMap::from([(key.clone(), captured(&"b".repeat(64), ["k", "s", "old"]))]);
        let changes = mutations(&input(&"b".repeat(64)), &target, &positions, &sources, &targets).unwrap();
        assert_eq!(changes[0].columns, [2]);
        // A target at another revision than the reviewed one is a conflict.
        assert_eq!(mutations(&input(&"c".repeat(64)), &target, &positions, &sources, &targets).err(), Some(issue("conflict")));
        let moved = HashMap::from([(key, captured(&"b".repeat(64), ["k", "t", "old"]))]);
        assert_eq!(mutations(&input(&"b".repeat(64)), &target, &positions, &sources, &moved).err(), Some(issue("unsupported_target")));
    }

    #[test]
    fn written_floats_compare_by_their_bits() {
        assert!(same_image(&Value::Float(0.1), &Value::Float(0.1)));
        assert!(!same_image(&Value::Float(-0.0), &Value::Float(0.0)));
        assert!(same_image(&Value::Bytes(vec![1]), &Value::Bytes(vec![1])));
        assert!(!same_image(&Value::Null, &Value::Bytes(Vec::new())));
    }
}
