//! `native-schema-snapshot` for MySQL and MariaDB (`readMySQLNativeSchema` in `native_schema_mysql.go`, the append
//! proofs of `native_migration_mysql.go` and the index proofs of `native_migration_mysql_indexes.go`).
//!
//! The snapshot covers the current database. Tables are checked against their `SHOW CREATE TABLE` definition, whose
//! fingerprint (without the `AUTO_INCREMENT` counter) is the table's definition facet; what the user's grants or the
//! definition cannot confirm is marked as a limitation instead.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::browse::Object;
use crate::mysql::Conn;
use crate::mysql_catalog::{self as catalog, ddl_identifier, text};
use crate::postgres::DEFAULT_OPERATION_TIMEOUT;
use crate::schema::{
    AppendColumn, AppendProof, BYTE_LIMIT, CatalogQueries, CatalogReader, Column, IndexesProof, MigrationIndex, OBJECT_LIMIT, RECORD_LIMIT, SchemaError,
    Snapshot, Table, collect, drop_migration_indexes, go_hash, hex, valid_name,
};
use crate::source::Source;
use crate::sql_check::quoted_end;

/// Reads a single-table catalog statement with the database and table names bound to its placeholders.
pub(crate) struct TableReader<'a> {
    pub(crate) conn: &'a mut Conn,
    pub(crate) schema: &'a str,
    pub(crate) name: &'a str,
}

impl CatalogReader for TableReader<'_> {
    async fn read(&mut self, statement: &str, limit: usize) -> Result<(Vec<crate::schema::Row>, bool), SchemaError> {
        catalog::rows(self.conn, statement, &[self.schema, self.name, self.name], limit).await
    }
}

/// Reads a catalog statement with the database name bound to its one placeholder.
struct MysqlReader<'a> {
    conn: &'a mut Conn,
    schema: &'a str,
}

impl CatalogReader for MysqlReader<'_> {
    async fn read(&mut self, statement: &str, limit: usize) -> Result<(Vec<crate::schema::Row>, bool), SchemaError> {
        catalog::rows(self.conn, statement, &[self.schema], limit).await
    }
}

/// `mysqlNativeIndexFields`.
fn index_fields(present: &HashSet<String>) -> String {
    let mut fields = "s.COLUMN_NAME,s.SUB_PART,s.COLLATION,s.INDEX_TYPE,s.NON_UNIQUE,s.INDEX_COMMENT".to_owned();
    for name in ["IS_VISIBLE", "EXPRESSION", "IGNORED"] {
        if present.contains(&format!("STATISTICS.{name}")) {
            fields += &format!(",s.{name}");
        }
    }
    fields
}

/// `mysqlNativeCatalogQueries` for the whole database, or for one table when `single_table` (the table's name then
/// follows the database name as two more arguments).
pub(crate) fn catalog_queries(present: &HashSet<String>, single_table: bool) -> CatalogQueries {
    let table = |column: &str| if single_table { format!(" AND {column}=? AND BINARY {column}=BINARY ?") } else { String::new() };
    CatalogQueries {
        columns: format!(
            "SELECT c.TABLE_SCHEMA,c.TABLE_NAME,c.COLUMN_NAME,c.COLUMN_TYPE,c.IS_NULLABLE='YES',c.COLUMN_DEFAULT,
			COALESCE(k.SEQ_IN_INDEX,0),JSON_ARRAY(c.EXTRA,c.GENERATION_EXPRESSION,c.COLLATION_NAME)
			FROM INFORMATION_SCHEMA.COLUMNS c LEFT JOIN INFORMATION_SCHEMA.STATISTICS k
			ON k.TABLE_SCHEMA=c.TABLE_SCHEMA AND k.TABLE_NAME=c.TABLE_NAME AND k.COLUMN_NAME=c.COLUMN_NAME AND k.INDEX_NAME='PRIMARY'
			AND BINARY k.TABLE_SCHEMA=BINARY c.TABLE_SCHEMA AND BINARY k.TABLE_NAME=BINARY c.TABLE_NAME
			AND BINARY k.COLUMN_NAME=BINARY c.COLUMN_NAME
			WHERE c.TABLE_SCHEMA=DATABASE() AND BINARY c.TABLE_SCHEMA=BINARY ?{}
			ORDER BY BINARY c.TABLE_NAME,c.ORDINAL_POSITION",
            table("c.TABLE_NAME")
        ),
        foreign_keys: format!(
            "SELECT k.TABLE_SCHEMA,k.TABLE_NAME,k.CONSTRAINT_NAME,k.CONSTRAINT_NAME,
			k.REFERENCED_TABLE_SCHEMA,k.REFERENCED_TABLE_NAME,k.COLUMN_NAME,k.REFERENCED_COLUMN_NAME,
			r.UPDATE_RULE,r.DELETE_RULE,r.MATCH_OPTION
			FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE k JOIN INFORMATION_SCHEMA.REFERENTIAL_CONSTRAINTS r
			ON k.CONSTRAINT_SCHEMA=r.CONSTRAINT_SCHEMA AND k.CONSTRAINT_NAME=r.CONSTRAINT_NAME AND k.TABLE_NAME=r.TABLE_NAME
			AND BINARY k.CONSTRAINT_SCHEMA=BINARY r.CONSTRAINT_SCHEMA AND BINARY k.CONSTRAINT_NAME=BINARY r.CONSTRAINT_NAME
			AND BINARY k.TABLE_NAME=BINARY r.TABLE_NAME
			JOIN INFORMATION_SCHEMA.TABLES p ON p.TABLE_SCHEMA=k.REFERENCED_TABLE_SCHEMA AND p.TABLE_NAME=k.REFERENCED_TABLE_NAME
			AND BINARY p.TABLE_SCHEMA=BINARY k.REFERENCED_TABLE_SCHEMA AND BINARY p.TABLE_NAME=BINARY k.REFERENCED_TABLE_NAME
			WHERE k.TABLE_SCHEMA=DATABASE() AND BINARY k.TABLE_SCHEMA=BINARY ?{}
			AND BINARY p.TABLE_SCHEMA=BINARY k.TABLE_SCHEMA
			ORDER BY BINARY k.TABLE_NAME,BINARY k.CONSTRAINT_NAME,k.ORDINAL_POSITION",
            table("k.TABLE_NAME")
        ),
        facets: vec![
            format!(
                "SELECT v.TABLE_SCHEMA,v.TABLE_NAME,'object definition',
				IF(NULLIF(v.VIEW_DEFINITION,'') IS NULL,NULL,
					JSON_ARRAY(v.VIEW_DEFINITION,v.CHECK_OPTION,v.SECURITY_TYPE,v.DEFINER,v.CHARACTER_SET_CLIENT,v.COLLATION_CONNECTION))
				FROM INFORMATION_SCHEMA.VIEWS v WHERE v.TABLE_SCHEMA=DATABASE() AND BINARY v.TABLE_SCHEMA=BINARY ?{}",
                table("v.TABLE_NAME")
            ),
            format!(
                "SELECT s.TABLE_SCHEMA,s.TABLE_NAME,CONCAT('index ',JSON_ARRAY(s.INDEX_NAME,s.SEQ_IN_INDEX)),JSON_ARRAY({})
				FROM INFORMATION_SCHEMA.STATISTICS s WHERE s.TABLE_SCHEMA=DATABASE() AND BINARY s.TABLE_SCHEMA=BINARY ?{}",
                index_fields(present),
                table("s.TABLE_NAME")
            ),
            format!(
                "SELECT EVENT_OBJECT_SCHEMA,EVENT_OBJECT_TABLE,CONCAT('trigger ',TRIGGER_NAME),
				JSON_ARRAY(ACTION_ORDER,ACTION_TIMING,EVENT_MANIPULATION,ACTION_STATEMENT,SQL_MODE,DEFINER)
				FROM INFORMATION_SCHEMA.TRIGGERS WHERE EVENT_OBJECT_SCHEMA=DATABASE() AND BINARY EVENT_OBJECT_SCHEMA=BINARY ?{}",
                table("EVENT_OBJECT_TABLE")
            ),
        ],
    }
}

/// The user's privileges on the database and its tables (`mysqlNativeGrants`).
#[derive(Default)]
pub(crate) struct Grants {
    schema: HashSet<String>,
    tables: HashMap<String, HashSet<String>>,
}

impl Grants {
    pub(crate) fn has(&self, table: &str, privilege: &str) -> bool {
        self.schema.contains(privilege) || self.tables.get(table).is_some_and(|privileges| privileges.contains(privilege))
    }

    pub(crate) fn on_schema(&self, privilege: &str) -> bool {
        self.schema.contains(privilege)
    }
}

/// `readMySQLNativeGrants`: the user's own grants on `schema` and its tables. A migration also needs ALTER and
/// LOCK TABLES.
pub(crate) async fn read_grants(conn: &mut Conn, schema: &str, migration: bool) -> Result<Grants, SchemaError> {
    const GRANTEE: &str = "CONCAT(QUOTE(LEFT(CURRENT_USER(),CHAR_LENGTH(CURRENT_USER())-
		CHAR_LENGTH(SUBSTRING_INDEX(CURRENT_USER(),'@',-1))-1)), '@', QUOTE(SUBSTRING_INDEX(CURRENT_USER(),'@',-1)))";
    let matching = format!(
        " CASE @@lower_case_table_names WHEN 0 THEN BINARY TABLE_SCHEMA=BINARY ?
		ELSE BINARY LOWER(CONVERT(TABLE_SCHEMA USING utf8mb4))=BINARY LOWER(CONVERT(? USING utf8mb4)) END
		AND BINARY GRANTEE=BINARY {GRANTEE}"
    );
    let privileges =
        if migration { " AND PRIVILEGE_TYPE IN ('SELECT','TRIGGER','ALTER','LOCK TABLES')" } else { " AND PRIVILEGE_TYPE IN ('SELECT','TRIGGER')" };
    let statement = format!(
        "SELECT NULL,PRIVILEGE_TYPE FROM INFORMATION_SCHEMA.SCHEMA_PRIVILEGES WHERE{matching}{privileges} UNION ALL SELECT TABLE_NAME,PRIVILEGE_TYPE FROM INFORMATION_SCHEMA.TABLE_PRIVILEGES WHERE{matching}{privileges} LIMIT 25001"
    );
    let (found, more) = catalog::rows(conn, &statement, &[schema, schema, schema, schema], RECORD_LIMIT).await?;
    if more {
        return Err(SchemaError::new("The schema grant metadata exceeds the verification limit."));
    }
    let mut grants = Grants::default();
    for row in &found {
        let privilege = text(&row[1])?;
        match &row[0] {
            None => {
                grants.schema.insert(privilege);
            }
            Some(table) => {
                grants.tables.entry(table.clone()).or_default().insert(privilege);
            }
        }
    }
    Ok(grants)
}

/// Whether a server error is MySQL's refusal to show a table's metadata (`mysqlNativeMetadataDenied`: 1142, 1143).
pub(crate) fn metadata_denied(error: &SchemaError) -> bool {
    let text = error.text("");
    ["Error 1142 ", "Error 1142:", "Error 1143 ", "Error 1143:"].iter().any(|prefix| text.starts_with(prefix))
}

fn mark_limited(table: &mut Table, section: &str) {
    if !table.limitations.iter().any(|known| known == section) {
        table.limitations.push(section.into());
    }
}

/// `native-schema-snapshot` for MySQL: the current database, in a repeatable-read, read-only transaction.
pub async fn schema_snapshot(source: &Source, schema: &str) -> Result<Snapshot, SchemaError> {
    let deadline = std::time::Instant::now() + DEFAULT_OPERATION_TIMEOUT;
    crate::mysql::run_conn(source, DEFAULT_OPERATION_TIMEOUT, deadline, false, async |conn: &mut Conn| {
        catalog::begin_read_only(conn).await?;
        let snapshot = snapshot_in_transaction(conn, schema).await;
        // The Go driver rolls back in a deferred call and ignores its result.
        let _ = conn.exec("ROLLBACK").await;
        snapshot
    })
    .await
}

/// `readNativeSchemaInTx` for MySQL.
pub(crate) async fn snapshot_in_transaction(conn: &mut Conn, schema: &str) -> Result<Snapshot, SchemaError> {
    let namespaces = crate::schema::mysql_namespace_names(conn).await?;
    if !namespaces.iter().any(|name| name == schema) {
        return Err(SchemaError::new("The selected namespace is no longer available with the same name."));
    }
    let statement = format!(
        "SELECT object_schema,object_name,object_kind FROM ({} AND TABLE_TYPE IN ('BASE TABLE','VIEW')) AS candidate WHERE CAST(object_schema AS BINARY)=CAST(? AS BINARY) ORDER BY CAST(object_name AS BINARY) LIMIT {}",
        crate::mysql::OBJECT_LIST_SOURCE,
        OBJECT_LIMIT + 1
    );
    let (rows, more) = catalog::rows(conn, &statement, &[schema], OBJECT_LIMIT).await?;
    let mut objects = Vec::with_capacity(rows.len());
    for row in &rows {
        objects.push(Object { schema: text(&row[0])?, name: text(&row[1])?, kind: text(&row[2])? });
    }
    if more {
        return Err(SchemaError::new(format!("Native schema inspection supports up to {OBJECT_LIMIT} visible tables and views.")));
    }
    if objects.iter().any(|object| object.schema != schema || !valid_name(&object.name)) {
        return Err(SchemaError::new("The catalog returned ambiguous namespace or object metadata."));
    }
    let (snapshot, complete) = native_schema(conn, schema, objects).await?;
    crate::schema::finish(snapshot, schema, namespaces, complete)
}

/// `readMySQLNativeSchema`: the snapshot and whether a database-wide SELECT grant covers every table.
async fn native_schema(conn: &mut Conn, schema: &str, objects: Vec<Object>) -> Result<(Snapshot, bool), SchemaError> {
    let grants = read_grants(conn, schema, false).await?;
    let present = catalog::catalog_fields(conn).await?;
    let mut snapshot = collect(&mut MysqlReader { conn, schema }, "mysql", objects, &catalog_queries(&present, false)).await?;
    let (ansi_quotes, escape) = catalog::ddl_mode(conn).await?;
    let dialect = migration_dialect(conn).await?;
    let mut budget = BYTE_LIMIT as isize;
    let complete = grants.on_schema("SELECT");
    let index_proof = complete && (present.contains("STATISTICS.IS_VISIBLE") || present.contains("STATISTICS.IGNORED"));
    let visible: HashSet<String> = snapshot.tables.iter().map(|table| table.object.name.clone()).collect();
    let settings = DdlSettings { ansi_quotes, escape, dialect: &dialect };
    for table in &mut snapshot.tables {
        if table.object.kind == "view" {
            if table.facets.get("object definition").is_none_or(String::is_empty) {
                table.facets.remove("object definition");
                mark_limited(table, "definitions");
            }
            verify_view_columns(conn, &grants, table).await;
            continue;
        }
        if !grants.has(&table.object.name, "TRIGGER") {
            mark_limited(table, "triggers");
        }
        verify_table(conn, &grants, table, &visible, &settings, &mut budget, index_proof).await?;
    }
    if index_proof && let Err(error) = verify_index_keys(conn, schema, &mut snapshot, &present).await {
        if !metadata_denied(&error) {
            return Err(error);
        }
        drop_migration_indexes(&mut snapshot);
    }
    Ok((snapshot, complete))
}

/// How the session writes `SHOW CREATE TABLE`, and the server version the migration proofs are bound to.
pub(crate) struct DdlSettings<'a> {
    pub(crate) ansi_quotes: bool,
    pub(crate) escape: bool,
    /// The server version, or empty when the SQL mode leaves declaration details out.
    pub(crate) dialect: &'a str,
}

/// `mysqlMigrationDialect`.
pub(crate) async fn migration_dialect(conn: &mut Conn) -> Result<String, SchemaError> {
    let row = catalog::row(conn, "SELECT VERSION(),@@session.sql_mode", &[]).await?;
    let (version, mode) = (text(&row[0])?, text(&row[1])?);
    // SHOW CREATE omits declaration details in these SQL modes.
    if mode.split(',').any(|option| matches!(option, "NO_FIELD_OPTIONS" | "NO_KEY_OPTIONS" | "NO_TABLE_OPTIONS")) {
        return Ok(String::new());
    }
    Ok(version)
}

/// `verifyNativeMySQLViewColumns`: without a SELECT grant the catalog may hide columns, so the view's result columns
/// must match.
async fn verify_view_columns(conn: &mut Conn, grants: &Grants, table: &mut Table) {
    if grants.has(&table.object.name, "SELECT") && !table.columns.is_empty() {
        return;
    }
    match catalog::compare_column_names(conn, &table.object).await {
        Ok(names) if !names.is_empty() && columns_match(&names, &table.columns) => {}
        _ => mark_limited(table, "columns"),
    }
}

/// `catalogColumnsMatch`.
fn columns_match(names: &[String], columns: &[Column]) -> bool {
    names.len() == columns.len() && names.iter().zip(columns).all(|(name, column)| *name == column.name)
}

/// `verifyNativeMySQLTable`.
pub(crate) async fn verify_table(
    conn: &mut Conn,
    grants: &Grants,
    table: &mut Table,
    visible: &HashSet<String>,
    settings: &DdlSettings<'_>,
    budget: &mut isize,
    index_proof: bool,
) -> Result<(), SchemaError> {
    let definition = match catalog::create_table(conn, &table.object).await {
        Ok(definition) => definition,
        Err(error) if metadata_denied(&error) => String::new(),
        Err(error) => return Err(error),
    };
    *budget -= definition.len() as isize;
    if *budget < 0 {
        return Err(SchemaError::new("The table definitions exceed the native schema verification limit."));
    }
    let normalized = without_auto_increment(&definition, settings.ansi_quotes, settings.escape);
    let (keys, names) = catalog::create_table_fields(&definition, settings.ansi_quotes, settings.escape);
    let Some(normalized) = normalized.filter(|_| !names.is_empty()) else {
        mark_limited(table, "definitions");
        mark_limited(table, "foreign_keys");
        table.foreign_keys.clear();
        if !grants.has(&table.object.name, "SELECT") || table.columns.is_empty() {
            mark_limited(table, "columns");
            mark_limited(table, "indexes");
        }
        return Ok(());
    };
    table.facets.insert("object definition".into(), hex(&Sha256::digest(normalized.as_bytes())));
    if !columns_match(&names, &table.columns) {
        mark_limited(table, "columns");
        mark_limited(table, "indexes");
    } else if definition.contains("PRIMARY KEY") {
        let primary = match exact_primary_key(conn, &table.object).await {
            Ok(primary) => Some(primary),
            Err(error) if metadata_denied(&error) => None,
            Err(error) => return Err(error),
        };
        if !primary.is_some_and(|primary| set_primary_ordinals(&mut table.columns, &primary)) {
            mark_limited(table, "columns");
        }
    }
    let mut complete = keys.len() == table.foreign_keys.len();
    let schema = table.object.schema.clone();
    table.foreign_keys.retain(|key| {
        let unverified = keys.get(&key.name) != Some(&key.columns.len()) || key.target_schema != schema || !visible.contains(&key.target_name);
        complete = complete && !unverified;
        !unverified
    });
    if !complete {
        mark_limited(table, "foreign_keys");
    }
    if !settings.dialect.is_empty() && table.limitations.is_empty() {
        table.migration_append = append_proof(table, &normalized, settings)?;
        if index_proof && table.migration_append.is_some() {
            table.migration_indexes = index_proof_of(table, &normalized, settings)?;
        }
    }
    Ok(())
}

/// `mysqlReadExactPrimaryKey`: the primary key's columns in key order, from `SHOW INDEX`.
pub(crate) async fn exact_primary_key(conn: &mut Conn, object: &Object) -> Result<Vec<String>, SchemaError> {
    primary_key(conn, object, false).await
}

/// `mysqlReadPrimaryKey`: the primary key's columns in key order; when `ordered`, only a BTREE key whose columns all
/// run in one direction, so its order is the order of the key values.
pub(crate) async fn primary_key(conn: &mut Conn, object: &Object, ordered: bool) -> Result<Vec<String>, SchemaError> {
    let invalid = || SchemaError::new("The table returned incomplete primary key metadata.");
    let mut rows = conn.query(&format!("SHOW INDEX FROM {} WHERE Key_name = 'PRIMARY'", catalog::qualified(object))).await?;
    let find = |name: &str| rows.columns.iter().position(|column| column.name.eq_ignore_ascii_case(name));
    let (name_column, sequence_column) = (find("Column_name"), find("Seq_in_index"));
    let (direction_column, type_column) = (find("Collation"), find("Index_type"));
    let mut found = Vec::new();
    while let Some(row) = rows.next().await? {
        found.push(row);
    }
    rows.close().await?;
    let (Some(name_column), Some(sequence_column)) = (name_column, sequence_column) else { return Err(invalid()) };
    if ordered && (direction_column.is_none() || type_column.is_none()) {
        return Err(invalid());
    }
    let text = |row: &[Option<Vec<u8>>], column: Option<usize>| column.and_then(|column| row[column].clone()).unwrap_or_default();
    let mut first_direction: Option<Vec<u8>> = None;
    let mut ordinals: BTreeMap<i64, String> = BTreeMap::new();
    let mut seen = HashSet::new();
    for row in found {
        let name = row[name_column].as_deref().map(|bytes| String::from_utf8_lossy(bytes).into_owned());
        let sequence: i64 = row[sequence_column]
            .as_deref()
            .and_then(|bytes| std::str::from_utf8(bytes).ok()?.parse().ok())
            .ok_or_else(|| SchemaError::new("sql: Scan error: invalid integer"))?;
        let Some(name) = name.filter(|name| valid_name(name)) else { return Err(invalid()) };
        if ordinals.contains_key(&sequence) || !(1..=2048).contains(&sequence) || seen.contains(&name) {
            return Err(invalid());
        }
        if ordered {
            let direction = text(&row, direction_column);
            if text(&row, type_column) != b"BTREE"
                || (direction != b"A" && direction != b"D")
                || first_direction.as_ref().is_some_and(|first| *first != direction)
            {
                return Err(invalid());
            }
            first_direction = Some(direction);
        }
        seen.insert(name.clone());
        ordinals.insert(sequence, name);
    }
    if ordinals.keys().any(|&sequence| sequence > ordinals.len() as i64) {
        return Err(invalid());
    }
    Ok(ordinals.into_values().collect())
}

/// `setNativeMySQLPrimaryOrdinals`: whether every key column is one of `columns`.
fn set_primary_ordinals(columns: &mut [Column], primary: &[String]) -> bool {
    let mut ordinals: HashMap<&str, i64> = primary.iter().enumerate().map(|(index, name)| (name.as_str(), index as i64 + 1)).collect();
    for column in columns.iter_mut() {
        column.primary_key = ordinals.remove(column.name.as_str()).unwrap_or(0);
    }
    ordinals.is_empty()
}

/// `mysqlSchemaWithoutAutoIncrement`: the definition without its `AUTO_INCREMENT=` table option, which is data state.
pub(crate) fn without_auto_increment(ddl: &str, ansi_quotes: bool, escape_strings: bool) -> Option<String> {
    const OPTION: &str = " AUTO_INCREMENT=";
    let bytes = ddl.as_bytes();
    let mut depth = 0i32;
    let mut closed_columns = false;
    let (mut start, mut end) = (0, 0);
    let mut index = 0;
    while index < bytes.len() {
        let char = bytes[index];
        if matches!(char, b'\'' | b'"' | b'`') {
            index = quoted_end(bytes, index, char, escape_strings && (char == b'\'' || char == b'"' && !ansi_quotes))?;
        } else if ddl[index..].starts_with("/*") {
            index += catalog::block_comment_end(&ddl[index..])?;
        } else if char == b'(' {
            depth += 1;
            index += 1;
        } else if char == b')' {
            depth -= 1;
            if depth < 0 {
                return None;
            }
            closed_columns = closed_columns || depth == 0;
            index += 1;
        } else if depth == 0 && closed_columns && char == b' ' && ddl[index..].starts_with(OPTION) {
            let digits = index + OPTION.len();
            let mut next = digits;
            while next < bytes.len() && bytes[next].is_ascii_digit() {
                next += 1;
            }
            if end != 0 || next == digits || next < bytes.len() && !matches!(bytes[next], b' ' | b'\r' | b'\n' | b'\t') {
                return None;
            }
            (start, end, index) = (index, next, next);
        } else {
            index += 1;
        }
    }
    if depth != 0 || !closed_columns {
        return None;
    }
    Some(format!("{}{}", &ddl[..start], &ddl[end..]))
}

/// `mysqlAppendClauses`: the clauses of an InnoDB table's definition and its table options, unless the definition
/// has anything a migration cannot reproduce exactly.
pub(crate) fn append_clauses(ddl: &str, name: &str, ansi_quotes: bool, escape: bool) -> Option<(Vec<String>, String)> {
    if ddl.contains('\0') {
        return None;
    }
    let header = ddl.strip_prefix("CREATE TABLE ")?;
    let (table, body) = ddl_identifier(header, ansi_quotes)?;
    if table != name || !body.starts_with('(') {
        return None;
    }
    let bytes = body.as_bytes();
    let (mut depth, mut start) = (1, 1);
    let mut clauses = Vec::new();
    let mut index = 1;
    while index < bytes.len() {
        let next = bytes[index];
        if matches!(next, b'\'' | b'"' | b'`') {
            index = quoted_end(bytes, index, next, escape && (next == b'\'' || next == b'"' && !ansi_quotes))? - 1;
        } else if body[index..].starts_with("/*") || body[index..].starts_with("--") || next == b'#' {
            // Comment syntax in SHOW CREATE can encode executable features.
            return None;
        } else if next == b'(' {
            depth += 1;
        } else if next == b',' && depth == 1 {
            clauses.push(body[start..index].trim().to_owned());
            start = index + 1;
            if clauses.len() > RECORD_LIMIT {
                return None;
            }
        } else if next == b')' {
            depth -= 1;
            if depth == 0 {
                clauses.push(body[start..index].trim().to_owned());
                let suffix = body[index + 1..].trim();
                if (suffix != "ENGINE=InnoDB" && !suffix.starts_with("ENGINE=InnoDB ")) || suffix.contains("PARTITION BY") || suffix.contains("/*") {
                    return None;
                }
                return Some((clauses, suffix.to_owned()));
            }
        }
        index += 1;
    }
    None
}

/// `mysqlMigrationStructure`: the fingerprint of what a migration keeps of a table besides its columns or indexes.
fn migration_structure(dialect: &str, suffix: &str, clauses: &[String], facets: &BTreeMap<String, String>) -> Result<String, SchemaError> {
    #[derive(Serialize)]
    struct Structure<'a> {
        #[serde(rename = "Dialect")]
        dialect: &'a str,
        #[serde(rename = "Options")]
        options: &'a str,
        #[serde(rename = "Clauses")]
        clauses: &'a [String],
        #[serde(rename = "Facets")]
        facets: &'a BTreeMap<String, String>,
    }
    go_hash(&Structure { dialect, options: suffix, clauses, facets })
}

/// `mysqlAppendProof`: what lets a migration append columns to the table, when its definition allows it.
fn append_proof(table: &Table, ddl: &str, settings: &DdlSettings<'_>) -> Result<Option<AppendProof>, SchemaError> {
    let Some((clauses, suffix)) = append_clauses(ddl, &table.object.name, settings.ansi_quotes, settings.escape) else { return Ok(None) };
    let mut columns = Vec::with_capacity(table.columns.len());
    let mut non_columns = Vec::new();
    for clause in &clauses {
        if let Some((name, body)) = ddl_identifier(clause, settings.ansi_quotes) {
            let index = columns.len();
            if !non_columns.is_empty() || index >= table.columns.len() || name != table.columns[index].name || body.is_empty() {
                return Ok(None);
            }
            let metadata = &table.columns[index];
            let mut entry = AppendColumn {
                name,
                declaration: go_hash(clause)?,
                add_type: String::new(),
                add_default: String::new(),
                add_default_constraint: String::new(),
            };
            if metadata.nullable && metadata.primary_key == 0 && metadata.default.as_deref().is_none_or(|default| default == "NULL") {
                entry.add_type = plain_nullable_append(body, settings.dialect, &metadata.data_type);
            } else if !metadata.nullable && metadata.primary_key == 0 && metadata.default.is_some() {
                (entry.add_type, entry.add_default) = append_signed_default(body, settings.dialect, metadata);
            }
            columns.push(entry);
            continue;
        }
        if !["PRIMARY KEY ", "UNIQUE KEY ", "KEY ", "FULLTEXT KEY ", "SPATIAL KEY ", "CONSTRAINT ", "CHECK ", "CHECK("]
            .iter()
            .any(|prefix| clause.starts_with(prefix))
        {
            return Ok(None);
        }
        non_columns.push(clause.clone());
    }
    if columns.is_empty() || columns.len() != table.columns.len() {
        return Ok(None);
    }
    let facets: BTreeMap<String, String> =
        table.facets.iter().filter(|(key, _)| *key != "object definition").map(|(key, hash)| (key.clone(), hash.clone())).collect();
    let structure = migration_structure(settings.dialect, &suffix, &non_columns, &facets)?;
    Ok(Some(AppendProof { structure, columns }))
}

/// `mysqlPlainNullableAppend`: how a nullable column without a default is added.
fn plain_nullable_append(declaration: &str, dialect: &str, catalog_type: &str) -> String {
    let Some(data_type) = declaration.strip_suffix(" DEFAULT NULL") else { return String::new() };
    // The nullable TIMESTAMP must be explicit: without NULL the first timestamp can get a default under legacy
    // session settings.
    if let Some(timestamp) = data_type.strip_suffix(" NULL") {
        return if timestamp == catalog_type && time_type(timestamp, "timestamp") { "mysql_timestamp".into() } else { String::new() };
    }
    if data_type == catalog_type {
        if decimal_type(data_type) {
            return "mysql_decimal".into();
        }
        if time_type(data_type, "datetime") {
            return "mysql_datetime".into();
        }
    }
    if data_type == "date" {
        return "mysql_date".into();
    }
    integer_type(data_type, dialect)
}

/// `mysqlAppendIntegerType`.
fn integer_type(data_type: &str, dialect: &str) -> String {
    let mut data_type = data_type;
    if dialect.to_lowercase().contains("mariadb") {
        // The implicit display widths of signed MariaDB integers.
        data_type = match data_type {
            "tinyint(4)" => "tinyint",
            "smallint(6)" => "smallint",
            "mediumint(9)" => "mediumint",
            "int(11)" => "int",
            "bigint(20)" => "bigint",
            other => other,
        };
    }
    match data_type {
        "tinyint" | "smallint" | "mediumint" | "bigint" => format!("mysql_{data_type}"),
        "int" => "mysql_integer".into(),
        _ => String::new(),
    }
}

/// `mysqlAppendSignedDefault`: the type and literal of a NOT NULL integer column with a constant default.
fn append_signed_default(declaration: &str, dialect: &str, metadata: &Column) -> (String, String) {
    let none = || (String::new(), String::new());
    let Some((data_type, literal)) = declaration.split_once(" NOT NULL DEFAULT ") else { return none() };
    let Some(default) = metadata.default.as_deref().filter(|_| data_type == metadata.data_type) else { return none() };
    let add_type = integer_type(data_type, dialect);
    // Oracle's SHOW CREATE quotes numeric constants and MariaDB writes them bare; both exact spellings are accepted,
    // without escapes or expressions.
    let literal = if literal.len() >= 2 && literal.starts_with('\'') && literal.ends_with('\'') { &literal[1..literal.len() - 1] } else { literal };
    if !crate::schema::signed_integer(literal, &add_type) || default != literal {
        return none();
    }
    let Ok(options) = serde_json::from_str::<Vec<Option<String>>>(&metadata.options) else { return none() };
    if options.len() != 3 || options[0].as_deref() != Some("") || options[2].is_some() {
        return none();
    }
    // MariaDB reports SQL NULL for a non-generated column's expression; Oracle reports an empty string.
    let mariadb = dialect.to_lowercase().contains("mariadb");
    if options[1].is_none() && !mariadb || options[1].as_deref().is_some_and(|expression| !expression.is_empty()) {
        return none();
    }
    (add_type, literal.to_owned())
}

/// `mysqlAppendDecimalType`.
fn decimal_type(data_type: &str) -> bool {
    let Some(contents) = type_arguments(data_type, "decimal(") else { return false };
    let Some((precision, scale)) = contents.split_once(',') else { return false };
    let Some(precision) = type_number(precision, 1, 65) else { return false };
    type_number(scale, 0, precision.min(30)).is_some()
}

/// `mysqlAppendTimeType`.
fn time_type(data_type: &str, name: &str) -> bool {
    data_type == name || type_arguments(data_type, &format!("{name}(")).is_some_and(|contents| type_number(contents, 1, 6).is_some())
}

fn type_arguments<'a>(data_type: &'a str, prefix: &str) -> Option<&'a str> {
    data_type.strip_prefix(prefix)?.strip_suffix(')')
}

/// `mysqlAppendTypeNumber`: a number in canonical spelling within the bounds.
pub(crate) fn type_number(text: &str, lower: i64, upper: i64) -> Option<i64> {
    let number: i64 = text.parse().ok()?;
    (number >= lower && number <= upper && number.to_string() == text).then_some(number)
}

/// `mysqlMigrationIndexProof`: the secondary indexes a migration can recreate, when the definition allows it.
fn index_proof_of(table: &Table, ddl: &str, settings: &DdlSettings<'_>) -> Result<Option<IndexesProof>, SchemaError> {
    let Some((clauses, suffix)) = append_clauses(ddl, &table.object.name, settings.ansi_quotes, settings.escape) else { return Ok(None) };
    let mut indexes = Vec::new();
    let mut definitions = BTreeMap::new();
    let mut used: HashSet<String> = HashSet::from(["primary".to_owned()]);
    let mut primary_declared = false;
    let mut non_indexes = Vec::new();
    let column_names: HashSet<&str> = table.columns.iter().map(|column| column.name.as_str()).collect();
    for clause in &clauses {
        if ddl_identifier(clause, settings.ansi_quotes).is_some() {
            continue;
        }
        let Some((name, body, kind)) = secondary_index_clause(clause, settings.ansi_quotes) else {
            if !known_non_secondary_clause(clause, settings.ansi_quotes) {
                return Ok(None);
            }
            primary_declared = primary_declared || clause.starts_with("PRIMARY KEY ");
            non_indexes.push(clause.clone());
            continue;
        };
        if !migration_index_name(&name) || used.contains(&name.to_lowercase()) {
            return Ok(None);
        }
        used.insert(name.to_lowercase());
        definitions.insert(name.clone(), hex(&Sha256::digest(clause.as_bytes())));
        if kind == "KEY "
            && let Some(columns) = simple_index_columns(body, settings.ansi_quotes, &column_names)
        {
            indexes.push(MigrationIndex { name, columns });
        }
    }
    let Some((facets, positions)) = index_facets(table, &definitions, primary_declared) else { return Ok(None) };
    indexes.retain(|index| positions.get(&index.name).map_or(0, HashSet::len) == index.columns.len());
    indexes.sort_by(|left, right| left.name.cmp(&right.name));
    let structure = migration_structure(settings.dialect, &suffix, &non_indexes, &facets)?;
    Ok(Some(IndexesProof { structure, indexes, definitions: Some(definitions) }))
}

/// `mysqlSecondaryIndexClause`: the name, the rest and the kind of a secondary index declaration.
fn secondary_index_clause(clause: &str, ansi_quotes: bool) -> Option<(String, &str, &'static str)> {
    for prefix in ["KEY ", "UNIQUE KEY ", "FULLTEXT KEY ", "SPATIAL KEY "] {
        if let Some(suffix) = clause.strip_prefix(prefix) {
            return ddl_identifier(suffix, ansi_quotes).filter(|(_, body)| !body.is_empty()).map(|(name, body)| (name, body, prefix));
        }
    }
    None
}

/// `mysqlKnownNonSecondaryClause`.
fn known_non_secondary_clause(clause: &str, ansi_quotes: bool) -> bool {
    if clause.starts_with("PRIMARY KEY ") || clause.starts_with("CHECK ") || clause.starts_with("CHECK(") {
        return true;
    }
    if let Some(rest) = clause.strip_prefix("CONSTRAINT ") {
        return ddl_identifier(rest, ansi_quotes)
            .is_some_and(|(_, body)| body.starts_with("FOREIGN KEY ") || body.starts_with("CHECK ") || body.starts_with("CHECK("));
    }
    false
}

/// `mysqlMigrationIndexName`: a printable ASCII name of at most 64 characters without outer spaces.
fn migration_index_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.trim() == name && name.chars().all(|char| (' '..='~').contains(&char))
}

/// `mysqlSimpleIndexColumns`: the columns of `(a, b)`, each a distinct column of the table.
fn simple_index_columns(body: &str, ansi_quotes: bool, columns: &HashSet<&str>) -> Option<Vec<String>> {
    let mut rest = body.strip_prefix('(')?;
    let mut parts: Vec<String> = Vec::new();
    loop {
        let (name, suffix) = ddl_identifier(rest.trim(), ansi_quotes)?;
        if !columns.contains(name.as_str()) || parts.contains(&name) {
            return None;
        }
        parts.push(name);
        if suffix == ")" {
            return Some(parts);
        }
        rest = suffix.strip_prefix(',')?;
    }
}

type Positions = HashMap<String, HashSet<i64>>;

/// `mysqlMigrationIndexFacets`: the facets other than secondary indexes, and the key positions of each index, when
/// `SHOW CREATE TABLE` and the index facets agree.
fn index_facets(table: &Table, definitions: &BTreeMap<String, String>, primary: bool) -> Option<(BTreeMap<String, String>, Positions)> {
    let mut non_secondary = BTreeMap::new();
    let mut positions: Positions = HashMap::new();
    for (facet, digest) in &table.facets {
        if facet == "object definition" {
            continue;
        }
        let Some(payload) = facet.strip_prefix("index ") else {
            non_secondary.insert(facet.clone(), digest.clone());
            continue;
        };
        let parts: Vec<serde_json::Value> = serde_json::from_str(payload).ok()?;
        let [name, position] = parts.as_slice() else { return None };
        let (name, position) = (name.as_str()?, position.as_i64()?);
        if !(1..=RECORD_LIMIT as i64).contains(&position) || name.is_empty() || digest.is_empty() {
            return None;
        }
        if !(name == "PRIMARY" && primary) && !definitions.contains_key(name) {
            return None;
        }
        if !positions.entry(name.to_owned()).or_default().insert(position) {
            return None;
        }
    }
    if primary && positions.get("PRIMARY").is_none_or(HashSet::is_empty) {
        return None;
    }
    if definitions.keys().any(|name| positions.get(name).is_none_or(HashSet::is_empty)) {
        return None;
    }
    if positions.values().any(|keys| keys.iter().any(|&position| position > keys.len() as i64)) {
        return None;
    }
    Some((non_secondary, positions))
}

/// `mysqlVerifyMigrationIndexKeys`: an index stays in a proof only when every key part is a plain ascending column
/// whose statistics match the fingerprinted facet.
async fn verify_index_keys(conn: &mut Conn, schema: &str, snapshot: &mut Snapshot, present: &HashSet<String>) -> Result<(), SchemaError> {
    let mut eligible: HashMap<(String, String), Vec<bool>> = HashMap::new();
    let mut records = 0;
    for table in &snapshot.tables {
        let Some(proof) = &table.migration_indexes else { continue };
        records += proof.definitions.as_ref().map_or(0, BTreeMap::len);
        for index in &proof.indexes {
            records += 1 + index.columns.len();
            eligible.insert((table.object.name.clone(), index.name.clone()), vec![false; index.columns.len()]);
        }
        if records > RECORD_LIMIT {
            drop_migration_indexes(snapshot);
            return Ok(());
        }
    }
    if eligible.is_empty() {
        return Ok(());
    }
    let mut conditions =
        " AND s.NON_UNIQUE=1 AND BINARY s.INDEX_TYPE='BTREE' AND BINARY s.COLLATION='A' AND s.SUB_PART IS NULL AND BINARY s.INDEX_COMMENT=''".to_owned();
    if present.contains("STATISTICS.IS_VISIBLE") {
        conditions += " AND BINARY s.IS_VISIBLE='YES'";
    }
    if present.contains("STATISTICS.EXPRESSION") {
        conditions += " AND s.EXPRESSION IS NULL";
    }
    if present.contains("STATISTICS.IGNORED") {
        conditions += " AND BINARY s.IGNORED='NO'";
    }
    let statement = format!(
        "SELECT s.TABLE_NAME,s.INDEX_NAME,s.SEQ_IN_INDEX,s.COLUMN_NAME,
		CONCAT('index ',JSON_ARRAY(s.INDEX_NAME,s.SEQ_IN_INDEX)),JSON_ARRAY({})
		FROM INFORMATION_SCHEMA.STATISTICS s WHERE s.TABLE_SCHEMA=DATABASE() AND BINARY s.TABLE_SCHEMA=BINARY ?{conditions} LIMIT 25001",
        index_fields(present)
    );
    let (found, more) = catalog::rows(conn, &statement, &[schema], RECORD_LIMIT).await?;
    if more {
        drop_migration_indexes(snapshot);
        return Ok(());
    }
    for row in &found {
        let (table_name, name) = (text(&row[0])?, text(&row[1])?);
        let position = catalog::integer(&row[2])?;
        let (facet, description) = (text(&row[4])?, text(&row[5])?);
        let Some(table) = snapshot.tables.iter().find(|table| table.object.name == table_name) else { continue };
        let Some(index) = table.migration_indexes.as_ref().and_then(|proof| proof.indexes.iter().find(|index| index.name == name)) else { continue };
        let Some(matched) = eligible.get_mut(&(table_name.clone(), name.clone())) else { continue };
        if position < 1 || position as usize > matched.len() || row[3].as_deref() != Some(index.columns[position as usize - 1].as_str()) {
            continue;
        }
        matched[position as usize - 1] = table.facets.get(&facet).is_some_and(|digest| *digest == hex(&Sha256::digest(description.as_bytes())));
    }
    for table in &mut snapshot.tables {
        let name = table.object.name.clone();
        if let Some(proof) = &mut table.migration_indexes {
            proof.indexes.retain(|index| eligible.get(&(name.clone(), index.name.clone())).is_none_or(|matched| !matched.contains(&false)));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_increment_counters_are_removed() {
        let ddl = "CREATE TABLE `t` (\n  `id` int NOT NULL AUTO_INCREMENT,\n  PRIMARY KEY (`id`)\n) ENGINE=InnoDB AUTO_INCREMENT=42 DEFAULT CHARSET=utf8mb4";
        assert_eq!(
            without_auto_increment(ddl, false, true).as_deref(),
            Some("CREATE TABLE `t` (\n  `id` int NOT NULL AUTO_INCREMENT,\n  PRIMARY KEY (`id`)\n) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4")
        );
        assert_eq!(without_auto_increment("CREATE TABLE `t` (`a` int) AUTO_INCREMENT=1 AUTO_INCREMENT=2", false, true), None);
        assert_eq!(without_auto_increment("CREATE TABLE `t` (`a` int", false, true), None);
    }

    #[test]
    fn append_types_follow_the_go_driver() {
        assert_eq!(plain_nullable_append("int DEFAULT NULL", "8.4.0", "int"), "mysql_integer");
        assert_eq!(plain_nullable_append("int(11) DEFAULT NULL", "11.8.2-MariaDB", "int(11)"), "mysql_integer");
        assert_eq!(plain_nullable_append("decimal(10,2) DEFAULT NULL", "8.4.0", "decimal(10,2)"), "mysql_decimal");
        assert_eq!(plain_nullable_append("timestamp NULL DEFAULT NULL", "8.4.0", "timestamp"), "mysql_timestamp");
        assert_eq!(plain_nullable_append("datetime(7) DEFAULT NULL", "8.4.0", "datetime(7)"), "");
        assert_eq!(plain_nullable_append("date DEFAULT NULL", "8.4.0", "date"), "mysql_date");
        assert!(decimal_type("decimal(65,30)") && !decimal_type("decimal(5,6)") && !decimal_type("decimal(05,1)"));
        let column = |default: &str, options: &str| Column {
            name: "c".into(),
            data_type: "int".into(),
            nullable: false,
            default: Some(default.into()),
            primary_key: 0,
            options: options.into(),
        };
        assert_eq!(append_signed_default("int NOT NULL DEFAULT '-5'", "8.4.0", &column("-5", r#"["", "", null]"#)), ("mysql_integer".into(), "-5".into()));
        assert_eq!(append_signed_default("int NOT NULL DEFAULT '5'", "8.4.0", &column("5", r#"["", null, null]"#)), (String::new(), String::new()));
    }

    #[test]
    fn index_clauses_are_read_as_in_go() {
        let columns: HashSet<&str> = HashSet::from(["a", "b"]);
        assert_eq!(simple_index_columns("(`a`,`b`)", false, &columns), Some(vec!["a".into(), "b".into()]));
        assert_eq!(simple_index_columns("(`a`(10))", false, &columns), None);
        assert_eq!(simple_index_columns("(`a`,`a`)", false, &columns), None);
        assert_eq!(secondary_index_clause("KEY `k` (`a`)", false), Some(("k".into(), "(`a`)", "KEY ")));
        assert!(known_non_secondary_clause("CONSTRAINT `f` FOREIGN KEY (`a`) REFERENCES `t` (`b`)", false));
        assert!(!migration_index_name(" k") && migration_index_name("k_1"));
    }
}
