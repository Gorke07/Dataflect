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
        tds::Value::Int(number) => Ok(number.to_string()),
        tds::Value::Bool(flag) => Ok(flag.to_string()),
        _ => Err(Failure::Issue(Issue::Failed)),
    }
}

/// Up to `limit` rows of a statement's first result, and whether there were more.
async fn rows(conn: &mut Conn, sql: &str, arguments: &[(&str, tds::Param<'_>)], limit: usize) -> Result<(Vec<Vec<tds::Value>>, bool), Failure> {
    conn.query(sql, arguments).await?;
    let mut found = Vec::new();
    let mut columns = false;
    while let Some(token) = conn.next().await? {
        match token {
            Token::Columns(_) if columns => break,
            Token::Columns(_) => columns = true,
            Token::Row(row) => {
                if found.len() == limit {
                    // The Go driver stops here; the session ends with the operation.
                    return Ok((found, true));
                }
                found.push(row);
            }
            _ => {}
        }
    }
    Ok((found, false))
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
