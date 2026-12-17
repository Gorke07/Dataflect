//! The Windows cancellation event (`server_recovery_cancel_windows.go`): the app names an event in
//! `DATAFLECT_DATABASE_RECOVERY_CANCEL_EVENT`, and signalling it cancels the operation as SIGTERM does elsewhere.
//! Other platforms ignore the variable, as the Go build does.
//!
//! The Windows part is compiled, not run.

use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::Notify;

/// The line that follows the banner once the event is in use (`recoveryCancellationAcknowledgement`).
pub const ACKNOWLEDGEMENT: &str = "dataflect-database-recovery cancellation=event\n";

static NEGOTIATED: AtomicBool = AtomicBool::new(false);
static CANCELLED: AtomicBool = AtomicBool::new(false);
static NOTIFY: Notify = Notify::const_new();

/// The event could not be used: the process exits without a banner.
#[derive(Debug)]
pub struct Unavailable;

/// `newRecoveryCancellation`: open the named event, if the app gave one, and cancel once it is signalled or its
/// wait fails. `Ok(true)` when the event is in use.
pub fn negotiate() -> Result<bool, Unavailable> {
    #[cfg(windows)]
    {
        let Some(name) = std::env::var_os(ENV) else { return Ok(false) };
        let name = name.into_string().map_err(|_| Unavailable)?;
        if !canonical(&name) {
            return Err(Unavailable);
        }
        windows_event::watch(&name)?;
        NEGOTIATED.store(true, Ordering::SeqCst);
        Ok(true)
    }
    #[cfg(not(windows))]
    Ok(false)
}

#[cfg(windows)]
const ENV: &str = "DATAFLECT_DATABASE_RECOVERY_CANCEL_EVENT";

/// `Local\Dataflect.DatabaseRecovery.` and 32 lowercase hex digits.
#[cfg_attr(not(windows), allow(dead_code))]
fn canonical(name: &str) -> bool {
    name.strip_prefix("Local\\Dataflect.DatabaseRecovery.")
        .is_some_and(|token| token.len() == 32 && token.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
}

/// `recoveryEventNegotiated`.
pub fn negotiated() -> bool {
    NEGOTIATED.load(Ordering::SeqCst)
}

/// Whether the event has cancelled the operation.
pub fn is_cancelled() -> bool {
    CANCELLED.load(Ordering::SeqCst)
}

#[cfg_attr(not(windows), allow(dead_code))]
fn cancel() {
    CANCELLED.store(true, Ordering::SeqCst);
    NOTIFY.notify_waiters();
}

/// Resolves once the event cancels the operation; never without the event.
pub async fn cancelled() {
    loop {
        let notified = NOTIFY.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if is_cancelled() {
            return;
        }
        notified.await;
    }
}

/// Read the request while watching the event (`cancellableRecoveryInput`): `None` once it cancels the operation,
/// even if the app still holds stdin open.
pub fn read_input(limit: usize) -> Option<std::io::Result<Vec<u8>>> {
    use std::io::Read;
    let read = move || {
        let mut input = Vec::new();
        std::io::stdin().lock().take(limit as u64 + 1).read_to_end(&mut input).map(|_| input)
    };
    if !negotiated() {
        return Some(read());
    }
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(read());
    });
    loop {
        if is_cancelled() {
            return None;
        }
        match receiver.recv_timeout(std::time::Duration::from_millis(50)) {
            Ok(input) => return if is_cancelled() { None } else { Some(input) },
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Some(Err(std::io::Error::other("stdin reader ended"))),
        }
    }
}

#[cfg(windows)]
mod windows_event {
    use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::{INFINITE, OpenEventW, SYNCHRONIZATION_SYNCHRONIZE, WaitForSingleObject};
    use windows::core::PCWSTR;

    use super::Unavailable;

    struct Event(HANDLE);

    // SAFETY: an event handle may be waited on from any thread.
    unsafe impl Send for Event {}

    /// Open the event, which must not be signalled yet, and wait for it on its own thread for the life of the
    /// process. Any end of the wait cancels.
    pub(super) fn watch(name: &str) -> Result<(), Unavailable> {
        let wide = crate::win::wide(std::ffi::OsStr::new(name)).ok_or(Unavailable)?;
        // SAFETY: a NUL-terminated wide name; the handle is owned below.
        let event = Event(unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(wide.as_ptr())) }.map_err(|_| Unavailable)?);
        // SAFETY: a live event handle.
        if unsafe { WaitForSingleObject(event.0, 0) } != WAIT_TIMEOUT {
            // SAFETY: opened above, closed once.
            unsafe {
                let _ = CloseHandle(event.0);
            }
            return Err(Unavailable);
        }
        std::thread::Builder::new()
            .name("cancel-event".into())
            .spawn(move || {
                let event = event;
                // SAFETY: the handle stays open while this thread waits; it is never closed, since the process ends
                // after the operation.
                let _ = unsafe { WaitForSingleObject(event.0, INFINITE) };
                super::cancel();
            })
            .map(|_| ())
            .map_err(|_| Unavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_names_are_canonical() {
        assert!(canonical("Local\\Dataflect.DatabaseRecovery.0123456789abcdef0123456789abcdef"));
        assert!(!canonical("Local\\Dataflect.DatabaseRecovery.0123456789ABCDEF0123456789abcdef"));
        assert!(!canonical("Local\\Dataflect.DatabaseRecovery.0123456789abcdef0123456789abcde"));
        assert!(!canonical("Global\\Dataflect.DatabaseRecovery.0123456789abcdef0123456789abcdef"));
    }

    #[test]
    fn without_the_event_nothing_is_negotiated() {
        assert!(!negotiated());
        assert!(!is_cancelled());
    }
}
