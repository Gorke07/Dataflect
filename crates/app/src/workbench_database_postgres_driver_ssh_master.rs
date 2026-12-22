//! The driver's SSH master operations as the app sends them (stage 2 of `docs/design/2026-12-21-ssh-parola-2fa.md`).
//!
//! A route whose hops ask the server's questions (one-time codes) signs in once, into OpenSSH masters the driver
//! starts and leaves running; every later run of the connection names them in `source.ssh_master` and goes through
//! them without signing in again. These four operations have their own request and reply shapes: a top-level
//! `ssh_master`, a `source` without `ssh_master` (none at all for a sweep), and replies that carry `ssh_master` and
//! `ssh_question`, which the ordinary reply parser refuses. Every request goes through [`MasterRequest::validate_wire`]
//! before a byte reaches the driver.

use super::super::ssh_password::{Secret, valid_ssh_password};
use super::*;

pub(in super::super) const START: &str = "ssh-master-start";
pub(in super::super) const CHECK: &str = "ssh-master-check";
pub(in super::super) const STOP: &str = "ssh-master-stop";
pub(in super::super) const SWEEP: &str = "ssh-master-sweep";

/// The longest socket directory the driver takes: its sockets (`<dir>/<24 hex>-<hop>`) must fit macOS's `sun_path`
/// once OpenSSH adds its temporary suffix.
pub(in super::super) const DIR_LIMIT: usize = 59;
/// A master id: 128 random bits as lowercase hexadecimal, as the driver checks it.
pub(in super::super) const ID_LENGTH: usize = 32;
const DIGEST_LENGTH: usize = 64;
/// The most answers one start carries, as the driver allows.
pub(in super::super) const MAX_ANSWERS: usize = 8;
/// The longest server text the driver reports, in characters, and a bound on the client's `user@host`.
const SERVER_TEXT_LIMIT: usize = 160;
const CLIENT_LIMIT: usize = 512;
/// The driver gives each hop's sign-in 30 seconds and waits up to 60 seconds for another driver's lock on the
/// directory; a start may need both for every hop, a stop or sweep the lock and a few `-O exit` round trips.
const HOP_SIGN_IN: Duration = Duration::from_secs(30);
const LOCK_WAIT: Duration = Duration::from_secs(60);
const MARGIN: Duration = Duration::from_secs(10);
const RESPONSE_BYTES: u64 = 16 * 1024;
/// The request limit the driver reads for these operations.
const REQUEST_LIMIT: usize = 64 * 1024;

/// One answer to one server question: the hop and the digest the driver reported for the question, and the text
/// the user typed, held in memory only for the sign-in that asked and wiped when dropped.
pub(in super::super) struct Answer {
    hop: u8,
    digest: String,
    answer: Secret,
}

impl Answer {
    /// The user's answer to `question`, when the driver can hand it to OpenSSH: one line, not empty, at most 1024
    /// bytes (the rules of a password).
    pub(in super::super) fn new(question: &Question, answer: String) -> Option<Self> {
        valid_ssh_password(&answer).then(|| Self { hop: question.hop, digest: question.digest.clone(), answer: Secret::new(answer) })
    }

    pub(in super::super) fn hop(&self) -> u8 {
        self.hop
    }
}

impl std::fmt::Debug for Answer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Answer").field("hop", &self.hop).field("digest", &self.digest).finish_non_exhaustive()
    }
}

/// A server question the driver reported: the hop (jump hosts from 0, the bastion last), the `user@host` the
/// client printed, the server's own text, cleaned by the driver and untrusted, and its digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(in super::super) struct Question {
    pub(in super::super) hop: u8,
    pub(in super::super) client: String,
    pub(in super::super) server_text: String,
    pub(in super::super) digest: String,
}

#[derive(Serialize)]
struct MasterRequest<'a> {
    operation: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<Source<'a>>,
    ssh_master: MasterInput<'a>,
}

#[derive(Serialize)]
struct MasterInput<'a> {
    dir: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    interactive: Vec<InteractiveHop<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    answers: Vec<AnswerWire<'a>>,
}

#[derive(Serialize)]
struct InteractiveHop<'a> {
    hop: u8,
    alias: &'a str,
}

#[derive(Serialize)]
struct AnswerWire<'a> {
    hop: u8,
    prompt_digest: &'a str,
    answer: &'a str,
}

/// The source of a master operation: the connection's route, its password hops' passwords for a start, and nothing
/// the operation does not need. The database password and CA stay out: OpenSSH signs in, no database is reached.
fn master_source(endpoint: &Endpoint) -> Source<'_> {
    let mut source = Request::new("", endpoint, "", None, None).source;
    source.ssh_master = None;
    source.ssh_master_missing = false;
    source
}

impl<'a> MasterRequest<'a> {
    fn start(endpoint: &'a Endpoint, dir: &'a str, id: &'a str, answers: &'a [Answer]) -> Self {
        let hops = endpoint.ssh_hops();
        let interactive =
            endpoint.ssh_interactive_hops().iter().filter_map(|&hop| hops.get(usize::from(hop)).map(|alias| InteractiveHop { hop, alias })).collect();
        let answers = answers.iter().map(|answer| AnswerWire { hop: answer.hop, prompt_digest: &answer.digest, answer: answer.answer.expose() }).collect();
        Self { operation: START, source: Some(master_source(endpoint)), ssh_master: MasterInput { dir, id: Some(id), interactive, answers } }
    }

    fn named(operation: &'static str, route: &'a Endpoint, dir: &'a str, id: &'a str) -> Self {
        Self { operation, source: Some(master_source(route)), ssh_master: MasterInput { dir, id: Some(id), interactive: Vec::new(), answers: Vec::new() } }
    }

    fn sweep(dir: &'a str) -> Self {
        Self { operation: SWEEP, source: None, ssh_master: MasterInput { dir, id: None, interactive: Vec::new(), answers: Vec::new() } }
    }

    /// The driver's shapes, checked before sending: a sweep names a directory and nothing else; the others a route
    /// through a bastion, without `ssh_master` in it, and a master id; only a start names interactive hops (each the
    /// route's hop under its own alias, once) and answers (each for an interactive hop, a well-formed digest, an
    /// answer OpenSSH can take, no question twice, at most [`MAX_ANSWERS`]).
    fn validate_wire(&self) -> Result<(), ProbeError> {
        let input = &self.ssh_master;
        let route_fields = !input.interactive.is_empty() || !input.answers.is_empty();
        let shape = match self.operation {
            START => self.source.is_some() && input.id.is_some(),
            CHECK | STOP => self.source.is_some() && input.id.is_some() && !route_fields,
            SWEEP => self.source.is_none() && input.id.is_none() && !route_fields,
            _ => false,
        };
        if !shape || !valid_dir(input.dir) || input.id.is_some_and(|id| !valid_id(id)) {
            return Err(ProbeError::Rejected);
        }
        let Some(source) = &self.source else { return Ok(()) };
        source.validate_wire_options()?;
        let Some(bastion) = source.ssh_bastion else { return Err(ProbeError::Rejected) };
        if source.ssh_master.is_some() || source.ssh_master_missing {
            return Err(ProbeError::Rejected);
        }
        let hops: Vec<&str> = source.ssh_jumps.iter().map(String::as_str).chain([bastion]).collect();
        let interactive_valid =
            input.interactive.iter().enumerate().all(|(index, hop)| {
                hops.get(usize::from(hop.hop)) == Some(&hop.alias) && !input.interactive[..index].iter().any(|earlier| earlier.hop == hop.hop)
            });
        let answers_valid = input.answers.len() <= MAX_ANSWERS
            && input.answers.iter().enumerate().all(|(index, answer)| {
                input.interactive.iter().any(|hop| hop.hop == answer.hop)
                    && valid_digest(answer.prompt_digest)
                    && valid_ssh_password(answer.answer)
                    && !input.answers[..index].iter().any(|earlier| earlier.hop == answer.hop && earlier.prompt_digest == answer.prompt_digest)
            });
        if interactive_valid && answers_valid { Ok(()) } else { Err(ProbeError::Rejected) }
    }
}

/// Whether the driver takes `dir` as a socket directory: absolute, plain words only (it is written into OpenSSH
/// options and proxy commands), no `.` or `..` component, at most [`DIR_LIMIT`] bytes. That it is a directory of
/// this user with mode 0700 is the driver's check, on the directory itself.
pub(in super::super) fn valid_dir(dir: &str) -> bool {
    dir.len() > 1
        && dir.len() <= DIR_LIMIT
        && dir.starts_with('/')
        && dir.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'-' | b'=' | b',' | b':'))
        && dir[1..].split('/').all(|part| !part.is_empty() && part != "." && part != "..")
}

pub(in super::super) fn valid_id(id: &str) -> bool {
    id.len() == ID_LENGTH && id.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn valid_digest(digest: &str) -> bool {
    digest.len() == DIGEST_LENGTH && digest.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Characters the driver already turns into spaces in server text (controls, invisible and direction-changing
/// ones); a reply that still carries one did not come from it.
fn hidden(character: char) -> bool {
    character.is_control() || matches!(character, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}')
}

/// How long the app waits for a start: every hop's sign-in and the directory lock, with a margin.
pub(in super::super) fn start_timeout(endpoint: &Endpoint) -> Duration {
    let hops = u32::try_from(endpoint.ssh_hops().len().max(1)).unwrap_or(1);
    HOP_SIGN_IN * hops + LOCK_WAIT + MARGIN
}

/// How long a stop or a sweep may take: the lock, then a few `-O exit` round trips.
const STOP_TIMEOUT: Duration = Duration::from_secs(90);

/// Start (or finish starting) the route's masters under `id` in `dir`, sending `answers`. `Ok(None)`: every hop's
/// master runs. `Ok(Some(question))`: a hop asked a question no answer was sent for; the masters of the hops before
/// it keep running for the next start.
pub(in super::super) fn start(
    endpoint: &Endpoint,
    dir: &str,
    id: &str,
    answers: &[Answer],
    cancellation: &QueryCancellation,
) -> Result<Option<Question>, ProbeError> {
    start_with(&driver_path()?, endpoint, dir, id, answers, cancellation)
}

pub(in super::super) fn start_with(
    path: &Path,
    endpoint: &Endpoint,
    dir: &str,
    id: &str,
    answers: &[Answer],
    cancellation: &QueryCancellation,
) -> Result<Option<Question>, ProbeError> {
    let request = MasterRequest::start(endpoint, dir, id, answers);
    let response = exchange(path, &request, cancellation, start_timeout(endpoint))?;
    parse_start(&response, id, endpoint.ssh_interactive_hops())
}

/// Whether every hop's master of the route runs.
pub(in super::super) fn check(route: &Endpoint, dir: &str, id: &str, cancellation: &QueryCancellation) -> Result<bool, ProbeError> {
    check_with(&driver_path()?, route, dir, id, cancellation)
}

pub(in super::super) fn check_with(path: &Path, route: &Endpoint, dir: &str, id: &str, cancellation: &QueryCancellation) -> Result<bool, ProbeError> {
    let response = exchange(path, &MasterRequest::named(CHECK, route, dir, id), cancellation, STOP_TIMEOUT)?;
    parse_status(&response, id)
}

/// Stop the route's masters, inner hops first. `Ok(true)`: a socket still accepts, so a master may still run.
pub(in super::super) fn stop(route: &Endpoint, dir: &str, id: &str) -> Result<bool, ProbeError> {
    stop_with(&driver_path()?, route, dir, id)
}

pub(in super::super) fn stop_with(path: &Path, route: &Endpoint, dir: &str, id: &str) -> Result<bool, ProbeError> {
    let response = exchange(path, &MasterRequest::named(STOP, route, dir, id), &QueryCancellation::default(), STOP_TIMEOUT)?;
    parse_status(&response, id)
}

/// Hand a stop to a driver that finishes it on its own: the request is written and the driver left running with
/// nobody reading its reply, so an app that is quitting does not wait for `-O exit` and the stop still happens
/// after it has gone. The driver does the work before it writes the reply, and a reply nobody reads costs nothing.
pub(in super::super) fn stop_detached(route: &Endpoint, dir: &str, id: &str) -> Result<(), ProbeError> {
    let request = MasterRequest::named(STOP, route, dir, id);
    let body = serialized(&request)?;
    let path = driver_path()?;
    let mut child = protocol::start_driver(&path, STOP, &QueryCancellation::default(), Instant::now() + Duration::from_secs(3))?;
    let written = child.stdin.take().ok_or(ProbeError::DriverFailed).and_then(|mut stdin| {
        use std::io::Write as _;
        stdin.write_all(&body).map_err(|_| ProbeError::DriverFailed)
    });
    if written.is_err() {
        terminate(&mut child);
    }
    // The child is neither waited for nor killed: it must outlive this process.
    drop(child);
    written
}

/// Stop every master left in `dir` (by an app instance that is gone) and remove their sockets; the number removed.
pub(in super::super) fn sweep(dir: &str) -> Result<usize, ProbeError> {
    sweep_with(&driver_path()?, dir)
}

pub(in super::super) fn sweep_with(path: &Path, dir: &str) -> Result<usize, ProbeError> {
    let response = exchange(path, &MasterRequest::sweep(dir), &QueryCancellation::default(), STOP_TIMEOUT)?;
    parse_sweep(&response)
}

fn serialized(request: &MasterRequest<'_>) -> Result<Vec<u8>, ProbeError> {
    request.validate_wire()?;
    let body = serde_json::to_vec(request).map_err(|_| ProbeError::Rejected)?;
    if body.len() > REQUEST_LIMIT {
        return Err(ProbeError::Rejected);
    }
    Ok(body)
}

/// One master operation: the checked driver, the request on stdin, one reply line within `timeout`.
fn exchange(path: &Path, request: &MasterRequest<'_>, cancellation: &QueryCancellation, timeout: Duration) -> Result<Vec<u8>, ProbeError> {
    let body = serialized(request)?;
    let deadline = Instant::now() + timeout;
    let mut child = protocol::start_driver(path, request.operation, cancellation, deadline)?;
    let result = std::thread::scope(|scope| {
        let mut stdin = child.stdin.take().ok_or(ProbeError::DriverFailed)?;
        let stdout = child.stdout.take().ok_or(ProbeError::DriverFailed)?;
        let send = scope.spawn(move || {
            use std::io::Write as _;
            stdin.write_all(&body).map_err(|_| ProbeError::DriverFailed)
        });
        let receive = scope.spawn(move || {
            let mut response = Vec::new();
            stdout.take(RESPONSE_BYTES + 1).read_to_end(&mut response).map_err(|_| ProbeError::DriverFailed)?;
            Ok::<_, ProbeError>(response)
        });
        let status = match wait(&mut child, || cancellation.is_cancelled(), deadline) {
            Ok(status) => status,
            Err(error) => {
                terminate(&mut child);
                return Err(error);
            }
        };
        if !status.success() {
            return Err(ProbeError::DriverFailed);
        }
        send.join().map_err(|_| ProbeError::DriverFailed)??;
        receive.join().map_err(|_| ProbeError::DriverFailed)?
    });
    if result.is_err() && child.try_wait().ok().flatten().is_none() {
        terminate(&mut child);
    }
    result
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MasterReply {
    ssh_master: Option<MasterStatus>,
    ssh_question: Option<QuestionReceipt>,
    ssh_issue: Option<SshIssueReceipt>,
    error: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MasterStatus {
    id: Option<String>,
    live: Option<bool>,
    swept: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct QuestionReceipt {
    hop: u8,
    client: String,
    server_text: String,
    digest: String,
}

fn reply(response: &[u8]) -> Result<MasterReply, ProbeError> {
    if response.len() as u64 > RESPONSE_BYTES {
        return Err(ProbeError::InvalidResponse);
    }
    serde_json::from_slice(response).map_err(|_| ProbeError::InvalidResponse)
}

/// A refusal without an `ssh_issue` is the driver's "Invalid database request."; with one, its error.
fn refusal(reply: MasterReply) -> ProbeError {
    match (reply.ssh_issue, reply.error) {
        (Some(issue), _) => issue.into_probe_error(),
        (None, Some(error)) if !error.is_empty() => ProbeError::Rejected,
        _ => ProbeError::InvalidResponse,
    }
}

/// A start's reply. Every reply about the master names the id the app sent; a question only comes with
/// `ssh_interactive_required` for the same hop, a hop the app marked interactive.
fn parse_start(response: &[u8], id: &str, interactive: &[u8]) -> Result<Option<Question>, ProbeError> {
    let mut reply = reply(response)?;
    if reply.ssh_master.as_ref().is_some_and(|status| status.id.as_deref() != Some(id) || status.swept.is_some()) {
        return Err(ProbeError::InvalidResponse);
    }
    let live = reply.ssh_master.as_ref().and_then(|status| status.live);
    if reply.ssh_issue.is_none() && reply.error.is_none() && reply.ssh_question.is_none() {
        return if live == Some(true) { Ok(None) } else { Err(ProbeError::InvalidResponse) };
    }
    if live == Some(true) {
        return Err(ProbeError::InvalidResponse);
    }
    let question = reply.ssh_question.take();
    match (refusal(reply), question) {
        (ProbeError::Ssh(SshIssue::InteractiveRequired { hop }), Some(question)) => {
            let question = Question { hop: question.hop, client: question.client, server_text: question.server_text, digest: question.digest };
            let valid = question.hop == hop
                && interactive.contains(&hop)
                && valid_digest(&question.digest)
                && !question.client.is_empty()
                && question.client.len() <= CLIENT_LIMIT
                && !question.client.chars().any(hidden)
                && question.server_text.chars().count() <= SERVER_TEXT_LIMIT
                && !question.server_text.chars().any(hidden);
            if valid { Ok(Some(question)) } else { Err(ProbeError::InvalidResponse) }
        }
        (_, Some(_)) => Err(ProbeError::InvalidResponse),
        (error, None) => Err(error),
    }
}

/// A check's or stop's reply: whether a master of the route (still) runs.
fn parse_status(response: &[u8], id: &str) -> Result<bool, ProbeError> {
    let reply = reply(response)?;
    if reply.ssh_question.is_some() {
        return Err(ProbeError::InvalidResponse);
    }
    match &reply.ssh_master {
        Some(MasterStatus { id: Some(named), live: Some(live), swept: None }) if named == id && reply.ssh_issue.is_none() && reply.error.is_none() => Ok(*live),
        Some(_) => Err(ProbeError::InvalidResponse),
        None => Err(refusal(reply)),
    }
}

fn parse_sweep(response: &[u8]) -> Result<usize, ProbeError> {
    let reply = reply(response)?;
    if reply.ssh_question.is_some() {
        return Err(ProbeError::InvalidResponse);
    }
    match &reply.ssh_master {
        Some(MasterStatus { id: None, live: None, swept: Some(swept) }) if reply.ssh_issue.is_none() && reply.error.is_none() => Ok(*swept),
        Some(_) => Err(ProbeError::InvalidResponse),
        None => Err(refusal(reply)),
    }
}

/// Whether a normal run's reply says the connection's master is gone: the one place the app learns it, so the
/// connection can be marked as needing to sign in again whatever operation ran.
pub(super) fn master_unavailable(response: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct Receipt {
        ssh_issue: Code,
    }
    #[derive(Deserialize)]
    struct Code {
        code: String,
    }
    response.len() <= 1024 && serde_json::from_slice::<Receipt>(response).is_ok_and(|receipt| receipt.ssh_issue.code == "ssh_master_unavailable")
}

#[cfg(test)]
pub(in super::super) mod wire_tests {
    use super::*;

    /// The exact bytes a request would carry, after the same checks as a real send.
    pub(in super::super::super) fn start_bytes(endpoint: &Endpoint, dir: &str, id: &str, answers: &[Answer]) -> Result<String, ProbeError> {
        serialized(&MasterRequest::start(endpoint, dir, id, answers)).map(|bytes| String::from_utf8(bytes).unwrap())
    }

    pub(in super::super::super) fn named_bytes(operation: &'static str, route: &Endpoint, dir: &str, id: &str) -> Result<String, ProbeError> {
        serialized(&MasterRequest::named(operation, route, dir, id)).map(|bytes| String::from_utf8(bytes).unwrap())
    }

    pub(in super::super::super) fn sweep_bytes(dir: &str) -> Result<String, ProbeError> {
        serialized(&MasterRequest::sweep(dir)).map(|bytes| String::from_utf8(bytes).unwrap())
    }

    pub(in super::super::super) fn start_reply(response: &str, id: &str, interactive: &[u8]) -> Result<Option<Question>, ProbeError> {
        parse_start(response.as_bytes(), id, interactive)
    }

    pub(in super::super::super) fn status_reply(response: &str, id: &str) -> Result<bool, ProbeError> {
        parse_status(response.as_bytes(), id)
    }

    pub(in super::super::super) fn sweep_reply(response: &str) -> Result<usize, ProbeError> {
        parse_sweep(response.as_bytes())
    }

    pub(in super::super::super) fn question(hop: u8, digest: &str) -> Question {
        Question { hop, client: "me@host".into(), server_text: "Code:".into(), digest: digest.into() }
    }

    /// A request whose fields were set by hand, past the builders' own care, so the checks alone stand between it and
    /// the driver.
    pub(in super::super::super) fn forged_start(endpoint: &Endpoint, interactive: &[(u8, &str)], answers: &[(u8, &str, &str)]) -> Result<String, ProbeError> {
        let mut request = MasterRequest::start(endpoint, "/tmp/dfm-test", "0123456789abcdef0123456789abcdef", &[]);
        request.ssh_master.interactive = interactive.iter().map(|&(hop, alias)| InteractiveHop { hop, alias }).collect();
        request.ssh_master.answers = answers.iter().map(|&(hop, prompt_digest, answer)| AnswerWire { hop, prompt_digest, answer }).collect();
        serialized(&request).map(|bytes| String::from_utf8(bytes).unwrap())
    }
}
