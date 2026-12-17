//! PostgreSQL connections (`connectWithOptions` in `connections.go`) and the operations answered here.

use std::time::Duration;

use tokio_postgres::config::SslMode;

use crate::issue::Issue;
use crate::source::{Source, valid_server_host};
use crate::tls::{self, PostgresTls};

/// The `application_name` every connection reports, so administrators can tell Dataflect sessions apart.
const APPLICATION_NAME: &str = "Dataflect Database Manager";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// The budget of an operation without its own limit (`operationTimeout`).
const DEFAULT_OPERATION_TIMEOUT: Duration = Duration::from_secs(12);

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

/// How long a finished session waits for the server to see its Terminate message.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

/// A connected session. [`Session::close`] ends it cleanly; dropping it cuts the connection.
struct Session {
    client: tokio_postgres::Client,
    connection: tokio::task::JoinHandle<()>,
}

impl Session {
    /// Send Terminate and wait briefly for the connection to end, as database/sql does when it closes a connection,
    /// so the server logs an ordinary disconnect.
    async fn close(self) {
        let Self { client, mut connection } = self;
        drop(client);
        if tokio::time::timeout(CLOSE_TIMEOUT, &mut connection).await.is_err() {
            connection.abort();
        }
    }
}

async fn connect(source: &Source, budget: Duration) -> Result<Session, Issue> {
    if !source.complete() || !valid_server_host(&source.host) {
        return Err(Issue::Failed);
    }
    let tls =
        PostgresTls::new(tls::client_config(source.ca_bundle()).map_err(|_| Issue::TlsFailed)?, tls::server_name(&source.host).map_err(|_| Issue::TlsFailed)?);
    let mut config = tokio_postgres::Config::new();
    config
        .host(&source.host)
        .port(source.port)
        .user(&source.user)
        // Always send the password, even an empty one, so the server answers the login as it would for pgx.
        .password(&source.password)
        .dbname(&source.database)
        .application_name(APPLICATION_NAME)
        .options(format!("-c statement_timeout={} -c lock_timeout=5000 -c standard_conforming_strings=on", statement_timeout(budget).as_millis()))
        .ssl_mode(SslMode::Require)
        .connect_timeout(CONNECT_TIMEOUT);
    // As pgx's connect_timeout, the limit covers TCP, TLS and the login, and running out of it is a timeout.
    let (client, connection) =
        tokio::time::timeout(CONNECT_TIMEOUT, config.connect(tls)).await.map_err(|_| Issue::Timeout)?.map_err(|error| issue(&error, Phase::Connect))?;
    let connection = tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok(Session { client, connection })
}

/// Run `work` within the operation budget, stopping early on SIGTERM as the Go driver's signal context does.
async fn bounded<T>(budget: Duration, work: impl Future<Output = Result<T, Issue>>) -> Result<T, Issue> {
    let terminate = async {
        #[cfg(unix)]
        if let Ok(mut signal) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            signal.recv().await;
            return;
        }
        std::future::pending::<()>().await;
    };
    tokio::select! {
        result = tokio::time::timeout(budget, work) => result.unwrap_or(Err(Issue::Timeout)),
        () = terminate => Err(Issue::Cancelled),
    }
}

/// `verify-profile`: connect over verified TLS and confirm that a read-only transaction works
/// (`connectionDiagnostics`).
pub async fn verify_profile(source: &Source) -> Result<(), Issue> {
    let budget = DEFAULT_OPERATION_TIMEOUT;
    bounded(budget, async {
        let session = connect(source, budget).await?;
        let failed = |error: tokio_postgres::Error| issue(&error, Phase::Session);
        session.client.batch_execute("BEGIN READ ONLY").await.map_err(failed)?;
        let row = session
            .client
            .query_one("SELECT current_setting('server_version'), current_database(), current_user, current_setting('transaction_read_only')", &[])
            .await
            .map_err(failed)?;
        let read_only: String = row.try_get(3).map_err(failed)?;
        if read_only != "on" {
            // "PostgreSQL did not verify the read-only transaction."
            return Err(Issue::Failed);
        }
        session.client.batch_execute("ROLLBACK").await.map_err(failed)?;
        session.close().await;
        Ok(())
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
