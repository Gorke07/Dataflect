//! Verify the native protocol on each companion before giving it request data.

use std::io::{self, Read};
use std::path::Path;
use std::process::{Child, ChildStdout};
use std::time::{Duration, Instant};

use database::QueryCancellation;

use super::{ProbeError, driver_path, recovery_cancel, spawn_driver};

pub(super) const NATIVE_PROTOCOL_ARG: &str = "--native-protocol=32";
const HELLO: &[u8] = b"dataflect-database-driver native-protocol=32\n";
const RECOVERY_CANCEL_HELLO: &[u8] = b"dataflect-database-recovery cancellation=event\n";
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Probe the installed companion without sending it credentials or a request.
pub(in super::super) fn check_compatibility() -> Result<(), ProbeError> {
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let mut child = start_driver(&driver_path()?, "verify-profile", &QueryCancellation::default(), deadline)?;
    terminate_before_request(&mut child);
    Ok(())
}

/// Spawn and verify one child. Its stdin remains untouched and it retains the
/// same stdout pipe, positioned immediately after the protocol line.
pub(super) fn start_driver(path: &Path, operation: &str, cancellation: &QueryCancellation, deadline: Instant) -> Result<Child, ProbeError> {
    start_driver_with_event(path, operation, cancellation, deadline, None)
}

pub(super) fn start_driver_with_event(
    path: &Path,
    operation: &str,
    cancellation: &QueryCancellation,
    deadline: Instant,
    event: Option<&recovery_cancel::Event>,
) -> Result<Child, ProbeError> {
    start_driver_with_options(path, operation, cancellation, deadline, event, false)
}

pub(super) fn start_script_driver(path: &Path, operation: &str, cancellation: &QueryCancellation, deadline: Instant) -> Result<Child, ProbeError> {
    start_driver_with_options(path, operation, cancellation, deadline, None, true)
}

fn start_driver_with_options(
    path: &Path,
    operation: &str,
    cancellation: &QueryCancellation,
    deadline: Instant,
    event: Option<&recovery_cancel::Event>,
    script_progress: bool,
) -> Result<Child, ProbeError> {
    if cancellation.is_cancelled() {
        return Err(ProbeError::Cancelled);
    }
    let deadline = deadline.min(Instant::now() + HANDSHAKE_TIMEOUT);
    let mut child = spawn_driver(path, operation, event, script_progress)?;
    let require_recovery_ack = event.and_then(recovery_cancel::Event::environment).is_some();
    let result =
        child.stdout.as_mut().ok_or(ProbeError::IncompatibleDriver).and_then(|stdout| read_handshake(stdout, cancellation, deadline, require_recovery_ack));
    if let Err(error) = result {
        terminate_before_request(&mut child);
        return Err(error);
    }
    Ok(child)
}

fn read_handshake(stdout: &mut ChildStdout, cancellation: &QueryCancellation, deadline: Instant, recovery_ack: bool) -> Result<(), ProbeError> {
    read_hello(stdout, cancellation, deadline, HELLO)?;
    if recovery_ack {
        read_hello(stdout, cancellation, deadline, RECOVERY_CANCEL_HELLO)?;
    }
    Ok(())
}

fn read_hello(stdout: &mut ChildStdout, cancellation: &QueryCancellation, deadline: Instant, expected: &[u8]) -> Result<(), ProbeError> {
    let mut bytes = [0; 64];
    let mut received = 0;
    while received < expected.len() {
        if cancellation.is_cancelled() {
            return Err(ProbeError::Cancelled);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(ProbeError::IncompatibleDriver);
        }
        if !pipe_ready(stdout).map_err(|_| ProbeError::IncompatibleDriver)? {
            std::thread::sleep(remaining.min(POLL_INTERVAL));
            continue;
        }
        let limit = (expected.len() - received).min(bytes.len());
        match stdout.read(&mut bytes[..limit]) {
            Ok(0) => return Err(ProbeError::IncompatibleDriver),
            Ok(count) => {
                let end = received + count;
                if bytes[..count] != expected[received..end] {
                    return Err(ProbeError::IncompatibleDriver);
                }
                received = end;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Err(ProbeError::IncompatibleDriver),
        }
    }
    if cancellation.is_cancelled() { Err(ProbeError::Cancelled) } else { Ok(()) }
}

#[cfg(unix)]
pub(super) fn pipe_ready(stdout: &ChildStdout) -> io::Result<bool> {
    use std::os::fd::AsRawFd;

    let mut descriptor = libc::pollfd { fd: stdout.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    // SAFETY: descriptor names the live child pipe and remains writable for
    // this zero-deadline poll. No other thread consumes this pipe yet.
    match unsafe { libc::poll(&mut descriptor, 1, 0) } {
        n if n > 0 => Ok(true), // Includes hangup so the read can report EOF.
        0 => Ok(false),
        _ => {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted { Ok(false) } else { Err(error) }
        }
    }
}

#[cfg(windows)]
pub(super) fn pipe_ready(stdout: &ChildStdout) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::{ERROR_BROKEN_PIPE, ERROR_PIPE_NOT_CONNECTED, HANDLE};
    use windows::Win32::System::Pipes::PeekNamedPipe;

    let mut available = 0;
    // SAFETY: stdout owns the pipe handle, and available is a valid output
    // pointer. No other thread reads or blocks on the handle during negotiation.
    match unsafe { PeekNamedPipe(HANDLE(stdout.as_raw_handle()), None, 0, None, Some(&mut available), None) } {
        Ok(()) => Ok(available != 0),
        Err(error) if [ERROR_BROKEN_PIPE.to_hresult(), ERROR_PIPE_NOT_CONNECTED.to_hresult()].contains(&error.code()) => Ok(true),
        Err(error) => Err(io::Error::other(error)),
    }
}

#[cfg(not(any(unix, windows)))]
pub(super) fn pipe_ready(_stdout: &ChildStdout) -> io::Result<bool> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "Cannot verify the companion pipe."))
}

pub(super) fn terminate_before_request(child: &mut Child) {
    drop(child.stdin.take());
    #[cfg(unix)]
    if let Ok(pid) = libc::pid_t::try_from(child.id())
        && pid > 1
    {
        // SAFETY: spawn_driver created the child's group. This path never
        // reaped the leader, so its PID is still reserved even if it exited.
        // Signal the whole group before waiting for the leader.
        let _ = unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    use super::super::{DriverRunError, PROBE_RESPONSE_BYTES, Request, parse_response, run_with_driver_tracked};

    fn shell(body: &str) -> (tempfile::TempDir, std::path::PathBuf) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("driver");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
        (directory, path)
    }

    #[test]
    fn native_driver_checks_same_operation_child_before_sending_credentials() {
        let (directory, path) = shell(
            r#"
[ "$#" = 2 ] && [ "$1" = --native-protocol=32 ] && [ "$2" = verify-profile ] || exit 7
printf 'dataflect-database-driver '
printf 'native-protocol=32\n'
/bin/cat > "${0%/*}/request"
printf '%s\n' '{"profile_verified":true}'
"#,
        );
        let endpoint = super::super::tests::endpoint();
        let output = run_with_driver_tracked(
            &path,
            Request::new("verify-profile", &endpoint, "fixture-secret", Some("fixture CA"), None),
            &QueryCancellation::default(),
            Duration::from_secs(2),
            PROBE_RESPONSE_BYTES,
        )
        .unwrap();
        let sent: serde_json::Value = serde_json::from_slice(&std::fs::read(directory.path().join("request")).unwrap()).unwrap();
        assert_eq!(sent["source"]["password"], "fixture-secret");
        assert_eq!(sent["source"]["ca_certificate_pem"], "fixture CA");
        assert!(parse_response::<super::super::Verification>(&output, PROBE_RESPONSE_BYTES).unwrap().profile_verified);
    }

    #[test]
    fn incompatible_native_driver_never_receives_request_bytes() {
        let endpoint = super::super::tests::endpoint();
        for body in [
            r#"/bin/cat > "${0%/*}/request""#,
            r#"printf 'dataflect-database-driver native-protocol=31\n'; /bin/cat > "${0%/*}/request""#,
            r#"printf '{"profile_verified":true}\n'; /bin/cat > "${0%/*}/request""#,
            r#"printf 'dataflect-database-driver native-protocol=32\r\n'; /bin/cat > "${0%/*}/request""#,
            r#"printf 'dataflect-database-driver native-protocol=32'; /bin/cat > "${0%/*}/request""#,
            r#"exec /usr/bin/yes invalid-banner"#,
        ] {
            let (directory, path) = shell(body);
            let started = Instant::now();
            let result = run_with_driver_tracked(
                &path,
                Request::new("verify-profile", &endpoint, "fixture-secret", Some("fixture CA"), None),
                &QueryCancellation::default(),
                Duration::from_millis(120),
                PROBE_RESPONSE_BYTES,
            );
            assert_eq!(result, Err(DriverRunError::BeforeRequest(ProbeError::IncompatibleDriver)), "{body}");
            assert!(started.elapsed() < Duration::from_secs(2));
            assert!(std::fs::read(directory.path().join("request")).unwrap_or_default().is_empty(), "{body}");
        }
    }

    #[test]
    fn recovery_handshake_requires_the_exact_ack_before_request_data() {
        for (ack, expected) in [
            ("", Err(ProbeError::IncompatibleDriver)),
            ("dataflect-database-recovery cancellation=other\n", Err(ProbeError::IncompatibleDriver)),
            (std::str::from_utf8(RECOVERY_CANCEL_HELLO).unwrap(), Ok(())),
        ] {
            let hello = std::str::from_utf8(HELLO).unwrap();
            let (directory, path) = shell(&format!("printf '%s' '{hello}{ack}'\nexec 1>&-\n/bin/cat > \"$0.request\""));
            let mut child = spawn_driver(&path, "native-postgres-backup", None, false).unwrap();
            let result = read_handshake(child.stdout.as_mut().unwrap(), &QueryCancellation::default(), Instant::now() + HANDSHAKE_TIMEOUT, true);
            terminate_before_request(&mut child);
            assert_eq!(result, expected, "{ack:?}");
            assert!(std::fs::read(directory.path().join("driver.request")).unwrap_or_default().is_empty());
        }
    }

    #[test]
    fn native_driver_gate_distinguishes_missing_executable_and_cancellation() {
        let (directory, path) = shell("exec /bin/sleep 5");
        let endpoint = super::super::tests::endpoint();
        let request = || Request::new("apply", &endpoint, "fixture-secret", None, None);
        let invoke = |path: &Path, token: &QueryCancellation| run_with_driver_tracked(path, request(), token, Duration::from_secs(2), PROBE_RESPONSE_BYTES);
        assert_eq!(invoke(&directory.path().join("missing"), &QueryCancellation::default()), Err(DriverRunError::BeforeRequest(ProbeError::Unavailable)));
        let token = QueryCancellation::default();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(40));
                token.cancel();
            });
            let error = invoke(&path, &token).unwrap_err();
            assert_eq!(error.not_started(), Some(ProbeError::Cancelled));
        });
        assert_eq!(DriverRunError::AfterRequest(ProbeError::Cancelled).not_started(), None);
    }

    #[test]
    fn silent_native_driver_descendant_cannot_hold_the_hello_open() {
        let (_directory, path) = shell("/bin/sleep 5 & exit 0");
        let started = Instant::now();
        assert_eq!(
            start_driver(&path, "verify-profile", &QueryCancellation::default(), started + Duration::from_millis(80)).unwrap_err(),
            ProbeError::IncompatibleDriver,
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}
