//! MySQL catalog reads shared by the relation structure, relationships and the native schema snapshot: the error
//! texts of these operations, catalog visibility, `SHOW CREATE TABLE` and its field list, SELECT grants and the
//! constraint report (`relationships_mysql.go`, `constraints.go`, `compare_columns.go`, `catalog.go`).

use std::collections::{HashMap, HashSet};

use crate::browse::Object;
use crate::issue::Issue;
use crate::mysql::{Conn, Error, catalog_rows, quote};
use crate::schema::SchemaError;
use crate::sql_check::quoted_end;

/// The largest table definitions read to verify relationships (`mysqlRelationshipDDLByteLimit`).
pub(crate) const DDL_BYTE_LIMIT: usize = 2 * 1024 * 1024;
/// The most constraints a report lists (`constraintLimit`).
pub(crate) const CONSTRAINT_LIMIT: usize = 200;

pub(crate) type Row = Vec<Option<String>>;

impl From<Error> for SchemaError {
    /// The error text of go-sql-driver: `MySQLError.Error` for a server error, the context's error when the budget
    /// ran out, and a generic text for connection failures, which the app treats as any other error text.
    fn from(error: Error) -> Self {
        match error {
            Error::Server { number, state, message } if state.is_empty() => SchemaError::mysql_server(format!("Error {number}: {message}"), number, state),
            Error::Server { number, state, message } => SchemaError::mysql_server(format!("Error {number} ({state}): {message}"), number, state),
            Error::Timeout => Issue::Timeout.into(),
            Error::Connection => SchemaError::new("invalid connection"),
            Error::Tls => SchemaError::new("failed to connect to the MySQL server: TLS failed"),
            Error::Failed => SchemaError::new("The MySQL server returned an unexpected reply."),
            Error::Ssh(ssh) => Issue::Ssh(ssh).into(),
        }
    }
}

/// `sql.Scan` errors, as the Go driver relays them.
pub(crate) fn text(cell: &Option<String>) -> Result<String, SchemaError> {
    cell.clone().ok_or_else(|| SchemaError::new("sql: Scan error: converting NULL to string is unsupported"))
}

pub(crate) fn integer(cell: &Option<String>) -> Result<i64, SchemaError> {
    cell.as_deref().and_then(|value| value.parse().ok()).ok_or_else(|| SchemaError::new("sql: Scan error: invalid integer"))
}

/// A bool scanned from the 0 or 1 MySQL returns for a comparison.
pub(crate) fn flag(cell: &Option<String>) -> Result<bool, SchemaError> {
    match cell.as_deref() {
        Some("1") => Ok(true),
        Some("0") => Ok(false),
        _ => Err(SchemaError::new("sql: Scan error: invalid boolean")),
    }
}

/// The rows of `sql` with up to `limit` rows and whether there were more.
pub(crate) async fn rows(conn: &mut Conn, sql: &str, arguments: &[&str], limit: usize) -> Result<(Vec<Row>, bool), SchemaError> {
    Ok(catalog_rows(conn, sql, arguments, limit).await?)
}

/// The first row of `sql`, or database/sql's `ErrNoRows` text.
pub(crate) async fn row(conn: &mut Conn, sql: &str, arguments: &[&str]) -> Result<Row, SchemaError> {
    let (mut found, _) = rows(conn, sql, arguments, 1).await?;
    if found.is_empty() {
        return Err(SchemaError::new("sql: no rows in result set"));
    }
    Ok(found.swap_remove(0))
}

/// `db.BeginTx` with `ReadOnly` and `LevelRepeatableRead`, as go-sql-driver sends it.
pub(crate) async fn begin_read_only(conn: &mut Conn) -> Result<(), Error> {
    conn.exec("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ").await?;
    conn.exec("START TRANSACTION READ ONLY").await
}

/// `qualified("mysql", item)`.
pub(crate) fn qualified(object: &Object) -> String {
    format!("{}.{}", quote(&object.schema), quote(&object.name))
}

/// `requireVisibleCatalogObject` for MySQL.
pub(crate) async fn require_visible(conn: &mut Conn, object: &Object) -> Result<(), SchemaError> {
    if object.name.is_empty() || object.name.contains('\0') || object.schema.contains('\0') {
        return Err(SchemaError::new("Choose an object from the catalog."));
    }
    let sql = format!(
        "SELECT object_schema, object_name, object_kind FROM ({}) AS candidate WHERE CAST(object_schema AS BINARY) = CAST(? AS BINARY) AND CAST(object_name AS BINARY) = CAST(? AS BINARY) LIMIT 2",
        crate::mysql::OBJECT_LIST_SOURCE
    );
    let (found, more) = rows(conn, &sql, &[&object.schema, &object.name], 1).await?;
    let objects = crate::browse::objects(found).map_err(|_| SchemaError::new("The catalog returned an invalid object identity."))?;
    if more || objects != [object.clone()] {
        return Err(SchemaError::new("The selected object is no longer visible with the same catalog identity."));
    }
    Ok(())
}

/// `mysqlCatalogFields`: which optional columns `STATISTICS` and `CHECK_CONSTRAINTS` have, as `TABLE.COLUMN`.
pub(crate) async fn catalog_fields(conn: &mut Conn) -> Result<HashSet<String>, SchemaError> {
    let (found, _) = rows(
        conn,
        "SELECT UPPER(TABLE_NAME),UPPER(COLUMN_NAME) FROM INFORMATION_SCHEMA.COLUMNS
		WHERE UPPER(TABLE_SCHEMA)='INFORMATION_SCHEMA' AND UPPER(TABLE_NAME) IN ('STATISTICS','CHECK_CONSTRAINTS')",
        &[],
        usize::MAX,
    )
    .await?;
    found.iter().map(|row| Ok(format!("{}.{}", text(&row[0])?, text(&row[1])?))).collect()
}

/// `mysqlCatalogSelectGrants`: whether a SELECT grant covers the current database, otherwise which of `names` have a
/// table SELECT grant.
pub(crate) async fn select_grants(conn: &mut Conn, names: &[&str]) -> Result<(bool, HashSet<String>), SchemaError> {
    const GRANTEE: &str = "CONCAT(QUOTE(LEFT(CURRENT_USER(),CHAR_LENGTH(CURRENT_USER())-
		CHAR_LENGTH(SUBSTRING_INDEX(CURRENT_USER(),'@',-1))-1)), '@', QUOTE(SUBSTRING_INDEX(CURRENT_USER(),'@',-1)))";
    let select_grant = format!("PRIVILEGE_TYPE='SELECT' AND BINARY GRANTEE=BINARY {GRANTEE}");
    let database = row(
        conn,
        &format!("SELECT EXISTS (SELECT 1 FROM INFORMATION_SCHEMA.SCHEMA_PRIVILEGES WHERE BINARY TABLE_SCHEMA=BINARY DATABASE() AND {select_grant})"),
        &[],
    )
    .await?;
    let covers_database = flag(&database[0])?;
    if covers_database || names.is_empty() {
        return Ok((covers_database, HashSet::new()));
    }
    let placeholders = vec!["?"; names.len()].join(",");
    let (found, _) = rows(
        conn,
        &format!(
            "SELECT TABLE_NAME FROM INFORMATION_SCHEMA.TABLE_PRIVILEGES
		WHERE BINARY TABLE_SCHEMA=BINARY DATABASE() AND {select_grant} AND TABLE_NAME IN ({placeholders})"
        ),
        names,
        usize::MAX,
    )
    .await?;
    Ok((false, found.iter().map(|row| text(&row[0])).collect::<Result<_, _>>()?))
}

/// `mysqlCatalogDDLMode`: whether the session reads `"` as an identifier quote and `\` as an escape, after asking
/// for quoted names in `SHOW CREATE TABLE`.
pub(crate) async fn ddl_mode(conn: &mut Conn) -> Result<(bool, bool), SchemaError> {
    let mode = text(&row(conn, "SELECT @@session.sql_mode", &[]).await?[0])?;
    conn.exec("SET SESSION sql_quote_show_create=1").await?;
    let mode = format!(",{mode},");
    Ok((mode.contains(",ANSI_QUOTES,"), !mode.contains(",NO_BACKSLASH_ESCAPES,")))
}

/// `mysqlCatalogCreateTable`: the definition `SHOW CREATE TABLE` returns.
pub(crate) async fn create_table(conn: &mut Conn, object: &Object) -> Result<String, SchemaError> {
    let found = row(conn, &format!("SHOW CREATE TABLE {}", qualified(object)), &[]).await?;
    if found.len() != 2 {
        return Err(SchemaError::new(format!("sql: expected {} destination arguments in Scan, not 2", found.len())));
    }
    text(&found[1])
}

/// The end of a block comment that starts `text` (`blockCommentEnd` without nesting).
pub(crate) fn block_comment_end(text: &str) -> Option<usize> {
    text[2..].find("*/").map(|end| end + 4)
}

/// `mysqlCreateTableFields`: the source-column count of each named foreign key, and the column names in order. A
/// definition it cannot read gives neither.
pub(crate) fn create_table_fields(definition: &str, ansi_quotes: bool, escape_strings: bool) -> (HashMap<String, usize>, Vec<String>) {
    let bytes = definition.as_bytes();
    let mut keys = HashMap::new();
    let mut columns = Vec::new();
    let mut depth = 0;
    let mut field_start = false;
    let mut index = 0;
    while index < bytes.len() {
        let rest = &definition[index..];
        let char = bytes[index];
        if matches!(char, b' ' | b'\n' | b'\r' | b'\t') {
            index += 1;
        } else if matches!(char, b'\'' | b'"' | b'`') {
            let Some(end) = quoted_end(bytes, index, char, escape_strings && (char == b'\'' || char == b'"' && !ansi_quotes)) else {
                return (HashMap::new(), Vec::new());
            };
            if depth == 1 && field_start && (char == b'`' || char == b'"' && ansi_quotes) {
                let mark = char::from(char).to_string();
                columns.push(definition[index + 1..end - 1].replace(&mark.repeat(2), &mark));
            }
            field_start = false;
            index = end;
        } else if rest.starts_with("/*") {
            let Some(end) = block_comment_end(rest) else { return (HashMap::new(), Vec::new()) };
            index += end;
        } else if char == b'(' {
            depth += 1;
            field_start = depth == 1;
            index += 1;
        } else if char == b')' {
            depth -= 1;
            if depth == 0 {
                return (keys, columns);
            }
            index += 1;
        } else if char == b',' && depth == 1 {
            field_start = true;
            index += 1;
        } else if depth == 1 && field_start && rest.starts_with("CONSTRAINT ") {
            if let Some((name, count)) = foreign_key_declaration(&rest["CONSTRAINT ".len()..], ansi_quotes) {
                keys.insert(name, count);
            }
            field_start = false;
            index += "CONSTRAINT ".len();
        } else {
            field_start = false;
            index += 1;
        }
    }
    (HashMap::new(), Vec::new())
}

/// `mysqlForeignKeyDeclaration`: the name and source-column count of `name FOREIGN KEY (columns)`.
fn foreign_key_declaration(text: &str, ansi_quotes: bool) -> Option<(String, usize)> {
    let quote = if ansi_quotes { b'"' } else { b'`' };
    let take = |text: &str| -> Option<(String, String)> {
        if text.as_bytes().first() != Some(&quote) {
            return None;
        }
        let end = quoted_end(text.as_bytes(), 0, quote, false)?;
        let mark = char::from(quote).to_string();
        Some((text[1..end - 1].replace(&mark.repeat(2), &mark), text[end..].trim_start_matches([' ', '\t', '\r', '\n']).to_owned()))
    };
    let (name, rest) = take(text)?;
    let mut rest = rest.strip_prefix("FOREIGN KEY (")?.to_owned();
    let mut count = 1;
    loop {
        let (column, tail) = take(rest.trim_start_matches([' ', '\t', '\r', '\n']))?;
        if column.is_empty() || tail.is_empty() {
            return None;
        }
        match tail.as_bytes()[0] {
            b')' => return Some((name, count)),
            b',' => rest = tail[1..].to_owned(),
            _ => return None,
        }
        count += 1;
    }
}

/// `mysqlCompareColumnNames`: every column of a relation in order, from a view's result columns or a table's
/// definition, including columns the user cannot see in the catalog.
pub(crate) async fn compare_column_names(conn: &mut Conn, object: &Object) -> Result<Vec<String>, SchemaError> {
    if object.kind == "view" {
        let rows = conn.query(&format!("SELECT * FROM {} LIMIT 0", qualified(object))).await?;
        let names = rows.columns.iter().map(|column| column.name.clone()).collect();
        rows.close().await?;
        return Ok(names);
    }
    let (ansi_quotes, escape_strings) = ddl_mode(conn).await?;
    let definition = create_table(conn, object).await?;
    if definition.len() > DDL_BYTE_LIMIT {
        return Err(SchemaError::new("The MySQL table definition exceeds the 2 MiB verification limit."));
    }
    Ok(create_table_fields(&definition, ansi_quotes, escape_strings).1)
}

/// `mysqlDDLIdentifier`: a quoted name at the start of `text` and the trimmed rest.
pub(crate) fn ddl_identifier(text: &str, ansi_quotes: bool) -> Option<(String, &str)> {
    let first = *text.as_bytes().first()?;
    if text.len() < 2 || !(first == b'`' || ansi_quotes && first == b'"') {
        return None;
    }
    let end = crate::sql_check::quoted_end(text.as_bytes(), 0, first, false).filter(|&end| end > 2)?;
    let mark = char::from(first).to_string();
    Some((text[1..end - 1].replace(&mark.repeat(2), &mark), text[end..].trim()))
}

/// `safeSelectDraftFragment`.
pub(crate) fn safe_fragment(fragment: &str) -> bool {
    !fragment.chars().any(crate::browse::refused_character)
}

/// A constraint of the report (`constraintRow`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ConstraintRow {
    pub(crate) name: String,
    pub(crate) kind: String,
    pub(crate) definition: String,
}

const CONSTRAINTS: &str = "SELECT t.CONSTRAINT_NAME,
    CASE t.CONSTRAINT_TYPE WHEN 'PRIMARY KEY' THEN 'Primary key' WHEN 'UNIQUE' THEN 'Unique'
      WHEN 'FOREIGN KEY' THEN 'Foreign key' WHEN 'CHECK' THEN 'Check' END,
    {check}
  FROM INFORMATION_SCHEMA.TABLE_CONSTRAINTS AS t
  WHERE t.TABLE_SCHEMA=DATABASE()
    AND CAST(t.TABLE_SCHEMA AS BINARY)=CAST(? AS BINARY)
    AND CAST(t.TABLE_NAME AS BINARY)=CAST(? AS BINARY)
    AND t.CONSTRAINT_TYPE IN ('PRIMARY KEY','UNIQUE','FOREIGN KEY','CHECK')
  ORDER BY CAST(t.CONSTRAINT_NAME AS BINARY), t.CONSTRAINT_TYPE";

const CONSTRAINT_PARTS: &str = "SELECT k.CONSTRAINT_NAME,k.ORDINAL_POSITION,k.COLUMN_NAME,
    k.REFERENCED_TABLE_SCHEMA,k.REFERENCED_TABLE_NAME,k.REFERENCED_COLUMN_NAME,
    r.UPDATE_RULE,r.DELETE_RULE,r.MATCH_OPTION
  FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE AS k
  LEFT JOIN INFORMATION_SCHEMA.REFERENTIAL_CONSTRAINTS AS r
    ON k.REFERENCED_TABLE_NAME IS NOT NULL AND r.CONSTRAINT_SCHEMA=k.CONSTRAINT_SCHEMA
    AND CAST(r.CONSTRAINT_SCHEMA AS BINARY)=CAST(k.CONSTRAINT_SCHEMA AS BINARY)
    AND CAST(r.CONSTRAINT_NAME AS BINARY)=CAST(k.CONSTRAINT_NAME AS BINARY)
    AND CAST(r.TABLE_NAME AS BINARY)=CAST(k.TABLE_NAME AS BINARY)
    AND CAST(r.UNIQUE_CONSTRAINT_SCHEMA AS BINARY)=CAST(k.REFERENCED_TABLE_SCHEMA AS BINARY)
    AND CAST(r.REFERENCED_TABLE_NAME AS BINARY)=CAST(k.REFERENCED_TABLE_NAME AS BINARY)
  WHERE k.TABLE_SCHEMA=DATABASE()
    AND CAST(k.TABLE_SCHEMA AS BINARY)=CAST(? AS BINARY)
    AND CAST(k.TABLE_NAME AS BINARY)=CAST(? AS BINARY)
  ORDER BY CAST(k.CONSTRAINT_NAME AS BINARY),k.ORDINAL_POSITION";

/// `mysqlConstraintDetails`: the key columns of one constraint, and a foreign key's target and rules.
#[derive(Default)]
struct Details {
    local: Vec<String>,
    remote: Vec<String>,
    target: Option<Object>,
    update: String,
    drop: String,
    matching: String,
    partial: bool,
}

impl Details {
    /// `mysqlConstraintDetails.definition`.
    fn definition(&self, kind: &str, complete: bool) -> String {
        if self.local.is_empty() {
            return String::new();
        }
        let local = format!("({})", self.local.join(", "));
        let mut text = format!("{} {local}", kind.to_uppercase());
        if kind == "Foreign key" {
            let Some(target) = self.target.as_ref().filter(|target| !target.name.is_empty() && self.local.len() == self.remote.len()) else {
                return format!("Reported columns: {local}");
            };
            text += &format!(" REFERENCES {} ({})", qualified(target), self.remote.join(", "));
            if matches!(self.matching.as_str(), "FULL" | "PARTIAL" | "SIMPLE") {
                text += &format!(" MATCH {}", self.matching);
            }
            for (name, rule) in [("DELETE", &self.drop), ("UPDATE", &self.update)] {
                if matches!(rule.as_str(), "CASCADE" | "SET NULL" | "SET DEFAULT" | "RESTRICT" | "NO ACTION") {
                    text += &format!(" ON {name} {rule}");
                }
            }
        }
        // KEY_COLUMN_USAGE does not include index prefixes or functional key parts, so a primary or unique clause
        // is only the reported column list.
        if kind != "Foreign key" || !complete || self.partial || self.update.is_empty() || self.drop.is_empty() {
            return format!("Reported: {text}");
        }
        text
    }
}

/// `readMySQLConstraints`: up to 201 constraints of a table, primary and unique keys and foreign keys described
/// from the key-column catalog.
pub(crate) async fn read_constraints(conn: &mut Conn, object: &Object) -> Result<Vec<ConstraintRow>, SchemaError> {
    let fields = catalog_fields(conn).await?;
    let mut check = "NULL".to_owned();
    if fields.contains("CHECK_CONSTRAINTS.CHECK_CLAUSE") {
        // MariaDB can reuse check names on different tables. Its catalog exposes TABLE_NAME; Oracle MySQL uses
        // schema-wide CHECK names.
        let scope = if fields.contains("CHECK_CONSTRAINTS.TABLE_NAME") { " AND CAST(c.TABLE_NAME AS BINARY)=CAST(t.TABLE_NAME AS BINARY)" } else { "" };
        check = format!(
            "CASE WHEN t.CONSTRAINT_TYPE='CHECK' THEN (
			SELECT CONCAT('CHECK (',MAX(LEFT(c.CHECK_CLAUSE,4097)),')')
			FROM INFORMATION_SCHEMA.CHECK_CONSTRAINTS AS c
			WHERE c.CONSTRAINT_SCHEMA=t.CONSTRAINT_SCHEMA
			  AND CAST(c.CONSTRAINT_SCHEMA AS BINARY)=CAST(t.CONSTRAINT_SCHEMA AS BINARY)
			  AND CAST(c.CONSTRAINT_NAME AS BINARY)=CAST(t.CONSTRAINT_NAME AS BINARY){scope}
			HAVING COUNT(*)=1) END"
        );
    }
    let statement = format!("{} LIMIT {}", CONSTRAINTS.replace("{check}", &check), CONSTRAINT_LIMIT + 1);
    let (found, _) = rows(conn, &statement, &[&object.schema, &object.name], usize::MAX).await?;
    let mut report = found
        .iter()
        .map(|row| Ok(ConstraintRow { name: text(&row[0])?, kind: text(&row[1])?, definition: row[2].clone().unwrap_or_default() }))
        .collect::<Result<Vec<_>, SchemaError>>()?;
    let mut keys: HashMap<(String, String), Details> = HashMap::new();
    for row in report.iter().take(CONSTRAINT_LIMIT) {
        if row.kind != "Check" {
            keys.insert((row.name.clone(), row.kind.clone()), Details::default());
        }
    }
    if keys.is_empty() {
        return Ok(report);
    }
    read_constraint_parts(conn, object, &mut keys).await?;
    let (full_schema, full_tables) = select_grants(conn, &[&object.name]).await?;
    for row in &mut report {
        if let Some(details) = keys.get(&(row.name.clone(), row.kind.clone())) {
            row.definition = details.definition(&row.kind, full_schema || full_tables.contains(&object.name));
        }
    }
    Ok(report)
}

/// `readMySQLConstraintParts`.
async fn read_constraint_parts(conn: &mut Conn, object: &Object, keys: &mut HashMap<(String, String), Details>) -> Result<(), SchemaError> {
    // The engines bound index arity. Also cap rows independently to protect the report against incomplete or
    // unusually dense server catalogs.
    const PART_LIMIT: usize = (CONSTRAINT_LIMIT + 1) * 32;
    let statement = format!("{CONSTRAINT_PARTS} LIMIT {}", PART_LIMIT + 1);
    let (found, more) = rows(conn, &statement, &[&object.schema, &object.name], PART_LIMIT).await?;
    for row in &found {
        let name = text(&row[0])?;
        let ordinal = integer(&row[1])?;
        let [local, schema, table, remote, update, drop, matching] = [&row[2], &row[3], &row[4], &row[5], &row[6], &row[7], &row[8]];
        let kind = if table.is_some() {
            "Foreign key"
        } else if name == "PRIMARY" {
            "Primary key"
        } else {
            "Unique"
        };
        let Some(part) = keys.get_mut(&(name, kind.to_owned())) else { continue };
        if ordinal != part.local.len() as i64 + 1 {
            part.partial = true;
        }
        let Some(local) = local.as_deref().filter(|local| safe_fragment(local)) else {
            part.partial = true;
            continue;
        };
        part.local.push(quote(local));
        if kind != "Foreign key" {
            continue;
        }
        let target = Object { schema: schema.clone().unwrap_or_default(), name: table.clone().unwrap_or_default(), kind: String::new() };
        let Some(remote) = remote.as_deref() else {
            part.partial = true;
            continue;
        };
        if schema.is_none()
            || !safe_fragment(&target.schema)
            || !safe_fragment(&target.name)
            || !safe_fragment(remote)
            || part.target.as_ref().is_some_and(|known| *known != target)
        {
            part.partial = true;
            continue;
        }
        part.target = Some(target);
        part.remote.push(quote(remote));
        (part.update, part.drop, part.matching) = (update.clone().unwrap_or_default(), drop.clone().unwrap_or_default(), matching.clone().unwrap_or_default());
    }
    if more {
        for details in keys.values_mut() {
            details.partial = true;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn create_table_fields_read_columns_and_foreign_keys() {
        let definition = "CREATE TABLE `t` (\n  `id` int NOT NULL,\n  `a``b` varchar(3) DEFAULT 'x,`y',\n  `p` int,\n  PRIMARY KEY (`id`),\n  CONSTRAINT `fk` FOREIGN KEY (`p`, `id`) REFERENCES `u` (`a`, `b`)\n) ENGINE=InnoDB /* c */";
        let (keys, columns) = create_table_fields(definition, false, true);
        assert_eq!(columns, ["id", "a`b", "p"]);
        assert_eq!(keys.get("fk"), Some(&2));
        assert_eq!(create_table_fields("CREATE TABLE `t` (`a", false, true), (HashMap::new(), Vec::new()));
        let ansi = "CREATE TABLE \"t\" (\n  \"x\" int,\n  CONSTRAINT \"k\" FOREIGN KEY (\"x\") REFERENCES \"u\" (\"y\")\n)";
        let (keys, columns) = create_table_fields(ansi, true, true);
        assert_eq!((columns, keys.get("k")), (vec!["x".to_owned()], Some(&1)));
    }

    #[test]
    fn foreign_key_definitions_follow_the_go_driver() {
        let details = Details {
            local: vec!["`a`".into()],
            remote: vec!["`b`".into()],
            target: Some(Object { schema: "s".into(), name: "t".into(), kind: String::new() }),
            update: "CASCADE".into(),
            drop: "RESTRICT".into(),
            matching: "NONE".into(),
            partial: false,
        };
        assert_eq!(details.definition("Foreign key", true), "FOREIGN KEY (`a`) REFERENCES `s`.`t` (`b`) ON DELETE RESTRICT ON UPDATE CASCADE");
        assert!(details.definition("Foreign key", false).starts_with("Reported: FOREIGN KEY"));
        assert_eq!(details.definition("Unique", true), "Reported: UNIQUE (`a`)");
    }
}
