//! Task Scheduler registration using the authenticated current Windows account.

use std::io;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, FILETIME, HANDLE, HLOCAL, LocalFree, RPC_E_CHANGED_MODE, SYSTEMTIME, VARIANT_FALSE, VARIANT_TRUE,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize};
use windows::Win32::System::TaskScheduler::{
    IExecAction, IRegisteredTask, ITaskFolder, ITaskService, TASK_ACTION_EXEC, TASK_CREATE, TASK_INSTANCES_IGNORE_NEW, TASK_LOGON_INTERACTIVE_TOKEN,
    TASK_LOGON_TYPE, TASK_RUNLEVEL_LUA, TASK_RUNLEVEL_TYPE, TASK_STATE_RUNNING, TASK_TRIGGER_TIME, TaskScheduler,
};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::Win32::System::Time::FileTimeToSystemTime;
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Shell::CommandLineToArgvW;
use windows::core::{BSTR, HSTRING, Interface, PCWSTR};

use super::{Invocation, Status, foreign_registration, invalid_path, path_text, scheduler_error};

const SOURCE: &str = "com.dataflect.database-backups-v1";
const TASK_NAME: &str = "Dataflect database backups";
const INTERVAL: &str = "PT1M";

pub(super) fn status(invocation: &Invocation) -> io::Result<Status> {
    Scheduler::open()?.status(invocation)
}

pub(super) fn install(invocation: &Invocation) -> io::Result<()> {
    let scheduler = Scheduler::open()?;
    let _lock = RegistrationLock::acquire(&scheduler.sid)?;
    scheduler.install(invocation)
}

pub(super) fn remove() -> io::Result<()> {
    let scheduler = Scheduler::open()?;
    let _lock = RegistrationLock::acquire(&scheduler.sid)?;
    scheduler.remove()
}

struct Apartment(bool);

impl Apartment {
    fn initialize() -> io::Result<Self> {
        // SAFETY: initialization is local to this thread. Only a successful
        // initialization by this call must be balanced by CoUninitialize.
        let result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if result == RPC_E_CHANGED_MODE {
            return Ok(Self(false)); // The thread already has a different COM apartment.
        }
        result.ok().map_err(|_| scheduler_error())?;
        Ok(Self(true))
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: this owns a successful CoInitializeEx on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

struct Scheduler {
    service: ITaskService,
    folder: ITaskFolder,
    sid: String,
    task_name: BSTR,
    _apartment: Apartment,
}

impl Scheduler {
    fn open() -> io::Result<Self> {
        let apartment = Apartment::initialize()?;
        let sid = crate::fsutil::acl::current_user()?;
        let empty = VARIANT::default();
        // SAFETY: the apartment is initialized and the service uses the
        // current authenticated local user, with no remote credentials.
        unsafe {
            let service: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER).map_err(|_| scheduler_error())?;
            service.Connect(&empty, &empty, &empty, &empty).map_err(|_| scheduler_error())?;
            let folder = service.GetFolder(&BSTR::from("\\")).map_err(|_| scheduler_error())?;
            let task_name = BSTR::from(format!("{TASK_NAME} {sid}"));
            Ok(Self { service, folder, sid, task_name, _apartment: apartment })
        }
    }

    fn status(&self, invocation: &Invocation) -> io::Result<Status> {
        let Some((task, owner)) = self.owned()? else { return Ok(Status::NotInstalled) };
        // SAFETY: the task is a live COM object in this thread's apartment.
        let enabled = unsafe { task.Enabled() }.map_err(|_| scheduler_error())? != VARIANT_FALSE;
        Ok(if enabled && &owner == invocation { Status::Installed } else { Status::NeedsRepair })
    }

    fn install(&self, invocation: &Invocation) -> io::Result<()> {
        let arguments = arguments(invocation)?;
        if let Some((task, owner)) = self.owned()? {
            // SAFETY: the live task belongs to the current apartment.
            let enabled = unsafe { task.Enabled() }.map_err(|_| scheduler_error())? != VARIANT_FALSE;
            if &owner == invocation && enabled {
                return Ok(());
            }
            self.delete_known(&task)?;
        }
        self.create(invocation, &arguments)?;
        if self.status(invocation)? != Status::Installed {
            return Err(scheduler_error());
        }
        Ok(())
    }

    fn remove(&self) -> io::Result<()> {
        if let Some((task, _)) = self.owned()? {
            self.delete_known(&task)?;
            if self.owned()?.is_some() {
                return Err(scheduler_error());
            }
        }
        Ok(())
    }

    fn owned(&self) -> io::Result<Option<(IRegisteredTask, Invocation)>> {
        // SAFETY: all calls use live COM interfaces in their initialized
        // apartment and stack-owned output values with the expected layout.
        unsafe {
            let task = match self.folder.GetTask(&self.task_name) {
                Ok(task) => task,
                Err(error) if error.code() == ERROR_FILE_NOT_FOUND.to_hresult() => return Ok(None),
                Err(_) => return Err(scheduler_error()),
            };
            let definition = task.Definition().map_err(|_| scheduler_error())?;
            let mut source = BSTR::new();
            definition.RegistrationInfo().and_then(|info| info.Source(&mut source)).map_err(|_| scheduler_error())?;
            let principal = definition.Principal().map_err(|_| scheduler_error())?;
            let mut user = BSTR::new();
            let mut logon_type = TASK_LOGON_TYPE::default();
            let mut level = TASK_RUNLEVEL_TYPE::default();
            principal
                .UserId(&mut user)
                .and_then(|_| principal.LogonType(&mut logon_type))
                .and_then(|_| principal.RunLevel(&mut level))
                .map_err(|_| scheduler_error())?;
            let actions = definition.Actions().map_err(|_| scheduler_error())?;
            let mut count = 0;
            actions.Count(&mut count).map_err(|_| scheduler_error())?;
            if bstr(&source)? != SOURCE {
                return Err(rejected("source"));
            }
            // The scheduler hands the principal back as an account name (`MACHINE\user`) although it was registered by SID:
            // compare the SIDs.
            let user = bstr(&user)?;
            if !user.eq_ignore_ascii_case(&self.sid) && crate::fsutil::acl::account_sid(&user).ok().as_deref() != Some(self.sid.as_str()) {
                return Err(rejected("principal"));
            }
            if logon_type != TASK_LOGON_INTERACTIVE_TOKEN || level != TASK_RUNLEVEL_LUA || count != 1 {
                return Err(rejected("logon type, run level or action count"));
            }
            let action = actions.get_Item(1).and_then(|action| action.cast::<IExecAction>()).map_err(|_| rejected("action kind"))?;
            let mut executable = BSTR::new();
            let mut argv = BSTR::new();
            action.Path(&mut executable).and_then(|_| action.Arguments(&mut argv)).map_err(|_| scheduler_error())?;
            let argv = bstr(&argv)?;
            let parsed = Invocation::from_argv(PathBuf::from(bstr(&executable)?), &parse_arguments(&argv)?).map_err(|_| rejected("command line"))?;
            if arguments(&parsed)? != argv {
                return Err(rejected("command line quoting"));
            }
            Ok(Some((task, parsed)))
        }
    }

    fn create(&self, invocation: &Invocation, arguments: &str) -> io::Result<()> {
        let executable = path_text(&invocation.executable)?;
        let start = start_boundary()?;
        let sid = BSTR::from(self.sid.as_str());
        let sddl = VARIANT::from(BSTR::from(format!("D:P(A;;GA;;;{})(A;;GA;;;SY)(A;;GA;;;BA)", self.sid)));
        let empty = VARIANT::default();
        // SAFETY: COM objects live in this thread's apartment. The new task
        // runs only in the current user's session with least privileges.
        let registration: windows::core::Result<()> = unsafe {
            (|| {
                let definition = self.service.NewTask(0)?;
                definition.RegistrationInfo()?.SetSource(&BSTR::from(SOURCE))?;
                let principal = definition.Principal()?;
                principal.SetUserId(&sid)?;
                principal.SetLogonType(TASK_LOGON_INTERACTIVE_TOKEN)?;
                principal.SetRunLevel(TASK_RUNLEVEL_LUA)?;

                let trigger = definition.Triggers()?.Create(TASK_TRIGGER_TIME)?;
                trigger.SetStartBoundary(&BSTR::from(start.as_str()))?;
                trigger.SetEnabled(VARIANT_TRUE)?;
                trigger.Repetition()?.SetInterval(&BSTR::from(INTERVAL))?;

                let settings = definition.Settings()?;
                settings.SetEnabled(VARIANT_TRUE)?;
                settings.SetMultipleInstances(TASK_INSTANCES_IGNORE_NEW)?;
                settings.SetStartWhenAvailable(VARIANT_TRUE)?;
                settings.SetStopIfGoingOnBatteries(VARIANT_FALSE)?;
                settings.SetDisallowStartIfOnBatteries(VARIANT_FALSE)?;
                settings.SetExecutionTimeLimit(&BSTR::from("PT35M"))?;

                let action = definition.Actions()?.Create(TASK_ACTION_EXEC)?.cast::<IExecAction>()?;
                action.SetPath(&BSTR::from(executable))?;
                action.SetArguments(&BSTR::from(arguments))?;

                // CREATE refuses a collision even if another program registers
                // this name after our ownership check.
                self.folder.RegisterTaskDefinition(
                    &self.task_name,
                    &definition,
                    TASK_CREATE.0,
                    &VARIANT::from(sid),
                    &empty,
                    TASK_LOGON_INTERACTIVE_TOKEN,
                    &sddl,
                )?;
                Ok(())
            })()
        };
        registration.map_err(|_| scheduler_error())
    }

    fn delete_known(&self, task: &IRegisteredTask) -> io::Result<()> {
        // SAFETY: this task has already passed all ownership checks and is a
        // live interface in the same initialized apartment.
        unsafe {
            if task.State().map_err(|_| scheduler_error())? == TASK_STATE_RUNNING {
                return Err(io::Error::new(io::ErrorKind::WouldBlock, "An operating-system backup worker is still running."));
            }
            self.folder.DeleteTask(&self.task_name, 0).map_err(|_| scheduler_error())
        }
    }
}

struct RegistrationLock(HANDLE);

impl RegistrationLock {
    fn acquire(sid: &str) -> io::Result<Self> {
        let name = HSTRING::from(format!("Global\\Dataflect.DatabaseBackups.{sid}"));
        // SAFETY: no custom security pointer is supplied. The mutex name and
        // handle are valid; wait uses a zero timeout and never blocks.
        unsafe {
            let handle = CreateMutexW(None, false, &name).map_err(|_| scheduler_error())?;
            let result = WaitForSingleObject(handle, 0);
            if result.0 == 0 || result.0 == 0x80 {
                // acquired or abandoned
                return Ok(Self(handle));
            }
            let _ = CloseHandle(handle);
            if result.0 == 258 {
                return Err(io::Error::new(io::ErrorKind::WouldBlock, "Another Dataflect window is updating the backup scheduler."));
            }
            Err(scheduler_error())
        }
    }
}

impl Drop for RegistrationLock {
    fn drop(&mut self) {
        // SAFETY: this guard owns the mutex lock and its handle on this thread.
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

fn start_boundary() -> io::Result<String> {
    const WINDOWS_EPOCH_OFFSET_SECONDS: u64 = 11_644_473_600;
    const WINDOWS_TICKS_PER_SECOND: u64 = 10_000_000;
    let utc = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| scheduler_error())?.as_secs();
    let ticks =
        utc.checked_add(WINDOWS_EPOCH_OFFSET_SECONDS + 60).and_then(|seconds| seconds.checked_mul(WINDOWS_TICKS_PER_SECOND)).ok_or_else(scheduler_error)?;
    let file_time = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let mut system_time = SYSTEMTIME::default();
    // SAFETY: FileTimeToSystemTime reads a valid FILETIME and writes the
    // SYSTEMTIME allocated above.
    unsafe { FileTimeToSystemTime(&file_time, &mut system_time) }.map_err(|_| scheduler_error())?;
    Ok(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        system_time.wYear, system_time.wMonth, system_time.wDay, system_time.wHour, system_time.wMinute, system_time.wSecond
    ))
}

fn bstr(text: &BSTR) -> io::Result<String> {
    String::from_utf16(text).map_err(|_| foreign_registration())
}

fn arguments(invocation: &Invocation) -> io::Result<String> {
    let arguments = invocation.argv()?;
    // Task Scheduler expands percent-delimited environment variables in an
    // executable or its arguments. Refuse literal paths it might rewrite.
    if arguments.iter().any(|arg| arg.contains('%')) {
        return Err(invalid_path());
    }
    Ok(arguments[1..].iter().map(|arg| quote(arg)).collect::<Vec<_>>().join(" "))
}

fn quote(arg: &str) -> String {
    let mut quoted = String::from("\"");
    let mut slashes = 0;
    for ch in arg.chars() {
        if ch == '\\' {
            slashes += 1;
            continue;
        }
        quoted.extend(std::iter::repeat_n('\\', if ch == '"' { 2 * slashes + 1 } else { slashes }));
        slashes = 0;
        quoted.push(ch);
    }
    quoted.extend(std::iter::repeat_n('\\', 2 * slashes));
    quoted.push('"');
    quoted
}

/// A registration under this task name that is not this user's backup task. Which check failed goes to the log (the person sees
/// one message; a test run on Windows names the cause).
fn rejected(why: &str) -> io::Error {
    eprintln!("database backups: the scheduled task under this name was not registered by Dataflect for this user ({why})");
    foreign_registration()
}

fn parse_arguments(arguments: &str) -> io::Result<Vec<String>> {
    if arguments.len() > 32 << 10 {
        return Err(foreign_registration());
    }
    let mut command: Vec<u16> = format!("dataflect {arguments}").encode_utf16().collect();
    command.push(0);
    let mut count = 0;
    // SAFETY: the input is nul-terminated UTF-16 and count points to writable
    // storage. The returned allocation is released with LocalFree.
    let args = unsafe { CommandLineToArgvW(PCWSTR(command.as_ptr()), &mut count) };
    if args.is_null() {
        return Err(foreign_registration());
    }
    let result = if (2..=6).contains(&count) {
        // SAFETY: CommandLineToArgvW returned this many valid, nul-terminated arguments.
        let args = unsafe { std::slice::from_raw_parts(args, count as usize) };
        args[1..].iter().map(|arg| unsafe { arg.to_string() }.map_err(|_| foreign_registration())).collect()
    } else {
        Err(foreign_registration())
    };
    // SAFETY: this is the allocation returned by CommandLineToArgvW above.
    let _ = unsafe { LocalFree(Some(HLOCAL(args.cast()))) };
    result
}

#[cfg(test)]
#[path = "workbench_database_recovery_service_windows_tests.rs"]
mod tests;
