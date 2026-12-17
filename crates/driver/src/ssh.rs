//! The SSH bastion (`ssh_bastion.go`): the system OpenSSH client forwards one connection to the database with
//! `ssh -W`, under fixed options that keep host key checking strict and the session free of shells and forwarding.

use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use serde::Serialize;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use crate::source::Source;

/// `systemOpenSSH`: the system OpenSSH client and the environment it needs, if this platform has one.
#[cfg(unix)]
fn system_open_ssh() -> Option<(std::path::PathBuf, Vec<(&'static str, std::ffi::OsString)>)> {
    (cfg!(target_os = "macos") || cfg!(target_os = "linux")).then(|| ("/usr/bin/ssh".into(), Vec::new()))
}

/// `systemOpenSSH` on Windows: `OpenSSH\ssh.exe` in the system directory. Compiled, not run.
#[cfg(windows)]
fn system_open_ssh() -> Option<(std::path::PathBuf, Vec<(&'static str, std::ffi::OsString)>)> {
    use windows::Win32::UI::Shell::{FOLDERID_Profile, FOLDERID_ProgramData};
    let system = crate::win::system_directory()?;
    let root = crate::win::windows_directory()?;
    let profile = crate::win::known_folder(&FOLDERID_Profile).filter(|path| path.is_absolute())?;
    let mut environment = vec![("SystemRoot", root.into_os_string()), ("USERPROFILE", profile.into_os_string())];
    if let Some(data) = crate::win::known_folder(&FOLDERID_ProgramData).filter(|path| path.is_absolute()) {
        environment.push(("ProgramData", data.into_os_string()));
    }
    Some((system.join("OpenSSH").join("ssh.exe"), environment))
}

#[cfg(not(any(unix, windows)))]
fn system_open_ssh() -> Option<(std::path::PathBuf, Vec<(&'static str, std::ffi::OsString)>)> {
    None
}
const CONFIG_ENV: &str = "DATAFLECT_SSH_CONFIG";

/// The SSH issue of a reply (`sshIssue`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SshIssue {
    InvalidAlias,
    TlsRequired,
    ClientUnavailable,
    ConnectionFailed,
}

impl SshIssue {
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidAlias => "invalid_alias",
            Self::TlsRequired => "tls_required",
            Self::ClientUnavailable => "client_unavailable",
            Self::ConnectionFailed => "connection_failed",
        }
    }

    /// The reply's error text (`sshIssue.Error`).
    pub fn text(self) -> &'static str {
        match self {
            Self::InvalidAlias => "Enter a valid OpenSSH host alias.",
            Self::TlsRequired => "An SSH bastion requires verified database TLS.",
            Self::ClientUnavailable => "The system OpenSSH client or selected configuration is unavailable.",
            Self::ConnectionFailed => "The SSH bastion could not connect to the database endpoint.",
        }
    }
}

impl Serialize for SshIssue {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut issue = serializer.serialize_struct("sshIssue", 1)?;
        issue.serialize_field("code", self.code())?;
        issue.end()
    }
}

/// `validSSHBastionAlias`: up to 128 ASCII letters, digits, dots, underscores and hyphens, starting with a letter or
/// digit.
pub(crate) fn valid_alias(alias: &str) -> bool {
    !alias.is_empty()
        && alias.len() <= 128
        && alias.bytes().enumerate().all(|(index, byte)| byte.is_ascii_alphanumeric() || (index > 0 && matches!(byte, b'.' | b'_' | b'-')))
}

fn regular_file(path: impl AsRef<std::path::Path>) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

/// A checked bastion for one database endpoint (`sshBastion`).
#[derive(Debug, Clone)]
pub struct Bastion {
    executable: std::path::PathBuf,
    environment: Vec<(&'static str, std::ffi::OsString)>,
    config: Option<String>,
    alias: String,
    endpoint: String,
}

impl Bastion {
    /// The bastion a connection names, if any (`configuredSSHBastion`).
    pub fn configure(source: &Source) -> Result<Option<Self>, SshIssue> {
        let Some(alias) = source.ssh_bastion.as_deref().filter(|alias| !alias.is_empty()) else { return Ok(None) };
        if !valid_alias(alias) || (source.engine != "postgres" && source.engine != "mysql") {
            return Err(SshIssue::InvalidAlias);
        }
        if source.local_plaintext == Some(true) {
            return Err(SshIssue::TlsRequired);
        }
        let Some((executable, environment)) = system_open_ssh().filter(|(executable, _)| regular_file(executable)) else {
            return Err(SshIssue::ClientUnavailable);
        };
        let config = std::env::var(CONFIG_ENV).ok().filter(|config| !config.is_empty());
        if let Some(config) = &config
            && (!std::path::Path::new(config).is_absolute() || !regular_file(config))
        {
            return Err(SshIssue::ClientUnavailable);
        }
        // `net.JoinHostPort`: an IPv6 address in brackets.
        let endpoint = if source.host.contains(':') { format!("[{}]:{}", source.host, source.port) } else { format!("{}:{}", source.host, source.port) };
        Ok(Some(Self { executable, environment, config, alias: alias.to_owned(), endpoint }))
    }

    /// The OpenSSH arguments (`sshBastion.arguments`).
    fn arguments(&self) -> Vec<String> {
        let mut args = Vec::new();
        for option in [
            "IgnoreUnknown=KnownHostsCommand,ForkAfterAuthentication,StdinNull,ChannelTimeout",
            "BatchMode=yes",
            "PreferredAuthentications=publickey",
            "StrictHostKeyChecking=yes",
            "VerifyHostKeyDNS=no",
            "KnownHostsCommand=none",
            "UpdateHostKeys=no",
            "ControlMaster=no",
            "ControlPath=none",
            "ControlPersist=no",
            "ProxyJump=none",
            "ProxyCommand=none",
            "PermitLocalCommand=no",
            "ForwardAgent=no",
            "ForwardX11=no",
            "ForkAfterAuthentication=no",
            "StdinNull=no",
            "RequestTTY=no",
            "ExitOnForwardFailure=yes",
            "ClearAllForwardings=yes",
            "ConnectionAttempts=1",
            "ConnectTimeout=5",
            "ServerAliveInterval=10",
            "ServerAliveCountMax=2",
            "ChannelTimeout=direct-tcpip=120s",
        ] {
            args.push("-o".to_owned());
            args.push(option.to_owned());
        }
        if let Some(config) = &self.config {
            args.push("-F".to_owned());
            args.push(config.clone());
        }
        args.extend(["-W".to_owned(), self.endpoint.clone(), "--".to_owned(), self.alias.clone()]);
        args
    }

    /// Start one forwarding (`sshBastion.dial`). Its stderr is dropped: aliases, host keys and OpenSSH errors never
    /// reach the reply.
    pub fn dial(&self) -> Result<Forward, SshIssue> {
        let mut command = Command::new(&self.executable);
        command
            .args(self.arguments())
            .current_dir(self.executable.parent().unwrap_or(std::path::Path::new("/")))
            .env_clear()
            .env("LC_ALL", "C")
            .envs(self.environment.iter().map(|(name, value)| (*name, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        if let Some(agent) = std::env::var_os("SSH_AUTH_SOCK").filter(|agent| std::path::Path::new(agent).is_absolute()) {
            command.env("SSH_AUTH_SOCK", agent);
        }
        #[cfg(windows)]
        {
            // `startSSHProcess`: join the kill-on-close job before any child starts, and open no console window.
            crate::win::contain_process_tree().map_err(|_| SshIssue::ClientUnavailable)?;
            command.creation_flags(crate::win::CREATE_NO_WINDOW);
        }
        let mut child = command.spawn().map_err(|_| SshIssue::ClientUnavailable)?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else { return Err(SshIssue::ClientUnavailable) };
        Ok(Forward { child, stdin, stdout, state: Arc::new(ForwardState::default()) })
    }
}

/// What a forwarding saw: whether any byte came back, and whether it ended before one did.
#[derive(Debug, Default)]
pub struct ForwardState {
    received: AtomicBool,
    no_forward: AtomicBool,
}

impl ForwardState {
    /// Whether the forwarding ended before the database sent anything (`sshDialObservation.noForward`): the bastion
    /// refused the host key, the login or the forwarding.
    pub fn failed_before_database(&self) -> bool {
        self.no_forward.load(Ordering::SeqCst)
    }

    fn ended(&self) {
        if !self.received.load(Ordering::SeqCst) {
            self.no_forward.store(true, Ordering::SeqCst);
        }
    }
}

/// One forwarded connection: the OpenSSH process's stdout and stdin. Dropping it kills the process.
pub struct Forward {
    child: Child,
    stdin: ChildStdin,
    stdout: ChildStdout,
    state: Arc<ForwardState>,
}

impl Forward {
    pub fn state(&self) -> Arc<ForwardState> {
        self.state.clone()
    }
}

impl Drop for Forward {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
    }
}

impl AsyncRead for Forward {
    fn poll_read(mut self: Pin<&mut Self>, context: &mut Context<'_>, buffer: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let before = buffer.filled().len();
        let result = Pin::new(&mut self.stdout).poll_read(context, buffer);
        match &result {
            Poll::Ready(Ok(())) if buffer.filled().len() > before => self.state.received.store(true, Ordering::SeqCst),
            Poll::Ready(Ok(())) => self.state.ended(),
            Poll::Ready(Err(error)) if error.kind() == std::io::ErrorKind::BrokenPipe => self.state.ended(),
            _ => {}
        }
        result
    }
}

impl AsyncWrite for Forward {
    fn poll_write(mut self: Pin<&mut Self>, context: &mut Context<'_>, buffer: &[u8]) -> Poll<std::io::Result<usize>> {
        let result = Pin::new(&mut self.stdin).poll_write(context, buffer);
        if let Poll::Ready(Err(error)) = &result
            && error.kind() == std::io::ErrorKind::BrokenPipe
        {
            self.state.ended();
        }
        result
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_shutdown(context)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `TestSSHBastionConfig` in `ssh_bastion_test.go`: the aliases.
    #[test]
    fn aliases_follow_go_rules() {
        for alias in ["db", "db-1.internal", "a_b", "9", &"a".repeat(128)] {
            assert!(valid_alias(alias), "{alias}");
        }
        for alias in ["", "-db", ".db", "_db", "db host", "db;x", "user@db", "db\n", "dé", &"a".repeat(129)] {
            assert!(!valid_alias(alias), "{alias:?}");
        }
    }

    #[test]
    fn arguments_end_with_the_forwarding() {
        let bastion = Bastion {
            executable: "/usr/bin/ssh".into(),
            environment: Vec::new(),
            config: Some("/tmp/c".into()),
            alias: "jump".into(),
            endpoint: "[::1]:5432".into(),
        };
        let args = bastion.arguments();
        assert_eq!(&args[args.len() - 6..], ["-F", "/tmp/c", "-W", "[::1]:5432", "--", "jump"]);
        assert!(args.contains(&"StrictHostKeyChecking=yes".to_owned()));
    }
}
