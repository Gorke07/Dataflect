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
    /// A hop presented a key that no known_hosts file the client reads has for that host, which the app may ask the
    /// user to approve. Reported only when the app asked for host key approval.
    HostKeyUnknown(&'static crate::ssh_host_key::HostKey),
    /// A hop presented a key while the client's files hold other keys for that host. Never approvable in the app.
    HostKeyChanged(&'static crate::ssh_host_key::HostKey),
    /// A password hop asked for its password again: the server refused the one sent. Only for password hops.
    AuthRejected(usize),
    /// A password hop asked a question other than its password, such as a one-time code. Only for password hops,
    /// and, with the question beside it, for a master start's interactive hops.
    InteractiveRequired(usize),
    /// The request named an SSH master (`source.ssh_master`) that is not running: the app must start it again.
    MasterUnavailable,
}

impl SshIssue {
    pub fn code(self) -> &'static str {
        match self {
            Self::InvalidAlias => "invalid_alias",
            Self::TlsRequired => "tls_required",
            Self::ClientUnavailable => "client_unavailable",
            Self::ConnectionFailed => "connection_failed",
            Self::HostKeyUnknown(_) => "host_key_unknown",
            Self::HostKeyChanged(_) => "host_key_changed",
            Self::AuthRejected(_) => "ssh_auth_rejected",
            Self::InteractiveRequired(_) => "ssh_interactive_required",
            Self::MasterUnavailable => "ssh_master_unavailable",
        }
    }

    /// The reply's error text (`sshIssue.Error`).
    pub fn text(self) -> &'static str {
        match self {
            Self::InvalidAlias => "Enter a valid OpenSSH host alias.",
            Self::TlsRequired => "An SSH bastion requires verified database TLS.",
            Self::ClientUnavailable => "The system OpenSSH client or selected configuration is unavailable.",
            Self::ConnectionFailed => "The SSH bastion could not connect to the database endpoint.",
            Self::HostKeyUnknown(_) => "An SSH host key is not trusted yet.",
            Self::HostKeyChanged(_) => "An SSH host key differs from the one on file.",
            Self::AuthRejected(_) => "The SSH server did not accept the password.",
            Self::InteractiveRequired(_) => "The SSH server asked for more than a password.",
            Self::MasterUnavailable => "The SSH connection that answered the server's questions is closed.",
        }
    }

    fn host_key(self) -> Option<&'static crate::ssh_host_key::HostKey> {
        match self {
            Self::HostKeyUnknown(key) | Self::HostKeyChanged(key) => Some(key),
            _ => None,
        }
    }

    /// The hop a password sign-in failed at: jump hosts from 0, the bastion last.
    fn hop(self) -> Option<usize> {
        match self {
            Self::AuthRejected(hop) | Self::InteractiveRequired(hop) => Some(hop),
            _ => None,
        }
    }
}

impl Serialize for SshIssue {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let host_key = self.host_key();
        let hop = self.hop();
        let mut issue = serializer.serialize_struct("sshIssue", 1 + usize::from(host_key.is_some()) + usize::from(hop.is_some()))?;
        issue.serialize_field("code", self.code())?;
        if let Some(host_key) = host_key {
            issue.serialize_field("host_key", host_key)?;
        }
        if let Some(hop) = hop {
            issue.serialize_field("hop", &hop)?;
        }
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

pub(crate) fn regular_file(path: impl AsRef<std::path::Path>) -> bool {
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file())
}

/// The most jump hosts a chain may name before its bastion.
pub const MAX_JUMPS: usize = 3;

/// The fixed OpenSSH options of every hop, in order. A jump chain fills in the `ProxyCommand` at its place.
const OPTIONS: [&str; 25] = [
    "IgnoreUnknown=KnownHostsCommand,ForkAfterAuthentication,StdinNull,ChannelTimeout",
    "BatchMode=yes",
    "PreferredAuthentications=publickey",
    "StrictHostKeyChecking=yes",
    "VerifyHostKeyDNS=no",
    NO_KNOWN_HOSTS_COMMAND,
    "UpdateHostKeys=no",
    "ControlMaster=no",
    "ControlPath=none",
    "ControlPersist=no",
    "ProxyJump=none",
    NO_PROXY_COMMAND,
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
];
const NO_PROXY_COMMAND: &str = "ProxyCommand=none";
/// The fixed options an SSH master (stage 2) changes: it is the master of its own control socket, and goes to the
/// background once signed in so it outlives this driver run.
const NO_CONTROL_MASTER: &str = "ControlMaster=no";
const NO_CONTROL_PATH: &str = "ControlPath=none";
const NO_FORK: &str = "ForkAfterAuthentication=no";
const NO_STDIN_NULL: &str = "StdinNull=no";
/// The proxy command of a master's mux client when that master is gone. OpenSSH falls back to a direct connection
/// when the control socket refuses (checked: a stale socket and `ControlMaster=no` signed straight in), which for an
/// inner hop would skip the hops before it; this command makes that fallback end at once, with no network at all.
pub(crate) const NO_FALLBACK: &str = "/usr/bin/false";
/// The two fixed options a password hop changes, and what it adds after the second one. Only a hop the request
/// names in `ssh_auth` gets these; every other hop's options stay as above, byte for byte.
const BATCH_MODE: &str = "BatchMode=yes";
const PUBLIC_KEY_ONLY: &str = "PreferredAuthentications=publickey";
const PASSWORD_BATCH_MODE: &str = "BatchMode=no";
/// Public keys stay first, so a key the server takes still wins without a prompt.
const PASSWORD_METHODS: &str = "PreferredAuthentications=publickey,keyboard-interactive,password";
/// Two prompts per method: a refused password shows as the hop asking again, which the driver never answers. With
/// one, a refused password on a password-only server looks like any other failure (checked with OpenSSH 10.3).
const PASSWORD_OPTIONS: [&str; 4] = ["PasswordAuthentication=yes", "KbdInteractiveAuthentication=yes", "NumberOfPasswordPrompts=2", "AddKeysToAgent=no"];
/// How an inner password chain's hops learn their number: OpenSSH puts `exec` before a proxy command, so a variable
/// assignment in front of it would be a command name, while `env` sets it (checked).
const ENV: &str = "/usr/bin/env";
/// Replaced, on every hop, by the report command when the app asked for host key approval.
const NO_KNOWN_HOSTS_COMMAND: &str = "KnownHostsCommand=none";

/// The variables that carry a jump chain's inner proxy commands: `DATAFLECT_SSH_PROXY_1` reaches the first jump
/// host's next hop, and so on.
const PROXY_ENV: &str = "DATAFLECT_SSH_PROXY_";

/// Whether `word` reads as itself in a POSIX shell command, without quoting.
pub(crate) fn shell_plain(word: &str) -> bool {
    !word.is_empty() && word.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'-' | b'=' | b',' | b':'))
}

/// A fixed option as a hop gets it: a password hop leaves batch mode and adds the password methods.
fn password_option(option: &'static str, password: bool) -> &'static str {
    match option {
        BATCH_MODE if password => PASSWORD_BATCH_MODE,
        PUBLIC_KEY_ONLY if password => PASSWORD_METHODS,
        _ => option,
    }
}

/// The system client with the environment every client of this driver gets, for commands that name no route: a
/// master sweep's `ssh -O exit`.
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) struct SystemClient {
    executable: std::path::PathBuf,
    environment: Vec<(&'static str, std::ffi::OsString)>,
}

#[cfg_attr(not(unix), allow(dead_code))]
impl SystemClient {
    pub(crate) fn find() -> Option<Self> {
        let (executable, environment) = system_open_ssh().filter(|(executable, _)| regular_file(executable))?;
        Some(Self { executable, environment })
    }

    pub(crate) fn client(&self) -> std::process::Command {
        let mut command = std::process::Command::new(&self.executable);
        command.env_clear().env("LC_ALL", "C").envs(self.environment.iter().map(|(name, value)| (*name, value)));
        command.current_dir(self.executable.parent().unwrap_or(std::path::Path::new("/")));
        command
    }
}

/// A checked bastion for one database endpoint (`sshBastion`), with the jump hosts before it.
#[derive(Debug, Clone)]
pub struct Bastion {
    executable: std::path::PathBuf,
    environment: Vec<(&'static str, std::ffi::OsString)>,
    config: Option<String>,
    alias: String,
    jumps: Vec<String>,
    endpoint: String,
    /// Host key approval, when the app named its own known_hosts file.
    capture: Option<Arc<crate::ssh_host_key::Capture>>,
    /// The hops that sign in with a password, when the request names any.
    auth: Option<Arc<crate::ssh_askpass::Auth>>,
    /// The control socket of the bastion's SSH master, when the request runs through one (`source.ssh_master`).
    master: Option<String>,
}

impl Bastion {
    /// The bastion a connection names, if any (`configuredSSHBastion`). Jump hosts need a bastion after them.
    pub fn configure(source: &Source) -> Result<Option<Self>, SshIssue> {
        Self::configure_with(source, &[], &[])
    }

    /// The bastion of a master start: as [`Bastion::configure`], with the hops that may be asked server questions
    /// and the app's answers to them.
    pub(crate) fn configure_with(
        source: &Source,
        interactive: &[crate::ssh_askpass::InteractiveHop],
        answers: &[crate::ssh_askpass::HopAnswer],
    ) -> Result<Option<Self>, SshIssue> {
        let jumps = &source.ssh_jumps;
        let Some(alias) = source.ssh_bastion.as_deref().filter(|alias| !alias.is_empty()) else {
            let other = !jumps.is_empty() || !source.ssh_auth.is_empty() || source.ssh_master.is_some() || !interactive.is_empty() || !answers.is_empty();
            return if other { Err(SshIssue::InvalidAlias) } else { Ok(None) };
        };
        if !valid_alias(alias)
            || jumps.len() > MAX_JUMPS
            || !jumps.iter().all(|jump| valid_alias(jump))
            || (source.engine != "postgres" && source.engine != "mysql")
        {
            return Err(SshIssue::InvalidAlias);
        }
        if source.local_plaintext == Some(true) {
            return Err(SshIssue::TlsRequired);
        }
        // Windows OpenSSH starts a ProxyCommand as a process of its own rather than through a shell, so the chain's
        // quoting and variable expansion below would not hold there, and nobody has run it on Windows yet.
        if !jumps.is_empty() && cfg!(windows) {
            return Err(SshIssue::ClientUnavailable);
        }
        let Some((executable, environment)) = system_open_ssh().filter(|(executable, _)| regular_file(executable)) else {
            return Err(SshIssue::ClientUnavailable);
        };
        // Each inner hop runs the same client by its absolute path, written into a shell command.
        if !jumps.is_empty() && !executable.to_str().is_some_and(|path| executable.is_absolute() && shell_plain(path)) {
            return Err(SshIssue::ClientUnavailable);
        }
        let config = std::env::var(CONFIG_ENV).ok().filter(|config| !config.is_empty());
        if let Some(config) = &config
            && (!std::path::Path::new(config).is_absolute() || !regular_file(config))
        {
            return Err(SshIssue::ClientUnavailable);
        }
        // `net.JoinHostPort`: an IPv6 address in brackets.
        let endpoint = if source.host.contains(':') { format!("[{}]:{}", source.host, source.port) } else { format!("{}:{}", source.host, source.port) };
        let capture = crate::ssh_host_key::Capture::configure(&executable)?;
        let aliases: Vec<String> = jumps.iter().chain([&alias.to_owned()]).cloned().collect();
        let auth = crate::ssh_askpass::Auth::configure_interactive(&source.ssh_auth, interactive, answers, &aliases, &executable)?;
        // Inner hops of a password chain are started through `env`, by its absolute path.
        if auth.is_some() && !jumps.is_empty() && !regular_file(ENV) {
            return Err(SshIssue::ClientUnavailable);
        }
        let master = source.ssh_master.as_ref().map(|binding| crate::ssh_master::control_path(binding, &aliases, config.as_deref())).transpose()?;
        // A run through a master never signs in itself: should the master go between the check and the connect,
        // OpenSSH's direct fallback stays in batch mode with public keys only, and no password leaves this driver.
        let auth = if master.is_some() { None } else { auth };
        Ok(Some(Self { executable, environment, config, alias: alias.to_owned(), jumps: jumps.clone(), endpoint, capture, auth, master }))
    }

    /// The route's aliases: the jump hosts in order, then the bastion.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn aliases(&self) -> Vec<String> {
        self.jumps.iter().chain([&self.alias]).cloned().collect()
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn config(&self) -> Option<&str> {
        self.config.as_deref()
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn executable(&self) -> &std::path::Path {
        &self.executable
    }

    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn auth(&self) -> Option<&Arc<crate::ssh_askpass::Auth>> {
        self.auth.as_ref()
    }

    /// A command for the system client with the environment every client of this driver gets.
    pub(crate) fn client(&self) -> std::process::Command {
        let mut command = std::process::Command::new(&self.executable);
        self.client_environment(&mut command);
        command.current_dir(self.executable.parent().unwrap_or(std::path::Path::new("/")));
        command
    }

    /// Hop `index`'s SSH master (stage 2): the hop's own fixed options, as a key-only, password or interactive hop
    /// of this route gets them, except that it masters `sockets[index]`, forks into the background once signed in
    /// and runs no command (`-N`). Hop 0 connects directly; a later hop's proxy command is a mux client of the
    /// master before it, so the hops in front are never signed in again. Its host key options are the plan's for
    /// this hop only: the mux clients in front exchange no keys.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn master_command(&self, index: usize, sockets: &[String], plan: Option<&crate::ssh_host_key::Plan>) -> std::process::Command {
        let aliases = self.aliases();
        let hop = plan.and_then(|plan| plan.hops.get(index));
        let prompts = self.password_hop(index);
        let mut args = Vec::new();
        for option in OPTIONS {
            args.push("-o".to_owned());
            args.push(match option {
                NO_PROXY_COMMAND if index > 0 => format!("ProxyCommand={}", self.mux_proxy(&aliases[index - 1], &sockets[index - 1])),
                NO_KNOWN_HOSTS_COMMAND => {
                    hop.and_then(|hop| hop.known_hosts_command.as_ref()).map_or_else(|| option.to_owned(), |command| format!("KnownHostsCommand={command}"))
                }
                NO_CONTROL_MASTER => "ControlMaster=yes".to_owned(),
                NO_CONTROL_PATH => format!("ControlPath={}", sockets[index]),
                NO_FORK => "ForkAfterAuthentication=yes".to_owned(),
                NO_STDIN_NULL => "StdinNull=yes".to_owned(),
                _ => password_option(option, prompts).to_owned(),
            });
            if prompts && option == PUBLIC_KEY_ONLY {
                args.extend(PASSWORD_OPTIONS.iter().flat_map(|option| ["-o".to_owned(), (*option).to_owned()]));
            }
            if option == NO_KNOWN_HOSTS_COMMAND
                && let Some(files) = hop.and_then(|hop| hop.user_known_hosts_files.as_ref())
            {
                args.extend(["-o".to_owned(), format!("UserKnownHostsFile={files}")]);
            }
        }
        if let Some(config) = &self.config {
            args.extend(["-F".to_owned(), config.clone()]);
        }
        args.extend(["-N".to_owned(), "--".to_owned(), aliases[index].clone()]);
        let mut command = self.client();
        command.args(args);
        if index > 0 {
            command.env("SHELL", "/bin/sh");
            if let Some(config) = &self.config {
                command.env(CONFIG_ENV, config);
            }
        }
        if let Some((name, value)) = plan.and_then(crate::ssh_host_key::Plan::environment) {
            command.env(name, value);
        }
        // The master keeps none of this driver's descriptors: it lives on after the driver has replied and exited.
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        command
    }

    /// The proxy command through hop `alias`'s master at `socket`: a mux client with the hop's key-only fixed options,
    /// which never signs in itself. Should that master be gone, OpenSSH's direct fallback runs [`NO_FALLBACK`].
    #[cfg_attr(not(unix), allow(dead_code))]
    fn mux_proxy(&self, alias: &str, socket: &str) -> String {
        let mut words = vec![self.executable.to_string_lossy().into_owned()];
        for option in OPTIONS {
            words.push("-o".to_owned());
            words.push(match option {
                NO_CONTROL_PATH => format!("ControlPath={socket}"),
                NO_PROXY_COMMAND => format!("ProxyCommand={NO_FALLBACK}"),
                _ => option.to_owned(),
            });
        }
        if self.config.is_some() {
            words.extend(["-F".to_owned(), format!("\"${CONFIG_ENV}\"")]);
        }
        words.extend(["-W".to_owned(), "'[%h]:%p'".to_owned(), "--".to_owned(), alias.to_owned()]);
        words.join(" ")
    }

    /// The OpenSSH arguments (`sshBastion.arguments`). Without jump hosts they are the Go driver's exactly.
    #[cfg(test)]
    fn arguments(&self) -> Vec<String> {
        self.arguments_with(None)
    }

    /// The arguments with a host key capture's options for the bastion: its report command in place of
    /// `KnownHostsCommand=none`, and its known_hosts files right after it. Without a plan, stage 1's exactly.
    fn arguments_with(&self, plan: Option<&crate::ssh_host_key::Plan>) -> Vec<String> {
        let proxy = self.proxy_commands_with(plan).pop().map_or_else(|| NO_PROXY_COMMAND.to_owned(), |command| format!("ProxyCommand={command}"));
        let hop = plan.and_then(|plan| plan.hops.get(self.jumps.len()));
        let password = self.password_hop(self.jumps.len());
        let mut args = Vec::new();
        for option in OPTIONS {
            args.push("-o".to_owned());
            args.push(match option {
                NO_PROXY_COMMAND => proxy.clone(),
                NO_KNOWN_HOSTS_COMMAND => {
                    hop.and_then(|hop| hop.known_hosts_command.as_ref()).map_or_else(|| option.to_owned(), |command| format!("KnownHostsCommand={command}"))
                }
                // Through a master the outer client is its mux client: every other option stays as it was, so
                // should the master go between the check and the connect, the fallback is this route's own chain.
                NO_CONTROL_PATH if let Some(socket) = &self.master => format!("ControlPath={socket}"),
                _ => password_option(option, password).to_owned(),
            });
            if password && option == PUBLIC_KEY_ONLY {
                args.extend(PASSWORD_OPTIONS.iter().flat_map(|option| ["-o".to_owned(), (*option).to_owned()]));
            }
            if option == NO_KNOWN_HOSTS_COMMAND
                && let Some(files) = hop.and_then(|hop| hop.user_known_hosts_files.as_ref())
            {
                args.extend(["-o".to_owned(), format!("UserKnownHostsFile={files}")]);
            }
        }
        if let Some(config) = &self.config {
            args.push("-F".to_owned());
            args.push(config.clone());
        }
        args.extend(["-W".to_owned(), self.endpoint.clone(), "--".to_owned(), self.alias.clone()]);
        args
    }

    /// The proxy command of each hop after the first jump host, innermost first: entry `k` runs `ssh -W` through
    /// jump host `k + 1` to the host and port of the hop after it, and the last entry is the bastion's.
    ///
    /// OpenSSH's own `ProxyJump` starts these inner clients without our command line options (checked: a jump alias
    /// whose configuration says `StrictHostKeyChecking accept-new` silently trusted a new key), so every hop gets the
    /// same fixed options here. OpenSSH runs a proxy command through `$SHELL -c` after replacing its `%` tokens, and
    /// checks the quotes of every `-o` value with rules that differ from the shell's, so a deeper proxy command
    /// cannot be nested in quotes (checked: two levels with a quote in the configuration path end in "invalid
    /// quotes"). Instead the configuration path and each deeper command travel in environment variables, which the
    /// shell expands as one word inside double quotes and OpenSSH never expands. The only `%` tokens are each
    /// level's own `%h` and `%p`; everything else is plain words (aliases, fixed options, the client's path).
    #[cfg(test)]
    fn proxy_commands(&self) -> Vec<String> {
        self.proxy_commands_with(None)
    }

    /// The proxy commands with a host key capture's options for each jump host. Their values hold spaces, quotes and
    /// `%` tokens that the outer client must not expand as its own `ProxyCommand` tokens, so they travel in
    /// environment variables too, one per hop.
    fn proxy_commands_with(&self, plan: Option<&crate::ssh_host_key::Plan>) -> Vec<String> {
        use crate::ssh_host_key::{COMMAND_ENV, FILES_ENV};
        let executable = self.executable.to_string_lossy();
        self.jumps
            .iter()
            .enumerate()
            .map(|(index, jump)| {
                let proxy = if index == 0 { NO_PROXY_COMMAND.to_owned() } else { format!("\"ProxyCommand=${PROXY_ENV}{index}\"") };
                let hop = plan.and_then(|plan| plan.hops.get(index));
                let password = self.password_hop(index);
                // In a password chain every hop states its own number: each inner client inherits the outer one's.
                let mut words = if self.auth.is_some() {
                    vec![ENV.to_owned(), format!("{}={index}", crate::ssh_askpass::HOP_ENV), executable.to_string()]
                } else {
                    vec![executable.to_string()]
                };
                for option in OPTIONS {
                    words.push("-o".to_owned());
                    words.push(match option {
                        NO_PROXY_COMMAND => proxy.clone(),
                        NO_KNOWN_HOSTS_COMMAND if hop.is_some_and(|hop| hop.known_hosts_command.is_some()) => {
                            format!("\"KnownHostsCommand=${COMMAND_ENV}{index}\"")
                        }
                        _ => password_option(option, password).to_owned(),
                    });
                    if password && option == PUBLIC_KEY_ONLY {
                        words.extend(PASSWORD_OPTIONS.iter().flat_map(|option| ["-o".to_owned(), (*option).to_owned()]));
                    }
                    if option == NO_KNOWN_HOSTS_COMMAND && hop.is_some_and(|hop| hop.user_known_hosts_files.is_some()) {
                        words.extend(["-o".to_owned(), format!("\"UserKnownHostsFile=${FILES_ENV}{index}\"")]);
                    }
                }
                if self.config.is_some() {
                    words.extend(["-F".to_owned(), format!("\"${CONFIG_ENV}\"")]);
                }
                // As OpenSSH's own ProxyJump: brackets for an IPv6 host, quoted so the shell never globs them.
                words.extend(["-W".to_owned(), "'[%h]:%p'".to_owned(), "--".to_owned(), jump.clone()]);
                words.join(" ")
            })
            .collect()
    }

    /// The variables a jump chain adds to the cleared environment: the shell OpenSSH runs proxy commands with, the
    /// configuration path, and every proxy command but the bastion's, which is on the command line. Each inner
    /// client inherits them.
    #[cfg(test)]
    fn chain_environment(&self) -> Vec<(String, String)> {
        self.chain_environment_with(None)
    }

    /// The chain's variables with a host key capture's: the record directory for the report command, and each jump
    /// host's report command and known_hosts files.
    fn chain_environment_with(&self, plan: Option<&crate::ssh_host_key::Plan>) -> Vec<(String, String)> {
        use crate::ssh_host_key::{COMMAND_ENV, FILES_ENV};
        let mut environment = Vec::new();
        if !self.jumps.is_empty() {
            environment.push(("SHELL".to_owned(), "/bin/sh".to_owned()));
            if let Some(config) = &self.config {
                environment.push((CONFIG_ENV.to_owned(), config.clone()));
            }
            let mut commands = self.proxy_commands_with(plan);
            commands.pop();
            environment.extend(commands.into_iter().enumerate().map(|(index, command)| (format!("{PROXY_ENV}{}", index + 1), command)));
        }
        let Some(plan) = plan else { return environment };
        environment.extend(plan.environment());
        for (index, hop) in plan.hops.iter().enumerate().take(self.jumps.len()) {
            if let Some(command) = &hop.known_hosts_command {
                environment.push((format!("{COMMAND_ENV}{index}"), command.clone()));
            }
            if let Some(files) = &hop.user_known_hosts_files {
                environment.push((format!("{FILES_ENV}{index}"), files.clone()));
            }
        }
        environment
    }

    /// Whether hop `index` (jump hosts from 0, the bastion last) leaves batch mode for askpass: it signs in with a
    /// password, or, while its master starts, may be asked a server question.
    fn password_hop(&self, index: usize) -> bool {
        self.auth.as_ref().is_some_and(|auth| auth.prompts(index))
    }

    /// The client's environment: cleared but for the locale, the platform's own variables and the agent.
    fn client_environment(&self, command: &mut std::process::Command) {
        command.env_clear().env("LC_ALL", "C").envs(self.environment.iter().map(|(name, value)| (*name, value)));
        if let Some(agent) = std::env::var_os("SSH_AUTH_SOCK").filter(|agent| std::path::Path::new(agent).is_absolute()) {
            command.env("SSH_AUTH_SOCK", agent);
        }
    }

    /// The host key capture of one forwarding: every hop's settings as `ssh -G` resolves them with the same
    /// configuration and fixed options, read once per bastion.
    pub(crate) fn plan(&self) -> Option<crate::ssh_host_key::Plan> {
        let capture = self.capture.as_ref()?;
        let aliases: Vec<String> = self.jumps.iter().chain([&self.alias]).cloned().collect();
        Some(capture.plan(&aliases, |alias| {
            let mut command = std::process::Command::new(&self.executable);
            self.client_environment(&mut command);
            command.current_dir(self.executable.parent().unwrap_or(std::path::Path::new("/"))).arg("-G");
            for option in OPTIONS {
                command.args(["-o", option]);
            }
            if let Some(config) = &self.config {
                command.args(["-F", config]);
            }
            command.args(["--", alias]);
            command
        }))
    }

    /// The outer client as `dial` starts it, before any askpass variable: the argv and environment a key-only route
    /// has always had.
    fn client_command(&self, plan: Option<&crate::ssh_host_key::Plan>) -> std::process::Command {
        let mut client = std::process::Command::new(&self.executable);
        self.client_environment(&mut client);
        client
            .args(self.arguments_with(plan))
            .current_dir(self.executable.parent().unwrap_or(std::path::Path::new("/")))
            .envs(self.chain_environment_with(plan))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        client
    }

    /// Start one forwarding (`sshBastion.dial`). Its stderr is dropped: aliases, host keys and OpenSSH errors never
    /// reach the reply.
    pub fn dial(&self) -> Result<Forward, SshIssue> {
        // A dead master would make OpenSSH sign in directly, which for an interactive hop can only fail, and
        // misleadingly: the app is told the master is gone, so it can start it again.
        if let Some(socket) = &self.master
            && !crate::ssh_master::live(self, socket)
        {
            return Err(SshIssue::MasterUnavailable);
        }
        let plan = self.plan();
        let mut command = Command::from(self.client_command(plan.as_ref()));
        command.kill_on_drop(true);
        #[cfg(windows)]
        {
            // `startSSHProcess`: join the kill-on-close job before any child starts, and open no console window.
            crate::win::contain_process_tree().map_err(|_| SshIssue::ClientUnavailable)?;
            command.creation_flags(crate::win::CREATE_NO_WINDOW);
        }
        // A chain runs in a group of its own whose watchdog exists before any client does. So does a password
        // sign-in, even through a bastion alone: the group is how its askpass calls are told apart from any other
        // process, and how the driver ends the client the moment a prompt must not be answered.
        #[cfg(unix)]
        let group = if self.jumps.is_empty() && self.auth.is_none() {
            None
        } else {
            let group = ChainGroup::start().map_err(|_| SshIssue::ClientUnavailable)?;
            command.process_group(group.id().ok_or(SshIssue::ClientUnavailable)?);
            Some(group)
        };
        #[cfg(unix)]
        let broker = match (&self.auth, &group) {
            (Some(auth), Some(group)) => {
                let broker =
                    crate::ssh_askpass::Broker::start(auth.clone(), group.id().ok_or(SshIssue::ClientUnavailable)?).map_err(|_| SshIssue::ClientUnavailable)?;
                command
                    .env("SSH_ASKPASS", auth.askpass())
                    .env("SSH_ASKPASS_REQUIRE", "force")
                    .env(crate::ssh_askpass::SOCKET_ENV, broker.socket())
                    .env(crate::ssh_askpass::HOP_ENV, self.jumps.len().to_string());
                Some(broker)
            }
            _ => None,
        };
        let mut child = command.spawn().map_err(|_| SshIssue::ClientUnavailable)?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else { return Err(SshIssue::ClientUnavailable) };
        Ok(Forward {
            child,
            stdin,
            stdout,
            #[cfg(unix)]
            group,
            state: Arc::new(ForwardState {
                run: plan.and_then(|plan| plan.run),
                #[cfg(unix)]
                askpass: broker.as_ref().map(crate::ssh_askpass::Broker::shared),
                ..ForwardState::default()
            }),
            #[cfg(unix)]
            broker,
        })
    }
}

/// A jump chain's own process group, led by a watchdog shell that kills the group once the driver's end of its
/// standard input closes: when the forwarding is dropped, and also when the driver dies without dropping anything.
///
/// The inner clients of a chain are children of children of the outer client. Killing only the outer one, or the
/// outer one exiting by itself (its own connect timeout), left an inner hop that was still exchanging keys, or a `-W`
/// forwarding whose far side never closed, running for its own timeouts: 20 to 35 seconds measured, and up to the
/// two minutes of `ChannelTimeout` for an idle forwarding. A process
/// group is the one handle that still reaches such a hop after its parent is gone. The chain cannot stay in the
/// driver's group, which the app kills to stop a driver: hence the watchdog, so that kill still takes the chain down.
#[cfg(unix)]
struct ChainGroup {
    watchdog: Child,
    /// The driver's end of the watchdog's standard input: closing it, or the driver's death, ends the group.
    lifeline: Option<ChildStdin>,
}

#[cfg(unix)]
impl ChainGroup {
    fn start() -> std::io::Result<Self> {
        // `$$` is the shell itself, the group's leader. `read` returns at end of input, then the group goes.
        let mut watchdog = Command::new("/bin/sh")
            .args(["-c", "read -r line; kill -s KILL -- -$$"])
            .current_dir("/")
            .env_clear()
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        let lifeline = watchdog.stdin.take().ok_or(std::io::ErrorKind::BrokenPipe)?;
        Ok(Self { watchdog, lifeline: Some(lifeline) })
    }

    /// The group's ID: the watchdog's PID, reserved for as long as this handle has not reaped it.
    fn id(&self) -> Option<libc::pid_t> {
        self.watchdog.id().and_then(|pid| libc::pid_t::try_from(pid).ok())
    }

    fn kill(&self) {
        if let Some(group) = self.id() {
            // SAFETY: killpg only signals; the group is this handle's, whose leader is not reaped yet.
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
    }
}

#[cfg(unix)]
impl Drop for ChainGroup {
    fn drop(&mut self) {
        self.kill();
    }
}

/// What a forwarding saw: whether any byte came back, and whether it ended before one did.
#[derive(Debug, Default)]
pub struct ForwardState {
    received: AtomicBool,
    no_forward: AtomicBool,
    /// The forwarding's host key records, kept until the failure is classified.
    run: Option<Arc<crate::ssh_host_key::Run>>,
    /// What the askpass calls of a password sign-in decided.
    #[cfg(unix)]
    askpass: Option<Arc<crate::ssh_askpass::Shared>>,
}

impl ForwardState {
    /// Whether the forwarding ended before the database sent anything (`sshDialObservation.noForward`): the bastion
    /// refused the host key, the login or the forwarding.
    pub fn failed_before_database(&self) -> bool {
        self.no_forward.load(Ordering::SeqCst)
    }

    /// The issue of a forwarding that failed before the database answered: a host key the app can show when the
    /// records tell one hop's key was refused, and the generic failure otherwise. This runs `ssh-keygen` and blocks
    /// briefly, on a path that has already failed.
    pub fn failure(&self) -> SshIssue {
        // A password verdict comes first: the driver itself ended the chain for it, so the host key records of the
        // hops after it say nothing.
        #[cfg(unix)]
        if let Some(verdict) = self.askpass.as_ref().and_then(|askpass| askpass.verdict()) {
            use crate::ssh_askpass::Verdict;
            return match verdict {
                Verdict::Rejected(hop) => SshIssue::AuthRejected(hop),
                Verdict::Interactive(hop) => SshIssue::InteractiveRequired(hop),
                Verdict::Refused => SshIssue::ConnectionFailed,
            };
        }
        self.run.as_ref().map_or(SshIssue::ConnectionFailed, |run| run.classify())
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
    /// A jump chain's process group, killed with the forwarding.
    #[cfg(unix)]
    group: Option<ChainGroup>,
    state: Arc<ForwardState>,
    /// A password sign-in's askpass socket; dropped before the group so it never signals a reaped group.
    #[cfg(unix)]
    broker: Option<crate::ssh_askpass::Broker>,
}

impl Forward {
    pub fn state(&self) -> Arc<ForwardState> {
        self.state.clone()
    }
}

impl Drop for Forward {
    fn drop(&mut self) {
        #[cfg(unix)]
        drop(self.broker.take());
        #[cfg(unix)]
        if let Some(group) = &self.group {
            group.kill();
        }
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

    fn bastion(config: Option<&str>, jumps: &[&str]) -> Bastion {
        Bastion {
            executable: "/usr/bin/ssh".into(),
            environment: Vec::new(),
            config: config.map(str::to_owned),
            alias: "edge".into(),
            jumps: jumps.iter().map(|jump| (*jump).to_owned()).collect(),
            endpoint: "[::1]:5432".into(),
            capture: None,
            auth: None,
            master: None,
        }
    }

    /// The fixed options before and after the `ProxyCommand` one, as one shell command writes them.
    const BEFORE: &str = "-o IgnoreUnknown=KnownHostsCommand,ForkAfterAuthentication,StdinNull,ChannelTimeout -o BatchMode=yes \
        -o PreferredAuthentications=publickey -o StrictHostKeyChecking=yes -o VerifyHostKeyDNS=no -o KnownHostsCommand=none \
        -o UpdateHostKeys=no -o ControlMaster=no -o ControlPath=none -o ControlPersist=no -o ProxyJump=none";
    const AFTER: &str = "-o PermitLocalCommand=no -o ForwardAgent=no -o ForwardX11=no -o ForkAfterAuthentication=no -o StdinNull=no \
        -o RequestTTY=no -o ExitOnForwardFailure=yes -o ClearAllForwardings=yes -o ConnectionAttempts=1 -o ConnectTimeout=5 \
        -o ServerAliveInterval=10 -o ServerAliveCountMax=2 -o ChannelTimeout=direct-tcpip=120s";

    /// Without jump hosts the command line is the one the driver ran before chains existed, word for word, and the
    /// environment gains nothing.
    #[test]
    fn arguments_end_with_the_forwarding() {
        let args = bastion(Some("/tmp/c"), &[]).arguments();
        let want = format!("{BEFORE} -o ProxyCommand=none {AFTER} -F /tmp/c -W [::1]:5432 -- edge");
        assert_eq!(args, want.split(' ').collect::<Vec<_>>());
        assert!(bastion(Some("/tmp/c"), &[]).chain_environment().is_empty());
        let args = bastion(None, &[]).arguments();
        assert_eq!(&args[args.len() - 4..], ["-W", "[::1]:5432", "--", "edge"]);
    }

    #[test]
    fn chains_pass_every_hop_the_fixed_options() {
        let first = |config: &str| format!("/usr/bin/ssh {BEFORE} -o ProxyCommand=none {AFTER}{config} -W '[%h]:%p' -- a");
        let later = |index: usize, config: &str, jump: &str| {
            format!("/usr/bin/ssh {BEFORE} -o \"ProxyCommand=$DATAFLECT_SSH_PROXY_{index}\" {AFTER}{config} -W '[%h]:%p' -- {jump}")
        };
        for config in [None, Some("/etc/ssh config")] {
            let flag = if config.is_some() { " -F \"$DATAFLECT_SSH_CONFIG\"" } else { "" };
            let base = |extra: Vec<(String, String)>| {
                let mut environment = vec![("SHELL".to_owned(), "/bin/sh".to_owned())];
                if let Some(config) = config {
                    environment.push(("DATAFLECT_SSH_CONFIG".to_owned(), config.to_owned()));
                }
                environment.extend(extra);
                environment
            };
            let one = bastion(config, &["a"]);
            assert_eq!(one.proxy_commands(), [first(flag)]);
            assert_eq!(one.chain_environment(), base(Vec::new()));
            let two = bastion(config, &["a", "b"]);
            assert_eq!(two.proxy_commands(), [first(flag), later(1, flag, "b")]);
            assert_eq!(two.chain_environment(), base(vec![("DATAFLECT_SSH_PROXY_1".to_owned(), first(flag))]));
            let three = bastion(config, &["a", "b", "c"]);
            assert_eq!(three.proxy_commands(), [first(flag), later(1, flag, "b"), later(2, flag, "c")]);
            assert_eq!(
                three.chain_environment(),
                base(vec![("DATAFLECT_SSH_PROXY_1".to_owned(), first(flag)), ("DATAFLECT_SSH_PROXY_2".to_owned(), later(1, flag, "b"))])
            );
            // The bastion's own command line: the last proxy command in place of `ProxyCommand=none`, and the
            // configuration file as before.
            let args = three.arguments();
            let proxy = args.iter().position(|arg| arg.starts_with("ProxyCommand=")).unwrap();
            assert_eq!(args[proxy], format!("ProxyCommand={}", later(2, flag, "c")));
            assert_eq!(args[proxy - 1], "-o");
            let mut plain = bastion(config, &[]).arguments();
            plain[proxy] = args[proxy].clone();
            assert_eq!(args, plain);
        }
    }

    /// What `/bin/sh` makes of one hop's proxy command after OpenSSH replaced its `%h` and `%p`: the words its
    /// client gets.
    fn shell_words(command: &str, environment: &[(String, String)]) -> Vec<String> {
        let command = command.replace("%h", "2001:db8::1").replace("%p", "22");
        let script = format!("set -- {}; printf '%s\\0' \"$@\"", command.strip_prefix("/usr/bin/ssh ").unwrap());
        let output = std::process::Command::new("/bin/sh").arg("-c").arg(script).env_clear().envs(environment.iter().cloned()).output().unwrap();
        assert!(output.status.success());
        let words = String::from_utf8(output.stdout).unwrap();
        words.strip_suffix('\0').unwrap().split('\0').map(str::to_owned).collect()
    }

    /// The shell hands each inner client its options as single words: the configuration path and the deeper proxy
    /// command arrive intact whatever they hold, and nothing is globbed or expanded twice.
    #[cfg(unix)]
    #[test]
    fn the_shell_passes_each_hop_its_words() {
        let config = "/tmp/odd 'dir\" $HOME `x` %h #1/*/config";
        let chain = bastion(Some(config), &["a", "b", "c"]);
        let commands = chain.proxy_commands();
        let environment = chain.chain_environment();
        for (index, command) in commands.iter().enumerate() {
            let words = shell_words(command, &environment);
            let jump = ["a", "b", "c"][index];
            assert_eq!(&words[words.len() - 6..], ["-F", config, "-W", "[2001:db8::1]:22", "--", jump]);
            let proxy = words.iter().find(|word| word.starts_with("ProxyCommand=")).unwrap();
            let want = if index == 0 { "ProxyCommand=none".to_owned() } else { format!("ProxyCommand={}", commands[index - 1]) };
            assert_eq!(*proxy, want);
            // Two words per fixed option, then -F, the path, -W, the target, -- and the alias.
            assert_eq!(words.len(), OPTIONS.len() * 2 + 6);
        }
    }

    /// With host key approval every hop gets the report command in place of `KnownHostsCommand=none` and, when its
    /// files could be restated, its known_hosts files right after it: on the bastion's own command line, and through
    /// variables for each jump host, whose values reach the hop's client as single words, untouched by the shell and
    /// by the outer client's `%` expansion.
    #[cfg(unix)]
    #[test]
    fn host_key_capture_reaches_every_hop() {
        use crate::ssh_host_key::{HopOptions, Plan};
        let command = |hop: usize| format!("\"/Apps/My Data%flect/driver\" --ssh-known-hosts-report {hop} %I %H %t %K %f");
        let files = |hop: usize| format!("\"/home/me/.ssh/known_hosts\" \"/x/a%%b {hop}\" \"/state dir/ssh_known_hosts\"");
        let plan = Plan {
            hops: vec![
                HopOptions { known_hosts_command: Some(command(0)), user_known_hosts_files: Some(files(0)) },
                HopOptions { known_hosts_command: Some(command(1)), user_known_hosts_files: None },
                HopOptions { known_hosts_command: None, user_known_hosts_files: Some(files(2)) },
            ],
            run: None,
        };
        let chain = bastion(Some("/etc/ssh config"), &["a", "b"]);
        // The bastion: no report command here, its files after `KnownHostsCommand=none`; nothing else changes.
        let args = chain.arguments_with(Some(&plan));
        let at = args.iter().position(|arg| arg == "KnownHostsCommand=none").unwrap();
        assert_eq!(args[at + 1..at + 3], ["-o".to_owned(), format!("UserKnownHostsFile={}", files(2))]);
        let mut without = args.clone();
        without.drain(at + 1..at + 3);
        let proxy = without.iter().position(|arg| arg.starts_with("ProxyCommand=")).unwrap();
        let mut plain = chain.arguments();
        plain[proxy] = without[proxy].clone();
        assert_eq!(without, plain);
        let environment = chain.chain_environment_with(Some(&plan));
        let value = |name: &str| environment.iter().find(|(key, _)| key == name).map(|(_, value)| value.clone());
        assert_eq!(value("DATAFLECT_SSH_KNOWN_HOSTS_COMMAND_0"), Some(command(0)));
        assert_eq!(value("DATAFLECT_SSH_KNOWN_HOSTS_FILES_0"), Some(files(0)));
        assert_eq!(value("DATAFLECT_SSH_KNOWN_HOSTS_COMMAND_1"), Some(command(1)));
        assert_eq!(value("DATAFLECT_SSH_KNOWN_HOSTS_FILES_1"), None);
        assert_eq!(value("DATAFLECT_SSH_KNOWN_HOSTS_COMMAND_2"), None, "the bastion's values are on its command line");
        assert_eq!(value("DATAFLECT_SSH_KNOWN_HOSTS_FILES_2"), None);
        let commands = chain.proxy_commands_with(Some(&plan));
        for (index, command_line) in commands.iter().enumerate() {
            assert!(!command_line.replace("'[%h]:%p'", "").contains('%'), "only the hop's own tokens: {command_line}");
            let words = shell_words(command_line, &environment);
            let at = words.iter().position(|word| word.starts_with("KnownHostsCommand=")).unwrap();
            assert_eq!(words[at], format!("KnownHostsCommand={}", command(index)));
            if index == 0 {
                assert_eq!(words[at + 1..at + 3], ["-o".to_owned(), format!("UserKnownHostsFile={}", files(0))]);
            } else {
                assert_eq!(words[at + 1], "-o");
                assert_eq!(words[at + 2], "UpdateHostKeys=no");
            }
            assert_eq!(&words[words.len() - 6..], ["-F", "/etc/ssh config", "-W", "[2001:db8::1]:22", "--", ["a", "b"][index]]);
        }
        // Without a plan nothing changes, and a chain without jump hosts adds only the plan's own variable.
        assert_eq!(chain.arguments_with(None), chain.arguments());
        assert_eq!(chain.chain_environment_with(None), chain.chain_environment());
        assert!(bastion(None, &[]).chain_environment_with(Some(&plan)).is_empty());
    }

    /// A password hop leaves batch mode and adds the password methods right after `PreferredAuthentications`, and only
    /// that hop: in a password chain every inner hop also states its number through `env`, and nothing else changes.
    #[cfg(unix)]
    /// A key-only route starts its client exactly as before password hops existed: the same argv, and an environment
    /// of only the locale, the platform's variables, the agent and the chain's proxy commands. No askpass variable and
    /// no `DISPLAY` reach it, and its proxy commands have no `/usr/bin/env` prefix.
    #[test]
    fn key_only_routes_keep_their_client_command() {
        for route in [bastion(Some("/tmp/c"), &[]), bastion(None, &["a"]), bastion(Some("/etc/ssh config"), &["a", "b", "c"])] {
            assert!(route.auth.is_none());
            let command = route.client_command(None);
            let args: Vec<String> = command.get_args().map(|arg| arg.to_str().unwrap().to_owned()).collect();
            assert_eq!(args, route.arguments());
            let names: Vec<String> = command.get_envs().map(|(name, _)| name.to_str().unwrap().to_owned()).collect();
            let chain: Vec<String> = route.chain_environment().into_iter().map(|(name, _)| name).collect();
            for name in &names {
                let expected =
                    name == "LC_ALL" || name == "SSH_AUTH_SOCK" || route.environment.iter().any(|(platform, _)| platform == name) || chain.contains(name);
                assert!(expected, "unexpected variable {name}");
                assert!(!name.contains("ASKPASS") && name != "DISPLAY", "{name}");
            }
            assert!(route.proxy_commands().iter().all(|command| !command.starts_with(ENV)), "{:?}", route.proxy_commands());
        }
    }

    #[test]
    fn password_hops_change_only_their_own_options() {
        let password = [
            "-o",
            "BatchMode=no",
            "-o",
            "PreferredAuthentications=publickey,keyboard-interactive,password",
            "-o",
            "PasswordAuthentication=yes",
            "-o",
            "KbdInteractiveAuthentication=yes",
            "-o",
            "NumberOfPasswordPrompts=2",
            "-o",
            "AddKeysToAgent=no",
        ];
        // The key-only words of a hop, with the password words put in their place.
        let as_password = |words: &[String]| {
            let at = words.iter().position(|word| word == "BatchMode=yes").unwrap();
            assert_eq!(words[at + 2], "PreferredAuthentications=publickey");
            let mut changed = words.to_vec();
            changed.splice(at - 1..at + 3, password.iter().map(|word| (*word).to_owned()));
            changed
        };
        // The bastion alone.
        let mut alone = bastion(Some("/tmp/c"), &[]);
        let plain = alone.arguments();
        alone.auth = Some(crate::ssh_askpass::Auth::for_test(&[Some("p")]));
        assert_eq!(alone.arguments(), as_password(&plain));
        assert!(alone.chain_environment().is_empty());
        // Hop 0 and the bastion with passwords, hop 1 with keys only.
        let mut chain = bastion(Some("/etc/ssh config"), &["a", "b"]);
        let plain_commands = chain.proxy_commands();
        let plain_args = chain.arguments();
        chain.auth = Some(crate::ssh_askpass::Auth::for_test(&[Some("p"), None, Some("q")]));
        let commands = chain.proxy_commands();
        let words = |command: &str| command.split(' ').map(str::to_owned).collect::<Vec<_>>();
        let prefixed = |index: usize, command: &str| format!("/usr/bin/env DATAFLECT_SSH_ASKPASS_HOP={index} {command}");
        assert_eq!(words(&commands[0]), as_password(&words(&prefixed(0, &plain_commands[0]))));
        assert_eq!(commands[1], prefixed(1, &plain_commands[1]));
        let args = chain.arguments();
        let proxy = args.iter().position(|arg| arg.starts_with("ProxyCommand=")).unwrap();
        assert_eq!(args[proxy], format!("ProxyCommand={}", commands[1]));
        let mut expected = as_password(&plain_args);
        let plain_proxy = expected.iter().position(|arg| arg.starts_with("ProxyCommand=")).unwrap();
        expected[plain_proxy] = args[proxy].clone();
        assert_eq!(args, expected);
        // The inner commands travel as before; the first one now names its hop.
        let environment = chain.chain_environment();
        assert_eq!(environment.iter().find(|(name, _)| name == "DATAFLECT_SSH_PROXY_1").map(|(_, value)| value.as_str()), Some(commands[0].as_str()));
        // The shell gives each hop's client its number as a variable and the options as single words.
        for (index, command) in commands.iter().enumerate() {
            let script = format!("set -- {}; printf '%s\\0' \"$@\"", command.replace("%h", "h").replace("%p", "22"));
            let output = std::process::Command::new("/bin/sh").arg("-c").arg(script).env_clear().envs(environment.iter().cloned()).output().unwrap();
            let words: Vec<String> = String::from_utf8(output.stdout).unwrap().trim_end_matches('\0').split('\0').map(str::to_owned).collect();
            assert_eq!(words[..3], ["/usr/bin/env".to_owned(), format!("DATAFLECT_SSH_ASKPASS_HOP={index}"), "/usr/bin/ssh".to_owned()]);
            assert_eq!(words.contains(&"BatchMode=no".to_owned()), index == 0);
            assert_eq!(words.contains(&"BatchMode=yes".to_owned()), index == 1);
            assert_eq!(&words[words.len() - 6..], ["-F", "/etc/ssh config", "-W", "[h]:22", "--", ["a", "b"][index]]);
        }
        for option in PASSWORD_OPTIONS.iter().chain([&PASSWORD_BATCH_MODE, &PASSWORD_METHODS, &ENV]) {
            assert!(shell_plain(option) && !option.contains('%'), "{option}");
        }
    }

    /// Through an SSH master a run's outer client differs from today's in one word: `ControlPath` names the
    /// bastion's master socket. Everything else, the proxy commands and the environment included, stays, so a master
    /// that went away falls back to the route's own chain under the same options.
    #[test]
    fn runs_through_a_master_change_only_the_control_path() {
        let socket = "/tmp/dfm/0123456789abcdef01234567-2";
        for (config, jumps) in [(Some("/tmp/c"), vec![]), (None, vec!["a"]), (Some("/etc/ssh config"), vec!["a", "b"])] {
            let plain = bastion(config, &jumps);
            let mut through = bastion(config, &jumps);
            through.master = Some(socket.to_owned());
            let mut expected = plain.arguments();
            let at = expected.iter().position(|arg| arg == "ControlPath=none").unwrap();
            expected[at] = format!("ControlPath={socket}");
            assert_eq!(through.arguments(), expected);
            assert_eq!(through.proxy_commands(), plain.proxy_commands());
            assert_eq!(through.chain_environment(), plain.chain_environment());
            assert!(through.arguments().contains(&"ControlMaster=no".to_owned()) && through.arguments().contains(&"ControlPersist=no".to_owned()));
        }
        // Passwords in the same request are checked but never used through a master: every hop keeps batch mode.
        if cfg!(any(target_os = "macos", target_os = "linux")) && std::path::Path::new("/usr/bin/ssh").is_file() {
            let dir = tempfile::Builder::new().prefix("dfm").tempdir_in("/tmp").unwrap();
            std::fs::set_permissions(dir.path(), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
            let route = serde_json::json!({"ssh_bastion": "edge", "ssh_jumps": ["a"], "ssh_auth": [{"hop": 1, "alias": "edge", "password": "p"}],
                "ssh_master": {"dir": dir.path().to_str().unwrap(), "id": "0123456789abcdef0123456789abcdef"}});
            let through = Bastion::configure(&source(route.clone())).unwrap().unwrap();
            assert!(through.auth.is_none() && through.master.is_some());
            assert!(!through.arguments().contains(&"BatchMode=no".to_owned()));
            let mut wrong = route;
            wrong["ssh_auth"][0]["alias"] = serde_json::json!("other");
            assert_eq!(Bastion::configure(&source(wrong)).err(), Some(SshIssue::InvalidAlias));
        }
    }

    /// Each hop's master: its own options as the route's hop with `ControlMaster=yes`, its socket, a fork into the
    /// background once signed in, stdin from nowhere and no command; hop 0 connects directly, every later hop through
    /// a mux client of the master before it whose fallback goes nowhere. An interactive hop leaves batch mode as a
    /// password hop does; key-only hops keep it.
    #[cfg(unix)]
    #[test]
    fn masters_differ_from_their_hop_only_where_a_master_must() {
        let sockets: Vec<String> = (0..3).map(|hop| format!("/tmp/dfm/0123456789abcdef01234567-{hop}")).collect();
        let mut chain = bastion(Some("/etc/ssh config"), &["a", "b"]);
        chain.auth = Some(crate::ssh_askpass::Auth::interactive_for_test(&[true, false, false]));
        let args = |hop: usize| chain.master_command(hop, &sockets, None).get_args().map(|arg| arg.to_str().unwrap().to_owned()).collect::<Vec<_>>();
        let plain = bastion(Some("/etc/ssh config"), &[]).arguments();
        // The words a key-only hop would get, changed as a master: the plain bastion's argv up to the forwarding.
        let as_master = |words: &[String], hop: usize, alias: &str| {
            let mut words: Vec<String> = words[..words.len() - 4].to_vec();
            for word in &mut words {
                *word = match word.as_str() {
                    "ControlMaster=no" => "ControlMaster=yes".to_owned(),
                    "ControlPath=none" => format!("ControlPath={}", sockets[hop]),
                    "ForkAfterAuthentication=no" => "ForkAfterAuthentication=yes".to_owned(),
                    "StdinNull=no" => "StdinNull=yes".to_owned(),
                    _ => word.clone(),
                };
            }
            words.extend(["-N".to_owned(), "--".to_owned(), alias.to_owned()]);
            words
        };
        // Hop 1 and the bastion are key-only: only their proxy command differs from the master form of the plain argv.
        for (hop, alias) in [(1, "b"), (2, "edge")] {
            let mut want = as_master(&plain, hop, alias);
            let have = args(hop);
            let proxy = have.iter().position(|arg| arg.starts_with("ProxyCommand=")).unwrap();
            want[proxy] = have[proxy].clone();
            assert_eq!(have, want, "hop {hop}");
            // The proxy: a mux client of the hop before, key-only, through its socket, falling back to nothing.
            let command = have[proxy].strip_prefix("ProxyCommand=").unwrap();
            let environment = vec![("DATAFLECT_SSH_CONFIG".to_owned(), "/etc/ssh config".to_owned())];
            let words = shell_words(command, &environment);
            assert!(words.contains(&format!("ControlPath={}", sockets[hop - 1])) && words.contains(&"ControlMaster=no".to_owned()));
            assert!(words.contains(&"ProxyCommand=/usr/bin/false".to_owned()) && words.contains(&"BatchMode=yes".to_owned()));
            assert_eq!(&words[words.len() - 6..], ["-F", "/etc/ssh config", "-W", "[2001:db8::1]:22", "--", ["a", "b"][hop - 1]]);
            assert_eq!(words.len(), OPTIONS.len() * 2 + 6);
        }
        // Hop 0 is interactive: the password words in place of batch mode, a direct connection.
        let have = args(0);
        let at = have.iter().position(|arg| arg == "BatchMode=no").unwrap();
        assert_eq!(have[at + 2], "PreferredAuthentications=publickey,keyboard-interactive,password");
        assert!(have.contains(&"ProxyCommand=none".to_owned()) && have.contains(&"KbdInteractiveAuthentication=yes".to_owned()));
        assert_eq!(&have[have.len() - 5..], ["-F", "/etc/ssh config", "-N", "--", "a"]);
        // The environment: only an inner hop's master gets the shell and the configuration for its proxy command.
        let names = |hop: usize| chain.master_command(hop, &sockets, None).get_envs().map(|(name, _)| name.to_str().unwrap().to_owned()).collect::<Vec<_>>();
        assert!(!names(0).contains(&"SHELL".to_owned()));
        assert!(names(1).contains(&"SHELL".to_owned()) && names(1).contains(&"DATAFLECT_SSH_CONFIG".to_owned()));
        assert!(names(2).iter().all(|name| !name.contains("ASKPASS")), "askpass variables are the master start's to add");
        assert!(shell_plain(NO_FALLBACK) && !NO_FALLBACK.contains('%'));
    }

    /// A request without `ssh_auth` configures no password sign-in, so its command line and environment are the
    /// key-only ones above; `ssh_auth` needs a bastion and must match its route.
    #[test]
    fn ssh_auth_is_checked_against_the_route() {
        let issue = |fields: serde_json::Value| Bastion::configure(&source(fields)).err();
        let entry = |hop: usize, alias: &str| serde_json::json!([{"hop": hop, "alias": alias, "password": "p"}]);
        assert_eq!(issue(serde_json::json!({"ssh_auth": entry(0, "edge")})), Some(SshIssue::InvalidAlias));
        assert_eq!(issue(serde_json::json!({"ssh_bastion": "edge", "ssh_auth": entry(1, "edge")})), Some(SshIssue::InvalidAlias));
        assert_eq!(issue(serde_json::json!({"ssh_bastion": "edge", "ssh_auth": entry(0, "other")})), Some(SshIssue::InvalidAlias));
        assert_eq!(issue(serde_json::json!({"ssh_bastion": "edge", "ssh_auth": entry(0, "edge"), "engine": "sqlserver"})), Some(SshIssue::InvalidAlias));
        assert!(source(serde_json::json!({"ssh_auth": entry(0, "edge")})).uses_ssh());
        assert!(serde_json::from_value::<Source>(serde_json::json!({"engine": "postgres", "ssh_auth": [{"hop": 0, "alias": "a", "password": ""}]})).is_err());
        assert!(serde_json::from_value::<Source>(serde_json::json!({"engine": "postgres", "ssh_auth": {"hop": 0}})).is_err());
        // A master binding needs a bastion, a well-formed id and a short plain directory.
        let id = "0123456789abcdef0123456789abcdef";
        assert_eq!(issue(serde_json::json!({"ssh_master": {"dir": "/tmp", "id": id}})), Some(SshIssue::InvalidAlias));
        for binding in [
            serde_json::json!({"dir": "/tmp", "id": "x"}),
            serde_json::json!({"dir": "relative", "id": id}),
            serde_json::json!({"dir": "/tmp/a b", "id": id}),
            serde_json::json!({"dir": "/tmp/%h", "id": id}),
            serde_json::json!({"dir": "/tmp/../tmp", "id": id}),
            serde_json::json!({"dir": format!("/tmp/{}", "d".repeat(60)), "id": id}),
        ] {
            assert_eq!(issue(serde_json::json!({"ssh_bastion": "edge", "ssh_master": binding})), Some(SshIssue::InvalidAlias), "{binding}");
        }
        assert!(serde_json::from_value::<Source>(serde_json::json!({"engine": "postgres", "ssh_master": {"dir": "/tmp", "id": id, "x": 1}})).is_err());
        assert!(source(serde_json::json!({"ssh_master": {"dir": "/tmp", "id": id}})).uses_ssh());
        let debug = format!("{:?}", source(serde_json::json!({"ssh_bastion": "edge", "ssh_auth": [{"hop": 0, "alias": "edge", "password": "hunter2"}]})));
        assert!(!debug.contains("hunter2"), "{debug}");
        if cfg!(any(target_os = "macos", target_os = "linux")) && std::path::Path::new("/usr/bin/ssh").is_file() {
            let keys = Bastion::configure(&source(serde_json::json!({"ssh_bastion": "edge", "ssh_jumps": ["a"]}))).unwrap().unwrap();
            assert!(keys.auth.is_none());
            let mut reference = bastion(None, &["a"]);
            reference.endpoint = "db:5432".into();
            assert_eq!(keys.arguments(), reference.arguments());
            assert_eq!(keys.chain_environment(), reference.chain_environment());
            let passwords =
                Bastion::configure(&source(serde_json::json!({"ssh_bastion": "edge", "ssh_jumps": ["a"], "ssh_auth": entry(1, "edge")}))).unwrap().unwrap();
            assert!(passwords.password_hop(1) && !passwords.password_hop(0));
        }
    }

    /// Nothing a request controls reaches a shell command except aliases, which cannot hold a shell or `%`
    /// character.
    #[test]
    fn aliases_and_options_are_plain_shell_words() {
        for byte in 0..=u8::MAX {
            let alias = format!("a{}", byte as char);
            if valid_alias(&alias) {
                assert!(shell_plain(&alias) && !alias.contains('%'), "{alias:?}");
            }
        }
        for option in OPTIONS {
            assert!(shell_plain(option) && !option.contains('%'), "{option}");
        }
    }

    fn source(fields: serde_json::Value) -> Source {
        let mut source = serde_json::json!({"engine": "postgres", "host": "db", "port": 5432, "database": "app", "user": "u"});
        for (key, value) in fields.as_object().unwrap() {
            source[key] = value.clone();
        }
        serde_json::from_value(source).unwrap()
    }

    #[test]
    fn jump_hosts_need_a_bastion_and_valid_aliases() {
        let issue = |fields: serde_json::Value| Bastion::configure(&source(fields)).err();
        assert_eq!(issue(serde_json::json!({"ssh_jumps": ["a"]})), Some(SshIssue::InvalidAlias));
        assert_eq!(issue(serde_json::json!({"ssh_bastion": "", "ssh_jumps": ["a"]})), Some(SshIssue::InvalidAlias));
        assert_eq!(issue(serde_json::json!({"ssh_bastion": "edge", "ssh_jumps": [""]})), Some(SshIssue::InvalidAlias));
        assert_eq!(issue(serde_json::json!({"ssh_bastion": "edge", "ssh_jumps": ["a;b"]})), Some(SshIssue::InvalidAlias));
        assert_eq!(issue(serde_json::json!({"ssh_bastion": "edge", "ssh_jumps": ["a", "b", "c", "d"]})), Some(SshIssue::InvalidAlias));
        assert_eq!(issue(serde_json::json!({"ssh_bastion": "edge", "ssh_jumps": ["a"], "engine": "sqlserver"})), Some(SshIssue::InvalidAlias));
        assert_eq!(issue(serde_json::json!({"ssh_bastion": "edge", "ssh_jumps": ["a"], "local_plaintext": true})), Some(SshIssue::TlsRequired));
        assert!(serde_json::from_value::<Source>(serde_json::json!({"engine": "postgres", "ssh_jumps": null})).is_err());
        assert!(serde_json::from_value::<Source>(serde_json::json!({"engine": "postgres", "ssh_jumps": "a"})).is_err());
        assert!(Bastion::configure(&source(serde_json::json!({}))).unwrap().is_none());
        assert!(source(serde_json::json!({"ssh_jumps": ["a"]})).uses_ssh());
        // A repeated hop is allowed: two aliases may name one host anyway, and the live tests chain one server
        // through itself.
        if cfg!(any(target_os = "macos", target_os = "linux")) && std::path::Path::new("/usr/bin/ssh").is_file() {
            let chain = Bastion::configure(&source(serde_json::json!({"ssh_bastion": "edge", "ssh_jumps": ["a", "a", "edge"]}))).unwrap().unwrap();
            assert_eq!(chain.jumps, ["a", "a", "edge"]);
        }
    }

    /// A chain's group goes with its handle, and also when the driver's end of the watchdog's input closes
    /// without the handle being dropped, as when the driver dies; a process that left its parent behind goes too.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn chain_groups_end_with_their_lifeline() {
        let members = |group: &ChainGroup| {
            let mut sleeper = std::process::Command::new("/bin/sh");
            // The inner sleep is orphaned at once, as an inner hop is when its parent exits.
            sleeper.args(["-c", "/bin/sleep 60 & /bin/sh -c '/bin/sleep 60 &' ; exec /bin/sleep 60"]);
            std::os::unix::process::CommandExt::process_group(&mut sleeper, group.id().unwrap());
            let mut sleeper = sleeper.spawn().unwrap();
            let id = group.id().unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while group_size(id) < 4 && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert_eq!(group_size(id), 4, "the watchdog and three sleeps");
            std::thread::spawn(move || sleeper.wait());
            id
        };
        let gone = |id: libc::pid_t| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while group_size(id) > 0 && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            group_size(id) == 0
        };
        let group = ChainGroup::start().unwrap();
        let id = members(&group);
        drop(group);
        assert!(gone(id));
        // Only the lifeline closes: the watchdog kills the group by itself.
        let mut group = ChainGroup::start().unwrap();
        let id = members(&group);
        drop(group.lifeline.take());
        assert!(gone(id));
    }

    /// The live processes of group `id`, not counting zombies.
    #[cfg(unix)]
    fn group_size(id: libc::pid_t) -> usize {
        let output = std::process::Command::new("/bin/ps").args(["-axo", "pgid=,stat="]).output().unwrap();
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|line| {
                let mut fields = line.split_whitespace();
                fields.next() == Some(&id.to_string()) && !fields.next().unwrap_or_default().starts_with('Z')
            })
            .count()
    }
}
