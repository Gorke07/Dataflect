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
    /// The test whose recording this test reads when it has none of its own: see [`replies_like`].
    static LIKE: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Held by every test that may compare with the reference: when the test ends, every recorded reply must have been
/// read. Declared first in the test, so its servers are gone before it checks.
#[must_use]
pub struct RepliesRead(());

pub fn replies() -> RepliesRead {
    RepliesRead(())
}

/// [`replies`] for a test that runs another test's cases on another server version, such as an older MariaDB line:
/// it must give the replies recorded for `test` (the Go build's), unless it has a recording of its own, which is
/// made only where that version answers otherwise (`DATAFLECT_GOLDEN=update`, read in the diff against `test`'s).
pub fn replies_like(test: &str) -> RepliesRead {
    LIKE.with(|cell| *cell.borrow_mut() = Some(test.to_owned()));
    RepliesRead(())
}

impl Drop for RepliesRead {
    fn drop(&mut self) {
        LIKE.with(|cell| cell.borrow_mut().take());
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
    let own = root.join(env!("CARGO_CRATE_NAME")).join(format!("{file}.json"));
    match LIKE.with(|cell| cell.borrow().clone()) {
        Some(like) if !recording() && !own.exists() => root.join(env!("CARGO_CRATE_NAME")).join(format!("{like}.json")),
        _ => own,
    }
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
/// configuration for it: `jump` trusts its host key, `unknown` has no host key on file and `changed` another key;
/// `stranger` trusts the host key but logs in with a key the server does not know; `bare` does too, with the host
/// key filed under the bare address rather than `[address]:port`; `aliased` looks its key up by a `HostKeyAlias` and
/// has none on file.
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
    /// The server as the Go replies were recorded against: with OpenSSH's own source penalties.
    pub fn start() -> Option<Self> {
        Self::start_with(true)
    }

    /// The server without source penalties, for a test that refuses many host keys on purpose and then must still
    /// connect (where the option exists: OpenSSH 9.8 and later).
    pub fn start_without_penalties() -> Option<Self> {
        Self::start_with(false)
    }

    fn start_with(penalties: bool) -> Option<Self> {
        if !Path::new("/usr/sbin/sshd").exists() || !Path::new("/usr/bin/ssh").exists() {
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).display().to_string();
        for key in ["host_key", "other_host_key", "client_key", "stranger_key"] {
            checked(Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-C", "", "-f", &path(key)]));
        }
        std::fs::copy(path("client_key.pub"), path("authorized_keys")).unwrap();
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let sshd_config = format!(
            "Port {port}\nListenAddress 127.0.0.1\nHostKey {}\nAuthorizedKeysFile {}\nPidFile {}\nStrictModes no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nUsePAM no\nAllowTcpForwarding yes\nPermitTTY no\n",
            path("host_key"),
            path("authorized_keys"),
            path("sshd.pid")
        );
        // OpenSSH 9.8 and later refuse a source address for a while after failed or unauthenticated connections. The
        // recorded Go replies include that refusal (failures late in a test answer as the bastion's), so it stays on
        // unless asked; older servers do not know the option.
        std::fs::write(path("sshd_config"), &sshd_config).unwrap();
        if !penalties {
            std::fs::write(path("sshd_config"), format!("{sshd_config}PerSourcePenalties no\n")).unwrap();
            let known =
                Command::new("/usr/sbin/sshd").args(["-t", "-f", &path("sshd_config")]).stderr(Stdio::null()).status().is_ok_and(|status| status.success());
            if !known {
                std::fs::write(path("sshd_config"), &sshd_config).unwrap();
            }
        }
        let host_key = |name: &str| std::fs::read_to_string(path(&format!("{name}.pub"))).unwrap();
        std::fs::write(path("known_hosts"), format!("[127.0.0.1]:{port} {}", host_key("host_key"))).unwrap();
        std::fs::write(path("changed_hosts"), format!("[127.0.0.1]:{port} {}", host_key("other_host_key"))).unwrap();
        std::fs::write(path("no_hosts"), "").unwrap();
        std::fs::write(path("bare_hosts"), format!("127.0.0.1 {}", host_key("host_key"))).unwrap();
        let user = std::env::var("USER").unwrap();
        let mut config = String::new();
        for (alias, known) in [("jump", "known_hosts"), ("unknown", "no_hosts"), ("changed", "changed_hosts")] {
            config.push_str(&format!(
                "Host {alias}\n  HostName 127.0.0.1\n  Port {port}\n  User {user}\n  IdentityFile {}\n  IdentitiesOnly yes\n  UserKnownHostsFile {}\n  GlobalKnownHostsFile /dev/null\n",
                path("client_key"),
                path(known)
            ));
        }
        for (alias, key, known) in [("stranger", "stranger_key", "known_hosts"), ("bare", "stranger_key", "bare_hosts")] {
            config.push_str(&format!(
                "Host {alias}\n  HostName 127.0.0.1\n  Port {port}\n  User {user}\n  IdentityFile {}\n  IdentitiesOnly yes\n  UserKnownHostsFile {}\n  GlobalKnownHostsFile /dev/null\n",
                path(key),
                path(known)
            ));
        }
        config.push_str(&format!(
            "Host aliased\n  HostName 127.0.0.1\n  Port {port}\n  User {user}\n  IdentityFile {}\n  IdentitiesOnly yes\n  HostKeyAlias fixture-alias\n  UserKnownHostsFile {}\n  GlobalKnownHostsFile /dev/null\n",
            path("client_key"),
            path("no_hosts")
        ));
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

    /// A file of the fixture, such as `known_hosts` or `host_key.pub`.
    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// The server's port.
    pub fn port(&self) -> u16 {
        let config = std::fs::read_to_string(self.path("sshd_config")).unwrap();
        config.lines().find_map(|line| line.strip_prefix("Port ")).unwrap().parse().unwrap()
    }

    /// The type and base64 of a public key of the fixture (`host_key`, `other_host_key`).
    pub fn public_key(&self, name: &str) -> (String, String) {
        let text = std::fs::read_to_string(self.path(&format!("{name}.pub"))).unwrap();
        let mut fields = text.split_whitespace();
        (fields.next().unwrap().to_owned(), fields.next().unwrap().to_owned())
    }

    /// The SHA256 fingerprint `ssh-keygen -lf` prints for a public key of the fixture.
    pub fn fingerprint(&self, name: &str) -> String {
        let output = Command::new("ssh-keygen").args(["-l", "-E", "sha256", "-f"]).arg(self.path(&format!("{name}.pub"))).output().unwrap();
        String::from_utf8(output.stdout).unwrap().split_whitespace().nth(1).unwrap().to_owned()
    }

    /// How many logins the server accepted so far.
    pub fn accepted(&self) -> usize {
        std::fs::read_to_string(self.path("sshd.log")).unwrap_or_default().matches("Accepted publickey").count()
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

/// The image of [`PasswordServer`]: Alpine with OpenSSH (built with PAM), `socat`, the Google Authenticator PAM
/// module and a fixed-code PAM module (`tests/sshd/pam_dataflect_code.c`). Never pulled or built by a test; build it
/// once with `docker build -t dataflect-test-sshd:2 crates/driver/tests/sshd` (`DATAFLECT_TEST_SSHD_IMAGE` names
/// another). Version 2 adds the fixed-code module; version 1 lacks it, so the tag changed with it.
pub const SSHD_IMAGE: &str = "dataflect-test-sshd:2";

/// The users of [`PasswordServer`] and their passwords: one per server, so a chain proves each hop got its own.
pub const SSH_PASSWORD_USER: (&str, &str) = ("dfpass", "Pass-Hop-1");
pub const SSH_KBD_USER: (&str, &str) = ("dfkbd", "Kbd-Hop-2");
pub const SSH_OTP_USER: (&str, &str) = ("dfotp", "Otp-Hop-3");
pub const SSH_CODE_USER: (&str, &str) = ("dfcode", "Code-Hop-4");
/// The one code the `code` server accepts, and its question as the client hands it to askpass after its own
/// `(user@host) ` prefix.
pub const SSH_CODE: &str = "246810";
pub const SSH_CODE_QUESTION: &str = "One-time code:";

/// OpenSSH servers that accept passwords, in a disposable Linux container (an unprivileged macOS `sshd` asks for a
/// password but can never accept one). Three servers share the container's users:
/// - `pw`: the password method only (`UsePAM no`), for [`SSH_PASSWORD_USER`];
/// - `kbd`: keyboard-interactive only, through PAM's `pam_unix`, whose question is `Password:`, for [`SSH_KBD_USER`];
/// - `otp`: keyboard-interactive with a password and then a one-time code (`Verification code:`), for [`SSH_OTP_USER`];
/// - `code`: keyboard-interactive with only a fixed one-time code ([`SSH_CODE`], asked as `One-time code: `), for
///   [`SSH_CODE_USER`].
///
/// Each port in `forward` is forwarded from the container's loopback to the host's, so a hop inside the container
/// reaches the host's database and the local [`Bastion`] at the same `127.0.0.1` address (and the database's
/// certificate still matches). The client configuration is the local fixture's with these four aliases added.
pub struct PasswordServer {
    name: String,
    dir: tempfile::TempDir,
}

impl PasswordServer {
    pub fn start(local: &Bastion, forward: &[u16]) -> Option<Self> {
        let docker = std::env::var_os("DATAFLECT_TEST_DOCKER").map_or_else(|| PathBuf::from("docker"), PathBuf::from);
        let skip = |reason: &str| {
            assert!(std::env::var_os("DATAFLECT_REQUIRE_TOOLS").is_none(), "{reason}");
            eprintln!("SKIPPED: {reason}");
            None
        };
        let image = std::env::var("DATAFLECT_TEST_SSHD_IMAGE").unwrap_or_else(|_| SSHD_IMAGE.to_owned());
        let ok = |args: &[&str]| Command::new(&docker).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|status| status.success());
        if !ok(&["info", "--format", "{{.ServerVersion}}"]) {
            return skip("docker is not running (set DATAFLECT_TEST_DOCKER)");
        }
        if !ok(&["image", "inspect", &image]) {
            return skip(&format!("the image {image} is missing (see SSHD_IMAGE in tests/common/mod.rs)"));
        }
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).display().to_string();
        checked(Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-C", "", "-f", &path("host_key")]));
        // The container's own loopback reaches each forwarded host port, then sshd starts its three servers.
        let mut script = String::from("#!/bin/sh\nset -e\n");
        for (user, password) in [SSH_PASSWORD_USER, SSH_KBD_USER, SSH_OTP_USER, SSH_CODE_USER] {
            script.push_str(&format!("adduser -D -s /bin/sh {user}\necho '{user}:{password}' | chpasswd\n"));
        }
        script.push_str(&format!(
            "install -m 600 /fixture/host_key /etc/ssh/fixture_host_key\n\
             su dfotp -c 'google-authenticator -t -d -f -r 3 -R 30 -w 3 -q -s /home/dfotp/.google_authenticator'\n\
             printf 'auth required pam_unix.so\\naccount required pam_unix.so\\nsession required pam_permit.so\\n' > /etc/pam.d/sshd\n\
             printf 'auth required pam_unix.so\\nauth required pam_google_authenticator.so\\naccount required pam_unix.so\\nsession required pam_permit.so\\n' > /etc/pam.d/sshd-otp\n\
             printf 'auth required pam_dataflect_code.so code={SSH_CODE}\\naccount required pam_permit.so\\nsession required pam_permit.so\\n' > /etc/pam.d/sshd-code\n",
        ));
        let common = "HostKey /etc/ssh/fixture_host_key\nPubkeyAuthentication yes\nAllowTcpForwarding yes\nPermitTTY no\nPerSourcePenalties no\nMaxAuthTries 10\nLogLevel VERBOSE\n";
        for (name, port, settings, user) in [
            ("pw", 2222, "UsePAM no\nPasswordAuthentication yes\nKbdInteractiveAuthentication no\n", SSH_PASSWORD_USER.0),
            ("kbd", 2223, "UsePAM yes\nPasswordAuthentication no\nKbdInteractiveAuthentication yes\n", SSH_KBD_USER.0),
            ("otp", 2224, "UsePAM yes\nPAMServiceName sshd-otp\nPasswordAuthentication no\nKbdInteractiveAuthentication yes\n", SSH_OTP_USER.0),
            ("code", 2225, "UsePAM yes\nPAMServiceName sshd-code\nPasswordAuthentication no\nKbdInteractiveAuthentication yes\n", SSH_CODE_USER.0),
        ] {
            let config = format!("Port {port}\nPidFile /run/{name}.pid\nAllowUsers {user}\n{settings}{common}");
            script.push_str(&format!("printf '%s' '{config}' > /etc/ssh/{name}_config\n/usr/sbin/sshd.pam -f /etc/ssh/{name}_config -E /fixture/{name}.log\n"));
        }
        for port in forward {
            script.push_str(&format!("socat TCP-LISTEN:{port},bind=127.0.0.1,fork,reuseaddr TCP:host.docker.internal:{port} &\n"));
        }
        script.push_str("touch /fixture/ready\nexec sleep 3600\n");
        std::fs::write(path("start.sh"), script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path("start.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
            // The container writes its logs and the ready marker here as root.
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
        }
        let ports: Vec<u16> = (0..4).map(|_| TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()).collect();
        let name = format!("dataflect-sshd-test-{}-{}", std::process::id(), ports[0]);
        let mount = format!("{}:/fixture", dir.path().display());
        let publish: Vec<String> = ports.iter().zip([2222, 2223, 2224, 2225]).map(|(host, inner)| format!("127.0.0.1:{host}:{inner}")).collect();
        let mut args = vec!["run", "-d", "--rm", "--name", &name, "-v", &mount];
        for publish in &publish {
            args.extend(["-p", publish]);
        }
        args.extend([image.as_str(), "/fixture/start.sh"]);
        assert!(ok(&args), "the sshd container did not start");
        let server = Self { name, dir };
        let deadline = Instant::now() + Duration::from_secs(20);
        while !server.dir.path().join("ready").exists() || ports.iter().any(|port| std::net::TcpStream::connect(("127.0.0.1", *port)).is_err()) {
            assert!(Instant::now() < deadline, "the sshd container did not get ready");
            std::thread::sleep(Duration::from_millis(100));
        }
        // Give each server a moment past its listening socket: Docker's port proxy accepts before sshd does.
        std::thread::sleep(Duration::from_millis(500));
        let key = std::fs::read_to_string(server.dir.path().join("host_key.pub")).unwrap();
        let known: String = ports.iter().map(|port| format!("[127.0.0.1]:{port} {key}")).collect();
        std::fs::write(server.path("known_hosts"), known).unwrap();
        let mut config = std::fs::read_to_string(local.config()).unwrap();
        for ((alias, user), port) in
            [("pw", SSH_PASSWORD_USER.0), ("kbd", SSH_KBD_USER.0), ("otp", SSH_OTP_USER.0), ("code", SSH_CODE_USER.0)].into_iter().zip(&ports)
        {
            // A key the servers do not know: public keys are tried first and refused, then the password methods.
            config.push_str(&format!(
                "Host {alias}\n  HostName 127.0.0.1\n  Port {port}\n  User {user}\n  IdentityFile {}\n  IdentitiesOnly yes\n  UserKnownHostsFile {}\n  GlobalKnownHostsFile /dev/null\n",
                local.path("stranger_key").display(),
                server.path("known_hosts").display()
            ));
        }
        std::fs::write(server.path("ssh_config"), config).unwrap();
        Some(server)
    }

    /// The client configuration: the local fixture's aliases and `pw`, `kbd`, `otp` and `code`.
    pub fn config(&self) -> String {
        self.path("ssh_config").display().to_string()
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// How many password checks server `name` (`pw`, `kbd`, `otp` or `code`) failed so far: the password method logs
    /// `Failed password`, PAM `PAM: Authentication failure`.
    pub fn failures(&self, name: &str) -> usize {
        let log = std::fs::read_to_string(self.path(&format!("{name}.log"))).unwrap_or_default();
        log.matches("Failed password for").count() + log.matches("PAM: Authentication failure").count()
    }

    /// How many logins server `name` accepted so far.
    pub fn accepted(&self, name: &str) -> usize {
        std::fs::read_to_string(self.path(&format!("{name}.log"))).unwrap_or_default().matches("Accepted ").count()
    }

    /// The OpenSSH clients still running with this configuration, and any askpass helper.
    pub fn clients(&self) -> Vec<String> {
        let output = Command::new("/bin/ps").args(["-axww", "-o", "pid=,command="]).output().unwrap();
        let config = self.config();
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| line.contains(&config) && line.contains("ssh ") || line.contains("dataflect-database-driver") && line.contains("password"))
            .map(str::to_owned)
            .collect()
    }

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

impl Drop for PasswordServer {
    fn drop(&mut self) {
        let docker = std::env::var_os("DATAFLECT_TEST_DOCKER").map_or_else(|| PathBuf::from("docker"), PathBuf::from);
        let _ = Command::new(docker).args(["rm", "-f", &self.name]).stdout(Stdio::null()).stderr(Stdio::null()).status();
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

/// The SHA-256 of a file's bytes, or `None` when there is no such file.
fn file_digest(path: &Path) -> Option<String> {
    use sha2::Digest;
    std::fs::read(path).ok().map(|bytes| sha2::Sha256::digest(&bytes).iter().map(|byte| format!("{byte:02x}")).collect())
}

/// In-app host key approval through one database engine, with the fixture's server as every hop. `run(operation,
/// route, fields, env)` runs the Rust driver; `verified` is what a working `verify-profile` reply holds; `probes` are
/// other operations (with their fields) whose replies to an unknown key are checked too.
///
/// With the app's trust file named, an unknown key on the bastion or on any jump host is `host_key_unknown` with the
/// hop, alias, name, key type, the fingerprint `ssh-keygen -lf` prints and the presented key, and nothing logs in;
/// once that key is written to the app's file, the same routes connect. A changed key is `host_key_changed` naming
/// the stored key and its file, wherever the stored key is, and never unknown. Failures after the host key stay
/// `connection_failed`. The user's files are never written, and no OpenSSH client outlives its run.
pub fn check_host_key_approval(
    bastion: &Bastion,
    run: &dyn Fn(&str, serde_json::Value, serde_json::Value, &[(&str, &str)]) -> Outcome,
    verified: &str,
    probes: &[(&str, serde_json::Value)],
) {
    let reply = |operation: &str, route: serde_json::Value, env: &[(&str, &str)]| {
        let outcome = run(operation, route.clone(), serde_json::json!({}), env);
        assert_eq!(outcome.code, Some(0), "{operation} {route}: {}", outcome.stdout);
        outcome.stdout
    };
    let quick = Duration::from_secs(1);
    let config = bastion.config();
    let trust_dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(trust_dir.path(), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    // A space and a `%` in the app's path, as macOS's "Application Support" has the former.
    let trust_parent = trust_dir.path().join("Application Support %d");
    std::fs::create_dir(&trust_parent).unwrap();
    let trust = trust_parent.join("ssh_known_hosts");
    let trust_text = trust.to_str().unwrap().to_owned();
    let env = [("DATAFLECT_SSH_CONFIG", config.as_str()), ("DATAFLECT_SSH_KNOWN_HOSTS", trust_text.as_str())];
    let home_known_hosts = std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".ssh").join("known_hosts"));
    let user_files: Vec<PathBuf> = ["known_hosts", "no_hosts", "changed_hosts", "bare_hosts", "ssh_config"]
        .iter()
        .map(|name| bastion.path(name))
        .chain(home_known_hosts.clone())
        .collect();
    let digests = || user_files.iter().map(|path| file_digest(path)).collect::<Vec<_>>();
    let leftovers = || {
        std::fs::read_dir("/tmp")
            .map(|entries| entries.filter_map(Result::ok).filter(|entry| entry.file_name().to_string_lossy().starts_with("dataflect-ssh-")).count())
            .unwrap_or(0)
    };
    let leftovers_before = leftovers();
    let before = digests();
    let port = bastion.port();
    let name = format!("[127.0.0.1]:{port}");
    let (key_type, key) = bastion.public_key("host_key");
    let fingerprint = bastion.fingerprint("host_key");
    let unknown_as = |hop: usize, alias: &str, name: &str| {
        format!(
            "{BANNER}{{\"ssh_issue\":{{\"code\":\"host_key_unknown\",\"host_key\":{{\"hop\":{hop},\"alias\":\"{alias}\",\"known_hosts_name\":\"{name}\",\
             \"host\":\"127.0.0.1\",\"port\":{port},\"key_type\":\"{key_type}\",\"fingerprint\":\"{fingerprint}\",\"key\":\"{key}\"}}}},\
             \"error\":\"An SSH host key is not trusted yet.\"}}\n"
        )
    };
    let unknown = |hop: usize, alias: &str| unknown_as(hop, alias, &name);
    let changed = |hop: usize, alias: &str, stored: &Path| {
        let (other_type, _) = bastion.public_key("other_host_key");
        format!(
            "{BANNER}{{\"ssh_issue\":{{\"code\":\"host_key_changed\",\"host_key\":{{\"hop\":{hop},\"alias\":\"{alias}\",\"known_hosts_name\":\"{name}\",\
             \"host\":\"127.0.0.1\",\"port\":{port},\"key_type\":\"{key_type}\",\"fingerprint\":\"{fingerprint}\",\
             \"known\":[{{\"key_type\":\"{other_type}\",\"fingerprint\":\"{}\",\"file\":\"{}\"}}]}}}},\
             \"error\":\"An SSH host key differs from the one on file.\"}}\n",
            bastion.fingerprint("other_host_key"),
            stored.display()
        )
    };
    let generic = r#""ssh_issue":{"code":"connection_failed"}"#;
    let route = |alias: &str, jumps: &[&str]| {
        let mut route = serde_json::json!({"ssh_bastion": alias});
        if !jumps.is_empty() {
            route["ssh_jumps"] = jumps.into();
        }
        route
    };
    let check = |alias: &str, jumps: &[&str], want: &str| {
        let route = route(alias, jumps);
        let accepted = bastion.accepted();
        let have = reply("verify-profile", route.clone(), &env);
        assert_eq!(have, want, "{route}");
        if jumps.is_empty() {
            assert_eq!(bastion.accepted(), accepted, "{route}: nothing logs in past a refused host key");
        }
        bastion.assert_no_clients(quick, &route.to_string());
    };

    // Unknown on the bastion, on the first of one or two jump hosts, on the bastion behind jump hosts.
    check("unknown", &[], &unknown(0, "unknown"));
    check("jump", &["unknown"], &unknown(0, "unknown"));
    check("jump", &["unknown", "jump"], &unknown(0, "unknown"));
    check("unknown", &["jump", "jump"], &unknown(2, "unknown"));
    check("jump", &["jump", "unknown"], &unknown(1, "unknown"));
    // Changed, on the bastion and on the first jump host: never unknown, even with no key in the app's file.
    let stored = bastion.path("changed_hosts");
    check("changed", &[], &changed(0, "changed", &stored));
    check("jump", &["changed", "unknown"], &changed(0, "changed", &stored));
    check("changed", &["jump"], &changed(1, "changed", &stored));
    // A HostKeyAlias: the key is looked up, reported and stored under the alias alone.
    check("aliased", &[], &unknown_as(0, "aliased", "fixture-alias"));
    // Other operations: the issue and its host key only ever in the top-level `ssh_issue`, never in another reply's
    // own issue.
    let top_level = format!("{BANNER}{{\"ssh_issue\":{{\"code\":\"host_key_unknown\",\"host_key\":{{\"hop\":0,");
    for (operation, fields) in probes {
        let outcome = run(operation, route("unknown", &[]), fields.clone(), &env);
        assert!(!outcome.stdout.contains("host_key") || outcome.stdout.starts_with(&top_level), "{operation}: {}", outcome.stdout);
        bastion.assert_no_clients(quick, operation);
    }
    // Failures past the host key: a login the server refuses (also where the key passed only under the bare
    // address, as OpenSSH accepts off port 22), a forwarding it refuses, a hop that never answers.
    for (route, operation) in [
        (route("stranger", &[]), "verify-profile"),
        (route("jump", &["stranger"]), "verify-profile"),
        (route("bare", &[]), "verify-profile"),
        (route("jump", &["bare", "jump"]), "verify-profile"),
    ] {
        let have = reply(operation, route.clone(), &env);
        assert!(have.contains(generic), "{route}: {have}");
        bastion.assert_no_clients(quick, &route.to_string());
    }
    let refused = run("query", serde_json::json!({"ssh_bastion": "jump", "port": 1}), serde_json::json!({"sql": "SELECT 1"}), &env).stdout;
    assert!(refused.contains(generic), "{refused}");
    let stalled = reply("verify-profile", route("jump", &["stall"]), &env);
    assert!(!stalled.contains("host_key"), "{stalled}");
    bastion.assert_no_clients(quick, "stall");
    // A trust file others may read or that is a link is refused before any connection.
    std::fs::write(&trust, "").unwrap();
    #[cfg(unix)]
    {
        std::fs::set_permissions(&trust, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
        let loose = reply("verify-profile", route("unknown", &[]), &env);
        assert!(loose.contains(r#""ssh_issue":{"code":"client_unavailable"}"#), "{loose}");
        std::fs::remove_file(&trust).unwrap();
        std::os::unix::fs::symlink(bastion.path("known_hosts"), &trust).unwrap();
        let linked = reply("verify-profile", route("unknown", &[]), &env);
        assert!(linked.contains(r#""ssh_issue":{"code":"client_unavailable"}"#), "{linked}");
        std::fs::remove_file(&trust).unwrap();
    }
    let relative = reply("verify-profile", route("unknown", &[]), &[("DATAFLECT_SSH_CONFIG", config.as_str()), ("DATAFLECT_SSH_KNOWN_HOSTS", "relative")]);
    assert!(relative.contains(r#""ssh_issue":{"code":"client_unavailable"}"#), "{relative}");
    // Without the app's trust file the reply is stage 1's, word for word.
    let plain = reply("verify-profile", route("unknown", &[]), &[("DATAFLECT_SSH_CONFIG", config.as_str())]);
    assert!(plain.ends_with(&format!("{{{generic},\"error\":\"The SSH bastion could not connect to the database endpoint.\"}}\n")), "{plain}");

    // Another key for the host in the app's own file: changed, naming that file.
    let write_trust = |line: &str| {
        let mut file = std::fs::OpenOptions::new();
        file.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut file, 0o600);
        file.open(&trust).unwrap().write_all(line.as_bytes()).unwrap();
    };
    let (other_type, other_key) = bastion.public_key("other_host_key");
    write_trust(&format!("{name} {other_type} {other_key}\n"));
    check("unknown", &[], &changed(0, "unknown", &trust));
    // The reported key, written as the app writes it once approved: every route through that host connects.
    write_trust(&format!("{name} {key_type} {key}\nfixture-alias {key_type} {key}\n"));
    for (alias, jumps) in [
        ("unknown", &[][..]),
        ("jump", &["unknown"][..]),
        ("jump", &["unknown", "jump"][..]),
        ("unknown", &["jump", "unknown"][..]),
        ("aliased", &[][..]),
        ("jump", &["aliased"][..]),
    ] {
        let route = route(alias, jumps);
        let have = reply("verify-profile", route.clone(), &env);
        assert!(have.contains(verified), "{route}: {have}");
        bastion.assert_no_clients(quick, &route.to_string());
    }
    // The user's own files are honoured alongside the app's.
    let have = reply("verify-profile", route("jump", &["jump"]), &env);
    assert!(have.contains(verified), "{have}");
    assert_eq!(digests(), before, "the user's files and configuration are never written");
    assert!(leftovers() <= leftovers_before, "every forwarding removes its record directory");
    bastion.assert_no_clients(quick, "the end");
}

/// The report mode run by hand: whatever it gets, it prints nothing and exits 0, and it records only into a private
/// directory named by its variable.
pub fn check_report_mode() {
    let key = "AAAAC3NzaC1lZDI1NTE5AAAAIO4OcnAqun4qx3msCUJ1pjByGeslO4ijo9ZnDon13rEm";
    let fingerprint = "SHA256:OGOam+TDw2mki3BeKFQa1sHrBxCUAbtHOLXfdS6TMts";
    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(dir.path(), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let long = "A".repeat(1 << 16);
    for args in [
        vec!["--ssh-known-hosts-report"],
        vec!["--ssh-known-hosts-report", "0", "ORDER", "[h]:1", "NONE", "NONE", "NONE"],
        vec!["--ssh-known-hosts-report", "0", "HOSTNAME", "[h]:1", "ssh-ed25519", key, "SHA256:x"],
        vec!["--ssh-known-hosts-report", "9", "HOSTNAME", "[h]:1", "ssh-ed25519", key, fingerprint],
        vec!["--ssh-known-hosts-report", "0", "HOSTNAME", "h;rm", "ssh-ed25519", key, fingerprint],
        vec!["--ssh-known-hosts-report", "0", "HOSTNAME", "[h]:1", "ssh-ed25519", &long, fingerprint],
        vec!["--ssh-known-hosts-report", "0", "HOSTNAME", "[h]:1", "ssh-ed25519", key, fingerprint],
    ] {
        let output = Command::new(rust_driver()).args(&args).env_clear().env("DATAFLECT_SSH_HOST_KEY_DIR", dir.path()).stdin(Stdio::null()).output().unwrap();
        assert_eq!((output.status.code(), output.stdout.as_slice()), (Some(0), &b""[..]), "{:?}", &args[..args.len().min(3)]);
    }
    let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|entry| entry.unwrap().file_name()).collect();
    assert_eq!(names, ["hop-0"], "only the valid lookup is recorded");
    let output = Command::new(rust_driver())
        .args(["--ssh-known-hosts-report", "1", "HOSTNAME", "[h]:1", "ssh-ed25519", key, fingerprint])
        .env_clear()
        .env("DATAFLECT_SSH_HOST_KEY_DIR", "/tmp")
        .output()
        .unwrap();
    assert_eq!((output.status.code(), output.stdout.as_slice()), (Some(0), &b""[..]));
    assert!(!Path::new("/tmp/hop-1").exists(), "a directory others can write to gets nothing");
}
