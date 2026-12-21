//! PostgreSQL server backups and restores (`server_backup.go`, `server_backup_wire.go`, `server_restore.go`,
//! `native_postgres_restore_wire.go`, `recovery_tools_diagnostic.go`): `pg_dump` and `pg_restore` run with private
//! credentials in a scratch directory, a backup streams a verified custom archive in frames, and a restore reviews
//! an archive and then creates a new database from it.
//!
//! On Windows the tools must be installed where only administrators can change them, the connection must name its
//! CA, scratch directories follow `scratch_windows`, and the app's cancellation event stands in for SIGTERM; that
//! part is compiled, not run.

use std::cell::Cell;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

use crate::source::Source;

/// `postgresBackupArchiveLimit`.
const ARCHIVE_LIMIT: u64 = 512 << 20;
/// `postgresBackupVerifyLimit`: the script a verified archive may expand to.
const VERIFY_LIMIT: u64 = 8 << 30;
/// `postgresBackupTimeout`.
const TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// How long a tool's `--version` may take.
const VERSION_TIMEOUT: Duration = Duration::from_secs(5);
/// `nativePostgresBackupMagic`.
const BACKUP_MAGIC: &[u8] = b"CYDBBKP1";
/// `nativeExportRequestLimit`.
const BACKUP_REQUEST_LIMIT: usize = 512 << 10;
/// `nativePostgresRestoreHeaderLimit`.
const HEADER_LIMIT: u32 = 128 << 10;
/// `io.Copy`'s buffer: the size of each read, and so of each backup frame.
const COPY_BUFFER: usize = 32 << 10;
/// `maxRecoveryToolBytes`.
const MAX_TOOL_BYTES: u64 = 512 << 20;

mod mysql;
#[cfg(windows)]
mod scratch_windows;

pub const BACKUP: &str = "native-postgres-backup";
pub const RESTORE: &str = "--native-postgres-restore";
pub const MYSQL_BACKUP: &str = mysql::BACKUP;
pub const MYSQL_RESTORE: &str = mysql::RESTORE;

/// Why a backup or restore stopped: the Go driver's errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fail {
    /// The five minutes ran out.
    Timeout,
    /// SIGTERM.
    Cancelled,
    /// `errPostgresToolsUnavailable`.
    ToolsUnavailable,
    /// `errPostgresBackupConnection`.
    Connection,
    /// `errPostgresBackupFailed`.
    BackupFailed,
    /// `errPostgresBackupTooLarge`.
    TooLarge,
    /// `errPostgresArchiveInvalid`.
    ArchiveInvalid,
    /// `errPostgresRestoreInvalid`.
    RestoreInvalid,
    /// `errPostgresRestoreArchive`.
    RestoreArchive,
    Occupied,
    Permissions,
    ReviewChanged,
    /// `errDatabasePolicyDenied`.
    Denied,
    /// `errMySQLBackupUnsupported`.
    MysqlBackupUnsupported,
    /// `errMySQLRestoreUnsupported`.
    MysqlRestoreUnsupported,
    /// `errPostgresRestoreFailed`, and any other error.
    Failed,
}

impl Fail {
    /// `serverBackupExitCode`.
    fn backup_exit(self) -> u8 {
        match self {
            Self::Timeout => 27,
            Self::ArchiveInvalid => 25,
            Self::Connection => 26,
            Self::ToolsUnavailable => 21,
            Self::TooLarge => 22,
            Self::MysqlBackupUnsupported => 23,
            _ => 1,
        }
    }

    /// `nativePostgresRestoreIssueCode`.
    fn restore_code(self) -> &'static str {
        match self {
            Self::RestoreInvalid => "invalid_request",
            Self::RestoreArchive | Self::ArchiveInvalid => "archive_invalid",
            Self::TooLarge => "too_large",
            Self::ToolsUnavailable => "tools_unavailable",
            Self::Occupied => "occupied",
            Self::Permissions => "permissions",
            Self::ReviewChanged => "review_changed",
            Self::MysqlRestoreUnsupported => "unsupported",
            Self::Denied => "policy_denied",
            Self::Timeout | Self::Cancelled => "cancelled",
            _ => "failed",
        }
    }
}

/// SIGTERM and the deadline, which end every step as the Go driver's context does.
struct Limits {
    state: tokio::sync::watch::Receiver<Option<Fail>>,
    deadline: tokio::time::Instant,
}

impl Limits {
    /// Count the budget from now, and with `sigterm` listen for SIGTERM from now.
    fn start(budget: Duration, sigterm: bool) -> Self {
        let (sender, state) = tokio::sync::watch::channel(None);
        #[cfg(unix)]
        let mut terminate = if sigterm { tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok() } else { None };
        #[cfg(not(unix))]
        let _ = sigterm;
        let deadline = tokio::time::Instant::now() + budget;
        tokio::spawn(async move {
            #[cfg(unix)]
            let signalled = async {
                match terminate.as_mut() {
                    Some(signal) => {
                        signal.recv().await;
                    }
                    None => std::future::pending().await,
                }
            };
            #[cfg(not(unix))]
            let signalled = std::future::pending::<()>();
            let reason = tokio::select! {
                () = tokio::time::sleep_until(deadline) => Fail::Timeout,
                () = signalled => Fail::Cancelled,
                // The app's Windows cancellation event, once negotiated.
                () = crate::cancel_event::cancelled() => Fail::Cancelled,
            };
            let _ = sender.send(Some(reason));
        });
        Self { state, deadline }
    }

    /// The time left before the deadline.
    fn remaining(&self) -> Duration {
        self.deadline.saturating_duration_since(tokio::time::Instant::now())
    }

    /// `ctx.Err()`.
    fn stopped_now(&self) -> Option<Fail> {
        *self.state.borrow()
    }

    fn check(&self) -> Result<(), Fail> {
        self.stopped_now().map_or(Ok(()), Err)
    }

    async fn stopped(&self) -> Fail {
        let mut state = self.state.clone();
        let reason = match state.wait_for(Option::is_some).await {
            Ok(reason) => *reason,
            Err(_) => None,
        };
        match reason {
            Some(reason) => reason,
            None => std::future::pending().await,
        }
    }

    /// Run `work` until it ends or the limits stop it.
    async fn guard<T>(&self, work: impl Future<Output = T>) -> Result<T, Fail> {
        tokio::select! {
            biased;
            reason = self.stopped() => Err(reason),
            value = work => Ok(value),
        }
    }

    /// The error for a step that failed: the stop when there was one (`postgresRestoreFailure`), else `fail`.
    fn or(&self, fail: Fail) -> Fail {
        self.stopped_now().unwrap_or(fail)
    }
}

/// `pg_dump` and `pg_restore` of one installation.
struct Tools {
    dump: PathBuf,
    restore: PathBuf,
}

/// `postgresToolLocations`: the newest installations first.
fn tool_locations() -> Vec<PathBuf> {
    let mut locations = Vec::new();
    if cfg!(target_os = "macos") {
        for major in (14..=30).rev() {
            locations.push(format!("/opt/homebrew/opt/postgresql@{major}/bin"));
            locations.push(format!("/usr/local/opt/postgresql@{major}/bin"));
            locations.push(format!("/Library/PostgreSQL/{major}/bin"));
        }
        locations.extend(
            [
                "/Applications/Postgres.app/Contents/Versions/latest/bin",
                "/opt/homebrew/opt/libpq/bin",
                "/usr/local/opt/libpq/bin",
                "/opt/homebrew/bin",
                "/usr/local/bin",
            ]
            .map(String::from),
        );
    } else if cfg!(target_os = "linux") {
        for major in (14..=30).rev() {
            locations.push(format!("/usr/lib/postgresql/{major}/bin"));
            locations.push(format!("/usr/pgsql-{major}/bin"));
        }
        locations.extend(["/usr/bin", "/usr/local/pgsql/bin", "/usr/local/bin"].map(String::from));
    }
    #[cfg(windows)]
    {
        let roots = crate::win::program_files(&[]);
        let mut found = Vec::new();
        for major in (14..=30).rev() {
            for root in &roots {
                found.push(root.join("PostgreSQL").join(major.to_string()).join("bin"));
            }
        }
        return found;
    }
    #[cfg_attr(windows, allow(unreachable_code))]
    locations.into_iter().map(PathBuf::from).collect()
}

/// `recoveryToolPath`.
fn tool_path(directory: &Path, tool: &str) -> PathBuf {
    if cfg!(windows) { directory.join(format!("{tool}.exe")) } else { directory.join(tool) }
}

/// `recoveryRequiresExplicitCA`: on Windows the tools cannot use the system roots, so the connection names its CA.
fn requires_explicit_ca(source: &Source) -> bool {
    cfg!(windows) && source.ca_certificate_pem.as_deref().unwrap_or_default().is_empty()
}

/// `executablePostgresTool`.
#[cfg(unix)]
fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(windows)]
fn executable(path: &Path) -> bool {
    crate::win::trusted_tool(path)
}

#[cfg(not(any(unix, windows)))]
fn executable(_: &Path) -> bool {
    false
}

/// `findPostgresBackupTools`: the first location with both tools; on Windows, both of the same version.
async fn find_tools(limits: &Limits) -> Result<Tools, Fail> {
    for location in tool_locations() {
        if limits.check().is_err() {
            break;
        }
        let tools = Tools { dump: tool_path(&location, "pg_dump"), restore: tool_path(&location, "pg_restore") };
        if !executable(&tools.dump) || !executable(&tools.restore) {
            continue;
        }
        if cfg!(windows) {
            let version = tool_version(limits, &tools.dump, "pg_dump").await;
            if version.is_empty() || version != tool_version(limits, &tools.restore, "pg_restore").await {
                continue;
            }
        }
        return Ok(tools);
    }
    Err(Fail::ToolsUnavailable)
}

/// Where a tool's standard output goes.
enum Sink<'a> {
    Discard,
    Buffer(&'a mut Vec<u8>),
    File(&'a mut tokio::fs::File),
}

/// How a tool ended.
struct Ran {
    success: bool,
    /// Its output went over the limit.
    exceeded: bool,
}

/// `postgresUtilityCommand`: `executable` with only `LC_ALL=C` and `env`, in `directory`, with no input and its
/// diagnostics discarded (they can hold secrets, row data and paths).
fn command(executable: &Path, args: &[&str], directory: &Path, env: &[String]) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(executable);
    command
        .args(args)
        .current_dir(directory)
        .env_clear()
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);
    for pair in env {
        if let Some((name, value)) = pair.split_once('=') {
            command.env(name, value);
        }
    }
    command
}

/// The directory a tool runs in before `in_scratch`: its own (`postgresUtilityCommand`).
fn tool_directory(executable: &Path) -> &Path {
    executable.parent().unwrap_or(Path::new("/"))
}

/// `setRecoveryUtilityScratch`: on Unix the tool runs in the scratch directory; on Windows it stays in its own
/// directory, and its profile and temporary folders are the scratch directory.
fn in_scratch(command: &mut tokio::process::Command, scratch: &Path) {
    if cfg!(windows) {
        for name in ["APPDATA", "USERPROFILE", "LOCALAPPDATA", "TEMP", "TMP"] {
            command.env(name, scratch);
        }
    } else {
        command.current_dir(scratch);
    }
}

/// `configureRecoveryUtilityPlatform`: on Windows an absolute `.exe`, with only the system folders on `PATH`, in
/// the kill-on-close job and without a console window. False when the tool must not start.
#[cfg(windows)]
fn platform(command: &mut tokio::process::Command) -> bool {
    use crate::win;
    let std = command.as_std();
    let program = Path::new(std.get_program());
    if !program.is_absolute() || !win::exe(program) {
        return false;
    }
    let directory = std.get_current_dir().map(Path::to_path_buf).unwrap_or_default();
    let (Some(root), Some(system)) = (win::windows_directory(), win::system_directory()) else { return false };
    if !win::fixed_path(&root) || !win::fixed_path(&system) || win::contain_process_tree().is_err() {
        return false;
    }
    let Ok(path) = std::env::join_paths([directory, system, root.clone()]) else { return false };
    command.env("SystemRoot", &root).env("WINDIR", &root).env("PATH", path).creation_flags(win::CREATE_NO_WINDOW);
    true
}

#[cfg(not(windows))]
fn platform(_: &mut tokio::process::Command) -> bool {
    true
}

/// Start a tool, unless the platform refuses it.
fn spawn(command: &mut tokio::process::Command) -> std::io::Result<tokio::process::Child> {
    if !platform(command) {
        return Err(std::io::Error::other("the tool cannot start here"));
    }
    command.spawn()
}

/// Run a tool to its end, its output into `sink` up to `limit` bytes. `started` runs once it is running. When the
/// limits stop it, it is killed and reaped before this returns.
async fn run(limits: &Limits, mut command: tokio::process::Command, mut sink: Sink<'_>, limit: u64, started: impl FnOnce()) -> Result<Ran, Fail> {
    // exec.CommandContext starts nothing once its context has ended.
    limits.check()?;
    let Ok(mut child) = spawn(&mut command) else { return Ok(Ran { success: false, exceeded: false }) };
    started();
    let mut output = child.stdout.take();
    let work = async {
        let mut remaining = limit;
        let mut buffer = vec![0; COPY_BUFFER];
        let (mut exceeded, mut broken) = (false, false);
        if let Some(stdout) = output.as_mut() {
            loop {
                let read = match stdout.read(&mut buffer).await {
                    Ok(0) => break,
                    Ok(read) => read,
                    Err(_) => {
                        broken = true;
                        break;
                    }
                };
                if read as u64 > remaining {
                    exceeded = true;
                    break;
                }
                remaining -= read as u64;
                let written = match &mut sink {
                    Sink::Discard => true,
                    Sink::Buffer(target) => {
                        target.extend_from_slice(&buffer[..read]);
                        true
                    }
                    Sink::File(file) => file.write_all(&buffer[..read]).await.is_ok(),
                };
                if !written {
                    broken = true;
                    break;
                }
            }
        }
        // As exec does after a failed copy: the tool then fails writing to a closed pipe.
        drop(output.take());
        let status = child.wait().await;
        Ran { success: status.is_ok_and(|status| status.success()) && !exceeded && !broken, exceeded }
    };
    match limits.guard(work).await {
        Ok(ran) => Ok(ran),
        Err(reason) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            Err(reason)
        }
    }
}

/// `postgresRecoveryToolVersion`: the version `--version` prints after `<name> (PostgreSQL) `, or empty.
async fn tool_version(limits: &Limits, executable: &Path, name: &str) -> String {
    let directory = executable.parent().unwrap_or(Path::new("/"));
    let mut output = Vec::new();
    let ran =
        tokio::time::timeout(VERSION_TIMEOUT, run(limits, command(executable, &["--version"], directory, &[]), Sink::Buffer(&mut output), 512, || {})).await;
    if !matches!(ran, Ok(Ok(Ran { success: true, .. }))) {
        return String::new();
    }
    let text = String::from_utf8_lossy(&output);
    match text.trim().strip_prefix(&format!("{name} (PostgreSQL) ")) {
        Some(version) if version.starts_with(|first: char| first.is_ascii_digit()) && !version.contains(['\r', '\n']) => version.to_owned(),
        _ => String::new(),
    }
}

/// `requirePostgresRecoveryTrust`: without a CA bundle the tools use the system roots, which libpq reads as such
/// only from version 16.
async fn require_trust(limits: &Limits, source: &Source, tool: &Path, name: &str) -> Result<(), Fail> {
    if source.ca_bundle().is_some() {
        return Ok(());
    }
    let version = tool_version(limits, tool, name).await;
    limits.check()?;
    let version = version.split(' ').next().unwrap_or_default();
    let supported =
        version.split_once('.').and_then(|(major, minor)| Some((go_atoi(major)?, minor.parse::<u32>().ok()?))).is_some_and(|(major, _)| major >= 16);
    if supported { Ok(()) } else { Err(Fail::ToolsUnavailable) }
}

/// `strconv.Atoi`: an optional sign, then decimal digits.
fn go_atoi(text: &str) -> Option<i64> {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.strip_prefix('+').unwrap_or(text).parse().ok()
}

/// A private directory that is removed with what it holds (`newRecoveryScratch`).
struct Scratch(
    PathBuf,
    // Held for its lease, and dropped to remove the run.
    #[cfg(windows)]
    #[allow(dead_code)]
    scratch_windows::Run,
);

impl Scratch {
    #[cfg(windows)]
    fn new(_: &str) -> Option<Self> {
        let (path, run) = scratch_windows::create()?;
        Some(Self(path, run))
    }

    #[cfg(windows)]
    fn private(&self) -> bool {
        self.0.is_absolute() && scratch_windows::private(&self.0)
    }

    #[cfg(not(any(unix, windows)))]
    fn new(_: &str) -> Option<Self> {
        None
    }

    #[cfg(not(any(unix, windows)))]
    fn private(&self) -> bool {
        false
    }

    #[cfg(unix)]
    fn new(prefix: &str) -> Option<Self> {
        use std::os::unix::ffi::OsStringExt;
        let template = std::env::temp_dir().join(format!("{prefix}XXXXXXXXXX"));
        let mut bytes = std::ffi::CString::new(template.into_os_string().into_vec()).ok()?.into_bytes_with_nul();
        // SAFETY: a NUL-terminated, writable template.
        let made = unsafe { libc::mkdtemp(bytes.as_mut_ptr().cast()) };
        if made.is_null() {
            return None;
        }
        bytes.pop();
        Some(Self(PathBuf::from(std::ffi::OsString::from_vec(bytes))))
    }

    /// `privateRecoveryScratch`.
    #[cfg(unix)]
    fn private(&self) -> bool {
        use std::os::unix::fs::PermissionsExt;
        self.0.is_absolute() && std::fs::metadata(&self.0).is_ok_and(|metadata| metadata.is_dir() && metadata.permissions().mode() & 0o077 == 0)
    }
}

/// On Windows the run removes itself, and only its own files.
#[cfg(not(windows))]
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A new file only this user can read: mode 0600 on Unix; on Windows the scratch directory's private DACL.
fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

/// `writePostgresPrivateFile`.
fn private_file(path: &Path, value: &str) -> bool {
    use std::io::Write;
    let Ok(mut file) = create_private(path) else { return false };
    file.write_all(value.as_bytes()).is_ok()
}

/// `postgresPasswordLine`.
fn password_line(source: &Source) -> String {
    let escape = |text: &str| text.replace('\\', "\\\\").replace(':', "\\:").replace('*', "\\*");
    format!("{}:{}:{}:{}:{}\n", escape(&source.host), source.port, escape(&source.database), escape(&source.user), escape(&source.password))
}

/// Text libpq can read from its files: UTF-8 without NUL or a line break.
fn plain(text: &str) -> bool {
    !text.contains(['\0', '\r', '\n'])
}

/// `postgresUtilityConnection`: the environment that points the tools at `source` with verified TLS, with the
/// password and certificates in private files in `scratch` and no user or system service files.
fn utility_connection(source: &Source, scratch: &Scratch) -> Result<Vec<String>, Fail> {
    let refused = Err(Fail::Connection);
    if source.engine != "postgres"
        || !source.direct_tls()
        || source.uses_ssh()
        || source.port == 0
        || source.database.is_empty()
        || source.user.is_empty()
        || requires_explicit_ca(source)
    {
        return refused;
    }
    if crate::policy::normalized_host(&source.host).is_none() || ![&source.database, &source.user, &source.password].iter().all(|field| plain(field)) {
        return refused;
    }
    if crate::postgres::settings(source).is_err() || !scratch.private() {
        return refused;
    }
    let path = |name: &str| scratch.0.join(name);
    let text = |path: PathBuf| path.to_string_lossy().into_owned();
    if !private_file(&path("postgres.pgpass"), &password_line(source)) {
        return refused;
    }
    let mut root = "system".to_owned();
    if let Some(bundle) = source.ca_bundle() {
        if !private_file(&path("postgres-ca.pem"), bundle) {
            return refused;
        }
        root = text(path("postgres-ca.pem"));
    }
    let mut mode = "disable";
    if source.has_client_identity() {
        let chain = source.client_certificate_pem.as_deref().unwrap_or_default();
        let key = source.client_private_key_pem.as_deref().unwrap_or_default();
        if !private_file(&path("postgres-client.pem"), chain) || !private_file(&path("postgres-client-key.pem"), key) {
            return refused;
        }
        mode = "allow";
    }
    Ok(vec![
        format!("HOME={}", scratch.0.to_string_lossy()),
        format!("PGHOST={}", source.host),
        format!("PGPORT={}", source.port),
        format!("PGUSER={}", source.user),
        format!("PGDATABASE={}", source.database),
        format!("PGPASSFILE={}", text(path("postgres.pgpass"))),
        format!("PGSERVICEFILE={}", text(path("postgres-service.conf"))),
        format!("PGSYSCONFDIR={}", scratch.0.to_string_lossy()),
        "PGSSLMODE=verify-full".into(),
        "PGSSLMINPROTOCOLVERSION=TLSv1.2".into(),
        format!("PGSSLROOTCERT={root}"),
        format!("PGSSLCERT={}", text(path("postgres-client.pem"))),
        format!("PGSSLKEY={}", text(path("postgres-client-key.pem"))),
        format!("PGSSLCERTMODE={mode}"),
        "PGGSSENCMODE=disable".into(),
        "PGCONNECT_TIMEOUT=5".into(),
        "PGAPPNAME=Dataflect Database Manager".into(),
    ])
}

/// `verifyPostgresArchive`: a custom archive whose every entry `pg_restore` can turn into a script, without
/// connecting anywhere. The archive's size.
async fn verify_archive(limits: &Limits, tools: &Tools, path: &Path) -> Result<u64, Fail> {
    limits.check()?;
    let metadata = std::fs::symlink_metadata(path).map_err(|_| Fail::ArchiveInvalid)?;
    if !metadata.is_file() || metadata.len() <= 5 {
        return Err(Fail::ArchiveInvalid);
    }
    if metadata.len() > ARCHIVE_LIMIT {
        return Err(Fail::TooLarge);
    }
    let mut magic = [0; 5];
    let read = std::fs::File::open(path).and_then(|mut file| std::io::Read::read_exact(&mut file, &mut magic));
    if read.is_err() || &magic != b"PGDMP" {
        return Err(Fail::ArchiveInvalid);
    }
    let directory = tools.restore.parent().unwrap_or(Path::new("/"));
    let path = path.to_string_lossy();
    let verify = command(&tools.restore, &["--format=custom", "--exit-on-error", "--file=-", "--", &path], directory, &[]);
    let ran = run(limits, verify, Sink::Discard, VERIFY_LIMIT, || {}).await?;
    if ran.exceeded {
        return Err(Fail::TooLarge);
    }
    if !ran.success {
        return Err(Fail::ArchiveInvalid);
    }
    Ok(metadata.len())
}

/// `dumpPostgresArchive`: `pg_dump` of the connection's database, read-only, into `archive`.
async fn dump(limits: &Limits, tools: &Tools, scratch: &Scratch, archive: &Path, env: &[String]) -> Result<(), Fail> {
    let file = create_private(archive).map_err(|_| Fail::BackupFailed)?;
    let mut file = tokio::fs::File::from_std(file);
    let mut env = env.to_vec();
    env.push("PGOPTIONS=-c default_transaction_read_only=on".into());
    let mut dump = command(&tools.dump, &["--format=custom", "--no-password", "--lock-wait-timeout=5000"], tool_directory(&tools.dump), &env);
    in_scratch(&mut dump, &scratch.0);
    let ran = run(limits, dump, Sink::File(&mut file), ARCHIVE_LIMIT, || {}).await;
    let closed = file.flush().await.and(file.sync_all().await).is_ok();
    let ran = ran?;
    if ran.exceeded {
        return Err(Fail::TooLarge);
    }
    if !ran.success || !closed {
        return Err(Fail::BackupFailed);
    }
    Ok(())
}

/// The backup request (`decodeServerBackupRequest`): exit 1 for a request Go cannot read as JSON, otherwise the
/// connection or a refusal.
fn backup_request(data: &[u8], operation: &str) -> Result<Source, Fail> {
    if data.len() > BACKUP_REQUEST_LIMIT
        || std::str::from_utf8(data).is_err()
        || serde_json::from_slice::<serde::de::IgnoredAny>(data).is_err()
        || !crate::import_values::valid_surrogates(data)
    {
        return Err(Fail::Failed);
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Request {
        #[serde(default)]
        operation: Option<String>,
        #[serde(default)]
        source: Option<Source>,
    }
    let refused = Err(Fail::Connection);
    let Ok(request) = serde_json::from_slice::<Request>(data) else { return refused };
    let Some(source) = request.source else { return refused };
    if !crate::request::strict_deep(data)
        || request.operation.as_deref() != Some(operation)
        || source.engine != if operation == MYSQL_BACKUP { "mysql" } else { "postgres" }
        || !source.read_only
        || !source.direct_tls()
        || source.uses_ssh()
        // `writePostgresBackup` refuses this before looking for the tools.
        || (operation == BACKUP && requires_explicit_ca(&source))
    {
        return refused;
    }
    Ok(source)
}

/// Read all of `input` within `limit` bytes, and one more to tell it went over.
async fn read_limited(input: &mut (impl AsyncRead + Unpin), limit: usize) -> std::io::Result<Vec<u8>> {
    let mut data = Vec::new();
    input.take(limit as u64 + 1).read_to_end(&mut data).await?;
    Ok(data)
}

/// Write to stdout.
async fn write_out(output: &mut tokio::io::Stdout, bytes: &[u8]) -> Result<(), Fail> {
    output.write_all(bytes).await.map_err(|_| Fail::Failed)?;
    output.flush().await.map_err(|_| Fail::Failed)
}

/// `runNativeServerBackupCLI` and `writePostgresBackup`.
async fn backup(limits: &Limits, operation: &str) -> Result<(), Fail> {
    let data = limits.guard(read_limited(&mut tokio::io::stdin(), BACKUP_REQUEST_LIMIT)).await?.map_err(|_| Fail::Failed);
    limits.check()?;
    let source = backup_request(&data?, operation)?;
    if source.engine == "mysql" {
        return mysql::backup(limits, &source).await;
    }
    let tools = find_tools(limits).await;
    limits.check()?;
    let tools = tools?;
    require_trust(limits, &source, &tools.dump, "pg_dump").await?;
    let scratch = Scratch::new("dataflect-postgres-backup-").ok_or(Fail::BackupFailed)?;
    let env = utility_connection(&source, &scratch)?;
    let archive = scratch.0.join("snapshot.dump");
    dump(limits, &tools, &scratch, &archive, &env).await?;
    let size = verify_archive(limits, &tools, &archive).await?;
    // `nativeExportFrames` with the backup magic: a frame for each read, then a zero length and the byte count.
    let mut file = tokio::fs::File::open(&archive).await.map_err(|_| Fail::ArchiveInvalid)?;
    let mut output = tokio::io::stdout();
    let mut buffer = vec![0; COPY_BUFFER];
    let (mut copied, mut started) = (0u64, false);
    loop {
        limits.check()?;
        let read = limits.guard(file.read(&mut buffer)).await?.map_err(|_| Fail::Failed)?;
        if read == 0 {
            break;
        }
        if copied + read as u64 > ARCHIVE_LIMIT {
            return Err(Fail::TooLarge);
        }
        let mut frame = Vec::with_capacity(read + 12);
        if !started {
            frame.extend_from_slice(BACKUP_MAGIC);
            started = true;
        }
        frame.extend_from_slice(&(read as u32).to_be_bytes());
        frame.extend_from_slice(&buffer[..read]);
        limits.guard(write_out(&mut output, &frame)).await??;
        copied += read as u64;
    }
    if copied != size {
        return Err(Fail::ArchiveInvalid);
    }
    limits.check()?;
    let mut trailer = Vec::with_capacity(16);
    if !started {
        trailer.extend_from_slice(BACKUP_MAGIC);
    }
    trailer.extend_from_slice(&[0, 0, 0, 0]);
    trailer.extend_from_slice(&u32::try_from(size).map_err(|_| Fail::TooLarge)?.to_be_bytes());
    limits.guard(write_out(&mut output, &trailer)).await?
}

/// A restore that review approved (`postgresRestoreReview`).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Review {
    #[serde(default)]
    destination: String,
    #[serde(default)]
    environment: String,
    #[serde(default)]
    digest: String,
    #[serde(default)]
    bytes: i64,
    /// Archive TOC entries; required, so a valid zero is told apart from none.
    objects: Option<i64>,
}

/// Where a restore stopped (`postgresRestoreOutcome`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    BeforeCreation,
    CreatedUnrestored,
    Unknown,
    Restored,
}

#[derive(Serialize)]
struct RestoreResult {
    outcome: Outcome,
    objects: i64,
}

#[derive(Serialize)]
struct RestoreIssue {
    code: &'static str,
    outcome: Outcome,
}

/// `nativePostgresRestoreReply`.
#[derive(Serialize)]
struct RestoreReply {
    #[serde(skip_serializing_if = "Option::is_none")]
    review: Option<Review>,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<RestoreResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    issue: Option<RestoreIssue>,
}

/// The restore header (`nativePostgresRestoreRequest`).
struct RestoreRequest {
    source: Source,
    destination: String,
    environment: String,
    review: Option<Review>,
}

/// `decodeNativeServerRestoreRequest` after the length: one object of unique keys and no nulls, for `engine`.
fn restore_request(data: &[u8], engine: &str) -> Result<RestoreRequest, Fail> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Header {
        #[serde(default)]
        operation: String,
        #[serde(default)]
        source: Option<Source>,
        #[serde(default)]
        destination: String,
        #[serde(default)]
        environment: String,
        #[serde(default)]
        review: Option<Review>,
    }
    let invalid = Err(Fail::RestoreInvalid);
    if std::str::from_utf8(data).is_err() || !crate::import_values::valid_surrogates(data) || !crate::request::strict_deep(data) {
        return invalid;
    }
    let Ok(header) = serde_json::from_slice::<Header>(data) else { return invalid };
    let Some(source) = header.source else { return invalid };
    // Go refuses a session time zone outside MySQL while decoding, and a path or plaintext before any work.
    if source.engine != engine || !source.direct_tls() || header.destination.is_empty() || header.environment.is_empty() {
        return invalid;
    }
    let (reviewing, applying) = if engine == "mysql" {
        ("native-mysql-restore-review", "native-mysql-restore-apply")
    } else {
        ("native-postgres-restore-review", "native-postgres-restore-apply")
    };
    match (header.operation.as_str(), &header.review) {
        (operation, None) if operation == reviewing && source.read_only => {}
        (operation, Some(review))
            if operation == applying && !source.read_only && review.destination == header.destination && review.environment == header.environment => {}
        _ => return invalid,
    }
    if let Some(review) = &header.review
        && (review.bytes <= 5
            || review.bytes > ARCHIVE_LIMIT as i64
            || review.objects.is_none_or(|objects| objects < 0)
            || !crate::migration::valid_digest(&review.digest))
    {
        return invalid;
    }
    Ok(RestoreRequest { source, destination: header.destination, environment: header.environment, review: header.review })
}

/// `validPostgresRestoreDatabase`.
fn valid_name(name: &str) -> bool {
    name.len() <= 63 && !name.trim().is_empty() && !name.chars().any(crate::policy::unsafe_character)
}

/// `authorizePostgresRestore`: a reviewed environment that the policy allows for both databases.
fn authorize(maintenance: &Source, destination: &str, environment: &str) -> Result<(), Fail> {
    let policy = crate::policy::current().map_err(|_| Fail::Denied)?;
    let ssh = maintenance.ssh_bastion.as_deref().unwrap_or_default();
    let allows = |database: &str| policy.allows(&maintenance.engine, &maintenance.host, maintenance.port, database, ssh, &maintenance.ssh_jumps, environment);
    if crate::policy::write_bit(environment) == 0 || !allows(&maintenance.database) || !allows(destination) {
        return Err(Fail::Denied);
    }
    Ok(())
}

/// The staged archive (`postgresRestoreArchive`).
struct Archive {
    path: PathBuf,
    digest: [u8; 32],
    size: u64,
    entries: i64,
}

/// `stagePostgresRestoreArchive`: the rest of stdin, verified, with its digest and TOC entries.
async fn stage(limits: &Limits, tools: &Tools, scratch: &Scratch, input: &mut tokio::io::Stdin) -> Result<Archive, Fail> {
    let path = scratch.0.join("snapshot.dump");
    let file = create_private(&path).map_err(|_| Fail::Failed)?;
    let mut file = tokio::fs::File::from_std(file);
    let mut digest = Sha256::new();
    let copy = async {
        let mut buffer = vec![0; COPY_BUFFER];
        let mut size = 0u64;
        loop {
            let read = match input.read(&mut buffer).await {
                Ok(0) => return Ok(size),
                Ok(read) => read,
                Err(_) => return Err(Fail::RestoreArchive),
            };
            if size + read as u64 > ARCHIVE_LIMIT {
                return Err(Fail::TooLarge);
            }
            file.write_all(&buffer[..read]).await.map_err(|_| Fail::RestoreArchive)?;
            digest.update(&buffer[..read]);
            size += read as u64;
        }
    };
    let copied = limits.guard(copy).await?;
    let closed = file.flush().await.and(file.sync_all().await).is_ok();
    let size = copied?;
    if !closed {
        return Err(Fail::RestoreArchive);
    }
    let verified = match verify_archive(limits, tools, &path).await {
        Ok(verified) => verified,
        Err(fail @ (Fail::TooLarge | Fail::Timeout | Fail::Cancelled)) => return Err(fail),
        Err(_) => return Err(limits.or(Fail::RestoreArchive)),
    };
    if verified != size {
        return Err(Fail::RestoreArchive);
    }
    // `countPostgresArchiveEntries`: the TOC lines that start with a digit.
    let mut toc = Vec::new();
    let directory = tools.restore.parent().unwrap_or(Path::new("/"));
    let text = path.to_string_lossy().into_owned();
    let list = command(&tools.restore, &["--format=custom", "--list", "--", &text], directory, &[]);
    let ran = run(limits, list, Sink::Buffer(&mut toc), 16 << 20, || {}).await?;
    if !ran.success {
        return Err(if ran.exceeded { Fail::TooLarge } else { Fail::RestoreArchive });
    }
    // bufio.Scanner refuses a line of its whole 64 KiB buffer.
    let lines: Vec<&[u8]> = toc.split(|byte| *byte == b'\n').collect();
    if lines.iter().any(|line| line.len() >= 64 << 10) {
        return Err(Fail::RestoreArchive);
    }
    let entries = lines.iter().filter(|line| line.first().is_some_and(u8::is_ascii_digit)).count() as i64;
    Ok(Archive { path, digest: digest.finalize().into(), size, entries })
}

/// `postgresRestoreIdentity`.
#[derive(Debug, Serialize)]
#[allow(non_snake_case)]
struct Identity {
    DatabaseOID: i64,
    RoleOID: i64,
    ServerVersion: i32,
    ServerAddress: String,
}

/// A maintenance session: read-only sessions ask the server to cancel an interrupted statement, as pgx does.
struct Maintenance {
    session: crate::postgres::Session,
    read_only: bool,
}

impl Maintenance {
    /// Run `work` within the limits; a stopped read-only statement is cancelled on the server.
    async fn sql<T>(&self, limits: &Limits, work: impl Future<Output = T>) -> Result<T, Fail> {
        let result = limits.guard(work).await;
        if result.is_err() && self.read_only {
            self.session.cancel().await;
        }
        result
    }
}

/// Connect for a restore (`connectWithOptions` with the five-minute query timeout): the session and the server
/// address it reached.
async fn connect(limits: &Limits, source: &Source) -> Result<(Maintenance, String), Fail> {
    let connected = limits.guard(crate::postgres::connect_with_peer(source, TIMEOUT)).await?;
    let (session, peer) = connected.map_err(|_| limits.or(Fail::Failed))?;
    Ok((Maintenance { session, read_only: source.read_only }, peer.to_string()))
}

/// `preparePostgresRestore`: everything a review reports, and what an apply builds on.
struct Prepared {
    tools: Tools,
    archive: Archive,
    maintenance: Maintenance,
    peer: String,
    identity: Identity,
    review: Review,
    // Last, so the files go only after the tools are done with them.
    scratch: Scratch,
}

async fn prepare(limits: &Limits, maintenance: &Source, input: &mut tokio::io::Stdin, destination: &str, environment: &str) -> Result<Prepared, Fail> {
    let invalid = Err(Fail::RestoreInvalid);
    if maintenance.uses_ssh()
        || !valid_name(&maintenance.database)
        || maintenance.database == destination
        || !valid_name(destination)
        || !valid_name(&maintenance.user)
        || requires_explicit_ca(maintenance)
    {
        return invalid;
    }
    if crate::policy::normalized_host(&maintenance.host).is_none() || maintenance.port == 0 {
        return invalid;
    }
    authorize(maintenance, destination, environment)?;
    limits.check()?;
    let tools = find_tools(limits).await;
    limits.check()?;
    let tools = tools?;
    require_trust(limits, maintenance, &tools.restore, "pg_restore").await?;
    let scratch = Scratch::new("dataflect-postgres-restore-").ok_or(Fail::Failed)?;
    let archive = stage(limits, &tools, &scratch, input).await?;
    if !plain(&maintenance.password) {
        return invalid;
    }
    let (session, peer) = connect(limits, maintenance).await?;
    let mut identity = inspect(limits, &session, maintenance, destination).await?;
    identity.ServerAddress = peer.clone();
    let mut review = Review {
        destination: destination.to_owned(),
        environment: environment.to_owned(),
        digest: String::new(),
        bytes: archive.size as i64,
        objects: Some(archive.entries),
    };
    review.digest = restore_digest(maintenance, &identity, &archive, &review);
    Ok(Prepared { tools, archive, maintenance: session, peer, identity, review, scratch })
}

/// `inspectPostgresRestoreTarget`: the maintenance database and login, a login that may create databases without
/// elevated privileges, and a destination that does not exist yet.
async fn inspect(limits: &Limits, maintenance: &Maintenance, source: &Source, destination: &str) -> Result<Identity, Fail> {
    const QUERY: &str = "SELECT d.oid::bigint, r.oid::bigint,
		pg_catalog.current_setting('server_version_num')::int,
		pg_catalog.current_setting('max_identifier_length')::int,
		r.rolcreatedb AND r.rolcanlogin AND NOT EXISTS (
			SELECT 1 FROM pg_catalog.pg_roles elevated
			WHERE (elevated.rolsuper OR elevated.rolcreaterole OR elevated.rolreplication
				OR elevated.rolbypassrls OR elevated.rolname IN
					('pg_execute_server_program','pg_read_server_files','pg_write_server_files'))
			AND pg_catalog.pg_has_role(r.oid,elevated.oid,'MEMBER')
		),
		EXISTS (SELECT 1 FROM pg_catalog.pg_database target WHERE target.datname::text = $3)
		FROM pg_catalog.pg_database d CROSS JOIN pg_catalog.pg_roles r
		WHERE d.datname::text = $1 AND d.datname::text = pg_catalog.current_database()
		  AND r.rolname::text = $2 AND r.rolname = current_user AND r.rolname = session_user
		  AND pg_catalog.current_setting('server_encoding') = 'UTF8'";
    let client = &maintenance.session.client;
    let answer = maintenance.sql(limits, client.query_opt(QUERY, &[&source.database, &source.user, &destination])).await?;
    let row = match answer {
        Ok(Some(row)) => row,
        Ok(None) => return Err(Fail::RestoreInvalid),
        Err(_) => return Err(limits.or(Fail::Failed)),
    };
    let read = || -> Option<(i64, i64, i32, i32, bool, bool)> {
        Some((row.try_get(0).ok()?, row.try_get(1).ok()?, row.try_get(2).ok()?, row.try_get(3).ok()?, row.try_get(4).ok()?, row.try_get(5).ok()?))
    };
    let (database, role, version, max_identifier, can_create, occupied) = read().ok_or(Fail::Failed)?;
    if destination.len() as i64 > i64::from(max_identifier) {
        return Err(Fail::RestoreInvalid);
    }
    if !can_create {
        return Err(Fail::Permissions);
    }
    if occupied {
        return Err(Fail::Occupied);
    }
    Ok(Identity { DatabaseOID: database, RoleOID: role, ServerVersion: version, ServerAddress: String::new() })
}

/// `postgresRestoreDigest`: the connection without credentials, the identities, TLS trust, the archive and the
/// review.
fn restore_digest(maintenance: &Source, identity: &Identity, archive: &Archive, review: &Review) -> String {
    #[derive(Serialize)]
    #[allow(non_snake_case)]
    struct Bound<'a> {
        Version: u8,
        Maintenance: crate::data::LayoutSource<'a>,
        Identity: &'a Identity,
        Trust: [u8; 32],
        Archive: [u8; 32],
        Destination: &'a str,
        Environment: &'a str,
        Bytes: i64,
        Objects: i64,
    }
    let trust =
        format!("{}\0{}", maintenance.ca_certificate_pem.as_deref().unwrap_or_default(), maintenance.client_certificate_pem.as_deref().unwrap_or_default());
    let encoded = crate::json::go_encode(&Bound {
        Version: 1,
        Maintenance: crate::data::LayoutSource::of(maintenance, false),
        Identity: identity,
        Trust: Sha256::digest(trust.as_bytes()).into(),
        Archive: archive.digest,
        Destination: &review.destination,
        Environment: &review.environment,
        Bytes: review.bytes,
        Objects: review.objects.unwrap_or_default(),
    })
    .unwrap_or_default();
    Sha256::digest(encoded.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `classifyPostgresRestoreCreation`.
fn creation_failure(error: &tokio_postgres::Error) -> (Outcome, Fail) {
    match crate::import::sqlstate(error) {
        Some("42P04") => (Outcome::BeforeCreation, Fail::Occupied),
        Some("42501") => (Outcome::BeforeCreation, Fail::Permissions),
        Some("22023" | "55006") => (Outcome::BeforeCreation, Fail::Failed),
        _ => (Outcome::Unknown, Fail::Failed),
    }
}

/// `restorePostgresBackupWithTools` after the review matched: create the database empty and closed, open it to
/// its owner only, restore the archive into it in one transaction, and confirm it.
async fn apply(limits: &Limits, maintenance: &Source, prepared: &Prepared, outcome: &Cell<Outcome>) -> Result<i64, Fail> {
    let review = &prepared.review;
    let mut target = maintenance.clone();
    target.database = review.destination.clone();
    let mut env = utility_connection(&target, &prepared.scratch)?;
    // Keep the TLS name for verification, but dial the address where the maintenance session created it.
    env.push(format!("PGHOSTADDR={}", prepared.peer));
    authorize(maintenance, &review.destination, &review.environment)?;
    limits.check()?;
    let session = &prepared.maintenance;
    let client = &session.session.client;
    let database = crate::data::quote(&review.destination);
    let created = session
        .sql(limits, client.batch_execute(&format!("CREATE DATABASE {database} WITH TEMPLATE template0 ALLOW_CONNECTIONS false CONNECTION LIMIT 1")))
        .await;
    match created {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            let (stopped, fail) = creation_failure(&error);
            outcome.set(stopped);
            return Err(fail);
        }
        // An interrupted creation is not a server error: its outcome is unknown.
        Err(_) => {
            outcome.set(Outcome::Unknown);
            return Err(Fail::Failed);
        }
    }
    outcome.set(Outcome::CreatedUnrestored);
    let query = "SELECT d.oid::bigint
		FROM pg_catalog.pg_database d
		WHERE d.datname::text = $1 AND d.datdba::bigint = $2
		  AND NOT d.datallowconn AND d.datconnlimit = 1";
    let row = session.sql(limits, client.query_one(query, &[&review.destination, &prepared.identity.RoleOID])).await?.map_err(|_| limits.or(Fail::Failed))?;
    let target_oid: i64 = row.try_get(0).map_err(|_| Fail::Failed)?;
    authorize(maintenance, &review.destination, &review.environment)?;
    for statement in [format!("REVOKE ALL PRIVILEGES ON DATABASE {database} FROM PUBLIC"), format!("ALTER DATABASE {database} ALLOW_CONNECTIONS true")] {
        session.sql(limits, client.batch_execute(&statement)).await?.map_err(|_| limits.or(Fail::Failed))?;
    }
    authorize(maintenance, &review.destination, &review.environment)?;
    // No archive-controlled creation, cleanup, ACLs or owners; the first error ends the one transaction.
    let path = prepared.archive.path.to_string_lossy().into_owned();
    let mut restore = command(
        &prepared.tools.restore,
        &[
            "--format=custom",
            "--no-password",
            "--dbname=application_name=DataflectRestore",
            "--single-transaction",
            "--exit-on-error",
            "--no-owner",
            "--no-acl",
            "--no-tablespaces",
            "--no-publications",
            "--no-subscriptions",
            "--no-security-labels",
            "--",
            &path,
        ],
        tool_directory(&prepared.tools.restore),
        &env,
    );
    in_scratch(&mut restore, &prepared.scratch.0);
    let started = Cell::new(false);
    let ran = run(limits, restore, Sink::Discard, u64::MAX, || {
        started.set(true);
        outcome.set(Outcome::Unknown);
    })
    .await?;
    if !started.get() || !ran.success {
        return Err(limits.or(Fail::Failed));
    }
    // The tool's success acknowledges its transaction; confirm the database, its owner and its catalog apart.
    target.read_only = true;
    let (verifier, peer) = connect(limits, &target).await?;
    if peer != prepared.peer {
        verifier.session.close().await;
        return Err(limits.or(Fail::Failed));
    }
    let count = "SELECT (
		SELECT count(*) FROM pg_catalog.pg_class c
		JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
		WHERE c.relkind IN ('r','p','v','m','f','S','i','I')
		  AND n.nspname NOT IN ('pg_catalog','information_schema')
		  AND pg_catalog.left(n.nspname::text, 3) <> 'pg_'
	)
	FROM pg_catalog.pg_database d
	WHERE d.datname::text = $1 AND d.datname::text = pg_catalog.current_database()
	  AND d.oid::bigint = $2 AND d.datdba::bigint = $3";
    let counted = verifier.sql(limits, verifier.session.client.query_one(count, &[&target.database, &target_oid, &prepared.identity.RoleOID])).await;
    let relations = match counted {
        Ok(Ok(row)) => row.try_get::<_, i64>(0).ok(),
        _ => None,
    };
    verifier.session.close().await;
    let relations = relations.ok_or_else(|| limits.or(Fail::Failed))?;
    outcome.set(Outcome::Restored);
    Ok(relations)
}

/// What a restore answers.
enum Restored {
    Review(Review),
    Result(i64),
}

/// `getNativeServerRestoreReply`.
async fn restore(limits: &Limits, engine: &str, outcome: &Cell<Outcome>) -> Result<Restored, Fail> {
    limits.check()?;
    let mut input = tokio::io::stdin();
    let header = limits
        .guard(async {
            let size = input.read_u32().await.ok()?;
            if size == 0 || size > HEADER_LIMIT {
                return None;
            }
            let mut data = vec![0; size as usize];
            input.read_exact(&mut data).await.ok()?;
            Some(data)
        })
        .await;
    let request = header.map(|data| data.ok_or(Fail::RestoreInvalid).and_then(|data| restore_request(&data, engine)));
    limits.check()?;
    let request = request??;
    if engine == "mysql" {
        let RestoreRequest { source, destination, environment, review } = &request;
        return mysql::restore(limits, source, &mut input, destination, environment, review.as_ref(), outcome).await;
    }
    let prepared = prepare(limits, &request.source, &mut input, &request.destination, &request.environment).await?;
    let result = match &request.review {
        None => Ok(Restored::Review(prepared.review.clone())),
        Some(review) if *review != prepared.review => Err(Fail::ReviewChanged),
        Some(_) => apply(limits, &request.source, &prepared, outcome).await.map(Restored::Result),
    };
    let Prepared { maintenance, scratch, .. } = prepared;
    maintenance.session.close().await;
    drop(scratch);
    result
}

/// The restore reply line (`getNativeServerRestoreReply`).
async fn restore_reply(limits: &Limits, engine: &str) -> Option<String> {
    let outcome = Cell::new(Outcome::BeforeCreation);
    let reply = match restore(limits, engine, &outcome).await {
        Ok(Restored::Review(review)) => RestoreReply { review: Some(review), result: None, issue: None },
        Ok(Restored::Result(objects)) => RestoreReply { review: None, result: Some(RestoreResult { outcome: Outcome::Restored, objects }), issue: None },
        Err(fail) => RestoreReply { review: None, result: None, issue: Some(RestoreIssue { code: fail.restore_code(), outcome: outcome.get() }) },
    };
    let mut line = crate::json::go_encode(&reply).ok()?;
    line.push('\n');
    Some(line)
}

/// `runServerRecoveryCLI` for `native-postgres-backup` and `--native-postgres-restore`: SIGTERM is caught before
/// the banner; a backup answers with frames and its exit status, a restore with one reply line.
pub fn run_command(operation: &str, banner: &[u8]) -> ExitCode {
    use std::io::Write;
    // The Windows cancellation event is opened before the banner and acknowledged after it.
    let Ok(negotiated) = crate::cancel_event::negotiate() else { return ExitCode::FAILURE };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return ExitCode::FAILURE };
    let code = runtime.block_on(async {
        let limits = Limits::start(TIMEOUT, true);
        let mut stdout = std::io::stdout();
        if stdout.write_all(banner).and_then(|()| stdout.flush()).is_err() {
            return 1;
        }
        if negotiated && stdout.write_all(crate::cancel_event::ACKNOWLEDGEMENT.as_bytes()).and_then(|()| stdout.flush()).is_err() {
            return 1;
        }
        if operation == BACKUP || operation == MYSQL_BACKUP {
            return match backup(&limits, operation).await {
                Ok(()) => 0,
                Err(fail) => fail.backup_exit(),
            };
        }
        let engine = if operation == MYSQL_RESTORE { "mysql" } else { "postgres" };
        let Some(line) = restore_reply(&limits, engine).await else { return 1 };
        let mut output = tokio::io::stdout();
        // Allow a second to report an outcome even after a stop, as Go's write deadline does.
        match tokio::time::timeout(Duration::from_secs(1) + limits.remaining(), write_out(&mut output, line.as_bytes())).await {
            Ok(Ok(())) => 0,
            _ => 1,
        }
    });
    runtime.shutdown_background();
    ExitCode::from(code)
}

/// `recoveryToolIdentity`.
#[derive(Serialize)]
struct ToolIdentity {
    version: u8,
    engine: &'static str,
    tool_version: String,
    dump_sha256: String,
    restore_sha256: String,
}

/// The file facts `recoveryToolFileUnchanged` compares.
#[derive(PartialEq, Eq)]
struct FileFacts {
    device: u64,
    inode: u64,
    mode: u32,
    size: u64,
    modified: Option<std::time::SystemTime>,
}

/// `os.SameFile`'s identity of an open file.
#[cfg(unix)]
fn identity(file: &std::fs::File) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata().ok()?;
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
fn identity(file: &std::fs::File) -> Option<(u64, u64)> {
    let (volume, high, low) = crate::win::identity(file)?;
    Some((u64::from(volume), (u64::from(high) << 32) | u64::from(low)))
}

#[cfg(not(any(unix, windows)))]
fn identity(_: &std::fs::File) -> Option<(u64, u64)> {
    None
}

/// `os.FileMode` as Go compares it: the Unix mode, or on Windows whether the file is read-only.
fn mode(metadata: &std::fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        std::os::unix::fs::MetadataExt::mode(metadata)
    }
    #[cfg(not(unix))]
    {
        u32::from(metadata.permissions().readonly())
    }
}

/// `os.Stat` of a path: what the file it names is now.
fn facts(path: &Path) -> Option<FileFacts> {
    let file = std::fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    let (device, inode) = identity(&file)?;
    Some(FileFacts { device, inode, mode: mode(&metadata), size: metadata.len(), modified: metadata.modified().ok() })
}

/// `hashRecoveryTool`: the digest of a regular file of up to 512 MiB, and what it was.
fn hash_tool(path: &Path) -> Option<(String, FileFacts)> {
    use std::io::Read;
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() || metadata.len() < 1 || metadata.len() > MAX_TOOL_BYTES {
        return None;
    }
    let stated = facts(path)?;
    let file = std::fs::File::open(path).ok()?;
    let opened = file.metadata().ok()?;
    if identity(&file)? != (stated.device, stated.inode) || !opened.is_file() {
        return None;
    }
    let mut hash = Sha256::new();
    let mut buffer = vec![0; COPY_BUFFER];
    let mut reader = file.take(metadata.len() + 1);
    let mut size = 0;
    loop {
        let read = reader.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
        size += read as u64;
    }
    if size != metadata.len() {
        return None;
    }
    Some((hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect(), stated))
}

/// `attestRecoveryToolIdentity`: both tools' digests, and a plain version that `version` reads while neither file
/// changes.
async fn attest(limits: &Limits, engine: &'static str, dump: &Path, restore: &Path, version: impl AsyncFnOnce() -> String) -> Option<ToolIdentity> {
    limits.check().ok()?;
    let (dump_sha256, dump_facts) = hash_tool(dump)?;
    limits.check().ok()?;
    let (restore_sha256, restore_facts) = hash_tool(restore)?;
    limits.check().ok()?;
    let version = version().await;
    let numbered = {
        let parts: Vec<&str> = version.split('.').collect();
        (2..=3).contains(&parts.len()) && parts.iter().all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    };
    let unchanged = |path: &Path, expected: &FileFacts| facts(path).is_some_and(|facts| facts == *expected);
    if limits.check().is_err() || !numbered || !unchanged(dump, &dump_facts) || !unchanged(restore, &restore_facts) {
        return None;
    }
    Some(ToolIdentity { version: 1, engine, tool_version: version, dump_sha256, restore_sha256 })
}

/// `selectedRecoveryToolIdentity`.
async fn tool_identity(limits: &Limits, engine: &'static str) -> Option<ToolIdentity> {
    if engine == "postgres" {
        let tools = find_tools(limits).await.ok()?;
        return attest(limits, engine, &tools.dump, &tools.restore, async || {
            let dump = tool_version(limits, &tools.dump, "pg_dump").await;
            let restore = tool_version(limits, &tools.restore, "pg_restore").await;
            if dump == restore { dump.split(' ').next().unwrap_or_default().to_owned() } else { String::new() }
        })
        .await;
    }
    let tools = mysql::find_tools(limits, engine).await.ok()?;
    attest(limits, engine, &tools.dump, &tools.restore, async || tools.version(limits, engine).await).await
}

/// `postgresRecoveryToolsAvailable`.
async fn postgres_tools_available(limits: &Limits) -> bool {
    let Ok(tools) = find_tools(limits).await else { return false };
    // Windows discovery has already run and compared both tools.
    if cfg!(windows) {
        return true;
    }
    let dump = tool_version(limits, &tools.dump, "pg_dump").await;
    !dump.is_empty() && dump == tool_version(limits, &tools.restore, "pg_restore").await
}

/// Write one JSON line to stdout.
fn print_line(value: &impl Serialize) -> ExitCode {
    use std::io::Write;
    let Ok(mut line) = serde_json::to_string(value) else { return ExitCode::FAILURE };
    line.push('\n');
    let mut stdout = std::io::stdout().lock();
    if stdout.write_all(line.as_bytes()).and_then(|()| stdout.flush()).is_ok() { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

/// `runRecoveryToolsDiagnostic`: with `--identity=<engine>` the selected tools' version and digests, otherwise
/// which engines have usable tools. Malformed arguments exit with 2.
pub fn tools_diagnostic(args: &[std::ffi::OsString]) -> ExitCode {
    const FLAG: &str = "--check-database-recovery-tools";
    let args: Vec<Option<&str>> = args.iter().map(|arg| arg.to_str()).collect();
    if args.is_empty() || args.len() > 2 || args[0] != Some(FLAG) {
        return ExitCode::from(2);
    }
    let engine = match args.get(1) {
        None => None,
        Some(arg) => match arg.and_then(|arg| arg.strip_prefix("--identity=")) {
            Some("postgres") => Some("postgres"),
            Some("mysql") => Some("mysql"),
            Some("mariadb") => Some("mariadb"),
            _ => return ExitCode::from(2),
        },
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return ExitCode::FAILURE };
    let code = runtime.block_on(async {
        let limits = Limits::start(VERSION_TIMEOUT, false);
        if let Some(engine) = engine {
            return match tool_identity(&limits, engine).await {
                Some(identity) => print_line(&identity),
                None => ExitCode::FAILURE,
            };
        }
        #[cfg(windows)]
        scratch_windows::cleanup_inactive();
        #[derive(Serialize)]
        struct Report {
            version: u8,
            postgres: bool,
            mysql: bool,
            mariadb: bool,
        }
        let (postgres, mysql, mariadb) =
            tokio::join!(postgres_tools_available(&limits), mysql::find_tools(&limits, "mysql"), mysql::find_tools(&limits, "mariadb"));
        print_line(&Report { version: 1, postgres, mysql: mysql.is_ok(), mariadb: mariadb.is_ok() })
    });
    runtime.shutdown_background();
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_lines_escape_as_in_go() {
        let source: Source = serde_json::from_value(serde_json::json!({
            "engine": "postgres", "host": "db:1", "port": 5432, "database": "a*b", "user": "u\\v", "password": "p:w*\\",
        }))
        .unwrap();
        assert_eq!(password_line(&source), "db\\:1:5432:a\\*b:u\\\\v:p\\:w\\*\\\\\n");
    }

    #[test]
    fn restore_headers_decode_as_in_go() {
        let base = serde_json::json!({
            "operation": "native-postgres-restore-review", "destination": "copy", "environment": "development",
            "source": {"engine": "postgres", "host": "127.0.0.1", "port": 5432, "database": "postgres", "user": "u", "read_only": true},
        });
        assert!(restore_request(base.to_string().as_bytes(), "postgres").is_ok());
        let review = serde_json::json!({"destination": "copy", "environment": "development", "digest": "0".repeat(64), "bytes": 6, "objects": 0});
        let mut apply = base.clone();
        apply["operation"] = "native-postgres-restore-apply".into();
        apply["source"]["read_only"] = false.into();
        apply["review"] = review.clone();
        assert!(restore_request(apply.to_string().as_bytes(), "postgres").is_ok());
        for broken in [
            r#"{"operation":"native-postgres-restore-review","operation":"x"}"#.to_owned(),
            base.to_string().replace("\"copy\"", "null"),
            base.to_string().replace("\"read_only\":true", "\"read_only\":true,\"mysql_session_time_zone\":\"+00:00\""),
            base.to_string().replace("5432", "5432.0"),
            base.to_string().replace("\"destination\":\"copy\",", ""),
            apply.to_string().replace(",\"objects\":0", ""),
            apply.to_string().replace("\"bytes\":6", "\"bytes\":5"),
            apply.to_string().replace("\"destination\":\"copy\",\"environment\"", "\"destination\":\"other\",\"environment\""),
            format!("{base} x"),
        ] {
            assert_eq!(restore_request(broken.as_bytes(), "postgres").err(), Some(Fail::RestoreInvalid), "{broken}");
        }
    }

    /// A backup refuses jump hosts as it refuses a bastion, also jump hosts without one.
    #[test]
    fn backups_refuse_ssh_routes() {
        let request = |route: serde_json::Value| {
            let mut request = serde_json::json!({
                "operation": BACKUP,
                "source": {"engine": "postgres", "host": "127.0.0.1", "port": 5432, "database": "app", "user": "u", "read_only": true},
            });
            for (key, value) in route.as_object().unwrap() {
                request["source"][key] = value.clone();
            }
            backup_request(request.to_string().as_bytes(), BACKUP).err()
        };
        assert_eq!(request(serde_json::json!({})), None);
        for route in [
            serde_json::json!({"ssh_bastion": "edge"}),
            serde_json::json!({"ssh_jumps": ["a"]}),
            serde_json::json!({"ssh_bastion": "edge", "ssh_jumps": ["a"]}),
        ] {
            assert_eq!(request(route.clone()), Some(Fail::Connection), "{route}");
        }
    }

    #[test]
    fn atoi_follows_go() {
        assert_eq!(go_atoi("+16"), Some(16));
        assert_eq!(go_atoi("-3"), Some(-3));
        assert_eq!(go_atoi("1 6"), None);
        assert_eq!(go_atoi(""), None);
    }

    /// Pinned while the Go build still matched it byte for byte in the live tests.
    #[test]
    fn the_review_digest_is_pinned() {
        let maintenance: Source = serde_json::from_value(serde_json::json!({
            "engine": "postgres", "host": "db.example.com", "port": 5433, "database": "postgres", "user": "maintainer",
            "password": "secret", "ca_certificate_pem": "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n",
            "client_certificate_pem": "-----BEGIN CERTIFICATE-----\nMIID\n-----END CERTIFICATE-----\n",
        }))
        .unwrap();
        let identity = Identity { DatabaseOID: 5, RoleOID: 16384, ServerVersion: 170_002, ServerAddress: "10.0.0.5:5433".into() };
        let archive = Archive { path: PathBuf::from("/tmp/snapshot.dump"), digest: [7; 32], size: 4096, entries: 12 };
        let review: Review = serde_json::from_value(serde_json::json!({
            "destination": "geri_yüklenen", "environment": "production", "bytes": 4096, "objects": 12,
        }))
        .unwrap();
        assert_eq!(restore_digest(&maintenance, &identity, &archive, &review), "fe7593741138c8d0f1373d1cfcaccccdc157d474ebf83c5ab055e0ab83333666");
    }
}
