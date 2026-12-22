//! ClickHouse, read-only, over its HTTPS interface (`clickhouse_http.rs`) with the connection's verified TLS.
//!
//! Every request carries the settings that make it safe and exact, as URL parameters, with `readonly=1` last:
//!
//! - `readonly=1`: the server itself refuses every write, every DDL statement and every change of a setting, so a
//!   statement can neither write nor loosen the limits below with a `SETTINGS` clause. `readonly=2` would let it.
//! - `max_execution_time` under the operation's budget, `wait_end_of_query=1` so that a failure is reported as an
//!   HTTP error with `X-ClickHouse-Exception-Code` instead of text appended to rows already sent, and
//!   `cancel_http_readonly_queries_on_client_close=1` so that stopping a read (or the budget running out) by closing
//!   the connection stops the query on the server.
//! - `max_result_rows` with `result_overflow_mode=break` on previews and exports, so the server stops producing
//!   rows soon after the driver's own limit; the driver still counts rows itself.
//! - The output format and the settings that keep values exact (`clickhouse_values.rs`): quoted 64-bit and wider
//!   integers and decimals, decimals with their trailing zeros, NaN and infinities as text, and `DateTime` values in
//!   ISO 8601 UTC, so an instant never depends on a zone the grid does not show.
//!
//! The server's answer must carry ClickHouse's headers (the query id sent, or an exception code) or it is not
//! ClickHouse, and the format it used must be the one asked for: a statement ending in `FORMAT ...` is refused.
//!
//! ClickHouse has databases and no schemas; a database is the schema of an object, as MySQL's are. Users, passwords
//! and the database go in headers and parameters, never in the URL's authority.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use serde::Serialize;

use crate::browse::{self, Browse, Object, ObjectSearch};
use crate::clickhouse_http::{self as http, HttpError, Response, TlsStream};
use crate::clickhouse_values::{self as values, Class, Exported, Json};
use crate::export::{self, Format, Frames, Rows};
use crate::issue::Issue;
use crate::parameters::{self, Parameter};
use crate::postgres::{DEFAULT_OPERATION_TIMEOUT, Grid, Limits};
use crate::source::{Source, valid_server_host};
use crate::structure::{IndexPart, Structure, StructureColumn, Text, clip};

/// The output format of every request.
const FORMAT: &str = "JSONCompactEachRowWithNamesAndTypes";
/// The one release line the driver was verified against: ClickHouse 25.8 LTS (live test: 25.8.33.6). Other releases,
/// the 25.3 LTS line included, may format catalogs or values differently and are refused until verified.
const SUPPORTED: (u64, u64) = (25, 8);
/// Databases that hold ClickHouse's own catalog, never user data.
const SYSTEM_DATABASES: &str = "('system', 'INFORMATION_SCHEMA', 'information_schema')";
/// The longest line of a catalog reply, and of a row read into a grid or an export.
const CATALOG_LINE: usize = 1 << 20;
const ROW_LINE: usize = 32 << 20;
/// The most body bytes a reply may have: catalogs are small; a preview stops reading at its row limit.
const CATALOG_BODY: u64 = 16 << 20;
const ROWS_BODY: u64 = 512 << 20;

/// The lexing of ClickHouse SQL for the read-only check and `{{name}}` sites: quoted text with backslash escapes in
/// single and double quotes, `#` and `-- ` comments. ClickHouse also escapes in backticks and takes `--` without a
/// space; text that lexes differently here is refused rather than let through, and the server's `readonly=1` is the
/// boundary either way.
const DIALECT: crate::sql_check::Dialect = crate::sql_check::Dialect::MySql { backslash_escapes: true, ansi_quotes: false };

/// Whether the connection is one this driver reads ClickHouse over: read-only, verified TLS straight to the server,
/// a password login. SSH routes and client certificates were not verified against ClickHouse.
pub(crate) fn valid_source(source: &Source) -> bool {
    source.engine == "clickhouse" && source.read_only && source.direct_tls() && !source.uses_ssh() && !source.has_client_identity()
}

/// The issue for a ClickHouse error code (`X-ClickHouse-Exception-Code`), by number only: the error text names users
/// and grants and never leaves the driver.
pub(crate) fn issue_for_code(code: u32) -> Issue {
    match code {
        // TIMEOUT_EXCEEDED, TOO_SLOW.
        159 | 160 => Issue::Timeout,
        // QUERY_WAS_CANCELLED.
        394 => Issue::Cancelled,
        // UNKNOWN_USER, WRONG_PASSWORD, REQUIRED_PASSWORD, AUTHENTICATION_FAILED.
        192 | 193 | 194 | 516 => Issue::AuthenticationFailed,
        // IP_ADDRESS_NOT_ALLOWED, READONLY, SETTING_CONSTRAINT_VIOLATION, ACCESS_DENIED.
        195 | 164 | 452 | 497 => Issue::PermissionDenied,
        // SYNTAX_ERROR.
        62 => Issue::SyntaxError,
        // UNKNOWN_DATABASE: the profile's database, as PostgreSQL's 3D000.
        81 => Issue::ConnectionFailed,
        _ => Issue::Failed,
    }
}

/// A transport failure as a read issue. A reply that is not HTTP is a server that is not ClickHouse.
fn transport_issue(error: HttpError) -> Issue {
    match error {
        HttpError::Connection => Issue::ConnectionFailed,
        HttpError::Tls => Issue::TlsFailed,
        HttpError::Timeout => Issue::Timeout,
        HttpError::Malformed => Issue::NotClickHouse,
        HttpError::TooLarge => Issue::Failed,
    }
}

/// A failure while reading a body that ClickHouse already started.
fn body_issue(error: HttpError) -> Issue {
    match error {
        HttpError::Malformed => Issue::Failed,
        error => transport_issue(error),
    }
}

/// `\`, tab, newline and carriage return escaped, as ClickHouse reads a query parameter's value (its escaped text
/// format, where `\N` is NULL).
fn escape_parameter(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for char in value.chars() {
        match char {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            char => out.push(char),
        }
    }
    out
}

/// An identifier quoted for ClickHouse: backticks, with backslash escapes for `\` and `` ` ``.
pub(crate) fn quote(name: &str) -> String {
    format!("`{}`", name.replace('\\', "\\\\").replace('`', "\\`"))
}

fn qualified(object: &Object) -> String {
    format!("{}.{}", quote(&object.schema), quote(&object.name))
}

/// The checked settings of a connection and the budget of one operation.
struct Client<'a> {
    source: &'a Source,
    config: Arc<rustls::ClientConfig>,
    name: rustls::pki_types::ServerName<'static>,
    deadline: tokio::time::Instant,
    /// `max_execution_time`, in whole seconds, under the budget.
    execution_seconds: u64,
    sent: Cell<u32>,
}

impl<'a> Client<'a> {
    /// Check the settings before any traffic: a complete single server, header-safe credentials and verified TLS.
    fn new(source: &'a Source, budget: Duration) -> Result<Self, Issue> {
        if !source.complete()
            || !valid_server_host(&source.host)
            || !http::valid_header_value(&source.user)
            || !http::valid_header_value(&source.password)
            || source.database.contains('\0')
        {
            return Err(Issue::Failed);
        }
        let config = crate::tls::client_config(source.ca_bundle(), None).map_err(|_| Issue::TlsFailed)?;
        let name = crate::tls::server_name(&source.host).map_err(|_| Issue::TlsFailed)?;
        // Two seconds under the budget, but at least half of it, as PostgreSQL's statement timeout; at least one.
        let execution = budget.saturating_sub(Duration::from_secs(2)).max(budget / 2);
        Ok(Self { source, config, name, deadline: tokio::time::Instant::now() + budget, execution_seconds: execution.as_secs().max(1), sent: Cell::new(0) })
    }

    /// A query id no other request of this process uses: the server echoes it, which tells ClickHouse apart.
    fn query_id(&self) -> String {
        let count = self.sent.get() + 1;
        self.sent.set(count);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_nanos());
        format!("dataflect-{}-{nanos:x}-{count}", std::process::id())
    }

    /// The request target: every setting of the module description, the parameters, and `readonly=1` last.
    fn target(&self, query_id: &str, max_rows: Option<u64>, parameters: &[(String, String)]) -> String {
        let execution = self.execution_seconds.to_string();
        let mut pairs: Vec<(String, String)> = [
            ("database", self.source.database.as_str()),
            ("default_format", FORMAT),
            ("output_format_json_quote_64bit_integers", "1"),
            ("output_format_json_quote_decimals", "1"),
            ("output_format_decimal_trailing_zeros", "1"),
            ("output_format_json_quote_denormals", "1"),
            ("output_format_json_validate_utf8", "0"),
            ("date_time_output_format", "iso"),
            ("max_execution_time", execution.as_str()),
            ("timeout_overflow_mode", "throw"),
            ("wait_end_of_query", "1"),
            ("cancel_http_readonly_queries_on_client_close", "1"),
            ("send_progress_in_http_headers", "0"),
            ("enable_http_compression", "0"),
            ("query_id", query_id),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect();
        if let Some(rows) = max_rows {
            pairs.push(("max_result_rows".into(), rows.to_string()));
            pairs.push(("result_overflow_mode".into(), "break".into()));
        }
        // The values are already in ClickHouse's escaped text (`escape_parameter`), where `\N` is NULL.
        for (name, value) in parameters {
            pairs.push((format!("param_{name}"), value.clone()));
        }
        pairs.push(("readonly".into(), "1".into()));
        let query: Vec<String> = pairs.iter().map(|(key, value)| format!("{}={}", http::percent_encode(key), http::percent_encode(value))).collect();
        format!("/?{}", query.join("&"))
    }

    /// Send one statement and check that ClickHouse answered it with rows in the format asked for; the reply's names
    /// and types are read.
    async fn open(&self, sql: &str, parameters: &[(String, String)], max_rows: Option<u64>, body_limit: u64) -> Result<Reply, Issue> {
        let query_id = self.query_id();
        let target = self.target(&query_id, max_rows, parameters);
        let headers = [
            ("User-Agent", "Dataflect"),
            ("X-ClickHouse-User", self.source.user.as_str()),
            ("X-ClickHouse-Key", self.source.password.as_str()),
            ("Content-Type", "text/plain; charset=UTF-8"),
        ];
        let request = http::Request { host: &self.source.host, port: self.source.port, target: &target, headers: &headers, body: sql.as_bytes(), body_limit };
        let response = http::post(self.config.clone(), self.name.clone(), &request, self.deadline).await.map_err(transport_issue)?;
        let exception = response.header("X-ClickHouse-Exception-Code").map(|code| code.parse::<u32>().ok());
        // Every ClickHouse reply carries the query id it ran, or for a refused login the exception code.
        let clickhouse = response.header("X-ClickHouse-Query-Id") == Some(query_id.as_str()) || matches!(exception, Some(Some(_)));
        if !clickhouse {
            return Err(Issue::NotClickHouse);
        }
        if response.status != 200 || exception.is_some() {
            return Err(exception.flatten().map_or(Issue::Failed, issue_for_code));
        }
        if response.header("X-ClickHouse-Format") != Some(FORMAT) {
            return Err(Issue::Failed);
        }
        let mut reply = Reply { response, names: Vec::new(), types: Vec::new() };
        let names = reply.response.body.line(CATALOG_LINE).await.map_err(body_issue)?.ok_or(Issue::Failed)?;
        let types = reply.response.body.line(CATALOG_LINE).await.map_err(body_issue)?.ok_or(Issue::Failed)?;
        reply.names = values::strings(&names).ok_or(Issue::Failed)?;
        reply.types = values::strings(&types).ok_or(Issue::Failed)?;
        if reply.names.is_empty() || reply.names.len() != reply.types.len() {
            return Err(Issue::Failed);
        }
        Ok(reply)
    }

    /// The rows of a catalog statement as text, at most `limit` of them, and whether there were more.
    async fn text_rows(&self, sql: &str, parameters: &[(String, String)], limit: usize) -> Result<(Vec<Vec<Option<String>>>, bool), Issue> {
        let mut reply = self.open(sql, parameters, None, CATALOG_BODY).await?;
        let mut rows = Vec::new();
        while let Some(line) = reply.line(CATALOG_LINE).await? {
            if rows.len() == limit {
                return Ok((rows, true));
            }
            let values = values::row(&line).filter(|values| values.len() == reply.names.len()).ok_or(Issue::Failed)?;
            let row = values
                .into_iter()
                .map(|value| match value {
                    Json::Null => Ok(None),
                    Json::Bool(value) => Ok(Some(value.to_string())),
                    Json::Number(text) => Ok(Some(text.to_owned())),
                    Json::String(bytes) => String::from_utf8(bytes).map(Some).map_err(|_| Issue::Failed),
                    Json::Nested(_) => Err(Issue::Failed),
                })
                .collect::<Result<Vec<_>, Issue>>()?;
            rows.push(row);
        }
        Ok((rows, false))
    }

    /// Check the server before an operation: a supported ClickHouse release that applied `readonly=1`.
    async fn check_server(&self) -> Result<(), Issue> {
        let (rows, _) = self.text_rows("SELECT version(), toString(getSetting('readonly'))", &[], 1).await?;
        let Some([Some(version), Some(readonly)]) = rows.first().map(Vec::as_slice) else { return Err(Issue::Failed) };
        if !supported(version) {
            return Err(Issue::UnsupportedClickHouseVersion);
        }
        // "ClickHouse did not apply the read-only setting."
        if readonly != "1" {
            return Err(Issue::Failed);
        }
        Ok(())
    }
}

/// A reply with rows: its column names and types, and its body.
struct Reply {
    response: Response<TlsStream>,
    names: Vec<String>,
    types: Vec<String>,
}

impl Reply {
    async fn line(&mut self, limit: usize) -> Result<Option<Vec<u8>>, Issue> {
        self.response.body.line(limit).await.map_err(body_issue)
    }
}

/// Whether `version()` names a release of the supported line.
fn supported(version: &str) -> bool {
    let mut parts = version.split('.');
    let mut number = || parts.next().filter(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))?.parse::<u64>().ok();
    matches!((number(), number()), (Some(major), Some(minor)) if (major, minor) == SUPPORTED)
}

/// Run `work` with a client for `source`, within the budget and stopped by SIGTERM or the cancellation event; a
/// stopped request is a closed connection, which stops its query on the server.
async fn with_client<T>(source: &Source, budget: Duration, work: impl AsyncFnOnce(&Client<'_>) -> Result<T, Issue>) -> Result<T, Issue> {
    let client = Client::new(source, budget)?;
    let mut limits = Limits::new(client.deadline.into_std(), true);
    limits
        .run(async {
            client.check_server().await?;
            work(&client).await
        })
        .await
}

/// `verify-profile`: a supported ClickHouse answers over verified TLS with this login, under `readonly=1`.
pub async fn verify_profile(source: &Source) -> Result<(), Issue> {
    with_client(source, DEFAULT_OPERATION_TIMEOUT, async |_| Ok(())).await
}

/// The object list as a relation: tables, views, materialized views and dictionaries the login may see, outside the
/// system databases, without temporary tables and the inner tables of materialized views. ClickHouse filters
/// `system.tables` by the login's grants.
fn object_list_source() -> String {
    format!(
        "SELECT database AS object_schema, name AS object_name,
		multiIf(engine = 'View', 'view', engine = 'MaterializedView', 'materialized view', engine = 'Dictionary', 'dictionary', 'table') AS object_kind,
		sorting_key AS object_sorting_key
		FROM system.tables
		WHERE database NOT IN {SYSTEM_DATABASES} AND NOT is_temporary AND NOT startsWith(name, '.inner')
		AND engine NOT IN ('LiveView', 'WindowView')"
    )
}

fn objects(rows: Vec<Vec<Option<String>>>) -> Result<Vec<Object>, Issue> {
    browse::objects(rows.into_iter().map(|row| row.into_iter().take(3).collect()).collect())
}

/// `objects`: the readable relations by database and name, and whether there are more than the list holds.
pub async fn list_objects(source: &Source) -> Result<(Vec<Object>, bool), Issue> {
    with_client(source, DEFAULT_OPERATION_TIMEOUT, async |client| {
        let sql = format!("{} ORDER BY object_schema, object_name LIMIT {}", object_list_source(), browse::OBJECT_LIMIT + 1);
        let (rows, more) = client.text_rows(&sql, &[], browse::OBJECT_LIMIT).await?;
        Ok((objects(rows)?, more))
    })
    .await
}

/// A query parameter with its value in ClickHouse's escaped text.
fn parameter(name: &str, value: &str) -> (String, String) {
    (name.to_owned(), escape_parameter(value))
}

/// The listed object with exactly this database and name, with its kind and sorting key.
async fn listed(client: &Client<'_>, object: &Object) -> Result<Option<(Object, String)>, Issue> {
    let sql = format!(
        "SELECT object_schema, object_name, object_kind, object_sorting_key FROM ({}) WHERE object_schema = {{schema:String}} AND object_name = {{name:String}} LIMIT 2",
        object_list_source()
    );
    let (rows, more) = client.text_rows(&sql, &[parameter("schema", &object.schema), parameter("name", &object.name)], 1).await?;
    if more {
        return Err(Issue::Failed);
    }
    let Some(row) = rows.into_iter().next() else { return Ok(None) };
    let sorting_key = row.get(3).cloned().flatten().ok_or(Issue::Failed)?;
    let found = objects(vec![row])?.pop().ok_or(Issue::Failed)?;
    Ok(Some((found, sorting_key)))
}

/// `lookup-object`: the readable relation with exactly this database and name, if there is one.
pub async fn lookup_object(source: &Source, object: &Object) -> Result<Vec<Object>, Issue> {
    Client::new(source, DEFAULT_OPERATION_TIMEOUT)?;
    if !browse::valid_catalog_identifier(&object.schema) || !browse::valid_catalog_identifier(&object.name) || !object.kind.is_empty() {
        return Err(Issue::Failed);
    }
    with_client(source, DEFAULT_OPERATION_TIMEOUT, async |client| Ok(listed(client, object).await?.map(|(found, _)| found).into_iter().collect())).await
}

/// The search statement and its parameters: objects whose `database.name` or kind contains the text, ignoring case,
/// after the cursor, in byte order.
fn search_sql(search: &ObjectSearch) -> Result<(String, Vec<(String, String)>), Issue> {
    if search.query.len() > 1024 || search.query.contains('\0') || search.schema.as_deref().is_some_and(|schema| schema.contains('\0')) {
        return Err(Issue::Failed);
    }
    let mut parameters = Vec::new();
    let mut clauses = Vec::new();
    if let Some(schema) = &search.schema {
        parameters.push(parameter("schema", schema));
        clauses.push("object_schema = {schema:String}".to_owned());
    }
    if !search.query.is_empty() {
        parameters.push(parameter("query", &search.query));
        clauses.push(
            "(positionCaseInsensitiveUTF8(concat(object_schema, '.', object_name), {query:String}) > 0 OR positionCaseInsensitiveUTF8(object_kind, {query:String}) > 0)"
                .to_owned(),
        );
    }
    if let Some(cursor) = &search.after {
        if cursor.name.is_empty()
            || cursor.name.contains('\0')
            || cursor.schema.contains('\0')
            || search.schema.as_ref().is_some_and(|schema| *schema != cursor.schema)
        {
            return Err(Issue::Failed);
        }
        parameters.push(parameter("after_schema", &cursor.schema));
        parameters.push(parameter("after_name", &cursor.name));
        clauses.push("(object_schema, object_name) > ({after_schema:String}, {after_name:String})".to_owned());
    }
    let filter = if clauses.is_empty() { String::new() } else { format!(" WHERE {}", clauses.join(" AND ")) };
    let sql = format!(
        "SELECT object_schema, object_name, object_kind FROM ({}){filter} ORDER BY object_schema, object_name LIMIT {}",
        object_list_source(),
        browse::SEARCH_PAGE + 1
    );
    Ok((sql, parameters))
}

/// `search-objects`: a page of readable objects whose qualified name or kind contains the text, after a cursor.
pub async fn search_objects(source: &Source, search: &ObjectSearch) -> Result<(Vec<Object>, bool), Issue> {
    Client::new(source, DEFAULT_OPERATION_TIMEOUT)?;
    let (sql, parameters) = search_sql(search)?;
    with_client(source, DEFAULT_OPERATION_TIMEOUT, async |client| {
        let (rows, more) = client.text_rows(&sql, &parameters, browse::SEARCH_PAGE).await?;
        Ok((objects(rows)?, more))
    })
    .await
}

/// A column of a relation: its name and type, and whether `SELECT *` returns it (MATERIALIZED, ALIAS and EPHEMERAL
/// columns are left out of it, so the grid never shows, filters or sorts them).
struct Column {
    name: String,
    data_type: String,
    visible: bool,
}

async fn columns(client: &Client<'_>, object: &Object) -> Result<Vec<Column>, Issue> {
    let sql = "SELECT name, type, default_kind FROM system.columns WHERE database = {schema:String} AND table = {name:String} ORDER BY position";
    let (rows, _) = client.text_rows(sql, &[parameter("schema", &object.schema), parameter("name", &object.name)], usize::MAX).await?;
    rows.into_iter()
        .map(|row| match <[Option<String>; 3]>::try_from(row) {
            Ok([Some(name), Some(data_type), Some(kind)]) => {
                Ok(Column { name, data_type, visible: !matches!(kind.as_str(), "MATERIALIZED" | "ALIAS" | "EPHEMERAL") })
            }
            _ => Err(Issue::Failed),
        })
        .collect()
}

/// The top-level parts of a key expression as `system.tables` writes it (`a, toDate(b), \`c d\``).
fn key_parts(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let (mut depth, mut start, mut quote, mut escaped) = (0i32, 0, None::<char>, false);
    for (index, char) in text.char_indices() {
        if let Some(open) = quote {
            if escaped {
                escaped = false;
            } else if char == '\\' {
                escaped = true;
            } else if char == open {
                quote = None;
            }
            continue;
        }
        match char {
            '\'' | '`' | '"' => quote = Some(char),
            '(' | '[' => depth += 1,
            ')' | ']' => depth -= 1,
            ',' if depth == 0 => {
                parts.push(text[start..index].trim().to_owned());
                start = index + 1;
            }
            _ => {}
        }
    }
    let last = text[start..].trim();
    if !last.is_empty() || !parts.is_empty() {
        parts.push(last.to_owned());
    }
    parts
}

/// The column a key part names on its own, plain or in backticks, or `None` for an expression.
fn plain_column(part: &str) -> Option<String> {
    if let Some(inner) = part.strip_prefix('`').and_then(|rest| rest.strip_suffix('`')) {
        let mut name = String::new();
        let mut chars = inner.chars();
        while let Some(char) = chars.next() {
            match char {
                '\\' => name.push(chars.next()?),
                '`' => return None,
                char => name.push(char),
            }
        }
        return (!name.is_empty()).then_some(name);
    }
    let mut bytes = part.bytes();
    let first = bytes.next()?;
    ((first.is_ascii_alphabetic() || first == b'_') && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')).then(|| part.to_owned())
}

/// A column's value as the grid shows it, for filters and the search to match what the user sees: `toString` writes
/// decimals without their trailing zeros, instants in the column's zone and nested values in ClickHouse's own syntax,
/// where the grid has the reply's exact decimals, ISO 8601 UTC instants and JSON. NULL stays NULL and matches nothing.
fn shown_text(column: &Column) -> String {
    let name = quote(&column.name);
    let data_type = values::unwrap_type(&column.data_type);
    let scale = data_type.strip_prefix("Decimal(").and_then(|rest| rest.strip_suffix(')')).and_then(|rest| rest.split_once(','));
    if let Some((_, scale)) = scale
        && let Ok(scale) = scale.trim().parse::<u8>()
    {
        format!("toDecimalString({name}, {scale})")
    } else if data_type.starts_with("DateTime") {
        format!("concat(replaceOne(toString(toTimeZone({name}, 'UTC')), ' ', 'T'), 'Z')")
    } else if ["Map(", "Tuple(", "Array(", "JSON", "Object(", "Dynamic", "Variant("].iter().any(|prefix| data_type.starts_with(prefix)) {
        format!("toJSONString({name})")
    } else {
        format!("toString({name})")
    }
}

/// The `SELECT` for the rows of a relation that match the grid's settings, without paging, and its parameters.
///
/// Rows come in a total order of their content so that pages neither repeat nor skip rows while the data stays the
/// same: the user's sorts, then the plain columns of the sorting key (which ClickHouse reads in order), then every
/// other orderable column. ClickHouse tables need not have a unique key, so rows equal in all orderable columns can
/// trade places, and merges that change the data (such as a ReplacingMergeTree dropping a replaced row) shift pages.
fn data_query(object: &Object, columns: &[Column], sorting_key: &str, settings: &browse::Settings<'_>) -> Result<(String, Vec<(String, String)>), Issue> {
    let visible: Vec<&Column> = columns.iter().filter(|column| column.visible).collect();
    let find = |name: &str| visible.iter().find(|column| column.name == name).copied();
    let mut ordering = Vec::new();
    let mut ordered: Vec<&str> = Vec::new();
    for (name, descending) in &settings.sorts {
        let column = find(name).ok_or(Issue::Failed)?;
        if !values::orderable(&column.data_type) {
            return Err(Issue::Failed);
        }
        ordering.push(format!("{}{}", quote(name), if *descending { " DESC" } else { " ASC" }));
        ordered.push(&column.name);
    }
    let keyed = key_parts(sorting_key).iter().filter_map(|part| plain_column(part)).collect::<Vec<_>>();
    let keyed_columns = keyed.iter().filter_map(|name| find(name));
    for column in keyed_columns.chain(visible.iter().copied()) {
        if values::orderable(&column.data_type) && !ordered.contains(&column.name.as_str()) {
            ordering.push(quote(&column.name));
            ordered.push(&column.name);
        }
    }
    let mut parameters = Vec::new();
    let mut contains = |column: &Column, term: &str| {
        let name = format!("dataflect_term{}", parameters.len() + 1);
        parameters.push((name.clone(), escape_parameter(term)));
        format!("positionCaseInsensitiveUTF8({}, {{{name}:String}}) > 0", shown_text(column))
    };
    let mut clauses = Vec::new();
    for (name, term) in &settings.filters {
        clauses.push(contains(find(name).ok_or(Issue::Failed)?, term));
    }
    if !settings.search.is_empty() {
        if visible.is_empty() {
            return Err(Issue::Failed);
        }
        let matches: Vec<String> = visible.iter().map(|column| contains(column, settings.search)).collect();
        clauses.push(format!("({})", matches.join(" OR ")));
    }
    let filter = if clauses.is_empty() { String::new() } else { format!(" WHERE {}", clauses.join(" AND ")) };
    let ordering = if ordering.is_empty() { String::new() } else { format!(" ORDER BY {}", ordering.join(", ")) };
    Ok((format!("SELECT * FROM {}{filter}{ordering}", qualified(object)), parameters))
}

/// The relation must be listed with the kind asked for; its columns and the select for the grid's settings.
async fn relation_select(client: &Client<'_>, object: &Object, settings: &browse::Settings<'_>) -> Result<(String, Vec<(String, String)>, usize), Issue> {
    let (found, sorting_key) = listed(client, object).await?.ok_or(Issue::Failed)?;
    if found != *object {
        return Err(Issue::Failed);
    }
    let columns = columns(client, object).await?;
    let visible = columns.iter().filter(|column| column.visible).count();
    let (sql, parameters) = data_query(object, &columns, &sorting_key, settings)?;
    Ok((sql, parameters, visible))
}

fn valid_object(object: &Object) -> bool {
    matches!(object.kind.as_str(), "table" | "view" | "materialized view" | "dictionary")
        && browse::valid_column(&object.schema)
        && browse::valid_column(&object.name)
}

/// `open-object`: a page of a table, view, materialized view or dictionary, with the grid's filters, sorts and
/// search, by page number.
pub async fn open_object(source: &Source, object: &Object, browse: Option<&Browse>) -> Result<Grid, Issue> {
    let settings = browse::settings(browse)?.without_cursor()?;
    Client::new(source, DEFAULT_OPERATION_TIMEOUT)?;
    if !valid_object(object) {
        return Err(Issue::Failed);
    }
    with_client(source, DEFAULT_OPERATION_TIMEOUT, async |client| {
        let (sql, parameters, _) = relation_select(client, object, &settings).await?;
        let sql = format!("{sql} LIMIT {} OFFSET {}", browse::PAGE_SIZE + 1, settings.page * browse::PAGE_SIZE as u64);
        let reply = client.open(&sql, &parameters, None, ROWS_BODY).await?;
        collect_grid(reply, browse::PAGE_SIZE, None).await
    })
    .await
}

/// Up to `limit` rows of a reply in a grid, keeping the encoded grid within `byte_limit` when there is one. Reading
/// stops at the limit; dropping the reply closes the connection.
async fn collect_grid(mut reply: Reply, limit: usize, byte_limit: Option<usize>) -> Result<Grid, Issue> {
    use crate::postgres::COLUMN_LIMIT;
    let visible = reply.names.len().min(COLUMN_LIMIT);
    let mut grid = Grid { columns: reply.names[..visible].to_vec(), rows: Vec::new(), more_rows: false, hidden_columns: reply.names.len() - visible };
    let mut remaining = match byte_limit {
        Some(limit) => Some(limit.checked_sub(crate::json::go_encoded_len(&grid)).ok_or(Issue::Failed)?),
        None => None,
    };
    while let Some(line) = reply.line(ROW_LINE).await? {
        if grid.rows.len() == limit {
            grid.more_rows = true;
            break;
        }
        let values = values::row(&line).filter(|values| values.len() == reply.names.len()).ok_or(Issue::Failed)?;
        let cells: Vec<_> = values.iter().take(visible).map(values::cell).collect();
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

/// A statement with its `{{name}}` sites as typed ClickHouse query parameters, which the server binds, and the
/// distinct names in order. Without values only the names are found.
struct BoundStatement {
    sql: String,
    parameters: Vec<(String, String)>,
    required: Vec<String>,
}

fn bind(statement: &str, values: Option<&BTreeMap<String, Parameter>>) -> Result<BoundStatement, Issue> {
    let sites = if statement.contains("{{") { parameters::sites_in(statement, DIALECT).map_err(|_| Issue::Failed)? } else { Vec::new() };
    // The shared binder checks names, counts, sizes and each value's text for its kind.
    let bound = parameters::bind(statement, &sites, values).map_err(|()| Issue::Failed)?;
    let mut sql = String::with_capacity(statement.len());
    let mut parameters = Vec::new();
    let mut previous = 0;
    for (index, site) in sites.iter().enumerate() {
        sql.push_str(&statement[previous..site.start]);
        let name = format!("dataflect_p{}", index + 1);
        let kind = values.and_then(|values| values.get(&site.name)).and_then(|value| value.kind.as_deref());
        let data_type = match kind {
            Some("integer") => "Int64",
            Some("real") => "Float64",
            Some("boolean") => "Bool",
            Some("null") => "Nullable(String)",
            _ => "String",
        };
        sql.push_str(&format!("{{{name}:{data_type}}}"));
        if values.is_some() {
            let argument = bound.arguments.get(index).ok_or(Issue::Failed)?;
            // `\N` is NULL in a parameter's escaped text; every other value has its backslashes escaped.
            parameters.push((name, argument.as_deref().map_or_else(|| "\\N".to_owned(), escape_parameter)));
        }
        previous = site.end;
    }
    sql.push_str(&statement[previous..]);
    Ok(BoundStatement { sql, parameters, required: bound.required })
}

/// `query` and `explain`: one read-only statement with its parameters, as a grid of at most 200 rows.
pub async fn run_query(source: &Source, request: &crate::postgres::QueryText<'_>, plan: bool) -> Result<crate::postgres::Answer, Issue> {
    use crate::postgres::{Answer, MAX_SQL_BYTES, QUERY_GRID_BYTES, QUERY_ROW_LIMIT};
    let sql = request.sql;
    Client::new(source, DEFAULT_OPERATION_TIMEOUT)?;
    // The app sends only the statement to run.
    if sql.trim().is_empty() || sql.len() > MAX_SQL_BYTES || request.cursor.is_some() || request.span.is_some() {
        return Err(Issue::Failed);
    }
    let bound = if request.parameters.is_some() || sql.contains("{{") { Some(bind(sql, request.parameters)?) } else { None };
    let text = bound.as_ref().map_or(sql, |bound| bound.sql.as_str());
    let has_sites = bound.as_ref().is_some_and(|bound| !bound.required.is_empty());
    let allowed = if plan {
        crate::sql_check::explain_allowed_in(text, DIALECT)
    } else if has_sites {
        crate::sql_check::bound_allowed_in(text, DIALECT)
    } else {
        crate::sql_check::read_query_allowed_in(text, DIALECT)
    };
    if !allowed {
        return Err(Issue::Failed);
    }
    if let Some(bound) = &bound
        && request.parameters.is_none()
        && !bound.required.is_empty()
    {
        return Ok(Answer::Required { names: bound.required.clone(), span: None });
    }
    let statement = if plan { format!("EXPLAIN {text}") } else { text.to_owned() };
    let parameters = bound.map(|bound| bound.parameters).unwrap_or_default();
    with_client(source, DEFAULT_OPERATION_TIMEOUT, async |client| {
        let started = std::time::Instant::now();
        let reply = client.open(&statement, &parameters, Some(QUERY_ROW_LIMIT as u64 + 1), ROWS_BODY).await?;
        let grid = collect_grid(reply, QUERY_ROW_LIMIT, if plan { None } else { Some(QUERY_GRID_BYTES) }).await?;
        Ok(Answer::Preview { grid, elapsed_ms: started.elapsed().as_millis(), span: None })
    })
    .await
}

/// ClickHouse's own description of a relation: its engine and keys, and the columns with a compression codec. None of
/// these has a place in the PostgreSQL-shaped sections of a structure.
#[derive(Debug, Serialize)]
pub struct Details {
    engine: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    engine_full: Option<Text>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sorting_key: Option<Text>,
    #[serde(skip_serializing_if = "Option::is_none")]
    primary_key: Option<Text>,
    #[serde(skip_serializing_if = "Option::is_none")]
    partition_key: Option<Text>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sampling_key: Option<Text>,
    codecs: Vec<Codec>,
}

#[derive(Debug, Serialize)]
struct Codec {
    column: String,
    codec: Text,
}

/// `relation-structure`: the columns with their types, defaults and keys, the primary key and data-skipping indexes
/// of a table, the query of a view, and ClickHouse's details ([`Details`]).
pub async fn relation_structure(source: &Source, object: &Object) -> Result<Structure, Issue> {
    use crate::structure::{ROW_LIMIT, TEXT_BYTES, VIEW_BYTES};
    Client::new(source, DEFAULT_OPERATION_TIMEOUT)?;
    if !valid_object(object) {
        return Err(Issue::Failed);
    }
    let scope = [parameter("schema", &object.schema), parameter("name", &object.name)];
    with_client(source, DEFAULT_OPERATION_TIMEOUT, async |client| {
        let (found, _) = listed(client, object).await?.ok_or(Issue::Failed)?;
        if found != *object {
            return Err(Issue::Failed);
        }
        let (tables, _) = client
            .text_rows(
                "SELECT engine, engine_full, sorting_key, primary_key, partition_key, sampling_key, as_select FROM system.tables WHERE database = {schema:String} AND name = {name:String}",
                &scope,
                1,
            )
            .await?;
        let Some(Ok([Some(engine), Some(engine_full), Some(sorting_key), Some(primary_key), Some(partition_key), Some(sampling_key), Some(query)])) =
            tables.into_iter().next().map(<[Option<String>; 7]>::try_from)
        else {
            return Err(Issue::Failed);
        };
        let (rows, more) = client
            .text_rows(
                &format!(
                    "SELECT name, type, default_kind, default_expression, compression_codec FROM system.columns WHERE database = {{schema:String}} AND table = {{name:String}} ORDER BY position LIMIT {}",
                    ROW_LIMIT + 1
                ),
                &scope,
                ROW_LIMIT,
            )
            .await?;
        let mut columns = Vec::new();
        let mut codecs = Vec::new();
        let mut clipped = false;
        for row in rows {
            let Ok([Some(name), Some(data_type), Some(kind), Some(expression), Some(codec)]) = <[Option<String>; 5]>::try_from(row) else { return Err(Issue::Failed) };
            if name.is_empty() || data_type.is_empty() {
                return Err(Issue::Failed);
            }
            let data_type = clip(data_type, TEXT_BYTES);
            clipped |= data_type.truncated;
            if !codec.is_empty() {
                codecs.push(Codec { column: name.clone(), codec: clip(codec, TEXT_BYTES) });
            }
            let nullable = data_type.text.starts_with("Nullable(") || data_type.text.starts_with("LowCardinality(Nullable(");
            columns.push(StructureColumn {
                name,
                nullable,
                data_type: data_type.text,
                default: (!expression.is_empty()).then(|| clip(expression, TEXT_BYTES)),
                primary_key: 0,
                identity: false,
                generated: matches!(kind.as_str(), "MATERIALIZED" | "ALIAS"),
                hidden: matches!(kind.as_str(), "MATERIALIZED" | "ALIAS" | "EPHEMERAL"),
            });
        }
        // Primary-key positions only when every part of the key is a column of its own that is not nullable; a key of
        // expressions is shown whole as the primary index instead.
        let key = key_parts(&primary_key);
        let positions: Option<Vec<usize>> = key
            .iter()
            .map(|part| plain_column(part).and_then(|name| columns.iter().position(|column| column.name == name && !column.nullable)))
            .collect();
        if let Some(positions) = positions.filter(|positions| !positions.is_empty()) {
            let mut distinct = positions.clone();
            distinct.sort_unstable();
            distinct.dedup();
            if distinct.len() == positions.len() {
                for (rank, index) in positions.into_iter().enumerate() {
                    columns[index].primary_key = rank as i64 + 1;
                }
            }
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
            for (position, part) in key.iter().enumerate() {
                structure.indexes.push(IndexPart {
                    name: "PRIMARY KEY".into(),
                    kind: "Primary".into(),
                    method: "sparse".into(),
                    position: position as i64 + 1,
                    key_part: clip(part.clone(), TEXT_BYTES),
                    details: String::new(),
                    predicate: None,
                });
            }
            let room = ROW_LIMIT.saturating_sub(structure.indexes.len());
            let skipping = client
                .text_rows(
                    &format!(
                        "SELECT name, type_full, expr, toString(granularity) FROM system.data_skipping_indices WHERE database = {{schema:String}} AND table = {{name:String}} ORDER BY name LIMIT {}",
                        room + 1
                    ),
                    &scope,
                    room,
                )
                .await;
            // Unlike `system.tables` and `system.columns`, `system.data_skipping_indices` needs its own grant. Without it
            // the index list is reported incomplete rather than failing the whole structure.
            let (rows, more) = match skipping {
                Err(Issue::PermissionDenied) => (Vec::new(), true),
                result => result?,
            };
            structure.indexes_truncated = more;
            for row in rows {
                let Ok([Some(name), Some(method), Some(expression), Some(granularity)]) = <[Option<String>; 4]>::try_from(row) else { return Err(Issue::Failed) };
                if name.is_empty() || method.is_empty() {
                    return Err(Issue::Failed);
                }
                structure.indexes.push(IndexPart {
                    name,
                    kind: "Index".into(),
                    method,
                    position: 1,
                    key_part: clip(expression, TEXT_BYTES),
                    details: format!("Granularity {granularity}"),
                    predicate: None,
                });
            }
        }
        if matches!(object.kind.as_str(), "view" | "materialized view") && !query.is_empty() {
            structure.definition = Some(clip(query, VIEW_BYTES));
        }
        let text = |value: String| (!value.is_empty()).then(|| clip(value, TEXT_BYTES));
        structure.clickhouse = Some(Details {
            engine,
            engine_full: text(engine_full),
            sorting_key: text(sorting_key),
            primary_key: text(primary_key),
            partition_key: text(partition_key),
            sampling_key: text(sampling_key),
            codecs,
        });
        Ok(structure)
    })
    .await
}

/// `sql-catalog`: the columns of every readable relation, the selected relation's first, then one ordinal position
/// across all relations at a time. ClickHouse resolves unqualified names in the profile's database, which the app
/// knows, so no relation is marked visible unqualified (as for MySQL).
pub async fn sql_catalog(source: &Source, priority: &Object) -> Result<crate::sql_catalog::Catalog, Issue> {
    use crate::sql_catalog::{BUDGET, COLUMN_LIMIT};
    let (schema, name) = crate::sql_catalog::priority(priority);
    let sql = format!(
        "SELECT c.database, c.table, c.name FROM system.columns AS c
		WHERE (c.database, c.table) IN (SELECT object_schema, object_name FROM ({}))
		ORDER BY (c.database = {{schema:String}} AND c.table = {{name:String}}) DESC, c.position, c.database, c.table LIMIT {}",
        object_list_source(),
        COLUMN_LIMIT + 1
    );
    with_client(source, BUDGET, async |client| {
        let (rows, _) = client.text_rows(&sql, &[parameter("schema", schema), parameter("name", name)], COLUMN_LIMIT + 1).await?;
        let rows = rows
            .into_iter()
            .map(|row| match <[Option<String>; 3]>::try_from(row) {
                Ok([Some(schema), Some(name), Some(column)]) => Ok((schema, name, column, false)),
                _ => Err(Issue::Failed),
            })
            .collect::<Result<Vec<crate::sql_catalog::Row>, Issue>>()?;
        Ok(crate::sql_catalog::collect(rows))
    })
    .await
}

/// `native-export-csv` and `native-export-jsonl`: the rows of a query with its parameters, or of a relation with
/// the grid's filters, sorts and search, at most [`export::MAX_ROWS`].
pub async fn export(source: &Source, format: Format, rows: Rows<'_>) -> Result<(), export::Exit> {
    Client::new(source, export::BUDGET)?;
    let (statement, parameters) = match &rows {
        Rows::Query { sql, parameters } => {
            if !export::sql_size_valid(sql) {
                return Err(export::Exit::Failure);
            }
            let bound = bind(sql, *parameters)?;
            if !bound.required.is_empty() && parameters.is_none() || !crate::sql_check::bound_allowed_in(&bound.sql, DIALECT) {
                return Err(export::Exit::Failure);
            }
            (Some(bound.sql), bound.parameters)
        }
        Rows::Relation { object, browse } => {
            if !valid_object(object) {
                return Err(export::Exit::Failure);
            }
            let settings = browse::settings(*browse)?.without_cursor()?;
            if settings.page != 0 {
                return Err(export::Exit::Failure);
            }
            (None, Vec::new())
        }
    };
    let mut frames = Frames::default();
    let count = with_client(source, export::BUDGET, async |client| {
        let (sql, parameters) = match (&rows, statement) {
            (_, Some(sql)) => (sql, parameters),
            (Rows::Relation { object, browse }, None) => {
                let settings = browse::settings(*browse)?;
                let (sql, parameters, visible) = relation_select(client, object, &settings).await?;
                if visible == 0 || visible > export::MAX_FIELDS {
                    return Err(Issue::Failed);
                }
                (format!("{sql} LIMIT {}", export::MAX_ROWS + 1), parameters)
            }
            (Rows::Query { .. }, None) => return Err(Issue::Failed),
        };
        let reply = client.open(&sql, &parameters, Some(u64::from(export::MAX_ROWS) + 1), ROWS_BODY).await?;
        let count = stream(reply, format, &mut frames).await?;
        frames.flush(true).await?;
        Ok(count)
    })
    .await?;
    Ok(frames.finish(count).await?)
}

/// Write each row of a reply in `format`; the row count. More rows than an export holds fail it.
async fn stream(mut reply: Reply, format: Format, frames: &mut Frames) -> Result<u32, Issue> {
    if reply.names.len() > export::MAX_FIELDS {
        return Err(Issue::Failed);
    }
    let classes: Vec<Class> = reply.types.iter().map(|data_type| values::class(data_type)).collect();
    let keys = match format {
        Format::Csv => {
            let mut header = Vec::with_capacity(reply.names.len());
            for name in &reply.names {
                if name.contains('\0') {
                    return Err(Issue::Failed);
                }
                header.push(if export::formula(name) { format!("'{name}") } else { name.clone() });
            }
            frames.push(&export::csv_record(&header))?;
            Vec::new()
        }
        Format::Jsonl => {
            let mut keys = Vec::with_capacity(reply.names.len());
            for (index, name) in reply.names.iter().enumerate() {
                if reply.names[..index].contains(name) {
                    return Err(Issue::Failed);
                }
                keys.push(format!("{}:", crate::json::go_encode(name).map_err(|_| Issue::Failed)?));
            }
            keys
        }
    };
    let mut count = 0;
    while let Some(line) = reply.line(ROW_LINE).await? {
        if count == export::MAX_ROWS {
            return Err(Issue::Failed);
        }
        let values = values::row(&line).filter(|values| values.len() == classes.len()).ok_or(Issue::Failed)?;
        match format {
            Format::Csv => {
                let cells = values.iter().zip(&classes).map(|(value, class)| csv_cell(value, *class)).collect::<Result<Vec<_>, Issue>>()?;
                frames.push(&export::csv_record(&cells))?;
            }
            Format::Jsonl => {
                let mut line = String::from("{");
                for (index, (value, class)) in values.iter().zip(&classes).enumerate() {
                    if index > 0 {
                        line.push(',');
                    }
                    line.push_str(&keys[index]);
                    json_value(&mut line, value, *class)?;
                }
                line.push_str("}\n");
                frames.push(line.as_bytes())?;
            }
        }
        count += 1;
        frames.flush(false).await?;
    }
    Ok(count)
}

/// A CSV cell in the export dialect (`\N` for NULL), protected from spreadsheet formulas. Bytes that are not UTF-8
/// have no CSV form, as PostgreSQL's `bytea` has none.
fn csv_cell(value: &Json<'_>, class: Class) -> Result<String, Issue> {
    match values::exported(value, class).map_err(|()| Issue::Failed)? {
        Exported::Null => Ok("\\N".to_owned()),
        Exported::Bool(value) => export::csv_text(if value { "true" } else { "false" }),
        Exported::Number(text) => export::csv_text(text),
        Exported::Text(text, protect) if protect && export::formula(text) => export::csv_text(&format!("'{text}")),
        Exported::Text(text, _) => export::csv_text(text),
        Exported::Binary(_) => Err(Issue::Failed),
    }
}

/// A JSON Lines value: numbers with their exact digits, text as a string, bytes that are not UTF-8 as `$binary`.
fn json_value(line: &mut String, value: &Json<'_>, class: Class) -> Result<(), Issue> {
    match values::exported(value, class).map_err(|()| Issue::Failed)? {
        Exported::Null => line.push_str("null"),
        Exported::Bool(value) => line.push_str(if value { "true" } else { "false" }),
        Exported::Number(text) => line.push_str(text),
        Exported::Text(text, _) => line.push_str(&crate::json::go_encode(text).map_err(|_| Issue::Failed)?),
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

    fn source(edit: impl FnOnce(&mut serde_json::Value)) -> Source {
        let mut value = serde_json::json!({"engine": "clickhouse", "host": "127.0.0.1", "port": 8443, "database": "app", "user": "app", "password": "p", "read_only": true});
        edit(&mut value);
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn only_read_only_direct_password_connections_are_read() {
        assert!(valid_source(&source(|_| {})));
        for edit in [
            (|value: &mut serde_json::Value| value["read_only"] = false.into()) as fn(&mut serde_json::Value),
            |value| value["engine"] = "postgres".into(),
            |value| value["ssh_bastion"] = "jump".into(),
            |value| value["client_certificate_pem"] = "x".into(),
            |value| value["local_plaintext"] = true.into(),
            |value| value["mysql_session_time_zone"] = "+00:00".into(),
        ] {
            assert!(!valid_source(&source(edit)));
        }
        // Credentials that would break out of their header are refused before any traffic.
        for edit in [
            (|value: &mut serde_json::Value| value["password"] = "p\r\nX-ClickHouse-User: default".into()) as fn(&mut serde_json::Value),
            |value| value["user"] = "app\n".into(),
            |value| value["database"] = "".into(),
            |value| value["host"] = "a,b".into(),
        ] {
            assert_eq!(Client::new(&source(edit), DEFAULT_OPERATION_TIMEOUT).err(), Some(Issue::Failed));
        }
    }

    #[test]
    fn every_request_is_read_only_and_exact() {
        let source = source(|value| value["database"] = "my db&x=1".into());
        let client = Client::new(&source, DEFAULT_OPERATION_TIMEOUT).unwrap();
        let target = client.target("q-1", Some(201), &[parameter("dataflect_p1", "a\\b\tc")]);
        assert_eq!(
            target,
            "/?database=my%20db%26x%3D1&default_format=JSONCompactEachRowWithNamesAndTypes&output_format_json_quote_64bit_integers=1\
             &output_format_json_quote_decimals=1&output_format_decimal_trailing_zeros=1&output_format_json_quote_denormals=1\
             &output_format_json_validate_utf8=0&date_time_output_format=iso&max_execution_time=10&timeout_overflow_mode=throw\
             &wait_end_of_query=1&cancel_http_readonly_queries_on_client_close=1&send_progress_in_http_headers=0&enable_http_compression=0\
             &query_id=q-1&max_result_rows=201&result_overflow_mode=break&param_dataflect_p1=a%5C%5Cb%5Ctc&readonly=1"
        );
        assert!(target.ends_with("&readonly=1"));
        // The password and user never reach the URL.
        assert!(!target.contains("user") && !target.contains("password"));
        let first = client.query_id();
        assert_ne!(first, client.query_id());
    }

    #[test]
    fn parameter_values_are_escaped_as_clickhouse_reads_them() {
        assert_eq!(escape_parameter("a\\b\tc\nd\re\"f'g"), "a\\\\b\\tc\\nd\\re\"f'g");
        assert_eq!(escape_parameter("\\N"), "\\\\N");
    }

    #[test]
    fn sites_become_typed_server_parameters() {
        let values = BTreeMap::from([
            ("name".to_owned(), Parameter { kind: Some("text".into()), text: Some("it's".into()) }),
            ("id".to_owned(), Parameter { kind: Some("integer".into()), text: Some("007".into()) }),
            ("gone".to_owned(), Parameter { kind: Some("null".into()), text: None }),
        ]);
        let bound = bind("SELECT 1 FROM t WHERE n = {{name}} AND id = {{id}} OR x = {{gone}} AND '{{name}}' = '' AND m = {{name}}", Some(&values)).unwrap();
        assert_eq!(
            bound.sql,
            "SELECT 1 FROM t WHERE n = {dataflect_p1:String} AND id = {dataflect_p2:Int64} OR x = {dataflect_p3:Nullable(String)} AND '{{name}}' = '' AND m = {dataflect_p4:String}"
        );
        assert_eq!(
            bound.parameters,
            [
                ("dataflect_p1".into(), "it's".into()),
                ("dataflect_p2".into(), "7".into()),
                ("dataflect_p3".into(), "\\N".into()),
                ("dataflect_p4".into(), "it's".into())
            ]
        );
        assert_eq!(bound.required, ["name", "id", "gone"]);
        let names = bind("SELECT {{a}}, {{b}}", None).unwrap();
        assert_eq!((names.required, names.parameters.len()), (vec!["a".to_owned(), "b".to_owned()], 0));
        // A missing or extra value, and a value that does not read as its kind, are refused.
        assert!(bind("SELECT {{a}}", Some(&BTreeMap::new())).is_err());
        let bad = BTreeMap::from([("a".to_owned(), Parameter { kind: Some("integer".into()), text: Some("x".into()) })]);
        assert!(bind("SELECT {{a}}", Some(&bad)).is_err());
    }

    #[test]
    fn error_codes_map_by_number() {
        for (code, issue) in [
            (159, Issue::Timeout),
            (394, Issue::Cancelled),
            (516, Issue::AuthenticationFailed),
            (164, Issue::PermissionDenied),
            (497, Issue::PermissionDenied),
            (62, Issue::SyntaxError),
            (81, Issue::ConnectionFailed),
            (60, Issue::Failed),
            (396, Issue::Failed),
        ] {
            assert_eq!(issue_for_code(code), issue, "{code}");
        }
    }

    #[test]
    fn only_the_verified_release_line_is_supported() {
        for version in ["25.8.33.6", "25.8.1.1", "25.8"] {
            assert!(supported(version), "{version}");
        }
        for version in ["25.3.6.56", "25.9.1.1", "24.8.14.39", "26.8.1.1", "25", "", "25.8x.1", "v25.8.1"] {
            assert!(!supported(version), "{version}");
        }
    }

    #[test]
    fn key_parts_split_at_the_top_level() {
        assert_eq!(key_parts("id, name"), ["id", "name"]);
        assert_eq!(key_parts("toYYYYMM(d), `odd, name`, tuple(a, b)"), ["toYYYYMM(d)", "`odd, name`", "tuple(a, b)"]);
        assert_eq!(key_parts("concat(x, ')'), y"), ["concat(x, ')')", "y"]);
        assert!(key_parts("").is_empty());
        assert_eq!(plain_column("id").as_deref(), Some("id"));
        assert_eq!(plain_column("`Adı`").as_deref(), Some("Adı"));
        assert_eq!(plain_column(r"`a\`b`").as_deref(), Some("a`b"));
        assert_eq!(plain_column("toDate(d)"), None);
        assert_eq!(plain_column("1"), None);
    }

    fn column(name: &str, data_type: &str, visible: bool) -> Column {
        Column { name: name.into(), data_type: data_type.into(), visible }
    }

    #[test]
    fn filters_match_the_text_the_grid_shows() {
        assert_eq!(shown_text(&column("p", "Nullable(Decimal(10, 2))", true)), "toDecimalString(`p`, 2)");
        assert_eq!(shown_text(&column("t", "DateTime64(3, 'Asia/Istanbul')", true)), "concat(replaceOne(toString(toTimeZone(`t`, 'UTC')), ' ', 'T'), 'Z')");
        assert_eq!(shown_text(&column("a", "Array(Nullable(Int128))", true)), "toJSONString(`a`)");
        assert_eq!(shown_text(&column("n", "LowCardinality(String)", true)), "toString(`n`)");
    }

    #[test]
    fn pages_follow_a_total_order_of_their_content() {
        let object = Object { schema: "app".into(), name: "t`x".into(), kind: "table".into() };
        let columns = [column("ts", "DateTime", true), column("id", "UInt64", true), column("m", "Map(String, UInt64)", true), column("mat", "UInt64", false)];
        let plain = browse::settings(None).unwrap();
        let (sql, parameters) = data_query(&object, &columns, "id, toDate(ts)", &plain).unwrap();
        assert_eq!(sql, r"SELECT * FROM `app`.`t\`x` ORDER BY `id`, `ts`");
        assert!(parameters.is_empty());
        let browse: Browse = serde_json::from_value(
            serde_json::json!({"page": 1, "search": "x", "filters": [{"column": "m", "value": "k"}], "sorts": [{"column": "ts", "descending": true}]}),
        )
        .unwrap();
        let settings = browse::settings(Some(&browse)).unwrap();
        let (sql, parameters) = data_query(&object, &columns, "", &settings).unwrap();
        assert_eq!(
            sql,
            "SELECT * FROM `app`.`t\\`x` WHERE positionCaseInsensitiveUTF8(toJSONString(`m`), {dataflect_term1:String}) > 0 AND (positionCaseInsensitiveUTF8(concat(replaceOne(toString(toTimeZone(`ts`, 'UTC')), ' ', 'T'), 'Z'), {dataflect_term2:String}) > 0 OR positionCaseInsensitiveUTF8(toString(`id`), {dataflect_term3:String}) > 0 OR positionCaseInsensitiveUTF8(toJSONString(`m`), {dataflect_term4:String}) > 0) ORDER BY `ts` DESC, `id`"
        );
        assert_eq!(parameters.len(), 4);
        // Columns `SELECT *` leaves out, unknown columns and unorderable types cannot be sorted or filtered.
        for browse in [
            serde_json::json!({"sorts": [{"column": "mat", "descending": false}]}),
            serde_json::json!({"filters": [{"column": "mat", "value": "1"}]}),
            serde_json::json!({"sorts": [{"column": "nope", "descending": false}]}),
            serde_json::json!({"sorts": [{"column": "m", "descending": false}]}),
        ] {
            let browse: Browse = serde_json::from_value(browse).unwrap();
            assert!(data_query(&object, &columns, "", &browse::settings(Some(&browse)).unwrap()).is_err());
        }
    }
}
