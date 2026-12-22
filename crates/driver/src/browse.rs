//! The PostgreSQL object list and opening an object (`listObjects` in `schema.go`, `browse` in `browse.go`,
//! `applyRemoteBrowse` in `remote_browse.go`).

use serde::{Deserialize, Serialize};

use crate::issue::Issue;
use crate::postgres::{self, DEFAULT_OPERATION_TIMEOUT, Grid, session_issue};
use crate::source::Source;

/// The most objects one list returns (`objectLimit`).
pub(crate) const OBJECT_LIMIT: usize = 1000;
/// Rows in one page of an opened object (`pageSize`).
pub(crate) const PAGE_SIZE: usize = 50;
/// The last page an opened object can show (`maxBrowsePage`).
pub(crate) const MAX_PAGE: u64 = 1_000_000;
/// The longest time a cursor may carry, in bytes.
const CURSOR_TIME_LIMIT: usize = 128;
/// Row filters and sort columns per request (`dataFilterLimit`, `dataSortLimit`).
const FILTER_LIMIT: usize = 5;
pub(crate) const SORT_LIMIT: usize = 5;
/// The longest filter or search value, in bytes (`dataFilterTermLimit`).
const TERM_LIMIT: usize = 256;
/// The longest column name a browse request may name (`sqlIdentifierLimit`).
const IDENTIFIER_LIMIT: usize = 512;

/// The object list as a relation (`objectListSource`), for PostgreSQL or CockroachDB.
fn object_list_source(cockroach: bool) -> std::borrow::Cow<'static, str> {
    if cockroach { crate::cockroach::object_list_source().into() } else { crate::catalog_sql::OBJECT_LIST_SOURCE.into() }
}

/// Relations TimescaleDB keeps for itself, left out of the object list and search when the extension is installed:
/// everything in a schema the extension owns, and chunks and compressed chunks in a hypertable's chunk schema. The
/// catalog is read through `to_jsonb` because its columns change between TimescaleDB releases; a missing column hides
/// nothing rather than failing the list. Chunks can still be opened by name. The schema snapshot uses the same two
/// parts.
///
/// Not a schema the TimescaleDB extension owns (namespace `n`).
pub(crate) const TIMESCALE_SCHEMA: &str = "NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d
		JOIN pg_catalog.pg_extension e ON e.oid=d.refobjid AND e.extname='timescaledb'
		WHERE d.classid='pg_catalog.pg_namespace'::pg_catalog.regclass AND d.objid=n.oid
		AND d.refclassid='pg_catalog.pg_extension'::pg_catalog.regclass AND d.deptype='e')";

/// Not a chunk or compressed chunk of a hypertable (relation `c` in namespace `n`).
pub(crate) const TIMESCALE_CHUNK: &str = "NOT EXISTS (SELECT 1 FROM _timescaledb_catalog.hypertable h
		WHERE pg_catalog.to_jsonb(h)->>'associated_schema_name'=n.nspname
		AND pg_catalog.starts_with(c.relname::text,(pg_catalog.to_jsonb(h)->>'associated_table_prefix')||'_')
		AND c.relname::text ~ '_chunk(_compressed)?$')";

/// The object list as a relation, without TimescaleDB's own relations when the extension is in the database, and
/// whether they were left out. CockroachDB has no TimescaleDB, so its list never asks.
pub(crate) async fn listed_source(client: &tokio_postgres::Client, cockroach: bool) -> Result<(std::borrow::Cow<'static, str>, bool), Issue> {
    if cockroach {
        return Ok((object_list_source(true), false));
    }
    let (rows, _) = text_rows(client, "SELECT 1 FROM pg_catalog.pg_extension WHERE extname='timescaledb'", &[], 1).await?;
    Ok(if rows.is_empty() {
        (object_list_source(false), false)
    } else {
        (format!("{} AND {TIMESCALE_SCHEMA}\n\tAND {TIMESCALE_CHUNK}", object_list_source(false)).into(), true)
    })
}

/// A catalog object (`object`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Object {
    pub schema: String,
    pub name: String,
    pub kind: String,
}

/// Paging, filters, sorting and search for an opened object (`remoteBrowse`).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Browse {
    pub(crate) filters: Vec<BrowseFilter>,
    pub(crate) sorts: Vec<BrowseSort>,
    pub(crate) page: i64,
    pub(crate) search: String,
    /// Where the next page of a hypertable opened newest first starts: the `next` of the page before. The Go driver
    /// had no such field.
    pub(crate) after: Option<Cursor>,
}

/// A place in a hypertable read newest first: the time of the last row shown, as the server writes it, and how many
/// rows with exactly that time were shown so far. The time column is not unique, so the next page starts at that
/// time and skips those rows rather than reading only older ones.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Cursor {
    pub(crate) time: String,
    pub(crate) skip: u64,
}

/// How a hypertable opened without sorts was read: newest first by its time column, with where the next page starts.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct TimeOrder {
    pub(crate) column: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) next: Option<Cursor>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BrowseFilter {
    #[serde(default)]
    pub(crate) column: String,
    #[serde(default)]
    pub(crate) value: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BrowseSort {
    #[serde(default)]
    pub(crate) column: String,
    #[serde(default)]
    pub(crate) descending: bool,
}

/// An identifier quoted for PostgreSQL (`quote`).
fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// A schema-qualified relation name (`qualified`).
fn qualified(object: &Object) -> String {
    if object.schema.is_empty() { quote(&object.name) } else { format!("{}.{}", quote(&object.schema), quote(&object.name)) }
}

/// Rows of a catalog query read as text, at most `limit` of them, with whether there were more (`readObjects`).
pub(crate) async fn text_rows(client: &tokio_postgres::Client, sql: &str, params: &[&str], limit: usize) -> Result<(Vec<Vec<Option<String>>>, bool), Issue> {
    let statement = client.prepare(sql).await.map_err(session_issue)?;
    let formats = vec![0; statement.columns().len()];
    let stream = client.query_raw_with_result_formats(&statement, params, &formats).await.map_err(session_issue)?;
    let mut stream = std::pin::pin!(stream);
    let mut rows = Vec::new();
    while let Some(row) = std::future::poll_fn(|context| futures_util::Stream::poll_next(stream.as_mut(), context)).await {
        let row = row.map_err(session_issue)?;
        if rows.len() == limit {
            // The Go driver returns here and closes the rows without looking at what follows.
            return Ok((rows, true));
        }
        let cells = (0..row.len())
            .map(|index| {
                let raw: postgres::Raw = row.try_get(index).map_err(session_issue)?;
                Ok(raw.0.map(|bytes| String::from_utf8_lossy(bytes).into_owned()))
            })
            .collect::<Result<Vec<_>, Issue>>()?;
        rows.push(cells);
    }
    Ok((rows, false))
}

/// Objects from rows of schema, name and kind.
pub(crate) fn objects(rows: Vec<Vec<Option<String>>>) -> Result<Vec<Object>, Issue> {
    rows.into_iter()
        .map(|row| match <[Option<String>; 3]>::try_from(row) {
            Ok([Some(schema), Some(name), Some(kind)]) => Ok(Object { schema, name, kind }),
            _ => Err(Issue::Failed),
        })
        .collect()
}

/// `objects`: the relations the user can read, by schema and name, and whether there are more than the list holds.
pub async fn list_objects(source: &Source) -> Result<(Vec<Object>, bool, Vec<TimescaleObject>), Issue> {
    postgres::with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| {
        let (listed, timescale) = listed_source(&session.client, source.is_cockroach()).await?;
        let sql = format!("{listed} ORDER BY object_schema, object_name LIMIT {}", OBJECT_LIMIT + 1);
        let (rows, more) = text_rows(&session.client, &sql, &[], OBJECT_LIMIT).await?;
        let objects = objects(rows)?;
        let timescale = if timescale { timescale_objects(&session.client, &objects).await } else { Vec::new() };
        Ok((objects, more, timescale))
    })
    .await
}

/// A listed object TimescaleDB manages: a `hypertable` (kind `table`) or a `continuous aggregate` (kind `view`).
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct TimescaleObject {
    pub(crate) schema: String,
    pub(crate) name: String,
    pub(crate) role: &'static str,
}

/// Which listed objects are hypertables or continuous aggregates, for the object tree. A server that refuses the
/// lookup marks none; the list itself is not affected. Runs outside a transaction, so a failure leaves the session
/// usable.
async fn timescale_objects(client: &tokio_postgres::Client, objects: &[Object]) -> Vec<TimescaleObject> {
    let sql = "SELECT hypertable_schema, hypertable_name, 'hypertable' FROM timescaledb_information.hypertables
		UNION ALL SELECT view_schema, view_name, 'continuous aggregate' FROM timescaledb_information.continuous_aggregates";
    let Ok((rows, _)) = text_rows(client, sql, &[], 2 * OBJECT_LIMIT).await else { return Vec::new() };
    let mut found = Vec::new();
    for row in rows {
        let (Some(Some(schema)), Some(Some(name)), Some(Some(role))) = (row.first(), row.get(1), row.get(2)) else { continue };
        let (role, kind) = if role == "hypertable" { ("hypertable", "table") } else { ("continuous aggregate", "view") };
        if objects.iter().any(|object| object.schema == *schema && object.name == *name && object.kind == kind) {
            found.push(TimescaleObject { schema: schema.clone(), name: name.clone(), role });
        }
    }
    found.sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
    found
}

/// Objects per search page (`objectSearchPageSize`).
pub(crate) const SEARCH_PAGE: usize = 100;
/// The longest search text (`objectSearchQueryLimit`).
const SEARCH_QUERY_LIMIT: usize = 1024;

/// An object search (`objectSearch`).
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct ObjectSearch {
    pub(crate) query: String,
    pub(crate) schema: Option<String>,
    pub(crate) after: Option<Object>,
}

/// A name the catalog accepts (`validCatalogIdentifier`): no control or format characters, nor line or paragraph
/// separators.
pub(crate) fn valid_catalog_identifier(name: &str) -> bool {
    !name.is_empty() && name.len() <= IDENTIFIER_LIMIT && !name.chars().any(refused_character)
}

/// Go's `unicode.IsControl` or `unicode.In(r, unicode.Cf, unicode.Zl, unicode.Zp)`, generated from the tables of Go
/// 1.27 (Unicode 17.0.0), with which the Go driver was last built.
pub(crate) fn refused_character(char: char) -> bool {
    const RANGES: &[(u32, u32)] = &[
        (0x0, 0x1F),
        (0x7F, 0x9F),
        (0xAD, 0xAD),
        (0x600, 0x605),
        (0x61C, 0x61C),
        (0x6DD, 0x6DD),
        (0x70F, 0x70F),
        (0x890, 0x891),
        (0x8E2, 0x8E2),
        (0x180E, 0x180E),
        (0x200B, 0x200F),
        (0x2028, 0x202E),
        (0x2060, 0x2064),
        (0x2066, 0x206F),
        (0xFEFF, 0xFEFF),
        (0xFFF9, 0xFFFB),
        (0x110BD, 0x110BD),
        (0x110CD, 0x110CD),
        (0x13430, 0x1343F),
        (0x1BCA0, 0x1BCA3),
        (0x1D173, 0x1D17A),
        (0xE0001, 0xE0001),
        (0xE0020, 0xE007F),
    ];
    let code = u32::from(char);
    RANGES.iter().any(|&(start, end)| (start..=end).contains(&code))
}

fn sort_key(expression: &str) -> String {
    format!("CAST({expression} AS text) COLLATE \"C\"")
}

/// `objectSortKey` for MySQL: the bytes of the name.
fn mysql_sort_key(expression: &str) -> String {
    format!("CAST({expression} AS BINARY)")
}

/// `lookup-object`: the readable table or view with exactly this schema and name, if there is one.
pub async fn lookup_object(source: &Source, object: &Object) -> Result<Vec<Object>, Issue> {
    // The Go driver checks the connection settings when it opens its pool, then the request, then connects at its
    // first statement.
    postgres::settings(source)?;
    if !valid_catalog_identifier(&object.schema) || !valid_catalog_identifier(&object.name) || !object.kind.is_empty() {
        return Err(Issue::Failed);
    }
    postgres::with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| {
        let sql = format!(
            "SELECT object_schema,object_name,object_kind FROM ({}) AS candidate WHERE {}={} AND {}={} LIMIT 2",
            object_list_source(source.is_cockroach()),
            sort_key("object_schema"),
            sort_key("$1"),
            sort_key("object_name"),
            sort_key("$2")
        );
        let (rows, _) = text_rows(&session.client, &sql, &[&object.schema, &object.name], 1).await?;
        objects(rows)
    })
    .await
}

/// `search-objects`: a page of readable objects whose qualified name or kind contains the text, after a cursor.
pub async fn search_objects(source: &Source, search: &ObjectSearch) -> Result<(Vec<Object>, bool), Issue> {
    // The Go driver checks the connection settings when it opens its pool, then the request, then connects at its
    // first statement.
    postgres::settings(source)?;
    search_sql(search, false)?;
    postgres::with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| {
        let (listed, _) = listed_source(&session.client, source.is_cockroach()).await?;
        let (sql, params) = search_sql_in(search, false, &listed)?;
        let params: Vec<&str> = params.iter().map(String::as_str).collect();
        let (rows, more) = text_rows(&session.client, &sql, &params, SEARCH_PAGE).await?;
        Ok((objects(rows)?, more))
    })
    .await
}

/// The search statement and its parameters (`searchObjects`), for PostgreSQL or MySQL.
pub(crate) fn search_sql(search: &ObjectSearch, mysql: bool) -> Result<(String, Vec<String>), Issue> {
    search_sql_in(search, mysql, if mysql { crate::mysql::OBJECT_LIST_SOURCE } else { crate::catalog_sql::OBJECT_LIST_SOURCE })
}

/// The search statement over the given object list.
fn search_sql_in(search: &ObjectSearch, mysql: bool, source: &str) -> Result<(String, Vec<String>), Issue> {
    let sort_key = if mysql { mysql_sort_key } else { sort_key };
    if search.query.len() > SEARCH_QUERY_LIMIT || search.query.contains('\0') || search.schema.as_deref().is_some_and(|schema| schema.contains('\0')) {
        return Err(Issue::Failed);
    }
    if let Some(cursor) = &search.after
        && (cursor.name.is_empty()
            || cursor.name.contains('\0')
            || cursor.schema.contains('\0')
            || search.schema.as_ref().is_some_and(|schema| *schema != cursor.schema))
    {
        return Err(Issue::Failed);
    }
    let mut params: Vec<String> = Vec::new();
    let bind = |params: &mut Vec<String>, value: &str| {
        params.push(value.to_owned());
        if mysql { "?".to_owned() } else { format!("${}", params.len()) }
    };
    let mut clauses = Vec::new();
    if let Some(schema) = &search.schema {
        let schema = bind(&mut params, schema);
        clauses.push(format!("{} = {}", sort_key("object_schema"), sort_key(&schema)));
    }
    if !search.query.is_empty() {
        let (qualified, kind) = if mysql {
            (
                format!(
                    "locate(CAST(lower(CONVERT({} USING utf8mb4)) AS BINARY),CAST(lower(CONCAT(object_schema,'.',object_name)) AS BINARY))>0",
                    bind(&mut params, &search.query)
                ),
                format!("locate(CAST(lower(CONVERT({} USING utf8mb4)) AS BINARY),CAST(lower(object_kind) AS BINARY))>0", bind(&mut params, &search.query)),
            )
        } else {
            (
                format!("strpos(lower(object_schema || '.' || object_name) COLLATE \"C\",lower({}))>0", bind(&mut params, &search.query)),
                format!("strpos(lower(object_kind) COLLATE \"C\",lower({}))>0", bind(&mut params, &search.query)),
            )
        };
        clauses.push(format!("({qualified} OR {kind})"));
    }
    if let Some(cursor) = &search.after {
        let (schema, name) = (bind(&mut params, &cursor.schema), bind(&mut params, &cursor.name));
        clauses.push(format!("({}, {}) > ({}, {})", sort_key("object_schema"), sort_key("object_name"), sort_key(&schema), sort_key(&name)));
    }
    let mut sql = format!("SELECT object_schema, object_name, object_kind FROM ({source}) AS candidate");
    if !clauses.is_empty() {
        sql.push_str(&format!(" WHERE {}", clauses.join(" AND ")));
    }
    sql.push_str(&format!(" ORDER BY {}, {} LIMIT {}", sort_key("object_schema"), sort_key("object_name"), SEARCH_PAGE + 1));
    Ok((sql, params))
}

/// A browse request after `applyRemoteBrowse`: filters as `contains`, sorts with a direction, a page and a search.
pub(crate) struct Settings<'a> {
    pub(crate) filters: Vec<(&'a str, &'a str)>,
    pub(crate) sorts: Vec<(&'a str, bool)>,
    pub(crate) page: u64,
    pub(crate) search: &'a str,
    pub(crate) after: Option<&'a Cursor>,
    /// For a hypertable opened without sorts: its time column, read newest first and paged with `after`.
    pub(crate) time: Option<&'a str>,
}

impl Settings<'_> {
    /// Refuse a cursor where only page numbers are understood (exports, MySQL, SQL Server).
    pub(crate) fn without_cursor(self) -> Result<Self, Issue> {
        if self.after.is_some() { Err(Issue::Failed) } else { Ok(self) }
    }
}

fn valid_term(term: &str) -> bool {
    term.len() <= TERM_LIMIT && !term.contains('\0')
}

pub(crate) fn valid_column(name: &str) -> bool {
    !name.is_empty() && name.len() <= IDENTIFIER_LIMIT && !name.contains('\0')
}

/// Check the browse settings before connecting, as the Go driver does.
pub(crate) fn settings(browse: Option<&Browse>) -> Result<Settings<'_>, Issue> {
    let Some(browse) = browse else { return Ok(Settings { filters: Vec::new(), sorts: Vec::new(), page: 0, search: "", after: None, time: None }) };
    let page = u64::try_from(browse.page).ok().filter(|page| *page <= MAX_PAGE).ok_or(Issue::Failed)?;
    if !valid_term(&browse.search) || browse.filters.len() > FILTER_LIMIT || browse.sorts.len() > SORT_LIMIT {
        return Err(Issue::Failed);
    }
    let mut filters = Vec::new();
    for filter in &browse.filters {
        if !valid_column(&filter.column) || filter.value.is_empty() || !valid_term(&filter.value) {
            return Err(Issue::Failed);
        }
        filters.push((filter.column.as_str(), filter.value.as_str()));
    }
    let mut sorts: Vec<(&str, bool)> = Vec::new();
    for sort in &browse.sorts {
        if !valid_column(&sort.column) || sorts.iter().any(|(column, _)| *column == sort.column) {
            return Err(Issue::Failed);
        }
        sorts.push((sort.column.as_str(), sort.descending));
    }
    // A cursor continues the newest-first order, which only an open without sorts has.
    if let Some(cursor) = &browse.after
        && (!sorts.is_empty()
            || cursor.time.is_empty()
            || cursor.time.len() > CURSOR_TIME_LIMIT
            || cursor.time.contains('\0')
            || cursor.skip > MAX_PAGE * PAGE_SIZE as u64)
    {
        return Err(Issue::Failed);
    }
    Ok(Settings { filters, sorts, page, search: &browse.search, after: browse.after.as_ref(), time: None })
}

/// The columns of a relation, in order, with each one's position in the primary key or 0 (`listColumns`).
pub(crate) const COLUMNS: &str = "SELECT a.attname, pg_catalog.format_type(a.atttypid,a.atttypmod),
			CASE WHEN a.attnotnull THEN 'No' ELSE 'Yes' END, pg_get_expr(d.adbin,d.adrelid),
			COALESCE(CASE WHEN array_position(i.indkey::smallint[],a.attnum)-array_lower(i.indkey::smallint[],1)<i.indnkeyatts
			  THEN array_position(i.indkey::smallint[],a.attnum)-array_lower(i.indkey::smallint[],1)+1 END,0), a.attgenerated<>'' OR a.attidentity='a',
			a.attidentity<>'' OR pg_catalog.pg_get_serial_sequence(pg_catalog.format('%I.%I',n.nspname,t.relname),a.attname) IS NOT NULL,
			pg_catalog.format_type(a.atttypid,-1)
			FROM pg_catalog.pg_attribute a
			JOIN pg_catalog.pg_class t ON a.attrelid=t.oid
			JOIN pg_catalog.pg_namespace n ON t.relnamespace=n.oid
			LEFT JOIN pg_catalog.pg_attrdef d ON (d.adrelid,d.adnum)=(a.attrelid,a.attnum)
			LEFT JOIN pg_catalog.pg_index i ON i.indrelid=t.oid AND i.indisprimary
			WHERE n.nspname=$1 AND t.relname=$2 AND a.attnum>0 AND NOT a.attisdropped ORDER BY a.attnum";

/// The `SELECT` for a page of the object and its parameters (`dataQuery`). `hidden_keys` are primary-key columns a
/// `SELECT *` leaves out (CockroachDB's `rowid`): they only order the rows, when no visible column is a key, so the
/// pages of a table without a declared primary key do not overlap.
fn data_query<'a>(object: &Object, columns: &[(String, i64)], hidden_keys: &[(String, i64)], settings: &Settings<'a>) -> Result<(String, Vec<&'a str>), Issue> {
    let known = |name: &str| columns.iter().any(|(column, _)| column == name);
    let mut ordering = Vec::new();
    for (column, descending) in &settings.sorts {
        if !known(column) {
            return Err(Issue::Failed);
        }
        ordering.push(format!("{}{}", quote(column), if *descending { " DESC" } else { " ASC" }));
    }
    if let Some(time) = settings.time {
        if !settings.sorts.is_empty() || !known(time) {
            return Err(Issue::Failed);
        }
        ordering.push(format!("{} DESC", quote(time)));
    }
    let mut keys: Vec<&(String, i64)> = columns
        .iter()
        .filter(|(name, primary)| *primary > 0 && !settings.sorts.iter().any(|(column, _)| column == name) && settings.time != Some(name.as_str()))
        .collect();
    if !columns.iter().any(|(_, primary)| *primary > 0) {
        keys.extend(hidden_keys.iter().filter(|(_, primary)| *primary > 0));
    }
    keys.sort_by_key(|(_, primary)| *primary);
    // Rows sharing a time need one order across queries, or a cursor's skip would lose some and repeat others.
    // Without a primary key, every column's text decides it; rows that tie on all of them look the same.
    if let Some(time) = settings.time
        && keys.is_empty()
    {
        ordering.extend(columns.iter().filter(|(name, _)| name != time).map(|(name, _)| format!("CAST({} AS text) COLLATE \"C\"", quote(name))));
    }
    ordering.extend(keys.into_iter().map(|(name, _)| quote(name)));

    let mut params = Vec::new();
    let mut contains = |column: &str, term: &'a str| {
        params.push(term);
        format!("strpos(lower(CAST({} AS TEXT)),lower(${}))>0", quote(column), params.len())
    };
    let mut clauses = Vec::new();
    for (column, term) in &settings.filters {
        if !known(column) {
            return Err(Issue::Failed);
        }
        clauses.push(contains(column, term));
    }
    let mut filter = if clauses.is_empty() { String::new() } else { format!(" WHERE {}", clauses.join(" AND ")) };
    if !settings.search.is_empty() {
        if columns.is_empty() {
            // "The relation has no searchable columns."
            return Err(Issue::Failed);
        }
        let matches: Vec<String> = columns.iter().map(|(name, _)| contains(name, settings.search)).collect();
        filter.push_str(if filter.is_empty() { " WHERE " } else { " AND " });
        filter.push_str(&format!("({})", matches.join(" OR ")));
    }
    // The page starts at the cursor's time, which is written as the server writes it and so read back by it.
    if let (Some(time), Some(cursor)) = (settings.time, settings.after) {
        params.push(cursor.time.as_str());
        filter.push_str(if filter.is_empty() { " WHERE " } else { " AND " });
        filter.push_str(&format!("{} <= ${}", quote(time), params.len()));
    }
    let ordering = if ordering.is_empty() { String::new() } else { format!(" ORDER BY {}", ordering.join(", ")) };
    // The time of each row in the server's own text, after the relation's columns: the cell shown for it is
    // formatted and may not read back as the same value.
    // It is named apart from every column, or `ORDER BY` could not tell them apart.
    let select = match settings.time {
        Some(time) => {
            let mut alias = String::from("dataflect_time");
            while known(&alias) {
                alias.push('_');
            }
            format!("*, CAST({} AS text) AS {}", quote(time), quote(&alias))
        }
        None => "*".to_owned(),
    };
    Ok((format!("SELECT {select} FROM {}{filter}{ordering}", qualified(object)), params))
}

/// The `SELECT` for the rows of `object` that match `settings`, without paging (`dataQuery`), for PostgreSQL or
/// CockroachDB. CockroachDB's hidden columns are neither filtered, sorted nor searched, as the grid never shows them.
pub(crate) async fn relation_select<'a>(
    client: &tokio_postgres::Client,
    object: &Object,
    settings: &Settings<'a>,
    cockroach: bool,
) -> Result<(String, Vec<&'a str>), Issue> {
    let (rows, _) = text_rows(client, if cockroach { crate::cockroach::COLUMNS } else { COLUMNS }, &[&object.schema, &object.name], usize::MAX).await?;
    let (mut columns, mut hidden_keys) = (Vec::new(), Vec::new());
    for row in rows {
        let column = match (row.first(), row.get(4)) {
            (Some(Some(name)), Some(Some(primary))) => primary.parse().map(|primary| (name.clone(), primary)).map_err(|_| Issue::Failed)?,
            _ => return Err(Issue::Failed),
        };
        let hidden = match (cockroach, row.get(8)) {
            (false, _) => false,
            (true, Some(Some(flag))) => flag == "t",
            (true, _) => return Err(Issue::Failed),
        };
        if hidden { hidden_keys.push(column) } else { columns.push(column) }
    }
    data_query(object, &columns, &hidden_keys, settings)
}

/// `requireVisibleCatalogObject`: the object must still be in the object list, with the same kind.
pub(crate) async fn require_visible(client: &tokio_postgres::Client, object: &Object) -> Result<(), Issue> {
    require_visible_in(client, object, false).await
}

/// [`require_visible`] in the object list of PostgreSQL or CockroachDB.
pub(crate) async fn require_visible_in(client: &tokio_postgres::Client, object: &Object, cockroach: bool) -> Result<(), Issue> {
    if object.name.is_empty() || object.name.contains('\0') || object.schema.contains('\0') {
        return Err(Issue::Failed);
    }
    let key = |sql: &str| format!("CAST({sql} AS text) COLLATE \"C\"");
    let sql = format!(
        "SELECT object_schema, object_name, object_kind FROM ({}) AS candidate WHERE {} = {} AND {} = {} LIMIT 2",
        object_list_source(cockroach),
        key("object_schema"),
        key("$1"),
        key("object_name"),
        key("$2"),
    );
    let (rows, more) = text_rows(client, &sql, &[&object.schema, &object.name], 1).await?;
    if more || objects(rows)? != [object.clone()] {
        return Err(Issue::Failed);
    }
    Ok(())
}

/// The types a time dimension may have whose server text reads back as the same value.
const TIME_TYPES: [&str; 6] = ["timestamp with time zone", "timestamp without time zone", "date", "smallint", "integer", "bigint"];

/// The time column of a hypertable, when the database has TimescaleDB and `object` is one. A server that refuses the
/// lookup, or a time column of another type, gives `None`: the object then opens as a plain table. Runs under a
/// savepoint inside the open's read-only transaction.
async fn time_column(client: &tokio_postgres::Client, object: &Object) -> Result<Option<String>, Issue> {
    if object.kind != "table" {
        return Ok(None);
    }
    let (found, _) = text_rows(client, "SELECT 1 FROM pg_catalog.pg_extension WHERE extname='timescaledb'", &[], 1).await?;
    if found.is_empty() {
        return Ok(None);
    }
    client.batch_execute("SAVEPOINT dataflect_time").await.map_err(session_issue)?;
    let found = text_rows(
        client,
        "SELECT d.column_name, d.column_type::text FROM timescaledb_information.dimensions d
		WHERE d.hypertable_schema=$1 AND d.hypertable_name=$2 AND pg_catalog.lower(d.dimension_type)='time'
		ORDER BY d.dimension_number LIMIT 1",
        &[&object.schema, &object.name],
        1,
    )
    .await;
    let Ok((rows, _)) = found else {
        client.batch_execute("ROLLBACK TO SAVEPOINT dataflect_time").await.map_err(session_issue)?;
        return Ok(None);
    };
    client.batch_execute("RELEASE SAVEPOINT dataflect_time").await.map_err(session_issue)?;
    Ok(match rows.first().map(|row| (row.first(), row.get(1))) {
        Some((Some(Some(column)), Some(Some(kind)))) if TIME_TYPES.contains(&kind.as_str()) => Some(column.clone()),
        _ => None,
    })
}

/// Where the page after this one starts: the last row's time, skipping the rows with that time shown so far. Only
/// the first page and pages reached by a cursor know how many those are.
fn next_cursor(grid: &Grid, times: &[Option<String>], settings: &Settings<'_>) -> Result<Option<Cursor>, Issue> {
    if !grid.more_rows || settings.after.is_none() && settings.page != 0 {
        return Ok(None);
    }
    // A hypertable's time column is never NULL.
    let Some(Some(last)) = times.last() else { return Err(Issue::Failed) };
    let shown = times.iter().rev().take_while(|time| time.as_deref() == Some(last.as_str())).count() as u64;
    let before = settings.after.filter(|cursor| cursor.time == *last).map_or(0, |cursor| cursor.skip);
    Ok(Some(Cursor { time: last.clone(), skip: before + shown }))
}

/// `open-object`: a page of a relation the user can read, in a read-only transaction. A hypertable opened without
/// sorts is read newest first by its time column, and pages after the first start at a cursor instead of an
/// `OFFSET` that would read every row before it.
pub async fn open_object(source: &Source, object: &Object, browse: Option<&Browse>) -> Result<(Grid, Option<TimeOrder>), Issue> {
    let settings = settings(browse)?;
    postgres::with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| {
        let client = &session.client;
        client.batch_execute("begin read only").await.map_err(session_issue)?;
        require_visible_in(client, object, source.is_cockroach()).await?;
        // CockroachDB has no TimescaleDB: its tables never open newest first.
        let time = if settings.sorts.is_empty() && !source.is_cockroach() { time_column(client, object).await? } else { None };
        if settings.after.is_some() && time.is_none() {
            return Err(Issue::Failed);
        }
        let settings = Settings { filters: settings.filters.clone(), sorts: settings.sorts.clone(), time: time.as_deref(), ..settings };
        let (sql, params) = relation_select(client, object, &settings, source.is_cockroach()).await?;
        let offset = settings.after.map_or(settings.page * PAGE_SIZE as u64, |cursor| cursor.skip);
        let sql = format!("{sql} LIMIT {} OFFSET {offset}", PAGE_SIZE + 1);
        let params: Vec<Option<&str>> = params.into_iter().map(Some).collect();
        let reply = match &time {
            None => (postgres::collect_grid(client, &sql, &params, PAGE_SIZE, None).await?, None),
            Some(column) => {
                let (grid, times) = postgres::collect_grid_with_trailing(client, &sql, &params, PAGE_SIZE).await?;
                let next = next_cursor(&grid, &times, &settings)?;
                (grid, Some(TimeOrder { column: column.clone(), next }))
            }
        };
        let _ = client.batch_execute("rollback").await;
        Ok(reply)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn object() -> Object {
        Object { schema: "app".into(), name: "Or\"ders".into(), kind: "table".into() }
    }

    #[test]
    fn hypertables_read_newest_first_from_a_cursor() {
        let browse = |json: &str| serde_json::from_str::<Browse>(json).unwrap();
        let keyed = [("id".to_owned(), 2), ("ts".to_owned(), 1), ("dataflect_time".to_owned(), 0)];
        let cursor = browse(r#"{"page":3,"filters":[{"column":"id","value":"7"}],"after":{"time":"2026-01-01 11:00:00+00","skip":4}}"#);
        let mut timed = settings(Some(&cursor)).unwrap();
        timed.time = Some("ts");
        let (sql, params) = data_query(&object(), &keyed, &[], &timed).unwrap();
        assert_eq!(
            sql,
            r#"SELECT *, CAST("ts" AS text) AS "dataflect_time_" FROM "app"."Or""ders" WHERE strpos(lower(CAST("id" AS TEXT)),lower($1))>0 AND "ts" <= $2 ORDER BY "ts" DESC, "id""#
        );
        assert_eq!(params, ["7", "2026-01-01 11:00:00+00"]);

        // Without a primary key every other column breaks ties between rows with the same time.
        let bare = [("ts".to_owned(), 0), ("device".to_owned(), 0)];
        let mut first = settings(None).unwrap();
        first.time = Some("ts");
        assert_eq!(
            data_query(&object(), &bare, &[], &first).unwrap().0,
            r#"SELECT *, CAST("ts" AS text) AS "dataflect_time" FROM "app"."Or""ders" ORDER BY "ts" DESC, CAST("device" AS text) COLLATE "C""#
        );
        first.time = Some("missing");
        assert!(data_query(&object(), &bare, &[], &first).is_err());

        // A cursor needs an open without sorts and a sane time; only the newest-first open accepts it.
        for refused in [
            r#"{"sorts":[{"column":"a"}],"after":{"time":"x","skip":0}}"#,
            r#"{"after":{"time":"","skip":0}}"#,
            r#"{"after":{"time":"a\u0000b","skip":0}}"#,
            r#"{"after":{"time":"x","skip":50000001}}"#,
        ] {
            assert!(settings(Some(&browse(refused))).is_err(), "{refused}");
        }
        assert!(serde_json::from_str::<Browse>(r#"{"after":{"time":"x","skip":0,"more":1}}"#).is_err());
        assert!(settings(Some(&cursor)).unwrap().without_cursor().is_err());
        assert!(settings(Some(&browse(r#"{"page":2}"#))).unwrap().without_cursor().is_ok());
    }

    /// A CockroachDB table without a declared key is keyed by its hidden `rowid`: pages follow it, though `SELECT *`
    /// never shows it and no sort, filter or search may name it.
    #[test]
    fn hidden_keys_order_pages_only_without_a_visible_key() {
        let columns = vec![("name".to_owned(), 0), ("qty".to_owned(), 0)];
        let hidden = vec![("rowid".to_owned(), 1)];
        let plain = settings(None).unwrap();
        assert_eq!(data_query(&object(), &columns, &hidden, &plain).unwrap().0, r#"SELECT * FROM "app"."Or""ders" ORDER BY "rowid""#);
        let sorted = Browse { sorts: vec![BrowseSort { column: "qty".into(), descending: true }], ..Browse::default() };
        let (sql, _) = data_query(&object(), &columns, &hidden, &settings(Some(&sorted)).unwrap()).unwrap();
        assert_eq!(sql, r#"SELECT * FROM "app"."Or""ders" ORDER BY "qty" DESC, "rowid""#);
        let by_rowid = Browse { sorts: vec![BrowseSort { column: "rowid".into(), descending: false }], ..Browse::default() };
        assert!(data_query(&object(), &columns, &hidden, &settings(Some(&by_rowid)).unwrap()).is_err());
        let filtered = Browse { filters: vec![BrowseFilter { column: "rowid".into(), value: "1".into() }], ..Browse::default() };
        assert!(data_query(&object(), &columns, &hidden, &settings(Some(&filtered)).unwrap()).is_err());
        // A visible key orders pages by itself.
        let keyed = vec![("id".to_owned(), 1), ("name".to_owned(), 0)];
        assert_eq!(data_query(&object(), &keyed, &hidden, &plain).unwrap().0, r#"SELECT * FROM "app"."Or""ders" ORDER BY "id""#);
    }

    #[test]
    fn pages_are_ordered_by_sorts_then_the_primary_key() {
        let columns = vec![("id".to_owned(), 2), ("name".to_owned(), 0), ("tenant".to_owned(), 1)];
        let plain = settings(None).unwrap();
        assert_eq!(data_query(&object(), &columns, &[], &plain).unwrap().0, r#"SELECT * FROM "app"."Or""ders" ORDER BY "tenant", "id""#);
        let browse = Browse {
            filters: vec![BrowseFilter { column: "name".into(), value: "ab".into() }],
            sorts: vec![BrowseSort { column: "id".into(), descending: true }],
            page: 2,
            search: "x".into(),
            after: None,
        };
        let (sql, params) = data_query(&object(), &columns, &[], &settings(Some(&browse)).unwrap()).unwrap();
        assert_eq!(
            sql,
            r#"SELECT * FROM "app"."Or""ders" WHERE strpos(lower(CAST("name" AS TEXT)),lower($1))>0 AND (strpos(lower(CAST("id" AS TEXT)),lower($2))>0 OR strpos(lower(CAST("name" AS TEXT)),lower($3))>0 OR strpos(lower(CAST("tenant" AS TEXT)),lower($4))>0) ORDER BY "id" DESC, "tenant""#
        );
        assert_eq!(params, ["ab", "x", "x", "x"]);
    }

    #[test]
    fn browse_settings_are_checked_as_in_go() {
        let browse = |json: &str| serde_json::from_str::<Browse>(json).unwrap();
        for bad in [
            r#"{"page":-1}"#,
            r#"{"page":1000001}"#,
            r#"{"filters":[{"column":"a","value":""}]}"#,
            r#"{"filters":[{"column":"","value":"x"}]}"#,
            r#"{"filters":[{"column":"a","value":"x\u0000"}]}"#,
            r#"{"sorts":[{"column":"a"},{"column":"a","descending":true}]}"#,
            r#"{"search":"\u0000"}"#,
        ] {
            assert!(settings(Some(&browse(bad))).is_err(), "{bad}");
        }
        let long = format!(r#"{{"search":"{}"}}"#, "x".repeat(257));
        assert!(settings(Some(&browse(&long))).is_err());
        assert!(settings(Some(&browse(r#"{"page":1000000,"search":""}"#))).is_ok());
        assert!(data_query(&object(), &[], &[], &settings(Some(&browse(r#"{"search":"x"}"#))).unwrap()).is_err());
        assert!(data_query(&object(), &[], &[], &settings(Some(&browse(r#"{"sorts":[{"column":"a"}]}"#))).unwrap()).is_err());
    }

    /// `TestRemoteBrowseBindsLiteralFiltersAndUsesCompositePrimaryKeyTieBreak` in `remote_browse_test.go`, PostgreSQL.
    #[test]
    fn go_literal_filters_and_primary_key_tie_break() {
        let literal = "Quote ' percent % underscore _ backslash \\";
        let browse = Browse {
            filters: vec![BrowseFilter { column: "title".into(), value: literal.into() }, BrowseFilter { column: "tag".into(), value: "mIx".into() }],
            sorts: vec![BrowseSort { column: "title".into(), descending: false }, BrowseSort { column: "tag".into(), descending: true }],
            page: 9,
            search: String::new(),
            after: None,
        };
        let mut settings = settings(Some(&browse)).unwrap();
        assert_eq!(settings.page, 9);
        let columns = vec![("title".to_owned(), 0), ("tag".to_owned(), 0), ("id".to_owned(), 2), ("tenant".to_owned(), 1)];
        let (sql, params) = data_query(&object(), &columns, &[], &settings).unwrap();
        assert_eq!(params, [literal, "mIx"]);
        assert!(!sql.contains(literal) && sql.matches(" AND ").count() == 1, "{sql}");
        assert!(sql.ends_with(r#" ORDER BY "title" ASC, "tag" DESC, "tenant", "id""#), "{sql}");
        settings.filters[0].0 = "Title";
        assert!(data_query(&object(), &columns, &[], &settings).is_err());
    }

    /// `TestRemoteBrowseRejectsInvalidSettingsBeforeConnecting` in `remote_browse_test.go`: the PostgreSQL cases the
    /// Rust driver takes. The others (another operation, legacy fields, an unknown property) go to the Go build; see
    /// `request.rs`.
    #[test]
    fn go_invalid_settings_are_refused_before_connecting() {
        for json in [
            r#"{"page":1000001}"#,
            r#"{"filters":[{"column":"title","value":""}]}"#,
            r#"{"search":"before\u0000after"}"#,
            r#"{"sorts":[{"column":"id"},{"column":"id"}]}"#,
        ] {
            assert!(settings(Some(&serde_json::from_str(json).unwrap())).is_err(), "{json}");
        }
        assert!(serde_json::from_str::<Browse>(r#"{"sorts":[{"column":"id","direction":"desc"}]}"#).is_err());
    }
}
