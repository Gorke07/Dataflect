//! User LaunchAgent registration. All command calls are isolated behind the
//! service boundary so tests exercise the real filesystem and fake launchd.

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, Write as _};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::{Invocation, Status, foreign_registration, invalid_path, scheduler_error, unsupported};

const LABEL: &str = "com.dataflect.database-backups";
const MAX_PLIST_BYTES: u64 = 32 << 10;
const MAX_COMMAND_BYTES: u64 = 128 << 10;
const COMMAND_TIMEOUT: Duration = Duration::from_secs(8);
const SERVICE_NOT_FOUND: i32 = 113;

const PLIST_PREFIX: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<!-- Dataflect Database Manager backups v1 -->
<plist version="1.0">
<dict>
<key>Label</key><string>"#;
const PLIST_ARGUMENTS: &str = r#"</string>
<key>ProgramArguments</key>
<array>
"#;
const PLIST_SUFFIX: &str = r#"</array>
<key>StartInterval</key><integer>60</integer>
<key>ProcessType</key><string>Background</string>
<key>LimitLoadToSessionType</key><string>Aqua</string>
</dict>
</plist>
"#;

pub(super) fn status(invocation: &Invocation) -> io::Result<Status> {
    LaunchAgent::current()?.status(invocation)
}

pub(super) fn install(invocation: &Invocation) -> io::Result<()> {
    LaunchAgent::current()?.install(invocation)
}

pub(super) fn remove() -> io::Result<()> {
    LaunchAgent::current()?.remove()
}

struct LaunchAgent<R> {
    label: String,
    directory: PathBuf,
    uid: u32,
    run: R,
}

impl LaunchAgent<fn(&[&OsStr]) -> io::Result<Reply>> {
    fn current() -> io::Result<Self> {
        // SAFETY: geteuid reads this process's effective user identifier.
        let uid = unsafe { libc::geteuid() };
        if uid == 0 {
            return Err(unsupported());
        }
        let home = dirs::home_dir().filter(|path| path.is_absolute()).ok_or_else(invalid_path)?;
        Ok(Self { label: LABEL.into(), directory: home.join("Library").join("LaunchAgents"), uid, run: launchctl })
    }
}

#[derive(Debug)]
struct Reply {
    code: i32,
    stdout: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Loaded {
    Missing,
    Idle,
    Active,
}

impl<R: Fn(&[&OsStr]) -> io::Result<Reply>> LaunchAgent<R> {
    fn status(&self, invocation: &Invocation) -> io::Result<Status> {
        let owner = self.read()?;
        let loaded = self.loaded(owner.as_ref())?;
        Ok(match (owner, loaded) {
            (None, Loaded::Missing) => Status::NotInstalled,
            (Some(owned), Loaded::Idle | Loaded::Active) if &owned == invocation => Status::Installed,
            _ => Status::NeedsRepair,
        })
    }

    fn install(&self, invocation: &Invocation) -> io::Result<()> {
        let document = render(&self.label, invocation)?;
        self.open_directory(true)?;
        let _lock = self.lock()?;
        let previous = self.read()?;
        match self.loaded(previous.as_ref())? {
            Loaded::Idle | Loaded::Active if previous.as_ref() == Some(invocation) => return Ok(()),
            Loaded::Active => return Err(active_error()),
            Loaded::Idle => self.bootout()?,
            Loaded::Missing => {}
        }
        self.publish(previous.as_ref(), document)?;
        self.sync()?;
        let domain = self.domain();
        self.success(&[OsStr::new("bootstrap"), OsStr::new(&domain), self.path().as_os_str()])?;
        if self.loaded(Some(invocation))? == Loaded::Missing {
            return Err(scheduler_error());
        }
        Ok(())
    }

    fn remove(&self) -> io::Result<()> {
        if !self.open_directory(false)? {
            self.loaded(None)?;
            return Ok(());
        }
        // A read-only status check or a no-op remove must not create files.
        if self.read()?.is_none() {
            self.loaded(None)?;
            return Ok(());
        }
        let _lock = self.lock()?;
        let owner = self.read()?;
        match self.loaded(owner.as_ref())? {
            Loaded::Active => return Err(active_error()),
            Loaded::Idle => self.bootout()?,
            Loaded::Missing => {}
        }
        if owner.is_some() {
            fs::remove_file(self.path())?;
            self.sync()?;
        }
        Ok(())
    }

    fn read(&self) -> io::Result<Option<Invocation>> {
        if !self.open_directory(false)? {
            return Ok(None);
        }
        let mut file = match self.open_private(&self.path(), false) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut text = String::new();
        (&mut file).take(MAX_PLIST_BYTES + 1).read_to_string(&mut text).map_err(|_| foreign_registration())?;
        if text.len() as u64 > MAX_PLIST_BYTES {
            return Err(foreign_registration());
        }
        parse(&self.label, &text).map(Some)
    }

    fn print(&self) -> io::Result<Reply> {
        let target = self.target();
        (self.run)(&[OsStr::new("print"), OsStr::new(&target)])
    }

    fn loaded(&self, owner: Option<&Invocation>) -> io::Result<Loaded> {
        let reply = self.print()?;
        match reply.code {
            SERVICE_NOT_FOUND => return Ok(Loaded::Missing),
            0 => {}
            _ => return Err(scheduler_error()),
        }
        let owner = owner.ok_or_else(foreign_registration)?;
        let expected = owner.argv()?;
        let text = std::str::from_utf8(&reply.stdout).map_err(|_| foreign_registration())?;
        let mut paths = text.lines().filter_map(|line| line.strip_prefix("\tpath = "));
        let path = paths.next().map(Path::new).ok_or_else(foreign_registration)?;
        let program = text.lines().find_map(|line| line.strip_prefix("\tprogram = ")).ok_or_else(foreign_registration)?;
        if path != self.path() || paths.next().is_some() || program != expected[0] {
            return Err(foreign_registration());
        }
        let mut argv = text.lines().skip_while(|line| *line != "\targuments = {").skip(1);
        for arg in expected {
            if argv.next().and_then(|line| line.strip_prefix("\t\t")) != Some(arg) {
                return Err(foreign_registration());
            }
        }
        if argv.next() != Some("\t}") {
            return Err(foreign_registration());
        }
        let active = text
            .lines()
            .any(|line| line == "\tstate = running" || line.strip_prefix("\tpid = ").and_then(|pid| pid.parse::<u32>().ok()).is_some_and(|pid| pid != 0));
        Ok(if active { Loaded::Active } else { Loaded::Idle })
    }

    fn open_directory(&self, create: bool) -> io::Result<bool> {
        if create && !self.directory.exists() {
            match fs::DirBuilder::new().mode(0o700).create(&self.directory) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        match self.directory.symlink_metadata() {
            Ok(metadata) if metadata.is_dir() && metadata.uid() == self.uid && metadata.mode() & 0o022 == 0 => Ok(true),
            Ok(_) => Err(foreign_registration()),
            Err(error) if !create && error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn open_private(&self, path: &Path, write: bool) -> io::Result<File> {
        let file = OpenOptions::new().read(true).write(write).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
        let metadata = file.metadata()?;
        if !metadata.is_file() || metadata.uid() != self.uid || metadata.nlink() != 1 || metadata.mode() & 0o077 != 0 || metadata.len() > MAX_PLIST_BYTES {
            return Err(foreign_registration());
        }
        Ok(file)
    }

    fn lock(&self) -> io::Result<File> {
        let path = self.directory.join(format!(".{}.lock", self.label));
        let file = match crate::fsutil::create_private(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => self.open_private(&path, true)?,
            Err(error) => return Err(error),
        };
        crate::fsutil::try_lock_settled(&file).map_err(|error| match error {
            TryLockError::WouldBlock => io::Error::new(io::ErrorKind::WouldBlock, "Another Dataflect window is updating the backup scheduler."),
            TryLockError::Error(error) => error,
        })?;
        Ok(file)
    }

    fn bootout(&self) -> io::Result<()> {
        let target = self.target();
        self.success(&[OsStr::new("bootout"), OsStr::new(&target)])?;
        if self.print()?.code != SERVICE_NOT_FOUND {
            return Err(scheduler_error());
        }
        Ok(())
    }

    fn sync(&self) -> io::Result<()> {
        File::open(&self.directory)?.sync_all()
    }

    fn publish(&self, previous: Option<&Invocation>, document: String) -> io::Result<()> {
        let mut staged = tempfile::Builder::new().prefix(".dataflect-recovery-agent-").tempfile_in(&self.directory)?;
        staged.write_all(document.as_bytes())?;
        staged.as_file().sync_all()?;
        let path = self.path();
        // Re-read the recognized old file before unlinking it. No operation
        // will overwrite a name that appeared after our ownership check.
        if self.read()?.as_ref() != previous {
            return Err(foreign_registration());
        }
        if previous.is_some() {
            fs::remove_file(&path)?;
        }
        staged.persist_noclobber(path).map_err(|error| error.error)?;
        Ok(())
    }

    fn success(&self, args: &[&OsStr]) -> io::Result<()> {
        if (self.run)(args)?.code == 0 { Ok(()) } else { Err(scheduler_error()) }
    }

    fn path(&self) -> PathBuf {
        self.directory.join(format!("{}.plist", self.label))
    }

    fn domain(&self) -> String {
        format!("gui/{}", self.uid)
    }

    fn target(&self) -> String {
        format!("{}/{}", self.domain(), self.label)
    }
}

fn launchctl(args: &[&OsStr]) -> io::Result<Reply> {
    let mut output = tempfile::tempfile()?;
    let mut child = Command::new("/bin/launchctl")
        .args(args)
        .env_clear()
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + COMMAND_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(io::Error::new(io::ErrorKind::TimedOut, "The operating-system scheduler did not respond."));
        }
        std::thread::sleep(Duration::from_millis(15));
    };
    output.rewind()?;
    let mut stdout = Vec::new();
    output.take(MAX_COMMAND_BYTES + 1).read_to_end(&mut stdout)?;
    if stdout.len() as u64 > MAX_COMMAND_BYTES {
        return Err(scheduler_error());
    }
    Ok(Reply { code: status.code().ok_or_else(scheduler_error)?, stdout })
}

fn render(label: &str, invocation: &Invocation) -> io::Result<String> {
    let mut output = format!("{PLIST_PREFIX}{label}{PLIST_ARGUMENTS}");
    for arg in invocation.argv()? {
        output.push_str("<string>");
        for ch in arg.chars() {
            output.push_str(match ch {
                '&' => "&amp;",
                '<' => "&lt;",
                '>' => "&gt;",
                '"' => "&quot;",
                '\'' => "&apos;",
                _ => {
                    output.push(ch);
                    continue;
                }
            });
        }
        output.push_str("</string>\n");
    }
    output.push_str(PLIST_SUFFIX);
    if output.len() as u64 > MAX_PLIST_BYTES {
        return Err(invalid_path());
    }
    Ok(output)
}

fn parse(label: &str, text: &str) -> io::Result<Invocation> {
    let prefix = format!("{PLIST_PREFIX}{label}{PLIST_ARGUMENTS}");
    let args = text.strip_prefix(&prefix).and_then(|text| text.strip_suffix(PLIST_SUFFIX)).ok_or_else(foreign_registration)?;
    let mut args = args.lines().map(|line| {
        let value = line.strip_prefix("<string>").and_then(|line| line.strip_suffix("</string>")).ok_or_else(foreign_registration)?;
        // Decode exactly the entities emitted by our renderer. Round-trip
        // comparison below rejects alternate or unescaped representations.
        Ok(value.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&"))
    });
    let executable = PathBuf::from(args.next().ok_or_else(foreign_registration)??);
    let arguments = args.collect::<io::Result<Vec<_>>>()?;
    let invocation = Invocation::from_argv(executable, &arguments).map_err(|_| foreign_registration())?;
    if render(label, &invocation)? != text {
        return Err(foreign_registration());
    }
    Ok(invocation)
}

fn active_error() -> io::Error {
    io::Error::new(io::ErrorKind::WouldBlock, "An operating-system backup worker is still running.")
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::ffi::OsString;

    use super::*;

    const PLIST: &str = "com.dataflect.database-backups.plist";

    #[test]
    fn recovery_launchagent_escapes_exact_invocation_and_accepts_no_extra_command() {
        let invocation = Invocation {
            executable: "/Applications/Dataflect & tools.app/Contents/MacOS/dataflect".into(),
            state_dir: Some("/Users/me/state <scratch>".into()),
            config_dir: Some("/Users/me/config \"one\"".into()),
        };
        let plist = render(LABEL, &invocation).unwrap();
        assert!(plist.contains("Dataflect &amp; tools"));
        assert!(plist.contains("state &lt;scratch&gt;"));
        assert!(plist.contains("config &quot;one&quot;"));
        assert_eq!(parse(LABEL, &plist).unwrap(), invocation);
        assert!(parse(LABEL, &plist.replace("</array>", "<string>--serve</string>\n</array>")).is_err());
        assert!(parse(LABEL, &plist.replace("<integer>60", "<integer>1")).is_err());

        let scratch = tempfile::tempdir().unwrap();
        let path = scratch.path().join(PLIST);
        fs::write(&path, plist).unwrap();
        let status = Command::new("/usr/bin/plutil").args(["-lint", "--"]).arg(path).output().unwrap();
        assert!(status.status.success(), "{status:?}");
    }

    #[derive(Default)]
    struct FakeLaunchd {
        loaded: Option<Invocation>,
        active: bool,
        commands: Vec<Vec<OsString>>,
    }

    fn fake_launchd(args: &[&OsStr], state: &RefCell<FakeLaunchd>, path: &Path, uid: u32) -> io::Result<Reply> {
        let mut state = state.borrow_mut();
        state.commands.push(args.iter().map(|arg| (*arg).to_owned()).collect());
        let domain = format!("gui/{uid}");
        let target = format!("{domain}/{LABEL}");
        let mut reply = Reply { code: 0, stdout: Vec::new() };
        match args[0].to_str() {
            Some("print") => {
                assert_eq!(args, [OsStr::new("print"), OsStr::new(&target)]);
                if let Some(invocation) = &state.loaded {
                    let argv = invocation.argv()?;
                    let mut output = format!("{target} = {{\n\tpath = {}\n\tprogram = {}\n\targuments = {{\n", path.display(), argv[0]);
                    for arg in argv {
                        output.push_str(&format!("\t\t{arg}\n"));
                    }
                    output.push_str("\t}\n");
                    if state.active {
                        output.push_str("\tstate = running\n\tpid = 250\n");
                    }
                    reply.stdout = output.into_bytes();
                } else {
                    reply.code = SERVICE_NOT_FOUND;
                }
            }
            Some("bootstrap") => {
                assert_eq!(args, [OsStr::new("bootstrap"), OsStr::new(&domain), path.as_os_str()]);
                assert!(state.loaded.is_none());
                state.loaded = Some(parse(LABEL, &fs::read_to_string(path)?)?);
            }
            Some("bootout") => {
                assert_eq!(args, [OsStr::new("bootout"), OsStr::new(&target)]);
                assert!(!state.active);
                assert!(state.loaded.take().is_some());
            }
            _ => panic!("Unexpected launchd command."),
        }
        Ok(reply)
    }

    #[test]
    fn recovery_launchagent_status_install_repair_and_remove_use_owned_commands() {
        let scratch = tempfile::tempdir().unwrap();
        let directory = scratch.path().canonicalize().unwrap().join("LaunchAgents");
        let uid = scratch.path().metadata().unwrap().uid();
        let path = directory.join(PLIST);
        let state = RefCell::new(FakeLaunchd::default());
        let run = |args: &[&OsStr]| fake_launchd(args, &state, &path, uid);
        let agent = LaunchAgent { label: LABEL.into(), directory: directory.clone(), uid, run };
        let original = Invocation { executable: "/Applications/Old Dataflect.app/Contents/MacOS/dataflect".into(), state_dir: None, config_dir: None };
        let current = Invocation {
            executable: "/Applications/Dataflect.app/Contents/MacOS/dataflect".into(),
            state_dir: Some("/Users/me/custom state".into()),
            config_dir: None,
        };

        assert_eq!(agent.status(&current).unwrap(), Status::NotInstalled);
        agent.remove().unwrap();
        assert!(!directory.exists(), "read-only/no-op calls leave no registration directory");

        agent.install(&original).unwrap();
        assert_eq!(agent.status(&original).unwrap(), Status::Installed);
        assert_eq!(agent.status(&current).unwrap(), Status::NeedsRepair);
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);

        state.borrow_mut().active = true;
        assert_eq!(agent.install(&current).unwrap_err().kind(), io::ErrorKind::WouldBlock);
        assert_eq!(agent.remove().unwrap_err().kind(), io::ErrorKind::WouldBlock);
        state.borrow_mut().active = false;

        agent.install(&current).unwrap();
        assert_eq!(agent.status(&current).unwrap(), Status::Installed);
        let count = state.borrow().commands.len();
        agent.install(&current).unwrap();
        assert_eq!(state.borrow().commands.len(), count + 1, "idempotent install only queries status");
        agent.remove().unwrap();
        assert_eq!(agent.status(&current).unwrap(), Status::NotInstalled);
        assert!(!path.exists());
    }

    #[test]
    fn recovery_launchagent_does_not_replace_foreign_configuration_or_mismatched_loaded_arguments() {
        let scratch = tempfile::tempdir().unwrap();
        let directory = scratch.path().canonicalize().unwrap();
        let uid = directory.metadata().unwrap().uid();
        let path = directory.join(PLIST);
        let state = RefCell::new(FakeLaunchd::default());
        let run = |args: &[&OsStr]| fake_launchd(args, &state, &path, uid);
        let agent = LaunchAgent { label: LABEL.into(), directory, uid, run };
        let invocation = Invocation { executable: "/Applications/Dataflect.app/Contents/MacOS/dataflect".into(), state_dir: None, config_dir: None };
        let foreign = b"foreign registration";
        crate::fsutil::write_private(&path, foreign).unwrap();
        assert_eq!(agent.install(&invocation).unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(agent.remove().unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), foreign);
        assert!(state.borrow().commands.is_empty());

        crate::fsutil::write_private(&path, render(LABEL, &invocation).unwrap()).unwrap();
        state.borrow_mut().loaded = Some(Invocation { executable: "/bin/other".into(), state_dir: None, config_dir: None });
        assert_eq!(agent.remove().unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert!(path.is_file());
        assert!(state.borrow().commands.iter().all(|args| args[0] == "print"));
    }
}

#[cfg(test)]
#[path = "workbench_database_recovery_service_macos_tests.rs"]
mod runtime_tests;
