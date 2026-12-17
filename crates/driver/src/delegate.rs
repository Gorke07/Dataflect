//! Requests this program does not answer yet go to the Go build beside it, which answers them exactly as before.

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{ExitCode, Stdio};

/// Tests set this to prove a request was answered here: delegation then fails without output. The app starts the
/// driver with a cleared environment, so it never sets it.
const NO_DELEGATION_ENV: &str = "DATAFLECT_DRIVER_NO_DELEGATION";

/// The Go build beside this executable.
fn go_driver() -> Option<PathBuf> {
    if std::env::var_os(NO_DELEGATION_ENV).is_some() {
        return None;
    }
    let executable = std::env::current_exe().ok()?.canonicalize().ok()?;
    let path = executable.with_file_name(format!("dataflect-database-driver-go{}", std::env::consts::EXE_SUFFIX));
    path.symlink_metadata().ok().filter(|metadata| metadata.is_file()).map(|_| path)
}

/// Replace this process with the Go build, before anything was read or written. On Unix this keeps the PID, the
/// process group, stdin, stdout and every signal the app sends. Nothing is written when the Go build is missing: the
/// app reads an empty answer with a failure status as an unavailable driver.
pub fn exec(args: &[OsString]) -> ExitCode {
    let Some(go) = go_driver() else { return ExitCode::FAILURE };
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Only returns on failure.
        let _ = std::process::Command::new(go).args(args).exec();
        ExitCode::FAILURE
    }
    #[cfg(not(unix))]
    {
        match std::process::Command::new(go).args(args).status() {
            Ok(status) => exit_code(status),
            Err(_) => ExitCode::FAILURE,
        }
    }
}

/// Run the Go build after this process has written the protocol banner and read the request (`consumed`). The app
/// reads the banner before it writes the request, so the banner had to come first; the Go build writes its own,
/// which is dropped here, and the rest of its stdout is passed on unchanged. It gets the same request bytes on
/// stdin, followed by whatever stdin still holds; stderr is shared. SIGTERM is passed on, so the Go build can cancel
/// server work as it does when the app signals it directly; the app's SIGKILL reaches both through the process
/// group.
pub fn after_banner(args: &[OsString], consumed: &[u8], banner: &[u8]) -> ExitCode {
    let Some(go) = go_driver() else { return ExitCode::FAILURE };
    let Ok(mut child) = std::process::Command::new(go).args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn() else {
        return ExitCode::FAILURE;
    };
    forward_sigterm(child.id());
    if let Some(mut input) = child.stdin.take() {
        let consumed = consumed.to_vec();
        // The child may stop reading early; a closed pipe is its business, not a failure here.
        std::thread::spawn(move || {
            if input.write_all(&consumed).is_ok() {
                let _ = std::io::copy(&mut std::io::stdin().lock(), &mut input);
            }
        });
    }
    let relayed = child.stdout.take().is_some_and(|output| relay_without_banner(output, banner));
    let status = child.wait();
    forget_child();
    match status {
        Ok(status) if relayed => exit_code(status),
        _ => ExitCode::FAILURE,
    }
}

/// Copy `output` to stdout, dropping a leading `banner`. Returns whether every byte was passed on.
fn relay_without_banner(mut output: impl Read, banner: &[u8]) -> bool {
    let mut start = vec![0; banner.len()];
    let mut filled = 0;
    while filled < start.len() {
        match output.read(&mut start[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
    let mut stdout = std::io::stdout().lock();
    if &start[..filled] != banner && stdout.write_all(&start[..filled]).is_err() {
        return false;
    }
    std::io::copy(&mut output, &mut stdout).is_ok() && stdout.flush().is_ok()
}

/// End as the Go build ended: with its exit code, or by the same signal, so the app sees what it would have seen.
fn exit_code(status: std::process::ExitStatus) -> ExitCode {
    #[cfg(unix)]
    if let Some(signal) = std::os::unix::process::ExitStatusExt::signal(&status) {
        // SAFETY: restoring the default action and raising a signal on this process.
        unsafe {
            libc::signal(signal, libc::SIG_DFL);
            libc::raise(signal);
        }
    }
    status.code().and_then(|code| u8::try_from(code).ok()).map_or(ExitCode::FAILURE, ExitCode::from)
}

#[cfg(unix)]
static CHILD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

#[cfg(unix)]
extern "C" fn pass_sigterm(_: libc::c_int) {
    let pid = CHILD.load(std::sync::atomic::Ordering::SeqCst);
    if pid > 1 {
        // SAFETY: kill is async-signal-safe, and pid is our own unreaped child.
        unsafe { libc::kill(pid, libc::SIGTERM) };
    }
}

#[cfg(unix)]
fn forward_sigterm(child: u32) {
    let Ok(pid) = i32::try_from(child) else { return };
    CHILD.store(pid, std::sync::atomic::Ordering::SeqCst);
    // SAFETY: the handler only reads an atomic and calls kill, both async-signal-safe.
    unsafe { libc::signal(libc::SIGTERM, pass_sigterm as *const () as libc::sighandler_t) };
}

/// Stop passing SIGTERM on once the child is reaped, so its PID cannot be signalled after reuse.
#[cfg(unix)]
fn forget_child() {
    CHILD.store(0, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(not(unix))]
fn forward_sigterm(_: u32) {}

#[cfg(not(unix))]
fn forget_child() {}
