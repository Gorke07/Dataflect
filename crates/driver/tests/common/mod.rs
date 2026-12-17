//! Shared by the driver's integration tests: the two drivers and a way to run one as the app does.
//!
//! The Go build is the reference while the port is in progress. `scripts/build-driver.sh` puts it in
//! `target/<profile>/dataflect-database-driver-go`; `DATAFLECT_GO_DRIVER` overrides the path. Without it, tests skip
//! with a visible line, unless `DATAFLECT_REQUIRE_GO_DRIVER=1`.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub fn rust_driver() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_dataflect-database-driver"))
}

pub fn go_driver() -> Option<PathBuf> {
    let path = std::env::var_os("DATAFLECT_GO_DRIVER")
        .map(PathBuf::from)
        .unwrap_or_else(|| rust_driver().with_file_name(format!("dataflect-database-driver-go{}", std::env::consts::EXE_SUFFIX)));
    if path.is_file() {
        return Some(path);
    }
    assert!(std::env::var_os("DATAFLECT_REQUIRE_GO_DRIVER").is_none(), "the Go driver is missing at {}", path.display());
    eprintln!("SKIPPED: build the Go reference driver with scripts/build-driver.sh ({} is missing)", path.display());
    None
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
/// (or its exit), because the app reads the protocol banner before it sends the request. `answer_here` stops the
/// Rust driver from handing the request to the Go build, so a reply proves the Rust code answered it.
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
    let mut command = Command::new(driver);
    command.args(args).env_clear().stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    if answer_here {
        command.env("DATAFLECT_DRIVER_NO_DELEGATION", "1");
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

/// The Go reply, after checking that the Rust driver gives the same one. `answer_here` also requires that the Rust
/// code produced it without the Go build.
pub fn same(args: &[&str], stdin: &[u8], answer_here: bool) -> Option<Outcome> {
    let go = go_driver()?;
    let want = run(&go, args, stdin, false);
    let have = run(&rust_driver(), args, stdin, answer_here);
    assert_eq!(have, want, "args {args:?}, request {}: the Rust driver differs from the Go reference", String::from_utf8_lossy(stdin));
    Some(want)
}
