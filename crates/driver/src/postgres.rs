//! PostgreSQL connections (`connectWithOptions` in `connections.go`) and the operations answered here.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use tokio_postgres::config::SslMode;
use tokio_postgres::types::{FromSql, Type};

use crate::issue::Issue;
use crate::parameters;
use crate::source::{Source, valid_server_host};
use crate::spans::{self, Span};
use crate::ssh;
use crate::tls::{self, PostgresTls};
use crate::values::{self, Value};

/// The `application_name` every connection reports, so administrators can tell Dataflect sessions apart.
const APPLICATION_NAME: &str = "Dataflect Database Manager";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// The budget of an operation without its own limit (`operationTimeout`).
pub(crate) const DEFAULT_OPERATION_TIMEOUT: Duration = Duration::from_secs(12);
/// How long a finished session waits for the server to see its Terminate message.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);
/// How long a cancel request may take, as pgx's `DeadlineDelay` for read-only connections.
const CANCEL_TIMEOUT: Duration = Duration::from_millis(500);

/// The statement timeout for an operation budget: two seconds under it, but at least half of it.
fn statement_timeout(budget: Duration) -> Duration {
    budget.saturating_sub(Duration::from_secs(2)).max(budget / 2)
}

/// Where a failure happened: connection failures that are not a server error or TLS map to `connection_failed`,
/// later ones to `failed` unless the connection itself broke.
#[derive(Clone, Copy)]
enum Phase {
    Connect,
    Session,
}

fn issue(error: &tokio_postgres::Error, phase: Phase) -> Issue {
    if let Some(server) = error.as_db_error() {
        return Issue::from_sqlstate(server.code().code(), server.message());
    }
    if tls::is_tls_failure(error) {
        return Issue::TlsFailed;
    }
    match phase {
        Phase::Connect => Issue::ConnectionFailed,
        Phase::Session if error.is_closed() || has_io_source(error) => Issue::ConnectionFailed,
        Phase::Session => Issue::Failed,
    }
}

pub(crate) fn session_issue(error: tokio_postgres::Error) -> Issue {
    issue(&error, Phase::Session)
}

fn has_io_source(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut next = Some(error);
    while let Some(error) = next {
        if error.is::<std::io::Error>() {
            return true;
        }
        next = error.source();
    }
    false
}

/// The operation budget and SIGTERM, which both stop an operation as the Go driver's context does.
pub(crate) struct Limits {
    deadline: Instant,
    #[cfg(unix)]
    terminate: Option<tokio::signal::unix::Signal>,
}

impl Limits {
    /// With `sigterm`, starts listening for SIGTERM now, so a signal during the operation cancels it instead of
    /// ending the process; without it SIGTERM keeps its default action.
    pub(crate) fn new(deadline: Instant, sigterm: bool) -> Self {
        #[cfg(not(unix))]
        let _ = sigterm;
        Self {
            deadline,
            #[cfg(unix)]
            terminate: if sigterm { tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok() } else { None },
        }
    }

    pub(crate) async fn run<T, E: From<Issue>>(&mut self, work: impl Future<Output = Result<T, E>>) -> Result<T, E> {
        #[cfg(unix)]
        let terminate = async {
            match self.terminate.as_mut() {
                Some(signal) => {
                    signal.recv().await;
                }
                None => std::future::pending().await,
            }
        };
        #[cfg(not(unix))]
        let terminate = std::future::pending::<()>();
        tokio::select! {
            result = tokio::time::timeout_at(self.deadline.into(), work) => result.unwrap_or_else(|_| Err(Issue::Timeout.into())),
            () = terminate => Err(Issue::Cancelled.into()),
            // The Windows cancellation event stops the work as SIGTERM does.
            () = crate::cancel_event::cancelled() => Err(Issue::Cancelled.into()),
        }
    }
}

/// An operation's error: an [`Issue`], or a type that can hold one and tells when the limits stopped the work.
pub(crate) trait Failure: From<Issue> {
    fn interrupted(&self) -> bool;

    /// The error for a connection that could not be made, including one whose own connect timeout ran out.
    fn connect_failed(issue: Issue) -> Self {
        Self::from(issue)
    }
}

impl Failure for Issue {
    fn interrupted(&self) -> bool {
        matches!(self, Issue::Timeout | Issue::Cancelled)
    }
}

/// A connected session. [`Session::close`] ends it cleanly; dropping it cuts the connection.
pub(crate) struct Session {
    pub(crate) client: tokio_postgres::Client,
    connection: tokio::task::JoinHandle<()>,
    tls: PostgresTls,
    bastion: Option<ssh::Bastion>,
}

impl Session {
    /// Send Terminate and wait briefly for the connection to end, as database/sql does when it closes a connection,
    /// so the server logs an ordinary disconnect.
    pub(crate) async fn close(self) {
        let Self { client, mut connection, .. } = self;
        drop(client);
        if tokio::time::timeout(CLOSE_TIMEOUT, &mut connection).await.is_err() {
            connection.abort();
        }
    }

    /// Ask the server to stop the running statement on a second connection, as pgx does for a read-only connection
    /// whose context ends, so the server does not go on working for nobody. Through a bastion, the second connection
    /// is a second forwarding.
    pub(crate) async fn cancel(&self) {
        let token = self.client.cancel_token();
        let cancel = async {
            match &self.bastion {
                Some(bastion) => {
                    if let Ok(forward) = bastion.dial() {
                        let _ = token.cancel_query_raw(forward, self.tls.clone()).await;
                    }
                }
                None => {
                    let _ = token.cancel_query(self.tls.clone()).await;
                }
            }
        };
        let _ = tokio::time::timeout(CANCEL_TIMEOUT, cancel).await;
    }
}

/// The checked settings of a connection, before any network traffic.
pub(crate) struct Settings {
    tls: PostgresTls,
    bastion: Option<ssh::Bastion>,
}

/// Check the connection settings as `connectWithOptions` does when the Go driver opens its connection pool, before
/// any operation looks at its request: the bastion, the server's name and address, then TLS.
pub(crate) fn settings(source: &Source) -> Result<Settings, Issue> {
    let bastion = ssh::Bastion::configure(source).map_err(Issue::Ssh)?;
    if !source.complete() || !valid_server_host(&source.host) {
        return Err(Issue::Failed);
    }
    let identity = if source.has_client_identity() {
        let chain = source.client_certificate_pem.as_deref().unwrap_or_default();
        let key = source.client_private_key_pem.as_deref().unwrap_or_default();
        Some(crate::identity::Presenter::new(crate::identity::Identity::new(chain, key).map_err(|_| Issue::TlsFailed)?))
    } else {
        None
    };
    let config = tls::client_config(source.ca_bundle(), identity.clone()).map_err(|_| Issue::TlsFailed)?;
    let tls = PostgresTls::new(config, tls::server_name(&source.host).map_err(|_| Issue::TlsFailed)?, identity);
    Ok(Settings { tls, bastion })
}

/// The connection settings pgx gets, with the given statement timeout.
fn config(source: &Source, statement_timeout: Duration) -> tokio_postgres::Config {
    let mut config = tokio_postgres::Config::new();
    config
        .host(&source.host)
        .port(source.port)
        .user(&source.user)
        // Always send the password, even an empty one, so the server answers the login as it would for pgx.
        .password(&source.password)
        .dbname(&source.database)
        .application_name(APPLICATION_NAME)
        .options(format!("-c statement_timeout={} -c lock_timeout=5000 -c standard_conforming_strings=on", statement_timeout.as_millis()))
        .ssl_mode(SslMode::Require)
        .connect_timeout(CONNECT_TIMEOUT);
    config
}

/// A direct connection whose statement timeout is `statement_timeout` exactly (a query timeout in Go's
/// `connectWithOptions`), and the server address it reached, as Go reads it from the socket.
pub(crate) async fn connect_with_peer(source: &Source, statement_timeout: Duration) -> Result<(Session, std::net::IpAddr), Issue> {
    let Settings { tls, bastion } = settings(source)?;
    if bastion.is_some() {
        return Err(Issue::Failed);
    }
    let config = config(source, statement_timeout);
    let connected = async {
        let stream = tokio::net::TcpStream::connect((source.host.as_str(), source.port)).await.map_err(|_| Issue::ConnectionFailed)?;
        let peer = stream.peer_addr().map_err(|_| Issue::ConnectionFailed)?;
        let (client, connection) = config.connect_raw(stream, tls.clone()).await.map_err(|error| issue(&error, Phase::Connect))?;
        crate::cockroach::check_server(source, connection.parameter(crate::cockroach::VERSION_PARAMETER))?;
        Ok::<_, Issue>((client, connection, peer))
    };
    let (client, connection, peer) = tokio::time::timeout(CONNECT_TIMEOUT, connected).await.map_err(|_| Issue::Timeout)??;
    if let std::net::SocketAddr::V6(address) = peer
        && address.scope_id() != 0
    {
        return Err(Issue::Failed);
    }
    let connection = tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok((Session { client, connection, tls, bastion: None }, peer.ip().to_canonical()))
}

/// Every session checks, from the parameters the server sent at login, that it reached the engine the connection
/// names ([`crate::cockroach::check_server`]) before any statement runs; a mismatch drops the connection unused.
async fn connect(source: &Source, budget: Duration) -> Result<Session, Issue> {
    let Settings { tls, bastion } = settings(source)?;
    let config = config(source, statement_timeout(budget));
    // As pgx's connect_timeout, the limit covers the forwarding or TCP, TLS and the login, and running out of it is a
    // timeout.
    let (client, connection) = match &bastion {
        Some(bastion) => {
            let forward = bastion.dial().map_err(Issue::Ssh)?;
            let state = forward.state();
            let connected = tokio::time::timeout(CONNECT_TIMEOUT, config.connect_raw(forward, tls.clone())).await.map_err(|_| Issue::Timeout)?;
            let (client, connection) = connected.map_err(|error| {
                // A forwarding that ended before the database answered: the bastion refused the host key, the login
                // or the forwarding (`sshDatabaseConnector.Connect`).
                if state.failed_before_database() { Issue::Ssh(state.failure()) } else { issue(&error, Phase::Connect) }
            })?;
            crate::cockroach::check_server(source, connection.parameter(crate::cockroach::VERSION_PARAMETER))?;
            (
                client,
                tokio::spawn(async move {
                    let _ = connection.await;
                }),
            )
        }
        None => {
            let (client, connection) = tokio::time::timeout(CONNECT_TIMEOUT, config.connect(tls.clone()))
                .await
                .map_err(|_| Issue::Timeout)?
                .map_err(|error| issue(&error, Phase::Connect))?;
            crate::cockroach::check_server(source, connection.parameter(crate::cockroach::VERSION_PARAMETER))?;
            (
                client,
                tokio::spawn(async move {
                    let _ = connection.await;
                }),
            )
        }
    };
    Ok(Session { client, connection, tls, bastion })
}

/// Connect, run `work` on the session within the limits, and close the session. When the limits stop the work,
/// the server is asked to cancel it first.
pub(crate) async fn with_session<T, E: Failure>(source: &Source, budget: Duration, work: impl AsyncFnOnce(&Session) -> Result<T, E>) -> Result<T, E> {
    with_session_interrupts(source, budget, Interrupts { sigterm: true, cancel: true }, work).await
}

/// What stops an operation besides its budget, and how the server learns of it.
pub(crate) struct Interrupts {
    /// SIGTERM cancels the operation; otherwise it ends the process, as it does the Go driver when it does not
    /// listen for the signal.
    pub sigterm: bool,
    /// An interrupted statement is cancelled on a second connection, as pgx does for a read-only connection;
    /// otherwise the connection is only closed, as pgx's default context watcher does.
    pub cancel: bool,
}

/// [`with_session`] with the given interrupts.
pub(crate) async fn with_session_interrupts<T, E: Failure>(
    source: &Source,
    budget: Duration,
    interrupts: Interrupts,
    work: impl AsyncFnOnce(&Session) -> Result<T, E>,
) -> Result<T, E> {
    with_session_until(source, budget, Instant::now() + budget, interrupts, work).await
}

/// [`with_session_interrupts`] with the statement timeout of `budget` but ending at `deadline`, for an operation
/// whose sessions share one budget, as the Go driver's connections share its context.
pub(crate) async fn with_session_until<T, E: Failure>(
    source: &Source,
    budget: Duration,
    deadline: Instant,
    interrupts: Interrupts,
    work: impl AsyncFnOnce(&Session) -> Result<T, E>,
) -> Result<T, E> {
    let mut limits = Limits::new(deadline, interrupts.sigterm);
    let session = limits.run(async { connect(source, budget).await.map_err(E::connect_failed) }).await?;
    let result = limits.run(work(&session)).await;
    if interrupts.cancel && result.as_ref().is_err_and(Failure::interrupted) {
        session.cancel().await;
    }
    session.close().await;
    result
}

/// `verify-profile`: connect over verified TLS and confirm that a read-only transaction works
/// (`connectionDiagnostics`).
pub async fn verify_profile(source: &Source) -> Result<(), Issue> {
    with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| {
        session.client.batch_execute("BEGIN READ ONLY").await.map_err(session_issue)?;
        let row = session
            .client
            .query_one("SELECT current_setting('server_version'), current_database(), current_user, current_setting('transaction_read_only')", &[])
            .await
            .map_err(session_issue)?;
        let read_only: String = row.try_get(3).map_err(session_issue)?;
        if read_only != "on" {
            // "PostgreSQL did not verify the read-only transaction."
            return Err(Issue::Failed);
        }
        session.client.batch_execute("ROLLBACK").await.map_err(session_issue)
    })
    .await
}

/// The most columns a grid shows; the rest are counted in `hidden_columns`.
pub(crate) const COLUMN_LIMIT: usize = 32;
/// The rows of a query preview.
pub(crate) const QUERY_ROW_LIMIT: usize = 200;
/// The encoded size of a query preview grid, kept below the view and CSV limits.
pub(crate) const QUERY_GRID_BYTES: usize = (3 << 20) - 1024;
/// The longest SQL a query preview accepts.
pub(crate) const MAX_SQL_BYTES: usize = 128 * 1024;

/// A result grid (`grid`).
#[derive(Debug, PartialEq, Eq, serde::Serialize)]
pub struct Grid {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
    pub more_rows: bool,
    pub hidden_columns: usize,
}

/// A column value as it came from the server, in the format [`values::result_format`] asked for.
pub(crate) struct Raw<'a>(pub(crate) Option<&'a [u8]>);

impl<'a> FromSql<'a> for Raw<'a> {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Self(Some(raw)))
    }

    fn from_sql_null(_: &Type) -> Result<Self, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Self(None))
    }

    fn accepts(_: &Type) -> bool {
        true
    }
}

/// Run `sql` with text parameters and collect up to `limit` rows into a grid (`collectGridWithBudget`), keeping the
/// encoded grid within `byte_limit` when there is one.
pub(crate) async fn collect_grid(
    client: &tokio_postgres::Client,
    sql: &str,
    params: &[Option<&str>],
    limit: usize,
    byte_limit: Option<usize>,
) -> Result<Grid, Issue> {
    let statement = client.prepare(sql).await.map_err(session_issue)?;
    collect_prepared(client, &statement, params, limit, byte_limit).await
}

/// [`collect_grid`] for a statement prepared before.
pub(crate) async fn collect_prepared(
    client: &tokio_postgres::Client,
    statement: &tokio_postgres::Statement,
    params: &[Option<&str>],
    limit: usize,
    byte_limit: Option<usize>,
) -> Result<Grid, Issue> {
    collect_rows(client, statement, params, limit, byte_limit, false).await.map(|(grid, _)| grid)
}

/// [`collect_grid`] for a statement whose last column is text kept out of the grid, such as the time of each row
/// of a hypertable read newest first. Returns that column for the rows in the grid.
pub(crate) async fn collect_grid_with_trailing(
    client: &tokio_postgres::Client,
    sql: &str,
    params: &[Option<&str>],
    limit: usize,
) -> Result<(Grid, Vec<Option<String>>), Issue> {
    let statement = client.prepare(sql).await.map_err(session_issue)?;
    collect_rows(client, &statement, params, limit, None, true).await
}

async fn collect_rows(
    client: &tokio_postgres::Client,
    statement: &tokio_postgres::Statement,
    params: &[Option<&str>],
    limit: usize,
    byte_limit: Option<usize>,
    trailing: bool,
) -> Result<(Grid, Vec<Option<String>>), Issue> {
    // pgx refuses to run a statement with a different number of arguments than it has parameters.
    if statement.params().len() != params.len() {
        return Err(Issue::Failed);
    }
    let all = statement.columns();
    let columns = &all[..all.len().saturating_sub(usize::from(trailing))];
    if columns.is_empty() {
        // "This statement did not return any columns."
        return Err(Issue::Failed);
    }
    let types: Vec<u32> = columns.iter().map(|column| column.type_().oid()).collect();
    let mut formats: Vec<i16> = types.iter().map(|&oid| values::result_format(oid)).collect();
    if trailing {
        formats.push(0);
    }
    let mut kept = Vec::new();
    let visible = columns.len().min(COLUMN_LIMIT);
    let mut grid = Grid {
        columns: columns[..visible].iter().map(|column| column.name().to_owned()).collect(),
        rows: Vec::new(),
        more_rows: false,
        hidden_columns: columns.len() - visible,
    };
    let mut remaining = match byte_limit {
        Some(limit) => Some(limit.checked_sub(crate::json::go_encoded_len(&grid)).ok_or(Issue::Failed)?),
        None => None,
    };
    let stream = client.query_raw_with_result_formats_nullable(statement, params, &formats).await.map_err(session_issue)?;
    let mut stream = std::pin::pin!(stream);
    let mut collecting = true;
    // Read to the end even after the grid is full: pgx drains the rest when the rows are closed, and an error in a
    // later row still fails the request.
    while let Some(row) = std::future::poll_fn(|context| futures_util::Stream::poll_next(stream.as_mut(), context)).await {
        let row = row.map_err(session_issue)?;
        if !collecting {
            continue;
        }
        if grid.rows.len() == limit {
            grid.more_rows = true;
            collecting = false;
            continue;
        }
        let cells = (0..visible)
            .map(|index| {
                let raw: Raw = row.try_get(index).map_err(session_issue)?;
                values::cell(types[index], raw.0).map_err(|()| Issue::Failed)
            })
            .collect::<Result<Vec<_>, _>>()?;
        if let Some(remaining) = remaining.as_mut() {
            let cost = crate::json::go_encoded_len(&cells) + usize::from(!grid.rows.is_empty());
            if cost > *remaining {
                grid.more_rows = true;
                collecting = false;
                continue;
            }
            *remaining -= cost;
        }
        if trailing {
            let raw: Raw = row.try_get(columns.len()).map_err(session_issue)?;
            kept.push(raw.0.map(|text| String::from_utf8(text.to_vec())).transpose().map_err(|_| Issue::Failed)?);
        }
        grid.rows.push(cells);
    }
    Ok((grid, kept))
}

/// A workspace query or plan request (`runQueryRequest`): the editor's text, the statement at the cursor when one is
/// given with the span the editor expects, and the values of its `{{name}}` parameters.
pub struct QueryText<'a> {
    pub sql: &'a str,
    pub cursor: Option<usize>,
    pub span: Option<Span>,
    pub parameters: Option<&'a BTreeMap<String, parameters::Parameter>>,
}

/// What a query request yields: rows, or the parameter names the editor must fill in first.
pub enum Answer {
    Preview { grid: Grid, elapsed_ms: u128, span: Option<Span> },
    Required { names: Vec<String>, span: Option<Span> },
}

/// What the statement is checked as (`readQueryPurpose`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Purpose {
    Workspace,
    Explain,
    Bound,
    Cursor,
}

/// `runQueryRequest` for `query` (`plan` false) or `explain` on PostgreSQL.
pub async fn run_query(source: &Source, request: &QueryText<'_>, plan: bool) -> Result<Answer, Issue> {
    settings(source)?;
    let sql = request.sql;
    if sql.trim().is_empty() || sql.len() > MAX_SQL_BYTES {
        return Err(Issue::Failed);
    }
    with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| {
        let client = &session.client;
        client.batch_execute("BEGIN READ ONLY").await.map_err(session_issue)?;
        let mut purpose = if plan { Purpose::Explain } else { Purpose::Workspace };
        let mut statement = sql;
        let mut span = None;
        if let Some(cursor) = request.cursor {
            let standard = client.simple_query("SHOW standard_conforming_strings").await.map_err(session_issue)?;
            let on = standard.iter().any(|message| matches!(message, tokio_postgres::SimpleQueryMessage::Row(row) if row.get(0) == Some("on")));
            if !on {
                return Err(Issue::Failed);
            }
            let resolved = spans::at_cursor(sql, cursor).map_err(|_| Issue::Failed)?;
            if resolved.start >= resolved.end || request.span.is_some_and(|expected| expected != resolved) {
                return Err(Issue::Failed);
            }
            span = Some(resolved);
            statement = &sql[resolved.start..resolved.end];
            purpose = Purpose::Cursor;
        }
        let mut text = statement.to_owned();
        let mut arguments = Vec::new();
        let mut required = Vec::new();
        if request.parameters.is_some() || statement.contains("{{") {
            let sites = if statement.contains("{{") { parameters::sites(statement).map_err(|_| Issue::Failed)? } else { Vec::new() };
            let bound = parameters::bind(statement, &sites, request.parameters).map_err(|()| Issue::Failed)?;
            (text, arguments, required) = (bound.sql, bound.arguments, bound.required);
            if purpose == Purpose::Workspace && (!arguments.is_empty() || !required.is_empty()) {
                purpose = Purpose::Bound;
            }
        }
        let allowed = match purpose {
            Purpose::Workspace => crate::sql_check::read_query_allowed(&text),
            Purpose::Explain => crate::sql_check::explain_allowed(&text),
            Purpose::Bound | Purpose::Cursor => crate::sql_check::bound_allowed(&text),
        };
        if !allowed {
            return Err(Issue::Failed);
        }
        if request.parameters.is_none() && !required.is_empty() {
            return Ok(Answer::Required { names: required, span });
        }
        if purpose == Purpose::Explain {
            text = format!("EXPLAIN {text}");
        }
        let byte_limit = if plan { None } else { Some(QUERY_GRID_BYTES) };
        let arguments: Vec<Option<&str>> = arguments.iter().map(Option::as_deref).collect();
        let started = Instant::now();
        let grid = collect_grid(client, &text, &arguments, QUERY_ROW_LIMIT, byte_limit).await?;
        let elapsed_ms = started.elapsed().as_millis();
        // The Go driver rolls back in a deferred call and ignores its result.
        let _ = client.batch_execute("ROLLBACK").await;
        Ok(Answer::Preview { grid, elapsed_ms, span })
    })
    .await
}

/// The sessions a session activity view lists (`sessionActivityLimit`).
const SESSION_ACTIVITY_LIMIT: usize = 100;

/// `session-activity` and `native-postgres-session-activity` (`readSessionActivity`): the other client sessions of the
/// same login in the same database, the second with the sessions blocking each.
pub async fn session_activity(source: &Source, blockers: bool) -> Result<Grid, Issue> {
    settings(source)?;
    with_session(source, DEFAULT_OPERATION_TIMEOUT, async |session| {
        let client = &session.client;
        client.batch_execute("BEGIN READ ONLY").await.map_err(session_issue)?;
        let statement = if blockers { crate::catalog_sql::SESSION_ACTIVITY_BLOCKERS } else { crate::catalog_sql::SESSION_ACTIVITY };
        let grid = collect_grid(client, statement, &[], SESSION_ACTIVITY_LIMIT, None).await?;
        // The Go driver rolls back in a deferred call and ignores its result.
        let _ = client.batch_execute("ROLLBACK").await;
        Ok(grid)
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statement_timeouts_follow_the_budget() {
        assert_eq!(statement_timeout(Duration::from_secs(12)), Duration::from_secs(10));
        assert_eq!(statement_timeout(Duration::from_secs(2)), Duration::from_secs(1));
        assert_eq!(statement_timeout(Duration::from_secs(90)), Duration::from_secs(88));
    }
}
