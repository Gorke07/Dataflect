//! SSH host keys the user approves in the app (stage 2 of `docs/design/2026-12-21-ssh-atlama.md`).
//!
//! The driver reports a hop whose host key no known_hosts file has as `host_key_unknown`, with the key the server
//! presented on the real connection path. Only after the user compares the fingerprint and chooses to trust it is the
//! key appended to the app's own known_hosts file, which the driver adds to every hop's `UserKnownHostsFile`; then the
//! connection is tried once more. A changed key (`host_key_changed`) is never approvable here: the notice shows both
//! fingerprints and the file that holds the old key, for the user to fix by hand. The user's own `~/.ssh` files are
//! never written.

use super::*;
use serde::Deserialize;

/// The isolated fixture of the approval flow tests (see `tests::host_key_approval_flow_with_a_mock_driver`).
#[cfg(test)]
pub(super) const PROMPT_FIXTURE: &str = "DATAFLECT_TEST_SSH_HOST_KEY_PROMPT";

/// The variable that names the app's known_hosts file for the driver.
pub(super) const TRUST_FILE_ENV: &str = "DATAFLECT_SSH_KNOWN_HOSTS";
const TRUST_FILE: &str = "ssh_known_hosts";
/// The largest trust file read back before appending to it.
const TRUST_LIMIT: u64 = 1 << 20;
/// How long an approval waits for another writer of the trust file.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// The host key types the driver reports; anything else in a reply is refused.
const KEY_TYPES: [&str; 7] = [
    "ssh-ed25519",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "ssh-rsa",
    "sk-ssh-ed25519@openssh.com",
    "sk-ecdsa-sha2-nistp256@openssh.com",
];
const KEY_LIMIT: usize = 16 * 1024;
const KNOWN_LIMIT: usize = 4;

/// The app's known_hosts file, beside its state: owner-only, written only here.
pub(super) fn trust_file() -> Option<PathBuf> {
    crate::workbench::state_path()?.parent().map(|dir| dir.join(TRUST_FILE)).filter(|path| path.is_absolute())
}

/// The `host_key` of an `ssh_issue` reply, before it is checked.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct HostKeyReceipt {
    hop: usize,
    alias: String,
    known_hosts_name: String,
    host: String,
    port: u16,
    key_type: String,
    fingerprint: String,
    key: Option<String>,
    #[serde(default)]
    known: Vec<KnownReceipt>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KnownReceipt {
    key_type: String,
    fingerprint: String,
    file: String,
}

impl HostKeyReceipt {
    fn checked(&self) -> bool {
        self.hop <= MAX_SSH_JUMPS
            && valid_ssh_bastion(&self.alias)
            && valid_name(&self.known_hosts_name)
            && valid_name(&self.host)
            && KEY_TYPES.contains(&self.key_type.as_str())
            && valid_fingerprint(&self.fingerprint)
    }

    /// An unknown key: it must come with the presented key, whose own fingerprint is the one shown, and with no
    /// stored keys.
    pub(super) fn unknown(self) -> Option<HostKeyIssue> {
        let key = self.key.as_deref()?;
        let blob = decode_key(&self.key_type, key)?;
        (self.checked() && self.known.is_empty() && fingerprint(&blob) == self.fingerprint).then_some(())?;
        let key = key.to_owned();
        Some(HostKeyIssue::Unknown(Box::new(UnknownHostKey {
            hop: self.hop,
            alias: self.alias,
            name: self.known_hosts_name,
            host: self.host,
            port: self.port,
            key_type: self.key_type,
            fingerprint: self.fingerprint,
            key,
            message: String::new(),
        })))
        .map(HostKeyIssue::with_message)
    }

    /// A changed key: never with a key to store, always with the stored ones and their files.
    pub(super) fn changed(self) -> Option<HostKeyIssue> {
        let known_ok = (1..=KNOWN_LIMIT).contains(&self.known.len())
            && self.known.iter().all(|known| {
                KEY_TYPES.contains(&known.key_type.as_str())
                    && valid_fingerprint(&known.fingerprint)
                    && known.file.starts_with('/')
                    && !known.file.chars().any(char::is_control)
            });
        (self.checked() && self.key.is_none() && known_ok).then_some(())?;
        let known = self.known.into_iter().map(|known| KnownKey { key_type: known.key_type, fingerprint: known.fingerprint, file: known.file }).collect();
        Some(HostKeyIssue::Changed(Box::new(ChangedHostKey {
            hop: self.hop,
            alias: self.alias,
            host: self.host,
            port: self.port,
            key_type: self.key_type,
            fingerprint: self.fingerprint,
            known,
            message: String::new(),
        })))
        .map(HostKeyIssue::with_message)
    }
}

/// A known_hosts host field as the driver reports it: a name, an address, `[host]:port` or a `HostKeyAlias`, with
/// nothing a known_hosts line reads as a pattern, list, marker or hash.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 1024
        && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b':' | b'[' | b']'))
        && !name.starts_with(['-', '.'])
}

/// OpenSSH's `SHA256:` fingerprint: 43 characters of unpadded base64.
fn valid_fingerprint(text: &str) -> bool {
    text.strip_prefix("SHA256:")
        .is_some_and(|digest| digest.len() == 43 && digest.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/')))
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard padded base64, strictly: the app has no base64 dependency and needs only this.
fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return None;
    }
    let padding = bytes.iter().rev().take_while(|byte| **byte == b'=').count();
    if padding > 2 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for (index, chunk) in bytes.chunks(4).enumerate() {
        let last = index == bytes.len() / 4 - 1;
        let mut value = 0u32;
        for (position, byte) in chunk.iter().enumerate() {
            let digit = match BASE64.iter().position(|candidate| candidate == byte) {
                Some(digit) => digit as u32,
                None if *byte == b'=' && last && position >= 4 - padding => 0,
                None => return None,
            };
            value = value << 6 | digit;
        }
        let decoded = [(value >> 16) as u8, (value >> 8) as u8, value as u8];
        let keep = if last { 3 - padding } else { 3 };
        // Canonical encoding only: the bits a padded group leaves over are zero.
        if last && decoded[keep..].iter().any(|byte| *byte != 0) {
            return None;
        }
        out.extend_from_slice(&decoded[..keep]);
    }
    Some(out)
}

fn base64_encode_unpadded(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let value = chunk.iter().enumerate().fold(0u32, |value, (index, byte)| value | u32::from(*byte) << (16 - 8 * index));
        for position in 0..=chunk.len() {
            out.push(BASE64[(value >> (18 - 6 * position) & 63) as usize] as char);
        }
    }
    out
}

/// A key's blob, checked: an allowed type, bounded, and the blob's own type name the same.
fn decode_key(key_type: &str, key: &str) -> Option<Vec<u8>> {
    if !KEY_TYPES.contains(&key_type) || key.len() > KEY_LIMIT {
        return None;
    }
    let blob = base64_decode(key)?;
    let length = u32::from_be_bytes(blob.get(..4)?.try_into().ok()?) as usize;
    (blob.get(4..4usize.checked_add(length)?)? == key_type.as_bytes()).then_some(blob)
}

fn fingerprint(blob: &[u8]) -> String {
    use sha2::Digest;
    format!("SHA256:{}", base64_encode_unpadded(&sha2::Sha256::digest(blob)))
}

/// A host key the driver reported, checked.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum HostKeyIssue {
    Unknown(Box<UnknownHostKey>),
    Changed(Box<ChangedHostKey>),
}

impl HostKeyIssue {
    /// The issue with its status text, worded once when the reply arrives.
    fn with_message(self) -> Self {
        match self {
            Self::Unknown(mut key) => {
                key.message = tf(
                    "The SSH host key of {} ({}) is not trusted yet. Connect again to compare its fingerprint and trust it.",
                    &[&key.alias, &key.endpoint()],
                );
                Self::Unknown(key)
            }
            Self::Changed(mut changed) => {
                changed.message = changed.describe();
                Self::Changed(changed)
            }
        }
    }

    /// What the status line says.
    pub(super) fn label(&self) -> &str {
        match self {
            Self::Unknown(key) => &key.message,
            Self::Changed(changed) => &changed.message,
        }
    }
}

/// A hop's key that no known_hosts file has, as the server presented it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UnknownHostKey {
    hop: usize,
    alias: String,
    /// The name OpenSSH looked the key up by, written as the line's host field.
    name: String,
    host: String,
    port: u16,
    key_type: String,
    fingerprint: String,
    key: String,
    message: String,
}

impl UnknownHostKey {
    fn endpoint(&self) -> String {
        endpoint_text(&self.host, self.port)
    }

    /// The trust file line: OpenSSH's own lookup name, so `[host]:port` off port 22 and a `HostKeyAlias` as is.
    fn line(&self) -> String {
        format!("{} {} {}", self.name, self.key_type, self.key)
    }

    /// The prompt's text: which hop, where, the fingerprint, and why to compare it before trusting it.
    fn prompt(&self) -> String {
        tf(
            "{} (hop {}) at {} presented a host key that is not on file. {} key fingerprint: {}. Compare it with the fingerprint from the server's administrator, through a channel you trust, before you trust it. Dataflect saves trusted keys in its own file and never changes ~/.ssh/known_hosts.",
            &[&self.alias, &(self.hop + 1), &self.endpoint(), &self.key_type, &self.fingerprint],
        )
    }
}

/// A hop whose presented key differs from the keys on file for that host.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct ChangedHostKey {
    hop: usize,
    alias: String,
    host: String,
    port: u16,
    key_type: String,
    fingerprint: String,
    known: Vec<KnownKey>,
    message: String,
}

#[derive(Debug, PartialEq, Eq)]
struct KnownKey {
    key_type: String,
    fingerprint: String,
    file: String,
}

impl ChangedHostKey {
    fn describe(&self) -> String {
        let known = self.known.iter().map(|known| tf("{} {} in {}", &[&known.key_type, &known.fingerprint, &known.file])).collect::<Vec<_>>().join("; ");
        tf(
            "The SSH host key of {} (hop {}) at {} has changed. Presented: {} {}. On file: {}. This can mean someone is intercepting the connection. Dataflect will not replace the key; if the change is expected, remove the old key from that file yourself and connect again.",
            &[&self.alias, &(self.hop + 1), &endpoint_text(&self.host, self.port), &self.key_type, &self.fingerprint, &known],
        )
    }
}

fn endpoint_text(host: &str, port: u16) -> String {
    match (port, host.contains(':')) {
        (22, _) => host.to_owned(),
        (_, true) => format!("[{host}]:{port}"),
        (_, false) => format!("{host}:{port}"),
    }
}

/// The key approved last: the same key coming back unknown right after means the approval did not take, and the
/// user is not asked again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Approved {
    name: String,
    key: String,
}

impl Approved {
    fn of(key: &UnknownHostKey) -> Self {
        Self { name: key.name.clone(), key: key.key.clone() }
    }
}

/// Append an approved key to the app's trust file, under the file's lock, replacing the file whole.
pub(super) fn trust(key: &UnknownHostKey) -> std::io::Result<()> {
    trust_in(&trust_file().ok_or_else(|| std::io::Error::other("no state directory"))?, key)
}

fn trust_in(path: &Path, key: &UnknownHostKey) -> std::io::Result<()> {
    use std::io::{Error, ErrorKind};
    // The receipt was checked when it arrived; the line is checked again right before it is written.
    if !valid_name(&key.name) || decode_key(&key.key_type, &key.key).is_none_or(|blob| fingerprint(&blob) != key.fingerprint) {
        return Err(Error::new(ErrorKind::InvalidData, "invalid host key"));
    }
    let dir = path.parent().ok_or_else(|| Error::new(ErrorKind::InvalidInput, "no parent"))?;
    crate::fsutil::create_private_dir(dir)?;
    let lock_path = dir.join(format!("{TRUST_FILE}.lock"));
    let lock = match crate::fsutil::create_private(&lock_path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::AlreadyExists => std::fs::OpenOptions::new().write(true).open(&lock_path)?,
        Err(error) => return Err(error),
    };
    let deadline = std::time::Instant::now() + LOCK_WAIT;
    loop {
        match crate::fsutil::try_lock_settled(&lock) {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(20)),
            Err(std::fs::TryLockError::WouldBlock) => return Err(Error::new(ErrorKind::WouldBlock, "trusted host keys are busy")),
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
    }
    let mut text = String::new();
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_file() => {
            std::fs::File::open(path)?.take(TRUST_LIMIT + 1).read_to_string(&mut text)?;
            if text.len() as u64 > TRUST_LIMIT {
                return Err(Error::new(ErrorKind::InvalidData, "trusted host keys file too large"));
            }
        }
        Ok(_) => return Err(Error::new(ErrorKind::InvalidData, "trusted host keys file is not a regular file")),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let line = key.line();
    if text.lines().any(|existing| existing == line) {
        return Ok(());
    }
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text.push_str(&line);
    text.push('\n');
    // A new owner-only file replaces the entry itself, never a file a link points to.
    crate::fsutil::write_private_entry(path, text.as_bytes())
}

/// What to run again once a key is trusted.
pub(super) enum Retry {
    Connect { target: ConnectionTarget, password: String, origin: PasswordOrigin, job: Option<schema_compare::data::OpenTransferJob> },
    VerifyForm { saving: bool },
}

impl PostgresPreview {
    /// Whether an unknown key should be put before the user: not when the user just approved that very key, which
    /// means the approval did not take. The approval counts for that one answer only.
    pub(super) fn offers_host_key(&mut self, notice: &Notice) -> bool {
        let approved = self.approved_host_key.take();
        match notice {
            Notice::Failed(driver::ProbeError::SshHostKey(HostKeyIssue::Unknown(key))) => approved != Some(Approved::of(key)),
            _ => false,
        }
    }
}

impl DatabasePage {
    /// Ask whether to trust an unknown host key. Trust writes it to the app's file and runs `retry` once; Cancel leaves
    /// the notice and writes nothing, as does dismissing the prompt (which, like every prompt here, clears the notice).
    pub(super) fn prompt_host_key(&mut self, notice: Notice, retry: Retry, window: &mut Window, cx: &mut Context<Self>) {
        let Notice::Failed(driver::ProbeError::SshHostKey(HostKeyIssue::Unknown(key))) = &notice else {
            self.postgres.notice = Some(notice);
            return;
        };
        let key = (**key).clone();
        let items = vec![pick_item(t("Trust and connect"), None), pick_item(t("Cancel"), None)];
        let message = key.prompt();
        // Cancel starts selected: the user got here by pressing Enter, and one more must not trust a key.
        let cancel = Some(Pick::Item { source: 0, index: 1 });
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Unknown SSH host key"), "", cancel, cx).with_message(message));
        self.show_host_key_notice(notice, window);
        let mut retry = Some(retry);
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                page.dismiss_postgres_picker(window, cx);
                match (pick, retry.take()) {
                    (Pick::Item { index: 0, .. }, Some(retry)) => page.trust_host_key(key.clone(), retry, window, cx),
                    // Cancel: the reason stays on screen and nothing is written.
                    _ => page.show_host_key_notice(Notice::Failed(driver::ProbeError::SshHostKey(HostKeyIssue::Unknown(Box::new(key.clone())))), window),
                }
            },
            window,
            cx,
        );
    }

    fn show_host_key_notice(&mut self, notice: Notice, window: &mut Window) {
        if self.postgres.connection_form.is_some() {
            self.show_connection_form_error(notice, window);
        } else {
            self.postgres.notice = Some(notice);
        }
    }

    fn trust_host_key(&mut self, key: UnknownHostKey, retry: Retry, window: &mut Window, cx: &mut Context<Self>) {
        self.postgres.notice = None;
        let approved = Approved::of(&key);
        let task = cx.background_spawn(async move { trust(&key) });
        cx.spawn_in(window, async move |this, cx| {
            let written = task.await;
            this.update_in(cx, |page, window, cx| {
                match written {
                    Ok(()) => {
                        page.postgres.approved_host_key = Some(approved);
                        match retry {
                            Retry::Connect { target, password, origin, job } => page.connect_postgres_for_job(target, password, origin, job, window, cx),
                            Retry::VerifyForm { saving } => page.verify_connection_form(saving, window, cx),
                        }
                    }
                    Err(_) => page.postgres.notice = Some(Notice::HostKeyTrustFailed),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ED25519: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIO4OcnAqun4qx3msCUJ1pjByGeslO4ijo9ZnDon13rEm";
    const ED25519_FINGERPRINT: &str = "SHA256:OGOam+TDw2mki3BeKFQa1sHrBxCUAbtHOLXfdS6TMts";
    const OTHER_FINGERPRINT: &str = "SHA256:+ywXa3oBY84WrohjUzAU1JR9QuZ6Jv8hFO8FaKQosuk";

    fn receipt(fields: serde_json::Value) -> HostKeyReceipt {
        let mut receipt = serde_json::json!({"hop": 1, "alias": "edge", "known_hosts_name": "[db.example]:2222", "host": "db.example", "port": 2222,
            "key_type": "ssh-ed25519", "fingerprint": ED25519_FINGERPRINT, "key": ED25519});
        for (name, value) in fields.as_object().unwrap() {
            if value.is_null() {
                receipt.as_object_mut().unwrap().remove(name);
            } else {
                receipt[name] = value.clone();
            }
        }
        serde_json::from_value(receipt).unwrap()
    }

    fn unknown() -> UnknownHostKey {
        match receipt(serde_json::json!({})).unknown() {
            Some(HostKeyIssue::Unknown(key)) => *key,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn base64_matches_the_standard_alphabet() {
        assert_eq!(base64_decode("TWFu").unwrap(), b"Man");
        assert_eq!(base64_decode("TWE=").unwrap(), b"Ma");
        assert_eq!(base64_decode("TQ==").unwrap(), b"M");
        for bad in ["", "TWF", "TW=u", "T===", "TWF!", "TR==", "TWF=TWFu"] {
            assert!(base64_decode(bad).is_none(), "{bad}");
        }
        assert_eq!(base64_encode_unpadded(b"Man"), "TWFu");
        assert_eq!(base64_encode_unpadded(b"Ma"), "TWE");
        assert_eq!(base64_encode_unpadded(b"M"), "TQ");
        assert_eq!(fingerprint(&base64_decode(ED25519).unwrap()), ED25519_FINGERPRINT);
    }

    /// Receipts are taken only whole and consistent: an unknown key with its key and matching fingerprint, a changed
    /// key with stored keys and never a key to store.
    #[test]
    fn host_key_receipts_are_checked() {
        assert_eq!(unknown().line(), format!("[db.example]:2222 ssh-ed25519 {ED25519}"));
        for bad in [
            serde_json::json!({"key": null}),
            serde_json::json!({"fingerprint": OTHER_FINGERPRINT}),
            serde_json::json!({"key_type": "ssh-rsa"}),
            serde_json::json!({"hop": 4}),
            serde_json::json!({"alias": "-edge"}),
            serde_json::json!({"known_hosts_name": "*.example"}),
            serde_json::json!({"known_hosts_name": "a b"}),
            serde_json::json!({"host": "db example"}),
            serde_json::json!({"key": format!("{ED25519}=")}),
            serde_json::json!({"known": [{"key_type": "ssh-ed25519", "fingerprint": OTHER_FINGERPRINT, "file": "/kh"}]}),
        ] {
            assert!(receipt(bad.clone()).unknown().is_none(), "{bad}");
        }
        let known = serde_json::json!([{"key_type": "ssh-ed25519", "fingerprint": OTHER_FINGERPRINT, "file": "/Users/me/.ssh/known_hosts"}]);
        let Some(HostKeyIssue::Changed(changed)) = receipt(serde_json::json!({"key": null, "known": known})).changed() else { panic!() };
        assert!(
            changed.message.contains(OTHER_FINGERPRINT)
                && changed.message.contains(ED25519_FINGERPRINT)
                && changed.message.contains("/Users/me/.ssh/known_hosts")
        );
        assert!(receipt(serde_json::json!({"known": known})).changed().is_none(), "a changed key never carries a key to store");
        assert!(receipt(serde_json::json!({"key": null})).changed().is_none());
        assert!(receipt(serde_json::json!({"key": null, "known": [{"key_type": "ssh-ed25519", "fingerprint": "x", "file": "/kh"}]})).changed().is_none());
        assert!(
            receipt(serde_json::json!({"key": null, "known": [{"key_type": "ssh-ed25519", "fingerprint": OTHER_FINGERPRINT, "file": "kh"}]}))
                .changed()
                .is_none()
        );
    }

    #[test]
    fn endpoints_read_as_openssh_writes_them() {
        assert_eq!(endpoint_text("db", 22), "db");
        assert_eq!(endpoint_text("db", 2222), "db:2222");
        assert_eq!(endpoint_text("::1", 2222), "[::1]:2222");
    }

    /// Approving writes one owner-only line, keeps what the file held, does not repeat a line, and never writes
    /// through a link.
    #[cfg(unix)]
    #[test]
    fn approved_keys_are_appended_to_an_owner_only_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join(TRUST_FILE);
        let key = unknown();
        trust_in(&path, &key).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("[db.example]:2222 ssh-ed25519 {ED25519}\n"));
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::metadata(path.parent().unwrap()).unwrap().permissions().mode() & 0o777, 0o700);
        trust_in(&path, &key).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 1, "an approved key is written once");
        // An earlier line without a newline, and loose permissions that the driver would refuse: both repaired.
        std::fs::write(&path, "other.example ssh-ed25519 AAAA").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        trust_in(&path, &key).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), format!("other.example ssh-ed25519 AAAA\n[db.example]:2222 ssh-ed25519 {ED25519}\n"));
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        // A link in place of the file is refused and the file it points to is left alone.
        let target = dir.path().join("elsewhere");
        std::fs::write(&target, "kept\n").unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(trust_in(&path, &key).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "kept\n");
        // A key altered after it was checked is refused before anything is written.
        std::fs::remove_file(&path).unwrap();
        let altered = UnknownHostKey { fingerprint: OTHER_FINGERPRINT.into(), ..key.clone() };
        assert!(trust_in(&path, &altered).is_err());
        assert!(!path.exists());
        let odd_name = UnknownHostKey { name: "*".into(), ..key };
        assert!(trust_in(&path, &odd_name).is_err());
    }

    /// A writer holding the lock makes an approval wait, then fail, rather than lose either write.
    #[cfg(unix)]
    #[test]
    fn approvals_wait_for_the_trust_files_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(TRUST_FILE);
        let lock = crate::fsutil::create_private(&dir.path().join(format!("{TRUST_FILE}.lock"))).unwrap();
        lock.lock().unwrap();
        let started = std::time::Instant::now();
        let error = trust_in(&path, &unknown()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        assert!(started.elapsed() >= LOCK_WAIT);
        assert!(!path.exists());
        lock.unlock().unwrap();
        trust_in(&path, &unknown()).unwrap();
        assert!(path.exists());
    }

    const PROMPT_TESTS: [&str; 2] = [
        "workbench::database_glue::postgres::ssh_host_keys::tests::host_key_prompt_against_a_mock_driver",
        "workbench::database_glue::postgres::connection_form::tests::the_form_test_trusts_an_unknown_host_key_once",
    ];

    /// The approval flow end to end, against a scripted driver beside a copy of this test binary: an unknown key
    /// opens the prompt with Cancel selected, so Enter writes nothing; Trust writes the reported line to the app's
    /// file, owner-only, and connects on the one retry; a changed key opens no prompt and names both fingerprints and
    /// the file. Then the connection form's Test: prompt, Trust, one more check that passes.
    #[cfg(unix)]
    #[test]
    fn host_key_approval_flow_with_a_mock_driver() {
        use std::os::unix::fs::PermissionsExt;
        let executable = std::env::current_exe().unwrap();
        let fixture = tempfile::tempdir_in(executable.parent().unwrap()).unwrap();
        let staged = fixture.path().join("dataflect-tests");
        std::fs::copy(&executable, &staged).expect("stage isolated test beside mock driver");
        let companion = fixture.path().join("dataflect-database-driver");
        std::fs::write(
            &companion,
            r#"#!/bin/sh
set -eu
[ "$#" -eq 2 ] && [ "$1" = '--native-protocol=32' ] || exit 1
dir="${0%/*}"
printf 'dataflect-database-driver native-protocol=32\n'
request=$(/bin/cat)
if [ "${DATAFLECT_SSH_KNOWN_HOSTS:-}" != "$dir/state/ssh_known_hosts" ]; then
    printf 'no trust file\n' >> "$dir/operations"
    exit 1
fi
case "$request" in
    *'"ssh_bastion":"changed"'*)
        printf 'changed\n' >> "$dir/operations"
        /bin/cat "$dir/changed.json"
        exit 0
        ;;
    *'"ssh_bastion":"edge"'*) ;;
    *) exit 1 ;;
esac
if [ -f "$DATAFLECT_SSH_KNOWN_HOSTS" ] && /usr/bin/grep -qxF "$(/bin/cat "$dir/line")" "$DATAFLECT_SSH_KNOWN_HOSTS"; then
    case "$2" in
        verify-profile) printf 'verified\n' >> "$dir/operations"; printf '{"profile_verified":true}\n' ;;
        objects) printf 'objects\n' >> "$dir/operations"; printf '{"objects":[]}\n' ;;
        *) exit 1 ;;
    esac
else
    printf 'unknown %s\n' "$2" >> "$dir/operations"
    /bin/cat "$dir/unknown.json"
fi
"#,
        )
        .unwrap();
        std::fs::set_permissions(&companion, std::fs::Permissions::from_mode(0o700)).unwrap();
        let host_key = format!(
            r#""hop":1,"alias":"edge","known_hosts_name":"[127.0.0.1]:2222","host":"127.0.0.1","port":2222,"key_type":"ssh-ed25519","fingerprint":"{ED25519_FINGERPRINT}""#
        );
        std::fs::write(
            fixture.path().join("unknown.json"),
            format!("{{\"ssh_issue\":{{\"code\":\"host_key_unknown\",\"host_key\":{{{host_key},\"key\":\"{ED25519}\"}}}},\"error\":\"An SSH host key is not trusted yet.\"}}\n"),
        )
        .unwrap();
        std::fs::write(
            fixture.path().join("changed.json"),
            format!(
                "{{\"ssh_issue\":{{\"code\":\"host_key_changed\",\"host_key\":{{{},\"known\":[{{\"key_type\":\"ssh-ed25519\",\"fingerprint\":\"{OTHER_FINGERPRINT}\",\"file\":\"/home/me/.ssh/known_hosts\"}}]}}}},\"error\":\"An SSH host key differs from the one on file.\"}}\n",
                host_key.replace("\"edge\"", "\"changed\"")
            ),
        )
        .unwrap();
        std::fs::write(fixture.path().join("line"), format!("[127.0.0.1]:2222 ssh-ed25519 {ED25519}")).unwrap();
        let run = |test: &str| {
            let _ = std::fs::remove_dir_all(fixture.path().join("state"));
            let _ = std::fs::remove_file(fixture.path().join("operations"));
            let output = std::process::Command::new(&staged)
                .args(["--exact", test, "--ignored", "--test-threads=1", "--nocapture"])
                .env(PROMPT_FIXTURE, fixture.path())
                .env("DATAFLECT_STATE_DIR", fixture.path().join("state"))
                .env("DATAFLECT_CONFIG_DIR", fixture.path().join("config"))
                .output()
                .expect("run isolated host key prompt test");
            assert!(
                output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "isolated host key prompt test {test} failed ({})\n{}\n{}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            std::fs::read_to_string(fixture.path().join("operations")).unwrap()
        };
        // Enter on the prompt: one check and nothing more; Trust: the retry verifies and reads the catalog; changed:
        // one reply.
        assert_eq!(run(PROMPT_TESTS[0]), "unknown verify-profile\nunknown verify-profile\nverified\nobjects\nchanged\n");
        assert_eq!(run(PROMPT_TESTS[1]), "unknown verify-profile\nverified\n");
    }

    #[cfg(unix)]
    #[gpui::test]
    #[ignore = "run through the isolated host key prompt fixture"]
    fn host_key_prompt_against_a_mock_driver(cx: &mut gpui::TestAppContext) {
        use crate::workbench::{OpenDatabaseManager, Page};
        use std::os::unix::fs::PermissionsExt;
        let fixture = PathBuf::from(std::env::var_os(PROMPT_FIXTURE).expect("isolated host key prompt fixture"));
        assert_eq!(std::env::var_os("DATAFLECT_STATE_DIR").map(PathBuf::from), Some(fixture.join("state")));
        let trust = fixture.join("state").join(TRUST_FILE);
        let _english = crate::i18n::LangGuard::set("en");
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(1000.), px(780.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        cx.run_until_parked();
        let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
            Some(Page::Database(page)) => page.clone(),
            _ => panic!("Database Manager did not open"),
        });
        let ca = "-----BEGIN CERTIFICATE-----\nQUJD\n-----END CERTIFICATE-----\n".to_owned();
        let endpoint = |alias: &str| Endpoint::parse_for(Engine::Postgres, "reader@127.0.0.1:15432 app").unwrap().with_ssh_bastion(Some(alias)).unwrap();
        let connect = |cx: &mut gpui::VisualTestContext, alias: &str| {
            let (endpoint, ca) = (endpoint(alias), ca.clone());
            page.update_in(cx, |page, window, cx| page.connect_postgres(endpoint, Some(ca), None, "fixture-password".into(), window, cx));
            cx.run_until_parked();
        };
        let prompt = |cx: &mut gpui::VisualTestContext| {
            page.update_in(cx, |page, window, cx| page.postgres.active_picker().map(|picker| picker.read(cx).a11y_view(10, window)))
        };
        let choose = |cx: &mut gpui::VisualTestContext, choice: &str| {
            let picker = page.read_with(cx, |page, _| page.postgres.active_picker().expect("open picker").clone());
            picker.update(cx, |picker, cx| picker.set_query(choice.to_owned(), cx));
            cx.run_until_parked();
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
        };
        let unknown_notice = |cx: &mut gpui::VisualTestContext| {
            page.read_with(cx, |page, _| matches!(page.postgres.notice, Some(Notice::Failed(driver::ProbeError::SshHostKey(HostKeyIssue::Unknown(_))))))
        };

        // An unknown key: the prompt shows the hop, where, the fingerprint and the warning, and offers both choices.
        connect(cx, "edge");
        let view = prompt(cx).expect("the host key prompt");
        assert_eq!(view.placeholder, "Unknown SSH host key");
        let message = view.message.expect("the prompt explains the key");
        for expected in ["edge (hop 2)", "127.0.0.1:2222", "ssh-ed25519", ED25519_FINGERPRINT, "Compare it", "never changes ~/.ssh/known_hosts"] {
            assert!(message.contains(expected), "{expected} in {message}");
        }
        assert_eq!(view.rows.into_iter().map(|(label, _)| label).collect::<Vec<_>>(), ["Trust and connect", "Cancel"]);
        // Enter on the fresh prompt cancels: nothing written, nothing connected, the notice says why.
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        assert!(prompt(cx).is_none());
        assert!(!trust.exists());
        assert!(unknown_notice(cx));
        page.read_with(cx, |page, _| assert!(page.postgres.session.is_none()));
        // Trust: the reported line in an owner-only file, then the one retry connects.
        connect(cx, "edge");
        choose(cx, "Trust and connect");
        assert_eq!(std::fs::read_to_string(&trust).unwrap(), format!("[127.0.0.1]:2222 ssh-ed25519 {ED25519}\n"));
        assert_eq!(std::fs::metadata(&trust).unwrap().permissions().mode() & 0o777, 0o600);
        page.read_with(cx, |page, _| {
            assert!(page.postgres.session.is_some(), "the retry connects");
            assert!(page.postgres.active_picker().is_none());
        });
        page.update_in(cx, |page, window, cx| page.disconnect_postgres(window, cx));
        cx.run_until_parked();
        // A changed key: no prompt and no trust choice, both fingerprints and the file to fix.
        connect(cx, "changed");
        assert!(prompt(cx).is_none(), "a changed key is never offered for approval");
        let label = page.read_with(cx, |page, _| page.postgres.notice.as_ref().map(|notice| notice.label().to_owned())).expect("a notice");
        for expected in [ED25519_FINGERPRINT, OTHER_FINGERPRINT, "/home/me/.ssh/known_hosts", "changed (hop 2)", "will not replace the key"] {
            assert!(label.contains(expected), "{expected} in {label}");
        }
        // The whole message is on screen: the status line wraps it over several lines rather than cutting it off.
        let status = cx.debug_bounds("postgres-probe-status").expect("the status line");
        assert!(status.size.height > px(60.), "the changed key message wraps: {status:?}");
        assert_eq!(std::fs::read_to_string(&trust).unwrap().lines().count(), 1, "nothing more was trusted");
    }
}
