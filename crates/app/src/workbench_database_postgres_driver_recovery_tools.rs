//! Inspect local client tools without sending any connection information.

use std::io::{ErrorKind, Read};
use std::path::Path;
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

use database::QueryCancellation;
use serde::Deserialize;

use super::{Engine, ProbeError, driver_command, driver_path, protocol::pipe_ready, terminate, wait};

const ARG: &str = "--check-database-recovery-tools";
const MAX_REPLY: usize = 256;
const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct RecoveryTools {
    version: u8,
    postgres: bool,
    mysql: bool,
    mariadb: bool,
}

impl RecoveryTools {
    pub(in super::super) fn available(&self, engine: Engine) -> bool {
        match engine {
            Engine::Postgres => self.postgres,
            // A combined MySQL-family session does not identify its flavor
            // locally. The backup operation checks the exact vendor again.
            Engine::Mysql => self.mysql || self.mariadb,
            Engine::SqlServer | Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => false,
        }
    }
}

pub(in super::super) fn check_recovery_tools(cancellation: &QueryCancellation) -> Result<Option<RecoveryTools>, ProbeError> {
    if cancellation.is_cancelled() {
        return Err(ProbeError::Cancelled);
    }
    run(&driver_path()?, cancellation)
}

fn run(path: &Path, cancellation: &QueryCancellation) -> Result<Option<RecoveryTools>, ProbeError> {
    let deadline = Instant::now() + TIMEOUT;
    let mut child = driver_command(path)
        .arg(ARG)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|_| ProbeError::Unavailable)?;
    let result = receipt(&mut child, cancellation, deadline);
    if result.is_err() && child.try_wait().ok().flatten().is_none() {
        terminate(&mut child);
    }
    result
}

fn receipt(child: &mut Child, cancellation: &QueryCancellation, deadline: Instant) -> Result<Option<RecoveryTools>, ProbeError> {
    let mut stdout = child.stdout.take().ok_or(ProbeError::InvalidResponse)?;
    let mut bytes = [0; MAX_REPLY + 1];
    let mut count = 0;
    while count < bytes.len() {
        if cancellation.is_cancelled() {
            return Err(ProbeError::Cancelled);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ProbeError::TimedOut);
        }
        if !pipe_ready(&stdout).map_err(|_| ProbeError::DriverFailed)? {
            std::thread::sleep(remaining.min(Duration::from_millis(20)));
            continue;
        }
        match stdout.read(&mut bytes[count..]) {
            Ok(0) => break,
            Ok(n) => count += n,
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(_) => return Err(ProbeError::DriverFailed),
        }
    }
    if count > MAX_REPLY {
        return Err(ProbeError::InvalidResponse);
    }
    let status = wait(child, || cancellation.is_cancelled(), deadline)?;
    if !status.success() {
        return Err(ProbeError::DriverFailed);
    }
    parse(&bytes[..count])
}

fn parse(bytes: &[u8]) -> Result<Option<RecoveryTools>, ProbeError> {
    // Older companions reply to the unknown standalone operation with this
    // fixed line. The actual recovery action still performs its native gate.
    if bytes == b"{\"error\":\"Invalid database request.\"}\n" {
        return Ok(None);
    }
    if bytes.iter().copied().find(|byte| !byte.is_ascii_whitespace()) != Some(b'{') {
        return Err(ProbeError::InvalidResponse);
    }
    let tools: RecoveryTools = serde_json::from_slice(bytes).map_err(|_| ProbeError::InvalidResponse)?;
    if tools.version != 1 {
        return Err(ProbeError::InvalidResponse);
    }
    Ok(Some(tools))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_tools_require_an_exact_version_and_report_each_vendor() {
        let status = parse(br#"{"version":1,"postgres":false,"mysql":false,"mariadb":true}"#).unwrap().unwrap();
        assert!(!status.available(Engine::Postgres));
        assert!(status.available(Engine::Mysql));
        let status = parse(br#"{"version":1,"postgres":true,"mysql":false,"mariadb":false}"#).unwrap().unwrap();
        assert!(status.available(Engine::Postgres));
        assert!(!status.available(Engine::Mysql));
        assert!(parse(b"{\"error\":\"Invalid database request.\"}\n").unwrap().is_none());
        for bad in [
            br#"{"version":2,"postgres":true,"mysql":true,"mariadb":true}"#.as_slice(),
            br#"[1,true,true,false]"#,
            br#"{"version":1,"postgres":true,"mysql":true}"#,
            br#"{"version":1,"postgres":true,"mysql":true,"mariadb":false,"path":"unexpected"}"#,
            br#"{"version":1,"postgres":true,"mysql":true,"mariadb":false,"mariadb":true}"#,
        ] {
            assert_eq!(parse(bad), Err(ProbeError::InvalidResponse));
        }
    }

    #[cfg(unix)]
    #[test]
    fn recovery_tools_probe_sends_no_request() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let companion = directory.path().join("companion");
        std::fs::write(
            &companion,
            "#!/bin/sh\n[ \"$#\" = 1 ] && [ \"$1\" = '--check-database-recovery-tools' ] || exit 9\nif IFS= read -r input; then exit 9; fi\nprintf '%s\\n' '{\"version\":1,\"postgres\":false,\"mysql\":true,\"mariadb\":false}'\n",
        )
        .unwrap();
        std::fs::set_permissions(&companion, std::fs::Permissions::from_mode(0o700)).unwrap();
        let response = run(&companion, &QueryCancellation::default()).unwrap().unwrap();
        assert!(!response.available(Engine::Postgres));
        assert!(response.available(Engine::Mysql));
    }
}
