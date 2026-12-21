//! Shared by the driver's integration tests: the driver, the Go build's recorded replies, and a way to run one as the
//! app does.
//!
//! The Go build was the reference for the port and is gone. Its replies are recorded, normalized, in
//! `tests/golden/<test file>/<test>.json`, one per run of [`reference`] in the order the test makes them. A missing
//! reply, a different one, or one the test did not read fails the test. `DATAFLECT_GOLDEN=record` with a Go build at
//! `DATAFLECT_GO_DRIVER` writes them again (into `DATAFLECT_GOLDEN_DIR` when set); `DATAFLECT_GOLDEN=update` writes the
//! Rust driver's replies instead, for a change made on purpose, to be read in the diff.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub fn rust_driver() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_dataflect-database-driver"))
}

/// The Go build's place in a test. While recording (`DATAFLECT_GOLDEN=record`) it is the Go build at
/// `DATAFLECT_GO_DRIVER`; otherwise it is the Rust driver, and each of its replies must match, normalized, the reply
/// the Go build gave in the recording. Side effects and the replies a test feeds forward (review digests, archives)
/// are therefore always live.
pub fn reference() -> PathBuf {
    PathBuf::from(REFERENCE)
}

const REFERENCE: &str = "<the Go reference>";

/// One recorded reply, normalized by [`Normalizer`]: the text, or for binary output and text over [`LARGE`] bytes its
/// SHA-256 and length, or only the length where the bytes differ between runs (pg_dump archives carry their creation
/// time).
#[derive(serde::Serialize, serde::Deserialize, PartialEq, Debug, Clone)]
struct Recorded {
    code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    len: Option<usize>,
    /// Where the Rust driver deliberately answers otherwise (a request shape the app never sends, which it refuses):
    /// its reply, which replaces the Go one, and how many values the normalizer had numbered after the Go reply.
    #[serde(skip_serializing_if = "Option::is_none")]
    rust: Option<Box<Recorded>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    numbered: Option<usize>,
    /// What the test then read from the server (the tables a write left), normalized.
    #[serde(skip_serializing_if = "Option::is_none")]
    observed: Option<String>,
}

const LARGE: usize = 64 << 10;

/// Replaces what differs between runs: digests and other long hex values (numbered by first appearance in the test,
/// so a review's digest still has to come back in its apply), elapsed times, the numbers of session activity
/// (process ids, ages), SQL Server's generated constraint names and endpoint ports.
#[derive(Default, Clone)]
struct Normalizer {
    seen: std::collections::HashMap<String, usize>,
}

impl Normalizer {
    fn recorded(&mut self, outcome: &Outcome) -> Recorded {
        use sha2::Digest;
        let raw = deframed(&outcome.raw).unwrap_or_else(|| outcome.raw.clone());
        let Ok(text) = std::str::from_utf8(&raw) else {
            if raw.windows(5).any(|window| window == b"PGDMP") {
                return Recorded { code: outcome.code, text: None, sha256: None, len: Some(raw.len()), rust: None, numbered: None, observed: None };
            }
            let digest = sha2::Sha256::digest(&raw).iter().map(|byte| format!("{byte:02x}")).collect();
            return Recorded { code: outcome.code, text: None, sha256: Some(digest), len: Some(raw.len()), rust: None, numbered: None, observed: None };
        };
        let text = self.text(text);
        if text.len() > LARGE {
            let digest = sha2::Sha256::digest(text.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect();
            return Recorded { code: outcome.code, text: None, sha256: Some(digest), len: Some(text.len()), rust: None, numbered: None, observed: None };
        }
        Recorded { code: outcome.code, text: Some(text), sha256: None, len: None, rust: None, numbered: None, observed: None }
    }

    fn text(&mut self, text: &str) -> String {
        static PATTERNS: std::sync::OnceLock<[regex::Regex; 6]> = std::sync::OnceLock::new();
        let [elapsed, number, milliseconds, endpoint, constraint, hex] = PATTERNS.get_or_init(|| {
            [
                regex::Regex::new(r#""(query_)?elapsed_ms":\d+"#).unwrap(),
                regex::Regex::new(r#"\{"kind":"text","text":"\d+"\}"#).unwrap(),
                regex::Regex::new(r#""text":"\d+ ms""#).unwrap(),
                regex::Regex::new(r#"127\.0\.0\.1:\d+"#).unwrap(),
                regex::Regex::new(r#"(PK|UQ|FK|DF|CK)__([^"]*?)__[0-9A-F]{16}"#).unwrap(),
                regex::Regex::new(r#"\b[0-9a-f]{16,}\b"#).unwrap(),
            ]
        });
        let text = elapsed.replace_all(text, r#""${1}elapsed_ms":0"#);
        // Session activity: process ids, ages and blockers, and the order of the sessions, which follows their ids.
        let text = if text.contains(r#""Wait / stage""#) { sessions(&number.replace_all(&text, r#"{"kind":"text","text":"<n>"}"#)).into() } else { text };
        let text = milliseconds.replace_all(&text, r#""text":"<n> ms""#);
        let text = endpoint.replace_all(&text, "127.0.0.1:<port>");
        let text = constraint.replace_all(&text, "${1}__${2}__<id>");
        hex.replace_all(&text, |found: &regex::Captures| {
            let next = self.seen.len();
            format!("<h{}>", self.seen.entry(found[0].to_owned()).or_insert(next))
        })
        .into_owned()
    }
}

/// What a test reads from the server after a run, such as a dump of the tables a write left. After a reference run it
/// is recorded with that run's reply and checked against it later; after any other run it is ignored, so a test can
/// read the same state after the Go and the Rust run.
pub fn observed(text: &str) {
    REPLIES.with(|cell| {
        let mut cell = cell.borrow_mut();
        let Some(replies) = cell.as_mut().filter(|replies| !replies.observed && replies.next > 0) else { return };
        replies.observed = true;
        let at = replies.next - 1;
        let text = replies.normalizer.text(text);
        if replies.recording {
            replies.replies[at].observed = Some(text);
            std::fs::write(&replies.file, serde_json::to_string_pretty(&replies.replies).unwrap() + "\n").unwrap();
        } else if replies.replies[at].rust.is_none() {
            assert_eq!(
                Some(&text),
                replies.replies[at].observed.as_ref(),
                "{}: the server after reply {} differs from the Go build's",
                replies.file.display(),
                at + 1
            );
        }
    })
}

/// How long the Go build took for a run that `measured` timed: the measurement while recording, otherwise `took`, the
/// time the Go build was seen to take (for a cancellation, the delay before the signal).
pub fn go_time(measured: Duration, took: Option<Duration>) -> Duration {
    let took = took.expect("the time the Go build took");
    if std::env::var("DATAFLECT_GOLDEN").is_ok_and(|mode| mode == "record") { measured } else { took }
}

/// The local zone of every driver and server the tests start, so recorded timestamps do not depend on the machine.
pub const ZONE: &str = "Europe/Istanbul";

/// A session activity reply with its rows sorted.
fn sessions(text: &str) -> String {
    let Some((banner, line)) = text.split_once('\n') else { return text.to_owned() };
    let Ok(mut reply) = serde_json::from_str::<serde_json::Value>(line.trim_end()) else { return text.to_owned() };
    if let Some(rows) = reply["grid"]["rows"].as_array_mut() {
        rows.sort_by_key(|row| row.to_string());
    }
    format!("{banner}\n{reply}\n")
}

/// An export (`CYDBEXP1`) or backup (`CYDBBKP1`) without its frames, whose boundaries carry no meaning: the banner,
/// the tag, the file and the closing number.
fn deframed(raw: &[u8]) -> Option<Vec<u8>> {
    let rest = raw.strip_prefix(BANNER.as_bytes())?;
    let tag = rest.get(..8).filter(|tag| *tag == b"CYDBEXP1" || *tag == b"CYDBBKP1")?;
    let mut out = [BANNER.as_bytes(), tag].concat();
    let mut rest = &rest[8..];
    loop {
        let Some(length) = rest.get(..4) else { return Some(BANNER.as_bytes().to_vec()) };
        let length = u32::from_be_bytes(length.try_into().ok()?) as usize;
        rest = &rest[4..];
        if length != 0 && rest.len() < length {
            // A failed export: what was written before the failure depends on buffering.
            return Some(BANNER.as_bytes().to_vec());
        }
        if length == 0 {
            let end = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?);
            out.extend_from_slice(format!("\n<end {end}>").as_bytes());
            out.extend_from_slice(&rest[4..]);
            return Some(out);
        }
        out.extend_from_slice(rest.get(..length)?);
        rest = &rest[length..];
    }
}

/// The recorded replies of the test running on this thread, and how many it read.
struct Replies {
    file: PathBuf,
    recording: bool,
    /// Whether the last reference reply already has what the test observed after it.
    observed: bool,
    replies: Vec<Recorded>,
    next: usize,
    normalizer: Normalizer,
}

thread_local! {
    static REPLIES: std::cell::RefCell<Option<Replies>> = const { std::cell::RefCell::new(None) };
}

/// Held by every test that may compare with the reference: when the test ends, every recorded reply must have been
/// read. Declared first in the test, so its servers are gone before it checks.
#[must_use]
pub struct RepliesRead(());

pub fn replies() -> RepliesRead {
    RepliesRead(())
}

impl Drop for RepliesRead {
    fn drop(&mut self) {
        let Some(replies) = REPLIES.with(|cell| cell.borrow_mut().take()) else { return };
        if !replies.recording && replies.next != replies.replies.len() && !std::thread::panicking() {
            panic!("{}: the test read {} of {} recorded Go replies", replies.file.display(), replies.next, replies.replies.len());
        }
    }
}

fn golden_file() -> PathBuf {
    let thread = std::thread::current();
    let test = thread.name().filter(|name| *name != "main").expect("recorded Go replies need each test on its own named thread");
    let file = test.rsplit("::").next().unwrap_or(test);
    let root = std::env::var_os("DATAFLECT_GOLDEN_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden"));
    root.join(env!("CARGO_CRATE_NAME")).join(format!("{file}.json"))
}

fn recording() -> bool {
    std::env::var("DATAFLECT_GOLDEN").is_ok_and(|mode| mode == "record" || mode == "update")
}

/// The driver that answers for the Go build while recording: the Go build itself, or with `DATAFLECT_GOLDEN=update`
/// the Rust driver, for a reply that changes on purpose (or a server version that answers otherwise).
fn recorded_driver() -> PathBuf {
    if std::env::var("DATAFLECT_GOLDEN").is_ok_and(|mode| mode == "update") {
        return rust_driver();
    }
    std::env::var_os("DATAFLECT_GO_DRIVER").map(PathBuf::from).expect("recording needs the Go build at DATAFLECT_GO_DRIVER")
}

fn reference_run(args: &[&str], stdin: &[u8], sigterm_after: Option<Duration>, env: &[(&str, &str)]) -> (Outcome, Duration) {
    reference_with(|driver| run_timed(&driver.to_path_buf(), args, stdin, false, sigterm_after, env))
}

/// Runs the reference: `run` gets the Go build while recording, and the Rust driver otherwise, whose reply must then
/// match the recorded one.
pub fn reference_with(run: impl FnOnce(&Path) -> (Outcome, Duration)) -> (Outcome, Duration) {
    REPLIES.with(|cell| {
        let mut cell = cell.borrow_mut();
        let replies = cell.get_or_insert_with(|| {
            let file = golden_file();
            if recording() {
                return Replies { file, recording: true, observed: true, replies: Vec::new(), next: 0, normalizer: Normalizer::default() };
            }
            let text = std::fs::read_to_string(&file).unwrap_or_else(|_| panic!("no recorded Go replies at {}", file.display()));
            let replies: Vec<Recorded> = serde_json::from_str(&text).unwrap();
            Replies { file, recording: false, observed: true, replies, next: 0, normalizer: Normalizer::default() }
        });
        if replies.recording {
            let (outcome, elapsed) = run(&recorded_driver());
            replies.observed = false;
            let recorded = replies.normalizer.recorded(&outcome);
            replies.replies.push(recorded);
            std::fs::create_dir_all(replies.file.parent().unwrap()).unwrap();
            std::fs::write(&replies.file, serde_json::to_string_pretty(&replies.replies).unwrap() + "\n").unwrap();
            replies.next += 1;
            return (outcome, elapsed);
        }
        let at = replies.next;
        replies.next += 1;
        replies.observed = false;
        let (outcome, elapsed) = run(&rust_driver());
        let Some(want) = replies.replies.get(at) else {
            panic!("{}: the test asked for Go reply {} of {}", replies.file.display(), at + 1, replies.replies.len());
        };
        if let (Some(rust), Some(numbered)) = (&want.rust, want.numbered) {
            let have = replies.normalizer.clone().recorded(&outcome);
            assert_eq!(have, **rust, "{}: reply {} differs from the recorded Rust one", replies.file.display(), at + 1);
            while replies.normalizer.seen.len() < numbered {
                let next = replies.normalizer.seen.len();
                replies.normalizer.seen.insert(format!("<a value only the Go reply {} had: {next}>", at + 1), next);
            }
            return (outcome, elapsed);
        }
        let have = replies.normalizer.recorded(&outcome);
        let want = Recorded { observed: None, ..want.clone() };
        assert_eq!(have, want, "{}: reply {} differs from the Go build's", replies.file.display(), at + 1);
        (outcome, elapsed)
    })
}

/// What one run printed and how it ended.
#[derive(Debug, PartialEq, Eq)]
pub struct Outcome {
    pub stdout: String,
    pub code: Option<i32>,
    /// The exact bytes, for output that is not text.
    pub raw: Vec<u8>,
}

/// How long a driver may take to print its first line before the test gives up on it.
const FIRST_LINE_TIMEOUT: Duration = Duration::from_secs(10);

/// One run as the app does it: a cleared environment, and the request written only after the driver's first line
/// (or its exit), because the app reads the protocol banner before it sends the request. `answer_here` is false for
/// the request shapes the Rust driver once handed to the Go build: see [`compare_left_to_go`].
pub fn run(driver: &PathBuf, args: &[&str], stdin: &[u8], answer_here: bool) -> Outcome {
    run_timed(driver, args, stdin, answer_here, None, &[]).0
}

/// [`run`], sending SIGTERM `sigterm_after` the request was written, as the app does when the user cancels. Also
/// returns how long the run took from the request to the exit.
/// `env` adds variables to the cleared environment, such as `TZ` to run in another local zone.
pub fn run_timed(
    driver: &PathBuf,
    args: &[&str],
    stdin: &[u8],
    answer_here: bool,
    sigterm_after: Option<Duration>,
    env: &[(&str, &str)],
) -> (Outcome, Duration) {
    if driver.as_os_str() == REFERENCE {
        return reference_run(args, stdin, sigterm_after, env);
    }
    let mut command = Command::new(driver);
    command.args(args).env_clear().stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    let _ = answer_here;
    if !env.iter().any(|(name, _)| *name == "TZ") {
        command.env("TZ", ZONE);
    }
    command.envs(env.iter().copied());
    let mut child = command.spawn().unwrap();
    let mut output = child.stdout.take().unwrap();
    let (first_line, waited) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut stdout = Vec::new();
        let mut byte = [0];
        let mut signalled = false;
        while let Ok(1) = output.read(&mut byte) {
            stdout.push(byte[0]);
            if byte[0] == b'\n' && !signalled {
                signalled = true;
                let _ = first_line.send(());
            }
        }
        // EOF also releases the request: the driver ended without a banner.
        let _ = first_line.send(());
        stdout
    });
    if waited.recv_timeout(FIRST_LINE_TIMEOUT).is_err() {
        let _ = child.kill();
        panic!("{} {args:?} printed nothing within {FIRST_LINE_TIMEOUT:?} while waiting for the request", driver.display());
    }
    let mut input = child.stdin.take().unwrap();
    // The driver may exit before reading: a closed pipe is not a failure here.
    let _ = input.write_all(stdin);
    drop(input);
    let started = Instant::now();
    if let Some(delay) = sigterm_after {
        std::thread::sleep(delay);
        #[cfg(unix)]
        // SAFETY: the PID of our own unreaped child.
        unsafe {
            libc::kill(child.id() as i32, libc::SIGTERM)
        };
    }
    let status = child.wait().unwrap();
    let elapsed = started.elapsed();
    let stdout = reader.join().unwrap();
    (Outcome { stdout: String::from_utf8_lossy(&stdout).into_owned(), code: status.code(), raw: stdout }, elapsed)
}

/// Start the driver as the app does, in a process group of its own, send `stdin` after its banner, and `settle`
/// after `ready` holds kill the whole group with SIGKILL, as the app stops a driver that does not end.
#[cfg(unix)]
pub fn run_group_killed(args: &[&str], stdin: &[u8], env: &[(&str, &str)], ready: impl Fn() -> bool, settle: Duration) {
    use std::os::unix::process::CommandExt;
    let mut command = Command::new(rust_driver());
    command.args(args).env_clear().env("TZ", ZONE).envs(env.iter().copied()).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    command.process_group(0);
    let mut child = command.spawn().unwrap();
    let mut output = child.stdout.take().unwrap();
    let mut byte = [0];
    while output.read(&mut byte).unwrap() == 1 && byte[0] != b'\n' {}
    let mut input = child.stdin.take().unwrap();
    input.write_all(stdin).unwrap();
    drop(input);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready() {
        assert!(Instant::now() < deadline, "the driver never got ready");
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(settle);
    // SAFETY: the group of our own unreaped child.
    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
    child.wait().unwrap();
}

/// The Go reply, after checking that the Rust driver gives the same one. `answer_here` also requires that the Rust
/// code produced it without the Go build.
pub fn same(args: &[&str], stdin: &[u8], answer_here: bool) -> Option<Outcome> {
    let go = reference();
    let want = run(&go, args, stdin, false);
    let have = run(&rust_driver(), args, stdin, answer_here);
    assert_eq!(have, want, "args {args:?}, request {}: the Rust driver differs from the Go reference", String::from_utf8_lossy(stdin));
    Some(want)
}

pub fn checked(command: &mut Command) {
    let output = command.output().unwrap();
    assert!(output.status.success(), "{command:?}: {}", String::from_utf8_lossy(&output.stderr));
}

pub fn openssl(dir: &Path, args: &[&str]) {
    checked(Command::new("openssl").current_dir(dir).args(args));
}

/// A test CA and a server certificate it signed for `127.0.0.1` only, plus an unrelated CA.
pub fn certificates(dir: &Path) {
    std::fs::write(dir.join("ca.ext"), "basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\n").unwrap();
    std::fs::write(dir.join("server.ext"), "basicConstraints=CA:FALSE\nsubjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth\n").unwrap();
    for ca in ["ca", "other-ca"] {
        openssl(
            dir,
            &[
                "req",
                "-new",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                &format!("{ca}.key"),
                "-out",
                &format!("{ca}.csr"),
                "-subj",
                &format!("/CN=Dataflect test {ca}"),
            ],
        );
        openssl(
            dir,
            &["x509", "-req", "-in", &format!("{ca}.csr"), "-signkey", &format!("{ca}.key"), "-out", &format!("{ca}.pem"), "-days", "2", "-extfile", "ca.ext"],
        );
    }
    openssl(dir, &["req", "-new", "-newkey", "rsa:2048", "-nodes", "-keyout", "server.key", "-out", "server.csr", "-subj", "/CN=127.0.0.1"]);
    openssl(
        dir,
        &[
            "x509",
            "-req",
            "-in",
            "server.csr",
            "-CA",
            "ca.pem",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-out",
            "server.pem",
            "-days",
            "2",
            "-extfile",
            "server.ext",
        ],
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.join("server.key"), std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

/// Client certificates: `client` for `certuser` from the test CA, and `stranger` for `certuser` from the other CA.
pub fn client_certificates(dir: &Path) {
    std::fs::write(dir.join("client.ext"), "basicConstraints=CA:FALSE\nextendedKeyUsage=clientAuth\n").unwrap();
    for (name, ca) in [("client", "ca"), ("stranger", "other-ca")] {
        openssl(
            dir,
            &["req", "-new", "-newkey", "rsa:2048", "-nodes", "-keyout", &format!("{name}.key"), "-out", &format!("{name}.csr"), "-subj", "/CN=certuser"],
        );
        openssl(
            dir,
            &[
                "x509",
                "-req",
                "-in",
                &format!("{name}.csr"),
                "-CA",
                &format!("{ca}.pem"),
                "-CAkey",
                &format!("{ca}.key"),
                "-CAcreateserial",
                "-out",
                &format!("{name}.pem"),
                "-days",
                "2",
                "-extfile",
                "client.ext",
            ],
        );
    }
}

/// The reply with the elapsed time, which differs between any two runs, set to 0.
pub fn without_elapsed(stdout: &str) -> String {
    let Some(start) = stdout.find("\"query_elapsed_ms\":") else { return stdout.to_owned() };
    let digits = start + "\"query_elapsed_ms\":".len();
    let end = stdout[digits..].find(|char: char| !char.is_ascii_digit()).map_or(stdout.len(), |end| digits + end);
    format!("{}0{}", &stdout[..digits], &stdout[end..])
}

/// A reply with each statement's elapsed milliseconds set to zero, since they differ from run to run.
pub fn without_script_elapsed(stdout: &str) -> String {
    let mut text = stdout.to_owned();
    let mut from = 0;
    while let Some(found) = text[from..].find("\"query_elapsed_ms\":") {
        let digits = from + found + "\"query_elapsed_ms\":".len();
        let end = text[digits..].find(|char: char| !char.is_ascii_digit()).map_or(text.len(), |end| digits + end);
        text.replace_range(digits..end, "0");
        from = digits;
    }
    text
}

/// A disposable OpenSSH server on loopback that only lets this user in with a test key, and the client
/// configuration for it: `jump` trusts its host key, `unknown` has no host key on file and `changed` another key.
/// `stall` is a listener that sends an SSH banner and then nothing, so a client to it hangs in its key exchange.
pub struct Bastion {
    dir: tempfile::TempDir,
    sshd: std::process::Child,
    stall: Stall,
}

/// The `stall` listener's thread, stopped when the fixture goes.
struct Stall {
    port: u16,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Stall {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stopped = stop.clone();
        std::thread::spawn(move || {
            let mut held = Vec::new();
            for stream in listener.incoming() {
                if stopped.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                let Ok(mut stream) = stream else { break };
                let _ = stream.write_all(b"SSH-2.0-OpenSSH_9.9\r\n");
                held.push(stream);
            }
        });
        Self { port, stop }
    }
}

impl Drop for Stall {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
    }
}

impl Bastion {
    pub fn start() -> Option<Self> {
        if !Path::new("/usr/sbin/sshd").exists() || !Path::new("/usr/bin/ssh").exists() {
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).display().to_string();
        for key in ["host_key", "other_host_key", "client_key"] {
            checked(Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-C", "", "-f", &path(key)]));
        }
        std::fs::copy(path("client_key.pub"), path("authorized_keys")).unwrap();
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        std::fs::write(
            path("sshd_config"),
            format!(
                "Port {port}\nListenAddress 127.0.0.1\nHostKey {}\nAuthorizedKeysFile {}\nPidFile {}\nStrictModes no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nUsePAM no\nAllowTcpForwarding yes\nPermitTTY no\n",
                path("host_key"),
                path("authorized_keys"),
                path("sshd.pid")
            ),
        )
        .unwrap();
        let host_key = |name: &str| std::fs::read_to_string(path(&format!("{name}.pub"))).unwrap();
        std::fs::write(path("known_hosts"), format!("[127.0.0.1]:{port} {}", host_key("host_key"))).unwrap();
        std::fs::write(path("changed_hosts"), format!("[127.0.0.1]:{port} {}", host_key("other_host_key"))).unwrap();
        std::fs::write(path("no_hosts"), "").unwrap();
        let user = std::env::var("USER").unwrap();
        let mut config = String::new();
        for (alias, known) in [("jump", "known_hosts"), ("unknown", "no_hosts"), ("changed", "changed_hosts")] {
            config.push_str(&format!(
                "Host {alias}\n  HostName 127.0.0.1\n  Port {port}\n  User {user}\n  IdentityFile {}\n  IdentitiesOnly yes\n  UserKnownHostsFile {}\n  GlobalKnownHostsFile /dev/null\n",
                path("client_key"),
                path(known)
            ));
        }
        let stall = Stall::start();
        config.push_str(&format!(
            "Host stall\n  HostName 127.0.0.1\n  Port {}\n  User {user}\n  IdentityFile {}\n  IdentitiesOnly yes\n  UserKnownHostsFile {}\n  GlobalKnownHostsFile /dev/null\n",
            stall.port,
            path("client_key"),
            path("known_hosts")
        ));
        std::fs::write(path("ssh_config"), config).unwrap();
        let sshd = Command::new("/usr/sbin/sshd").args(["-D", "-f", &path("sshd_config"), "-E", &path("sshd.log")]).spawn().unwrap();
        // The bastion owns the process from here, so dropping it stops sshd even if it never listens.
        let bastion = Self { dir, sshd, stall };
        for _ in 0..100 {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return Some(bastion);
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("sshd did not start: {}", std::fs::read_to_string(bastion.dir.path().join("sshd.log")).unwrap_or_default());
    }

    pub fn config(&self) -> String {
        self.dir.path().join("ssh_config").display().to_string()
    }

    /// The OpenSSH clients still running with this fixture's configuration: every hop of a chain names it.
    pub fn clients(&self) -> Vec<String> {
        let output = Command::new("/bin/ps").args(["-axww", "-o", "pid=,command="]).output().unwrap();
        let config = self.config();
        String::from_utf8_lossy(&output.stdout).lines().filter(|line| line.contains(&config) && line.contains("ssh ")).map(str::to_owned).collect()
    }

    /// Fail unless every client of this fixture is gone within `within`.
    pub fn assert_no_clients(&self, within: Duration, context: &str) {
        let deadline = Instant::now() + within;
        loop {
            let clients = self.clients();
            if clients.is_empty() {
                return;
            }
            assert!(Instant::now() < deadline, "{context}: OpenSSH clients left running: {clients:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Bastion {
    fn drop(&mut self) {
        let _ = self.sshd.kill();
        let _ = self.sshd.wait();
    }
}

/// The banner every native invocation writes first.
pub const BANNER: &str = "dataflect-database-driver native-protocol=32\n";

/// Go answered some request shapes the app never sends (extra or missing fields it ignored, older paging, a
/// writable SQL Server profile). The Rust driver refuses those as Go refuses a request it cannot read: the issue of
/// the operation's family, the general refusal, or for an export a failure without frames.
pub fn refusal(operation: &str) -> Outcome {
    let line = match operation {
        "native-export-csv" | "native-export-jsonl" => {
            return Outcome { stdout: BANNER.into(), code: Some(1), raw: BANNER.as_bytes().to_vec() };
        }
        "native-sqlserver-row-review" | "native-sqlserver-row-apply" => r#"{"native_sqlserver_edit_issue":{"code":"invalid_request"}}"#,
        "native-query-script" => r#"{"query_script_issue":{"code":"invalid_request"}}"#,
        "native-sql-write-review" | "native-sql-write-apply" => r#"{"native_sql_write_issue":{"code":"invalid_request"}}"#,
        "native-migration-review" | "native-migration-apply" => r#"{"native_migration_issue":{"code":"invalid_request"}}"#,
        "native-import-inspect" | "native-import-preview" | "native-import-apply" => r#"{"native_import_issue":{"code":"invalid_request"}}"#,
        "native-data-transfer" => r#"{"native_data_transfer_issue":{"code":"invalid_request"}}"#,
        "native-data-snapshot" | "native-data-scan" | "native-data-probe" => r#"{"native_data_issue":{"code":"invalid_request"}}"#,
        _ => r#"{"error":"Invalid database request."}"#,
    };
    let stdout = format!("{BANNER}{line}\n");
    Outcome { raw: stdout.as_bytes().to_vec(), stdout, code: Some(0) }
}

/// Whether Go's reply to a shape the Rust driver does not take was itself a refusal.
pub fn refused(want: &Outcome) -> bool {
    let reply = want.stdout.strip_prefix(BANNER).unwrap_or(&want.stdout);
    (want.code == Some(1) && reply.is_empty())
        || reply.contains(r#""error":"Invalid database request.""#)
        || reply.contains(r#"{"code":"invalid_request"}"#)
        || reply.contains(r#"{"code":"invalid_parameters"}"#)
}

/// While recording: the Rust driver deliberately answers the last reference request otherwise, with `have`.
fn rust_answers_otherwise(have: &Outcome) {
    REPLIES.with(|cell| {
        let mut cell = cell.borrow_mut();
        let Some(replies) = cell.as_mut().filter(|replies| replies.recording) else { return };
        let rust = replies.normalizer.clone().recorded(have);
        let numbered = replies.normalizer.seen.len();
        let last = replies.replies.last_mut().expect("a reference reply before");
        (last.rust, last.numbered, last.observed) = (Some(Box::new(rust)), Some(numbered), None);
        std::fs::write(&replies.file, serde_json::to_string_pretty(&replies.replies).unwrap() + "\n").unwrap();
    });
}

/// For a request the Rust driver used to hand to Go (`answer_here` false): when Go refused it too, nothing more to
/// check here (the caller compares both replies); otherwise the Rust driver must give its refusal. True when the
/// caller should still compare the replies.
pub fn compare_left_to_go(have: &Outcome, want: &Outcome, operation: &str, answer_here: bool, request: &str) -> bool {
    if answer_here || refused(want) {
        return true;
    }
    assert_eq!(*have, refusal(operation), "{request}: a shape the app never sends is refused");
    rust_answers_otherwise(have);
    false
}
