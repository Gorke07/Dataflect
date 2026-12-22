//! DuckDB files, read-only, through the bundled DuckDB library (`duckdb_file.rs` opens the file locked down,
//! `duckdb_values.rs` writes values exactly).
//!
//! A DuckDB file is one catalog with schemas (`main` by default); its schemas are the schemas of the app's objects.
//! Attached catalogs cannot exist: `ATTACH` is refused by the configuration, and only the file's own catalog is
//! listed.
//!
//! Every statement a user writes passes the shared read-only check first (one `SELECT`, `WITH`, `VALUES`, `SHOW` or
//! `TABLE` statement, no writing words), and then runs only as a subquery of a `SELECT` the driver writes, so no
//! other kind of statement can run even where the check reads DuckDB's SQL differently. The read-only, locked
//! configuration is the hard guarantee under both.

use std::collections::BTreeMap;

use duckdb::types::ValueRef;

use crate::browse::{self, Browse, Object, ObjectSearch};
use crate::duckdb_file::{self as file, Session, statement_issue};
use crate::duckdb_values::{self as values, Class, Exported};
use crate::export::{self, Format, Frames, Rows};
use crate::issue::Issue;
use crate::parameters::{self, Parameter};
use crate::postgres::{Answer, DEFAULT_OPERATION_TIMEOUT, Grid, QueryText};
use crate::source::Source;
use crate::sql_check::Dialect;
use crate::structure::{Constraint, IndexPart, Structure, StructureColumn, clip};

/// The schema DuckDB resolves unqualified names in.
const DEFAULT_SCHEMA: &str = "main";
/// DuckDB reads SQL much as PostgreSQL does: single-quoted strings with `''`, `E'…'` escapes, double-quoted names,
/// dollar quoting, `--` and nested `/* */` comments.
const DIALECT: Dialect = Dialect::Postgres;

pub(crate) use file::valid_source;

/// An identifier quoted for DuckDB.
pub(crate) fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn qualified(object: &Object) -> String {
    format!("{}.{}", quote(&object.schema), quote(&object.name))
}

/// The rows of a catalog statement whose columns are all text, at most `limit` of them, and whether there were more.
fn text_rows(session: &Session, sql: &str, arguments: &[&str], limit: usize) -> Result<(Vec<Vec<Option<String>>>, bool), Issue> {
    let mut statement = session.conn.prepare(sql).map_err(|error| statement_issue(&error))?;
    let mut rows = statement.query(duckdb::params_from_iter(arguments)).map_err(|error| statement_issue(&error))?;
    let mut found = Vec::new();
    while let Some(row) = rows.next().map_err(|error| statement_issue(&error))? {
        if found.len() == limit {
            return Ok((found, true));
        }
        let count = row.as_ref().column_count();
        let cells = (0..count)
            .map(|index| match row.get_ref(index) {
                Ok(ValueRef::Null) => Ok(None),
                Ok(ValueRef::Text(text)) => String::from_utf8(text.to_vec()).map(Some).map_err(|_| Issue::Failed),
                _ => Err(Issue::Failed),
            })
            .collect::<Result<Vec<_>, Issue>>()?;
        found.push(cells);
    }
    Ok((found, false))
}

/// The tables and views of the file's own catalog, without DuckDB's internal and temporary objects.
const OBJECT_LIST: &str = "SELECT * FROM (
	SELECT schema_name, table_name, 'table' FROM duckdb_tables() WHERE database_name = current_database() AND NOT internal AND NOT temporary
	UNION ALL
	SELECT schema_name, view_name, 'view' FROM duckdb_views() WHERE database_name = current_database() AND NOT internal AND NOT temporary
) AS listed(object_schema, object_name, object_kind)";

/// Objects from rows of schema, name and kind. A name the app's catalog refuses (control or format characters) is
/// left out, so one odd name does not make the whole list unreadable.
fn objects(rows: Vec<Vec<Option<String>>>) -> Result<Vec<Object>, Issue> {
    Ok(browse::objects(rows)?
        .into_iter()
        .filter(|object| browse::valid_catalog_identifier(&object.schema) && browse::valid_catalog_identifier(&object.name))
        .collect())
}

/// `verify-profile`: the file opens read-only in the bundled DuckDB and answers.
pub async fn verify_profile(source: &Source) -> Result<(), Issue> {
    file::run(source, DEFAULT_OPERATION_TIMEOUT, |session| {
        let (rows, _) = text_rows(session, "SELECT version()", &[], 1)?;
        if rows.len() == 1 { Ok(()) } else { Err(Issue::Failed) }
    })
    .await
}

/// `objects`: the tables and views by schema and name, and whether there are more than the list holds.
pub async fn list_objects(source: &Source) -> Result<(Vec<Object>, bool), Issue> {
    file::run(source, DEFAULT_OPERATION_TIMEOUT, |session| {
        let sql = format!("{OBJECT_LIST} ORDER BY object_schema, object_name LIMIT {}", browse::OBJECT_LIMIT + 1);
        let (rows, more) = text_rows(session, &sql, &[], browse::OBJECT_LIMIT)?;
        Ok((objects(rows)?, more))
    })
    .await
}

/// The listed object with exactly this schema and name.
fn listed(session: &Session, object: &Object) -> Result<Option<Object>, Issue> {
    let sql = format!("{OBJECT_LIST} WHERE object_schema = ? AND object_name = ? LIMIT 2");
    let (rows, more) = text_rows(session, &sql, &[object.schema.as_str(), object.name.as_str()], 1)?;
    if more {
        return Err(Issue::Failed);
    }
    Ok(objects(rows)?.pop())
}

/// `lookup-object`: the table or view with exactly this schema and name, if there is one.
pub async fn lookup_object(source: &Source, object: &Object) -> Result<Vec<Object>, Issue> {
    if !browse::valid_catalog_identifier(&object.schema) || !browse::valid_catalog_identifier(&object.name) || !object.kind.is_empty() {
        return Err(Issue::Failed);
    }
    let object = object.clone();
    file::run(source, DEFAULT_OPERATION_TIMEOUT, move |session| Ok(listed(session, &object)?.into_iter().collect())).await
}

/// The search statement and its arguments: objects whose `schema.name` or kind contains the text, ignoring case,
/// after the cursor, in byte order.
fn search_sql(search: &ObjectSearch) -> Result<(String, Vec<String>), Issue> {
    if search.query.len() > 1024 || search.query.contains('\0') || search.schema.as_deref().is_some_and(|schema| schema.contains('\0')) {
        return Err(Issue::Failed);
    }
    let mut arguments = Vec::new();
    let mut clauses = Vec::new();
    if let Some(schema) = &search.schema {
        arguments.push(schema.clone());
        clauses.push("object_schema = ?".to_owned());
    }
    if !search.query.is_empty() {
        arguments.push(search.query.clone());
        arguments.push(search.query.clone());
        clauses.push("(strpos(lower(object_schema || '.' || object_name), lower(?)) > 0 OR strpos(object_kind, lower(?)) > 0)".to_owned());
    }
    if let Some(cursor) = &search.after {
        if cursor.name.is_empty()
            || cursor.name.contains('\0')
            || cursor.schema.contains('\0')
            || search.schema.as_ref().is_some_and(|schema| *schema != cursor.schema)
        {
            return Err(Issue::Failed);
        }
        arguments.extend([cursor.schema.clone(), cursor.schema.clone(), cursor.name.clone()]);
        clauses.push("(object_schema > ? OR object_schema = ? AND object_name > ?)".to_owned());
    }
    let filter = if clauses.is_empty() { String::new() } else { format!(" WHERE {}", clauses.join(" AND ")) };
    Ok((format!("{OBJECT_LIST}{filter} ORDER BY object_schema, object_name LIMIT {}", browse::SEARCH_PAGE + 1), arguments))
}

/// `search-objects`: a page of objects whose qualified name or kind contains the text, after a cursor.
pub async fn search_objects(source: &Source, search: &ObjectSearch) -> Result<(Vec<Object>, bool), Issue> {
    let (sql, arguments) = search_sql(search)?;
    file::run(source, DEFAULT_OPERATION_TIMEOUT, move |session| {
        let arguments: Vec<&str> = arguments.iter().map(String::as_str).collect();
        let (rows, more) = text_rows(session, &sql, &arguments, browse::SEARCH_PAGE)?;
        Ok((objects(rows)?, more))
    })
    .await
}

/// A result column: its name and how its values are read.
#[derive(Debug, Clone)]
struct Column {
    name: String,
    class: Class,
}

/// The columns of a select, from DuckDB's binding of it under `LIMIT 0`, which plans the statement but reads no rows.
/// DuckDB gives duplicate names in a subquery a suffix (`x`, `x_1`), so the names are distinct.
fn columns_of(session: &Session, select: &str, arguments: &[Option<&str>]) -> Result<Vec<Column>, Issue> {
    let probe = format!("SELECT * FROM (\n{select}\n) LIMIT 0");
    let mut statement = session.conn.prepare(&probe).map_err(|error| statement_issue(&error))?;
    // Executing binds the statement; its rows (none) are not read.
    drop(statement.query(duckdb::params_from_iter(arguments)).map_err(|error| statement_issue(&error))?);
    let names = statement.column_names();
    if names.len() != statement.column_count() {
        return Err(Issue::Failed);
    }
    Ok(names.into_iter().enumerate().map(|(index, name)| Column { name, class: values::class(statement.column_logical_type(index).try_id()) }).collect())
}

/// The reference to the `index`th column of the driver's own row alias.
fn alias(index: usize) -> String {
    format!("\"c{}\"", index + 1)
}

/// The select list that reads every column as the grid shows it, under its own name.
fn select_list(columns: &[Column], count: usize) -> String {
    columns
        .iter()
        .take(count)
        .enumerate()
        .map(|(index, column)| format!("{} AS {}", values::read(&alias(index), column.class), quote(&column.name)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The columns of the row alias, `c1` to `cN`, and the row id when there is one.
fn alias_list(count: usize, rowid: bool) -> String {
    let mut names: Vec<String> = (0..count).map(alias).collect();
    if rowid {
        names.push("\"dataflect_rowid\"".into());
    }
    names.join(", ")
}

/// The `SELECT` for the rows of a relation that match the grid's settings, without paging, and its arguments.
///
/// Rows come in a total order so that pages neither repeat nor skip rows while the file stays the same: the user's
/// sorts, then the row id of a table, which is unique and never shown. A view has no row id, nor has a table whose
/// own column is named `rowid` (it hides DuckDB's), so their pages are ordered by every other orderable column, as
/// ClickHouse's are; rows equal in all of them can trade places.
fn data_query(object: &Object, columns: &[Column], rowid: bool, settings: &browse::Settings<'_>, visible: usize) -> Result<(String, Vec<String>), Issue> {
    let find = |name: &str| columns.iter().position(|column| column.name == name);
    let mut ordering = Vec::new();
    let mut ordered = Vec::new();
    for (name, descending) in &settings.sorts {
        let index = find(name).ok_or(Issue::Failed)?;
        if !values::orderable(columns[index].class) {
            return Err(Issue::Failed);
        }
        ordering.push(format!("{}{}", alias(index), if *descending { " DESC" } else { " ASC" }));
        ordered.push(index);
    }
    if rowid {
        ordering.push("\"dataflect_rowid\"".into());
    } else {
        for (index, column) in columns.iter().enumerate() {
            if values::orderable(column.class) && !ordered.contains(&index) {
                ordering.push(alias(index));
            }
        }
    }
    let mut arguments = Vec::new();
    let mut contains = |index: usize, term: &str| {
        arguments.push(term.to_owned());
        format!("strpos(lower({}), lower(?)) > 0", values::shown_text(&alias(index), columns[index].class))
    };
    let mut clauses = Vec::new();
    for (name, term) in &settings.filters {
        clauses.push(contains(find(name).ok_or(Issue::Failed)?, term));
    }
    if !settings.search.is_empty() {
        if columns.is_empty() {
            return Err(Issue::Failed);
        }
        let matches: Vec<String> = (0..columns.len()).map(|index| contains(index, settings.search)).collect();
        clauses.push(format!("({})", matches.join(" OR ")));
    }
    let filter = if clauses.is_empty() { String::new() } else { format!(" WHERE {}", clauses.join(" AND ")) };
    let ordering = if ordering.is_empty() { String::new() } else { format!(" ORDER BY {}", ordering.join(", ")) };
    let source = format!("(SELECT *{} FROM {}) AS dataflect_rows({})", if rowid { ", rowid" } else { "" }, qualified(object), alias_list(columns.len(), rowid));
    Ok((format!("SELECT {} FROM {source}{filter}{ordering}", select_list(columns, visible)), arguments))
}

/// The relation must be listed with the kind asked for; its select for the grid's settings with its arguments, and
/// its columns.
fn relation_select(session: &Session, object: &Object, settings: &browse::Settings<'_>, visible: usize) -> Result<(String, Vec<String>, Vec<Column>), Issue> {
    if listed(session, object)?.as_ref() != Some(object) {
        return Err(Issue::Failed);
    }
    let columns = columns_of(session, &format!("SELECT * FROM {}", qualified(object)), &[])?;
    // A table's own column named `rowid` (in any case: DuckDB's names ignore case) hides the row id.
    let rowid = object.kind == "table" && !columns.iter().any(|column| column.name.eq_ignore_ascii_case("rowid"));
    let (sql, arguments) = data_query(object, &columns, rowid, settings, visible)?;
    Ok((sql, arguments, columns))
}

fn valid_object(object: &Object) -> bool {
    matches!(object.kind.as_str(), "table" | "view") && browse::valid_catalog_identifier(&object.schema) && browse::valid_catalog_identifier(&object.name)
}

/// Read up to `limit` rows of `sql` into a grid of the first [`crate::postgres::COLUMN_LIMIT`] of `columns`, keeping
/// the encoded grid within `byte_limit` when there is one.
fn collect_grid(session: &Session, sql: &str, arguments: &[Option<&str>], columns: &[Column], limit: usize, byte_limit: Option<usize>) -> Result<Grid, Issue> {
    use crate::postgres::COLUMN_LIMIT;
    let visible = columns.len().min(COLUMN_LIMIT);
    let mut grid = Grid {
        columns: columns[..visible].iter().map(|column| column.name.clone()).collect(),
        rows: Vec::new(),
        more_rows: false,
        hidden_columns: columns.len() - visible,
    };
    let mut remaining = match byte_limit {
        Some(limit) => Some(limit.checked_sub(crate::json::go_encoded_len(&grid)).ok_or(Issue::Failed)?),
        None => None,
    };
    let mut statement = session.conn.prepare(sql).map_err(|error| statement_issue(&error))?;
    let mut rows = statement.query(duckdb::params_from_iter(arguments)).map_err(|error| statement_issue(&error))?;
    while let Some(row) = rows.next().map_err(|error| statement_issue(&error))? {
        if grid.rows.len() == limit {
            grid.more_rows = true;
            break;
        }
        let cells = (0..visible)
            .map(|index| row.get_ref(index).map_err(|_| Issue::Failed).and_then(|value| values::cell(value).map_err(|()| Issue::Failed)))
            .collect::<Result<Vec<_>, Issue>>()?;
        if let Some(remaining) = remaining.as_mut() {
            let cost = crate::json::go_encoded_len(&cells) + usize::from(!grid.rows.is_empty());
            if cost > *remaining {
                grid.more_rows = true;
                break;
            }
            *remaining -= cost;
        }
        grid.rows.push(cells);
    }
    Ok(grid)
}

/// `open-object`: a page of a table or view, with the grid's filters, sorts and search, by page number.
pub async fn open_object(source: &Source, object: &Object, browse: Option<&Browse>) -> Result<Grid, Issue> {
    let settings = browse::settings(browse)?.without_cursor()?;
    if !valid_object(object) {
        return Err(Issue::Failed);
    }
    let (object, filters, sorts, search, page) = owned_settings(object, &settings);
    file::run(source, DEFAULT_OPERATION_TIMEOUT, move |session| {
        let settings = borrowed_settings(&filters, &sorts, &search, page);
        let (sql, arguments, columns) = relation_select(session, &object, &settings, crate::postgres::COLUMN_LIMIT)?;
        let sql = format!("{sql} LIMIT {} OFFSET {}", browse::PAGE_SIZE + 1, page * browse::PAGE_SIZE as u64);
        let arguments: Vec<Option<&str>> = arguments.iter().map(|argument| Some(argument.as_str())).collect();
        collect_grid(session, &sql, &arguments, &columns, browse::PAGE_SIZE, None)
    })
    .await
}

type OwnedSettings = (Object, Vec<(String, String)>, Vec<(String, bool)>, String, u64);

/// The grid's settings owned, for the DuckDB thread.
fn owned_settings(object: &Object, settings: &browse::Settings<'_>) -> OwnedSettings {
    (
        object.clone(),
        settings.filters.iter().map(|(column, term)| ((*column).to_owned(), (*term).to_owned())).collect(),
        settings.sorts.iter().map(|(column, descending)| ((*column).to_owned(), *descending)).collect(),
        settings.search.to_owned(),
        settings.page,
    )
}

fn borrowed_settings<'a>(filters: &'a [(String, String)], sorts: &'a [(String, bool)], search: &'a str, page: u64) -> browse::Settings<'a> {
    browse::Settings {
        filters: filters.iter().map(|(column, term)| (column.as_str(), term.as_str())).collect(),
        sorts: sorts.iter().map(|(column, descending)| (column.as_str(), *descending)).collect(),
        page,
        search,
        after: None,
        time: None,
    }
}

/// The statement up to its terminating `;`, and whether its parentheses balance outside quotes and comments. The
/// statement already passed the read-only check, so at most comments follow the `;`; the lexing is the check's.
fn statement_body(sql: &str) -> Option<&str> {
    use crate::sql_check::{dollar_quote_delimiter, escape_string_end, find, keyword_char, line_comment, nested_comment_end, quoted_end};
    let text = sql.as_bytes();
    let mut depth = 0i64;
    let mut index = 0;
    let mut end = text.len();
    while index < text.len() {
        let rest = &text[index..];
        let char = text[index];
        if line_comment(rest, true) {
            index = rest.iter().position(|&byte| byte == b'\r' || byte == b'\n').map_or(text.len(), |newline| index + newline + 1);
        } else if rest.starts_with(b"/*") {
            index += nested_comment_end(rest)?;
        } else if char == b'$' {
            let delimiter = dollar_quote_delimiter(rest);
            if delimiter == 0 {
                index += 1;
                continue;
            }
            index += delimiter * 2 + find(&rest[delimiter..], &rest[..delimiter])?;
        } else if char == b'\'' || char == b'"' {
            index = quoted_end(text, index, char, false)?;
        } else if keyword_char(char) {
            let start = index;
            while index < text.len() && (keyword_char(text[index]) || text[index] == b'$') {
                index += 1;
            }
            if text[start..index].eq_ignore_ascii_case(b"E") && text.get(index) == Some(&b'\'') {
                index = escape_string_end(text, index)?;
            }
        } else {
            match char {
                b'(' => depth += 1,
                b')' => depth -= 1,
                b';' => {
                    end = index;
                    break;
                }
                _ => {}
            }
            if depth < 0 {
                return None;
            }
            index += 1;
        }
    }
    (depth == 0).then(|| sql[..end].trim_end())
}

/// A user's statement bound to its parameters and checked: the body to run as a subquery, its arguments, and the
/// parameter names it needs.
struct Checked {
    body: String,
    arguments: Vec<Option<String>>,
    required: Vec<String>,
}

fn check_statement(sql: &str, values: Option<&BTreeMap<String, Parameter>>, plan: bool) -> Result<Checked, Issue> {
    let sites = if sql.contains("{{") { parameters::sites_in(sql, DIALECT).map_err(|_| Issue::Failed)? } else { Vec::new() };
    // The shared binder checks names, counts, sizes and each value's text for its kind; `$N` markers carry the values,
    // which DuckDB binds itself, never as text in the statement.
    let bound = parameters::bind(sql, &sites, values).map_err(|()| Issue::Failed)?;
    let allowed = if plan { crate::sql_check::explain_allowed_in(&bound.sql, DIALECT) } else { crate::sql_check::bound_allowed_in(&bound.sql, DIALECT) };
    if !allowed {
        return Err(Issue::Failed);
    }
    let body = statement_body(&bound.sql).filter(|body| !body.is_empty()).ok_or(Issue::SyntaxError)?;
    Ok(Checked { body: body.to_owned(), arguments: bound.arguments, required: bound.required })
}

/// `query` and `explain`: one read-only statement with its parameters, as a grid of at most 200 rows. A plan is
/// DuckDB's text plan, one line per row.
pub async fn run_query(source: &Source, request: &QueryText<'_>, plan: bool) -> Result<Answer, Issue> {
    use crate::postgres::{MAX_SQL_BYTES, QUERY_GRID_BYTES, QUERY_ROW_LIMIT};
    let sql = request.sql;
    // The app sends only the statement to run.
    if sql.trim().is_empty() || sql.len() > MAX_SQL_BYTES || request.cursor.is_some() || request.span.is_some() {
        return Err(Issue::Failed);
    }
    let checked = check_statement(sql, request.parameters, plan)?;
    if request.parameters.is_none() && !checked.required.is_empty() {
        return Ok(Answer::Required { names: checked.required, span: None });
    }
    file::run(source, DEFAULT_OPERATION_TIMEOUT, move |session| {
        let arguments: Vec<Option<&str>> = checked.arguments.iter().map(Option::as_deref).collect();
        let started = std::time::Instant::now();
        let grid = if plan {
            explain(session, &checked.body, &arguments)?
        } else {
            let columns = columns_of(session, &checked.body, &arguments)?;
            let sql = format!(
                "SELECT {} FROM (\n{}\n) AS dataflect_rows({}) LIMIT {}",
                select_list(&columns, crate::postgres::COLUMN_LIMIT),
                checked.body,
                alias_list(columns.len(), false),
                QUERY_ROW_LIMIT + 1
            );
            collect_grid(session, &sql, &arguments, &columns, QUERY_ROW_LIMIT, Some(QUERY_GRID_BYTES))?
        };
        Ok(Answer::Preview { grid, elapsed_ms: started.elapsed().as_millis(), span: None })
    })
    .await
}

/// DuckDB's text plan of a statement, one line per row in an `explain` column, so no line is cut as a long cell
/// would be.
fn explain(session: &Session, body: &str, arguments: &[Option<&str>]) -> Result<Grid, Issue> {
    let mut statement = session.conn.prepare(&format!("EXPLAIN {body}")).map_err(|error| statement_issue(&error))?;
    let mut rows = statement.query(duckdb::params_from_iter(arguments)).map_err(|error| statement_issue(&error))?;
    // Rows of a plan kind and its text; the physical plan is the one row of an ordinary EXPLAIN.
    let mut plans = Vec::new();
    while let Some(row) = rows.next().map_err(|error| statement_issue(&error))? {
        match row.get_ref(1).map_err(|_| Issue::Failed)? {
            ValueRef::Text(text) => plans.push(String::from_utf8(text.to_vec()).map_err(|_| Issue::Failed)?),
            _ => return Err(Issue::Failed),
        }
    }
    let mut grid = Grid { columns: vec!["explain".into()], rows: Vec::new(), more_rows: false, hidden_columns: 0 };
    for line in plans.iter().flat_map(|plan| plan.lines()) {
        if grid.rows.len() == crate::postgres::QUERY_ROW_LIMIT {
            grid.more_rows = true;
            break;
        }
        grid.rows.push(vec![crate::values::bounded_text(line.as_bytes())]);
    }
    Ok(grid)
}

/// The kind of a DuckDB constraint as the app names constraint kinds.
fn constraint_kind(kind: &str) -> Option<&'static str> {
    match kind {
        "PRIMARY KEY" => Some("Primary key"),
        "UNIQUE" => Some("Unique"),
        "FOREIGN KEY" => Some("Foreign key"),
        "CHECK" => Some("Check"),
        "NOT NULL" => Some("Not null"),
        _ => None,
    }
}

/// `relation-structure`: the columns with their types, defaults and primary-key positions, the constraints and the
/// indexes of a table, and the query of a view.
pub async fn relation_structure(source: &Source, object: &Object) -> Result<Structure, Issue> {
    use crate::structure::{ROW_LIMIT, TEXT_BYTES, VIEW_BYTES};
    if !valid_object(object) {
        return Err(Issue::Failed);
    }
    let object = object.clone();
    file::run(source, DEFAULT_OPERATION_TIMEOUT, move |session| {
        if listed(session, &object)?.as_ref() != Some(&object) {
            return Err(Issue::Failed);
        }
        let scope = [object.schema.as_str(), object.name.as_str()];
        let (rows, more) = text_rows(
            session,
            &format!(
                "SELECT c.column_name, c.data_type, CAST(c.is_nullable AS VARCHAR), c.column_default, CAST(coalesce(i.is_generated = 'ALWAYS', false) AS VARCHAR)
				FROM duckdb_columns() AS c
				LEFT JOIN information_schema.columns AS i ON i.table_catalog = c.database_name AND i.table_schema = c.schema_name AND i.table_name = c.table_name AND i.column_name = c.column_name
				WHERE c.database_name = current_database() AND c.schema_name = ? AND c.table_name = ? ORDER BY c.column_index LIMIT {}",
                ROW_LIMIT + 1
            ),
            &scope,
            ROW_LIMIT,
        )?;
        let (keys, _) = text_rows(
            session,
            "SELECT name, CAST(position AS VARCHAR) FROM (
				SELECT unnest(constraint_column_names) AS name, generate_subscripts(constraint_column_names, 1) AS position
				FROM duckdb_constraints() WHERE database_name = current_database() AND schema_name = ? AND table_name = ? AND constraint_type = 'PRIMARY KEY'
			) ORDER BY position",
            &scope,
            ROW_LIMIT,
        )?;
        let mut columns = Vec::new();
        let mut clipped = false;
        for row in rows {
            let Ok([Some(name), Some(data_type), Some(nullable), default, Some(generated)]) = <[Option<String>; 5]>::try_from(row) else { return Err(Issue::Failed) };
            if name.is_empty() || data_type.is_empty() {
                return Err(Issue::Failed);
            }
            let data_type = clip(data_type, TEXT_BYTES);
            clipped |= data_type.truncated;
            let primary_key = keys.iter().find(|key| key.first().cloned().flatten().as_deref() == Some(name.as_str())).and_then(|key| key.get(1).cloned().flatten()?.parse::<i64>().ok()).unwrap_or(0);
            columns.push(StructureColumn {
                name,
                data_type: data_type.text,
                nullable: nullable == "true",
                default: default.map(|default| clip(default, TEXT_BYTES)),
                primary_key,
                identity: false,
                generated: generated == "true",
                hidden: false,
            });
        }
        let mut structure = Structure {
            relation: object.clone(),
            columns,
            constraints: Vec::new(),
            indexes: Vec::new(),
            definition: None,
            columns_truncated: more || clipped,
            constraints_truncated: false,
            indexes_truncated: false,
            timescale: None,
            clickhouse: None,
            redis: None,
            mongodb: None,
        };
        if object.kind == "table" {
            let (rows, more) = text_rows(
                session,
                &format!(
                    "SELECT constraint_name, constraint_type, constraint_text FROM duckdb_constraints()
					WHERE database_name = current_database() AND schema_name = ? AND table_name = ? ORDER BY constraint_name, constraint_index LIMIT {}",
                    ROW_LIMIT + 1
                ),
                &scope,
                ROW_LIMIT,
            )?;
            structure.constraints_truncated = more;
            for row in rows {
                let Ok([Some(name), Some(kind), Some(definition)]) = <[Option<String>; 3]>::try_from(row) else { return Err(Issue::Failed) };
                let Some(kind) = constraint_kind(&kind) else { continue };
                structure.constraints.push(Constraint { name, kind: kind.into(), definition: clip(definition, TEXT_BYTES) });
            }
            let (rows, more) = text_rows(
                session,
                &format!(
                    "SELECT index_name, CAST(is_unique AS VARCHAR), CAST(position AS VARCHAR), expression FROM (
						SELECT index_name, is_unique, unnest(CAST(expressions AS VARCHAR[])) AS expression, generate_subscripts(CAST(expressions AS VARCHAR[]), 1) AS position
						FROM duckdb_indexes() WHERE database_name = current_database() AND schema_name = ? AND table_name = ?
					) ORDER BY index_name, position LIMIT {}",
                    ROW_LIMIT + 1
                ),
                &scope,
                ROW_LIMIT,
            )?;
            structure.indexes_truncated = more;
            for row in rows {
                let Ok([Some(name), Some(unique), Some(position), Some(expression)]) = <[Option<String>; 4]>::try_from(row) else { return Err(Issue::Failed) };
                structure.indexes.push(IndexPart {
                    name,
                    kind: if unique == "true" { "Unique" } else { "Index" }.into(),
                    method: "ART".into(),
                    position: position.parse().map_err(|_| Issue::Failed)?,
                    key_part: clip(expression, TEXT_BYTES),
                    details: String::new(),
                    predicate: None,
                });
            }
        } else {
            let (rows, _) = text_rows(
                session,
                "SELECT sql FROM duckdb_views() WHERE database_name = current_database() AND schema_name = ? AND view_name = ? AND NOT internal AND NOT temporary",
                &scope,
                1,
            )?;
            structure.definition = rows.into_iter().next().and_then(|row| row.into_iter().next().flatten()).map(|sql| clip(sql, VIEW_BYTES));
        }
        Ok(structure)
    })
    .await
}

/// `sql-catalog`: the columns of every table and view, the selected relation's first, then one ordinal position
/// across all relations at a time. Unqualified names resolve in `main`, so its relations are marked visible.
pub async fn sql_catalog(source: &Source, priority: &Object) -> Result<crate::sql_catalog::Catalog, Issue> {
    use crate::sql_catalog::{BUDGET, COLUMN_LIMIT};
    let (schema, name) = crate::sql_catalog::priority(priority);
    let (schema, name) = (schema.to_owned(), name.to_owned());
    let sql = format!(
        "SELECT c.schema_name, c.table_name, c.column_name, CAST(c.schema_name = '{DEFAULT_SCHEMA}' AS VARCHAR)
		FROM duckdb_columns() AS c JOIN ({OBJECT_LIST}) AS l ON l.object_schema = c.schema_name AND l.object_name = c.table_name
		WHERE c.database_name = current_database()
		ORDER BY (c.schema_name = ? AND c.table_name = ?) DESC, c.column_index, c.schema_name, c.table_name LIMIT {}",
        COLUMN_LIMIT + 1
    );
    file::run(source, BUDGET, move |session| {
        let (rows, _) = text_rows(session, &sql, &[&schema, &name], COLUMN_LIMIT + 1)?;
        let rows = rows
            .into_iter()
            .filter_map(|row| match <[Option<String>; 4]>::try_from(row) {
                Ok([Some(schema), Some(name), Some(column), Some(visible)]) => (browse::valid_catalog_identifier(&schema)
                    && browse::valid_catalog_identifier(&name))
                .then(|| Ok((schema, name, column, visible == "true"))),
                _ => Some(Err(Issue::Failed)),
            })
            .collect::<Result<Vec<crate::sql_catalog::Row>, Issue>>()?;
        Ok(crate::sql_catalog::collect(rows))
    })
    .await
}

/// One message from the DuckDB thread of an export: encoded bytes of the file, in order.
type Chunk = Vec<u8>;

/// `native-export-csv` and `native-export-jsonl`: the rows of a query with its parameters, or of a relation with
/// the grid's filters, sorts and search, at most [`export::MAX_ROWS`].
pub async fn export(source: &Source, format: Format, rows: Rows<'_>) -> Result<(), export::Exit> {
    enum Work {
        Query(Checked),
        Relation(OwnedSettings),
    }
    let work = match &rows {
        Rows::Query { sql, parameters } => {
            if !export::sql_size_valid(sql) {
                return Err(export::Exit::Failure);
            }
            let checked = check_statement(sql, *parameters, false)?;
            if !checked.required.is_empty() && parameters.is_none() {
                return Err(export::Exit::Failure);
            }
            Work::Query(checked)
        }
        Rows::Relation { object, browse } => {
            if !valid_object(object) {
                return Err(export::Exit::Failure);
            }
            let settings = browse::settings(*browse)?.without_cursor()?;
            if settings.page != 0 {
                return Err(export::Exit::Failure);
            }
            Work::Relation(owned_settings(object, &settings))
        }
    };
    let (sender, mut receiver) = tokio::sync::mpsc::channel::<Chunk>(16);
    let mut frames = Frames::default();
    let produce = file::run(source, export::BUDGET, move |session| {
        let (sql, arguments, columns) = match &work {
            Work::Query(checked) => {
                let arguments: Vec<Option<&str>> = checked.arguments.iter().map(Option::as_deref).collect();
                let columns = columns_of(session, &checked.body, &arguments)?;
                if columns.len() > export::MAX_FIELDS {
                    return Err(Issue::Failed);
                }
                let sql = format!(
                    "SELECT {} FROM (\n{}\n) AS dataflect_rows({}) LIMIT {}",
                    select_list(&columns, columns.len()),
                    checked.body,
                    alias_list(columns.len(), false),
                    export::MAX_ROWS + 1
                );
                (sql, checked.arguments.clone(), columns)
            }
            Work::Relation((object, filters, sorts, search, page)) => {
                let settings = borrowed_settings(filters, sorts, search, *page);
                let (sql, arguments, columns) = relation_select(session, object, &settings, export::MAX_FIELDS)?;
                if columns.is_empty() || columns.len() > export::MAX_FIELDS {
                    return Err(Issue::Failed);
                }
                (format!("{sql} LIMIT {}", export::MAX_ROWS + 1), arguments.into_iter().map(Some).collect(), columns)
            }
        };
        let arguments: Vec<Option<&str>> = arguments.iter().map(Option::as_deref).collect();
        stream(session, &sql, &arguments, &columns, format, &sender)
    });
    // Write chunks as they come until the DuckDB thread is done. A stopped or failed read (`run` returns after its
    // grace even if DuckDB has not) ends the export without waiting for the thread; a failed write closes the channel,
    // so the thread's next send fails and its statement ends.
    let mut produce = std::pin::pin!(produce);
    let mut produced = None;
    let written: Result<(), Issue> = loop {
        tokio::select! {
            result = &mut produce, if produced.is_none() => {
                let failed = result.is_err();
                produced = Some(result);
                if failed {
                    break Ok(());
                }
            }
            chunk = receiver.recv() => match chunk {
                Some(chunk) => {
                    let pushed = match frames.push(&chunk) {
                        Ok(()) => frames.flush(false).await,
                        Err(issue) => Err(issue),
                    };
                    if let Err(issue) = pushed {
                        receiver.close();
                        break Err(issue);
                    }
                }
                // Every chunk is written and the thread has dropped its sender.
                None => break Ok(()),
            },
        }
    };
    written?;
    let count = match produced {
        Some(result) => result?,
        None => produce.await?,
    };
    frames.flush(true).await?;
    Ok(frames.finish(count).await?)
}

/// Write each row of `sql` in `format` to the export's channel; the row count. More rows than an export holds fail it.
fn stream(
    session: &Session,
    sql: &str,
    arguments: &[Option<&str>],
    columns: &[Column],
    format: Format,
    sender: &tokio::sync::mpsc::Sender<Chunk>,
) -> Result<u32, Issue> {
    let send = |chunk: Chunk| sender.blocking_send(chunk).map_err(|_| Issue::Failed);
    let keys = match format {
        Format::Csv => {
            let mut header = Vec::with_capacity(columns.len());
            for column in columns {
                if column.name.contains('\0') {
                    return Err(Issue::Failed);
                }
                header.push(if export::formula(&column.name) { format!("'{}", column.name) } else { column.name.clone() });
            }
            send(export::csv_record(&header))?;
            Vec::new()
        }
        Format::Jsonl => columns
            .iter()
            .map(|column| Ok(format!("{}:", crate::json::go_encode(&column.name).map_err(|_| Issue::Failed)?)))
            .collect::<Result<Vec<_>, Issue>>()?,
    };
    let mut statement = session.conn.prepare(sql).map_err(|error| statement_issue(&error))?;
    let mut rows = statement.query(duckdb::params_from_iter(arguments)).map_err(|error| statement_issue(&error))?;
    let mut count = 0;
    while let Some(row) = rows.next().map_err(|error| statement_issue(&error))? {
        if count == export::MAX_ROWS {
            return Err(Issue::Failed);
        }
        let mut line = String::new();
        let mut cells = Vec::with_capacity(columns.len());
        for (index, column) in columns.iter().enumerate() {
            let value = values::exported(row.get_ref(index).map_err(|_| Issue::Failed)?, column.class).map_err(|()| Issue::Failed)?;
            match format {
                Format::Csv => cells.push(csv_cell(&value)?),
                Format::Jsonl => {
                    line.push(if index == 0 { '{' } else { ',' });
                    line.push_str(&keys[index]);
                    json_value(&mut line, &value)?;
                }
            }
        }
        match format {
            Format::Csv => send(export::csv_record(&cells))?,
            Format::Jsonl => {
                if columns.is_empty() {
                    line.push('{');
                }
                line.push_str("}\n");
                send(line.into_bytes())?;
            }
        }
        count += 1;
    }
    Ok(count)
}

/// A CSV cell in the export dialect (`\N` for NULL), protected from spreadsheet formulas. Bytes have no CSV form, as
/// PostgreSQL's `bytea` has none.
fn csv_cell(value: &Exported<'_>) -> Result<String, Issue> {
    match value {
        Exported::Null => Ok("\\N".to_owned()),
        Exported::Bool(value) => export::csv_text(if *value { "true" } else { "false" }),
        Exported::Number(text) => export::csv_text(text),
        Exported::Text(text) if export::formula(text) => export::csv_text(&format!("'{text}")),
        Exported::Text(text) => export::csv_text(text),
        Exported::Binary(_) => Err(Issue::Failed),
    }
}

/// A JSON Lines value: numbers with their exact digits, text as a string, bytes as `$binary`.
fn json_value(line: &mut String, value: &Exported<'_>) -> Result<(), Issue> {
    match value {
        Exported::Null => line.push_str("null"),
        Exported::Bool(value) => line.push_str(if *value { "true" } else { "false" }),
        Exported::Number(text) => line.push_str(text),
        Exported::Text(text) => line.push_str(&crate::json::go_encode(text).map_err(|_| Issue::Failed)?),
        Exported::Binary(bytes) => {
            use base64::Engine;
            line.push_str("{\"$binary\":\"");
            line.push_str(&base64::engine::general_purpose::STANDARD.encode(bytes));
            line.push_str("\"}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statements_end_at_their_semicolon() {
        assert_eq!(statement_body("SELECT 1"), Some("SELECT 1"));
        assert_eq!(statement_body("SELECT 1; -- done\n/* really */"), Some("SELECT 1"));
        assert_eq!(statement_body("SELECT ';' AS x, \"a;b\" FROM t -- ;\n"), Some("SELECT ';' AS x, \"a;b\" FROM t -- ;"));
        assert_eq!(statement_body("SELECT $$;$$, E'\\';', $1 FROM t;"), Some("SELECT $$;$$, E'\\';', $1 FROM t"));
        assert_eq!(statement_body("SELECT (1 /* ) */)"), Some("SELECT (1 /* ) */)"));
        // Parentheses that would close the driver's own subquery are refused.
        assert_eq!(statement_body("SELECT 1) UNION SELECT (2"), None);
        assert_eq!(statement_body("SELECT (1"), None);
        assert_eq!(statement_body("SELECT 'open"), None);
    }

    #[test]
    fn only_single_reads_pass() {
        for sql in ["SELECT 1", "WITH a AS (SELECT 1) SELECT * FROM a", "VALUES (1)", "SHOW TABLES", "SELECT 1;"] {
            assert!(check_statement(sql, None, false).is_ok(), "{sql}");
        }
        for sql in [
            "SELECT 1; SELECT 2",
            "INSERT INTO t VALUES (1)",
            "COPY t TO 'x.csv'",
            "EXPORT DATABASE 'x'",
            "INSTALL httpfs",
            "LOAD httpfs",
            "ATTACH 'x.duckdb'",
            "SET enable_external_access = true",
            "PRAGMA enable_profiling",
            "CREATE TEMP TABLE t (x INTEGER)",
            "CALL pragma_version()",
            "CHECKPOINT",
            "SELECT 1 INTO t",
            "DESCRIBE t",
            "SELECT 1) UNION (SELECT 2",
        ] {
            assert!(check_statement(sql, None, false).is_err(), "{sql}");
        }
        assert!(check_statement("SELECT 1", None, true).is_ok());
        assert!(check_statement("SHOW TABLES", None, true).is_err());
    }

    #[test]
    fn parameters_are_bound_by_duckdb() {
        let values = BTreeMap::from([
            ("name".to_owned(), Parameter { kind: Some("text".into()), text: Some("it's".into()) }),
            ("id".to_owned(), Parameter { kind: Some("integer".into()), text: Some("007".into()) }),
        ]);
        let checked = check_statement("SELECT * FROM t WHERE n = {{name}} AND id = {{id}};", Some(&values), false).unwrap();
        assert_eq!(checked.body, "SELECT * FROM t WHERE n = $1 AND id = ($2::bigint)");
        assert_eq!(checked.arguments, [Some("it's".to_owned()), Some("7".to_owned())]);
        let names = check_statement("SELECT {{a}}", None, false).unwrap();
        assert_eq!(names.required, ["a"]);
    }

    fn column(name: &str, class: Class) -> Column {
        Column { name: name.into(), class }
    }

    #[test]
    fn pages_follow_the_row_id_or_every_orderable_column() {
        let object = Object { schema: "main".into(), name: "t\"x".into(), kind: "table".into() };
        let columns = [column("id", Class::Exact), column("at", Class::Timestamp), column("l", Class::Nested), column("b", Class::Blob)];
        let plain = browse::settings(None).unwrap();
        let (sql, arguments) = data_query(&object, &columns, true, &plain, 32).unwrap();
        assert!(sql.starts_with("SELECT CAST(\"c1\" AS VARCHAR) AS \"id\", CASE WHEN isfinite(\"c2\")"), "{sql}");
        assert!(sql.ends_with(" FROM (SELECT *, rowid FROM \"main\".\"t\"\"x\") AS dataflect_rows(\"c1\", \"c2\", \"c3\", \"c4\", \"dataflect_rowid\") ORDER BY \"dataflect_rowid\""), "{sql}");
        assert!(sql.contains(", \"c4\" AS \"b\""));
        assert!(arguments.is_empty());
        let (sql, _) = data_query(&object, &columns, false, &plain, 32).unwrap();
        assert!(sql.ends_with("ORDER BY \"c1\", \"c2\", \"c4\""), "{sql}");
        let browse: Browse = serde_json::from_value(
            serde_json::json!({"page": 1, "search": "x", "filters": [{"column": "b", "value": "FF"}], "sorts": [{"column": "at", "descending": true}]}),
        )
        .unwrap();
        let settings = browse::settings(Some(&browse)).unwrap();
        let (sql, arguments) = data_query(&object, &columns, true, &settings, 2).unwrap();
        assert!(sql.contains("WHERE strpos(lower(lower(hex(\"c4\"))), lower(?)) > 0 AND (strpos(lower(CAST(\"c1\" AS VARCHAR)), lower(?)) > 0 OR "), "{sql}");
        assert!(sql.ends_with("ORDER BY \"c2\" DESC, \"dataflect_rowid\""), "{sql}");
        assert!(!sql.contains("AS \"l\""), "only the visible columns are read: {sql}");
        assert_eq!(arguments, ["FF", "x", "x", "x", "x"]);
        for browse in [
            serde_json::json!({"sorts": [{"column": "l", "descending": false}]}),
            serde_json::json!({"sorts": [{"column": "nope", "descending": false}]}),
            serde_json::json!({"filters": [{"column": "nope", "value": "1"}]}),
        ] {
            let browse: Browse = serde_json::from_value(browse).unwrap();
            assert!(data_query(&object, &columns, true, &browse::settings(Some(&browse)).unwrap(), 32).is_err());
        }
    }

    #[test]
    fn searches_follow_the_cursor() {
        let search = ObjectSearch {
            query: "Item".into(),
            schema: Some("main".into()),
            after: Some(Object { schema: "main".into(), name: "a".into(), kind: "table".into() }),
        };
        let (sql, arguments) = search_sql(&search).unwrap();
        assert!(sql.contains("WHERE object_schema = ? AND (strpos(lower(object_schema || '.' || object_name), lower(?)) > 0 OR strpos(object_kind, lower(?)) > 0) AND (object_schema > ? OR object_schema = ? AND object_name > ?) ORDER BY object_schema, object_name LIMIT 101"), "{sql}");
        assert_eq!(arguments, ["main", "Item", "Item", "main", "main", "a"]);
        let other = ObjectSearch { schema: Some("other".into()), ..search };
        assert!(search_sql(&other).is_err());
    }

    #[test]
    fn identifiers_are_quoted() {
        assert_eq!(quote("a\"b"), "\"a\"\"b\"");
        assert_eq!(constraint_kind("PRIMARY KEY"), Some("Primary key"));
        assert_eq!(constraint_kind("EXCLUSION"), None);
    }
}
