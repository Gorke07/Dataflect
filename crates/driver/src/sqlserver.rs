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
