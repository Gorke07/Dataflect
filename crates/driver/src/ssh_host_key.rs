//! SSH host keys the app can approve (stage 2 of `docs/design/2026-12-21-ssh-atlama.md`).
//!
//! Every hop of a forwarding runs with `KnownHostsCommand` pointing at this driver in its report mode
//! ([`REPORT_ARGUMENT`]). OpenSSH runs that command after reading its known_hosts files and hands it the key the
//! server presented on the real connection path, through the chain. The report mode records that key in a private
//! directory and prints nothing, so OpenSSH still finds no key from the command and strict checking decides as
//! before. Only after a forwarding failed does the driver look at the records: a hop whose presented key is in none
//! of the client's files, while the host has no key at all, is `host_key_unknown`; a host that has other keys is
//! `host_key_changed`. Everything ambiguous stays the generic `connection_failed`. OpenSSH's own error text is never
//! read.
//!
//! The whole mode is opt-in: only when the app names its own known_hosts file ([`TRUST_FILE_ENV`]) does a hop get
//! the command and the app file. Without it the command line and every reply are those of stage 1.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::Serialize;

/// The hidden mode OpenSSH runs as `KnownHostsCommand`.
pub const REPORT_ARGUMENT: &str = "--ssh-known-hosts-report";
/// The app's own known_hosts file: absolute, and a regular owner-only file if it exists.
pub const TRUST_FILE_ENV: &str = "DATAFLECT_SSH_KNOWN_HOSTS";
/// The private directory the report mode writes its records to, one per hop.
const RECORD_DIR_ENV: &str = "DATAFLECT_SSH_HOST_KEY_DIR";
/// The variables that carry an inner hop's `KnownHostsCommand` and `UserKnownHostsFile` values, by hop index.
pub(crate) const COMMAND_ENV: &str = "DATAFLECT_SSH_KNOWN_HOSTS_COMMAND_";
pub(crate) const FILES_ENV: &str = "DATAFLECT_SSH_KNOWN_HOSTS_FILES_";

/// Host key types a server may present that the app can show and store. Certificates are not among them: a host
/// certificate is checked against a `@cert-authority` line, which is the user's to manage.
const KEY_TYPES: [&str; 7] = [
    "ssh-ed25519",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "ssh-rsa",
    "sk-ssh-ed25519@openssh.com",
    "sk-ecdsa-sha2-nistp256@openssh.com",
];
/// The longest base64 key accepted: far above a 16384-bit RSA key.
const KEY_LIMIT: usize = 16 * 1024;
/// The longest known_hosts name accepted.
const NAME_LIMIT: usize = 1024;
/// The most stored keys a `host_key_changed` reply lists.
const KNOWN_LIMIT: usize = 4;
/// Bounds for the helper processes (`ssh -G`, `ssh-keygen -F`).
const HELPER_TIMEOUT: Duration = Duration::from_secs(5);
const HELPER_OUTPUT_LIMIT: usize = 1 << 20;

/// A key a server presented, or one read from a known_hosts file: its type and blob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Key {
    key_type: String,
    blob: Vec<u8>,
}

impl Key {
    /// A key from its type name and standard (padded) base64, checked: an allowed type, bounded, and a blob whose
    /// own type name matches.
    pub(crate) fn parse(key_type: &str, base64: &str) -> Option<Self> {
        if !KEY_TYPES.contains(&key_type) || base64.is_empty() || base64.len() > KEY_LIMIT {
            return None;
        }
        let blob = base64::engine::general_purpose::STANDARD.decode(base64).ok()?;
        let length = u32::from_be_bytes(blob.get(..4)?.try_into().ok()?) as usize;
        (blob.get(4..4usize.checked_add(length)?)? == key_type.as_bytes()).then(|| Self { key_type: key_type.to_owned(), blob })
    }

    /// OpenSSH's fingerprint: `SHA256:` and the unpadded base64 of the blob's SHA-256.
    pub(crate) fn fingerprint(&self) -> String {
        use sha2::Digest;
        format!("SHA256:{}", base64::engine::general_purpose::STANDARD_NO_PAD.encode(sha2::Sha256::digest(&self.blob)))
    }

    fn base64(&self) -> String {
        base64::engine::general_purpose::STANDARD.encode(&self.blob)
    }
}

/// Whether `name` may be shown and written as the host field of a known_hosts line exactly as OpenSSH looked it up
/// (`%H`): a host name, an address, `[host]:port` or a `HostKeyAlias`. Anything that a known_hosts line reads as a
/// pattern, a list, a marker or a hash is refused, and so is whitespace.
pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= NAME_LIMIT
        && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b':' | b'[' | b']'))
        && !name.starts_with(['-', '.'])
}

/// The report mode: record the key a server presented for one hop and print nothing. It always exits 0, whatever
/// it was given: a failure here must neither trust a key nor end a working connection.
pub fn report(args: &[OsString]) -> ExitCode {
    let _ = record(args, std::env::var_os(RECORD_DIR_ENV).as_deref().map(Path::new));
    ExitCode::SUCCESS
}

/// The arguments OpenSSH passes (`<flag> <hop> %I %H %t %K %f`), validated, then one record in `dir`. Only the
/// `HOSTNAME` lookup is recorded: `ORDER` carries no key, and `ADDRESS` (CheckHostIP) is not classified.
fn record(args: &[OsString], dir: Option<&Path>) -> Option<()> {
    let args = args.iter().map(|arg| arg.to_str()).collect::<Option<Vec<_>>>()?;
    let [flag, hop, intent, name, key_type, key, fingerprint] = args[..] else { return None };
    if flag != REPORT_ARGUMENT || intent != "HOSTNAME" {
        return None;
    }
    let hop = parse_hop(hop)?;
    let key = Key::parse(key_type, key)?;
    if !valid_name(name) || key.fingerprint() != fingerprint {
        return None;
    }
    let dir = dir.filter(|dir| private_dir(dir))?;
    let content = Record { name: name.to_owned(), key }.text(hop);
    // Publish the record whole under its final name, and only the first one for a hop.
    let staged = dir.join(format!(".hop-{hop}-{}", std::process::id()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let written = options.open(&staged).and_then(|mut file| std::io::Write::write_all(&mut file, content.as_bytes()));
    let published = written.and_then(|()| std::fs::hard_link(&staged, dir.join(format!("hop-{hop}"))));
    let _ = std::fs::remove_file(&staged);
    published.ok()
}

fn parse_hop(text: &str) -> Option<usize> {
    let hop: usize = text.parse().ok().filter(|_| text.len() == 1 && text.bytes().all(|byte| byte.is_ascii_digit()))?;
    (hop <= crate::ssh::MAX_JUMPS).then_some(hop)
}

/// A directory only this user can use: not a link, owned by this user, closed to everyone else.
fn private_dir(dir: &Path) -> bool {
    dir.is_absolute() && std::fs::symlink_metadata(dir).is_ok_and(|metadata| metadata.is_dir() && owner_only(&metadata))
}

#[cfg(unix)]
fn owner_only(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid only reads the process's credentials.
    metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 == 0
}

#[cfg(not(unix))]
fn owner_only(_: &std::fs::Metadata) -> bool {
    false
}

/// One hop's record: the known_hosts name OpenSSH looked up and the key the server presented.
#[derive(Debug, PartialEq, Eq)]
struct Record {
    name: String,
    key: Key,
}

impl Record {
    fn text(&self, hop: usize) -> String {
        format!("v1\n{hop}\n{}\n{}\n{}\n", self.name, self.key.key_type, self.key.base64())
    }

    /// A record as [`Record::text`] wrote it for `hop`, checked again: the file is read back by another process.
    fn parse(text: &str, hop: usize) -> Option<Self> {
        let mut lines = text.strip_suffix('\n')?.split('\n');
        let (Some("v1"), Some(number), Some(name), Some(key_type), Some(key), None) =
            (lines.next(), lines.next(), lines.next(), lines.next(), lines.next(), lines.next())
        else {
            return None;
        };
        (parse_hop(number)? == hop && valid_name(name)).then_some(())?;
        Some(Self { name: name.to_owned(), key: Key::parse(key_type, key)? })
    }
}

/// A fresh owner-only directory for one forwarding's records, removed with the last handle. The password sign-in
/// (`ssh_askpass`) keeps its socket in one too.
#[derive(Debug)]
pub(crate) struct RecordDir(PathBuf);

impl RecordDir {
    #[cfg(unix)]
    pub(crate) fn create() -> Option<Self> {
        use std::os::unix::ffi::{OsStrExt, OsStringExt};
        // The driver's environment is cleared, so this is normally /tmp. mkdtemp picks an unused name and creates
        // the directory with mode 0700 in one step, so nobody else can own or pre-create it.
        let mut template = std::env::temp_dir().join("dataflect-ssh-XXXXXX").into_os_string().into_vec();
        if !std::path::Path::new(std::ffi::OsStr::from_bytes(&template)).is_absolute() || template.contains(&0) {
            return None;
        }
        template.push(0);
        // SAFETY: the template is a writable, NUL-terminated buffer that mkdtemp only rewrites in place.
        if unsafe { libc::mkdtemp(template.as_mut_ptr().cast()) }.is_null() {
            return None;
        }
        template.pop();
        let dir = Self(PathBuf::from(OsString::from_vec(template)));
        private_dir(&dir.0).then_some(dir)
    }

    #[cfg(not(unix))]
    pub(crate) fn create() -> Option<Self> {
        None
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    fn read(&self, hop: usize) -> Option<Record> {
        let path = self.0.join(format!("hop-{hop}"));
        let metadata = std::fs::symlink_metadata(&path).ok()?;
        if !metadata.is_file() || !owner_only(&metadata) {
            return None;
        }
        let mut text = String::new();
        std::fs::File::open(path).ok()?.take(4 * KEY_LIMIT as u64).read_to_string(&mut text).ok()?;
        Record::parse(&text, hop)
    }
}

impl Drop for RecordDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A path as one double-quoted word of an OpenSSH option, or nothing when it cannot be written safely. OpenSSH splits
/// such values with its own quoting rules and expands `%` tokens (and `${}` in some options) in them later, so `%`
/// is doubled where it is expanded and anything quoting or expansion could change is refused.
fn quoted(path: &str, expands_percent: bool) -> Option<String> {
    let refused = |char: char| char.is_control() || matches!(char, '"' | '\'' | '\\' | '$') || (!expands_percent && char == '%');
    (path.starts_with('/') && !path.chars().any(refused)).then(|| format!("\"{}\"", if expands_percent { path.replace('%', "%%") } else { path.to_owned() }))
}

/// The app's trust file and the means to capture keys, when the app asked for host key approval.
#[derive(Debug)]
pub(crate) struct Capture {
    trust_file: PathBuf,
    /// The trust file as a word of `UserKnownHostsFile`.
    trust_word: String,
    /// The report command's first word (this driver), or none when the driver's path cannot be written into an
    /// option: approved keys still count then, but nothing new can be reported.
    report: Option<String>,
    keygen: PathBuf,
    /// Each hop's resolved client settings, read once per bastion with `ssh -G`.
    hops: OnceLock<Arc<Vec<Option<Hop>>>>,
}

impl Capture {
    /// The capture the environment asks for: none without [`TRUST_FILE_ENV`]; refused when the trust file is not an
    /// absolute path to an owner-only regular file or to nothing yet.
    #[cfg(unix)]
    pub(crate) fn configure(ssh: &Path) -> Result<Option<Arc<Self>>, crate::ssh::SshIssue> {
        let Some(trust_file) = std::env::var_os(TRUST_FILE_ENV).filter(|path| !path.is_empty()).map(PathBuf::from) else { return Ok(None) };
        let unavailable = crate::ssh::SshIssue::ClientUnavailable;
        match std::fs::symlink_metadata(&trust_file) {
            Ok(metadata) if metadata.is_file() && owner_only(&metadata) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            _ => return Err(unavailable),
        }
        let trust_word = trust_file.to_str().and_then(|path| quoted(path, true)).ok_or(unavailable)?;
        let keygen = ssh.with_file_name("ssh-keygen");
        if !std::fs::metadata(&keygen).is_ok_and(|metadata| metadata.is_file()) {
            return Err(unavailable);
        }
        // OpenSSH runs the command's first word as given, without `%` expansion (checked with a `%` in the path).
        let report = std::env::current_exe()
            .and_then(|path| path.canonicalize())
            .ok()
            .filter(|path| std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()))
            .and_then(|path| path.to_str().and_then(|path| quoted(path, false)));
        Ok(Some(Arc::new(Self { trust_file, trust_word, report, keygen, hops: OnceLock::new() })))
    }

    /// Windows: compiled, not run, so host key approval stays closed there.
    #[cfg(not(unix))]
    pub(crate) fn configure(_: &Path) -> Result<Option<Arc<Self>>, crate::ssh::SshIssue> {
        Ok(None)
    }

    /// The per-hop options of one forwarding and the run that classifies its failure. `aliases` are the hops in
    /// order, the bastion last; `client` runs `ssh -G` for one alias.
    pub(crate) fn plan(&self, aliases: &[String], client: impl Fn(&str) -> std::process::Command) -> Plan {
        let hops = self.hops.get_or_init(|| Arc::new(aliases.iter().map(|alias| Hop::resolve(alias, client(alias))).collect())).clone();
        let dir = self.report.as_ref().and_then(|_| RecordDir::create());
        let options = hops
            .iter()
            .enumerate()
            .map(|(index, hop)| HopOptions {
                known_hosts_command: dir.as_ref().zip(self.report.as_ref()).map(|(_, report)| format!("{report} {REPORT_ARGUMENT} {index} %I %H %t %K %f")),
                user_known_hosts_files: hop.as_ref().map(|hop| hop.user_words.iter().chain([&self.trust_word]).cloned().collect::<Vec<_>>().join(" ")),
            })
            .collect();
        let run = dir.map(|dir| Arc::new(Run { dir, hops, keygen: self.keygen.clone(), trust_file: self.trust_file.clone() }));
        Plan { hops: options, run }
    }
}

/// One hop's client settings as `ssh -G` resolved them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Hop {
    alias: String,
    /// The name OpenSSH looks the host up by: the `HostKeyAlias`, the host name, or `[host]:port` off port 22.
    name: String,
    /// Off port 22 without a `HostKeyAlias`, OpenSSH also accepts the presented key filed under the bare host name
    /// (checked: a matching `127.0.0.1` line let a client to port 55305 in), though another key there does not make
    /// the key changed (the same client then said no key was known). So a match here means the hop passed.
    bare: Option<String>,
    host: String,
    port: u16,
    user_files: Vec<PathBuf>,
    /// The user files, each as one quoted word of `UserKnownHostsFile`.
    user_words: Vec<String>,
    global_files: Vec<PathBuf>,
    /// A setting whose effect the classification does not model: such a hop is never reported.
    unmodelled: bool,
}

impl Hop {
    /// The hop's settings, or none when they cannot be restated exactly: then the hop keeps its own files, gets no
    /// app file and is never classified.
    fn resolve(alias: &str, mut command: std::process::Command) -> Option<Self> {
        let (0, output) = bounded_output(&mut command)? else { return None };
        Self::parse(alias, std::str::from_utf8(&output).ok()?, |path| path.exists())
    }

    fn parse(alias: &str, output: &str, exists: impl Fn(&Path) -> bool) -> Option<Self> {
        let value = |key: &str| output.lines().find_map(|line| line.strip_prefix(key).and_then(|rest| rest.strip_prefix(' ')));
        let host = value("hostname")?.to_owned();
        let port: u16 = value("port")?.parse().ok()?;
        let (name, bare) = match value("hostkeyalias") {
            Some(alias) => (alias.to_owned(), None),
            None if port == 22 => (host.clone(), None),
            None => (format!("[{host}]:{port}"), Some(host.clone())),
        };
        let user_files = files(value("userknownhostsfile")?, &exists)?;
        let global_files = files(value("globalknownhostsfile")?, &exists)?;
        let user_words = user_files.iter().map(|path| path.to_str().and_then(|path| quoted(path, true))).collect::<Option<Vec<_>>>()?;
        // CheckHostIP adds a lookup by address that is not classified; RevokedHostKeys refuses keys no file shows.
        let unmodelled = value("checkhostip") != Some("no") || value("revokedhostkeys").is_some_and(|value| value != "none");
        (valid_name(&name) && valid_name(&host)).then(|| Self {
            alias: alias.to_owned(),
            name,
            bare,
            host,
            port,
            user_files,
            user_words,
            global_files,
            unmodelled,
        })
    }

    /// Every file the hop's client reads, in order: the user's, the app's, the global ones.
    fn files<'a>(&'a self, trust_file: &'a Path) -> impl Iterator<Item = &'a Path> {
        self.user_files.iter().map(PathBuf::as_path).chain([trust_file]).chain(self.global_files.iter().map(PathBuf::as_path))
    }
}

/// A list of known_hosts files as `ssh -G` prints it: expanded, separated by single spaces, and unquoted, so a path
/// with a space in it cannot be told apart from two paths. The list is taken only when every word is absolute and
/// no run of consecutive words joined by spaces names an existing file; a misread path that does not exist holds no
/// keys, so it cannot change what the classification finds.
fn files(list: &str, exists: impl Fn(&Path) -> bool) -> Option<Vec<PathBuf>> {
    let words: Vec<&str> = list.split(' ').collect();
    if words.iter().any(|word| !word.starts_with('/')) {
        return None;
    }
    for start in 0..words.len() {
        for end in start + 2..=words.len() {
            if exists(Path::new(&words[start..end].join(" "))) {
                return None;
            }
        }
    }
    Some(words.into_iter().map(PathBuf::from).collect())
}

/// What one forwarding's hops get on top of the fixed options.
#[derive(Debug)]
pub(crate) struct Plan {
    pub(crate) hops: Vec<HopOptions>,
    pub(crate) run: Option<Arc<Run>>,
}

impl Plan {
    /// The variable that tells the report mode where to write.
    pub(crate) fn environment(&self) -> Option<(String, String)> {
        let dir = self.run.as_ref()?.dir.0.to_str()?;
        Some((RECORD_DIR_ENV.to_owned(), dir.to_owned()))
    }
}

/// One hop's `KnownHostsCommand` and `UserKnownHostsFile` values, when it gets them.
#[derive(Debug, Default)]
pub(crate) struct HopOptions {
    pub(crate) known_hosts_command: Option<String>,
    pub(crate) user_known_hosts_files: Option<String>,
}

/// One forwarding's records and what is needed to classify them.
#[derive(Debug)]
pub(crate) struct Run {
    dir: RecordDir,
    hops: Arc<Vec<Option<Hop>>>,
    keygen: PathBuf,
    trust_file: PathBuf,
}

impl Run {
    /// Why the forwarding failed before the database answered, as far as the records tell. Hops are checked in
    /// order: a hop whose presented key is on file passed, so the first one whose key is not is the hop OpenSSH
    /// refused. A hop without a record never got as far as its key; then the failure is something else.
    pub(crate) fn classify(&self) -> crate::ssh::SshIssue {
        self.classify_from(0)
    }

    /// As [`Run::classify`], from hop `first` on: an SSH master for hop `first` reaches it through the masters of
    /// the hops before it, which exchange no keys in that run and so leave no records.
    pub(crate) fn classify_from(&self, first: usize) -> crate::ssh::SshIssue {
        let generic = crate::ssh::SshIssue::ConnectionFailed;
        for (index, hop) in self.hops.iter().enumerate().skip(first) {
            let (Some(record), Some(hop)) = (self.dir.read(index), hop) else { return generic };
            if record.name != hop.name || hop.unmodelled {
                return generic;
            }
            let Some(known) = self.known(hop, &hop.name) else { return generic };
            if known.iter().any(|entry| entry.key == record.key) {
                continue;
            }
            if let Some(bare) = &hop.bare {
                let Some(bare_known) = self.known(hop, bare) else { return generic };
                if bare_known.iter().any(|entry| entry.key == record.key) {
                    continue;
                }
            }
            let fingerprint = record.key.fingerprint();
            let base = HostKey {
                hop: index,
                alias: hop.alias.clone(),
                known_hosts_name: hop.name.clone(),
                host: hop.host.clone(),
                port: hop.port,
                key_type: record.key.key_type.clone(),
                fingerprint,
                key: None,
                known: Vec::new(),
            };
            let changed = !known.is_empty();
            let key = if changed {
                let known = known
                    .into_iter()
                    .take(KNOWN_LIMIT)
                    .map(|entry| KnownKey { fingerprint: entry.key.fingerprint(), key_type: entry.key.key_type, file: entry.file })
                    .collect();
                HostKey { known, ..base }
            } else {
                HostKey { key: Some(record.key.base64()), ..base }
            };
            return within_budget(key, changed).unwrap_or(generic);
        }
        generic
    }

    /// The keys the hop's files hold for `name`, or none when any file cannot be read with certainty.
    fn known(&self, hop: &Hop, name: &str) -> Option<Vec<Entry>> {
        let mut entries = Vec::new();
        for file in hop.files(&self.trust_file) {
            match std::fs::metadata(file) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return None,
                Ok(_) => {}
            }
            let file_text = file.to_str()?;
            let mut command = std::process::Command::new(&self.keygen);
            command.args(["-F", name, "-f", file_text]).env_clear().env("LC_ALL", "C").current_dir("/");
            match bounded_output(&mut command)? {
                (0, output) => entries.extend(lookup(std::str::from_utf8(&output).ok()?, file_text)?),
                (1, _) => {}
                _ => return None,
            }
        }
        Some(entries)
    }
}

/// The most bytes the `ssh_issue` of a host key reply may take: the app reads some replies (a profile check, a
/// write's receipt) within 4096 bytes, and a larger one would reach it as an invalid reply rather than as this issue.
const REPLY_BUDGET: usize = 3584;

/// The issue for `key`, or none when its reply would not fit [`REPLY_BUDGET`] (very long file paths, an outsized RSA
/// key): then the generic failure is the honest answer.
fn within_budget(key: HostKey, changed: bool) -> Option<crate::ssh::SshIssue> {
    // The issue outlives this call inside `Copy` error values; a driver answers one request and exits, and a failed
    // dial happens a handful of times at most, so the few bytes are leaked rather than counted.
    let key: &'static HostKey = Box::leak(Box::new(key));
    let issue = if changed { crate::ssh::SshIssue::HostKeyChanged(key) } else { crate::ssh::SshIssue::HostKeyUnknown(key) };
    let reply = serde_json::json!({"ssh_issue": issue, "error": issue.text()});
    (crate::json::go_encoded_len(&reply) <= REPLY_BUDGET).then_some(issue)
}

/// One key on file for a host.
#[derive(Debug, PartialEq, Eq)]
struct Entry {
    file: String,
    key: Key,
}

/// The keys `ssh-keygen -F` printed for one file. A marker (`@revoked`, `@cert-authority`) or a line that does not
/// read as a plain key makes the whole lookup ambiguous.
fn lookup(output: &str, file: &str) -> Option<Vec<Entry>> {
    let mut entries = Vec::new();
    for line in output.lines().filter(|line| !line.trim().is_empty() && !line.starts_with('#')) {
        let mut fields = line.split_whitespace();
        let (Some(names), Some(key_type), Some(key)) = (fields.next(), fields.next(), fields.next()) else { return None };
        if names.starts_with('@') {
            return None;
        }
        entries.push(Entry { file: file.to_owned(), key: Key::parse(key_type, key)? });
    }
    Some(entries)
}

/// A helper's exit code and standard output, bounded in time and size; none if it could not run, ran too long, was
/// killed or printed too much.
fn bounded_output(command: &mut std::process::Command) -> Option<(i32, Vec<u8>)> {
    bounded(command.stdout(Stdio::piped()).stderr(Stdio::null()), false)
}

/// As [`bounded_output`], but reading the helper's standard error: `ssh -V` prints its version there.
pub(crate) fn bounded_stderr(command: &mut std::process::Command) -> Option<(i32, Vec<u8>)> {
    bounded(command.stdout(Stdio::null()).stderr(Stdio::piped()), true)
}

fn bounded(command: &mut std::process::Command, from_stderr: bool) -> Option<(i32, Vec<u8>)> {
    let mut child = command.stdin(Stdio::null()).spawn().ok()?;
    let stdout: Box<dyn Read + Send> = if from_stderr { Box::new(child.stderr.take()?) } else { Box::new(child.stdout.take()?) };
    let reader = std::thread::spawn(move || {
        let mut output = Vec::new();
        let _ = stdout.take(HELPER_OUTPUT_LIMIT as u64 + 1).read_to_end(&mut output);
        output
    });
    let deadline = Instant::now() + HELPER_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(2)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let output = reader.join().ok()?;
    (output.len() <= HELPER_OUTPUT_LIMIT).then_some(())?;
    Some((status?.code()?, output))
}

/// The host key of a reply's `host_key_unknown` or `host_key_changed` issue.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct HostKey {
    /// The hop's place in the chain: jump hosts from 0, the bastion last.
    hop: usize,
    alias: String,
    /// The name to store the key under, exactly as OpenSSH looked it up.
    known_hosts_name: String,
    host: String,
    port: u16,
    key_type: String,
    fingerprint: String,
    /// The presented key, for an unknown key only: what the app stores once the user approves it.
    #[serde(skip_serializing_if = "Option::is_none")]
    key: Option<String>,
    /// The keys on file for the host, for a changed key only.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    known: Vec<KnownKey>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct KnownKey {
    key_type: String,
    fingerprint: String,
    file: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    const ED25519: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIO4OcnAqun4qx3msCUJ1pjByGeslO4ijo9ZnDon13rEm";
    const ED25519_FINGERPRINT: &str = "SHA256:OGOam+TDw2mki3BeKFQa1sHrBxCUAbtHOLXfdS6TMts";

    fn args(words: &[&str]) -> Vec<OsString> {
        words.iter().map(OsString::from).collect()
    }

    fn private_tempdir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(dir.path(), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        dir
    }

    /// The fingerprint is OpenSSH's own, for every key type ssh-keygen makes.
    #[cfg(unix)]
    #[test]
    fn fingerprints_match_ssh_keygen() {
        assert_eq!(Key::parse("ssh-ed25519", ED25519).unwrap().fingerprint(), ED25519_FINGERPRINT);
        let Ok(keygen) = std::process::Command::new("/usr/bin/ssh-keygen").arg("-?").output() else { return };
        drop(keygen);
        let dir = tempfile::tempdir().unwrap();
        for (kind, bits) in [("ed25519", None), ("ecdsa", Some("256")), ("ecdsa", Some("384")), ("ecdsa", Some("521")), ("rsa", Some("3072"))] {
            let path = dir.path().join(format!("{kind}{}", bits.unwrap_or_default()));
            let path = path.to_str().unwrap();
            let mut command = std::process::Command::new("/usr/bin/ssh-keygen");
            command.args(["-q", "-t", kind, "-N", "", "-C", "", "-f", path]);
            if let Some(bits) = bits {
                command.args(["-b", bits]);
            }
            assert!(command.status().unwrap().success());
            let public = std::fs::read_to_string(format!("{path}.pub")).unwrap();
            let mut fields = public.split_whitespace();
            let key = Key::parse(fields.next().unwrap(), fields.next().unwrap()).unwrap();
            let listed = std::process::Command::new("/usr/bin/ssh-keygen").args(["-l", "-E", "sha256", "-f", &format!("{path}.pub")]).output().unwrap();
            let listed = String::from_utf8(listed.stdout).unwrap();
            assert_eq!(listed.split_whitespace().nth(1), Some(key.fingerprint().as_str()), "{kind}");
        }
    }

    #[test]
    fn keys_are_checked() {
        assert!(Key::parse("ssh-ed25519", ED25519).is_some());
        // The blob names another type, an unknown or certificate type, bad or unpadded base64, too long.
        assert!(Key::parse("ssh-rsa", ED25519).is_none());
        assert!(Key::parse("ssh-ed25519-cert-v01@openssh.com", ED25519).is_none());
        assert!(Key::parse("ssh-dss", ED25519).is_none());
        assert!(Key::parse("ssh-ed25519", &ED25519[..ED25519.len() - 1]).is_none());
        assert!(Key::parse("ssh-ed25519", &format!("{ED25519}!")).is_none());
        assert!(Key::parse("ssh-ed25519", "").is_none());
        assert!(Key::parse("ssh-ed25519", "AAAA").is_none());
        assert!(Key::parse("ssh-ed25519", &"A".repeat(KEY_LIMIT + 4)).is_none());
        assert!(Key::parse("ssh-ed25519", "AAAAC3NzaC1lZDI1NTE5").is_some_and(|key| key.blob.len() == 15));
        assert!(Key::parse("ssh-ed25519", "AAAAC3NzaC1lZDI1NTE=").is_none());
    }

    #[test]
    fn names_are_plain_known_hosts_hosts() {
        for name in ["db.example", "[127.0.0.1]:2222", "myalias", "::1", "[::1]:22", "a_b-c"] {
            assert!(valid_name(name), "{name}");
        }
        for name in ["", "a b", "a,b", "*.example", "!a", "@revoked", "|1|abc=|def=", "a#b", "-a", ".a", "a\n", "fe80::1%en0", &"a".repeat(1025)] {
            assert!(!valid_name(name), "{name:?}");
        }
    }

    /// The report mode writes one record for a `HOSTNAME` lookup with a valid key and fingerprint, nothing for
    /// anything else, and the first record of a hop stays.
    #[cfg(unix)]
    #[test]
    fn the_report_mode_records_only_valid_hostname_lookups() {
        let dir = private_tempdir();
        let good = |hop: &str, name: &str| args(&[REPORT_ARGUMENT, hop, "HOSTNAME", name, "ssh-ed25519", ED25519, ED25519_FINGERPRINT]);
        for refused in [
            args(&[REPORT_ARGUMENT, "0", "ORDER", "[h]:1", "NONE", "NONE", "NONE"]),
            args(&[REPORT_ARGUMENT, "0", "ADDRESS", "127.0.0.1", "ssh-ed25519", ED25519, ED25519_FINGERPRINT]),
            args(&[REPORT_ARGUMENT, "0", "HOSTNAME", "[h]:1", "ssh-ed25519", ED25519, "SHA256:wrong"]),
            args(&[REPORT_ARGUMENT, "0", "HOSTNAME", "[h]:1", "ssh-rsa", ED25519, ED25519_FINGERPRINT]),
            args(&[REPORT_ARGUMENT, "0", "HOSTNAME", "[h]:1", "ssh-ed25519", ED25519]),
            args(&[REPORT_ARGUMENT, "0", "HOSTNAME", "[h]:1", "ssh-ed25519", ED25519, ED25519_FINGERPRINT, "extra"]),
            args(&["--other", "0", "HOSTNAME", "[h]:1", "ssh-ed25519", ED25519, ED25519_FINGERPRINT]),
            good("4", "[h]:1"),
            good("01", "[h]:1"),
            good("-1", "[h]:1"),
            good("0", "h *"),
            good("0", "a,b"),
        ] {
            assert!(record(&refused, Some(dir.path())).is_none(), "{refused:?}");
        }
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
        let mut odd = good("0", "[h]:1");
        odd[3] = std::os::unix::ffi::OsStringExt::from_vec(vec![0xff]);
        assert!(record(&odd, Some(dir.path())).is_none());
        // No directory, a relative one, one others may enter.
        assert!(record(&good("0", "[h]:1"), None).is_none());
        assert!(record(&good("0", "[h]:1"), Some(Path::new("relative"))).is_none());
        let open = tempfile::tempdir().unwrap();
        std::fs::set_permissions(open.path(), std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        assert!(record(&good("0", "[h]:1"), Some(open.path())).is_none());
        let link = dir.path().parent().unwrap().join(format!("link-{}", std::process::id()));
        std::os::unix::fs::symlink(dir.path(), &link).unwrap();
        assert!(record(&good("0", "[h]:1"), Some(&link)).is_none());
        std::fs::remove_file(&link).unwrap();

        assert!(record(&good("2", "[h]:1"), Some(dir.path())).is_some());
        assert!(record(&good("2", "[other]:1"), Some(dir.path())).is_none(), "the first record of a hop stays");
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        assert_eq!(names, ["hop-2"]);
        let records = RecordDir(dir.path().to_owned());
        let read = records.read(2).unwrap();
        assert_eq!(read, Record { name: "[h]:1".into(), key: Key::parse("ssh-ed25519", ED25519).unwrap() });
        assert!(records.read(1).is_none());
        std::mem::forget(records);
        // A record is read back only as written, for its own hop.
        assert!(Record::parse(&read.text(2), 1).is_none());
        assert!(Record::parse(&read.text(2).replace("v1", "v2"), 2).is_none());
        assert!(Record::parse(&format!("{}extra\n", read.text(2)), 2).is_none());
    }

    #[test]
    fn hops_resolve_from_ssh_g() {
        let none = |_: &Path| false;
        let output = "user me\nhostname 127.0.0.1\nport 2222\nchecknothing x\ncheckhostip no\n\
            globalknownhostsfile /etc/ssh/ssh_known_hosts /etc/ssh/ssh_known_hosts2\nuserknownhostsfile /home/me/.ssh/known_hosts /x/a%b\n";
        let hop = Hop::parse("jump", output, none).unwrap();
        assert_eq!((hop.name.as_str(), hop.bare.as_deref()), ("[127.0.0.1]:2222", Some("127.0.0.1")));
        assert_eq!((hop.host.as_str(), hop.port, hop.unmodelled), ("127.0.0.1", 2222, false));
        assert_eq!(hop.user_words, ["\"/home/me/.ssh/known_hosts\"", "\"/x/a%%b\""]);
        assert_eq!(hop.global_files, [PathBuf::from("/etc/ssh/ssh_known_hosts"), PathBuf::from("/etc/ssh/ssh_known_hosts2")]);
        let on_22 = output.replace("port 2222", "port 22");
        let on_22 = Hop::parse("jump", &on_22, none).unwrap();
        assert_eq!((on_22.name.as_str(), on_22.bare), ("127.0.0.1", None));
        let aliased = Hop::parse("jump", &format!("{output}hostkeyalias myalias\n"), none).unwrap();
        assert_eq!((aliased.name.as_str(), aliased.bare), ("myalias", None));
        assert!(Hop::parse("jump", &output.replace("hostname 127.0.0.1", "hostname db host"), none).is_none());
        assert!(Hop::parse("jump", &output.replace("checkhostip no", "checkhostip yes"), none).unwrap().unmodelled);
        assert!(Hop::parse("jump", &format!("{output}revokedhostkeys /etc/revoked\n"), none).unwrap().unmodelled);
        // Missing settings, a relative path, a path with a quote, a name that is not plain.
        assert!(Hop::parse("jump", &output.replace("port 2222\n", ""), none).is_none());
        assert!(Hop::parse("jump", &output.replace("/x/a%b", "relative"), none).is_none());
        assert!(Hop::parse("jump", &output.replace("/x/a%b", "/x/a\"b"), none).is_none());
        assert!(Hop::parse("jump", &output.replace("/x/a%b", "none"), none).is_none());
        assert!(Hop::parse("jump", &format!("{output}hostkeyalias a*b\n"), none).is_none());
    }

    /// A list with a path that has a space in it reads either as a relative word or, when the joined path exists, as
    /// ambiguous; a path that would only be misread if it existed holds no keys.
    #[test]
    fn unquoted_file_lists_are_taken_only_when_unambiguous() {
        assert_eq!(files("/a /b", |_| false), Some(vec![PathBuf::from("/a"), PathBuf::from("/b")]));
        assert_eq!(files("/a b/kh /c", |_| false), None);
        assert_eq!(files("/x/a /b/kh /c", |path| path == Path::new("/x/a /b/kh")), None);
        assert_eq!(files("/x/a /b/kh /c", |path| path == Path::new("/b/kh /c")), None);
        assert_eq!(files("/x/a /b/kh /c", |path| path == Path::new("/x/a /b/kh /c")), None);
        assert_eq!(files("/x/a /b/kh", |path| path == Path::new("/x/a")).map(|files| files.len()), Some(2));
        assert_eq!(files("", |_| false), None);
    }

    #[test]
    fn option_words_are_quoted_or_refused() {
        assert_eq!(
            quoted("/Users/me/Library/Application Support/Dataflect/ssh_known_hosts", true).unwrap(),
            "\"/Users/me/Library/Application Support/Dataflect/ssh_known_hosts\""
        );
        assert_eq!(quoted("/a%b", true).unwrap(), "\"/a%%b\"");
        assert_eq!(quoted("/a b/driver", false).unwrap(), "\"/a b/driver\"");
        for refused in ["relative", "/a\"b", "/a'b", "/a\\b", "/a${HOME}", "/a\nb", "/a$b"] {
            assert!(quoted(refused, true).is_none(), "{refused:?}");
        }
        assert!(quoted("/a%b", false).is_none());
    }

    #[test]
    fn keygen_lookups_refuse_markers_and_odd_lines() {
        let found = format!("# Host [h]:1 found: line 1 \n[h]:1 ssh-ed25519 {ED25519} \n");
        assert_eq!(lookup(&found, "/kh").unwrap(), [Entry { file: "/kh".into(), key: Key::parse("ssh-ed25519", ED25519).unwrap() }]);
        let hashed = format!("# Host [h]:1 found: line 3 \n|1|qhe/t57AHiyHWgAnl4XnbkoLdko=|o9/6mfmz5t6zm0P5+8P4pi3aa88= ssh-ed25519 {ED25519} \n");
        assert_eq!(lookup(&hashed, "/kh").unwrap().len(), 1);
        assert!(lookup(&format!("# Host [h]:1 found: line 1 REVOKED\n@revoked [h]:1 ssh-ed25519 {ED25519}\n"), "/kh").is_none());
        assert!(lookup(&format!("@cert-authority *.h ssh-ed25519 {ED25519}\n"), "/kh").is_none());
        assert!(lookup("[h]:1 ssh-ed25519\n", "/kh").is_none());
        assert!(lookup("[h]:1 ssh-ed25519 AAAA\n", "/kh").is_none());
        assert_eq!(lookup("", "/kh").unwrap(), []);
    }

    /// The classification on records and files made here, with the system's ssh-keygen doing the lookups.
    #[cfg(unix)]
    #[test]
    fn failures_classify_by_what_the_files_hold() {
        if !Path::new("/usr/bin/ssh-keygen").is_file() {
            return;
        }
        let other = "AAAAC3NzaC1lZDI1NTE5AAAAIOEOBl2M2uY/69M+Fz76df68ne0W/2JUJVCfMTUu5HYh";
        let files = private_tempdir();
        let path = |name: &str| files.path().join(name);
        std::fs::write(path("known"), format!("[h]:1 ssh-ed25519 {ED25519}\n")).unwrap();
        std::fs::write(path("other"), format!("[h]:1 ssh-ed25519 {other}\n")).unwrap();
        std::fs::write(path("revoked"), format!("@revoked [h]:1 ssh-ed25519 {other}\n")).unwrap();
        std::fs::write(path("empty"), "").unwrap();
        std::fs::write(path("bare"), format!("h ssh-ed25519 {ED25519}\n")).unwrap();
        std::fs::write(path("bare_other"), format!("h ssh-ed25519 {other}\n")).unwrap();
        let hop = |alias: &str, user: &str| Hop {
            alias: alias.into(),
            name: "[h]:1".into(),
            bare: Some("h".into()),
            host: "h".into(),
            port: 1,
            user_files: vec![path(user)],
            user_words: Vec::new(),
            global_files: vec![path("missing")],
            unmodelled: false,
        };
        let classify = |hops: Vec<Option<Hop>>, records: &[usize], trust: &str| {
            let dir = RecordDir::create().unwrap();
            for index in records {
                let presented = format!("v1\n{index}\n[h]:1\nssh-ed25519\n{ED25519}\n");
                let mut file = std::fs::OpenOptions::new();
                std::os::unix::fs::OpenOptionsExt::mode(file.write(true).create_new(true), 0o600);
                std::io::Write::write_all(&mut file.open(dir.0.join(format!("hop-{index}"))).unwrap(), presented.as_bytes()).unwrap();
            }
            Run { dir, hops: Arc::new(hops), keygen: "/usr/bin/ssh-keygen".into(), trust_file: path(trust) }.classify()
        };
        use crate::ssh::SshIssue;
        // No key on file: unknown, with the presented key; through the first jump host as well as on the bastion.
        let SshIssue::HostKeyUnknown(key) = classify(vec![Some(hop("edge", "empty"))], &[0], "missing") else { panic!() };
        assert_eq!((key.hop, key.alias.as_str(), key.fingerprint.as_str(), key.key.as_deref()), (0, "edge", ED25519_FINGERPRINT, Some(ED25519)));
        let SshIssue::HostKeyUnknown(key) = classify(vec![Some(hop("a", "known")), Some(hop("edge", "empty"))], &[0, 1], "missing") else { panic!() };
        assert_eq!(key.hop, 1);
        // Another key on file, in the user's file or the app's: changed, naming the stored key and its file.
        let SshIssue::HostKeyChanged(key) = classify(vec![Some(hop("edge", "other"))], &[0], "missing") else { panic!() };
        assert_eq!(key.known.len(), 1);
        assert_eq!(key.known[0].file, path("other").to_str().unwrap());
        assert!(key.key.is_none());
        let SshIssue::HostKeyChanged(key) = classify(vec![Some(hop("edge", "empty"))], &[0], "other") else { panic!() };
        assert_eq!(key.known[0].file, path("other").to_str().unwrap());
        // The presented key on file (here in the app's file), every hop recorded: the failure was something else.
        assert_eq!(classify(vec![Some(hop("edge", "known"))], &[0], "missing"), SshIssue::ConnectionFailed);
        assert_eq!(classify(vec![Some(hop("edge", "empty"))], &[0], "known"), SshIssue::ConnectionFailed);
        assert_eq!(classify(vec![Some(hop("edge", "other"))], &[0], "known"), SshIssue::ConnectionFailed);
        // Off port 22 the presented key filed under the bare host passes the hop, as OpenSSH lets it; another key
        // there is no changed key, as OpenSSH still says no key is known. With a HostKeyAlias there is no bare name.
        assert_eq!(classify(vec![Some(hop("edge", "bare"))], &[0], "missing"), SshIssue::ConnectionFailed);
        assert!(matches!(classify(vec![Some(hop("edge", "bare_other"))], &[0], "missing"), SshIssue::HostKeyUnknown(_)));
        assert!(matches!(classify(vec![Some(Hop { bare: None, ..hop("edge", "bare") })], &[0], "missing"), SshIssue::HostKeyUnknown(_)));
        // A hop that never reached its key, one that could not be resolved, one with a marker, one not modelled.
        assert_eq!(classify(vec![Some(hop("a", "known")), Some(hop("edge", "empty"))], &[0], "missing"), SshIssue::ConnectionFailed);
        assert_eq!(classify(vec![None], &[0], "missing"), SshIssue::ConnectionFailed);
        assert_eq!(classify(vec![Some(hop("edge", "revoked"))], &[0], "missing"), SshIssue::ConnectionFailed);
        assert_eq!(classify(vec![Some(Hop { unmodelled: true, ..hop("edge", "empty") })], &[0], "missing"), SshIssue::ConnectionFailed);
        assert_eq!(classify(vec![Some(Hop { name: "[h]:2".into(), ..hop("edge", "empty") })], &[0], "missing"), SshIssue::ConnectionFailed);
        // A file that exists but cannot be read by ssh-keygen; a record that others could have written.
        std::fs::write(path("unreadable"), "").unwrap();
        std::fs::set_permissions(path("unreadable"), std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
        if std::fs::File::open(path("unreadable")).is_err() {
            assert_eq!(classify(vec![Some(hop("edge", "unreadable"))], &[0], "missing"), SshIssue::ConnectionFailed);
        }
        let dir = RecordDir::create().unwrap();
        std::fs::write(dir.0.join("hop-0"), format!("v1\n0\n[h]:1\nssh-ed25519\n{ED25519}\n")).unwrap();
        std::fs::set_permissions(dir.0.join("hop-0"), std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
        assert!(dir.read(0).is_none());
    }

    /// A reply that would not fit what the app reads becomes the generic failure; a large but real key still fits.
    #[test]
    fn host_key_replies_stay_within_the_apps_reply_limits() {
        let key = |file: &str, blob_len: usize| {
            let mut blob = vec![0, 0, 0, 7];
            blob.extend_from_slice(b"ssh-rsa");
            blob.resize(blob_len, 0x5a);
            let base = HostKey {
                hop: 3,
                alias: "a".repeat(128),
                known_hosts_name: format!("[{}]:65535", "h".repeat(200)),
                host: "h".repeat(200),
                port: 65535,
                key_type: "ssh-rsa".into(),
                fingerprint: ED25519_FINGERPRINT.into(),
                key: None,
                known: Vec::new(),
            };
            let presented = Key { key_type: "ssh-rsa".into(), blob };
            (HostKey { key: Some(presented.base64()), ..base }, file.to_owned())
        };
        // A 16384-bit RSA key's blob is about 2 KiB.
        let (unknown, _) = key("", 2071);
        assert!(within_budget(unknown, false).is_some());
        let (unknown, _) = key("", 4096);
        assert!(within_budget(unknown, false).is_none());
        let changed = |file: &str, count: usize| {
            let (base, file) = key(file, 0);
            let known = (0..count).map(|_| KnownKey { key_type: "ssh-rsa".into(), fingerprint: ED25519_FINGERPRINT.into(), file: file.clone() }).collect();
            HostKey { key: None, known, ..base }
        };
        assert!(within_budget(changed("/home/me/.ssh/known_hosts", KNOWN_LIMIT), true).is_some());
        assert!(within_budget(changed(&format!("/{}", "d/".repeat(1600)), 1), true).is_none());
        // Characters Go's encoder escapes count at their escaped length.
        assert!(within_budget(changed(&format!("/{}", "&".repeat(500)), 1), true).is_none());
    }

    #[test]
    fn issues_serialize_with_their_host_key() {
        let key = HostKey {
            hop: 1,
            alias: "edge".into(),
            known_hosts_name: "[h]:1".into(),
            host: "h".into(),
            port: 1,
            key_type: "ssh-ed25519".into(),
            fingerprint: ED25519_FINGERPRINT.into(),
            key: Some(ED25519.into()),
            known: Vec::new(),
        };
        let unknown = crate::ssh::SshIssue::HostKeyUnknown(Box::leak(Box::new(key)));
        assert_eq!(
            serde_json::to_string(&unknown).unwrap(),
            format!(
                r#"{{"code":"host_key_unknown","host_key":{{"hop":1,"alias":"edge","known_hosts_name":"[h]:1","host":"h","port":1,"key_type":"ssh-ed25519","fingerprint":"{ED25519_FINGERPRINT}","key":"{ED25519}"}}}}"#
            )
        );
        assert_eq!(serde_json::to_string(&crate::ssh::SshIssue::ConnectionFailed).unwrap(), r#"{"code":"connection_failed"}"#);
    }
}
