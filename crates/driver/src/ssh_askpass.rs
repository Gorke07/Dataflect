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

/// The password hops of one bastion, checked against its route.
#[derive(Debug)]
pub(crate) struct Auth {
    /// The password of each hop, by hop number; `None` for a hop that keeps public keys only.
    passwords: Vec<Option<Arc<Secret>>>,
    /// This driver, as OpenSSH runs it for `SSH_ASKPASS`.
    askpass: std::path::PathBuf,
}

/// The oldest OpenSSH that honours `SSH_ASKPASS_REQUIRE` (8.4, from its release notes): without it OpenSSH would
/// want a `DISPLAY`, or read the terminal the app was started from.
const OLDEST_OPENSSH: (u32, u32) = (8, 4);

impl Auth {
    /// The password hops `entries` name for the route `aliases` (jump hosts, then the bastion), or none without any.
    /// A hop outside the route, a hop named twice or an alias that is not the route's is an invalid route.
    pub(crate) fn configure(entries: &[HopSecret], aliases: &[String], ssh: &std::path::Path) -> Result<Option<Arc<Self>>, crate::ssh::SshIssue> {
        if entries.is_empty() {
            return Ok(None);
        }
        let mut passwords: Vec<Option<Arc<Secret>>> = aliases.iter().map(|_| None).collect();
        for entry in entries {
            let slot = passwords.get_mut(entry.hop).filter(|slot| slot.is_none()).ok_or(crate::ssh::SshIssue::InvalidAlias)?;
            if aliases[entry.hop] != entry.alias {
                return Err(crate::ssh::SshIssue::InvalidAlias);
            }
            *slot = Some(entry.password.0.clone());
        }
        Self::platform(passwords, ssh)
    }

    /// Unix: this driver must be a file OpenSSH can run, and the client new enough to use it without a display.
    #[cfg(unix)]
    fn platform(passwords: Vec<Option<Arc<Secret>>>, ssh: &std::path::Path) -> Result<Option<Arc<Self>>, crate::ssh::SshIssue> {
        let unavailable = crate::ssh::SshIssue::ClientUnavailable;
        if !cfg!(any(target_os = "macos", target_os = "linux")) {
            return Err(unavailable);
        }
        let askpass = std::env::current_exe()
            .and_then(|path| path.canonicalize())
            .ok()
            .filter(|path| path.is_absolute() && std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()))
            .ok_or(unavailable)?;
        let mut version = std::process::Command::new(ssh);
        version.arg("-V").env_clear().env("LC_ALL", "C").current_dir("/");
        let (0, output) = crate::ssh_host_key::bounded_stderr(&mut version).ok_or(unavailable)? else { return Err(unavailable) };
        if openssh_version(&String::from_utf8_lossy(&output)).is_none_or(|version| version < OLDEST_OPENSSH) {
            return Err(unavailable);
        }
        Ok(Some(Arc::new(Self { passwords, askpass })))
    }

    /// Windows has no Unix socket askpass path yet, and nobody has run one there: a password hop is refused honestly.
    #[cfg(not(unix))]
    fn platform(_: Vec<Option<Arc<Secret>>>, _: &std::path::Path) -> Result<Option<Arc<Self>>, crate::ssh::SshIssue> {
        Err(crate::ssh::SshIssue::ClientUnavailable)
    }

    /// Whether hop `index` signs in with a password.
    pub(crate) fn password_hop(&self, index: usize) -> bool {
        self.passwords.get(index).is_some_and(Option::is_some)
    }

    pub(crate) fn askpass(&self) -> &std::path::Path {
        &self.askpass
    }

    /// Password hops for tests of the command line, without a password check or an OpenSSH client.
    #[cfg(test)]
    pub(crate) fn for_test(hops: &[Option<&str>]) -> Arc<Self> {
        Arc::new(Self { passwords: hops.iter().map(|hop| hop.map(|password| Arc::new(Secret(password.as_bytes().to_vec())))).collect(), askpass: "/x".into() })
    }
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
}

/// The decision for one askpass call.
#[derive(Debug, PartialEq, Eq)]
enum Decision {
    /// Answer with hop `n`'s password.
    Answer(usize),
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
            Prompt::ServerQuestion => Decision::End(Verdict::Interactive(hop)),
            Prompt::Other => Decision::End(Verdict::Refused),
        }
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
        Auth { passwords: hops.iter().map(|hop| hop.map(|password| Arc::new(Secret(password.as_bytes().to_vec())))).collect(), askpass: "/x".into() }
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
    }
}
