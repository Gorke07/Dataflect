//! Staged row edits for MySQL and MariaDB under a native review (`native_mysql_changes.go` and the MySQL side of
//! `changes.go`): `check-row-edits` on a read-only connection, then `plan` and `apply` on a writable one. Each
//! update, insert and delete becomes a parameterized statement with a guard on the loaded row, and the digest ties
//! an apply to the reviewed plan, the table's definition and its columns.
//!
//! As for PostgreSQL, only an unclassified write policy is handled here.

use std::cell::Cell as Flag;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::time::Duration;

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::browse::Object;
use crate::changes::{Arg, Cell, Change, Column, Guard, MAX_CHANGES, NullString, Plan, Update, WriteError, conflict, go_quoted, mutation_value};
use crate::data::LayoutSource;
use crate::mysql::{self, Conn, Value, quote};
use crate::mysql_catalog::{self as catalog, flag, integer, text};
use crate::schema::SchemaError;
use crate::source::Source;

/// `operationTimeout` of the three operations.
const BUDGET: Duration = Duration::from_secs(12);

impl From<mysql::Error> for WriteError {
    fn from(error: mysql::Error) -> Self {
        SchemaError::from(error).into()
    }
}

impl mysql::ConnFailure for WriteError {}

fn error(text: impl Into<String>) -> WriteError {
    WriteError::text(text)
}

/// `check-row-edits` (`checkMySQLNativeReview`): whether the table can take native edits, and whether it has a
/// primary key.
pub async fn check(source: &Source, object: &Object) -> Result<bool, WriteError> {
    let deadline = std::time::Instant::now() + BUDGET;
    mysql::run_conn(source, BUDGET, deadline, false, async |conn: &mut Conn| {
        conn.exec("START TRANSACTION READ ONLY").await?;
        let result = check_table(conn, object).await;
        // database/sql rolls back in a deferred call and ignores its result.
        let _ = conn.exec("ROLLBACK").await;
        result
    })
    .await
}

async fn check_table(conn: &mut Conn, object: &Object) -> Result<bool, WriteError> {
    identity(conn, object, false).await?;
    let fields = columns(conn, object).await?;
    if fields.is_empty() {
        return Err(error("The table has no available column metadata."));
    }
    Ok(fields.iter().any(|field| field.Primary > 0))
}

/// `plan` or `apply` under a native review: a plan for a review, nothing for an applied batch.
pub async fn run(apply: bool, source: &Source, object: &Object, changes: &[Change], review: &str, digest: &str) -> Result<Option<Plan>, WriteError> {
    if apply {
        // `enforceDatabaseWritePolicy` runs before the connection.
        crate::changes::policy_allows(source, review)?;
        self::apply(source, object, changes, review, digest).await.map(|()| None)
    } else {
        plan(source, object, changes, review).await.map(Some)
    }
}

/// `plan`: review the edits in a read-only transaction.
async fn plan(source: &Source, object: &Object, changes: &[Change], review: &str) -> Result<Plan, WriteError> {
    let deadline = std::time::Instant::now() + BUDGET;
    mysql::run_conn(source, BUDGET, deadline, false, async |conn: &mut Conn| {
        conn.exec("START TRANSACTION READ ONLY").await?;
        let result = plan_changes(conn, source, object, changes, review, false).await;
        let _ = conn.exec("ROLLBACK").await;
        result
    })
    .await
}

/// `apply`: plan again with the table locked for writing, check that the plan is the reviewed one, then verify and
/// write each row with strict modes and no warnings.
async fn apply(source: &Source, object: &Object, changes: &[Change], review: &str, digest: &str) -> Result<(), WriteError> {
    let deadline = std::time::Instant::now() + BUDGET;
    let committing = Flag::new(false);
    let result = mysql::run_conn(source, BUDGET, deadline, false, async |conn: &mut Conn| {
        conn.exec("START TRANSACTION").await?;
        let result = apply_changes(conn, source, object, changes, review, digest, &committing).await;
        if result.is_err() && !committing.get() {
            let _ = conn.exec("ROLLBACK").await;
        }
        result
    })
    .await;
    // A failure or an interrupt while the commit was in flight leaves its outcome unknown (`changeCommitError`).
    result.map_err(|mut error| {
        if committing.get() && !error.denied {
            error.outcome_unknown = true;
            error.error = SchemaError::new(format!("The database did not confirm commit: {}", error.error.text("")));
        }
        error
    })
}

async fn apply_changes(
    conn: &mut Conn,
    source: &Source,
    object: &Object,
    changes: &[Change],
    review: &str,
    digest: &str,
    committing: &Flag<bool>,
) -> Result<(), WriteError> {
    let plan = plan_changes(conn, source, object, changes, review, true).await?;
    if digest != plan.digest {
        return Err(error("The staged plan changed after review. Review it again before applying."));
    }
    conn.exec("SET SESSION foreign_key_checks=1, unique_checks=1").await?;
    // `enableStrictMySQLWrites`: keep the session's other modes and count notes as warnings.
    conn.exec("SET SESSION sql_mode = CONCAT_WS(',',NULLIF(@@session.sql_mode,''),'STRICT_ALL_TABLES'), sql_notes = 1").await?;
    let classified = crate::changes::policy_allows(source, review)?;
    if classified {
        protect_classified(conn, object, changes).await?;
    }
    for update in &plan.updates {
        if let Some(guard) = &update.guard {
            verify_guard(conn, guard).await?;
        }
        if exec(conn, &update.sql, &update.args).await? != 1 {
            return Err(conflict());
        }
        // `mysqlWriteWarned`.
        let count = catalog::row(conn, "SHOW COUNT(*) WARNINGS", &[]).await?;
        if count.first().cloned().flatten().and_then(|count| count.parse::<u64>().ok()).ok_or_else(|| error("sql: Scan error: invalid count"))? != 0 {
            return Err(error("MySQL reported a warning while applying a reviewed value. The transaction was rolled back."));
        }
    }
    if classified && crate::changes::edited(changes).1 && !crate::mysql_data::classified_delete_proven(conn, object).await {
        return Err(WriteError::denied());
    }
    // `enforceClassifiedDatabaseCommit`: the policy is read once more, and may not have started classifying.
    if crate::changes::policy_allows(source, review)? && !classified {
        return Err(WriteError::denied());
    }
    committing.set(true);
    conn.exec("COMMIT").await?;
    Ok(())
}

/// `protectClassifiedRowEdits` for MySQL: under a classifying policy a delete must be proven free of inbound foreign
/// keys, and no update may set a generated column, an indexed column or any column of a table with `ON UPDATE`.
async fn protect_classified(conn: &mut Conn, object: &Object, changes: &[Change]) -> Result<(), WriteError> {
    let (updated, deletes) = crate::changes::edited(changes);
    if deletes && !crate::mysql_data::classified_delete_proven(conn, object).await {
        return Err(WriteError::denied());
    }
    if updated.is_empty() {
        return Ok(());
    }
    let fields = columns(conn, object).await.map_err(|_| WriteError::denied())?;
    if fields.iter().any(|field| field.Generated) {
        return Err(WriteError::denied());
    }
    let projection: Vec<crate::data::DataColumn> =
        fields.iter().map(|field| crate::data::DataColumn { name: field.Name.clone(), data_type: String::new(), kind: "", primary_key: 0 }).collect();
    let protected = crate::mysql_sql_write::protected_columns(conn, object, &projection).await.map_err(|_| WriteError::denied())?;
    if updated.iter().any(|name| protected.contains(*name)) {
        return Err(WriteError::denied());
    }
    Ok(())
}

/// `tx.ExecContext`: as text without arguments, else prepared, run and closed. The rows it changed.
async fn exec(conn: &mut Conn, sql: &str, args: &[Arg]) -> Result<u64, WriteError> {
    if args.is_empty() {
        conn.exec(sql).await?;
        return Ok(conn.affected_rows());
    }
    let mut statement = conn.prepare(sql).await?;
    let typed: Vec<_> = args.iter().map(Arg::typed).collect();
    let result = match conn.execute(&mut statement, &typed).await {
        Ok(rows) => rows.close().await,
        Err(error) => Err(error),
    };
    let affected = conn.affected_rows();
    let _ = conn.close_statement(statement).await;
    result?;
    Ok(affected)
}

/// `verifyMutationGuard`: the locked row must still show the loaded values, as the grid shows them.
async fn verify_guard(conn: &mut Conn, guard: &Guard) -> Result<(), WriteError> {
    let mut statement = conn.prepare(&guard.sql).await?;
    let typed: Vec<_> = guard.args.iter().map(Arg::typed).collect();
    let outcome = match conn.execute(&mut statement, &typed).await {
        Ok(mut rows) => {
            let columns = rows.columns.clone();
            let outcome = guard_rows(&mut rows, &columns, guard).await;
            // database/sql closes the rows in a deferred call: a clipped stream is read to its end, and an error
            // there is ignored.
            match outcome {
                Ok(()) => rows.close().await.map_err(WriteError::from),
                Err(error) => {
                    let _ = rows.close().await;
                    Err(error)
                }
            }
        }
        Err(error) => Err(error.into()),
    };
    let _ = conn.close_statement(statement).await;
    outcome
}

async fn guard_rows(rows: &mut mysql::BinaryRows<'_>, columns: &[mysql::Column], guard: &Guard) -> Result<(), WriteError> {
    if columns.len() != guard.original.len() {
        return Err(conflict());
    }
    let Some(row) = rows.next().await? else { return Err(conflict()) };
    let missing = Cell::default();
    for (value, column) in row.iter().zip(columns) {
        let expected = guard.original.get(&column.name).unwrap_or(&missing);
        if !matches_cell(value, column, expected) {
            return Err(conflict());
        }
    }
    if rows.next().await?.is_some() {
        return Err(conflict());
    }
    Ok(())
}

/// `matchesCanonicalCell`: bytes must be valid UTF-8, and the value must read as the loaded cell.
fn matches_cell(value: &Value, column: &mysql::Column, expected: &Cell) -> bool {
    if let Value::Bytes(bytes) = value
        && std::str::from_utf8(bytes).is_err()
    {
        return false;
    }
    let cell = mysql::grid_cell(value, column);
    cell.kind == expected.kind && cell.text == expected.text
}

/// `mysqlNativeReviewIdentity`: the digest of the table's definition without its AUTO_INCREMENT counter, after
/// checking that it is a visible InnoDB table without triggers. The table's metadata lock holds until the
/// transaction ends; an apply takes one for writing.
pub(crate) async fn identity(conn: &mut Conn, object: &Object, applying: bool) -> Result<String, WriteError> {
    let innodb = || error("Native MySQL edits require an InnoDB table.");
    if object.kind != "table" {
        return Err(innodb());
    }
    catalog::require_visible(conn, object).await?;
    let mut lock = format!("SELECT * FROM {} LIMIT 0", catalog::qualified(object));
    if applying {
        lock.push_str(" FOR UPDATE");
    }
    conn.query(&lock).await?.close().await?;
    let sql = format!(
        "SELECT ENGINE FROM INFORMATION_SCHEMA.TABLES
		WHERE {} AND TABLE_SCHEMA=? AND TABLE_NAME=?
		AND BINARY TABLE_SCHEMA=BINARY ? AND BINARY TABLE_NAME=BINARY ? AND TABLE_TYPE='BASE TABLE'",
        crate::mysql_data::CURRENT_SCHEMA
    );
    let (schema, name) = (object.schema.as_str(), object.name.as_str());
    let (found, _) = catalog::rows(conn, &sql, &[schema, name, schema, name], 1).await?;
    let Some(row) = found.first() else { return Err(innodb()) };
    if !text(&row[0])?.eq_ignore_ascii_case("InnoDB") {
        return Err(innodb());
    }
    trigger_safety(conn, object).await?;
    let (ansi_quotes, escape_strings) = catalog::ddl_mode(conn).await?;
    let definition = catalog::create_table(conn, object).await?;
    if definition.is_empty() || definition.len() > catalog::DDL_BYTE_LIMIT {
        return Err(error("The table definition is unavailable or too large to review safely."));
    }
    let schema = crate::mysql_schema::without_auto_increment(&definition, ansi_quotes, escape_strings)
        .ok_or_else(|| error("The table definition could not be verified for review."))?;
    Ok(hex(&Sha256::digest(schema.as_bytes())))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `proveMySQLNativeTriggerSafety`: TRIGGERS is filtered by privilege, so an empty result proves there is no
/// trigger only when the account holds a direct TRIGGER grant on the table or its database.
async fn trigger_safety(conn: &mut Conn, object: &Object) -> Result<(), WriteError> {
    const GRANTEE: &str = "CONCAT(QUOTE(LEFT(CURRENT_USER(),CHAR_LENGTH(CURRENT_USER())-
		CHAR_LENGTH(SUBSTRING_INDEX(CURRENT_USER(),'@',-1))-1)), '@', QUOTE(SUBSTRING_INDEX(CURRENT_USER(),'@',-1)))";
    const SCHEMA: &str = "CASE @@lower_case_table_names WHEN 0 THEN BINARY TABLE_SCHEMA=BINARY ?
		ELSE BINARY LOWER(CONVERT(TABLE_SCHEMA USING utf8mb4))=BINARY LOWER(CONVERT(? USING utf8mb4)) END";
    const TABLE: &str = "CASE @@lower_case_table_names WHEN 0 THEN BINARY TABLE_NAME=BINARY ?
		ELSE BINARY LOWER(CONVERT(TABLE_NAME USING utf8mb4))=BINARY LOWER(CONVERT(? USING utf8mb4)) END";
    let grant = format!(" AND PRIVILEGE_TYPE='TRIGGER' AND BINARY GRANTEE=BINARY {GRANTEE}");
    let (schema, name) = (object.schema.as_str(), object.name.as_str());
    let visible = catalog::row(
        conn,
        &format!(
            "SELECT EXISTS (SELECT 1 FROM INFORMATION_SCHEMA.TABLE_PRIVILEGES
		WHERE {SCHEMA} AND {TABLE}{grant})
		OR EXISTS (SELECT 1 FROM INFORMATION_SCHEMA.SCHEMA_PRIVILEGES WHERE {SCHEMA}{grant})"
        ),
        &[schema, schema, name, name, schema, schema],
    )
    .await?;
    if !flag(&visible[0])? {
        return Err(error("Native MySQL edits require a direct TRIGGER grant for this table or database to verify trigger safety."));
    }
    let triggers = catalog::row(
        conn,
        "SELECT EXISTS (SELECT 1 FROM INFORMATION_SCHEMA.TRIGGERS
		WHERE EVENT_OBJECT_SCHEMA=? AND EVENT_OBJECT_TABLE=? AND CASE @@lower_case_table_names
		WHEN 0 THEN BINARY EVENT_OBJECT_SCHEMA=BINARY ? AND BINARY EVENT_OBJECT_TABLE=BINARY ?
		ELSE BINARY LOWER(CONVERT(EVENT_OBJECT_SCHEMA USING utf8mb4))=BINARY LOWER(CONVERT(? USING utf8mb4))
			AND BINARY LOWER(CONVERT(EVENT_OBJECT_TABLE USING utf8mb4))=BINARY LOWER(CONVERT(? USING utf8mb4)) END)",
        &[schema, name, schema, name, schema, name],
    )
    .await?;
    if flag(&triggers[0])? {
        return Err(error("Native MySQL edits are unavailable for tables with triggers."));
    }
    Ok(())
}

/// `mysqlNativeReviewColumns`: the columns (`listColumns`) with their primary key positions from `SHOW INDEX`,
/// which resolves the exact table under the metadata lock.
pub(crate) async fn columns(conn: &mut Conn, object: &Object) -> Result<Vec<Column>, WriteError> {
    const SQL: &str = "SELECT c.COLUMN_NAME,c.COLUMN_TYPE,c.IS_NULLABLE,c.COLUMN_DEFAULT,COALESCE(k.ORDINAL_POSITION,0),
			COALESCE(c.GENERATION_EXPRESSION<>'', FALSE), COALESCE(c.EXTRA, '') FROM INFORMATION_SCHEMA.COLUMNS c
			LEFT JOIN INFORMATION_SCHEMA.KEY_COLUMN_USAGE k ON k.TABLE_SCHEMA=c.TABLE_SCHEMA AND k.TABLE_NAME=c.TABLE_NAME
			  AND CAST(k.TABLE_SCHEMA AS BINARY)=CAST(c.TABLE_SCHEMA AS BINARY) AND CAST(k.TABLE_NAME AS BINARY)=CAST(c.TABLE_NAME AS BINARY)
			  AND CAST(k.COLUMN_NAME AS BINARY)=CAST(c.COLUMN_NAME AS BINARY) AND k.CONSTRAINT_NAME='PRIMARY'
			WHERE c.TABLE_SCHEMA=? AND c.TABLE_NAME=?
			  AND CAST(c.TABLE_SCHEMA AS BINARY)=CAST(? AS BINARY) AND CAST(c.TABLE_NAME AS BINARY)=CAST(? AS BINARY)
			ORDER BY c.ORDINAL_POSITION";
    let (schema, name) = (object.schema.as_str(), object.name.as_str());
    let (rows, _) = catalog::rows(conn, SQL, &[schema, name, schema, name], usize::MAX).await?;
    let mut fields = Vec::with_capacity(rows.len());
    for row in &rows {
        let extra = text(&row[6])?;
        fields.push(Column {
            Name: text(&row[0])?,
            Type: text(&row[1])?,
            Nullable: text(&row[2])?,
            Default: row[3].clone().map_or(NullString { String: String::new(), Valid: false }, |text| NullString { String: text, Valid: true }),
            Primary: integer(&row[4])?,
            Generated: flag(&row[5])?,
            Identity: extra.split_whitespace().any(|attribute| attribute == "auto_increment"),
            ComparisonType: String::new(),
        });
    }
    let mut by_name = HashMap::with_capacity(fields.len());
    for (index, field) in fields.iter_mut().enumerate() {
        if by_name.insert(field.Name.clone(), index).is_some() {
            return Err(error("The table returned ambiguous column metadata."));
        }
        field.Primary = 0;
    }
    let keys = crate::mysql_schema::exact_primary_key(conn, object).await?;
    for (position, name) in keys.iter().enumerate() {
        let Some(&index) = by_name.get(name) else { return Err(error("The table returned incomplete primary key metadata.")) };
        fields[index].Primary = position as i64 + 1;
    }
    Ok(fields)
}

/// `planChanges` under a native review.
async fn plan_changes(conn: &mut Conn, source: &Source, object: &Object, changes: &[Change], review: &str, applying: bool) -> Result<Plan, WriteError> {
    if object.kind != "table" || changes.is_empty() || changes.len() > MAX_CHANGES {
        return Err(error("Choose a table and stage between one and 50 edits."));
    }
    let identity = identity(conn, object, applying).await?;
    let fields = columns(conn, object).await?;
    if fields.is_empty() {
        return Err(error("The table has no available column metadata."));
    }
    let mut keys: Vec<&Column> = fields.iter().filter(|field| field.Primary > 0).collect();
    keys.sort_by_key(|key| key.Primary);
    let table = catalog::qualified(object);
    let mut updates = Vec::with_capacity(changes.len());
    let mut seen_keys: HashMap<String, bool> = HashMap::new();
    let mut seen_cells = HashSet::new();
    for change in changes {
        let mut update = match change.kind.as_str() {
            "" | "update" => plan_update(&table, &keys, &fields, change)?,
            "insert" => plan_insert(&table, &fields, change)?,
            "delete" => plan_delete(&table, &fields, &keys, change)?,
            _ => return Err(error("Choose insert, delete or update for each staged row.")),
        };
        if let Some(guard) = &mut update.guard {
            for key in &keys {
                guard.key_columns.push(key.Name.clone());
                if float32_column(key) {
                    guard.float32_keys.push(key.Name.clone());
                }
            }
            let key = crate::json::go_encode(&guard.args).map_err(|_| error("json: unsupported value"))?;
            let deleting = change.kind == "delete";
            if let Some(&previous) = seen_keys.get(&key)
                && (deleting || previous)
            {
                return Err(error("A staged delete overlaps another staged edit for the same primary key. Remove the conflicting edit and review again."));
            }
            seen_keys.insert(key.clone(), deleting);
            if !deleting && !seen_cells.insert((key, change.column.clone())) {
                return Err(error("A cell is updated more than once in this batch. Keep one update for that cell and review again."));
            }
        }
        updates.push(update);
    }
    let digest = digest(source, object, review, &identity, &fields, &updates)?;
    Ok(Plan { updates, digest })
}

/// Bind parameters as go-sql-driver takes them: `?` each.
#[derive(Default)]
struct Binds {
    args: Vec<Arg>,
}

impl Binds {
    fn add(&mut self, arg: Arg) -> String {
        self.args.push(arg);
        "?".to_owned()
    }
}

/// `mutationParameter` for MySQL: the value as text, or NULL.
fn mutation_parameter(binds: &mut Binds, cell: &Cell, null_allowed: bool) -> Result<String, WriteError> {
    let value = mutation_value(cell, null_allowed)?;
    Ok(binds.add(value.map_or(Arg::Null, Arg::Text)))
}

/// `mysqlFloat32Column`.
fn float32_column(field: &Column) -> bool {
    base_type(&field.Type.to_lowercase()) == "float"
}

/// The type name before any length or attribute.
fn base_type(data_type: &str) -> &str {
    let base = data_type.split('(').next().unwrap_or_default();
    base.split(' ').next().unwrap_or_default()
}

/// `nativeMySQLKeyParameter`: a FLOAT key binds the float32 the grid showed, promoted to float64, so the
/// comparison does not use a differently rounded value.
fn key_parameter(field: &Column, text: &str, binds: &mut Binds) -> Result<String, WriteError> {
    if !float32_column(field) {
        return comparison_parameter(&field.Type, text, binds);
    }
    match text.parse::<f32>() {
        Ok(number) if number.is_finite() => Ok(binds.add(Arg::Float(f64::from(number)))),
        _ => Err(error("A primary key contains an invalid floating-point value.")),
    }
}

/// `mysqlComparisonParameter`.
fn comparison_parameter(data_type: &str, term: &str, binds: &mut Binds) -> Result<String, WriteError> {
    let data_type = data_type.to_lowercase();
    let number = term.trim();
    match base_type(&data_type) {
        "decimal" | "numeric" | "dec" | "fixed" => {
            let mut scale_limit = 30;
            if let Some((_, dimensions)) = data_type.split_once(',') {
                let scale = dimensions.split(')').next().unwrap_or_default();
                if let Ok(declared) = scale.parse::<i64>()
                    && declared > 30
                    && declared <= 38
                {
                    // MariaDB supports wider scales than Oracle MySQL.
                    scale_limit = declared as usize;
                }
            }
            decimal_parameter(number, scale_limit, binds)
        }
        base @ ("tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" | "bit" | "year") => {
            integer_parameter(number, base == "bit" || data_type.contains(" unsigned"), binds)
        }
        "float" | "double" | "real" => {
            let invalid = || error("Enter a valid finite number.");
            if number.contains(['_', 'x', 'X', 'p', 'P']) {
                return Err(invalid());
            }
            let value = number.parse::<f64>().ok().filter(|value| value.is_finite()).ok_or_else(invalid)?;
            Ok(binds.add(Arg::Float(value)))
        }
        "date" => Ok(format!("CAST({} AS DATE)", binds.add(Arg::Text(term.to_owned())))),
        "datetime" | "timestamp" => Ok(format!("CAST({} AS DATETIME(6))", binds.add(Arg::Text(term.to_owned())))),
        "time" => Ok(format!("CAST({} AS TIME(6))", binds.add(Arg::Text(term.to_owned())))),
        _ => Ok(binds.add(Arg::Text(term.to_owned()))),
    }
}

/// `mysqlDecimalParameter`: the value at its own scale, so a comparison neither rounds nor widens it.
fn decimal_parameter(term: &str, max_scale: usize, binds: &mut Binds) -> Result<String, WriteError> {
    let digits = term.strip_prefix(['+', '-']).unwrap_or(term);
    let (whole, fraction) = digits.split_once('.').unwrap_or((digits, ""));
    let scale = fraction.trim_end_matches('0').len();
    let precision = whole.trim_start_matches('0').len() + scale;
    let ascii = |text: &str| text.bytes().all(|byte| byte.is_ascii_digit());
    if whole.len() + fraction.len() == 0 || !ascii(whole) || !ascii(fraction) || scale > max_scale || precision > 65 {
        return Err(error("Enter a decimal value within the database precision and scale limits."));
    }
    Ok(format!("CAST({} AS DECIMAL(65,{scale}))", binds.add(Arg::Text(term.to_owned()))))
}

/// `integerParameter`.
fn integer_parameter(term: &str, unsigned: bool, binds: &mut Binds) -> Result<String, WriteError> {
    if unsigned {
        // `strconv.ParseUint` after one `+` is removed: a second sign is invalid.
        let digits = term.strip_prefix('+').unwrap_or(term);
        let value = Some(digits).filter(|digits| !digits.starts_with('+')).and_then(|digits| digits.parse::<u64>().ok());
        return value.map(|value| binds.add(Arg::Unsigned(value))).ok_or_else(|| error("Enter a valid unsigned integer."));
    }
    term.parse::<i64>().map(|value| binds.add(Arg::Integer(value))).map_err(|_| error("Enter a valid integer."))
}

/// `changeKeyPredicate` under a native review: the primary key as loaded.
fn key_predicate(keys: &[&Column], original: &BTreeMap<String, Cell>) -> Result<(String, Vec<Arg>), WriteError> {
    let mut binds = Binds::default();
    let mut clauses = Vec::with_capacity(keys.len());
    for key in keys {
        let text = original.get(&key.Name).map(|cell| cell.text.as_str()).unwrap_or_default();
        let argument = key_parameter(key, text, &mut binds)
            .map_err(|failure| error(format!("Primary key column {}: {}", go_quoted(&key.Name), failure.error.text(""))))?;
        clauses.push(format!("{} = {argument}", quote(&key.Name)));
    }
    Ok((format!(" WHERE {}", clauses.join(" AND ")), binds.args))
}

fn guard(sql: String, args: Vec<Arg>, original: BTreeMap<String, Cell>) -> Guard {
    Guard { sql, args, original, float32_keys: Vec::new(), key_columns: Vec::new() }
}

/// `planUpdate`.
fn plan_update(table: &str, keys: &[&Column], fields: &[Column], change: &Change) -> Result<Update, WriteError> {
    if keys.is_empty() {
        return Err(error("This table needs a primary key before cells can be edited."));
    }
    let Some(field) = fields.iter().find(|field| field.Name == change.column).filter(|field| field.Primary == 0 && !field.Generated) else {
        return Err(error("Select a writable non-key column."));
    };
    if change.replacement.kind == "null" && field.Nullable.eq_ignore_ascii_case("no") {
        return Err(error(format!("Column {} requires a value.", go_quoted(&field.Name))));
    }
    let mut binds = Binds::default();
    let replacement = mutation_parameter(&mut binds, &change.replacement, true)?;
    let missing = Cell::default();
    let mut clauses = Vec::with_capacity(keys.len() + 1);
    for key in keys {
        let cell = change.original.get(&key.Name).unwrap_or(&missing);
        mutation_value(cell, false)?;
        let argument = key_parameter(key, &cell.text, &mut binds)?;
        clauses.push(format!("{} = {argument}", quote(&key.Name)));
    }
    let old = mutation_parameter(&mut binds, change.original.get(&field.Name).unwrap_or(&missing), true)?;
    clauses.push(format!("{} <=> {old}", quote(&field.Name)));
    let sql = format!("UPDATE {table} SET {} = {replacement} WHERE {}", quote(&field.Name), clauses.join(" AND "));
    let (predicate, guard_args) = key_predicate(keys, &change.original)?;
    let mut projection: Vec<String> = keys.iter().map(|key| quote(&key.Name)).collect();
    projection.push(quote(&field.Name));
    let mut original = BTreeMap::new();
    for name in keys.iter().map(|key| &key.Name).chain([&field.Name]) {
        original.insert(name.clone(), change.original.get(name).cloned().unwrap_or_default());
    }
    let guard = guard(format!("SELECT {} FROM {table}{predicate} FOR UPDATE", projection.join(", ")), guard_args, original);
    Ok(Update { sql, args: binds.args, guard: Some(guard), insert_columns: Vec::new() })
}

/// `planInsert`.
fn plan_insert(table: &str, fields: &[Column], change: &Change) -> Result<Update, WriteError> {
    let mut binds = Binds::default();
    let mut names = Vec::new();
    let mut insert_columns = Vec::new();
    let mut parameters = Vec::new();
    for field in fields {
        let Some(cell) = change.values.get(&field.Name) else { continue };
        if field.Generated {
            return Err(error(format!("Omit generated column {} to use its database value.", go_quoted(&field.Name))));
        }
        if cell.kind == "null" && field.Primary == 0 && field.Nullable.eq_ignore_ascii_case("no") {
            return Err(error(format!("Column {} requires a value.", go_quoted(&field.Name))));
        }
        let parameter = mutation_parameter(&mut binds, cell, field.Primary == 0)
            .map_err(|failure| error(format!("Column {}: {}", go_quoted(&field.Name), failure.error.text(""))))?;
        insert_columns.push(field.Name.clone());
        names.push(quote(&field.Name));
        parameters.push(parameter);
    }
    if names.len() != change.values.len() {
        return Err(error("An insert contains an unknown column."));
    }
    let sql = if names.is_empty() {
        format!("INSERT INTO {table} () VALUES ()")
    } else {
        format!("INSERT INTO {table} ({}) VALUES ({})", names.join(", "), parameters.join(", "))
    };
    Ok(Update { sql, args: binds.args, guard: None, insert_columns })
}

/// `planDelete`.
fn plan_delete(table: &str, fields: &[Column], keys: &[&Column], change: &Change) -> Result<Update, WriteError> {
    if keys.is_empty() {
        return Err(error("This table needs a primary key before a row can be deleted."));
    }
    let incomplete = || error("Deleting a row requires every column from the loaded row.");
    if change.original.len() != fields.len() {
        return Err(incomplete());
    }
    for field in fields {
        let cell = change.original.get(&field.Name).ok_or_else(incomplete)?;
        mutation_value(cell, field.Primary == 0).map_err(|failure| error(format!("Column {}: {}", go_quoted(&field.Name), failure.error.text(""))))?;
    }
    let (predicate, args) = key_predicate(keys, &change.original)?;
    let guard = guard(format!("SELECT * FROM {table}{predicate} FOR UPDATE"), args.clone(), change.original.clone());
    Ok(Update { sql: format!("DELETE FROM {table}{predicate}"), args, guard: Some(guard), insert_columns: Vec::new() })
}

/// `digestChanges` under a native review: everything the apply must find unchanged, without credentials.
fn digest(source: &Source, object: &Object, review: &str, identity: &str, fields: &[Column], updates: &[Update]) -> Result<String, WriteError> {
    #[derive(Serialize)]
    #[allow(non_snake_case)]
    struct Review<'a> {
        Version: i64,
        NativeReview: &'a str,
        Source: LayoutSource<'a>,
        Object: &'a Object,
        Identity: &'a str,
        Fields: &'a [Column],
        Updates: &'a [Update],
    }
    let encoded = crate::json::go_encode(&Review {
        Version: 1,
        NativeReview: review,
        Source: LayoutSource::of(source, source.read_only),
        Object: object,
        Identity: identity,
        Fields: fields,
        Updates: updates,
    })
    .map_err(|_| error("json: unsupported value"))?;
    Ok(hex(&Sha256::digest(encoded.as_bytes())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(name: &str, data_type: &str) -> Column {
        Column {
            Name: name.into(),
            Type: data_type.into(),
            Nullable: "NO".into(),
            Default: NullString { String: String::new(), Valid: false },
            Primary: 1,
            Generated: false,
            Identity: false,
            ComparisonType: String::new(),
        }
    }

    fn bound(data_type: &str, term: &str) -> Result<(String, Vec<Arg>), String> {
        let mut binds = Binds::default();
        key_parameter(&column("k", data_type), term, &mut binds).map(|sql| (sql, binds.args)).map_err(|failure| failure.error.text(""))
    }

    /// `TestNativeMySQLKeyParameter` and the MySQL cases of `mysqlComparisonParameter`.
    #[test]
    fn key_parameters_bind_as_go() {
        assert_eq!(bound("float", "1.1").unwrap().1, [Arg::Float(f64::from(1.1f32))]);
        assert_eq!(crate::json::go_encode(&bound("float", "1.1").unwrap().1).unwrap(), "[1.100000023841858]");
        assert!(bound("float(7,3)", "inf").is_err());
        assert!(bound("float", "1e39").is_err());
        assert_eq!(bound("int unsigned", "+7").unwrap().1, [Arg::Unsigned(7)]);
        assert_eq!(bound("bigint unsigned", "++7").unwrap_err(), "Enter a valid unsigned integer.");
        assert_eq!(bound("bit(3)", "-1").unwrap_err(), "Enter a valid unsigned integer.");
        assert_eq!(bound("int", " -5 ").unwrap().1, [Arg::Integer(-5)]);
        assert_eq!(bound("decimal(10,2)", "-001.50").unwrap(), ("CAST(? AS DECIMAL(65,1))".into(), vec![Arg::Text("-001.50".into())]));
        assert!(bound("decimal(65,38)", &format!("0.{}", "1".repeat(38))).is_ok());
        assert!(bound("decimal(65,30)", &format!("0.{}", "1".repeat(31))).is_err());
        assert_eq!(bound("double", "0x1p3").unwrap_err(), "Enter a valid finite number.");
        assert_eq!(bound("double", "1e16").unwrap().1, [Arg::Float(1e16)]);
        assert_eq!(crate::json::go_encode(&[Arg::Float(1e16), Arg::Float(1e21), Arg::Float(1e-7)]).unwrap(), "[10000000000000000,1e+21,1e-7]");
        assert_eq!(bound("datetime(3)", " 2024-01-01 ").unwrap(), ("CAST(? AS DATETIME(6))".into(), vec![Arg::Text(" 2024-01-01 ".into())]));
        assert_eq!(bound("varchar(9)", " a ").unwrap(), ("?".into(), vec![Arg::Text(" a ".into())]));
    }

    /// Pinned while the Go build still matched it byte for byte in the live tests.
    #[test]
    fn the_review_digest_is_pinned() {
        let source: Source = serde_json::from_value(serde_json::json!({
            "engine": "mysql", "host": "db.example.com", "port": 3307, "database": "app", "user": "reviewer",
            "password": "secret", "ca_certificate_pem": "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n",
            "mysql_session_time_zone": "+03:00",
        }))
        .unwrap();
        let object: Object = serde_json::from_value(serde_json::json!({"schema": "şema", "name": "tablö", "kind": "table"})).unwrap();
        let fields = [column("id", "float")];
        let original = BTreeMap::from([("id".to_owned(), Cell { kind: "number".into(), text: "1.5".into() })]);
        let updates = [Update {
            sql: "INSERT INTO `şema`.`tablö` (`id`, `name`) VALUES (?, ?)".into(),
            args: vec![Arg::Float(1.5), Arg::Text("Zoë".into()), Arg::Unsigned(7), Arg::Null],
            guard: Some(Guard {
                sql: "SELECT * FROM `şema`.`tablö` WHERE `id` = ? FOR UPDATE".into(),
                args: vec![Arg::Float(1.5)],
                original,
                float32_keys: vec!["id".into()],
                key_columns: vec!["id".into()],
            }),
            insert_columns: vec!["id".into(), "name".into()],
        }];
        assert_eq!(
            digest(&source, &object, "review-1", "identity-1", &fields, &updates).unwrap(),
            "b8b9657b38b66a024dc38cc417dda13cb6fab18698b0a53ccda4a9bae269ba33"
        );
    }
}
