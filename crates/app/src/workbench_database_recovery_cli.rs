//! One-shot scheduler entry point. It never initializes the windowing runtime.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::postgres::recovery_headless;

pub(crate) const BACKGROUND_BACKUPS_ARG: &str = "--run-database-backups";

#[derive(Debug, Default, Eq, PartialEq)]
struct Scope {
    state: Option<PathBuf>,
    config: Option<PathBuf>,
}

impl Scope {
    fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Self, ()> {
        let mut scope = Self::default();
        while let Some(option) = args.next() {
            let target = match option.to_str() {
                Some("--state-dir") => &mut scope.state,
                Some("--config-dir") => &mut scope.config,
                _ => return Err(()),
            };
            let path = args.next().map(PathBuf::from).filter(|path| path.is_absolute()).ok_or(())?;
            if target.replace(path).is_some() {
                return Err(());
            }
        }
        Ok(scope)
    }
}

/// Called exclusively by main before starting workers or initializing the app.
pub(crate) fn run_database_backups_cli(args: impl Iterator<Item = OsString>) -> i32 {
    let Ok(scope) = Scope::parse(args) else {
        eprintln!("usage: dataflect {BACKGROUND_BACKUPS_ARG} [--state-dir ABSOLUTE_PATH] [--config-dir ABSOLUTE_PATH]");
        return 2;
    };
    for (key, path) in [("DATAFLECT_STATE_DIR", scope.state.as_deref()), ("DATAFLECT_CONFIG_DIR", scope.config.as_deref())] {
        if let Some(path) = path {
            set_startup_directory(key, path);
        }
    }
    match recovery_headless::run_due() {
        Ok(()) => 0,
        Err(error) => {
            if let Some(diagnostic) = recovery_headless::driver_diagnostic(&error) {
                eprintln!("{diagnostic}");
            }
            eprintln!("Dataflect could not complete scheduled database backups. Check Recovery jobs for recorded outcomes.");
            1
        }
    }
}

fn set_startup_directory(key: &str, path: &Path) {
    // SAFETY: This dedicated startup mode installs both overrides before
    // calling any platform or scheduler initialization that could spawn threads.
    unsafe { std::env::set_var(key, path) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_recovery_cli_accepts_only_unique_absolute_directory_overrides() {
        let parse = |args: &[&str]| Scope::parse(args.iter().map(OsString::from));
        assert_eq!(parse(&[]), Ok(Scope::default()));
        let absolute = tempfile::tempdir().unwrap();
        let absolute = absolute.path().to_str().unwrap();
        assert_eq!(parse(&["--config-dir", absolute, "--state-dir", absolute]), Ok(Scope { config: Some(absolute.into()), state: Some(absolute.into()) }),);
        for args in [
            vec!["--help"],
            vec!["--state-dir"],
            vec!["--config-dir", "relative/path"],
            vec!["--state-dir", absolute, "--state-dir", absolute],
            vec!["--state-dir", absolute, "workspace"],
        ] {
            assert_eq!(parse(&args), Err(()));
        }
    }
}
