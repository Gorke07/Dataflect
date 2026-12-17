//! Opt-in, per-user registration for Dataflect's headless backup worker.

use std::io;

#[cfg(any(target_os = "macos", windows))]
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
#[path = "workbench_database_recovery_service_macos.rs"]
mod platform;

#[cfg(windows)]
#[path = "workbench_database_recovery_service_windows.rs"]
mod platform;


#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(
    all(not(test), not(any(target_os = "macos", windows))),
    expect(dead_code, reason = "Only desktop schedulers construct the corresponding UI states.")
)]
pub(super) enum Status {
    Unsupported,
    NotInstalled,
    Installed,
    NeedsRepair,
}

/// Read the registration without altering the operating-system schedule.
pub(super) fn status() -> io::Result<Status> {
    #[cfg(any(target_os = "macos", windows))]
    if !cfg!(test) {
        return platform::status(&Invocation::current()?);
    }
    Ok(Status::Unsupported)
}

/// Install or repair the current user's registration after explicit approval.
pub(super) fn install() -> io::Result<()> {
    #[cfg(any(target_os = "macos", windows))]
    if !cfg!(test) {
        return platform::install(&Invocation::current()?);
    }
    Err(unsupported())
}

/// Remove only this user's recognized Dataflect registration.
pub(super) fn remove() -> io::Result<()> {
    #[cfg(any(target_os = "macos", windows))]
    if !cfg!(test) {
        return platform::remove();
    }
    Err(unsupported())
}

fn unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "Operating-system backup scheduling is unavailable.")
}

#[cfg(any(target_os = "macos", windows))]
const RUN_FLAG: &str = super::recovery_cli::BACKGROUND_BACKUPS_ARG;
#[cfg(any(target_os = "macos", windows))]
const STATE_FLAG: &str = "--state-dir";
#[cfg(any(target_os = "macos", windows))]
const CONFIG_FLAG: &str = "--config-dir";

#[cfg(any(target_os = "macos", windows))]
#[derive(Debug, Eq, PartialEq)]
struct Invocation {
    executable: PathBuf,
    state_dir: Option<PathBuf>,
    config_dir: Option<PathBuf>,
}

#[cfg(any(target_os = "macos", windows))]
impl Invocation {
    fn current() -> io::Result<Self> {
        let executable = std::env::current_exe()?;
        #[cfg(target_os = "macos")]
        let executable = executable.canonicalize()?;
        if !executable.is_file() {
            return Err(invalid_path());
        }
        let invocation = Self { executable, state_dir: absolute_override("DATAFLECT_STATE_DIR")?, config_dir: absolute_override("DATAFLECT_CONFIG_DIR")? };
        invocation.argv()?;
        Ok(invocation)
    }

    fn from_argv(executable: PathBuf, arguments: &[String]) -> io::Result<Self> {
        let Some((flag, overrides)) = arguments.split_first() else { return Err(foreign_registration()) };
        if flag != RUN_FLAG {
            return Err(foreign_registration());
        }
        let mut invocation = Self { executable, state_dir: None, config_dir: None };
        let mut overrides = overrides;
        for (flag, path) in [(STATE_FLAG, &mut invocation.state_dir), (CONFIG_FLAG, &mut invocation.config_dir)] {
            if let [found, value, remaining @ ..] = overrides
                && found == flag
            {
                *path = Some(PathBuf::from(value));
                overrides = remaining;
            }
        }
        if !overrides.is_empty() {
            return Err(foreign_registration());
        }
        invocation.argv()?;
        Ok(invocation)
    }

    fn argv(&self) -> io::Result<Vec<&str>> {
        let mut arguments = vec![path_text(&self.executable)?, RUN_FLAG];
        for (flag, path) in [(STATE_FLAG, &self.state_dir), (CONFIG_FLAG, &self.config_dir)] {
            if let Some(path) = path {
                arguments.extend([flag, path_text(path)?]);
            }
        }
        Ok(arguments)
    }
}

#[cfg(any(target_os = "macos", windows))]
fn absolute_override(name: &str) -> io::Result<Option<PathBuf>> {
    let Some(value) = std::env::var_os(name) else { return Ok(None) };
    if value.is_empty() {
        return Err(invalid_path());
    }
    let path = std::path::absolute(PathBuf::from(value))?;
    path_text(&path)?;
    Ok(Some(path))
}

#[cfg(any(target_os = "macos", windows))]
fn path_text(path: &Path) -> io::Result<&str> {
    path.to_str()
        .filter(|text| path.is_absolute() && text.len() <= 4096 && !text.chars().any(|ch| ch.is_control() || matches!(ch, '\u{fffe}' | '\u{ffff}')))
        // Task Scheduler expands environment references in Exec fields.
        .filter(|text| !cfg!(windows) || !text.contains('%'))
        .ok_or_else(invalid_path)
}

#[cfg(any(target_os = "macos", windows))]
fn invalid_path() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, "The Dataflect executable or data folder is unavailable for scheduling.")
}

#[cfg(any(target_os = "macos", windows))]
fn foreign_registration() -> io::Error {
    io::Error::new(io::ErrorKind::AlreadyExists, "The operating-system scheduler already has a conflicting registration.")
}

#[cfg(any(target_os = "macos", windows))]
fn scheduler_error() -> io::Error {
    io::Error::other("The operating-system scheduler could not complete the request.")
}
