//! Stream a server database archive to the companion and validate its bounded receipt.

use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;

const ARCHIVE_LIMIT: u64 = 512 << 20;
const METADATA_LIMIT: usize = 128 << 10;
const RESPONSE_LIMIT: u64 = 4096;
const OPERATION_TIMEOUT: Duration = Duration::from_secs(310);

pub(in super::super) struct Target<'a> {
    pub endpoint: &'a Endpoint,
    pub password: &'a str,
    pub ca: Option<&'a str>,
    pub destination: &'a str,
    pub environment: WriteEnvironment,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in super::super) struct Review {
    destination: String,
    environment: WriteEnvironment,
    digest: String,
    pub bytes: u64,
    pub objects: usize,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(in super::super) enum Issue {
    #[serde(skip_deserializing)]
    IncompatibleDriver,
    #[serde(skip_deserializing)]
    DriverUnavailable,
    InvalidRequest,
    ArchiveInvalid,
    TooLarge,
    ToolsUnavailable,
    Occupied,
    Permissions,
    ReviewChanged,
    Unsupported,
    PolicyDenied,
    Cancelled,
    Failed,
}

#[derive(Debug)]
pub(in super::super) enum Outcome {
    Restored { objects: usize },
    BeforeCreation(Issue),
    CreatedUnrestored(Issue),
    Unknown,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Stage {
    BeforeCreation,
    CreatedUnrestored,
    Unknown,
    Restored,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RestoreIssue {
    code: Issue,
    outcome: Stage,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Restored {
    outcome: Stage,
    objects: usize,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    review: Option<Review>,
    result: Option<Restored>,
    issue: Option<RestoreIssue>,
}

#[derive(Serialize)]
struct Metadata<'a> {
    operation: &'static str,
    source: Source<'a>,
    destination: &'a str,
    environment: WriteEnvironment,
    #[serde(skip_serializing_if = "Option::is_none")]
    review: Option<&'a Review>,
}

pub(in super::super) fn valid_destination(engine: Engine, name: &str) -> bool {
    engine.supports_full_workspace()
        && !name.is_empty()
        && name.len() <= 63
        && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && name.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || engine == Engine::Postgres && byte == b'_')
}

pub(in super::super) fn review(target: Target<'_>, archive: &Path, cancellation: &QueryCancellation) -> Result<Review, Issue> {
    if !target.endpoint.engine.supports_full_workspace() {
        return Err(Issue::Unsupported);
    }
    let (file, len) = open_archive(archive)?;
    let receipt = run(&target, file, None, cancellation).map_err(|error| driver_issue(error.probe_error()))?;
    match receipt {
        Receipt { review: Some(review), result: None, issue: None }
            if review.destination == target.destination
                && review.environment == target.environment
                && review.bytes == len
                && review.digest.len() == 64
                && review.digest.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)) =>
        {
            Ok(review)
        }
        Receipt { review: None, result: None, issue: Some(RestoreIssue { code, outcome: Stage::BeforeCreation }) } => Err(code),
        _ => Err(Issue::Failed),
    }
}

pub(in super::super) fn apply(target: Target<'_>, archive: &Path, review: &Review, cancellation: &QueryCancellation) -> Outcome {
    if !target.endpoint.engine.supports_full_workspace() {
        return Outcome::BeforeCreation(Issue::Unsupported);
    }
    let (file, len) = match open_archive(archive) {
        Ok(opened) => opened,
        Err(issue) => return Outcome::BeforeCreation(issue),
    };
    if review.bytes != len || review.destination != target.destination || review.environment != target.environment {
        return Outcome::BeforeCreation(Issue::ReviewChanged);
    }
    match run(&target, file, Some(review), cancellation) {
        Ok(Receipt { review: None, result: Some(Restored { outcome: Stage::Restored, objects }), issue: None }) => Outcome::Restored { objects },
        Ok(Receipt { review: None, result: None, issue: Some(RestoreIssue { code, outcome: Stage::BeforeCreation }) }) => Outcome::BeforeCreation(code),
        Ok(Receipt { review: None, result: None, issue: Some(RestoreIssue { code, outcome: Stage::CreatedUnrestored }) }) => Outcome::CreatedUnrestored(code),
        Err(error) => error.not_started().map_or(Outcome::Unknown, |reason| Outcome::BeforeCreation(driver_issue(reason))),
        _ => Outcome::Unknown,
    }
}

fn driver_issue(error: ProbeError) -> Issue {
    match error {
        ProbeError::Unavailable => Issue::DriverUnavailable,
        ProbeError::IncompatibleDriver => Issue::IncompatibleDriver,
        ProbeError::Cancelled => Issue::Cancelled,
        ProbeError::PolicyDenied => Issue::PolicyDenied,
        _ => Issue::Failed,
    }
}

fn open_archive(archive: &Path) -> Result<(File, u64), Issue> {
    if !archive.metadata().is_ok_and(|metadata| metadata.is_file()) {
        return Err(Issue::ArchiveInvalid);
    }
    let file = File::open(archive).map_err(|_| Issue::ArchiveInvalid)?;
    let metadata = file.metadata().map_err(|_| Issue::ArchiveInvalid)?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(Issue::ArchiveInvalid);
    }
    if metadata.len() > ARCHIVE_LIMIT {
        return Err(Issue::TooLarge);
    }
    Ok((file, metadata.len()))
}

fn run(target: &Target<'_>, file: File, review: Option<&Review>, cancellation: &QueryCancellation) -> Result<Receipt, DriverRunError> {
    let before = DriverRunError::BeforeRequest;
    if cancellation.is_cancelled() {
        return Err(before(ProbeError::Cancelled));
    }
    if target.endpoint.ssh_bastion().is_some()
        || !valid_destination(target.endpoint.engine, target.destination)
        || target.ca.is_some_and(|ca| ca.len() > MAX_CA_BYTES || ca.trim().is_empty())
    {
        return Err(before(ProbeError::Rejected));
    }
    let (cli, review_operation, apply_operation) = match target.endpoint.engine {
        Engine::Postgres => ("--native-postgres-restore", "native-postgres-restore-review", "native-postgres-restore-apply"),
        Engine::Mysql => ("--native-mysql-restore", "native-mysql-restore-review", "native-mysql-restore-apply"),
        Engine::SqlServer | Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => {
            return Err(before(ProbeError::Rejected));
        }
    };
    let operation = if review.is_some() { apply_operation } else { review_operation };
    let mut source = Request::new(operation, target.endpoint, target.password, target.ca, None).source;
    source.read_only = review.is_none();
    let metadata = serde_json::to_vec(&Metadata { operation, source, destination: target.destination, environment: target.environment, review })
        .map_err(|_| before(ProbeError::Rejected))?;
    if metadata.len() > METADATA_LIMIT {
        return Err(before(ProbeError::Rejected));
    }
    let deadline = Instant::now() + OPERATION_TIMEOUT;
    let event = recovery_cancel::Event::new().map_err(before)?;
    let mut child = protocol::start_driver_with_event(&driver_path().map_err(before)?, cli, cancellation, deadline, Some(&event)).map_err(before)?;
    let request_started = AtomicBool::new(false);
    let result = std::thread::scope(|scope| {
        let mut stdin = child.stdin.take().ok_or(ProbeError::DriverFailed)?;
        let stdout = child.stdout.take().ok_or(ProbeError::DriverFailed)?;
        let request_started = &request_started;
        let send = scope.spawn(move || {
            if cancellation.is_cancelled() {
                return Err(std::io::Error::from(std::io::ErrorKind::Interrupted));
            }
            // From the first possible write onward, cancellation can race server work.
            request_started.store(true, Ordering::Relaxed);
            stdin.write_all(&(metadata.len() as u32).to_be_bytes())?;
            stdin.write_all(&metadata)?;
            std::io::copy(&mut file.take(ARCHIVE_LIMIT + 1), &mut stdin)
        });
        let receive = scope.spawn(move || {
            let mut bytes = Vec::new();
            stdout.take(RESPONSE_LIMIT + 1).read_to_end(&mut bytes)?;
            Ok::<_, std::io::Error>(bytes)
        });
        let status = wait(&mut child, || cancellation.is_cancelled(), deadline)
            .inspect_err(|error| recovery_cancel::terminate_recovery(&mut child, Some(&event), error))?;
        if !status.success() {
            return Err(ProbeError::DriverFailed);
        }
        // A typed before-creation rejection may close stdin before reading the
        // archive. The receipt can still be trusted once the companion exits.
        let _ = send.join().map_err(|_| ProbeError::DriverFailed)?;
        let bytes = receive.join().map_err(|_| ProbeError::DriverFailed)?.map_err(|_| ProbeError::DriverFailed)?;
        parse_response(&bytes, RESPONSE_LIMIT)
    });
    if result.is_err() && child.try_wait().ok().flatten().is_none() {
        terminate(&mut child);
    }
    result.map_err(|error| if request_started.load(Ordering::Relaxed) { DriverRunError::AfterRequest(error) } else { before(error) })
}
