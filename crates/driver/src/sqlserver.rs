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
    if source.engine != "sqlserver" || !source.direct_tls() || source.uses_ssh() || source.has_client_identity() {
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
        "native-schema-snapshot" | "native-data-snapshot" | "native-data-scan" | "native-data-probe" => Duration::from_secs(30),
        "native-export-csv" | "native-export-jsonl" => Duration::from_secs(90),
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
pub(crate) async fn connect_verified(source: &Source) -> Result<Session, Failure> {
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
pub(crate) async fn with_session<T>(
    source: &Source,
    operation: &str,
    work: impl AsyncFnOnce(&mut Session, Duration) -> Result<T, Failure>,
) -> Result<T, Issue> {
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

pub(crate) const RELATION_JOIN: &str = " FROM sys.objects AS o JOIN sys.schemas AS s ON s.schema_id=o.schema_id";
pub(crate) const LOCAL_TABLE_JOIN: &str = "FROM sys.tables AS o JOIN sys.schemas AS s ON s.schema_id=o.schema_id";
pub(crate) const USER_RELATIONS: &str = " WHERE o.type IN ('U','V') AND o.is_ms_shipped=0
	AND s.name NOT IN (N'sys',N'INFORMATION_SCHEMA')";
pub(crate) const SELECT_PERMISSION: &str = "HAS_PERMS_BY_NAME(QUOTENAME(s.name)+N'.'+QUOTENAME(o.name),'OBJECT','SELECT',QUOTENAME(c.name),'COLUMN')=1";
pub(crate) const ORDINARY_TABLE: &str = " AND DB_ID()>4 AND o.is_external=0 AND o.is_filetable=0 AND o.is_memory_optimized=0 AND o.temporal_type=0 AND NOT EXISTS (SELECT 1 FROM sys.security_predicates AS p JOIN sys.security_policies AS pol ON p.object_id=pol.object_id
		WHERE p.target_object_id=o.object_id AND p.predicate_type=0 AND pol.is_enabled=1)";
/// The system type ids a grid can show (`sqlServerProjectionKinds`), in order.
pub(crate) const PROJECTABLE_TYPES: [u8; 28] =
    [34, 35, 36, 40, 41, 42, 43, 48, 52, 56, 58, 59, 60, 61, 62, 99, 104, 106, 108, 122, 127, 165, 167, 173, 175, 189, 231, 239];

pub(crate) fn readable_relation() -> String {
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
pub(crate) fn scan_text(value: tds::Value) -> Result<String, Failure> {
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
pub(crate) async fn rows(conn: &mut Conn, sql: &str, arguments: &[(&str, tds::Param<'_>)], limit: usize) -> Result<(Vec<Vec<tds::Value>>, bool), Failure> {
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
            && (!(0..=1_000_000).contains(&browse.page) || browse.filters.len() > 5 || browse.sorts.len() > 5 || browse.after.is_some())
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

pub(crate) const EXACT_OBJECT: &str = " AND CONVERT(varbinary(256),s.name)=CONVERT(varbinary(256),@schema)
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

/// An export's session (`streamSQLServerNativeExport`): the table checked before and after `work` streams it.
pub(crate) async fn export_session(
    source: &Source,
    operation: &str,
    plan: &crate::sqlserver_select::Select,
    work: impl AsyncFnOnce(&mut Conn, &[ColumnInfo]) -> Result<u32, Failure>,
) -> Result<u32, Issue> {
    with_session(source, operation, async |session, _| {
        let conn = &mut session.conn;
        let before = select_table(conn, &plan.schema, &plan.name).await?;
        let object = crate::browse::Object { schema: plan.schema.clone(), name: plan.name.clone(), kind: "table".into() };
        let columns = browse_columns(conn, &object).await?;
        let count = work(conn, &columns).await?;
        // "SQL Server did not return the approved export fields."
        if select_table(conn, &plan.schema, &plan.name).await? != before {
            return Err(Issue::Failed.into());
        }
        Ok(count)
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

// ---------------------------------------------------------------------------------------------------------------
// Relation structure (`sqlServerStructure`) and relationships (`sqlServerRelationships`).

pub(crate) fn int(value: &tds::Value) -> Result<i64, Failure> {
    match value {
        tds::Value::Int(number) => Ok(*number),
        _ => Err(Issue::Failed.into()),
    }
}

pub(crate) fn flag(value: &tds::Value) -> Result<bool, Failure> {
    match value {
        tds::Value::Bool(flag) => Ok(*flag),
        tds::Value::Int(number @ (0 | 1)) => Ok(*number == 1),
        _ => Err(Issue::Failed.into()),
    }
}

/// A NULL as `None`, as `sql.NullString` scans it.
pub(crate) fn nullable_text(value: &tds::Value) -> Result<Option<String>, Failure> {
    match value {
        tds::Value::Null => Ok(None),
        other => scan_text(other.clone()).map(Some),
    }
}

fn nullable_flag(value: &tds::Value) -> Result<Option<bool>, Failure> {
    match value {
        tds::Value::Null => Ok(None),
        other => flag(other).map(Some),
    }
}

fn text(value: &tds::Value) -> Result<String, Failure> {
    nullable_text(value)?.ok_or(Failure::Issue(Issue::Failed))
}

/// Whether an object can be opened as a relation: a valid name, and a table or a view.
pub(crate) fn valid_relation(object: &crate::browse::Object, views: bool) -> bool {
    valid_identifier(&object.schema) && valid_identifier(&object.name) && (object.kind == "table" || views && object.kind == "view")
}

const STRUCTURE_UNREADABLE_COLUMNS: &str = "EXISTS (
	SELECT 1 FROM sys.columns AS c WHERE c.object_id=o.object_id
	  AND (c.is_hidden=1 OR CASE WHEN HAS_PERMS_BY_NAME(QUOTENAME(s.name)+N'.'+QUOTENAME(o.name),'OBJECT','SELECT',QUOTENAME(c.name),'COLUMN')=1 THEN 0 ELSE 1 END=1))";

const STRUCTURE_COLUMN_JOINS: &str = " JOIN sys.columns AS c ON c.object_id=o.object_id
	LEFT JOIN sys.computed_columns AS cc ON cc.object_id=c.object_id AND cc.column_id=c.column_id
	LEFT JOIN sys.default_constraints AS dc ON dc.object_id=c.default_object_id AND dc.parent_object_id=o.object_id
	LEFT JOIN sys.types AS t ON t.user_type_id=c.user_type_id
	LEFT JOIN sys.schemas AS ts ON ts.schema_id=t.schema_id
	LEFT JOIN sys.indexes AS ix ON ix.object_id=o.object_id AND ix.is_primary_key=1
	LEFT JOIN sys.index_columns AS ic ON ic.object_id=ix.object_id AND ic.index_id=ix.index_id
		AND ic.column_id=c.column_id AND ic.key_ordinal>0";

fn structure_columns_sql() -> String {
    format!(
        "SELECT TOP (201) o.object_id,c.name,t.name,ts.name,CAST(CASE WHEN c.user_type_id<>c.system_type_id THEN 1 ELSE 0 END AS bit),
	c.max_length,c.precision,c.scale,c.is_nullable,c.is_identity,
	CAST(CASE WHEN c.is_computed=1 OR c.generated_always_type<>0 THEN 1 ELSE 0 END AS bit),
	COALESCE(ic.key_ordinal,0),
	CAST(CASE WHEN c.default_object_id<>0 OR c.is_computed=1 THEN 1 ELSE 0 END AS bit),
	LEFT(CASE WHEN c.is_computed=1 THEN
		CASE WHEN NOT {STRUCTURE_UNREADABLE_COLUMNS} THEN cc.definition END
		ELSE COALESCE(dc.definition,OBJECT_DEFINITION(NULLIF(c.default_object_id,0)))
	END,4097),
	CAST(CASE WHEN c.is_hidden=0 AND {SELECT_PERMISSION} THEN 1 ELSE 0 END AS bit){RELATION_JOIN}{STRUCTURE_COLUMN_JOINS}{USER_RELATIONS}{EXACT_OBJECT}{} ORDER BY c.column_id",
        readable_relation()
    )
}

fn structure_on_id() -> String {
    format!("{USER_RELATIONS}{EXACT_OBJECT} AND o.object_id=@object_id{}", readable_relation())
}

/// A section of a structure within 200 entries and 256 KiB of JSON (`sqlServerStructureSection`).
struct Section<T> {
    rows: Vec<T>,
    size: usize,
    truncated: bool,
}

impl<T: serde::Serialize> Section<T> {
    fn new() -> Self {
        Self { rows: Vec::new(), size: 0, truncated: false }
    }

    fn append(&mut self, value: T) -> bool {
        let encoded = crate::json::go_encoded_len(&value);
        if self.rows.len() == crate::structure::ROW_LIMIT || self.size + encoded + 1 > crate::structure::SECTION_BYTES {
            self.truncated = true;
            return false;
        }
        self.size += encoded + 1;
        self.rows.push(value);
        true
    }
}

/// `sqlServerStructureText`: NUL shown as U+FFFD and the text clipped, either marking it truncated.
fn structure_text(text: &str, limit: usize) -> crate::structure::Text {
    let clean = text.replace('\0', "\u{fffd}");
    let changed = clean != text;
    let mut value = crate::structure::clip(clean, limit);
    value.truncated |= changed;
    value
}

/// `sqlServerStructureType`: the declared type, or empty when it cannot be shown faithfully.
fn structure_type(name: &str, schema: &str, alias: bool, length: i64, precision: i64, scale: i64) -> String {
    if !valid_identifier(name) {
        return String::new();
    }
    if alias {
        // sysname is SQL Server's built-in Unicode identifier type.
        if schema == "sys" && name == "sysname" {
            return name.to_owned();
        }
        let qualified = format!("{}.{}", quote(schema), quote(name));
        if !valid_identifier(schema) || qualified.len() > 512 {
            return String::new();
        }
        return qualified;
    }
    match name {
        "binary" | "varbinary" | "char" | "varchar" | "nchar" | "nvarchar" => {
            if length == -1 && matches!(name, "varbinary" | "varchar" | "nvarchar") {
                return format!("{name}(max)");
            }
            let mut length = length;
            if name == "nchar" || name == "nvarchar" {
                if length % 2 != 0 {
                    return String::new();
                }
                length /= 2;
            }
            if !(1..=8000).contains(&length) {
                return String::new();
            }
            format!("{name}({length})")
        }
        "decimal" | "numeric" if (1..=38).contains(&precision) && (0..=precision).contains(&scale) => format!("{name}({precision},{scale})"),
        "decimal" | "numeric" => String::new(),
        "datetime2" | "datetimeoffset" | "time" if (0..=7).contains(&scale) => format!("{name}({scale})"),
        "datetime2" | "datetimeoffset" | "time" => String::new(),
        "float" if (1..=53).contains(&precision) => format!("{name}({precision})"),
        "float" => String::new(),
        _ => name.to_owned(),
    }
}

/// `relation-structure`: a table's columns, index parts and constraints, or a view's columns and definition.
pub(crate) async fn relation_structure(source: &Source, object: &crate::browse::Object) -> Result<crate::structure::Structure, Issue> {
    use crate::structure::{Constraint, IndexPart, Structure, StructureColumn, TEXT_BYTES, VIEW_BYTES};
    if !valid_relation(object, true) {
        return Err(Issue::Failed);
    }
    with_session(source, "relation-structure", async |session, _| {
        let conn = &mut session.conn;
        let kind = if object.kind == "view" { "V" } else { "U" };
        let mut arguments = vec![("schema", tds::Param::Text(&object.schema)), ("name", tds::Param::Text(&object.name)), ("kind", tds::Param::Text(kind))];
        let (found, _) = rows(conn, &structure_columns_sql(), &arguments, usize::MAX).await?;
        let mut columns = Section::new();
        let mut object_id = 0;
        for row in &found {
            let [
                id,
                name,
                type_name,
                type_schema,
                alias,
                length,
                precision,
                scale,
                nullable,
                identity,
                generated,
                primary_key,
                has_expression,
                expression,
                visible,
            ] = row.as_slice()
            else {
                return Err(Issue::Failed.into());
            };
            let id = int(id)?;
            // "The SQL Server relation structure could not be verified."
            if id <= 0 || object_id != 0 && object_id != id {
                return Err(Issue::Failed.into());
            }
            object_id = id;
            let name = text(name)?;
            let (type_name, type_schema) = (nullable_text(type_name)?, nullable_text(type_schema)?.unwrap_or_default());
            let (alias, length, precision, scale) = (flag(alias)?, int(length)?, int(precision)?, int(scale)?);
            let (nullable, identity, generated, primary_key) = (flag(nullable)?, flag(identity)?, flag(generated)?, int(primary_key)?);
            let (has_expression, expression, visible) = (flag(has_expression)?, nullable_text(expression)?, flag(visible)?);
            let Some(type_name) = type_name.filter(|_| visible && valid_identifier(&name)) else {
                columns.truncated = true;
                continue;
            };
            let data_type = structure_type(&type_name, &type_schema, alias, length, precision, scale);
            if data_type.is_empty() {
                columns.truncated = true;
                continue;
            }
            let mut column = StructureColumn { name, data_type, nullable, default: None, primary_key, identity, generated, hidden: false };
            match expression.filter(|expression| !expression.is_empty()) {
                Some(expression) => column.default = Some(structure_text(&expression, TEXT_BYTES)),
                None if has_expression => columns.truncated = true,
                None => {}
            }
            if !columns.append(column) {
                break;
            }
        }
        if columns.rows.is_empty() {
            return Err(Issue::Failed.into());
        }
        let mut structure = Structure {
            relation: object.clone(),
            columns: columns.rows,
            constraints: Vec::new(),
            indexes: Vec::new(),
            definition: None,
            columns_truncated: columns.truncated,
            constraints_truncated: false,
            indexes_truncated: false,
            timescale: None,
            clickhouse: None,
            redis: None,
            mongodb: None,
        };
        arguments.push(("object_id", tds::Param::Int(object_id)));
        if object.kind == "view" {
            // NULL without enough visibility of the definition, or for an encrypted one.
            let sql = format!("SELECT LEFT(OBJECT_DEFINITION(o.object_id),16385){RELATION_JOIN}{}", structure_on_id());
            let (found, _) = rows(conn, &sql, &arguments, usize::MAX).await?;
            let definition = found.first().and_then(|row| row.first()).ok_or(Failure::Issue(Issue::Failed))?;
            if let Some(definition) = nullable_text(definition)?.filter(|definition| !definition.is_empty()) {
                structure.definition = Some(structure_text(&definition, VIEW_BYTES));
            }
            return Ok(structure);
        }
        // Index predicates and constraint expressions can name columns the login cannot read.
        if structure.columns_truncated {
            (structure.indexes_truncated, structure.constraints_truncated) = (true, true);
            return Ok(structure);
        }
        let all_readable = format!(" AND NOT {STRUCTURE_UNREADABLE_COLUMNS}");
        let sql = format!(
            "SELECT TOP (201) ix.index_id,ix.name,ix.type,ix.is_primary_key,ix.is_unique,
	ix.is_disabled,ix.has_filter,LEFT(ix.filter_definition,4097),
	c.name,ic.is_descending_key,ic.is_included_column{RELATION_JOIN}
	JOIN sys.indexes AS ix ON ix.object_id=o.object_id AND ix.index_id>0 AND ix.is_hypothetical=0
	LEFT JOIN sys.index_columns AS ic ON ic.object_id=ix.object_id AND ic.index_id=ix.index_id
		AND ic.column_id>0 AND (ic.key_ordinal>0 OR ic.is_included_column=1)
	LEFT JOIN sys.columns AS c ON c.object_id=ic.object_id AND c.column_id=ic.column_id{}{all_readable}
	ORDER BY ix.is_primary_key DESC,ix.index_id,ic.is_included_column,ic.key_ordinal,ic.index_column_id",
            structure_on_id()
        );
        let (found, _) = rows(conn, &sql, &arguments, usize::MAX).await?;
        let mut indexes = Section::new();
        let (mut last_id, mut position) = (0, 0);
        for (count, row) in found.iter().enumerate() {
            if count + 1 > crate::structure::ROW_LIMIT {
                indexes.truncated = true;
                break;
            }
            let [id, name, index_type, primary, unique, disabled, filtered, predicate, column, descending, included] = row.as_slice() else {
                return Err(Issue::Failed.into());
            };
            let (id, name, index_type) = (int(id)?, text(name)?, int(index_type)?);
            let (primary, unique, disabled, filtered) = (flag(primary)?, flag(unique)?, flag(disabled)?, flag(filtered)?);
            let (predicate, column) = (nullable_text(predicate)?, nullable_text(column)?);
            let (descending, included) = (nullable_flag(descending)?, nullable_flag(included)?);
            if id != last_id {
                (last_id, position) = (id, 0);
            }
            if id < 1 || !valid_identifier(&name) {
                return Err(Issue::Failed.into());
            }
            let method = match index_type {
                1 => "clustered",
                2 => "nonclustered",
                _ => {
                    indexes.truncated = true;
                    continue;
                }
            };
            let predicate = predicate.filter(|predicate| !predicate.is_empty());
            if filtered && predicate.is_none() {
                indexes.truncated = true;
                continue;
            }
            let (Some(column), Some(descending), Some(included)) = (column.filter(|column| valid_identifier(column)), descending, included) else {
                return Err(Issue::Failed.into());
            };
            let kind = if primary {
                "Primary"
            } else if unique {
                "Unique"
            } else {
                "Index"
            };
            let mut details = vec![if included {
                "Included"
            } else if descending {
                "Descending"
            } else {
                "Ascending"
            }];
            if disabled {
                details.push("Disabled");
            }
            let mut part = IndexPart {
                name,
                kind: kind.into(),
                method: method.into(),
                position: 0,
                key_part: structure_text(&quote(&column), TEXT_BYTES),
                details: String::new(),
                predicate: None,
            };
            if filtered {
                details.push("Partial");
                part.predicate = predicate.map(|predicate| structure_text(&predicate, TEXT_BYTES));
            }
            part.details = details.join(", ");
            position += 1;
            part.position = position;
            if !indexes.append(part) {
                break;
            }
        }
        let sql = format!("{CONSTRAINT_QUERY}{}{all_readable} ORDER BY CONVERT(varbinary(256),q.name)", structure_on_id());
        let (found, _) = rows(conn, &sql, &arguments, usize::MAX).await?;
        let mut constraints = Section::new();
        for (count, row) in found.iter().enumerate() {
            if count + 1 > crate::structure::ROW_LIMIT {
                constraints.truncated = true;
                break;
            }
            let [name, kind, definition] = row.as_slice() else { return Err(Issue::Failed.into()) };
            let (name, kind, definition) = (text(name)?, text(kind)?, nullable_text(definition)?);
            let Some(definition) = definition.filter(|definition| valid_identifier(&name) && !definition.is_empty()) else {
                constraints.truncated = true;
                continue;
            };
            if !constraints.append(Constraint { name, kind, definition: structure_text(&definition, TEXT_BYTES) }) {
                break;
            }
        }
        (structure.indexes, structure.indexes_truncated) = (indexes.rows, indexes.truncated);
        (structure.constraints, structure.constraints_truncated) = (constraints.rows, constraints.truncated);
        Ok(structure)
    })
    .await
}

// The referential action names come from their codes: the catalog's own descriptions carry a fixed collation that
// cannot be joined with names in the database's.
const CONSTRAINT_QUERY: &str = "SELECT TOP (201) q.name,q.kind,LEFT(q.definition,4097) FROM sys.objects AS o JOIN sys.schemas AS s ON s.schema_id=o.schema_id
	CROSS APPLY (
		SELECT kc.name,CASE WHEN kc.type='PK' THEN 'Primary key' ELSE 'Unique' END AS kind,
			(CASE WHEN kc.type='PK' THEN N'PRIMARY KEY (' ELSE N'UNIQUE (' END + key_parts.names + N')') AS definition
		FROM sys.key_constraints AS kc
		JOIN sys.indexes AS ix ON ix.object_id=kc.parent_object_id AND ix.index_id=kc.unique_index_id
		CROSS APPLY (
			SELECT STRING_AGG(CONVERT(nvarchar(max),QUOTENAME(c.name)),N', ') WITHIN GROUP (ORDER BY ic.key_ordinal) AS names
			FROM sys.index_columns AS ic JOIN sys.columns AS c ON c.object_id=ic.object_id AND c.column_id=ic.column_id
			WHERE ic.object_id=ix.object_id AND ic.index_id=ix.index_id AND ic.key_ordinal>0
		) AS key_parts
		WHERE kc.parent_object_id=o.object_id AND kc.type IN ('PK','UQ')
		UNION ALL
		SELECT fk.name,'Foreign key',
			CASE WHEN parts.total>0 AND parts.total=parts.visible AND target.type='U' AND target.is_ms_shipped=0 THEN
				N'FOREIGN KEY (' + parts.local_names + N') REFERENCES ' + QUOTENAME(ns.name) + N'.' + QUOTENAME(target.name) +
				N' (' + parts.target_names + N') ON DELETE ' + CASE fk.delete_referential_action WHEN 0 THEN N'NO ACTION' WHEN 1 THEN N'CASCADE'
	WHEN 2 THEN N'SET NULL' WHEN 3 THEN N'SET DEFAULT' END +
				N' ON UPDATE ' + CASE fk.update_referential_action WHEN 0 THEN N'NO ACTION' WHEN 1 THEN N'CASCADE'
	WHEN 2 THEN N'SET NULL' WHEN 3 THEN N'SET DEFAULT' END
			END
		FROM sys.foreign_keys AS fk
		LEFT JOIN sys.objects AS target ON target.object_id=fk.referenced_object_id
		LEFT JOIN sys.schemas AS ns ON ns.schema_id=target.schema_id
		CROSS APPLY (
			SELECT COUNT(*) AS total,
				SUM(CASE WHEN rc.is_hidden=0 AND
					HAS_PERMS_BY_NAME(QUOTENAME(rns.name)+N'.'+QUOTENAME(ro.name),'OBJECT','SELECT',QUOTENAME(rc.name),'COLUMN')=1
					THEN 1 ELSE 0 END) AS visible,
				STRING_AGG(CONVERT(nvarchar(max),QUOTENAME(lc.name)),N', ') WITHIN GROUP (ORDER BY fc.constraint_column_id) AS local_names,
				STRING_AGG(CONVERT(nvarchar(max),QUOTENAME(rc.name)),N', ') WITHIN GROUP (ORDER BY fc.constraint_column_id) AS target_names
			FROM sys.foreign_key_columns AS fc
			JOIN sys.columns AS lc ON lc.object_id=fc.parent_object_id AND lc.column_id=fc.parent_column_id
			LEFT JOIN sys.columns AS rc ON rc.object_id=fc.referenced_object_id AND rc.column_id=fc.referenced_column_id
			LEFT JOIN sys.objects AS ro ON ro.object_id=fc.referenced_object_id
			LEFT JOIN sys.schemas AS rns ON rns.schema_id=ro.schema_id
			WHERE fc.constraint_object_id=fk.object_id
		) AS parts
		WHERE fk.parent_object_id=o.object_id
		UNION ALL
		SELECT ck.name,'Check',CONVERT(nvarchar(max),N'CHECK ') + ck.definition
		FROM sys.check_constraints AS ck WHERE ck.parent_object_id=o.object_id
	) AS q";

const RELATIONSHIP_MAPPING_LIMIT: usize = 1000;
const RELATIONSHIP_BYTE_LIMIT: usize = 256 * 1024;

fn relationship_sql() -> String {
    format!(
        "WITH focal AS (
	SELECT o.object_id FROM sys.tables AS o JOIN sys.schemas AS s ON s.schema_id=o.schema_id{USER_RELATIONS}{EXACT_OBJECT} AND DB_ID()>4 AND o.is_external=0{}
)
SELECT TOP ({}) focal.object_id,
	CONVERT(bit,CASE WHEN HAS_PERMS_BY_NAME(DB_NAME(),'DATABASE','VIEW DEFINITION')=1
	  AND NOT EXISTS (SELECT 1 FROM sys.database_permissions AS p JOIN sys.user_token AS u ON u.principal_id=p.grantee_principal_id
	    WHERE p.state='D' AND p.permission_name IN ('VIEW DEFINITION','VIEW SECURITY DEFINITION','CONTROL')) THEN 1 ELSE 0 END),
	COALESCE(f.object_id,0), COALESCE(k.constraint_column_id,0), m.key_parts, readable.allowed,
	CASE WHEN readable.allowed=1 THEN ss.name END, CASE WHEN readable.allowed=1 THEN src.name END,
	CASE WHEN readable.allowed=1 THEN ds.name END, CASE WHEN readable.allowed=1 THEN dst.name END,
	CASE WHEN readable.allowed=1 THEN f.name END,
	CASE WHEN readable.allowed=1 THEN sc.name END, CASE WHEN readable.allowed=1 THEN dc.name END,
	COALESCE(f.update_referential_action,-1), COALESCE(f.delete_referential_action,-1)
FROM focal
LEFT JOIN sys.foreign_keys AS f ON f.parent_object_id=focal.object_id OR f.referenced_object_id=focal.object_id
LEFT JOIN sys.foreign_key_columns AS k ON k.constraint_object_id=f.object_id
	AND k.parent_object_id=f.parent_object_id AND k.referenced_object_id=f.referenced_object_id
LEFT JOIN sys.tables AS src ON src.object_id=f.parent_object_id AND src.is_ms_shipped=0 AND src.is_external=0
LEFT JOIN sys.schemas AS ss ON ss.schema_id=src.schema_id AND ss.name NOT IN (N'sys',N'INFORMATION_SCHEMA')
LEFT JOIN sys.columns AS sc ON sc.object_id=src.object_id AND sc.column_id=k.parent_column_id AND sc.is_hidden=0
LEFT JOIN sys.tables AS dst ON dst.object_id=f.referenced_object_id AND dst.is_ms_shipped=0 AND dst.is_external=0
LEFT JOIN sys.schemas AS ds ON ds.schema_id=dst.schema_id AND ds.name NOT IN (N'sys',N'INFORMATION_SCHEMA')
LEFT JOIN sys.columns AS dc ON dc.object_id=dst.object_id AND dc.column_id=k.referenced_column_id AND dc.is_hidden=0
OUTER APPLY (SELECT COUNT(*) AS key_parts FROM sys.index_columns AS ic
	WHERE ic.object_id=dst.object_id AND ic.index_id=f.key_index_id AND ic.key_ordinal>0) AS m
CROSS APPLY (VALUES (CONVERT(bit,CASE WHEN sc.column_id IS NOT NULL AND dc.column_id IS NOT NULL
	AND HAS_PERMS_BY_NAME(QUOTENAME(ss.name)+N'.'+QUOTENAME(src.name),'OBJECT','SELECT',QUOTENAME(sc.name),'COLUMN')=1
	AND HAS_PERMS_BY_NAME(QUOTENAME(ds.name)+N'.'+QUOTENAME(dst.name),'OBJECT','SELECT',QUOTENAME(dc.name),'COLUMN')=1
	THEN 1 ELSE 0 END))) AS readable(allowed)
ORDER BY f.object_id,k.constraint_column_id",
        readable_relation(),
        RELATIONSHIP_MAPPING_LIMIT + 1
    )
}

pub(crate) fn relationship_action(action: i64) -> &'static str {
    match action {
        0 => "NO ACTION",
        1 => "CASCADE",
        2 => "SET NULL",
        3 => "SET DEFAULT",
        _ => "",
    }
}

/// One foreign key as its rows arrive (`sqlServerRelationshipEdge`).
#[derive(Default)]
struct Edge {
    id: i64,
    parts: i64,
    count: i64,
    /// Source, target, name, update and delete actions.
    identity: Option<(crate::browse::Object, crate::browse::Object, String, i64, i64)>,
    columns: Vec<crate::schema::ColumnPair>,
    withheld: bool,
}

/// `object-relationships`: the foreign keys into and out of a table, each whole or not at all.
pub(crate) async fn object_relationships(source: &Source, object: &crate::browse::Object) -> Result<crate::schema::Snapshot, Issue> {
    use crate::schema::{ColumnPair, ForeignKey, Snapshot, Table};
    if !valid_relation(object, false) {
        return Err(Issue::Failed);
    }
    with_session(source, "object-relationships", async |session, _| {
        let arguments = [("schema", tds::Param::Text(&object.schema)), ("name", tds::Param::Text(&object.name)), ("kind", tds::Param::Text("U"))];
        let (found, _) = rows(&mut session.conn, &relationship_sql(), &arguments, usize::MAX).await?;
        let mut snapshot = Snapshot {
            engine: "sqlserver",
            tables: Vec::new(),
            schema_name: String::new(),
            namespaces: Vec::new(),
            scope_complete: None,
            relationships_limited: false,
            migration_relation_names: None,
        };
        let add_table = |snapshot: &mut Snapshot, item: &crate::browse::Object| -> usize {
            if let Some(index) = snapshot.tables.iter().position(|table| table.object == *item) {
                return index;
            }
            snapshot.tables.push(Table {
                object: item.clone(),
                columns: Vec::new(),
                facets: Default::default(),
                foreign_keys: Vec::new(),
                migration_append: None,
                migration_indexes: None,
                limitations: Vec::new(),
            });
            snapshot.tables.len() - 1
        };
        add_table(&mut snapshot, object);
        let flush = |snapshot: &mut Snapshot, edge: &Edge| {
            if edge.id == 0 {
                return;
            }
            let Some((source, target, name, update, delete)) = edge.identity.as_ref().filter(|_| !edge.withheld && edge.count == edge.parts) else {
                snapshot.relationships_limited = true;
                return;
            };
            let index = add_table(snapshot, source);
            add_table(snapshot, target);
            snapshot.tables[index].foreign_keys.push(ForeignKey {
                name: name.clone(),
                target_schema: target.schema.clone(),
                target_name: target.name.clone(),
                columns: edge.columns.clone(),
                on_update: relationship_action(*update).into(),
                on_delete: relationship_action(*delete).into(),
                match_type: "NONE".into(),
            });
        };
        let incomplete = || Failure::Issue(Issue::Failed);
        let mut edge = Edge::default();
        let (mut focal, mut metadata_bytes, mut seen_empty) = (0, 0, false);
        for (index, row) in found.iter().enumerate() {
            if index + 1 > RELATIONSHIP_MAPPING_LIMIT {
                // "Relationship inspection supports up to 1000 foreign-key column mappings."
                return Err(incomplete());
            }
            let [current, complete, id, order, parts, readable, source_schema, source_name, target_schema, target_name, name, from, to, update, delete] =
                row.as_slice()
            else {
                return Err(incomplete());
            };
            let (current, complete, id, order, parts, readable) = (int(current)?, flag(complete)?, int(id)?, int(order)?, int(parts)?, flag(readable)?);
            let names = [source_schema, source_name, target_schema, target_name, name, from, to].map(nullable_text);
            let (update, delete) = (int(update)?, int(delete)?);
            if current <= 0 || focal != 0 && current != focal {
                return Err(incomplete());
            }
            focal = current;
            snapshot.relationships_limited |= !complete;
            if id == 0 && index == 0 {
                if order != 0 || parts != 0 || readable {
                    return Err(incomplete());
                }
                // The placeholder for a readable table without foreign keys.
                seen_empty = true;
                continue;
            }
            if seen_empty || id <= 0 || id < edge.id {
                return Err(incomplete());
            }
            if id != edge.id {
                flush(&mut snapshot, &edge);
                edge = Edge { id, parts, ..Edge::default() };
            }
            edge.count += 1;
            if !readable || order != edge.count || parts != edge.parts || parts <= 0 || parts > RELATIONSHIP_MAPPING_LIMIT as i64 || order > parts {
                edge.withheld = true;
                continue;
            }
            let mut fields = Vec::with_capacity(7);
            for field in names {
                let field = field?;
                if !field.as_deref().is_some_and(valid_identifier) {
                    edge.withheld = true;
                }
                let field = field.unwrap_or_default();
                metadata_bytes += field.len();
                fields.push(field);
            }
            if metadata_bytes > RELATIONSHIP_BYTE_LIMIT {
                // "The selected object's relationship metadata exceeds 256 KiB."
                return Err(incomplete());
            }
            let [source_schema, source_name, target_schema, target_name, name, from, to] = <[String; 7]>::try_from(fields).map_err(|_| incomplete())?;
            let identity = (
                crate::browse::Object { schema: source_schema, name: source_name, kind: "table".into() },
                crate::browse::Object { schema: target_schema, name: target_name, kind: "table".into() },
                name,
                update,
                delete,
            );
            if identity.0 != *object && identity.1 != *object
                || relationship_action(update).is_empty()
                || relationship_action(delete).is_empty()
                || !edge.columns.is_empty() && edge.identity.as_ref() != Some(&identity)
                || edge.columns.iter().any(|pair| pair.from == from || pair.to.as_deref() == Some(to.as_str()))
            {
                edge.withheld = true;
            }
            if !edge.withheld {
                edge.identity = Some(identity);
                edge.columns.push(ColumnPair { from, to: Some(to) });
            }
        }
        if focal == 0 {
            return Err(Issue::Failed.into());
        }
        flush(&mut snapshot, &edge);
        if crate::json::go_encoded_len(&snapshot) > RELATIONSHIP_BYTE_LIMIT {
            return Err(incomplete());
        }
        Ok(snapshot)
    })
    .await
}
