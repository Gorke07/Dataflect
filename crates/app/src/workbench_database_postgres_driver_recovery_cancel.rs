//! A per-operation cancellation signal for the headless Windows database companion.

use std::process::Child;
use std::time::{Duration, Instant};

use super::{ProbeError, terminate, wait};

const CLEANUP_GRACE: Duration = Duration::from_millis(1_500);

pub(super) struct Event {
    #[cfg(windows)]
    name: String,
    #[cfg(windows)]
    handle: std::os::windows::io::OwnedHandle,
}

impl Event {
    pub(super) fn new() -> Result<Self, ProbeError> {
        #[cfg(windows)]
        {
            use ring::rand::{SecureRandom, SystemRandom};

            let mut random = [0; 16];
            SystemRandom::new().fill(&mut random).map_err(|_| ProbeError::Unavailable)?;
            let suffix = random.iter().map(|byte| format!("{byte:02x}")).collect::<String>();
            Self::create(format!(r"Local\Dataflect.DatabaseRecovery.{suffix}"))
        }
        #[cfg(not(windows))]
        Ok(Self {})
    }

    #[cfg(windows)]
    fn create(name: String) -> Result<Self, ProbeError> {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};

        use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_SUCCESS, GetLastError, HLOCAL, LocalFree, SetLastError};
        use windows::Win32::Security::Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1};
        use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
        use windows::Win32::System::Threading::{CREATE_EVENT_MANUAL_RESET, CreateEventExW};
        use windows::core::{BOOL, PCWSTR};

        const CANCEL_ACCESS: u32 = 0x0010_0002; // SYNCHRONIZE | EVENT_MODIFY_STATE
        let user = crate::fsutil::acl::current_user().map_err(|_| ProbeError::Unavailable)?;
        let sddl = format!("D:P(A;;0x{CANCEL_ACCESS:08x};;;{user})(A;;0x{CANCEL_ACCESS:08x};;;SY)");
        let sddl: Vec<_> = sddl.encode_utf16().chain([0]).collect();
        let wide_name: Vec<_> = name.encode_utf16().chain([0]).collect();
        let mut descriptor = PSECURITY_DESCRIPTOR::default();
        // SAFETY: SDDL is a live wide C string and descriptor is a valid out pointer.
        unsafe { ConvertStringSecurityDescriptorToSecurityDescriptorW(PCWSTR(sddl.as_ptr()), SDDL_REVISION_1, &mut descriptor, None) }
            .map_err(|_| ProbeError::Unavailable)?;
        let attributes =
            SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: descriptor.0, bInheritHandle: BOOL(0) };
        // SAFETY: Both pointer inputs survive the call. Last-error is read before
        // any cleanup because Windows uses it to distinguish an existing name.
        let (event, collision) = unsafe {
            SetLastError(ERROR_SUCCESS);
            let event = CreateEventExW(Some(&attributes), PCWSTR(wide_name.as_ptr()), CREATE_EVENT_MANUAL_RESET, CANCEL_ACCESS);
            (event, GetLastError() == ERROR_ALREADY_EXISTS)
        };
        // SAFETY: The conversion allocated this descriptor with LocalAlloc.
        unsafe { LocalFree(Some(HLOCAL(descriptor.0))) };
        let event = event.map_err(|_| ProbeError::Unavailable)?;
        // SAFETY: Win32 returned a live owned event handle even on an existing name.
        let handle = unsafe { OwnedHandle::from_raw_handle(event.0) };
        if collision {
            return Err(ProbeError::Unavailable);
        }
        Ok(Self { name, handle })
    }

    pub(super) fn environment(&self) -> Option<(&'static str, &str)> {
        #[cfg(windows)]
        return Some(("DATAFLECT_DATABASE_RECOVERY_CANCEL_EVENT", &self.name));
        #[cfg(not(windows))]
        None
    }

    fn signal(&self) -> bool {
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;

            use windows::Win32::Foundation::HANDLE;
            use windows::Win32::System::Threading::SetEvent;

            // SAFETY: This descriptor still owns the cancellation event handle.
            unsafe { SetEvent(HANDLE(self.handle.as_raw_handle())) }.is_ok()
        }
        #[cfg(not(windows))]
        false
    }
}

pub(super) fn terminate_recovery(child: &mut Child, event: Option<&Event>, error: &ProbeError) {
    if matches!(error, ProbeError::Cancelled | ProbeError::TimedOut)
        && event.is_some_and(Event::signal)
        && wait(child, || false, Instant::now() + CLEANUP_GRACE).is_ok()
    {
        return;
    }
    terminate(child);
}

#[cfg(all(test, windows))]
mod tests {
    use std::io::{self, Read};
    use std::net::{Ipv4Addr, TcpListener, TcpStream};
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::{Path, PathBuf};
    use std::process::ExitStatus;

    use database::QueryCancellation;
    use windows::Win32::Foundation::{GetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::{OpenEventW, SYNCHRONIZATION_SYNCHRONIZE, WaitForSingleObject};
    use windows::core::PCWSTR;

    use super::super::protocol;
    use super::*;

    #[test]
    fn windows_recovery_cancel_event_is_private_and_signals() {
        let event = Event::new().unwrap();
        let other = Event::new().unwrap();
        let (_, name) = event.environment().unwrap();
        let (.., other_name) = other.environment().unwrap();
        let nonce = name.strip_prefix(r"Local\Dataflect.DatabaseRecovery.").unwrap();
        assert_eq!(nonce.len(), 32);
        assert!(nonce.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)));
        assert_ne!(name, other_name);
        assert!(Event::create(name.to_owned()).is_err(), "a preexisting name cannot be reused");
        let open_waiter = |name: &str| {
            let wide_name: Vec<_> = name.encode_utf16().chain([0]).collect();
            // SAFETY: The generated name is a live wide C string.
            let waiter = unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(wide_name.as_ptr())) }.unwrap();
            // SAFETY: OpenEventW returned a live owned handle.
            unsafe { OwnedHandle::from_raw_handle(waiter.0) }
        };
        let waiter = open_waiter(name);
        let other_waiter = open_waiter(other_name);
        let handle = HANDLE(event.handle.as_raw_handle());
        let mut flags = 0;
        // SAFETY: the event still owns handle, and flags is a valid out pointer.
        unsafe { GetHandleInformation(handle, &mut flags) }.unwrap();
        assert_eq!(flags & HANDLE_FLAG_INHERIT.0, 0);
        let state = |waiter: &OwnedHandle| {
            // SAFETY: zero-timeout waits on the live event do not block.
            unsafe { WaitForSingleObject(HANDLE(waiter.as_raw_handle()), 0) }
        };
        assert_eq!(state(&waiter), WAIT_TIMEOUT);
        assert_eq!(state(&other_waiter), WAIT_TIMEOUT);
        assert!(event.signal());
        for _ in 0..2 {
            assert_eq!(state(&waiter), WAIT_OBJECT_0);
            assert_eq!(state(&other_waiter), WAIT_TIMEOUT);
        }
    }

    #[test]
    #[ignore = "requires the installed signed Windows database companion"]
    fn windows_installed_recovery_companion_acknowledges_cancellation_before_request() {
        let path = installed_companion();
        for (operation, reply) in [
            ("--native-postgres-restore", Some(serde_json::json!({"issue":{"code":"cancelled","outcome":"before_creation"}}))),
            ("query", Some(serde_json::json!({"native_read_issue":{"code":"cancelled"}}))),
            ("native-export-csv", None),
            ("native-export-jsonl", None),
        ] {
            assert_cooperative_cancellation(&path, operation, reply.as_ref());
        }
    }

    #[test]
    #[ignore = "requires the installed signed Windows database companion"]
    fn windows_installed_sqlserver_export_cancellation_closes_inflight_prelogin() {
        let path = installed_companion();
        for operation in ["native-export-csv", "native-export-jsonl"] {
            for (case, fields) in [
                (
                    "bound SELECT",
                    serde_json::json!({
                        "sql": "SELECT id FROM fixture.items WHERE id={{key}}",
                        "parameters": {"key":{"kind":"integer","text":"42"}}
                    }),
                ),
                ("table", serde_json::json!({"object":{"schema":"fixture","name":"items","kind":"table"}})),
            ] {
                let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
                listener.set_nonblocking(true).unwrap();
                let mut request = serde_json::json!({
                    "operation": operation,
                    // The synthetic peer never completes prelogin or receives credentials.
                    "source": {"engine":"sqlserver","host":"127.0.0.1","port":listener.local_addr().unwrap().port(),
                               "database":"fixture","user":"reader","password":"fixture-only","read_only":true}
                });
                request.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
                let event = Event::new().unwrap();
                let mut child = start_installed_companion(&path, operation, &event);
                let peer = observe_prelogin(&mut child, &listener, &request);
                if peer.is_err() {
                    terminate(&mut child);
                }
                let mut peer = peer.unwrap_or_else(|error| panic!("{operation} {case} did not send a complete TDS PRELOGIN: {error}"));
                let status = signal_running_child(&mut child, &event, operation);
                assert_eq!(status.code(), Some(1), "{operation} {case} must report canceled export failure");
                assert!(read_reply(&mut child).is_empty(), "{operation} {case} must leave stdout empty after the preambles");
                match peer.read(&mut [0; 1]) {
                    Ok(0) => {}
                    Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
                    result => panic!("{operation} {case} must disconnect without sending login bytes: {result:?}"),
                }
            }
        }
    }

    fn installed_companion() -> PathBuf {
        let path = PathBuf::from(std::env::var_os("DATAFLECT_TEST_WINDOWS_DATABASE_DRIVER").expect("Provide the installed database companion path."));
        assert!(path.is_absolute() && path.is_file());
        assert!(path.file_name().is_some_and(|name| name.eq_ignore_ascii_case("dataflect-database-driver.exe")));
        path
    }

    fn observe_prelogin(child: &mut Child, listener: &TcpListener, request: &serde_json::Value) -> io::Result<TcpStream> {
        let stdin = child.stdin.take().ok_or_else(|| io::Error::other("companion has no request pipe"))?;
        serde_json::to_writer(stdin, request)?;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut peer = loop {
            match listener.accept() {
                Ok((peer, _)) => break peer,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                    if child.try_wait()?.is_some() {
                        return Err(io::Error::other("companion exited before dialing"));
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => return Err(error),
            }
        };
        peer.set_nonblocking(false)?;
        peer.set_read_timeout(Some(Duration::from_secs(2)))?;
        let mut header = [0; 8];
        peer.read_exact(&mut header)?;
        let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
        let mut packet = [0; 4096];
        if header[0] != 0x12 || !(header.len() + 1..=packet.len()).contains(&length) {
            return Err(io::Error::other("unexpected TDS packet type or size"));
        }
        peer.read_exact(&mut packet[..length - header.len()])?;
        Ok(peer)
    }

    fn start_installed_companion(path: &Path, operation: &str, event: &Event) -> Child {
        protocol::start_driver_with_event(path, operation, &QueryCancellation::default(), Instant::now() + Duration::from_secs(5), Some(event))
            .expect("The installed companion must negotiate cancellation before receiving the request.")
    }

    fn assert_cooperative_cancellation(path: &Path, operation: &str, reply: Option<&serde_json::Value>) {
        let event = Event::new().unwrap();
        let mut child = start_installed_companion(path, operation, &event);
        // Keep the inherited pipe open and write no metadata. An EOF-triggered
        // rejection would not prove that cancellation interrupts the read.
        assert!(child.stdin.is_some());
        let status = signal_running_child(&mut child, &event, operation);
        let bytes = read_reply(&mut child);
        if let Some(reply) = reply {
            assert!(status.success(), "{operation} must cancel successfully");
            assert_eq!(&serde_json::from_slice::<serde_json::Value>(&bytes).unwrap(), reply, "{operation}");
        } else {
            assert_eq!(status.code(), Some(1), "{operation} must exit cooperatively without an export receipt");
            assert!(bytes.is_empty(), "{operation} must cancel before emitting any stream bytes");
        }
    }

    fn signal_running_child(child: &mut Child, event: &Event, operation: &str) -> ExitStatus {
        let status = if matches!(child.try_wait(), Ok(None)) && event.signal() { wait(child, || false, Instant::now() + CLEANUP_GRACE).ok() } else { None };
        if status.is_none() {
            terminate(child);
        }
        status.unwrap_or_else(|| panic!("{operation} must exit after the event without forced termination"))
    }

    fn read_reply(child: &mut Child) -> Vec<u8> {
        const MAX_REPLY_BYTES: usize = 4096;
        let mut stdout = child.stdout.take().unwrap();
        let mut bytes = Vec::new();
        let mut buffer = [0; MAX_REPLY_BYTES];
        loop {
            assert!(protocol::pipe_ready(&stdout).unwrap(), "The exited companion must close its reply pipe.");
            let count = stdout.read(&mut buffer).unwrap();
            if count == 0 {
                break;
            }
            assert!(bytes.len() + count <= MAX_REPLY_BYTES);
            bytes.extend_from_slice(&buffer[..count]);
        }
        bytes
    }
}
