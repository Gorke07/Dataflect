//! The structure of one relation (`readRelationStructure` in `relation_structure.go`): its columns, constraints,
//! index parts and view definition, each section within a row and byte budget.

use serde::Serialize;

use crate::browse::Object;
use crate::catalog_sql as sql;
use crate::postgres::{self, DEFAULT_OPERATION_TIMEOUT};
use crate::schema::{SchemaError, boolean, execute, integer, require_visible_in, rows, text};
use crate::source::Source;

pub(crate) const ROW_LIMIT: usize = 200;
pub(crate) const SECTION_BYTES: usize = 256 * 1024;
pub(crate) const TEXT_BYTES: usize = 4096;
pub(crate) const VIEW_BYTES: usize = 16 * 1024;
const INVALID_METADATA: &str = "The database returned invalid relation structure metadata.";

/// `relationStructure`.
#[derive(Debug, Serialize)]
pub struct Structure {
    pub(crate) relation: Object,
    pub(crate) columns: Vec<StructureColumn>,
    pub(crate) constraints: Vec<Constraint>,
    pub(crate) indexes: Vec<IndexPart>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) definition: Option<Text>,
    pub(crate) columns_truncated: bool,
    pub(crate) constraints_truncated: bool,
    pub(crate) indexes_truncated: bool,
    /// TimescaleDB details of a hypertable or continuous aggregate; never sent for other relations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) timescale: Option<crate::timescale::Timescale>,
    /// ClickHouse's engine, keys and codecs; never sent for other engines.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) clickhouse: Option<crate::clickhouse::Details>,
    /// A Redis key's type, encoding, expiry, memory and length; never sent for other engines.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) redis: Option<crate::redis::Details>,
    /// A MongoDB collection's sampled fields, options and estimated count; never sent for other engines.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) mongodb: Option<crate::mongo::Details>,
}

/// `structureText`.
#[derive(Debug, Serialize)]
pub(crate) struct Text {
    pub(crate) text: String,
    pub(crate) truncated: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct StructureColumn {
    pub(crate) name: String,
    pub(crate) data_type: String,
    pub(crate) nullable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) default: Option<Text>,
    pub(crate) primary_key: i64,
    pub(crate) identity: bool,
    pub(crate) generated: bool,
    /// A column `SELECT *` leaves out: a CockroachDB hidden column, such as the `rowid` key of a table created without
    /// a primary key, or a ClickHouse MATERIALIZED, ALIAS or EPHEMERAL column. Never sent for PostgreSQL, which has
    /// none.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) hidden: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct Constraint {
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) definition: Text,
}

#[derive(Debug, Serialize)]
pub(crate) struct IndexPart {
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) method: String,
    pub(crate) position: i64,
    pub(crate) key_part: Text,
    pub(crate) details: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) predicate: Option<Text>,
}

/// `clipStructureText`: at most `limit` bytes, cut at a character boundary. The client encoding is UTF-8, so the text
/// is always valid.
pub(crate) fn clip(text: String, limit: usize) -> Text {
    if text.len() <= limit {
        return Text { text, truncated: false };
    }
    let mut end = limit;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    Text { text: text[..end].to_owned(), truncated: true }
}

/// `checkStructureIdentifiers`.
fn check_identifiers(names: &[&str]) -> Result<(), SchemaError> {
    if names.iter().any(|name| name.is_empty()) { Err(SchemaError::new(INVALID_METADATA)) } else { Ok(()) }
}

/// `structureRows`: up to 200 entries within 256 KiB of JSON, each entry counted with a separator.
async fn section<T: Serialize>(
    client: &tokio_postgres::Client,
    statement: &str,
    object: &Object,
    scan: impl Fn(&[Option<String>]) -> Result<T, SchemaError>,
) -> Result<(Vec<T>, bool), SchemaError> {
    let (found, more) = rows(client, statement, &[&object.schema, &object.name], ROW_LIMIT).await?;
    bounded(&found, more, scan)
}

/// The entries of a section's rows within its byte budget, and whether any were left out.
fn bounded<T: Serialize>(
    found: &[Vec<Option<String>>],
    more: bool,
    scan: impl Fn(&[Option<String>]) -> Result<T, SchemaError>,
) -> Result<(Vec<T>, bool), SchemaError> {
    let mut remaining = SECTION_BYTES as isize;
    let mut result = Vec::with_capacity(found.len());
    for row in found {
        let entry = scan(row)?;
        remaining -= crate::json::go_encoded_len(&entry) as isize + 1;
        if remaining < 0 {
            return Ok((result, true));
        }
        result.push(entry);
    }
    Ok((result, more))
}

/// `relation-structure`.
///
/// CockroachDB reads the same sections with its own SQL (`cockroach.rs`): its catalog has no
/// `pg_index_column_has_property`, does not parse `pg_catalog."C"`, and marks hidden columns.
pub async fn relation_structure(source: &Source, object: &Object) -> Result<Structure, SchemaError> {
    let cockroach = source.is_cockroach();
    postgres::with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| {
        let client = &session.client;
        // CockroachDB runs every transaction serializable unless its cluster enables REPEATABLE READ.
        execute(client, if cockroach { "begin read only" } else { "begin isolation level repeatable read read only" }).await?;
        execute(client, "SET LOCAL search_path TO pg_catalog").await?;
        require_visible_in(client, object, cockroach).await?;
        let statement = if cockroach { crate::cockroach::STRUCTURE_COLUMNS } else { sql::STRUCTURE_COLUMNS };
        let (columns, columns_truncated) = section(client, statement, object, |row| {
            let column = StructureColumn {
                name: text(&row[0])?,
                data_type: text(&row[1])?,
                nullable: boolean(&row[2])?,
                default: row[3].clone().map(|expression| clip(expression, TEXT_BYTES)),
                primary_key: integer(&row[4])?,
                identity: boolean(&row[5])?,
                generated: boolean(&row[6])?,
                hidden: if cockroach { boolean(row.get(7).ok_or_else(|| SchemaError::new(INVALID_METADATA))?)? } else { false },
            };
            check_identifiers(&[&column.name, &column.data_type])?;
            Ok(column)
        })
        .await?;
        let mut structure = Structure {
            relation: object.clone(),
            columns,
            constraints: Vec::new(),
            indexes: Vec::new(),
            definition: None,
            columns_truncated,
            constraints_truncated: false,
            indexes_truncated: false,
            timescale: None,
            clickhouse: None,
            redis: None,
            mongodb: None,
        };
        if object.kind == "table" || object.kind == "foreign table" {
            let statement = format!("{} LIMIT {}", if cockroach { crate::cockroach::CONSTRAINTS } else { sql::CONSTRAINTS }, ROW_LIMIT + 1);
            (structure.constraints, structure.constraints_truncated) = section(client, &statement, object, |row| {
                let constraint = Constraint { name: text(&row[0])?, kind: text(&row[1])?, definition: clip(text(&row[2])?, TEXT_BYTES) };
                check_identifiers(&[&constraint.name])?;
                Ok(constraint)
            })
            .await?;
        }
        if object.kind == "table" || object.kind == "materialized view" {
            let statement = if cockroach { crate::cockroach::STRUCTURE_INDEXES } else { sql::STRUCTURE_INDEXES };
            (structure.indexes, structure.indexes_truncated) = section(client, statement, object, |row| {
                let index = IndexPart {
                    name: text(&row[0])?,
                    kind: text(&row[1])?,
                    method: text(&row[2])?,
                    position: integer(&row[3])?,
                    key_part: clip(text(&row[4])?, TEXT_BYTES),
                    details: text(&row[5])?,
                    predicate: row[6].clone().map(|predicate| clip(predicate, TEXT_BYTES)),
                };
                check_identifiers(&[&index.name, &index.method])?;
                Ok(index)
            })
            .await?;
        }
        if object.kind == "view" || object.kind == "materialized view" {
            let (found, _) = rows(
                client,
                "SELECT pg_catalog.left(pg_catalog.pg_get_viewdef(c.oid,true),16385)
			FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid=c.relnamespace
			WHERE n.nspname=$1 AND c.relname=$2 AND c.relkind IN ('v','m')",
                &[&object.schema, &object.name],
                1,
            )
            .await?;
            let Some(row) = found.first() else { return Err(SchemaError::new("sql: no rows in result set")) };
            let body = text(&row[0])?;
            if body.is_empty() {
                return Err(SchemaError::new("PostgreSQL did not return the view definition."));
            }
            structure.definition = Some(clip(body, VIEW_BYTES));
        }
        // CockroachDB has no TimescaleDB to ask about.
        if !cockroach {
            structure.timescale = crate::timescale::details(client, object).await?;
        }
        // The Go driver rolls back in a deferred call and ignores its result.
        let _ = client.batch_execute("rollback").await;
        Ok(structure)
    })
    .await
}

/// The columns of a MySQL relation with its primary-key positions (`mysqlStructureColumns`).
const MYSQL_COLUMN_SCOPE: &str = "c.TABLE_SCHEMA=DATABASE()
  AND CAST(c.TABLE_SCHEMA AS BINARY)=CAST(? AS BINARY) AND CAST(c.TABLE_NAME AS BINARY)=CAST(? AS BINARY)";

fn mysql_columns_sql() -> String {
    format!(
        "SELECT c.COLUMN_NAME, LEFT(c.COLUMN_TYPE,4097), c.IS_NULLABLE='YES',
    LEFT(COALESCE(NULLIF(c.GENERATION_EXPRESSION,''),c.COLUMN_DEFAULT),4097),
    COALESCE(k.SEQ_IN_INDEX,0), COALESCE(LOCATE('auto_increment',c.EXTRA)>0,FALSE),
    COALESCE(c.GENERATION_EXPRESSION<>'',FALSE)
  FROM INFORMATION_SCHEMA.COLUMNS AS c
  LEFT JOIN INFORMATION_SCHEMA.STATISTICS AS k ON k.TABLE_SCHEMA=c.TABLE_SCHEMA AND k.TABLE_NAME=c.TABLE_NAME
    AND CAST(k.TABLE_SCHEMA AS BINARY)=CAST(c.TABLE_SCHEMA AS BINARY) AND CAST(k.TABLE_NAME AS BINARY)=CAST(c.TABLE_NAME AS BINARY)
    AND CAST(k.COLUMN_NAME AS BINARY)=CAST(c.COLUMN_NAME AS BINARY) AND k.INDEX_NAME='PRIMARY'
  WHERE {MYSQL_COLUMN_SCOPE} ORDER BY c.ORDINAL_POSITION LIMIT {}",
        ROW_LIMIT + 1
    )
}

/// `mysqlIndexPartsWithFallback`: the index parts of a MySQL table, with `unavailable` for a key part the catalog
/// does not name.
pub(crate) fn mysql_index_parts(fields: &std::collections::HashSet<String>, unavailable: &str) -> String {
    let mut key_part = format!("COALESCE(s.COLUMN_NAME,{unavailable})");
    let mut details = vec![
        "CASE s.COLLATION WHEN 'A' THEN 'Ascending' WHEN 'D' THEN 'Descending' END".to_owned(),
        "CASE WHEN s.SUB_PART IS NOT NULL THEN CONCAT('Prefix length ',s.SUB_PART) END".to_owned(),
    ];
    if fields.contains("STATISTICS.EXPRESSION") {
        key_part = format!("COALESCE(s.COLUMN_NAME,s.EXPRESSION,{unavailable})");
        details.push("CASE WHEN s.EXPRESSION IS NOT NULL THEN 'Expression' END".into());
    }
    if fields.contains("STATISTICS.IS_VISIBLE") {
        details.push("CASE WHEN s.IS_VISIBLE = 'NO' THEN 'Invisible' END".into());
    }
    if fields.contains("STATISTICS.IGNORED") {
        details.push("CASE WHEN s.IGNORED = 'YES' THEN 'Ignored' END".into());
    }
    format!(
        "SELECT s.INDEX_NAME AS `Index`, CASE WHEN s.INDEX_NAME='PRIMARY' THEN 'Primary' WHEN s.NON_UNIQUE=0 THEN 'Unique' ELSE 'Index' END AS `Type`, \
         s.INDEX_TYPE AS `Method`, s.SEQ_IN_INDEX AS `Position`, {key_part} AS `Key part`, CONCAT_WS(', ',{}) AS `Details` \
         FROM INFORMATION_SCHEMA.STATISTICS AS s WHERE s.TABLE_SCHEMA = DATABASE() AND CAST(s.TABLE_SCHEMA AS BINARY) = CAST(? AS BINARY) \
         AND CAST(s.TABLE_NAME AS BINARY) = CAST(? AS BINARY) ORDER BY (s.INDEX_NAME='PRIMARY') DESC, CAST(s.INDEX_NAME AS BINARY), s.SEQ_IN_INDEX",
        details.join(",")
    )
}

/// `readMySQLRelationStructure`.
pub async fn relation_structure_mysql(source: &Source, object: &Object) -> Result<Structure, SchemaError> {
    use crate::mysql::Conn;
    use crate::mysql_catalog::{self as catalog, flag};
    let deadline = std::time::Instant::now() + DEFAULT_OPERATION_TIMEOUT;
    crate::mysql::run_conn(source, DEFAULT_OPERATION_TIMEOUT, deadline, false, async |conn: &mut Conn| {
        catalog::begin_read_only(conn).await?;
        catalog::require_visible(conn, object).await?;
        // Resolve the full projection without reading values. The server keeps the relation's metadata lock through
        // the read-only transaction.
        conn.query(&format!("SELECT * FROM {} LIMIT 0", catalog::qualified(object))).await?.close().await?;
        catalog::require_visible(conn, object).await?;
        let arguments = [object.schema.as_str(), object.name.as_str()];
        let (found, more) = catalog::rows(conn, &mysql_columns_sql(), &arguments, ROW_LIMIT).await?;
        let types_clipped = std::cell::Cell::new(false);
        let (columns, columns_truncated) = bounded(&found, more, |row| {
            let name = catalog::text(&row[0])?;
            let data_type = catalog::text(&row[1])?;
            let nullable = flag(&row[2])?;
            let primary_key = catalog::integer(&row[4])?;
            let identity = flag(&row[5])?;
            let generated = flag(&row[6])?;
            check_identifiers(&[&name, &data_type])?;
            let data_type = clip(data_type, TEXT_BYTES);
            types_clipped.set(types_clipped.get() || data_type.truncated);
            Ok(StructureColumn {
                name,
                data_type: data_type.text,
                nullable,
                default: row[3].clone().map(|expression| clip(expression, TEXT_BYTES)),
                primary_key,
                identity,
                generated,
                hidden: false,
            })
        })?;
        let mut structure = Structure {
            relation: object.clone(),
            columns,
            constraints: Vec::new(),
            indexes: Vec::new(),
            definition: None,
            columns_truncated: columns_truncated || types_clipped.get(),
            constraints_truncated: false,
            indexes_truncated: false,
            timescale: None,
            clickhouse: None,
            redis: None,
            mongodb: None,
        };
        verify_mysql_columns(conn, object, &structure.columns).await?;
        if object.kind == "view" {
            let (found, _) = catalog::rows(
                conn,
                "SELECT LEFT(VIEW_DEFINITION,16385) FROM INFORMATION_SCHEMA.VIEWS
		  WHERE CAST(TABLE_SCHEMA AS BINARY)=CAST(? AS BINARY) AND CAST(TABLE_NAME AS BINARY)=CAST(? AS BINARY)",
                &arguments,
                1,
            )
            .await?;
            if let Some(Some(body)) = found.first().map(|row| row[0].clone())
                && !body.is_empty()
            {
                structure.definition = Some(clip(body, VIEW_BYTES));
            }
            let _ = conn.exec("ROLLBACK").await;
            return Ok(structure);
        }
        let (constraints, limited) = mysql_structure_constraints(conn, object).await?;
        structure.constraints_truncated = limited;
        let mut remaining = SECTION_BYTES as isize;
        for constraint in constraints {
            if structure.constraints.len() == ROW_LIMIT {
                structure.constraints_truncated = true;
                break;
            }
            check_identifiers(&[&constraint.name])?;
            let mut definition = clip(constraint.definition, TEXT_BYTES);
            if definition.text.is_empty() || constraint.kind == "Foreign key" && definition.text.starts_with("Reported") {
                definition.truncated = true;
            }
            let entry = Constraint { name: constraint.name, kind: constraint.kind, definition };
            remaining -= crate::json::go_encoded_len(&entry) as isize + 1;
            if remaining < 0 {
                structure.constraints_truncated = true;
                break;
            }
            structure.constraints.push(entry);
        }
        let fields = catalog::catalog_fields(conn).await?;
        let statement = format!(
            "SELECT `Index`,`Type`,`Method`,`Position`,LEFT(`Key part`,4097),`Details` FROM ({} LIMIT {}) AS parts ORDER BY (`Type`='Primary') DESC, CAST(`Index` AS BINARY), `Position`",
            mysql_index_parts(&fields, "NULL"),
            ROW_LIMIT + 1
        );
        let (found, more) = catalog::rows(conn, &statement, &arguments, ROW_LIMIT).await?;
        (structure.indexes, structure.indexes_truncated) = bounded(&found, more, |row| {
            let index = IndexPart {
                name: catalog::text(&row[0])?,
                kind: catalog::text(&row[1])?,
                method: catalog::text(&row[2])?,
                position: catalog::integer(&row[3])?,
                key_part: row[4].clone().map_or(Text { text: "Unavailable".into(), truncated: true }, |part| clip(part, TEXT_BYTES)),
                details: catalog::text(&row[5])?,
                predicate: None,
            };
            check_identifiers(&[&index.name, &index.method])?;
            Ok(index)
        })?;
        // The Go driver rolls back in a deferred call and ignores its result.
        let _ = conn.exec("ROLLBACK").await;
        Ok(structure)
    })
    .await
}

/// `verifyMySQLStructureColumns`: the catalog listed every column of the relation, in order.
async fn verify_mysql_columns(conn: &mut crate::mysql::Conn, object: &Object, columns: &[StructureColumn]) -> Result<(), SchemaError> {
    use crate::mysql_catalog as catalog;
    if columns.is_empty() {
        return Err(SchemaError::new("The MySQL connection did not return column metadata for the selected object."));
    }
    let (database, tables) = catalog::select_grants(conn, &[&object.name]).await?;
    if database || tables.contains(&object.name) {
        return Ok(());
    }
    let names = catalog::compare_column_names(conn, object).await?;
    let found =
        catalog::row(conn, &format!("SELECT COUNT(*) FROM INFORMATION_SCHEMA.COLUMNS AS c WHERE {MYSQL_COLUMN_SCOPE}"), &[&object.schema, &object.name])
            .await?;
    let visible = catalog::integer(&found[0])? as usize;
    if visible == 0 || visible != names.len() || columns.len() > visible {
        return Err(SchemaError::new("The MySQL connection does not expose all columns of the selected object."));
    }
    if columns.iter().zip(&names).any(|(column, name)| column.name != *name) {
        return Err(SchemaError::new("The MySQL connection did not return the complete column metadata in relation order."));
    }
    Ok(())
}

/// `mysqlStructureConstraints`: the catalog's constraints and, on MariaDB, those `SHOW CREATE TABLE` declares, which
/// MariaDB can hide from the catalog; the flag says the list may be incomplete.
async fn mysql_structure_constraints(conn: &mut crate::mysql::Conn, object: &Object) -> Result<(Vec<crate::mysql_catalog::ConstraintRow>, bool), SchemaError> {
    use crate::mysql_catalog as catalog;
    let mut report = catalog::read_constraints(conn, object).await?;
    let version = catalog::text(&catalog::row(conn, "SELECT VERSION()", &[]).await?[0])?;
    if !version.to_lowercase().contains("mariadb") {
        return Ok((report, false));
    }
    let Ok((ansi_quotes, escape_strings)) = catalog::ddl_mode(conn).await else { return Ok((report, true)) };
    let definition = match catalog::create_table(conn, object).await {
        Ok(definition) if definition.len() <= catalog::DDL_BYTE_LIMIT => definition,
        _ => return Ok((report, true)),
    };
    let (declared, complete) = declared_constraints(&definition, ansi_quotes, escape_strings);
    for row in declared {
        match report.iter().position(|known| known.name == row.name && known.kind == row.kind) {
            Some(index) => report[index] = row,
            None => report.push(row),
        }
    }
    report.sort_by(|left, right| left.name.cmp(&right.name).then_with(|| left.kind.cmp(&right.kind)));
    Ok((report, !complete))
}

/// `mysqlDeclaredConstraints`: the constraints of the parenthesized list of a server-written table definition, and
/// whether every clause was understood.
fn declared_constraints(ddl: &str, ansi_quotes: bool, escape_strings: bool) -> (Vec<crate::mysql_catalog::ConstraintRow>, bool) {
    let bytes = ddl.as_bytes();
    let mut constraints = Vec::new();
    let (mut depth, mut start, mut complete) = (0, 0, true);
    let add = |end: usize, start: usize, complete: &mut bool, constraints: &mut Vec<_>| {
        let (row, recognized) = declared_constraint(ddl[start..end].trim(), ansi_quotes);
        *complete = *complete && recognized;
        if let Some(row) = row {
            if constraints.len() <= ROW_LIMIT {
                constraints.push(row);
            } else {
                *complete = false;
            }
        }
    };
    let mut position = 0;
    while position < bytes.len() {
        let next = bytes[position];
        let rest = &ddl[position..];
        if matches!(next, b'`' | b'"' | b'\'') {
            let Some(end) = crate::sql_check::quoted_end(bytes, position, next, escape_strings && (next == b'\'' || next == b'"' && !ansi_quotes)) else {
                return (Vec::new(), false);
            };
            position = end;
            continue;
        }
        if rest.starts_with("/*") {
            complete = complete && !(depth == 1 && (rest.starts_with("/*!") || rest.starts_with("/*M!")));
            let Some(end) = crate::mysql_catalog::block_comment_end(rest) else { return (Vec::new(), false) };
            position += end;
            continue;
        }
        if next == b'(' {
            depth += 1;
            if depth == 1 {
                start = position + 1;
            }
        } else if next == b',' && depth == 1 {
            add(position, start, &mut complete, &mut constraints);
            start = position + 1;
        } else if depth == 1 && position > start && matches!(bytes[position - 1], b' ' | b'\t') && (rest.starts_with("CHECK ") || rest.starts_with("CHECK(")) {
            let head = ddl[start..position].trim();
            if head.starts_with('`') || ansi_quotes && head.starts_with('"') {
                // Inline checks do not always have an independently visible name.
                complete = false;
            }
        } else if next == b')' {
            if depth == 1 {
                add(position, start, &mut complete, &mut constraints);
                return (constraints, complete);
            }
            depth -= 1;
        }
        position += 1;
    }
    (Vec::new(), false)
}

/// `mysqlDeclaredConstraint`: the constraint one clause declares, if any, and whether the clause was understood.
fn declared_constraint(clause: &str, ansi_quotes: bool) -> (Option<crate::mysql_catalog::ConstraintRow>, bool) {
    use crate::mysql_catalog::ConstraintRow;
    let row = |name: &str, kind: &str, definition: &str| Some(ConstraintRow { name: name.into(), kind: kind.into(), definition: definition.into() });
    if clause.starts_with("PRIMARY KEY ") {
        return (row("PRIMARY", "Primary key", clause), true);
    }
    if let Some(rest) = clause.strip_prefix("UNIQUE KEY ") {
        return match crate::mysql_catalog::ddl_identifier(rest, ansi_quotes) {
            Some((name, _)) => (row(&name, "Unique", clause), true),
            None => (None, false),
        };
    }
    if let Some(rest) = clause.strip_prefix("CONSTRAINT ") {
        if let Some((name, body)) = crate::mysql_catalog::ddl_identifier(rest, ansi_quotes) {
            if body.starts_with("FOREIGN KEY ") {
                return (row(&name, "Foreign key", body), true);
            }
            if body.starts_with("CHECK ") || body.starts_with("CHECK(") {
                return (row(&name, "Check", body), true);
            }
        }
        return (None, false);
    }
    if clause.starts_with("CHECK ") || clause.starts_with("CHECK(") {
        // Inline or unnamed checks do not have an independently verified name.
        return (None, false);
    }
    (None, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_clipped_at_a_character_boundary() {
        let clipped = clip(format!("{}é", "x".repeat(4095)), TEXT_BYTES);
        assert!(clipped.truncated && clipped.text.len() == 4095);
        let whole = clip("abc".into(), TEXT_BYTES);
        assert!(!whole.truncated && whole.text == "abc");
    }

    #[test]
    fn declared_mysql_constraints_follow_the_go_driver() {
        let ddl = "CREATE TABLE `t` (\n  `id` int NOT NULL,\n  `c` int CHECK (`c` > 0),\n  PRIMARY KEY (`id`),\n  UNIQUE KEY `u` (`c`),\n  CONSTRAINT `f` FOREIGN KEY (`c`) REFERENCES `x` (`id`),\n  CONSTRAINT `k` CHECK (`c` < 9)\n) ENGINE=InnoDB";
        let (rows, complete) = declared_constraints(ddl, false, true);
        let kinds: Vec<_> = rows.iter().map(|row| (row.name.as_str(), row.kind.as_str())).collect();
        assert_eq!(kinds, [("PRIMARY", "Primary key"), ("u", "Unique"), ("f", "Foreign key"), ("k", "Check")]);
        assert!(!complete);
        assert_eq!(rows[3].definition, "CHECK (`c` < 9)");
        assert_eq!(declared_constraints("CREATE TABLE `t` (`a` int)", false, true), (Vec::new(), true));
    }
}
