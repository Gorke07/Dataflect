//! SQL Server reads (`connections_sqlserver.go` and the `sqlserver_*.go` files): only over a verified TLS connection
//! to a read-only profile, and only after the server has named the selected database exactly.

use std::time::{Duration, Instant};

use crate::issue::Issue;
use crate::source::Source;
use crate::tds::{self, Conn, Token};

/// `validSQLServerDirectSource`: a direct TLS connection without a client identity, a single host and port, and a
/// user, password and database each set, without NUL, at most 512 bytes and 128 UTF-16 units; the user without a
/// domain.
pub(crate) fn valid_direct_source(source: &Source) -> bool {
    if source.engine != "sqlserver" || !source.direct_tls() || source.ssh_bastion.as_deref().is_some_and(|hop| !hop.is_empty()) || source.has_client_identity()
    {
        return false;
    }
    if source.host.is_empty() || source.port == 0 || !crate::source::valid_server_host(&source.host) || source.user.contains('\\') {
        return false;
    }
    [&source.user, &source.password, &source.database]
        .iter()
        .all(|value| !value.is_empty() && value.len() <= 512 && !value.contains('\0') && value.encode_utf16().count() <= 128)
}

/// `validSQLServerSource`: a valid direct source of a read-only profile.
pub(crate) fn valid_source(source: &Source) -> bool {
    source.read_only && valid_direct_source(source)
}

/// The operation budget (`operationTimeout`).
fn budget(operation: &str) -> Duration {
    match operation {
        "sql-catalog" => Duration::from_secs(2),
        _ => Duration::from_secs(12),
    }
}

/// A verified session (`sqlServerSession`).
pub(crate) struct Session {
    pub conn: Conn,
    pub version: String,
    pub database: String,
    pub login: String,
}

/// A failure, before it becomes the reply's issue.
#[derive(Debug)]
pub(crate) enum Failure {
    Tds(tds::Error),
    /// The server did not name the selected database, or answered the identity query without a value.
    Unverified,
    Issue(Issue),
}

impl From<tds::Error> for Failure {
    fn from(error: tds::Error) -> Self {
        Self::Tds(error)
    }
}

impl From<Issue> for Failure {
    fn from(issue: Issue) -> Self {
        Self::Issue(issue)
    }
}

impl Failure {
    /// `nativeReadIssueCode` for the errors a SQL Server read can meet.
    pub(crate) fn issue(&self) -> Issue {
        match self {
            Self::Issue(issue) => *issue,
            Self::Unverified => Issue::Failed,
            Self::Tds(tds::Error::Tls) => Issue::TlsFailed,
            Self::Tds(tds::Error::Io(_) | tds::Error::Routed) => Issue::ConnectionFailed,
            Self::Tds(tds::Error::Protocol) => Issue::Failed,
            Self::Tds(tds::Error::Server(error)) => match error.number {
                18452 | 18456 => Issue::AuthenticationFailed,
                229 | 230 | 262 | 916 => Issue::PermissionDenied,
                4060 => Issue::ConnectionFailed,
                1222 => Issue::Timeout,
                _ => Issue::Failed,
            },
        }
    }
}

/// `connectVerifiedSQLServer`: connects over verified TLS and checks the server, database and login.
async fn connect_verified(source: &Source) -> Result<Session, Failure> {
    let config = crate::tls::client_config(source.ca_bundle(), None).map_err(|_| Issue::TlsFailed)?;
    let server_name = crate::tls::server_name(&source.host).map_err(|_| Issue::TlsFailed)?;
    let settings = tds::Settings {
        host: &source.host,
        port: source.port,
        database: &source.database,
        user: &source.user,
        password: &source.password,
        tls: config,
        server_name,
    };
    let mut conn = Conn::connect(&settings).await?;
    const IDENTITY: &str = "SELECT CONVERT(nvarchar(128),SERVERPROPERTY(N'ProductVersion')), DB_NAME(), ORIGINAL_LOGIN()";
    let row = match first_row(&mut conn, IDENTITY).await {
        Ok(row) => row,
        Err(error) => {
            conn.close().await;
            return Err(error);
        }
    };
    // Scanning NULL into a string fails, as does a reply without a row.
    let texts: Option<Vec<String>> = row.as_ref().and_then(|row| row.iter().map(|value| value.text().map(str::to_owned)).collect());
    let Some([version, database, login]) = texts.and_then(|texts| <[String; 3]>::try_from(texts).ok()) else {
        conn.close().await;
        return Err(Failure::Unverified);
    };
    if database != source.database || version.is_empty() || login.is_empty() {
        conn.close().await;
        return Err(Failure::Unverified);
    }
    Ok(Session { conn, version, database, login })
}

/// The first row of a statement's first result, reading the reply to its end (`QueryRowContext`).
async fn first_row(conn: &mut Conn, sql: &str) -> Result<Option<Vec<tds::Value>>, Failure> {
    conn.batch(sql).await?;
    let mut first = None;
    while let Some(token) = conn.next().await? {
        if let Token::Row(row) = token
            && first.is_none()
        {
            first = Some(row);
        }
    }
    Ok(first)
}

/// Runs `work` on a verified session within the operation's budget, with SIGTERM cancelling it.
async fn with_session<T>(source: &Source, operation: &str, work: impl AsyncFnOnce(&mut Session, Duration) -> Result<T, Failure>) -> Result<T, Issue> {
    let started = Instant::now();
    let deadline = started + budget(operation);
    let mut limits = crate::postgres::Limits::new(deadline, true);
    let mut session: Option<Session> = None;
    let result = limits
        .run(async {
            session = Some(connect_verified(source).await?);
            let session = session.as_mut().ok_or(Issue::Failed)?;
            work(session, started.elapsed()).await
        })
        .await;
    let interrupted = matches!(result, Err(Failure::Issue(Issue::Timeout | Issue::Cancelled)));
    if let Some(session) = session
        && !interrupted
    {
        session.conn.close().await;
    }
    result.map_err(|failure| failure.issue())
}

/// `verify-profile`: a verified session is the whole check.
pub(crate) async fn verify_profile(source: &Source) -> Result<(), Issue> {
    with_session(source, "verify-profile", async |_, _| Ok(())).await
}

/// `connection-diagnostics` (`sqlServerDiagnostics`).
pub(crate) async fn diagnostics(source: &Source) -> Result<crate::postgres::Grid, Issue> {
    with_session(source, "connection-diagnostics", async |session, elapsed| {
        let password = source.password.as_str();
        let endpoint = match source.host.parse::<std::net::IpAddr>() {
            Ok(std::net::IpAddr::V6(_)) => format!("[{}]:{}", source.host, source.port),
            _ => format!("{}:{}", source.host, source.port),
        };
        let rows = vec![
            diagnostic("Engine", "SQL Server"),
            diagnostic("Endpoint", &redact(&endpoint, password)),
            diagnostic("Database", &redact(&session.database, password)),
            diagnostic("User", &redact(&session.login, password)),
            diagnostic("Server version", &redact(&session.version, password)),
            diagnostic("Transport", "TLS (verified)"),
            diagnostic("TLS version", &session.conn.handshake.version_name()),
            diagnostic("TLS cipher", &session.conn.handshake.cipher_name()),
            diagnostic("Read-only transaction", "Not available"),
            diagnostic("Connect and verify", &format!("{} ms", elapsed.as_millis())),
        ];
        Ok(crate::postgres::Grid { columns: vec!["Check".into(), "Result".into()], rows, more_rows: false, hidden_columns: 0 })
    })
    .await
}

/// `redact`: the password replaced wherever it appears.
fn redact(text: &str, password: &str) -> String {
    if password.is_empty() { text.to_owned() } else { text.replace(password, "[redacted]") }
}

/// `addDiagnostic`: a label and its text, with control and format characters as spaces, trimmed, and cut to 192
/// bytes with an ellipsis.
fn diagnostic(label: &str, text: &str) -> Vec<crate::values::Value> {
    let mapped: String = text.chars().map(|char| if crate::browse::refused_character(char) { ' ' } else { char }).collect();
    let mut text = mapped.trim_matches(crate::go_text::is_space).to_owned();
    const LIMIT: usize = 192;
    if text.len() > LIMIT {
        let mut end = LIMIT - '…'.len_utf8();
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push('…');
    }
    vec![crate::values::Value { kind: "text", text: label.to_owned() }, crate::values::Value { kind: "text", text }]
}

// ---------------------------------------------------------------------------------------------------------------
// Catalog reads (`sqlserver_catalog.go`).

const RELATION_JOIN: &str = " FROM sys.objects AS o JOIN sys.schemas AS s ON s.schema_id=o.schema_id";
const LOCAL_TABLE_JOIN: &str = "FROM sys.tables AS o JOIN sys.schemas AS s ON s.schema_id=o.schema_id";
const USER_RELATIONS: &str = " WHERE o.type IN ('U','V') AND o.is_ms_shipped=0
	AND s.name NOT IN (N'sys',N'INFORMATION_SCHEMA')";
const SELECT_PERMISSION: &str = "HAS_PERMS_BY_NAME(QUOTENAME(s.name)+N'.'+QUOTENAME(o.name),'OBJECT','SELECT',QUOTENAME(c.name),'COLUMN')=1";
const ORDINARY_TABLE: &str = " AND DB_ID()>4 AND o.is_external=0 AND o.is_filetable=0 AND o.is_memory_optimized=0 AND o.temporal_type=0 AND NOT EXISTS (SELECT 1 FROM sys.security_predicates AS p JOIN sys.security_policies AS pol ON p.object_id=pol.object_id
		WHERE p.target_object_id=o.object_id AND p.predicate_type=0 AND pol.is_enabled=1)";
/// The system type ids a grid can show (`sqlServerProjectionKinds`), in order.
pub(crate) const PROJECTABLE_TYPES: [u8; 28] =
    [34, 35, 36, 40, 41, 42, 43, 48, 52, 56, 58, 59, 60, 61, 62, 99, 104, 106, 108, 122, 127, 165, 167, 173, 175, 189, 231, 239];

fn readable_relation() -> String {
    format!(
        " AND EXISTS (
	SELECT 1 FROM sys.columns AS c WHERE c.object_id=o.object_id AND c.is_hidden=0
	AND {SELECT_PERMISSION})"
    )
}

fn readable_stored_column() -> String {
    format!("c.is_hidden=0 AND c.is_computed=0 AND {SELECT_PERMISSION}")
}

fn projectable_column() -> String {
    let ids: Vec<String> = PROJECTABLE_TYPES.iter().map(u8::to_string).collect();
    format!(" AND c.system_type_id IN ({})", ids.join(","))
}

/// `validSQLServerIdentifier`: a catalog name of at most 128 UTF-16 units.
pub(crate) fn valid_identifier(name: &str) -> bool {
    crate::browse::valid_catalog_identifier(name) && name.encode_utf16().count() <= 128
}

/// A value scanned into a Go string (`convertAssign`): text as it is, integers in decimal, booleans as words. NULL
/// and other values cannot be.
fn scan_text(value: tds::Value) -> Result<String, Failure> {
    match value {
        tds::Value::Text(text) => Ok(text),
        tds::Value::Chars(bytes) | tds::Value::Bytes(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        tds::Value::Int(number) => Ok(number.to_string()),
        tds::Value::Bool(flag) => Ok(flag.to_string()),
        tds::Value::Time(time) => Ok(time.rfc3339()),
        tds::Value::Float(_) | tds::Value::Null => Err(Failure::Issue(Issue::Failed)),
    }
}

/// Up to `limit` rows of a statement's first result, and whether there were more.
async fn rows(conn: &mut Conn, sql: &str, arguments: &[(&str, tds::Param<'_>)], limit: usize) -> Result<(Vec<Vec<tds::Value>>, bool), Failure> {
    conn.query(sql, arguments).await?;
    let mut found = Vec::new();
    let mut columns = false;
    let mut finished = false;
    let mut more = false;
    // The rest of the reply is read too, as closing the rows does, so the session can run another statement.
    while let Some(token) = conn.next().await? {
        match token {
            Token::Columns(_) if columns => finished = true,
            Token::Columns(_) => columns = true,
            Token::Row(row) if !finished => {
                if found.len() == limit {
                    more = true;
                    finished = true;
                    continue;
                }
                found.push(row);
            }
            _ => {}
        }
    }
    Ok((found, more))
}

/// `sqlServerObjectRows`: schema, name and kind, each a valid SQL Server name.
async fn object_rows(conn: &mut Conn, sql: &str, arguments: &[(&str, tds::Param<'_>)], limit: usize) -> Result<(Vec<crate::browse::Object>, bool), Failure> {
    let (found, more) = rows(conn, sql, arguments, limit).await?;
    let mut objects = Vec::with_capacity(found.len());
    for row in found {
        let [schema, name, kind] = <[tds::Value; 3]>::try_from(row).map_err(|_| Issue::Failed)?;
        let object = crate::browse::Object { schema: scan_text(schema)?, name: scan_text(name)?, kind: scan_text(kind)? };
        if !valid_identifier(&object.schema) || !valid_identifier(&object.name) {
            return Err(Issue::Failed.into());
        }
        objects.push(object);
    }
    Ok((objects, more))
}

/// `objects`.
pub(crate) async fn objects(source: &Source) -> Result<(Vec<crate::browse::Object>, bool), Issue> {
    with_session(source, "objects", async |session, _| {
        let sql = format!(
            "SELECT TOP ({}) s.name,o.name,CASE WHEN o.type='V' THEN 'view' ELSE 'table' END{RELATION_JOIN}{USER_RELATIONS}{} ORDER BY CONVERT(varbinary(256),s.name),CONVERT(varbinary(256),o.name),o.object_id",
            crate::browse::OBJECT_LIMIT + 1,
            readable_relation()
        );
        object_rows(&mut session.conn, &sql, &[], crate::browse::OBJECT_LIMIT).await
    })
    .await
}

/// `lookup-object` (`lookupObject`): the relation with exactly this schema and name.
pub(crate) async fn lookup_object(source: &Source, object: &crate::browse::Object) -> Result<Vec<crate::browse::Object>, Issue> {
    with_session(source, "lookup-object", async |session, _| {
        let valid = crate::browse::valid_catalog_identifier(&object.schema) && crate::browse::valid_catalog_identifier(&object.name) && object.kind.is_empty();
        if !valid || !valid_identifier(&object.schema) || !valid_identifier(&object.name) {
            return Err(Issue::Failed.into());
        }
        let sql = format!(
            "SELECT TOP (1) s.name,o.name,CASE WHEN o.type='V' THEN 'view' ELSE 'table' END{RELATION_JOIN}{USER_RELATIONS} AND CONVERT(varbinary(256),s.name)=CONVERT(varbinary(256),@schema) AND CONVERT(varbinary(256),o.name)=CONVERT(varbinary(256),@name){}",
            readable_relation()
        );
        let arguments = [("schema", tds::Param::Text(&object.schema)), ("name", tds::Param::Text(&object.name))];
        Ok(object_rows(&mut session.conn, &sql, &arguments, 1).await?.0)
    })
    .await
}

/// `search-objects`: relations whose qualified name contains the text, ignoring case.
pub(crate) async fn search_objects(source: &Source, search: &crate::browse::ObjectSearch) -> Result<(Vec<crate::browse::Object>, bool), Issue> {
    with_session(source, "search-objects", async |session, _| {
        if search.after.is_some() || search.schema.is_some() || search.query.is_empty() || search.query.len() > 1024 || search.query.contains('\0') {
            return Err(Issue::Failed.into());
        }
        let sql = format!(
            "SELECT TOP ({}) s.name,o.name,CASE WHEN o.type='V' THEN 'view' ELSE 'table' END{RELATION_JOIN}{USER_RELATIONS}{} AND CHARINDEX(LOWER(@term) COLLATE Latin1_General_100_BIN2, LOWER(s.name+N'.'+o.name) COLLATE Latin1_General_100_BIN2)>0 ORDER BY CONVERT(varbinary(256),s.name),CONVERT(varbinary(256),o.name)",
            crate::browse::SEARCH_PAGE + 1,
            readable_relation()
        );
        object_rows(&mut session.conn, &sql, &[("term", tds::Param::Text(&search.query))], crate::browse::SEARCH_PAGE).await
    })
    .await
}

/// `native-schema-names` (`sqlServerSchemaNames`): the schemas holding a readable relation, sorted.
pub(crate) async fn schema_names(source: &Source) -> Result<Vec<String>, Issue> {
    with_session(source, "native-schema-names", async |session, _| {
        let sql = format!(
            "SELECT TOP ({}) q.name FROM (SELECT DISTINCT s.name{RELATION_JOIN}{USER_RELATIONS}{}) AS q ORDER BY CONVERT(varbinary(256),q.name)",
            crate::browse::OBJECT_LIMIT + 1,
            readable_relation()
        );
        let (found, _) = rows(&mut session.conn, &sql, &[], usize::MAX).await?;
        let mut names = Vec::with_capacity(found.len());
        for row in found {
            let [name] = <[tds::Value; 1]>::try_from(row).map_err(|_| Issue::Failed)?;
            let name = scan_text(name)?;
            if names.len() == crate::browse::OBJECT_LIMIT || !valid_identifier(&name) {
                return Err(Issue::Failed.into());
            }
            names.push(name);
        }
        names.sort();
        Ok(names)
    })
    .await
}

/// `sql-catalog` (`sqlServerCompletion`): the readable stored columns of ordinary tables, the selected one first.
pub(crate) async fn sql_catalog(source: &Source, priority: &crate::browse::Object) -> Result<crate::sql_catalog::Catalog, Issue> {
    let (schema, name) =
        if valid_identifier(&priority.schema) && valid_identifier(&priority.name) { (priority.schema.as_str(), priority.name.as_str()) } else { ("", "") };
    with_session(source, "sql-catalog", async |session, _| {
        let sql = format!(
            "SELECT TOP ({}) s.name,o.name,c.name,CAST(0 AS bit) {LOCAL_TABLE_JOIN} JOIN sys.columns AS c ON c.object_id=o.object_id{USER_RELATIONS}{ORDINARY_TABLE} AND {}{} ORDER BY CASE WHEN CONVERT(varbinary(256),s.name)=CONVERT(varbinary(256),@schema)
		AND CONVERT(varbinary(256),o.name)=CONVERT(varbinary(256),@name) THEN 0 ELSE 1 END,
		c.column_id,CONVERT(varbinary(256),s.name),CONVERT(varbinary(256),o.name),o.object_id",
            crate::sql_catalog::COLUMN_LIMIT + 1,
            readable_stored_column(),
            projectable_column()
        );
        let arguments = [("schema", tds::Param::Text(schema)), ("name", tds::Param::Text(name))];
        // The row past the limit too: the catalog marks itself truncated when it sees one.
        let (found, _) = rows(&mut session.conn, &sql, &arguments, crate::sql_catalog::COLUMN_LIMIT + 1).await?;
        let mut catalog_rows = Vec::with_capacity(found.len());
        for row in found {
            let [schema, name, column, visible] = <[tds::Value; 4]>::try_from(row).map_err(|_| Issue::Failed)?;
            let tds::Value::Bool(visible) = visible else { return Err(Issue::Failed.into()) };
            catalog_rows.push((scan_text(schema)?, scan_text(name)?, scan_text(column)?, visible));
        }
        Ok(crate::sql_catalog::collect(catalog_rows))
    })
    .await
}

// ---------------------------------------------------------------------------------------------------------------
// Grids (`collectGridWithBudget`, `formatValue`).

/// A cell as `formatValue` prints the value go-mssqldb gave for a column of `database_type`.
pub(crate) fn cell(value: &tds::Value, database_type: &str) -> crate::values::Value {
    let text = |text: String| crate::values::Value { kind: "text", text };
    match value {
        tds::Value::Null => crate::values::Value { kind: "null", text: String::new() },
        tds::Value::Bytes(bytes) => match database_type.to_uppercase().as_str() {
            "BYTEA" | "BINARY" | "VARBINARY" | "BLOB" | "MEDIUMBLOB" | "LONGBLOB" | "TINYBLOB" | "BIT" => crate::values::binary_preview(bytes),
            _ => crate::values::bounded_text(bytes),
        },
        tds::Value::Text(value) => crate::values::bounded_text(value.as_bytes()),
        tds::Value::Chars(bytes) => crate::values::bounded_text(bytes),
        tds::Value::Time(time) => text(time.rfc3339()),
        tds::Value::Bool(flag) => text(flag.to_string()),
        tds::Value::Float(number) => text(crate::values::format_float(*number)),
        tds::Value::Int(number) => text(number.to_string()),
    }
}

/// A grid of a statement's first result: at most 32 columns and `limit` rows (`readEngineGrid`).
async fn read_grid(
    conn: &mut Conn,
    sql: &str,
    arguments: &[(&str, tds::Param<'_>)],
    limit: usize,
    byte_limit: Option<usize>,
) -> Result<crate::postgres::Grid, Failure> {
    conn.query(sql, arguments).await?;
    let mut columns: Option<std::sync::Arc<Vec<tds::Column>>> = None;
    let mut grid = crate::postgres::Grid { columns: Vec::new(), rows: Vec::new(), more_rows: false, hidden_columns: 0 };
    let mut types = Vec::new();
    let mut visible = 0;
    let mut finished = false;
    let mut remaining = None;
    while let Some(token) = conn.next().await? {
        match token {
            Token::Columns(found) if columns.is_none() => {
                visible = found.len().min(crate::postgres::COLUMN_LIMIT);
                grid.columns = found.iter().take(visible).map(|column| column.name.clone()).collect();
                grid.hidden_columns = found.len() - visible;
                types = found.iter().map(|column| column.info.database_type_name()).collect();
                columns = Some(found);
                if let Some(limit) = byte_limit {
                    // "The query preview column names exceed the output size limit."
                    remaining = Some(limit.checked_sub(crate::json::go_encoded_len(&grid)).ok_or(Issue::Failed)?);
                }
            }
            Token::Row(row) if !finished && columns.is_some() => {
                if grid.rows.len() == limit {
                    grid.more_rows = true;
                    // The rest of the reply is still read: an error in it fails the read, as closing the rows does.
                    finished = true;
                    continue;
                }
                let cells: Vec<_> = row.iter().take(visible).zip(&types).map(|(value, database_type)| cell(value, database_type)).collect();
                if let Some(remaining) = remaining.as_mut() {
                    let cost = crate::json::go_encoded_len(&cells) + usize::from(!grid.rows.is_empty());
                    if cost > *remaining {
                        grid.more_rows = true;
                        finished = true;
                        continue;
                    }
                    *remaining -= cost;
                }
                grid.rows.push(cells);
            }
            Token::Done { .. } if columns.is_some() => finished = true,
            _ => {}
        }
    }
    match columns {
        Some(found) if !found.is_empty() => Ok(grid),
        _ => Err(Issue::Failed.into()),
    }
}

// ---------------------------------------------------------------------------------------------------------------
// Opening a relation (`sqlServerBrowse`).

/// A column of an opened relation (`sqlServerColumn`).
#[derive(Debug, Clone)]
pub(crate) struct ColumnInfo {
    pub name: String,
    pub type_id: i64,
    pub precision: i64,
    pub scale: i64,
    pub key: i64,
    pub readable: bool,
}

/// The two binary kinds go-mssqldb previews as bytes, and the rowversion (`sqlServerBinary`).
pub(crate) fn binary(type_id: i64) -> bool {
    matches!(type_id, 34 | 165 | 173 | 189)
}

/// `sqlServerIdentifier`.
pub(crate) fn quote(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

/// `sqlServerProjectionAs`: a projection of the column that a grid can show, named `output`; empty for a type it
/// cannot.
pub(crate) fn projection_as(column: &ColumnInfo, output: &str) -> String {
    let name = quote(&column.name);
    let alias = format!(" AS {}", quote(output));
    match column.type_id {
        35 | 99 | 167 | 175 | 231 | 239 => format!("SUBSTRING({name},1,193){alias}"),
        34 | 165 | 173 => format!("CONVERT(varbinary(65),SUBSTRING({name},1,65)){alias}"),
        189 => format!("CONVERT(binary(8),{name}){alias}"),
        36 => format!("CONVERT(char(36),{name}){alias}"),
        40 | 41 | 42 | 43 | 48 | 52 | 56 | 58 | 59 | 60 | 61 | 62 | 104 | 106 | 108 | 122 | 127 => {
            if output != column.name {
                format!("{name}{alias}")
            } else {
                name
            }
        }
        _ => String::new(),
    }
}

/// `sqlServerBrowseColumns`: the relation's columns with their type, precision, scale, primary key position and
/// whether the user may read them.
pub(crate) async fn browse_columns(conn: &mut Conn, object: &crate::browse::Object) -> Result<Vec<ColumnInfo>, Failure> {
    let sql = format!(
        "SELECT TOP (4097) c.name,c.system_type_id,c.precision,c.scale,COALESCE(k.key_ordinal,0),
		CAST(CASE WHEN {} THEN 1 ELSE 0 END AS bit){RELATION_JOIN} JOIN sys.columns AS c ON c.object_id=o.object_id
		LEFT JOIN sys.indexes AS i ON i.object_id=o.object_id AND i.is_primary_key=1 AND i.is_disabled=0 AND i.is_hypothetical=0
		LEFT JOIN sys.index_columns AS k ON k.object_id=i.object_id AND k.index_id=i.index_id
		  AND k.column_id=c.column_id AND k.key_ordinal>0{USER_RELATIONS} AND CONVERT(varbinary(256),s.name)=CONVERT(varbinary(256),@schema)
	AND CONVERT(varbinary(256),o.name)=CONVERT(varbinary(256),@name)
	AND o.type=@kind ORDER BY c.column_id",
        readable_stored_column()
    );
    let kind = if object.kind == "view" { "V" } else { "U" };
    let arguments = [("schema", tds::Param::Text(&object.schema)), ("name", tds::Param::Text(&object.name)), ("kind", tds::Param::Text(kind))];
    let (found, _) = rows(conn, &sql, &arguments, usize::MAX).await?;
    let mut columns = Vec::with_capacity(found.len());
    for row in found {
        if columns.len() == 4096 {
            return Err(Issue::Failed.into());
        }
        let [name, type_id, precision, scale, key, readable] = <[tds::Value; 6]>::try_from(row).map_err(|_| Issue::Failed)?;
        let number = |value: tds::Value| match value {
            tds::Value::Int(number) => Ok(number),
            _ => Err(Failure::Issue(Issue::Failed)),
        };
        let tds::Value::Bool(readable) = readable else { return Err(Issue::Failed.into()) };
        columns.push(ColumnInfo {
            name: scan_text(name)?,
            type_id: number(type_id)?,
            precision: number(precision)?,
            scale: number(scale)?,
            key: number(key)?,
            readable,
        });
    }
    Ok(columns)
}

/// The page statement of an opened relation (`sqlServerPageQuery`): its statement, arguments, hidden columns and
/// whether a primary key orders it.
#[allow(clippy::type_complexity)]
fn page_query<'a>(
    object: &crate::browse::Object,
    columns: &'a [ColumnInfo],
    browse: Option<&'a crate::browse::Browse>,
) -> Result<(String, Vec<(String, tds::Param<'a>)>, usize, bool), Failure> {
    let mut known: std::collections::HashMap<&str, i64> = std::collections::HashMap::new();
    let mut keys: std::collections::BTreeMap<i64, &str> = std::collections::BTreeMap::new();
    let (mut selection, mut predicates, mut order, mut searchable) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut arguments: Vec<(String, tds::Param<'a>)> = Vec::new();
    let mut hidden = 0;
    for column in columns {
        let projection = if column.readable && valid_identifier(&column.name) { projection_as(column, &column.name) } else { String::new() };
        if column.key > 0 {
            keys.insert(column.key, if projection.is_empty() { "" } else { column.name.as_str() });
        }
        if projection.is_empty() {
            if column.readable {
                hidden += 1;
            }
            continue;
        }
        known.insert(&column.name, column.type_id);
        if !binary(column.type_id) {
            searchable.push(column.name.as_str());
        }
        if selection.len() == crate::postgres::COLUMN_LIMIT {
            hidden += 1;
            continue;
        }
        selection.push(projection);
    }
    if selection.is_empty() {
        return Err(Issue::Failed.into());
    }
    let mut keyed = !keys.is_empty();
    for ordinal in 1..=keys.len() as i64 {
        if keys.get(&ordinal).is_none_or(|name| name.is_empty()) {
            keyed = false;
            break;
        }
    }
    let page = browse.map_or(0, |browse| browse.page);
    if !keyed && page != 0 {
        return Err(Issue::Failed.into());
    }
    for (index, filter) in browse.map(|browse| browse.filters.as_slice()).unwrap_or_default().iter().enumerate() {
        let valid = known.get(filter.column.as_str()).is_some_and(|type_id| !binary(*type_id));
        if !valid || filter.value.is_empty() || filter.value.len() > 256 || filter.value.contains('\0') {
            return Err(Issue::Failed.into());
        }
        let name = format!("term{index}");
        predicates.push(format!("CHARINDEX(@{name},CONVERT(nvarchar(max),{}) COLLATE Latin1_General_100_CI_AS_SC)>0", quote(&filter.column)));
        arguments.push((name, tds::Param::Text(&filter.value)));
    }
    let search = browse.map_or("", |browse| browse.search.as_str());
    if !search.is_empty() {
        if search.len() > 256 || search.contains('\0') || searchable.is_empty() {
            return Err(Issue::Failed.into());
        }
        let matches: Vec<String> = searchable
            .iter()
            .map(|name| format!("CHARINDEX(@row_search,CONVERT(nvarchar(max),[cy_src].{}) COLLATE Latin1_General_100_CI_AS_SC)>0", quote(name)))
            .collect();
        predicates.push(format!("({})", matches.join(" OR ")));
        arguments.push(("row_search".into(), tds::Param::Text(search)));
    }
    let mut sorted: Vec<&str> = Vec::new();
    for sort in browse.map(|browse| browse.sorts.as_slice()).unwrap_or_default() {
        let type_id = known.get(sort.column.as_str());
        if type_id.is_none_or(|type_id| matches!(type_id, 34 | 35 | 99)) || sorted.contains(&sort.column.as_str()) {
            return Err(Issue::Failed.into());
        }
        sorted.push(&sort.column);
        order.push(format!("[cy_src].{}{}", quote(&sort.column), if sort.descending { " DESC" } else { " ASC" }));
    }
    if keyed {
        for name in keys.values() {
            if !sorted.contains(name) {
                order.push(format!("[cy_src].{} ASC", quote(name)));
            }
        }
    }
    let mut statement = String::from("SELECT ");
    if !keyed {
        statement.push_str(&format!("TOP ({}) ", crate::browse::PAGE_SIZE + 1));
    }
    statement.push_str(&format!("{} FROM {}.{} AS [cy_src]", selection.join(","), quote(&object.schema), quote(&object.name)));
    if !predicates.is_empty() {
        statement.push_str(&format!(" WHERE {}", predicates.join(" AND ")));
    }
    if !order.is_empty() {
        statement.push_str(&format!(" ORDER BY {}", order.join(",")));
    }
    if keyed {
        statement.push_str(&format!(" OFFSET @row_offset ROWS FETCH NEXT {} ROWS ONLY", crate::browse::PAGE_SIZE + 1));
        arguments.push(("row_offset".into(), tds::Param::Int(page * crate::browse::PAGE_SIZE as i64)));
    }
    Ok((statement, arguments, hidden, keyed))
}

/// `open-object` (`sqlServerBrowse`): a page of a table or view, filtered, searched and sorted as asked.
pub(crate) async fn open_object(
    source: &Source,
    object: &crate::browse::Object,
    browse: Option<&crate::browse::Browse>,
) -> Result<crate::postgres::Grid, Issue> {
    with_session(source, "open-object", async |session, _| {
        if let Some(browse) = browse
            && (!(0..=1_000_000).contains(&browse.page) || browse.filters.len() > 5 || browse.sorts.len() > 5)
        {
            return Err(Issue::Failed.into());
        }
        if !valid_identifier(&object.schema) || !valid_identifier(&object.name) || object.kind != "table" && object.kind != "view" {
            return Err(Issue::Failed.into());
        }
        let columns = browse_columns(&mut session.conn, object).await?;
        let (statement, arguments, hidden, keyed) = page_query(object, &columns, browse)?;
        let arguments: Vec<(&str, tds::Param<'_>)> = arguments.iter().map(|(name, value)| (name.as_str(), *value)).collect();
        let mut grid = read_grid(&mut session.conn, &statement, &arguments, crate::browse::PAGE_SIZE, None).await?;
        if !keyed && grid.more_rows {
            return Err(Issue::Failed.into());
        }
        grid.hidden_columns += hidden;
        Ok(grid)
    })
    .await
}

// ---------------------------------------------------------------------------------------------------------------
// The editor's SELECT (`runSQLServerSelect`, `runSQLServerExplain`).

const EXACT_OBJECT: &str = " AND CONVERT(varbinary(256),s.name)=CONVERT(varbinary(256),@schema)
	AND CONVERT(varbinary(256),o.name)=CONVERT(varbinary(256),@name)
	AND o.type=@kind";

/// A table's identity, which ordinary DDL changes (`sqlServerSelectTableIdentity`).
#[derive(PartialEq)]
struct TableIdentity {
    object_id: i64,
    created: tds::Time,
    modified: tds::Time,
}

impl From<crate::sqlserver_select::Unsupported> for Failure {
    fn from(_: crate::sqlserver_select::Unsupported) -> Self {
        Self::Issue(Issue::SyntaxError)
    }
}

/// `readSQLServerSelectTable`: the one readable ordinary table the SELECT names.
async fn select_table(conn: &mut Conn, schema: &str, name: &str) -> Result<TableIdentity, Failure> {
    let sql =
        format!("SELECT o.object_id,o.create_date,o.modify_date\n\t{LOCAL_TABLE_JOIN}{USER_RELATIONS}{EXACT_OBJECT}{ORDINARY_TABLE}{}", readable_relation());
    let arguments = [("schema", tds::Param::Text(schema)), ("name", tds::Param::Text(name)), ("kind", tds::Param::Text("U"))];
    let (found, _) = rows(conn, &sql, &arguments, usize::MAX).await?;
    let Some(first) = found.first() else { return Err(crate::sqlserver_select::Unsupported.into()) };
    let identity = match first.as_slice() {
        [tds::Value::Int(object_id), tds::Value::Time(created), tds::Value::Time(modified)] => {
            TableIdentity { object_id: *object_id, created: *created, modified: *modified }
        }
        _ => return Err(Issue::Failed.into()),
    };
    if identity.object_id <= 0 || found.len() > 1 {
        return Err(crate::sqlserver_select::Unsupported.into());
    }
    Ok(identity)
}

/// Runs a statement and reads its reply to the end (`ExecContext`).
async fn exec(conn: &mut Conn, sql: &str) -> Result<(), Failure> {
    conn.query(sql, &[]).await?;
    while conn.next().await?.is_some() {}
    Ok(())
}

/// The reply to the editor's SELECT: a preview with its time, a plan, or the parameters it needs.
pub(crate) enum SelectAnswer {
    Preview { grid: crate::postgres::Grid, elapsed_ms: u128 },
    Plan(crate::postgres::Grid),
    Required(Vec<String>),
}

/// `query` and `explain` for SQL Server: the SELECT is checked and its parameters bound before connecting.
pub(crate) async fn select(
    source: &Source,
    sql: &str,
    parameters: Option<&std::collections::BTreeMap<String, crate::parameters::Parameter>>,
    explain: bool,
) -> Result<SelectAnswer, Issue> {
    use crate::sqlserver_select::{Prepared, build, prepare, showplan_batch};
    let plan = match prepare(sql, parameters) {
        Ok(Prepared::Ready(plan)) => *plan,
        Ok(Prepared::Required(names)) => return Ok(SelectAnswer::Required(names)),
        Err(_) => return Err(Issue::SyntaxError),
    };
    let operation = if explain { "explain" } else { "query" };
    with_session(source, operation, async |session, _| {
        let conn = &mut session.conn;
        let before = select_table(conn, &plan.schema, &plan.name).await?;
        let object = crate::browse::Object { schema: plan.schema.clone(), name: plan.name.clone(), kind: "table".into() };
        let columns = browse_columns(conn, &object).await?;
        let built = build(&plan, &columns)?;
        let answer = if explain {
            let batch = showplan_batch(&built.statement, &built.arguments)?;
            // The SET commands are batches of their own on the one connection, around the rebuilt SELECT.
            exec(conn, "SET SHOWPLAN_XML ON").await?;
            let read = read_showplan(conn, &batch).await;
            let off = exec(conn, "SET SHOWPLAN_XML OFF").await;
            let grid = read?;
            off?;
            SelectAnswer::Plan(grid)
        } else {
            let arguments: Vec<(&str, tds::Param<'_>)> = built.arguments.iter().map(|(name, value)| (name.as_str(), value.param())).collect();
            let started = std::time::Instant::now();
            let mut grid = read_grid(conn, &built.statement, &arguments, 200, Some(crate::postgres::QUERY_GRID_BYTES)).await?;
            grid.hidden_columns = built.hidden;
            let elapsed_ms = started.elapsed().as_millis();
            if grid.columns != built.names {
                return Err(crate::sqlserver_select::Unsupported.into());
            }
            SelectAnswer::Preview { grid, elapsed_ms }
        };
        // Ordinary DDL during the read withholds what it saw; this is no lock against an administrator.
        if select_table(conn, &plan.schema, &plan.name).await? != before {
            return Err(crate::sqlserver_select::Unsupported.into());
        }
        Ok(answer)
    })
    .await
}

/// `readSQLServerShowplan`: one result of one XML document, summarized.
async fn read_showplan(conn: &mut Conn, batch: &str) -> Result<crate::postgres::Grid, Failure> {
    conn.query(batch, &[]).await?;
    let (mut results, mut width, mut rows) = (0, 0, Vec::new());
    while let Some(token) = conn.next().await? {
        match token {
            Token::Columns(columns) => {
                results += 1;
                if results == 1 {
                    width = columns.len();
                }
            }
            Token::Row(row) if results == 1 => rows.push(row),
            _ => {}
        }
    }
    let bad = || Failure::Issue(Issue::Failed);
    if results == 0 || width != 1 || rows.is_empty() {
        return Err(bad());
    }
    let tds::Value::Text(document) = &rows[0][0] else { return Err(bad()) };
    let grid = crate::sqlserver_select::summarize_showplan(document).map_err(|_| bad())?;
    if rows.len() > 1 || results > 1 {
        return Err(bad());
    }
    Ok(grid)
}
