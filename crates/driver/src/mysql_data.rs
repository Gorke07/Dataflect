//! `native-data-snapshot` for MySQL and MariaDB (`mysqlNativeDataInventory`, `nativeDataSelect` and
//! `nativeDataLayout` for MySQL): every row of an InnoDB table with a primary key, read through the prepared
//! binary protocol so FLOAT and unsigned values stay exact, with the session in UTC.

use std::collections::HashSet;

use crate::browse::Object;
use crate::data::{self, BUDGET, CatalogColumn, DataColumn, DataIssue, DataRow, MAX_CELL_BYTES, MAX_COLUMNS, MAX_ROWS, Snapshot};
use crate::mysql::{Conn, ConnFailure, Error, Value, quote};
use crate::mysql_catalog::{self as catalog};
use crate::source::Source;

impl From<Error> for DataIssue {
    /// A failure after the budget ran out reports `cancelled`, as the Go driver checks its context first.
    fn from(error: Error) -> Self {
        if error == Error::Timeout { Self::Cancelled } else { Self::Failed }
    }
}

impl ConnFailure for DataIssue {
    /// The Go driver opens the connection with the transaction and reports a failure there as unavailable.
    fn connect_failed_mysql(error: Error) -> Self {
        if error == Error::Timeout { Self::Cancelled } else { Self::TargetUnavailable }
    }
}

fn unavailable<E>(_: E) -> DataIssue {
    DataIssue::TargetUnavailable
}

/// The current database (`mysqlCurrentSchema`).
pub(crate) const CURRENT_SCHEMA: &str = "TABLE_SCHEMA=DATABASE() AND CASE @@lower_case_table_names
	WHEN 0 THEN CAST(TABLE_SCHEMA AS BINARY)=CAST(DATABASE() AS BINARY)
	ELSE CAST(LOWER(CONVERT(TABLE_SCHEMA USING utf8mb4)) AS BINARY)=CAST(LOWER(CONVERT(DATABASE() USING utf8mb4)) AS BINARY) END";

/// The base type name `jsonlSQLType` gives a MySQL column type: `int unsigned` and `int(10)` are `INT`.
fn base_type(data_type: &str) -> String {
    let name = data_type.to_uppercase();
    let name = name.split('(').next().unwrap_or_default();
    name.split(' ').next().unwrap_or_default().trim().to_owned()
}

/// `mysqlNativeDataInventory`: the table's columns and primary key, after checking it is a visible InnoDB table
/// whose columns the catalog shows in full.
/// With `ordered`, the primary key must also be a BTREE index in one direction, as a key-order scan needs.
pub(crate) async fn inventory(conn: &mut Conn, object: &Object, ordered: bool) -> Result<(Vec<CatalogColumn>, Vec<String>), DataIssue> {
    catalog::require_visible(conn, object).await.map_err(unavailable)?;
    // `inspectExportProjection`: the projection takes the table's read lock, then the identity is checked again.
    let rows = conn.query(&format!("SELECT * FROM {} LIMIT 0", catalog::qualified(object))).await.map_err(unavailable)?;
    rows.close().await.map_err(unavailable)?;
    catalog::require_visible(conn, object).await.map_err(unavailable)?;
    let arguments = [object.schema.as_str(), object.name.as_str(), object.schema.as_str(), object.name.as_str()];
    let storage = catalog::row(
        conn,
        &format!(
            "SELECT ENGINE FROM INFORMATION_SCHEMA.TABLES WHERE {CURRENT_SCHEMA}
		AND TABLE_SCHEMA=? AND TABLE_NAME=? AND BINARY TABLE_SCHEMA=BINARY ? AND BINARY TABLE_NAME=BINARY ? AND TABLE_TYPE='BASE TABLE'"
        ),
        &arguments,
    )
    .await
    .map_err(unavailable)?;
    if !storage[0].as_deref().is_some_and(|engine| engine.eq_ignore_ascii_case("InnoDB")) {
        return Err(DataIssue::TargetUnavailable);
    }
    conn.exec("SET SESSION time_zone='+00:00', character_set_results=utf8mb4").await.map_err(unavailable)?;
    let (found, _) = catalog::rows(
        conn,
        "SELECT COLUMN_NAME,LEFT(COLUMN_TYPE,4097),'',IS_NULLABLE FROM INFORMATION_SCHEMA.COLUMNS
			WHERE TABLE_SCHEMA=? AND TABLE_NAME=? AND BINARY TABLE_SCHEMA=BINARY ? AND BINARY TABLE_NAME=BINARY ?
			ORDER BY ORDINAL_POSITION LIMIT 129",
        &arguments,
        usize::MAX,
    )
    .await
    .map_err(unavailable)?;
    let mut columns = Vec::with_capacity(found.len());
    for row in &found {
        let field = |index: usize| row[index].clone().ok_or(DataIssue::TargetUnavailable);
        let data_type = field(1)?;
        columns.push(CatalogColumn { name: field(0)?, comparison_type: base_type(&data_type), data_type, nullable: field(3)? });
    }
    if columns.len() > MAX_COLUMNS {
        return Err(DataIssue::Limit);
    }
    verify_columns(conn, object, &columns).await.map_err(unavailable)?;
    let key = crate::mysql_schema::primary_key(conn, object, ordered).await.map_err(|_| DataIssue::UnsupportedKey)?;
    Ok((columns, key))
}

/// `verifyMySQLCompareColumns`: without a SELECT grant on the table, the catalog's columns must be the table's.
async fn verify_columns(conn: &mut Conn, object: &Object, columns: &[CatalogColumn]) -> Result<(), crate::schema::SchemaError> {
    let (database, tables) = catalog::select_grants(conn, &[&object.name]).await?;
    if database || tables.contains(&object.name) {
        return Ok(());
    }
    let names = catalog::compare_column_names(conn, object).await?;
    if names.len() != columns.len() || names.iter().zip(columns).any(|(name, column)| *name != column.name) {
        return Err(crate::schema::SchemaError::new("The MySQL connection does not expose all columns of the selected object."));
    }
    Ok(())
}

/// `nativeDataSelect` for MySQL: every column, with long values replaced by NULL and flagged.
pub(crate) fn select(object: &Object, columns: &[DataColumn]) -> String {
    let mut projection = Vec::with_capacity(columns.len() + 1);
    let mut guards = Vec::new();
    for column in columns {
        let name = quote(&column.name);
        let mut expression = name.clone();
        if column.kind == "uuid" {
            expression = format!("CAST({name} AS CHAR)");
        }
        if matches!(column.kind, "text" | "binary" | "json") {
            let length_of = if column.kind == "binary" { expression.clone() } else { format!("CONVERT({expression} USING utf8mb4)") };
            let guard = format!("OCTET_LENGTH({length_of})>{MAX_CELL_BYTES}");
            guards.push(format!("COALESCE({guard},FALSE)"));
            expression = format!("CASE WHEN {guard} THEN NULL ELSE {expression} END");
        }
        projection.push(format!("{expression} AS {name}"));
    }
    projection.push(if guards.is_empty() { "FALSE".into() } else { guards.join(" OR ") });
    format!("SELECT {} FROM {}", projection.join(","), catalog::qualified(object))
}

/// A row as [`walk`] hands it over: its identity (the key digests joined), the row and the server's values.
pub(crate) type Visit<'a> = dyn FnMut(&str, DataRow, &[Value]) -> Result<(), DataIssue> + 'a;

/// `walkNativeDataFingerprints` for MySQL: prepare `statement` (`withNativeDataRows`) and fingerprint each row,
/// within the row and value limits, with a complete and unique key.
pub(crate) async fn walk(
    conn: &mut Conn,
    statement: &str,
    arguments: &[crate::parameters::Typed],
    columns: &[DataColumn],
    primary: &[usize],
    visit: &mut Visit<'_>,
) -> Result<(), DataIssue> {
    let mut prepared = conn.prepare(statement).await.map_err(unavailable)?;
    let result = walk_prepared(conn, &mut prepared, arguments, columns, primary, visit).await;
    // database/sql closes the statement with the rows and ignores the result.
    let _ = conn.close_statement(prepared).await;
    result
}

async fn walk_prepared(
    conn: &mut Conn,
    prepared: &mut crate::mysql::Statement,
    arguments: &[crate::parameters::Typed],
    columns: &[DataColumn],
    primary: &[usize],
    visit: &mut Visit<'_>,
) -> Result<(), DataIssue> {
    let mut rows = conn.execute(prepared, arguments).await.map_err(unavailable)?;
    if rows.columns.len() != columns.len() + 1 || rows.columns.iter().zip(columns).any(|(header, column)| header.name != column.name) {
        let _ = rows.close().await;
        return Err(DataIssue::TargetUnavailable);
    }
    let mut order: Vec<usize> = (0..columns.len()).collect();
    order.sort_by(|&a, &b| columns[a].name.cmp(&columns[b].name));
    let (mut count, mut raw_bytes) = (0, 0);
    let mut seen_keys = HashSet::new();
    let outcome = async {
        while let Some(values) = rows.next().await? {
            if count == MAX_ROWS {
                return Ok(Err(DataIssue::Limit));
            }
            count += 1;
            match values[columns.len()] {
                Value::Int(0) => {}
                Value::Int(1) => return Ok(Err(DataIssue::Limit)),
                _ => return Ok(Err(DataIssue::Failed)),
            }
            let mut cells = Vec::with_capacity(columns.len());
            for (index, column) in columns.iter().enumerate() {
                if values[index] == Value::Null && column.primary_key != 0 {
                    return Ok(Err(DataIssue::UnsupportedKey));
                }
                let (cell, size) = match data::fingerprint_value(column.kind, &values[index]) {
                    Ok(fingerprint) => fingerprint,
                    Err(issue) => return Ok(Err(issue)),
                };
                raw_bytes += size;
                if raw_bytes > data::RAW_LIMIT {
                    return Ok(Err(DataIssue::Limit));
                }
                cells.push(cell);
            }
            let key: Vec<String> = primary.iter().map(|&position| cells[position].digest.clone()).collect();
            let revision = data::row_revision(columns, &cells, &order);
            let identity = key.concat();
            if !seen_keys.insert(identity.clone()) {
                return Ok(Err(DataIssue::UnsupportedKey));
            }
            if let Err(issue) = visit(&identity, DataRow { revision, key, cells }, &values) {
                return Ok(Err(issue));
            }
        }
        Ok::<_, Error>(Ok(()))
    }
    .await;
    match outcome {
        Ok(Ok(())) => {
            rows.close().await?;
            Ok(())
        }
        // The rows are closed as database/sql does when the reader returns early; a failure there is ignored.
        Ok(Err(issue)) => {
            let _ = rows.close().await;
            Err(issue)
        }
        Err(error) => Err(DataIssue::from(error)),
    }
}

/// `collectNativeDataRows`: the rows, within the row, value and reply limits.
async fn collect_rows(conn: &mut Conn, object: &Object, columns: &[DataColumn], primary: &[usize]) -> Result<Vec<DataRow>, DataIssue> {
    let head = Snapshot { layout_revision: "0".repeat(64), columns: columns.to_vec(), rows: Vec::new(), deletion_supported: false };
    let mut wire_bytes = crate::json::go_encoded_len(&data::DataReply { native_data_snapshot: &head }) + 1;
    let mut rows = Vec::new();
    let statement = format!("{} LIMIT {}", select(object, columns), MAX_ROWS + 1);
    walk(conn, &statement, &[], columns, primary, &mut |_, row, _| {
        wire_bytes += crate::json::go_encoded_len(&row) + usize::from(!rows.is_empty());
        if wire_bytes > data::OUTPUT_LIMIT {
            return Err(DataIssue::Limit);
        }
        rows.push(row);
        Ok(())
    })
    .await?;
    Ok(rows)
}

/// `nativeDataLayout` for MySQL: a digest of the connection, the table's identity, its creation time and definition
/// without the `AUTO_INCREMENT` counter, and the columns. An unreadable shape is `target_unavailable` and an oversized
/// one `limit`.
pub(crate) async fn layout(conn: &mut Conn, source: &Source, object: &Object, columns: &[DataColumn]) -> Result<String, DataIssue> {
    let arguments = [object.schema.as_str(), object.name.as_str(), object.schema.as_str(), object.name.as_str()];
    let created = catalog::row(
        conn,
        "SELECT CAST(CREATE_TIME AS CHAR) FROM INFORMATION_SCHEMA.TABLES
			WHERE TABLE_SCHEMA=? AND TABLE_NAME=? AND BINARY TABLE_SCHEMA=BINARY ? AND BINARY TABLE_NAME=BINARY ?",
        &arguments,
    )
    .await
    .map_err(unavailable)?;
    let physical = created[0].clone();
    let (ansi_quotes, escape) = catalog::ddl_mode(conn).await.map_err(unavailable)?;
    let ddl = catalog::create_table(conn, object).await.map_err(unavailable)?;
    if ddl.len() > catalog::DDL_BYTE_LIMIT {
        return Err(DataIssue::Limit);
    }
    let definition = crate::mysql_schema::without_auto_increment(&ddl, ansi_quotes, escape).ok_or(DataIssue::TargetUnavailable)?;
    data::layout_digest(source, object, physical, &definition, columns)
}

/// `mysqlDeleteTopologyLockSupported`: Oracle MySQL fences incoming foreign keys under the target's write lock;
/// MariaDB can add one with `foreign_key_checks=0` meanwhile.
pub(crate) async fn delete_topology_lock_supported(conn: &mut Conn) -> bool {
    let Ok(row) = catalog::row(conn, "SELECT VERSION(),@@version_comment", &[]).await else { return false };
    let (Some(version), Some(comment)) = (row[0].as_deref(), row[1].as_deref()) else { return false };
    crate::mysql::server_flavor(version, comment) == Some("mysql")
}

/// `proveClassifiedMySQLDelete`: Oracle MySQL, which fences inbound foreign-key definitions under the write lock,
/// and no foreign key in any database referencing the table.
pub(crate) async fn classified_delete_proven(conn: &mut Conn, object: &Object) -> bool {
    delete_topology_lock_supported(conn).await && matches!(has_inbound_foreign_key(conn, object).await, Ok(false))
}

/// Whether a dictionary name is plain ASCII the InnoDB dictionary spells as-is (`portableMySQLDictionaryIdentifier`).
fn portable_identifier(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// `mysqlDeleteHasInboundForeignKey`: whether any foreign key in any database references the table, from the global
/// InnoDB dictionary, since the user's catalog can hide children in other databases.
pub(crate) async fn has_inbound_foreign_key(conn: &mut Conn, object: &Object) -> Result<bool, crate::schema::SchemaError> {
    use crate::schema::SchemaError;
    if !portable_identifier(&object.schema) || !portable_identifier(&object.name) {
        return Err(SchemaError::new("The InnoDB dictionary cannot verify this table name."));
    }
    let name = format!("{}/{}", object.schema, object.name);
    let comparison = "CASE
			WHEN @@lower_case_table_names=0 THEN BINARY %s=BINARY ?
			WHEN @@lower_case_table_names IN (1,2) THEN BINARY LOWER(CONVERT(%s USING utf8mb4))=BINARY LOWER(CONVERT(? USING utf8mb4))
			ELSE FALSE END";
    let mut read = async |tables: &str, foreign_keys: &str| -> Result<bool, Error> {
        let statement = format!(
            "SELECT EXISTS (SELECT 1 FROM INFORMATION_SCHEMA.{tables} WHERE {}), EXISTS (SELECT 1 FROM INFORMATION_SCHEMA.{foreign_keys} WHERE {})",
            comparison.replace("%s", "NAME"),
            comparison.replace("%s", "REF_NAME")
        );
        let (found, _) = crate::mysql::catalog_rows(conn, &statement, &[&name, &name, &name, &name], 1).await?;
        let row = found.first().ok_or(Error::Failed)?;
        if row[0].as_deref() != Some("1") {
            return Err(Error::Failed);
        }
        Ok(row[1].as_deref() == Some("1"))
    };
    match read("INNODB_TABLES", "INNODB_FOREIGN").await {
        // MariaDB keeps the INNODB_SYS_* names. A permission error never falls back to less complete metadata.
        Err(Error::Server { number: 1109, .. }) => read("INNODB_SYS_TABLES", "INNODB_SYS_FOREIGN").await.map_err(SchemaError::from),
        other => other.map_err(SchemaError::from),
    }
}

/// `native-data-snapshot` for a MySQL table.
pub async fn data_snapshot(source: &Source, object: &Object) -> Result<Snapshot, DataIssue> {
    let deadline = std::time::Instant::now() + BUDGET;
    crate::mysql::run_conn(source, BUDGET, deadline, false, async |conn: &mut Conn| {
        catalog::begin_read_only(conn).await.map_err(|error| if error == Error::Timeout { DataIssue::Cancelled } else { DataIssue::TargetUnavailable })?;
        let (catalog_columns, key) = inventory(conn, object, false).await?;
        let (columns, primary) = data::data_columns(&catalog_columns, &key, true)?;
        let rows = collect_rows(conn, object, &columns, &primary).await?;
        let mut snapshot = Snapshot { layout_revision: String::new(), columns, rows, deletion_supported: false };
        snapshot.layout_revision = layout(conn, source, object, &snapshot.columns).await.unwrap_or_default();
        // Deletions are offered only once the current metadata supports them; the write repeats this under its locks.
        if !snapshot.layout_revision.is_empty() && delete_topology_lock_supported(conn).await {
            snapshot.deletion_supported = matches!(has_inbound_foreign_key(conn, object).await, Ok(false));
        }
        if snapshot.layout_revision.is_empty() {
            for row in &mut snapshot.rows {
                row.revision.clear();
            }
        }
        conn.exec("ROLLBACK").await?;
        Ok(snapshot)
    })
    .await
}
