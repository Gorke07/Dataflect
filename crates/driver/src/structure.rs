//! The structure of one relation (`readRelationStructure` in `relation_structure.go`): its columns, constraints,
//! index parts and view definition, each section within a row and byte budget.

use serde::Serialize;

use crate::browse::Object;
use crate::catalog_sql as sql;
use crate::postgres::{self, DEFAULT_OPERATION_TIMEOUT};
use crate::schema::{SchemaError, boolean, execute, integer, require_visible, rows, text};
use crate::source::Source;

const ROW_LIMIT: usize = 200;
const SECTION_BYTES: usize = 256 * 1024;
const TEXT_BYTES: usize = 4096;
const VIEW_BYTES: usize = 16 * 1024;
const INVALID_METADATA: &str = "The database returned invalid relation structure metadata.";

/// `relationStructure`.
#[derive(Debug, Serialize)]
pub struct Structure {
    relation: Object,
    columns: Vec<StructureColumn>,
    constraints: Vec<Constraint>,
    indexes: Vec<IndexPart>,
    #[serde(skip_serializing_if = "Option::is_none")]
    definition: Option<Text>,
    columns_truncated: bool,
    constraints_truncated: bool,
    indexes_truncated: bool,
}

/// `structureText`.
#[derive(Debug, Serialize)]
struct Text {
    text: String,
    truncated: bool,
}

#[derive(Debug, Serialize)]
struct StructureColumn {
    name: String,
    data_type: String,
    nullable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    default: Option<Text>,
    primary_key: i64,
    identity: bool,
    generated: bool,
}

#[derive(Debug, Serialize)]
struct Constraint {
    name: String,
    kind: String,
    definition: Text,
}

#[derive(Debug, Serialize)]
struct IndexPart {
    name: String,
    kind: String,
    method: String,
    position: i64,
    key_part: Text,
    details: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    predicate: Option<Text>,
}

/// `clipStructureText`: at most `limit` bytes, cut at a character boundary. The client encoding is UTF-8, so the text
/// is always valid.
fn clip(text: String, limit: usize) -> Text {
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
    let mut remaining = SECTION_BYTES as isize;
    let mut result = Vec::with_capacity(found.len());
    for row in &found {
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
pub async fn relation_structure(source: &Source, object: &Object) -> Result<Structure, SchemaError> {
    postgres::with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| {
        let client = &session.client;
        execute(client, "begin isolation level repeatable read read only").await?;
        execute(client, "SET LOCAL search_path TO pg_catalog").await?;
        require_visible(client, object).await?;
        let (columns, columns_truncated) = section(client, sql::STRUCTURE_COLUMNS, object, |row| {
            let column = StructureColumn {
                name: text(&row[0])?,
                data_type: text(&row[1])?,
                nullable: boolean(&row[2])?,
                default: row[3].clone().map(|expression| clip(expression, TEXT_BYTES)),
                primary_key: integer(&row[4])?,
                identity: boolean(&row[5])?,
                generated: boolean(&row[6])?,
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
        };
        if object.kind == "table" || object.kind == "foreign table" {
            let statement = format!("{} LIMIT {}", sql::CONSTRAINTS, ROW_LIMIT + 1);
            (structure.constraints, structure.constraints_truncated) = section(client, &statement, object, |row| {
                let constraint = Constraint { name: text(&row[0])?, kind: text(&row[1])?, definition: clip(text(&row[2])?, TEXT_BYTES) };
                check_identifiers(&[&constraint.name])?;
                Ok(constraint)
            })
            .await?;
        }
        if object.kind == "table" || object.kind == "materialized view" {
            (structure.indexes, structure.indexes_truncated) = section(client, sql::STRUCTURE_INDEXES, object, |row| {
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
        // The Go driver rolls back in a deferred call and ignores its result.
        let _ = client.batch_execute("rollback").await;
        Ok(structure)
    })
    .await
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
}
