//! SSH masters: stage 2 of `docs/design/2026-12-21-ssh-parola-2fa.md` (one-time codes and other server questions).
//!
//! The app starts this driver once per operation and never mid-way asks the user anything, while a one-time code is
//! good for one sign-in. So a route whose hops ask server questions signs in once, into OpenSSH masters that stay
//! up while the connection is open, and every operation after that goes through them without signing in again.
//!
//! - **One master per hop.** Hop 0's master connects directly; hop `k`'s connects through a mux client of hop
//!   `k - 1`'s master. A start that ends at a question on hop 2 keeps hops 0 and 1 signed in, so answering it never
//!   needs hop 0's code again.
//! - **Outliving this run.** A master is started with `ForkAfterAuthentication=yes` (`-f`) and `-N`: OpenSSH forks
//!   once it has signed in and the child leaves for a session of its own (checked), while the client this driver
//!   started exits 0. `ControlPersist` stays `no`: the master lives exactly as long as its connection, until
//!   [`STOP`] or [`SWEEP`] sends `-O exit`, or the connection drops. Nothing closes it on idle (the user's decision).
//!   A later hop's proxy mux client stays in the start's process group, so that group is released, not killed, once
//!   the master runs; a start that fails or is killed kills it, as a chain's group always was.
//! - **Sockets.** The app names an owner-only (0700) directory it created; the driver checks it and holds an
//!   exclusive lock on it while it starts, stops or sweeps, because a second master told to listen on a socket that
//!   exists keeps running without one (checked: "ControlSocket … already exists, disabling multiplexing", and it
//!   still forked into the background). A socket's name is a digest of a random master id the driver chose, the hop
//!   and the route up to it, so it cannot be guessed and a run for another route never finds it.
//! - **Questions.** Each start runs with the askpass broker of stage 1: a hop marked interactive may be asked a
//!   server question, answered only with the app's answer for that hop and that question's digest, at most once.
//!   An unanswered question ends the start with `ssh_interactive_required` and the question; the app asks the user
//!   and starts again with the answer.
// On Windows every master operation is refused before any of the Unix machinery below runs, so much of it is
// compiled but unused there; the request is still read and checked the same way.
#![cfg_attr(not(unix), allow(dead_code))]

use serde::{Deserialize, Serialize};

use crate::source::Source;
use crate::ssh::SshIssue;

pub const START: &str = "ssh-master-start";
pub const CHECK: &str = "ssh-master-check";
pub const STOP: &str = "ssh-master-stop";
pub const SWEEP: &str = "ssh-master-sweep";
/// The largest master request read: a route, its passwords and a few answers.
pub const REQUEST_LIMIT: usize = 64 * 1024;
/// The oldest OpenSSH with `ForkAfterAuthentication` and `StdinNull` as options (8.7, from its release notes). The
/// fixed options name both under `IgnoreUnknown`, so an older client would ignore the fork and never return.
const OLDEST_OPENSSH: (u32, u32) = (8, 7);
/// A master id: 128 random bits as lowercase hexadecimal.
const ID_LENGTH: usize = 32;
/// The hexadecimal digits of a socket's name before `-<hop>`.
const NAME_DIGITS: usize = 24;
/// The longest control socket path: OpenSSH binds `<path>.<16 random characters>` first and renames it, inside
/// macOS's 104-byte `sun_path` (checked with OpenSSH 10.3: 86 bytes listened, 87 failed). Linux allows more; the
/// same limit holds everywhere.
const SOCKET_PATH_LIMIT: usize = 86;
/// How long one master may take to sign in: the connect timeout of each hop and a few round trips. Answers are
/// sent at once, so no human waits inside this.
const SIGN_IN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
/// How long a start, stop or sweep waits for another driver's lock on the directory.
const LOCK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

pub fn operation(name: &str) -> bool {
    matches!(name, START | CHECK | STOP | SWEEP)
}

/// The master a normal run goes through: `source.ssh_master`, as the app's master start named it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    dir: String,
    id: String,
}

/// A master operation's request.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    operation: String,
    #[serde(default)]
    source: Option<Source>,
    ssh_master: Input,
}

/// `ssh_master` of a master operation: the directory; the id (absent on a first start, when the driver picks one;
/// absent on a sweep); and for a start, the hops that may be asked questions and the answers to send.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    dir: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    interactive: Vec<crate::ssh_askpass::InteractiveHop>,
    #[serde(default)]
    answers: Vec<crate::ssh_askpass::HopAnswer>,
}

/// A master operation's reply line.
#[derive(Debug, Default, Serialize)]
pub struct Reply {
    #[serde(skip_serializing_if = "Option::is_none")]
    ssh_master: Option<Status>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ssh_issue: Option<SshIssue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ssh_question: Option<crate::ssh_askpass::Question>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
struct Status {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    live: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    swept: Option<usize>,
}

impl Reply {
    fn invalid() -> Self {
        Self { error: Some("Invalid database request.".into()), ..Self::default() }
    }

    fn issue(issue: SshIssue) -> Self {
        Self { ssh_issue: Some(issue), error: Some(issue.text().into()), ..Self::default() }
    }

    fn status(id: Option<String>, live: Option<bool>, swept: Option<usize>) -> Self {
        Self { ssh_master: Some(Status { id, live, swept }), ..Self::default() }
    }
}

/// Answer one master operation's request.
pub fn answer(operation: &str, input: &[u8]) -> Reply {
    let Ok(request) = serde_json::from_slice::<Request>(input) else { return Reply::invalid() };
    if request.operation != operation {
        return Reply::invalid();
    }
    let input = request.ssh_master;
    let route_fields = !input.interactive.is_empty() || !input.answers.is_empty();
    // Only a start sends questions' answers; a sweep names no route and no master; the others name both.
    let shape = match operation {
        START => request.source.as_ref().is_some_and(|source| source.ssh_master.is_none()),
        CHECK | STOP => request.source.as_ref().is_some_and(|source| source.ssh_master.is_none()) && input.id.is_some() && !route_fields,
        _ => request.source.is_none() && input.id.is_none() && !route_fields,
    };
    if !shape || input.id.as_deref().is_some_and(|id| !valid_id(id)) {
        return Reply::invalid();
    }
    platform::answer(operation, request.source.as_ref(), input)
}

/// Whether `id` is a master id as [`new_id`] makes them.
fn valid_id(id: &str) -> bool {
    id.len() == ID_LENGTH && id.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Whether `name` is a socket name as [`socket_name`] makes them.
fn valid_socket_name(name: &str) -> bool {
    let Some((digits, hop)) = name.split_once('-') else { return false };
    digits.len() == NAME_DIGITS
        && digits.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && hop.len() == 1
        && hop.bytes().all(|byte| byte.is_ascii_digit() && usize::from(byte - b'0') <= crate::ssh::MAX_JUMPS)
}

/// The socket of hop `hop`'s master: a digest of the id, the hop, the route's aliases up to it and the client
/// configuration, so the name says nothing and fits only that route; then the hop, so a sweep can stop the inner
/// hops first.
fn socket_name(id: &str, hop: usize, aliases: &[String], config: Option<&str>) -> String {
    use sha2::Digest;
    let mut text = format!("dataflect-ssh-master-v1\n{id}\n{hop}\n");
    for alias in &aliases[..=hop] {
        text.push_str(alias);
        text.push('\n');
    }
    text.push_str(config.unwrap_or_default());
    let digest = sha2::Sha256::digest(text.as_bytes());
    let digits: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{}-{hop}", &digits[..NAME_DIGITS])
}

/// Whether `dir` may be written into OpenSSH options and proxy commands as it is: an absolute path of plain words
/// (no `%`, which OpenSSH expands in `ControlPath`, no space, which splits a `-o` value, nothing a shell reads), no
/// `.` or `..` component, and short enough that every socket in it fits [`SOCKET_PATH_LIMIT`].
fn valid_dir_text(dir: &str) -> bool {
    dir.starts_with('/')
        && dir.len() > 1
        && crate::ssh::shell_plain(dir)
        && dir.len() + 1 + NAME_DIGITS + 2 <= SOCKET_PATH_LIMIT
        && dir[1..].split('/').all(|part| !part.is_empty() && part != "." && part != "..")
}

/// The control socket of the bastion's master for a normal run, after checking the binding as a start would.
pub(crate) fn control_path(binding: &Binding, aliases: &[String], config: Option<&str>) -> Result<String, SshIssue> {
    // The platform first: on Windows a master is refused as unavailable, whatever the path looks like.
    if !cfg!(unix) {
        return Err(SshIssue::ClientUnavailable);
    }
    if !valid_id(&binding.id) || !valid_dir_text(&binding.dir) {
        return Err(SshIssue::InvalidAlias);
    }
    platform::check_dir(&binding.dir)?;
    Ok(format!("{}/{}", binding.dir, socket_name(&binding.id, aliases.len() - 1, aliases, config)))
}

/// Whether the master at `socket` runs: the path is a socket of this user and its master answers `-O check`.
pub(crate) fn live(bastion: &crate::ssh::Bastion, socket: &str) -> bool {
    platform::live(bastion, socket)
}

#[cfg(unix)]
mod platform {
    use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
    use std::os::unix::process::CommandExt;

    use super::*;

    pub(super) fn answer(operation: &str, source: Option<&Source>, input: Input) -> Reply {
        if !valid_dir_text(&input.dir) {
            return Reply::issue(SshIssue::ClientUnavailable);
        }
        if operation == SWEEP {
            return match sweep(&input.dir) {
                Ok(swept) => Reply::status(None, None, Some(swept)),
                Err(issue) => Reply::issue(issue),
            };
        }
        let Some(source) = source else { return Reply::invalid() };
        let bastion = match crate::ssh::Bastion::configure_with(source, &input.interactive, &input.answers) {
            Ok(Some(bastion)) => bastion,
            Ok(None) => return Reply::issue(SshIssue::InvalidAlias),
            Err(issue) => return Reply::issue(issue),
        };
        if let Err(issue) = check_dir(&input.dir) {
            return Reply::issue(issue);
        }
        let id = match input.id {
            Some(id) => id,
            None if operation == START => match new_id() {
                Some(id) => id,
                None => return Reply::issue(SshIssue::ClientUnavailable),
            },
            None => return Reply::invalid(),
        };
        let aliases = bastion.aliases();
        let sockets: Vec<String> = (0..aliases.len()).map(|hop| format!("{}/{}", input.dir, socket_name(&id, hop, &aliases, bastion.config()))).collect();
        match operation {
            CHECK => Reply::status(Some(id), Some(sockets.iter().all(|socket| live(&bastion, socket))), None),
            STOP => match Lock::take(&input.dir) {
                Ok(_lock) => {
                    // Every hop is tried, inner hops first, even after one that would not stop.
                    let stopped = sockets.iter().rev().fold(true, |stopped, socket| exit(&bastion, socket) && stopped);
                    Reply::status(Some(id), Some(!stopped), None)
                }
                Err(issue) => Reply::issue(issue),
            },
            _ => start(&bastion, &input.dir, id, &sockets),
        }
    }

    /// Start every hop's master that does not run yet, in order. A question or a refused answer leaves the masters
    /// already running, so the app can answer and start again without the hops before being asked anew; any other
    /// failure stops the route's masters, so nothing signed in is left that no start will come back for.
    fn start(bastion: &crate::ssh::Bastion, dir: &str, id: String, sockets: &[String]) -> Reply {
        let unavailable = Reply::issue(SshIssue::ClientUnavailable);
        if crate::ssh_askpass::client_version(bastion.executable()).is_none_or(|version| version < OLDEST_OPENSSH) {
            return unavailable;
        }
        if sockets.len() > 1 && !crate::ssh::regular_file(crate::ssh::NO_FALLBACK) {
            return unavailable;
        }
        let Ok(_lock) = Lock::take(dir) else { return unavailable };
        let plan = bastion.plan();
        for hop in 0..sockets.len() {
            if live(bastion, &sockets[hop]) {
                continue;
            }
            // A socket that accepts but whose master did not answer is neither used nor replaced.
            let outcome = if !remove_stale(&sockets[hop]) {
                Err((SshIssue::ClientUnavailable, None))
            } else if hop > 0 && !live(bastion, &sockets[hop - 1]) {
                Err((SshIssue::ConnectionFailed, None))
            } else {
                start_hop(bastion, hop, sockets, plan.as_ref())
            };
            if let Err((issue, question)) = outcome {
                if !matches!(issue, SshIssue::InteractiveRequired(_) | SshIssue::AuthRejected(_)) {
                    for socket in sockets.iter().rev() {
                        exit(bastion, socket);
                    }
                }
                // The id goes back with every outcome: masters of earlier hops may run under it.
                return Reply { ssh_question: question, ssh_master: Some(Status { id: Some(id), live: Some(false), swept: None }), ..Reply::issue(issue) };
            }
        }
        Reply::status(Some(id), Some(true), None)
    }

    /// Start hop `hop`'s master and wait until it runs in the background, or report why it does not.
    fn start_hop(
        bastion: &crate::ssh::Bastion,
        hop: usize,
        sockets: &[String],
        plan: Option<&crate::ssh_host_key::Plan>,
    ) -> Result<(), (SshIssue, Option<crate::ssh_askpass::Question>)> {
        let unavailable = (SshIssue::ClientUnavailable, None);
        let mut command = bastion.master_command(hop, sockets, plan);
        let group = StartGroup::start().map_err(|_| unavailable.clone())?;
        if group.id() <= 0 {
            return Err(unavailable);
        }
        command.process_group(group.id());
        let broker = match bastion.auth() {
            Some(auth) => {
                let broker = crate::ssh_askpass::Broker::start(auth.clone(), group.id()).map_err(|_| unavailable.clone())?;
                command
                    .env("SSH_ASKPASS", auth.askpass())
                    .env("SSH_ASKPASS_REQUIRE", "force")
                    .env(crate::ssh_askpass::SOCKET_ENV, broker.socket())
                    .env(crate::ssh_askpass::HOP_ENV, hop.to_string());
                Some(broker)
            }
            None => None,
        };
        let mut child = command.spawn().map_err(|_| unavailable.clone())?;
        let deadline = std::time::Instant::now() + SIGN_IN_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(10)),
                _ => break None,
            }
        };
        if status.is_some_and(|status| status.success()) && live(bastion, &sockets[hop]) {
            // The broker goes first: it must not signal a group this driver no longer owns.
            drop(broker);
            group.release();
            return Ok(());
        }
        let shared = broker.as_ref().map(crate::ssh_askpass::Broker::shared);
        drop(broker);
        drop(group);
        let _ = child.kill();
        let _ = child.wait();
        if let Some(verdict) = shared.as_ref().and_then(|shared| shared.verdict()) {
            use crate::ssh_askpass::Verdict;
            return Err(match verdict {
                Verdict::Rejected(hop) => (SshIssue::AuthRejected(hop), None),
                Verdict::Interactive(hop) => (SshIssue::InteractiveRequired(hop), shared.and_then(|shared| shared.question())),
                Verdict::Refused => (SshIssue::ConnectionFailed, None),
            });
        }
        Err((plan.and_then(|plan| plan.run.as_ref()).map_or(SshIssue::ConnectionFailed, |run| run.classify_from(hop)), None))
    }

    /// Stop every master in `dir`, inner hops first, and remove every socket of ours left there: at app start no
    /// connection is open, so anything here is left from an app that did not close its masters (it was killed).
    fn sweep(dir: &str) -> Result<usize, SshIssue> {
        let unavailable = SshIssue::ClientUnavailable;
        check_dir(dir)?;
        let client = crate::ssh::SystemClient::find().ok_or(unavailable)?;
        let _lock = Lock::take(dir)?;
        let mut sockets: Vec<(usize, String)> = std::fs::read_dir(dir)
            .map_err(|_| unavailable)?
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let name = entry.file_name().into_string().ok().filter(|name| valid_socket_name(name))?;
                let hop = usize::from(*name.as_bytes().last()? - b'0');
                Some((hop, format!("{dir}/{name}")))
            })
            .filter(|(_, socket)| ours(socket))
            .collect();
        sockets.sort_by(|a, b| b.cmp(a));
        Ok(sockets.iter().filter(|(_, socket)| exit(&client, socket)).count())
    }

    /// The app's directory: absolute, not a link, owned by this user, mode exactly 0700.
    pub(super) fn check_dir(dir: &str) -> Result<(), SshIssue> {
        let metadata = std::fs::symlink_metadata(dir).map_err(|_| SshIssue::ClientUnavailable)?;
        private(&metadata).then_some(()).ok_or(SshIssue::ClientUnavailable)
    }

    fn private(metadata: &std::fs::Metadata) -> bool {
        // SAFETY: geteuid only reads this process's credentials.
        metadata.is_dir() && metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o7777 == 0o700
    }

    /// Whether `socket` is a socket of this user (and not a link to one).
    fn ours(socket: &str) -> bool {
        // SAFETY: as above.
        std::fs::symlink_metadata(socket).is_ok_and(|metadata| metadata.file_type().is_socket() && metadata.uid() == unsafe { libc::geteuid() })
    }

    /// Remove a socket of ours that nothing listens on. A socket that still accepts is never removed, even when its
    /// master did not answer `-O check` (a busy machine, the helper's time limit): removing it would leave a signed-in
    /// master nobody can reach or stop. Anything else at the name is not ours to remove either, and the start fails
    /// rather than let OpenSSH run a master without its socket.
    fn remove_stale(socket: &str) -> bool {
        match std::fs::symlink_metadata(socket) {
            Err(error) => error.kind() == std::io::ErrorKind::NotFound,
            Ok(_) if ours(socket) && refused(socket) => std::fs::remove_file(socket).is_ok(),
            Ok(_) => false,
        }
    }

    /// Whether connecting to `socket` is refused: no process listens on it any more (a killed master's socket).
    fn refused(socket: &str) -> bool {
        std::os::unix::net::UnixStream::connect(socket).is_err_and(|error| error.kind() == std::io::ErrorKind::ConnectionRefused)
    }

    pub(super) fn live(client: &impl Client, socket: &str) -> bool {
        ours(socket) && control(client, socket, "check")
    }

    /// Ask the master at `socket` to exit and wait briefly for it to remove its socket; remove a socket nothing
    /// listens on. Whether the socket is gone: one that still accepts stays, and is reported as not stopped.
    fn exit(client: &impl Client, socket: &str) -> bool {
        let asked = ours(socket) && control(client, socket, "exit");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        while asked && ours(socket) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        remove_stale(socket) && !ours(socket)
    }

    /// `ssh -O <command>` to the master at `socket`. No configuration file is read (`-F none`): a control command
    /// only talks to the socket, and the user's configuration must not add anything to it.
    fn control(client: &impl Client, socket: &str, command: &str) -> bool {
        let mut control = client.client();
        control.args(["-F", "none", "-o", &format!("ControlPath={socket}"), "-O", command, "--", "dataflect-master"]);
        crate::ssh_host_key::bounded_stderr(&mut control).is_some_and(|(code, _)| code == 0)
    }

    /// What runs `ssh -O`: a configured bastion, or the bare system client for a sweep.
    pub(crate) trait Client {
        fn client(&self) -> std::process::Command;
    }

    impl Client for crate::ssh::Bastion {
        fn client(&self) -> std::process::Command {
            crate::ssh::Bastion::client(self)
        }
    }

    impl Client for crate::ssh::SystemClient {
        fn client(&self) -> std::process::Command {
            crate::ssh::SystemClient::client(self)
        }
    }

    /// 128 random bits from the system.
    fn new_id() -> Option<String> {
        use std::io::Read;
        let mut bytes = [0u8; ID_LENGTH / 2];
        std::fs::File::open("/dev/urandom").and_then(|mut random| random.read_exact(&mut bytes)).ok()?;
        Some(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
    }

    /// An exclusive lock on the app's directory, held for one start, stop or sweep: opened without following a
    /// link, checked again on the open descriptor, released when the descriptor closes with it.
    struct Lock {
        _file: std::fs::File,
    }

    impl Lock {
        fn take(dir: &str) -> Result<Self, SshIssue> {
            let unavailable = SshIssue::ClientUnavailable;
            let file = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(dir)
                .map_err(|_| unavailable)?;
            if !file.metadata().is_ok_and(|metadata| private(&metadata)) {
                return Err(unavailable);
            }
            let deadline = std::time::Instant::now() + LOCK_TIMEOUT;
            loop {
                // SAFETY: the descriptor is open for the call; flock only changes its lock.
                if unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&file), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                    return Ok(Self { _file: file });
                }
                if std::time::Instant::now() >= deadline {
                    return Err(unavailable);
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }

    /// A master start's own process group, led by a watchdog shell like a chain's (`ssh::ChainGroup`): when this
    /// driver drops the handle or dies, the shell reads the end of its input and kills the group, the client and
    /// any askpass call with it. Once the master runs, [`StartGroup::release`] tells the shell to leave without
    /// killing, because a later hop's proxy mux client is in the group and the master needs it.
    pub(super) struct StartGroup {
        watchdog: std::process::Child,
        lifeline: Option<std::process::ChildStdin>,
        released: bool,
    }

    impl StartGroup {
        pub(super) fn start() -> std::io::Result<Self> {
            let mut watchdog = std::process::Command::new("/bin/sh")
                .args(["-c", "read -r line; [ \"$line\" = release ] || kill -s KILL -- -$$"])
                .current_dir("/")
                .env_clear()
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .process_group(0)
                .spawn()?;
            let lifeline = watchdog.stdin.take().ok_or(std::io::ErrorKind::BrokenPipe)?;
            Ok(Self { watchdog, lifeline: Some(lifeline), released: false })
        }

        /// The group's ID: the watchdog's PID, reserved while this handle has not reaped it; 0 if it does not fit.
        pub(super) fn id(&self) -> libc::pid_t {
            libc::pid_t::try_from(self.watchdog.id()).unwrap_or(0)
        }

        pub(super) fn release(mut self) {
            use std::io::Write;
            if let Some(mut lifeline) = self.lifeline.take()
                && lifeline.write_all(b"release\n").is_ok()
            {
                drop(lifeline);
                self.released = self.watchdog.wait().is_ok();
            }
        }
    }

    impl Drop for StartGroup {
        fn drop(&mut self) {
            if !self.released {
                // Never `killpg(0)`, which is this driver's own group.
                if self.id() > 0 {
                    // SAFETY: killpg only signals; the leader is not reaped yet, so the group is still this handle's.
                    unsafe { libc::killpg(self.id(), libc::SIGKILL) };
                }
                drop(self.lifeline.take());
                let _ = self.watchdog.wait();
            }
        }
    }
}

#[cfg(not(unix))]
mod platform {
    use super::*;

    /// Windows: OpenSSH for Windows has no control masters (`ControlMaster` is not supported there) and nobody has
    /// run one: every master operation is refused honestly.
    pub(super) fn answer(_: &str, _: Option<&Source>, _: Input) -> Reply {
        Reply::issue(SshIssue::ClientUnavailable)
    }

    pub(super) fn check_dir(_: &str) -> Result<(), SshIssue> {
        Err(SshIssue::ClientUnavailable)
    }

    pub(super) fn live(_: &crate::ssh::Bastion, _: &str) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "0123456789abcdef0123456789abcdef";

    /// A short owner-only directory: the sockets must fit their limit, which a macOS temporary directory does not.
    fn short_dir() -> tempfile::TempDir {
        let dir = tempfile::Builder::new().prefix("dfm").tempdir_in("/tmp").unwrap();
        // tempfile leaves the mode to the umask; the app creates its directory as 0700.
        #[cfg(unix)]
        std::fs::set_permissions(dir.path(), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        dir
    }

    fn reply(operation: &str, request: serde_json::Value) -> serde_json::Value {
        serde_json::from_str(&crate::json::go_encode(&answer(operation, request.to_string().as_bytes())).unwrap()).unwrap()
    }

    /// Names are unguessable digests bound to the id, the hop and the route up to it, and always fit the limit.
    #[test]
    fn socket_names_bind_the_route_and_fit() {
        let route = |aliases: &[&str]| aliases.iter().map(|alias| (*alias).to_owned()).collect::<Vec<_>>();
        let abc = route(&["a", "b", "c"]);
        let name = socket_name(ID, 1, &abc, None);
        assert!(valid_socket_name(&name) && name.ends_with("-1"), "{name}");
        // Hop 1's name depends only on the hops up to it.
        assert_eq!(socket_name(ID, 1, &route(&["a", "b", "x"]), None), name);
        assert_ne!(socket_name(ID, 1, &route(&["x", "b", "c"]), None), name);
        assert_ne!(socket_name(ID, 2, &abc, None), name);
        assert_ne!(socket_name(&ID.replace('0', "1"), 1, &abc, None), name);
        assert_ne!(socket_name(ID, 1, &abc, Some("/etc/ssh/config")), name);
        for bad in ["", "x-1", &format!("{}-4", "a".repeat(NAME_DIGITS)), &format!("{}-1", "A".repeat(NAME_DIGITS)), &format!("{}-10", "a".repeat(NAME_DIGITS))]
        {
            assert!(!valid_socket_name(bad), "{bad}");
        }
        for id in ["", "0123", &ID.to_uppercase(), &format!("{ID}0"), &ID.replace('0', "g")] {
            assert!(!valid_id(id), "{id}");
        }
        let longest = format!("/{}", "d".repeat(SOCKET_PATH_LIMIT - NAME_DIGITS - 4));
        assert!(valid_dir_text(&longest));
        assert_eq!(format!("{longest}/{name}").len(), SOCKET_PATH_LIMIT);
        assert!(!valid_dir_text(&format!("{longest}d")));
        for dir in ["", "/", "tmp", "/tmp/", "/tmp//x", "/tmp/./x", "/tmp/../x", "/tmp/a b", "/tmp/%d", "/tmp/a'b", "/tmp/a$b", "/tmp/é"] {
            assert!(!valid_dir_text(dir), "{dir:?}");
        }
    }

    /// Each operation takes only its own shape: a start or check or stop names a route, check and stop a master id,
    /// only a start answers, and a sweep names nothing but the directory.
    #[test]
    fn requests_take_only_their_shape() {
        let dir = short_dir();
        let dir = dir.path().to_str().unwrap();
        let source = serde_json::json!({"engine": "postgres", "host": "db", "port": 5432, "database": "app", "user": "u", "ssh_bastion": "edge"});
        let invalid = serde_json::json!({"error": "Invalid database request."});
        let answer = serde_json::json!([{"hop": 0, "prompt_digest": "a".repeat(64), "answer": "1"}]);
        for (operation, request) in [
            (START, serde_json::json!({"operation": START, "ssh_master": {"dir": dir}})),
            (START, serde_json::json!({"operation": CHECK, "source": source, "ssh_master": {"dir": dir}})),
            (START, serde_json::json!({"operation": START, "source": source, "ssh_master": {"dir": dir, "id": "x"}})),
            (START, serde_json::json!({"operation": START, "source": source, "ssh_master": {"dir": dir, "extra": 1}})),
            (START, serde_json::json!({"operation": START, "source": source, "ssh_master": {"dir": dir}, "sql": "x"})),
            (
                START,
                serde_json::json!({"operation": START, "source": {"engine": "postgres", "ssh_bastion": "edge", "ssh_master": {"dir": dir, "id": ID}}, "ssh_master": {"dir": dir}}),
            ),
            (CHECK, serde_json::json!({"operation": CHECK, "source": source, "ssh_master": {"dir": dir}})),
            (STOP, serde_json::json!({"operation": STOP, "ssh_master": {"dir": dir, "id": ID}})),
            (STOP, serde_json::json!({"operation": STOP, "source": source, "ssh_master": {"dir": dir, "id": ID, "answers": answer}})),
            (SWEEP, serde_json::json!({"operation": SWEEP, "source": source, "ssh_master": {"dir": dir}})),
            (SWEEP, serde_json::json!({"operation": SWEEP, "ssh_master": {"dir": dir, "id": ID}})),
            (SWEEP, serde_json::json!({"operation": SWEEP})),
        ] {
            assert_eq!(reply(operation, request.clone()), invalid, "{request}");
        }
        assert!(operation(START) && operation(CHECK) && operation(STOP) && operation(SWEEP) && !operation("ssh-master"));
    }

    /// The directory must be the app's own: a link, a directory others can enter, or a path that does not exist is
    /// refused before any client runs.
    #[cfg(unix)]
    #[test]
    fn directories_must_be_private() {
        use std::os::unix::fs::PermissionsExt;
        let unavailable = serde_json::json!({"ssh_issue": {"code": "client_unavailable"}, "error": SshIssue::ClientUnavailable.text()});
        let dir = short_dir();
        let path = dir.path().to_str().unwrap().to_owned();
        assert_eq!(reply(SWEEP, serde_json::json!({"operation": SWEEP, "ssh_master": {"dir": path}})), serde_json::json!({"ssh_master": {"swept": 0}}));
        let link = format!("{path}l");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        let open = short_dir();
        std::fs::set_permissions(open.path(), std::fs::Permissions::from_mode(0o750)).unwrap();
        for dir in [link.clone(), open.path().to_str().unwrap().to_owned(), format!("{path}/missing"), "/tmp/a b".to_owned()] {
            assert_eq!(reply(SWEEP, serde_json::json!({"operation": SWEEP, "ssh_master": {"dir": dir}})), unavailable, "{dir}");
            let binding = Binding { dir: dir.clone(), id: ID.to_owned() };
            assert!(control_path(&binding, &["edge".to_owned()], None).is_err(), "{dir}");
        }
        std::fs::remove_file(&link).unwrap();
        let binding = Binding { dir: path.clone(), id: ID.to_owned() };
        let socket = control_path(&binding, &["a".to_owned(), "edge".to_owned()], None).unwrap();
        assert_eq!(socket, format!("{path}/{}", socket_name(ID, 1, &["a".to_owned(), "edge".to_owned()], None)));
    }

    /// A sweep removes sockets of ours that no master listens on, inner hops first, and leaves every other file;
    /// such a socket is never taken as a live master.
    #[cfg(unix)]
    #[test]
    fn sweeps_remove_stale_sockets() {
        if crate::ssh::SystemClient::find().is_none() {
            return;
        }
        let dir = short_dir();
        let path = dir.path().to_str().unwrap();
        let aliases = vec!["a".to_owned(), "edge".to_owned()];
        let stale: Vec<String> = (0..2).map(|hop| format!("{path}/{}", socket_name(ID, hop, &aliases, None))).collect();
        for socket in &stale {
            // A listener that is gone leaves its socket file behind, as a killed master does.
            drop(std::os::unix::net::UnixListener::bind(socket).unwrap());
            assert!(std::path::Path::new(socket).exists());
        }
        std::fs::write(format!("{path}/notes"), "x").unwrap();
        std::fs::write(format!("{path}/{}-0", "a".repeat(NAME_DIGITS)), "not a socket").unwrap();
        let source: Source = serde_json::from_value(serde_json::json!({
            "engine": "postgres", "host": "db", "port": 5432, "database": "app", "user": "u", "ssh_bastion": "edge", "ssh_jumps": ["a"],
        }))
        .unwrap();
        if let Ok(Some(bastion)) = crate::ssh::Bastion::configure(&source) {
            assert!(!live(&bastion, &stale[1]));
            let check = reply(CHECK, serde_json::json!({"operation": CHECK, "source": source_json(), "ssh_master": {"dir": path, "id": ID}}));
            assert_eq!(check, serde_json::json!({"ssh_master": {"id": ID, "live": false}}));
        }
        assert_eq!(reply(SWEEP, serde_json::json!({"operation": SWEEP, "ssh_master": {"dir": path}})), serde_json::json!({"ssh_master": {"swept": 2}}));
        assert!(stale.iter().all(|socket| !std::path::Path::new(socket).exists()));
        assert!(std::path::Path::new(&format!("{path}/notes")).exists());
        assert!(std::path::Path::new(&format!("{path}/{}-0", "a".repeat(NAME_DIGITS))).exists());
    }

    /// A start's group: dropped, it takes its members down (a failed or killed start leaves no client); released,
    /// it leaves them running (a master's proxy mux client must live on), and only the watchdog goes.
    #[cfg(unix)]
    #[test]
    fn start_groups_are_killed_unless_released() {
        use std::os::unix::process::CommandExt;
        let member = |group: &platform::StartGroup| {
            let mut child = std::process::Command::new("/bin/sleep").arg("30").process_group(group.id()).spawn().unwrap();
            let pid = child.id();
            std::thread::spawn(move || child.wait());
            pid as libc::pid_t
        };
        // SAFETY: signal 0 only checks that the process exists.
        let alive = |pid: libc::pid_t| unsafe { libc::kill(pid, 0) } == 0;
        let gone = |pid: libc::pid_t| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while alive(pid) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            !alive(pid)
        };
        let group = platform::StartGroup::start().unwrap();
        let pid = member(&group);
        drop(group);
        assert!(gone(pid), "a dropped group kills its members");
        let group = platform::StartGroup::start().unwrap();
        let pid = member(&group);
        group.release();
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(alive(pid), "a released group leaves its members");
        // SAFETY: the member is this test's own child.
        unsafe { libc::kill(pid, libc::SIGKILL) };
    }

    /// A socket something still accepts on, though no master answers `-O check` there, is never removed or counted:
    /// it could be a master that only failed to answer in time.
    #[cfg(unix)]
    #[test]
    fn sockets_that_accept_are_kept() {
        if crate::ssh::SystemClient::find().is_none() {
            return;
        }
        let dir = short_dir();
        let path = dir.path().to_str().unwrap();
        let aliases = vec!["edge".to_owned()];
        let socket = format!("{path}/{}", socket_name(ID, 0, &aliases, None));
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        // Accept and hang up at once, so each `ssh -O` fails quickly rather than at its time limit.
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                drop(stream);
            }
        });
        assert_eq!(reply(SWEEP, serde_json::json!({"operation": SWEEP, "ssh_master": {"dir": path}})), serde_json::json!({"ssh_master": {"swept": 0}}));
        assert!(std::path::Path::new(&socket).exists());
        let source = serde_json::json!({"engine": "postgres", "host": "db", "port": 5432, "database": "app", "user": "u", "ssh_bastion": "edge"});
        let stop = reply(STOP, serde_json::json!({"operation": STOP, "source": source, "ssh_master": {"dir": path, "id": ID}}));
        assert_eq!(stop, serde_json::json!({"ssh_master": {"id": ID, "live": true}}), "not stopped, and said so");
        assert!(std::path::Path::new(&socket).exists());
        let start = reply(START, serde_json::json!({"operation": START, "source": source, "ssh_master": {"dir": path, "id": ID}}));
        assert_eq!(start["ssh_issue"], serde_json::json!({"code": "client_unavailable"}), "{start}");
        assert!(std::path::Path::new(&socket).exists());
    }

    fn source_json() -> serde_json::Value {
        serde_json::json!({"engine": "postgres", "host": "db", "port": 5432, "database": "app", "user": "u", "ssh_bastion": "edge", "ssh_jumps": ["a"]})
    }
}
