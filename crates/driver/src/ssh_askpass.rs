//! SSH password sign-in (stage 1 of `docs/design/2026-12-21-ssh-parola-2fa.md`).
//!
//! A hop the request names in `source.ssh_auth` signs in with the password the app sent for it, and only that hop:
//! every other hop keeps `BatchMode=yes` and its public keys. OpenSSH asks for a password only through `SSH_ASKPASS`,
//! which cannot carry arguments, so this driver is the askpass program: OpenSSH runs it with the prompt as its only
//! argument, and with [`SOCKET_ENV`] (set only by this driver) it runs [`askpass`] instead of answering a request.
//! That process holds no secret of its own. It connects to a Unix socket in a private directory the forwarding
//! created, sends the hop number its OpenSSH client was started with and the prompt, and prints whatever the
//! forwarding answers.
//!
//! The forwarding ([`Broker`]) decides from the hop number it assigned, never from the prompt text, which a jump host
//! can word as it likes. It answers one password prompt per hop and attempt: a second one means the server refused
//! the first answer, so the chain is killed before OpenSSH can send anything else (`ssh_auth_rejected`). A key
//! passphrase or PIN prompt is refused and OpenSSH moves on to the next method. Every other prompt (a one-time code,
//! a password change, a yes/no question) is refused and the chain is killed at once: OpenSSH goes on with an empty
//! answer when askpass fails (checked), so refusing alone would still send something to the server.
//!
//! Stage 2 (`ssh_master.rs`): while an SSH master starts, a hop the request marks interactive may also be asked a
//! server question (a one-time code). Such a question is answered only with an answer the app sent for exactly that
//! hop and that question's digest, at most once; otherwise the chain is killed and the question is reported back,
//! sanitized and marked as the server's text, so the app can ask the user and start again.
// Without a Unix socket path (Windows) every password hop is refused before a broker exists, so the protocol types
// below are compiled but unused there; they stay shared so the request is checked the same way on every platform.
#![cfg_attr(not(unix), allow(dead_code))]

use std::ffi::OsString;
use std::process::ExitCode;
use std::sync::Arc;

use serde::Deserialize;

/// The socket the askpass mode connects to; its presence (with [`HOP_ENV`]) selects the mode.
pub const SOCKET_ENV: &str = "DATAFLECT_SSH_ASKPASS";
/// The hop number of the OpenSSH client that runs the askpass mode: jump hosts from 0, the bastion last.
pub const HOP_ENV: &str = "DATAFLECT_SSH_ASKPASS_HOP";
/// The longest prompt read. OpenSSH's own prompts are far shorter; a server's keyboard-interactive text may not be.
const PROMPT_LIMIT: usize = 512;
/// The longest password accepted.
pub(crate) const PASSWORD_LIMIT: usize = 1024;
/// The most askpass calls one hop, and one forwarding, may make before the chain is killed: room for a few
/// passphrase prompts of encrypted keys and two password prompts.
const HOP_CALL_LIMIT: usize = 6;
const RUN_CALL_LIMIT: usize = 16;
/// How long the askpass mode waits for the forwarding before it gives up and refuses.
const ASKPASS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
/// The hops a chain can have: the jump hosts and the bastion.
const HOPS: usize = crate::ssh::MAX_JUMPS + 1;

/// A password, wiped when dropped and never printed.
pub(crate) struct Secret(Vec<u8>);

impl Secret {
    pub(crate) fn bytes(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("[redacted]")
    }
}

/// Overwrite `bytes` in a way the compiler keeps: a best effort, as the design says, not a guarantee against swap.
fn wipe(bytes: &mut [u8]) {
    for byte in bytes.iter_mut() {
        // SAFETY: `byte` is a valid, exclusive reference into the buffer.
        unsafe { std::ptr::write_volatile(byte, 0) };
    }
    std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
}

/// Whether OpenSSH can take `password` as one askpass answer: it reads a single line, so no line breaks, and no NUL.
fn valid_password(password: &str) -> bool {
    !password.is_empty() && password.len() <= PASSWORD_LIMIT && !password.contains(['\0', '\n', '\r'])
}

impl<'de> Deserialize<'de> for Secret {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let mut password = String::deserialize(deserializer)?;
        let valid = valid_password(&password);
        let secret = Self(std::mem::take(&mut password).into_bytes());
        if valid { Ok(secret) } else { Err(serde::de::Error::custom("invalid SSH password")) }
    }
}

/// A password shared by the request and every forwarding of it without copying the bytes again.
#[derive(Debug, Clone)]
struct SharedSecret(Arc<Secret>);

impl<'de> Deserialize<'de> for SharedSecret {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Secret::deserialize(deserializer).map(|secret| Self(Arc::new(secret)))
    }
}

/// One entry of `source.ssh_auth`: the hop that signs in with a password, its alias as the route names it, and the
/// password.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HopSecret {
    hop: usize,
    alias: String,
    password: SharedSecret,
}

/// One entry of a master start's `interactive`: a hop that may be asked server questions, bound to its alias.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InteractiveHop {
    hop: usize,
    alias: String,
}

/// One entry of a master start's `answers`: the answer to one server question of one hop, named by the digest the
/// driver reported for it ([`Question::digest`]).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HopAnswer {
    hop: usize,
    prompt_digest: String,
    answer: SharedSecret,
}

/// The password and interactive hops of one bastion, checked against its route.
#[derive(Debug)]
pub(crate) struct Auth {
    /// The password of each hop, by hop number; `None` for a hop that keeps public keys only.
    passwords: Vec<Option<Arc<Secret>>>,
    /// Whether each hop may be asked server questions: only while a master starts (stage 2).
    interactive: Vec<bool>,
    /// The answers the app sent for this master start, each usable once.
    answers: Vec<HopAnswer>,
    /// This driver, as OpenSSH runs it for `SSH_ASKPASS`.
    askpass: std::path::PathBuf,
}

/// The oldest OpenSSH that honours `SSH_ASKPASS_REQUIRE` (8.4, from its release notes): without it OpenSSH would
/// want a `DISPLAY`, or read the terminal the app was started from.
const OLDEST_OPENSSH: (u32, u32) = (8, 4);
/// The most answers one master start takes: one hop rarely asks more than one question.
const ANSWER_LIMIT: usize = 8;

impl Auth {
    /// The password hops `entries` name for the route `aliases` (jump hosts, then the bastion), or none without any.
    /// A hop outside the route, a hop named twice or an alias that is not the route's is an invalid route. The
    /// bastion always goes through [`Auth::configure_interactive`]; this is its stage 1 form, for tests.
    #[cfg(test)]
    pub(crate) fn configure(entries: &[HopSecret], aliases: &[String], ssh: &std::path::Path) -> Result<Option<Arc<Self>>, crate::ssh::SshIssue> {
        Self::configure_interactive(entries, &[], &[], aliases, ssh)
    }

    /// As [`Auth::configure`], with a master start's interactive hops and answers. Each interactive hop must name
    /// its alias as the route does, once; each answer must be for an interactive hop, with a well-formed digest, and
    /// no two answers may name the same question.
    pub(crate) fn configure_interactive(
        entries: &[HopSecret],
        interactive: &[InteractiveHop],
        answers: &[HopAnswer],
        aliases: &[String],
        ssh: &std::path::Path,
    ) -> Result<Option<Arc<Self>>, crate::ssh::SshIssue> {
        let invalid = crate::ssh::SshIssue::InvalidAlias;
        if entries.is_empty() && interactive.is_empty() {
            return if answers.is_empty() { Ok(None) } else { Err(invalid) };
        }
        let mut passwords: Vec<Option<Arc<Secret>>> = aliases.iter().map(|_| None).collect();
        for entry in entries {
            let slot = passwords.get_mut(entry.hop).filter(|slot| slot.is_none()).ok_or(invalid)?;
            if aliases[entry.hop] != entry.alias {
                return Err(invalid);
            }
            *slot = Some(entry.password.0.clone());
        }
        let mut prompts = vec![false; aliases.len()];
        for hop in interactive {
            let slot = prompts.get_mut(hop.hop).filter(|slot| !**slot).ok_or(invalid)?;
            if aliases[hop.hop] != hop.alias {
                return Err(invalid);
            }
            *slot = true;
        }
        let well_formed = |answer: &HopAnswer| prompts.get(answer.hop).copied().unwrap_or(false) && valid_digest(&answer.prompt_digest);
        if answers.len() > ANSWER_LIMIT
            || !answers.iter().all(well_formed)
            || answers
                .iter()
                .enumerate()
                .any(|(index, answer)| answers[..index].iter().any(|earlier| earlier.hop == answer.hop && earlier.prompt_digest == answer.prompt_digest))
        {
            return Err(invalid);
        }
        Self::platform(passwords, prompts, answers.to_vec(), ssh)
    }

    /// Unix: this driver must be a file OpenSSH can run, and the client new enough to use it without a display.
    #[cfg(unix)]
    fn platform(
        passwords: Vec<Option<Arc<Secret>>>,
        interactive: Vec<bool>,
        answers: Vec<HopAnswer>,
        ssh: &std::path::Path,
    ) -> Result<Option<Arc<Self>>, crate::ssh::SshIssue> {
        let unavailable = crate::ssh::SshIssue::ClientUnavailable;
        if !cfg!(any(target_os = "macos", target_os = "linux")) {
            return Err(unavailable);
        }
        let askpass = std::env::current_exe()
            .and_then(|path| path.canonicalize())
            .ok()
            .filter(|path| path.is_absolute() && std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()))
            .ok_or(unavailable)?;
        if client_version(ssh).is_none_or(|version| version < OLDEST_OPENSSH) {
            return Err(unavailable);
        }
        Ok(Some(Arc::new(Self { passwords, interactive, answers, askpass })))
    }

    /// Windows has no Unix socket askpass path yet, and nobody has run one there: a password or interactive hop is
    /// refused honestly.
    #[cfg(not(unix))]
    fn platform(_: Vec<Option<Arc<Secret>>>, _: Vec<bool>, _: Vec<HopAnswer>, _: &std::path::Path) -> Result<Option<Arc<Self>>, crate::ssh::SshIssue> {
        Err(crate::ssh::SshIssue::ClientUnavailable)
    }

    /// Whether hop `index` signs in with a password.
    pub(crate) fn password_hop(&self, index: usize) -> bool {
        self.passwords.get(index).is_some_and(Option::is_some)
    }

    /// Whether hop `index` may be asked a server question (a master start's interactive hop).
    fn interactive_hop(&self, index: usize) -> bool {
        self.interactive.get(index).copied().unwrap_or(false)
    }

    /// Whether hop `index` leaves batch mode for askpass: a password hop or an interactive one.
    pub(crate) fn prompts(&self, index: usize) -> bool {
        self.password_hop(index) || self.interactive_hop(index)
    }

    pub(crate) fn askpass(&self) -> &std::path::Path {
        &self.askpass
    }

    /// Password hops for tests of the command line, without a password check or an OpenSSH client.
    #[cfg(test)]
    pub(crate) fn for_test(hops: &[Option<&str>]) -> Arc<Self> {
        Arc::new(Self {
            passwords: hops.iter().map(|hop| hop.map(|password| Arc::new(Secret(password.as_bytes().to_vec())))).collect(),
            interactive: vec![false; hops.len()],
            answers: Vec::new(),
            askpass: "/x".into(),
        })
    }

    /// Interactive hops for tests of the command line.
    #[cfg(test)]
    pub(crate) fn interactive_for_test(hops: &[bool]) -> Arc<Self> {
        Arc::new(Self { passwords: hops.iter().map(|_| None).collect(), interactive: hops.to_vec(), answers: Vec::new(), askpass: "/x".into() })
    }
}

/// The OpenSSH version `ssh -V` reports, if the client runs and says.
pub(crate) fn client_version(ssh: &std::path::Path) -> Option<(u32, u32)> {
    let mut version = std::process::Command::new(ssh);
    version.arg("-V").env_clear().env("LC_ALL", "C").current_dir("/");
    let (0, output) = crate::ssh_host_key::bounded_stderr(&mut version)? else { return None };
    openssh_version(&String::from_utf8_lossy(&output))
}

/// A question digest as [`Question::digest`] writes it: 64 lowercase hexadecimal digits.
fn valid_digest(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// The most characters of a server question reported to the app, as the design's prompt window shows.
const QUESTION_LIMIT: usize = 160;

/// A server question as the app gets it: the hop the driver assigned, the client-written `user@host` (the local
/// client's configuration, not the server's words), the server's text (untrusted: sanitized and cut, never to be
/// shown as anything but the server's words), and the digest an answer must name.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Question {
    hop: usize,
    client: String,
    server_text: String,
    digest: String,
}

impl Question {
    /// The question of a classified server prompt `(user@host) text` asked on `hop`.
    fn from_prompt(hop: usize, prompt: &str) -> Option<Self> {
        let (client, server) = prompt.strip_prefix('(')?.split_once(") ")?;
        let client = sanitize(client);
        let server_text = sanitize(server);
        let digest = question_digest(hop, &client, &server_text);
        Some(Self { hop, client, server_text, digest })
    }
}

/// One line of at most [`QUESTION_LIMIT`] characters: control characters (ANSI sequences included, whose printable
/// rest stays as plain text) and invisible or direction-changing characters become spaces, runs of white space become one, and the ends are trimmed. `classify`
/// already refuses any prompt with a control character; this holds even if that changes.
pub(crate) fn sanitize(text: &str) -> String {
    // Direction overrides and invisible characters are not control characters, yet they could make the server's
    // words look like, or reorder, the labels shown beside them: they go too.
    let invisible = |char: char| matches!(char, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{2069}' | '\u{feff}');
    let cleaned: String = text.chars().map(|char| if char.is_control() || char.is_whitespace() || invisible(char) { ' ' } else { char }).collect();
    cleaned.split(' ').filter(|word| !word.is_empty()).collect::<Vec<_>>().join(" ").chars().take(QUESTION_LIMIT).collect()
}

/// The digest an answer names: SHA-256 over a fixed label, the hop and both sanitized parts, so an answer fits only
/// the question it was typed for, on the hop it was asked by.
fn question_digest(hop: usize, client: &str, server_text: &str) -> String {
    use sha2::Digest;
    let digest = sha2::Sha256::digest(format!("dataflect-ssh-question-v1\n{hop}\n{client}\n{server_text}").as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The major and minor version of `ssh -V` output (`OpenSSH_10.3p1, LibreSSL 3.3.6`).
fn openssh_version(output: &str) -> Option<(u32, u32)> {
    let rest = output.trim_start().strip_prefix("OpenSSH_")?;
    let (major, rest) = rest.split_once('.')?;
    let minor: String = rest.chars().take_while(char::is_ascii_digit).collect();
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// What a prompt asks for, as far as the driver can tell without trusting the server's wording for anything but a
/// plain password question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Prompt {
    /// The password method's own prompt (`user@host's password: `), or a keyboard-interactive question whose server
    /// text is exactly `Password:`.
    Password,
    /// A passphrase or PIN for a key: refused, and OpenSSH moves on.
    KeySecret,
    /// Any other keyboard-interactive question (a one-time code, a password change).
    ServerQuestion,
    /// Anything else: several lines, control characters, a confirmation.
    Other,
}

/// Classify one prompt. OpenSSH writes the password prompt itself and puts `(user@host) ` before a keyboard-interactive
/// server's text (checked with OpenSSH 10.0 and 10.3); a client without that prefix makes every server question
/// [`Prompt::Other`], which fails safe.
fn classify(prompt: &str) -> Prompt {
    if prompt.chars().any(|char| char.is_control()) || prompt.len() > PROMPT_LIMIT {
        return Prompt::Other;
    }
    if prompt.starts_with("Enter passphrase for key ") || prompt.starts_with("Enter PIN for ") {
        return Prompt::KeySecret;
    }
    if let Some(rest) = prompt.strip_prefix('(') {
        let Some((client, server)) = rest.split_once(") ") else { return Prompt::Other };
        if !client.contains('@') || client.contains(['(', ' ']) {
            return Prompt::Other;
        }
        return if server.trim_end().eq_ignore_ascii_case("Password:") { Prompt::Password } else { Prompt::ServerQuestion };
    }
    if prompt.ends_with("'s password: ") && prompt.contains('@') { Prompt::Password } else { Prompt::Other }
}

/// The askpass mode, when OpenSSH runs this driver with the prompt as its only argument and the forwarding's
/// variables set. It exits 0 after printing the answer, and 1 when there is none.
pub fn askpass_mode(args: &[OsString]) -> Option<ExitCode> {
    if args.len() != 1 || std::env::var_os(SOCKET_ENV).is_none() || std::env::var_os(HOP_ENV).is_none() {
        return None;
    }
    Some(askpass(&args[0]))
}

#[cfg(unix)]
fn askpass(prompt: &std::ffi::OsStr) -> ExitCode {
    use std::io::Write;
    let Some(mut answer) = ask(prompt) else { return ExitCode::FAILURE };
    answer.0.push(b'\n');
    let mut stdout = std::io::stdout().lock();
    let written = stdout.write_all(&answer.0).and_then(|()| stdout.flush());
    drop(answer);
    if written.is_ok() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

#[cfg(not(unix))]
fn askpass(_: &std::ffi::OsStr) -> ExitCode {
    ExitCode::FAILURE
}

/// Send the request to the forwarding and read its answer: `v1`, the hop number, whether OpenSSH marked the call as a
/// confirmation (`SSH_ASKPASS_PROMPT`), then the prompt, up to the end of input. The answer is `y` and the password,
/// or `n`.
#[cfg(unix)]
fn ask(prompt: &std::ffi::OsStr) -> Option<Secret> {
    use std::io::{Read, Write};
    use std::os::unix::ffi::OsStrExt;
    let socket = std::path::PathBuf::from(std::env::var_os(SOCKET_ENV)?);
    if !socket.is_absolute() {
        return None;
    }
    let hop = std::env::var(HOP_ENV).ok().filter(|hop| hop.len() == 1 && hop.bytes().all(|byte| byte.is_ascii_digit()))?;
    let confirmation = std::env::var_os("SSH_ASKPASS_PROMPT").is_some_and(|value| !value.is_empty());
    let mut stream = std::os::unix::net::UnixStream::connect(&socket).ok()?;
    stream.set_read_timeout(Some(ASKPASS_TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(ASKPASS_TIMEOUT)).ok()?;
    let prompt = prompt.as_bytes();
    let mut request = format!("v1\n{hop}\n{}\n", u8::from(confirmation)).into_bytes();
    // One byte past the limit tells the forwarding the prompt was longer than it reads.
    request.extend_from_slice(&prompt[..prompt.len().min(PROMPT_LIMIT + 1)]);
    stream.write_all(&request).ok()?;
    stream.shutdown(std::net::Shutdown::Write).ok()?;
    let mut reply = Vec::new();
    let read = stream.take(PASSWORD_LIMIT as u64 + 2).read_to_end(&mut reply);
    let reply = Secret(reply);
    read.ok()?;
    match reply.bytes().split_first() {
        Some((b'y', password)) if !password.is_empty() && password.len() <= PASSWORD_LIMIT => Some(Secret(password.to_vec())),
        _ => None,
    }
}

/// Why a forwarding with password hops ended, when the askpass calls tell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// The hop asked for its password a second time: the server refused the one sent.
    Rejected(usize),
    /// The hop asked a question the driver cannot answer, such as a one-time code.
    Interactive(usize),
    /// A call the driver could not place or would not answer; the generic failure.
    Refused,
}

/// What one forwarding's askpass calls have done so far, and the means to end its chain.
#[derive(Debug, Default)]
struct Calls {
    /// The chain's process group, until the forwarding is gone.
    group: Option<libc::pid_t>,
    answered: [bool; HOPS],
    per_hop: [usize; HOPS],
    total: usize,
    verdict: Option<Verdict>,
    /// Which of the app's answers were sent: each goes out at most once.
    used: [bool; ANSWER_LIMIT],
    /// The server question that ended the chain unanswered, for the app to ask.
    question: Option<Question>,
}

/// The decision for one askpass call.
#[derive(Debug, PartialEq, Eq)]
enum Decision {
    /// Answer with hop `n`'s password.
    Answer(usize),
    /// Answer with the app's answer number `n`.
    Reply(usize),
    /// Refuse, and let OpenSSH try its next method.
    Refuse,
    /// Refuse and kill the chain, with this verdict.
    End(Verdict),
}

impl Calls {
    /// Decide one call from the hop OpenSSH was started as and the prompt; `auth` says which hops have a password.
    fn decide(&mut self, auth: &Auth, hop: Option<usize>, confirmation: bool, prompt: Option<&str>) -> Decision {
        self.total += 1;
        let Some(hop) = hop.filter(|&hop| hop < auth.passwords.len()) else { return Decision::End(Verdict::Refused) };
        self.per_hop[hop] += 1;
        if self.total > RUN_CALL_LIMIT || self.per_hop[hop] > HOP_CALL_LIMIT || confirmation {
            return Decision::End(Verdict::Refused);
        }
        match prompt.map_or(Prompt::Other, classify) {
            Prompt::KeySecret => Decision::Refuse,
            Prompt::Password if !auth.password_hop(hop) => Decision::End(Verdict::Refused),
            Prompt::Password if self.answered[hop] => Decision::End(Verdict::Rejected(hop)),
            Prompt::Password => {
                self.answered[hop] = true;
                Decision::Answer(hop)
            }
            Prompt::ServerQuestion if !auth.interactive_hop(hop) => Decision::End(Verdict::Interactive(hop)),
            Prompt::ServerQuestion => self.server_question(auth, hop, prompt.unwrap_or_default()),
            Prompt::Other => Decision::End(Verdict::Refused),
        }
    }

    /// A server question on an interactive hop: answered once with the app's answer for exactly this hop and
    /// question. The same question again after its answer went out means the server refused it; any question
    /// without an unused answer ends the chain and is reported, so the app can ask it.
    fn server_question(&mut self, auth: &Auth, hop: usize, prompt: &str) -> Decision {
        let Some(question) = Question::from_prompt(hop, prompt) else { return Decision::End(Verdict::Refused) };
        let matching = |answer: &HopAnswer| answer.hop == hop && answer.prompt_digest == question.digest;
        if let Some(index) = auth.answers.iter().enumerate().position(|(index, answer)| matching(answer) && !self.used[index]) {
            self.used[index] = true;
            return Decision::Reply(index);
        }
        if auth.answers.iter().enumerate().any(|(index, answer)| matching(answer) && self.used[index]) {
            return Decision::End(Verdict::Rejected(hop));
        }
        self.question.get_or_insert(question);
        Decision::End(Verdict::Interactive(hop))
    }
}

/// The forwarding's side: a socket in a private directory that answers its own chain's askpass calls.
#[cfg(unix)]
pub(crate) struct Broker {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// The socket's directory, removed once the thread is done with it.
    _dir: crate::ssh_host_key::RecordDir,
    socket: std::path::PathBuf,
}

#[cfg(unix)]
#[derive(Debug)]
pub(crate) struct Shared {
    calls: std::sync::Mutex<Calls>,
    stopped: std::sync::atomic::AtomicBool,
}

#[cfg(unix)]
impl Shared {
    pub(crate) fn verdict(&self) -> Option<Verdict> {
        self.calls.lock().ok()?.verdict
    }

    /// The server question that ended the chain, when one did on an interactive hop.
    pub(crate) fn question(&self) -> Option<Question> {
        let calls = self.calls.lock().ok()?;
        matches!(calls.verdict, Some(Verdict::Interactive(_))).then(|| calls.question.clone()).flatten()
    }
}

#[cfg(unix)]
impl Broker {
    /// Listen for the askpass calls of the chain in process group `group`.
    pub(crate) fn start(auth: Arc<Auth>, group: libc::pid_t) -> std::io::Result<Self> {
        let dir = crate::ssh_host_key::RecordDir::create().ok_or(std::io::ErrorKind::PermissionDenied)?;
        // A short name: the whole path must fit `sun_path` (104 bytes on macOS); bind fails if it does not.
        let socket = dir.path().join("s");
        let listener = std::os::unix::net::UnixListener::bind(&socket)?;
        listener.set_nonblocking(true)?;
        let shared = Arc::new(Shared {
            calls: std::sync::Mutex::new(Calls { group: Some(group), ..Calls::default() }),
            stopped: std::sync::atomic::AtomicBool::new(false),
        });
        let serving = shared.clone();
        let thread = std::thread::Builder::new().name("ssh-askpass".into()).spawn(move || serve(&listener, &auth, &serving))?;
        Ok(Self { shared, thread: Some(thread), _dir: dir, socket })
    }

    pub(crate) fn socket(&self) -> &std::path::Path {
        &self.socket
    }

    pub(crate) fn shared(&self) -> Arc<Shared> {
        self.shared.clone()
    }
}

#[cfg(unix)]
impl Drop for Broker {
    fn drop(&mut self) {
        // The group is the forwarding's to kill from here on; the thread must not signal a reaped group.
        if let Ok(mut calls) = self.shared.calls.lock() {
            calls.group = None;
        }
        self.shared.stopped.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        // `_dir` is dropped after this, with the socket in it.
    }
}

/// Accept calls until the forwarding stops. Calls are served one at a time: a chain's hops sign in one after another.
#[cfg(unix)]
fn serve(listener: &std::os::unix::net::UnixListener, auth: &Auth, shared: &Shared) {
    while !shared.stopped.load(std::sync::atomic::Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => answer(stream, auth, shared),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => std::thread::sleep(std::time::Duration::from_millis(5)),
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(5)),
        }
    }
}

/// Serve one call: only a process of this user inside the chain's own process group is answered.
#[cfg(unix)]
fn answer(mut stream: std::os::unix::net::UnixStream, auth: &Auth, shared: &Shared) {
    use std::io::{Read, Write};
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(ASKPASS_TIMEOUT));
    let _ = stream.set_write_timeout(Some(ASKPASS_TIMEOUT));
    let Ok(mut calls) = shared.calls.lock() else { return };
    let Some(group) = calls.group else { return };
    // SAFETY: geteuid only reads this process's credentials.
    let ours = peer(&stream).is_some_and(|(uid, pid)| uid == unsafe { libc::geteuid() } && unsafe { libc::getpgid(pid) } == group);
    if !ours {
        // Something else of this user connected, or one of our clients left the group: nothing is answered, and
        // the chain goes, so OpenSSH cannot go on with an empty answer.
        end(&mut calls, Verdict::Refused);
        return;
    }
    let mut request = Vec::new();
    let read = (&mut stream).take((PROMPT_LIMIT + 16) as u64).read_to_end(&mut request);
    let (hop, confirmation, prompt) = read.ok().and_then(|_| parse_request(&request)).unwrap_or((None, true, None));
    match calls.decide(auth, hop, confirmation, prompt) {
        Decision::Answer(hop) => {
            let Some(Some(password)) = auth.passwords.get(hop) else { return };
            let mut reply = Vec::with_capacity(password.bytes().len() + 1);
            reply.push(b'y');
            reply.extend_from_slice(password.bytes());
            let reply = Secret(reply);
            if stream.write_all(reply.bytes()).is_err() {
                end(&mut calls, Verdict::Refused);
            }
        }
        Decision::Reply(index) => {
            let Some(answer) = auth.answers.get(index) else { return };
            let mut reply = Vec::with_capacity(answer.answer.0.bytes().len() + 1);
            reply.push(b'y');
            reply.extend_from_slice(answer.answer.0.bytes());
            let reply = Secret(reply);
            if stream.write_all(reply.bytes()).is_err() {
                end(&mut calls, Verdict::Refused);
            }
        }
        Decision::Refuse => {
            let _ = stream.write_all(b"n");
        }
        Decision::End(verdict) => {
            let _ = stream.write_all(b"n");
            end(&mut calls, verdict);
        }
    }
}

/// Record the verdict (the first one stands) and kill the chain while the forwarding still owns its group.
#[cfg(unix)]
fn end(calls: &mut Calls, verdict: Verdict) {
    calls.verdict.get_or_insert(verdict);
    if let Some(group) = calls.group {
        // SAFETY: killpg only signals; the group's leader is not reaped while the forwarding holds it.
        unsafe { libc::killpg(group, libc::SIGKILL) };
    }
}

/// The request [`ask`] sends: the hop, whether it is a confirmation, and the prompt when it is UTF-8 within limits.
fn parse_request(request: &[u8]) -> Option<(Option<usize>, bool, Option<&str>)> {
    let rest = request.strip_prefix(b"v1\n")?;
    let (hop, rest) = (rest.first()?, rest.get(1..)?);
    let rest = rest.strip_prefix(b"\n")?;
    let (flag, rest) = (rest.first()?, rest.get(1..)?);
    let prompt = rest.strip_prefix(b"\n")?;
    let hop = hop.is_ascii_digit().then(|| usize::from(hop - b'0'));
    let confirmation = *flag != b'0';
    let prompt = (prompt.len() <= PROMPT_LIMIT).then(|| std::str::from_utf8(prompt).ok()).flatten();
    Some((hop, confirmation, prompt))
}

/// The user and process of the socket's peer.
#[cfg(target_os = "macos")]
fn peer(stream: &std::os::unix::net::UnixStream) -> Option<(libc::uid_t, libc::pid_t)> {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();
    let (mut uid, mut gid) = (0, 0);
    // SAFETY: the descriptor is a connected Unix socket and the out pointers are valid for the call.
    if unsafe { libc::getpeereid(fd, &mut uid, &mut gid) } != 0 {
        return None;
    }
    let mut pid: libc::pid_t = 0;
    let mut length = std::mem::size_of::<libc::pid_t>() as libc::socklen_t;
    // SAFETY: as above; LOCAL_PEERPID writes one pid_t.
    let status = unsafe { libc::getsockopt(fd, libc::SOL_LOCAL, libc::LOCAL_PEERPID, (&raw mut pid).cast(), &mut length) };
    (status == 0 && pid > 0).then_some((uid, pid))
}

#[cfg(target_os = "linux")]
fn peer(stream: &std::os::unix::net::UnixStream) -> Option<(libc::uid_t, libc::pid_t)> {
    use std::os::fd::AsRawFd;
    let mut credentials = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: the descriptor is a connected Unix socket; SO_PEERCRED writes one ucred.
    let status = unsafe { libc::getsockopt(stream.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut credentials).cast(), &mut length) };
    (status == 0 && credentials.pid > 0).then_some((credentials.uid, credentials.pid))
}

#[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
fn peer(_: &std::os::unix::net::UnixStream) -> Option<(libc::uid_t, libc::pid_t)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth(hops: &[Option<&str>]) -> Auth {
        Auth {
            passwords: hops.iter().map(|hop| hop.map(|password| Arc::new(Secret(password.as_bytes().to_vec())))).collect(),
            interactive: vec![false; hops.len()],
            answers: Vec::new(),
            askpass: "/x".into(),
        }
    }

    /// Real prompts, as OpenSSH 10.0 and 10.3 sent them to an askpass program, and what each one is.
    #[test]
    fn prompts_classify_by_their_client_written_form() {
        for prompt in ["me@127.0.0.1's password: ", "dfuser@db.example's password: "] {
            assert_eq!(classify(prompt), Prompt::Password, "{prompt}");
        }
        for prompt in ["(me@127.0.0.1) Password:", "(me@host) Password: ", "(me@host) password:"] {
            assert_eq!(classify(prompt), Prompt::Password, "{prompt}");
        }
        for prompt in ["(me@host) Verification code: ", "(me@host) Current password: ", "(me@host) Password for me: ", "(me@host) OTP:"] {
            assert_eq!(classify(prompt), Prompt::ServerQuestion, "{prompt}");
        }
        for prompt in ["Enter passphrase for key '/Users/me/.ssh/id_ed25519': ", "Enter PIN for ECDSA-SK key /k: "] {
            assert_eq!(classify(prompt), Prompt::KeySecret, "{prompt}");
        }
        let host_key = "The authenticity of host '[127.0.0.1]:2222' can't be established.\nED25519 key fingerprint is SHA256:x.\n\
            Are you sure you want to continue connecting (yes/no/[fingerprint])? ";
        for prompt in [
            host_key,
            "Please type 'yes', 'no' or the fingerprint: ",
            "password: ",
            "'s password: ",
            "(Password:",
            "(no-at) Password:",
            "(a b@c) Password:",
            "me@host's password: \u{1b}[2J",
            "Password:",
            "",
        ] {
            assert_eq!(classify(prompt), Prompt::Other, "{prompt:?}");
        }
        assert_eq!(classify(&format!("me@{}'s password: ", "h".repeat(PROMPT_LIMIT))), Prompt::Other);
    }

    /// One answer per hop and attempt, from the hop number alone: a second password prompt ends the chain as
    /// rejected, a key passphrase is refused without ending it, and every other prompt ends it.
    #[test]
    fn calls_are_decided_by_hop_number_not_by_prompt_text() {
        let auth = auth(&[Some("jump-secret"), None, Some("bastion-secret")]);
        let mut calls = Calls::default();
        // The prompt names another host than the hop: the hop number decides which password goes.
        assert_eq!(calls.decide(&auth, Some(2), false, Some("me@jump-host's password: ")), Decision::Answer(2));
        assert_eq!(calls.decide(&auth, Some(0), false, Some("(me@edge) Password:")), Decision::Answer(0));
        assert_eq!(calls.decide(&auth, Some(0), false, Some("Enter passphrase for key '/k': ")), Decision::Refuse);
        assert_eq!(calls.decide(&auth, Some(0), false, Some("me@jump's password: ")), Decision::End(Verdict::Rejected(0)));
        // A key-only hop never gets a password, a hop outside the route or without a number ends the chain.
        let mut calls = Calls::default();
        assert_eq!(calls.decide(&auth, Some(1), false, Some("me@inner's password: ")), Decision::End(Verdict::Refused));
        assert_eq!(calls.decide(&auth, Some(3), false, Some("me@x's password: ")), Decision::End(Verdict::Refused));
        assert_eq!(calls.decide(&auth, None, false, Some("me@x's password: ")), Decision::End(Verdict::Refused));
        // Confirmations, server questions, invalid text.
        let mut calls = Calls::default();
        assert_eq!(calls.decide(&auth, Some(2), true, Some("me@x's password: ")), Decision::End(Verdict::Refused));
        assert_eq!(calls.decide(&auth, Some(2), false, Some("(me@x) Verification code: ")), Decision::End(Verdict::Interactive(2)));
        assert_eq!(calls.decide(&auth, Some(2), false, None), Decision::End(Verdict::Refused));
        // Limits: six calls per hop, sixteen per forwarding.
        let mut calls = Calls::default();
        for _ in 0..HOP_CALL_LIMIT {
            assert_eq!(calls.decide(&auth, Some(0), false, Some("Enter passphrase for key '/k': ")), Decision::Refuse);
        }
        assert_eq!(calls.decide(&auth, Some(0), false, Some("Enter passphrase for key '/k': ")), Decision::End(Verdict::Refused));
        let mut calls = Calls { total: RUN_CALL_LIMIT, ..Calls::default() };
        assert_eq!(calls.decide(&auth, Some(2), false, Some("me@x's password: ")), Decision::End(Verdict::Refused));
    }

    fn interactive_auth(passwords: &[Option<&str>], interactive: &[bool], answers: &[(usize, &str, &str)]) -> Auth {
        Auth {
            interactive: interactive.to_vec(),
            answers: answers
                .iter()
                .map(|(hop, digest, answer)| HopAnswer {
                    hop: *hop,
                    prompt_digest: (*digest).to_owned(),
                    answer: SharedSecret(Arc::new(Secret(answer.as_bytes().to_vec()))),
                })
                .collect(),
            ..auth(passwords)
        }
    }

    /// Server text is reduced to one plain line of at most 160 characters; the client's own prefix is kept apart.
    #[test]
    fn questions_are_sanitized_and_bound_to_their_hop() {
        assert_eq!(sanitize("  One-time\tcode:\u{1b}[31m  now \r\n"), "One-time code: [31m now");
        assert_eq!(sanitize(&"é".repeat(400)).chars().count(), QUESTION_LIMIT);
        assert_eq!(sanitize("\u{0}\u{7f}\u{85}"), "");
        assert_eq!(sanitize("Code\u{202e}:edoc\u{200b}\u{2066}x\u{feff}"), "Code :edoc x");
        let question = Question::from_prompt(1, "(dfcode@127.0.0.1) One-time code: ").unwrap();
        assert_eq!((question.hop, question.client.as_str(), question.server_text.as_str()), (1, "dfcode@127.0.0.1", "One-time code:"));
        assert!(valid_digest(&question.digest), "{}", question.digest);
        // The digest names exactly this hop, client and text.
        assert_eq!(Question::from_prompt(1, "(dfcode@127.0.0.1) One-time code:   ").unwrap().digest, question.digest);
        assert_ne!(Question::from_prompt(0, "(dfcode@127.0.0.1) One-time code: ").unwrap().digest, question.digest);
        assert_ne!(Question::from_prompt(1, "(other@127.0.0.1) One-time code: ").unwrap().digest, question.digest);
        assert_ne!(Question::from_prompt(1, "(dfcode@127.0.0.1) One-time code 2: ").unwrap().digest, question.digest);
        assert_eq!(question_digest(1, "dfcode@127.0.0.1", "One-time code:"), question.digest);
        let json = serde_json::to_value(&question).unwrap();
        assert_eq!(json, serde_json::json!({"hop": 1, "client": "dfcode@127.0.0.1", "server_text": "One-time code:", "digest": question.digest}));
        assert!(Question::from_prompt(0, "no prefix").is_none());
        for digest in ["", "A".repeat(64).as_str(), "g".repeat(64).as_str(), "a".repeat(63).as_str(), "a".repeat(65).as_str()] {
            assert!(!valid_digest(digest), "{digest}");
        }
    }

    /// On an interactive hop a server question is answered once, only with the answer for its hop and digest; the
    /// same question again is a refused answer, and any question without an unused answer ends the chain and is
    /// kept for the app. A hop that is not interactive ends as in stage 1, without a question.
    #[test]
    fn server_questions_are_answered_at_most_once() {
        let code = "(dfcode@h) One-time code: ";
        let digest = |hop: usize| Question::from_prompt(hop, code).unwrap().digest;
        let (zero, two) = (digest(0), digest(2));
        // No answer: the question is reported.
        let auth = interactive_auth(&[None, None, None], &[true, false, true], &[]);
        let mut calls = Calls::default();
        assert_eq!(calls.decide(&auth, Some(2), false, Some(code)), Decision::End(Verdict::Interactive(2)));
        assert_eq!(calls.question, Question::from_prompt(2, code));
        // A hop that is not interactive never records a question.
        let mut calls = Calls::default();
        assert_eq!(calls.decide(&auth, Some(1), false, Some(code)), Decision::End(Verdict::Interactive(1)));
        assert_eq!(calls.question, None);
        // The answer goes out once; the same question again means the server refused it.
        let auth = interactive_auth(&[None, None, None], &[true, false, true], &[(0, &zero, "111111"), (2, &two, "222222")]);
        let mut calls = Calls::default();
        assert_eq!(calls.decide(&auth, Some(2), false, Some(code)), Decision::Reply(1));
        assert_eq!(calls.decide(&auth, Some(2), false, Some(code)), Decision::End(Verdict::Rejected(2)));
        // Another question after the answer: reported, not answered with anything else.
        let mut calls = Calls::default();
        assert_eq!(calls.decide(&auth, Some(0), false, Some(code)), Decision::Reply(0));
        assert_eq!(calls.decide(&auth, Some(0), false, Some("(dfcode@h) Second code: ")), Decision::End(Verdict::Interactive(0)));
        assert_eq!(calls.question.as_ref().map(|question| question.server_text.as_str()), Some("Second code:"));
        // An answer typed for one hop never answers the same text on another hop.
        let auth = interactive_auth(&[None, None, None], &[true, false, true], &[(0, &zero, "111111")]);
        let mut calls = Calls::default();
        assert_eq!(calls.decide(&auth, Some(2), false, Some(code)), Decision::End(Verdict::Interactive(2)));
        // Passwords keep their stage 1 rules beside the questions: `Password:` on an interactive hop with a password.
        let auth = interactive_auth(&[Some("pw"), None, None], &[true, false, false], &[(0, &zero, "111111")]);
        let mut calls = Calls::default();
        assert_eq!(calls.decide(&auth, Some(0), false, Some("(dfcode@h) Password:")), Decision::Answer(0));
        assert_eq!(calls.decide(&auth, Some(0), false, Some(code)), Decision::Reply(0));
        // A confirmation or control characters never reach the question path.
        let mut calls = Calls::default();
        assert_eq!(calls.decide(&auth, Some(0), true, Some(code)), Decision::End(Verdict::Refused));
        assert_eq!(calls.decide(&auth, Some(0), false, Some("(dfcode@h) Code:\u{1b}[2J")), Decision::End(Verdict::Refused));
    }

    /// Interactive hops bind to the route like password hops; answers must name an interactive hop and a
    /// well-formed digest, each question once, at most eight in all; answers are never printed.
    #[test]
    fn interactive_hops_and_answers_bind_to_the_route() {
        let aliases = ["jump".to_owned(), "edge".to_owned()];
        let ssh = std::path::Path::new("/usr/bin/ssh");
        let digest = "a".repeat(64);
        let configure = |interactive: serde_json::Value, answers: serde_json::Value| {
            let interactive: Vec<InteractiveHop> = serde_json::from_value(interactive).unwrap();
            let answers: Vec<HopAnswer> = serde_json::from_value(answers).unwrap();
            Auth::configure_interactive(&[], &interactive, &answers, &aliases, ssh)
                .map(|auth| auth.map(|auth| (0..2).map(|hop| auth.prompts(hop)).collect::<Vec<_>>()))
        };
        let answer = |hop: usize, digest: &str| serde_json::json!({"hop": hop, "prompt_digest": digest, "answer": "246810"});
        assert_eq!(configure(serde_json::json!([]), serde_json::json!([])).unwrap(), None);
        for (interactive, answers) in [
            (serde_json::json!([]), serde_json::json!([answer(1, &digest)])),
            (serde_json::json!([{"hop": 2, "alias": "edge"}]), serde_json::json!([])),
            (serde_json::json!([{"hop": 1, "alias": "jump"}]), serde_json::json!([])),
            (serde_json::json!([{"hop": 1, "alias": "edge"}, {"hop": 1, "alias": "edge"}]), serde_json::json!([])),
            (serde_json::json!([{"hop": 1, "alias": "edge"}]), serde_json::json!([answer(0, &digest)])),
            (serde_json::json!([{"hop": 1, "alias": "edge"}]), serde_json::json!([answer(1, "abc")])),
            (serde_json::json!([{"hop": 1, "alias": "edge"}]), serde_json::json!([answer(1, &digest), answer(1, &digest)])),
            (
                serde_json::json!([{"hop": 1, "alias": "edge"}]),
                serde_json::json!((0..=ANSWER_LIMIT).map(|n| answer(1, &format!("{n:064x}"))).collect::<Vec<_>>()),
            ),
        ] {
            assert_eq!(configure(interactive.clone(), answers.clone()).unwrap_err(), crate::ssh::SshIssue::InvalidAlias, "{interactive} {answers}");
        }
        if cfg!(any(target_os = "macos", target_os = "linux")) && ssh.is_file() {
            let two = serde_json::json!([answer(1, &digest), answer(1, &"b".repeat(64))]);
            assert_eq!(configure(serde_json::json!([{"hop": 1, "alias": "edge"}]), two).unwrap(), Some(vec![false, true]));
        }
        if cfg!(windows) {
            assert_eq!(
                configure(serde_json::json!([{"hop": 1, "alias": "edge"}]), serde_json::json!([])).unwrap_err(),
                crate::ssh::SshIssue::ClientUnavailable
            );
        }
        for bad in ["", "a\nb", "a\0b", &"x".repeat(PASSWORD_LIMIT + 1)] {
            assert!(serde_json::from_value::<HopAnswer>(serde_json::json!({"hop": 0, "prompt_digest": digest, "answer": bad})).is_err(), "{bad:?}");
        }
        assert!(serde_json::from_value::<HopAnswer>(serde_json::json!({"hop": 0, "prompt_digest": digest, "answer": "1", "x": 1})).is_err());
        let parsed: HopAnswer = serde_json::from_value(serde_json::json!({"hop": 0, "prompt_digest": digest, "answer": "246810"})).unwrap();
        assert!(!format!("{parsed:?}").contains("246810"));
    }

    #[test]
    fn requests_parse_strictly() {
        assert_eq!(parse_request(b"v1\n2\n0\nme@x's password: "), Some((Some(2), false, Some("me@x's password: "))));
        assert_eq!(parse_request(b"v1\n0\n1\n(me@x) Password:"), Some((Some(0), true, Some("(me@x) Password:"))));
        assert_eq!(parse_request(b"v1\nx\n0\np"), Some((None, false, Some("p"))));
        assert_eq!(parse_request(b"v1\n0\n0\n\xff"), Some((Some(0), false, None)));
        let long = [b"v1\n0\n0\n".as_slice(), &[b'a'; PROMPT_LIMIT + 1]].concat();
        assert_eq!(parse_request(&long), Some((Some(0), false, None)));
        for request in [&b""[..], b"v2\n0\n0\np", b"v1\n0", b"v1\n00\n0\np", b"v1\n0\n0p"] {
            assert_eq!(parse_request(request), None, "{request:?}");
        }
    }

    #[test]
    fn openssh_versions_parse() {
        assert_eq!(openssh_version("OpenSSH_10.3p1, LibreSSL 3.3.6\n"), Some((10, 3)));
        assert_eq!(openssh_version("OpenSSH_8.4p1 Debian-5, OpenSSL 1.1.1"), Some((8, 4)));
        assert_eq!(openssh_version("OpenSSH_for_Windows_9.5p1"), None);
        assert_eq!(openssh_version("Sun_SSH_1.1"), None);
        assert!(openssh_version("OpenSSH_8.3p1").unwrap() < OLDEST_OPENSSH);
        assert!(openssh_version("OpenSSH_9.0").unwrap() >= OLDEST_OPENSSH);
    }

    /// Passwords are checked as they are read, never printed, and must match the route.
    #[test]
    fn entries_bind_to_the_route() {
        let entry = |json: serde_json::Value| serde_json::from_value::<HopSecret>(json);
        assert!(entry(serde_json::json!({"hop": 0, "alias": "a", "password": "p"})).is_ok());
        for password in ["", "a\nb", "a\rb", "a\0b", &"x".repeat(PASSWORD_LIMIT + 1)] {
            assert!(entry(serde_json::json!({"hop": 0, "alias": "a", "password": password})).is_err(), "{password:?}");
        }
        assert!(entry(serde_json::json!({"hop": 0, "alias": "a", "password": "p", "user": "u"})).is_err());
        let parsed = entry(serde_json::json!({"hop": 1, "alias": "edge", "password": "hunter2"})).unwrap();
        assert!(!format!("{parsed:?}").contains("hunter2"));
        let aliases = ["jump".to_owned(), "edge".to_owned()];
        let ssh = std::path::Path::new("/usr/bin/ssh");
        let configure = |entries: serde_json::Value| {
            let entries: Vec<HopSecret> = serde_json::from_value(entries).unwrap();
            Auth::configure(&entries, &aliases, ssh).map(|auth| auth.map(|auth| (0..2).map(|hop| auth.password_hop(hop)).collect::<Vec<_>>()))
        };
        assert_eq!(configure(serde_json::json!([])).unwrap(), None);
        for invalid in [
            serde_json::json!([{"hop": 2, "alias": "edge", "password": "p"}]),
            serde_json::json!([{"hop": 1, "alias": "jump", "password": "p"}]),
            serde_json::json!([{"hop": 1, "alias": "edge", "password": "p"}, {"hop": 1, "alias": "edge", "password": "q"}]),
        ] {
            assert_eq!(configure(invalid.clone()).unwrap_err(), crate::ssh::SshIssue::InvalidAlias, "{invalid}");
        }
        if cfg!(any(target_os = "macos", target_os = "linux")) && ssh.is_file() {
            assert_eq!(configure(serde_json::json!([{"hop": 1, "alias": "edge", "password": "p"}])).unwrap(), Some(vec![false, true]));
        }
        if cfg!(windows) {
            assert_eq!(configure(serde_json::json!([{"hop": 1, "alias": "edge", "password": "p"}])).unwrap_err(), crate::ssh::SshIssue::ClientUnavailable);
        }
    }

    /// The client half run in a child process, as OpenSSH would run the askpass mode: this test binary re-runs only
    /// this test, which asks and prints what it got.
    #[test]
    #[ignore = "a child process of the_askpass_client_talks_to_its_broker"]
    fn askpass_client() {
        let Some(prompt) = std::env::var_os("DATAFLECT_TEST_ASKPASS_PROMPT") else { return };
        match ask(&prompt) {
            // The harness writes the test name on the same line first.
            Some(secret) => println!("\nANSWER={}", String::from_utf8_lossy(secret.bytes())),
            None => println!("\nNO-ANSWER"),
        }
    }

    /// The whole askpass exchange on this machine: only a process inside the broker's process group gets an answer,
    /// the answer is exactly the hop's password, a passphrase prompt is refused without ending the chain, and a
    /// second prompt for the hop kills the group.
    #[cfg(unix)]
    #[test]
    fn the_askpass_client_talks_to_its_broker() {
        use std::os::unix::process::CommandExt;
        let start = || {
            // A process group like a chain's: a sleeping leader the broker may kill.
            let leader = std::process::Command::new("/bin/sleep").arg("30").process_group(0).spawn().unwrap();
            let group = leader.id() as libc::pid_t;
            (leader, Broker::start(Arc::new(auth(&[None, Some("s3cret pass")])), group).unwrap(), group)
        };
        let run = |broker: &Broker, group: Option<libc::pid_t>, hop: &str, prompt: &str| {
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            command
                .args(["--ignored", "--exact", "ssh_askpass::tests::askpass_client", "--nocapture", "--test-threads=1"])
                .env_clear()
                .env(SOCKET_ENV, broker.socket())
                .env(HOP_ENV, hop)
                .env("DATAFLECT_TEST_ASKPASS_PROMPT", prompt);
            if let Some(group) = group {
                command.process_group(group);
            }
            let output = String::from_utf8(command.output().unwrap().stdout).unwrap();
            output.lines().find_map(|line| line.strip_prefix("ANSWER=").map(str::to_owned))
        };
        let killed = |leader: &mut std::process::Child| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while leader.try_wait().unwrap().is_none() {
                if std::time::Instant::now() > deadline {
                    return false;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            true
        };
        // From outside the group: no answer, and the chain is ended.
        let (mut leader, broker, _) = start();
        assert_eq!(run(&broker, None, "1", "me@edge's password: "), None);
        assert_eq!(broker.shared().verdict(), Some(Verdict::Refused));
        assert!(killed(&mut leader));
        drop(broker);
        let (mut leader, broker, group) = start();
        assert_eq!(run(&broker, Some(group), "1", "Enter passphrase for key '/k': "), None);
        assert_eq!(run(&broker, Some(group), "1", "me@edge's password: ").as_deref(), Some("s3cret pass"));
        assert_eq!(broker.shared().verdict(), None);
        assert!(leader.try_wait().unwrap().is_none(), "the chain lives on");
        assert_eq!(run(&broker, Some(group), "1", "me@edge's password: "), None);
        assert_eq!(broker.shared().verdict(), Some(Verdict::Rejected(1)));
        assert!(killed(&mut leader));
        let socket = broker.socket().to_owned();
        drop(broker);
        assert!(!socket.exists() && !socket.parent().unwrap().exists(), "the private directory goes with the broker");
        // A master start's interactive hop: the answer for this question goes out once; the question again kills
        // the chain as refused.
        let code = "(me@edge) One-time code: ";
        let digest = Question::from_prompt(1, code).unwrap().digest;
        let leader = std::process::Command::new("/bin/sleep").arg("30").process_group(0).spawn().unwrap();
        let mut leader = leader;
        let group = leader.id() as libc::pid_t;
        let broker = Broker::start(Arc::new(interactive_auth(&[None, None], &[false, true], &[(1, &digest, "246810")])), group).unwrap();
        assert_eq!(run(&broker, Some(group), "1", code).as_deref(), Some("246810"));
        assert!(leader.try_wait().unwrap().is_none(), "the chain lives on");
        assert_eq!(run(&broker, Some(group), "1", code), None);
        assert_eq!(broker.shared().verdict(), Some(Verdict::Rejected(1)));
        assert_eq!(broker.shared().question(), None);
        assert!(killed(&mut leader));
        drop(broker);
        // An unanswered question: the chain goes and the question is kept for the reply.
        let mut leader = std::process::Command::new("/bin/sleep").arg("30").process_group(0).spawn().unwrap();
        let group = leader.id() as libc::pid_t;
        let broker = Broker::start(Arc::new(interactive_auth(&[None, None], &[false, true], &[])), group).unwrap();
        assert_eq!(run(&broker, Some(group), "1", code), None);
        assert_eq!(broker.shared().verdict(), Some(Verdict::Interactive(1)));
        assert_eq!(broker.shared().question(), Question::from_prompt(1, code));
        assert!(killed(&mut leader));
    }
}
