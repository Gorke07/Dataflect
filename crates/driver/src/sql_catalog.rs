//! The SQL editor's completion catalog (`readSQLCatalog` in `sql_catalog.go`): the readable columns of every visible
//! relation, the selected relation first, within a column and byte budget.

use std::collections::HashMap;
use std::time::Duration;

use serde::Serialize;

use crate::browse::{Object, valid_catalog_identifier};
use crate::issue::Issue;
use crate::postgres;
use crate::source::Source;

/// `operationTimeout("sql-catalog")`.
pub(crate) const BUDGET: Duration = Duration::from_secs(2);
pub(crate) const COLUMN_LIMIT: usize = 4096;
const BYTE_LIMIT: usize = 256 * 1024;
/// `objectLimit`.
const TABLE_LIMIT: usize = 1000;

/// `sqlCatalog`.
#[derive(Debug, Default, Serialize)]
pub struct Catalog {
    tables: Vec<Table>,
    truncated: bool,
    /// The database has TimescaleDB: the editor offers its functions. Its own schemas, chunks and compressed chunks
    /// are then left out of the tables. The Go driver had neither.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    timescale: bool,
}

#[derive(Debug, Serialize)]
struct Table {
    schema: String,
    name: String,
    columns: Vec<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    unqualified_visible: bool,
}

/// One catalog row: schema, relation, column and whether the relation is on the search path.
pub(crate) type Row = (String, String, String, bool);

/// `collectSQLCatalog`.
pub(crate) fn collect(rows: impl IntoIterator<Item = Row>) -> Catalog {
    let mut result = Catalog::default();
    let mut indexes: HashMap<(String, String), usize> = HashMap::new();
    let (mut size, mut seen) = (0, 0);
    for (schema, name, column, unqualified_visible) in rows {
        if seen == COLUMN_LIMIT {
            result.truncated = true;
            break;
        }
        seen += 1;
        if (!schema.is_empty() && !valid_catalog_identifier(&schema)) || !valid_catalog_identifier(&name) || !valid_catalog_identifier(&column) {
            result.truncated = true;
            continue;
        }
        let key = (schema, name);
        let existing = indexes.get(&key).copied();
        if existing.is_none() && result.tables.len() == TABLE_LIMIT {
            // Later rows may still belong to tables already in the result.
            result.truncated = true;
            continue;
        }
        let cost = column.len() + if existing.is_none() { key.0.len() + key.1.len() } else { 0 };
        if size + cost > BYTE_LIMIT {
            result.truncated = true;
            break;
        }
        let index = existing.unwrap_or_else(|| {
            result.tables.push(Table { schema: key.0.clone(), name: key.1.clone(), columns: Vec::new(), unqualified_visible });
            indexes.insert(key, result.tables.len() - 1);
            result.tables.len() - 1
        });
        result.tables[index].columns.push(column);
        size += cost;
    }
    result
}

/// The selected relation, or none when its names are not valid catalog names.
pub(crate) fn priority(priority: &Object) -> (&str, &str) {
    let valid = valid_catalog_identifier(&priority.name) && (priority.schema.is_empty() || valid_catalog_identifier(&priority.schema));
    if valid { (priority.schema.as_str(), priority.name.as_str()) } else { ("", "") }
}

/// `sql-catalog`, with `priority` the relation whose columns come first.
pub async fn sql_catalog(source: &Source, priority: &Object) -> Result<Catalog, Issue> {
    let (schema, name) = self::priority(priority);
    postgres::with_session(source, BUDGET, async |session| {
        let client = &session.client;
        client.batch_execute("begin read only").await.map_err(postgres::session_issue)?;
        // CockroachDB has no TimescaleDB; its own `crdb_internal` schema and its hidden columns, which `SELECT *`
        // leaves out, are no names to complete.
        let (timescale, hidden) = if source.is_cockroach() {
            (false, format!(" AND {} AND NOT a.attishidden", crate::cockroach::INTERNAL_SCHEMAS))
        } else {
            let (found, _) = crate::browse::text_rows(client, "SELECT 1 FROM pg_catalog.pg_extension WHERE extname='timescaledb'", &[], 1).await?;
            let timescale = !found.is_empty();
            (timescale, if timescale { format!(" AND {} AND {}", crate::browse::TIMESCALE_SCHEMA, crate::browse::TIMESCALE_CHUNK) } else { String::new() })
        };
        // The selected relation's columns first, then one physical ordinal across all peers at a time.
        let sql = format!(
            "SELECT n.nspname,c.relname,a.attname,COALESCE(pg_catalog.pg_table_is_visible(c.oid), FALSE)
			FROM pg_catalog.pg_class AS c JOIN pg_catalog.pg_namespace AS n ON n.oid=c.relnamespace
			JOIN pg_catalog.pg_attribute AS a ON a.attrelid=c.oid AND a.attnum>0 AND NOT a.attisdropped
			WHERE {}{hidden} AND has_column_privilege(c.oid, a.attnum, 'SELECT')
			ORDER BY (n.nspname=$1 AND c.relname=$2) DESC, a.attnum, n.nspname, c.relname LIMIT {}",
            crate::catalog_sql::VISIBLE_SCHEMA,
            COLUMN_LIMIT + 1
        );
        let (rows, _) = crate::browse::text_rows(client, &sql, &[schema, name], COLUMN_LIMIT + 1).await?;
        let rows = rows
            .into_iter()
            .map(|row| match <[Option<String>; 4]>::try_from(row) {
                Ok([Some(schema), Some(name), Some(column), Some(visible)]) => Ok((schema, name, column, visible == "t")),
                _ => Err(Issue::Failed),
            })
            .collect::<Result<Vec<Row>, Issue>>()?;
        let catalog = Catalog { timescale, ..collect(rows) };
        // The Go driver rolls back in a deferred call and ignores its result.
        let _ = client.batch_execute("rollback").await;
        Ok(catalog)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(schema: &str, name: &str, column: &str) -> Row {
        (schema.into(), name.into(), column.into(), false)
    }

    #[test]
    fn limits_truncate_the_catalog() {
        let catalog = collect([row("s", "t", "a"), row("s", "bad\u{200b}", "a"), row("s", "t", "b"), row("s", "u", "a")]);
        assert!(catalog.truncated);
        assert_eq!(catalog.tables.iter().map(|table| table.columns.len()).collect::<Vec<_>>(), [2, 1]);
        let many = (0..=TABLE_LIMIT).map(|index| row("s", &format!("t{index}"), "a")).chain([row("s", "t0", "b")]);
        let catalog = collect(many);
        assert!(catalog.truncated && catalog.tables.len() == TABLE_LIMIT && catalog.tables[0].columns == ["a", "b"]);
        let wide = (0..=COLUMN_LIMIT).map(|index| row("s", "t", &format!("c{index}")));
        assert_eq!(collect(wide).tables[0].columns.len(), COLUMN_LIMIT);
        // Names past 512 bytes are skipped; 500 byte names stop at the 256 KiB budget.
        assert!(collect([row("s", "t", &"x".repeat(513))]).tables.is_empty());
        let long = (0..600).map(|index| row("s", "t", &format!("{index:03}{}", "x".repeat(497))));
        let catalog = collect(long);
        assert!(catalog.truncated && catalog.tables[0].columns.len() == (BYTE_LIMIT - 2) / 500);
    }
}
