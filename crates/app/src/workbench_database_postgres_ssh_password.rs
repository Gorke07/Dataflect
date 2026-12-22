//! SSH password sign-in for the hops a connection marks (stage 1 of `docs/design/2026-12-21-ssh-parola-2fa.md`).
//!
//! A saved route records only which hops sign in with a password (`Endpoint::ssh_password_hops`), never a password.
//! The passwords live in the operating system's credential store next to the database password, one entry per hop,
//! and in memory only while a connection uses them ([`SshPasswords`], carried on the endpoint like a TLS client
//! identity and sent to the driver inside each request). They never appear in a saved file, a log or an error text.

use std::sync::Arc;

use gpui::AppContext as _;

/// The longest SSH password the driver accepts.
pub(super) const MAX_SSH_PASSWORD_BYTES: usize = 1024;

/// Whether the driver can hand `password` to OpenSSH as one askpass answer: OpenSSH reads a single line.
pub(super) fn valid_ssh_password(password: &str) -> bool {
    !password.is_empty() && password.len() <= MAX_SSH_PASSWORD_BYTES && !password.contains(['\0', '\n', '\r'])
}

/// Whether `hops` can mark the password hops of a route with `jumps` jump hosts: hop numbers from 0 (the first jump
/// host) to `jumps` (the bastion), in increasing order, at least one.
pub(super) fn valid_ssh_password_hops(hops: &[u8], jumps: usize) -> bool {
    !hops.is_empty() && hops.windows(2).all(|pair| pair[0] < pair[1]) && hops.iter().all(|&hop| usize::from(hop) <= jumps)
}

/// A saved list of password hops: present only when not empty, and within the longest route. Whether it fits the
/// route's own length is checked with the rest of the endpoint.
pub(super) fn deserialize_ssh_password_hops<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
    let hops = <Vec<u8> as serde::Deserialize>::deserialize(deserializer)?;
    if !valid_ssh_password_hops(&hops, super::MAX_SSH_JUMPS) {
        return Err(serde::de::Error::custom("invalid SSH password hops"));
    }
    Ok(hops)
}

/// A password (or an answer to a server question) held in memory, wiped when the last copy goes. A best effort: the
/// allocator or the OS may have copies.
pub(super) struct Secret(String);

impl Secret {
    pub(super) fn new(text: String) -> Self {
        Self(text)
    }

    pub(super) fn expose(&self) -> &str {
        &self.0
    }
}

impl Drop for Secret {
    fn drop(&mut self) {
        // SAFETY: zero bytes keep the string valid UTF-8, and nothing reads it after this.
        for byte in unsafe { self.0.as_bytes_mut() } {
            // SAFETY: `byte` is a valid, exclusive reference into the buffer.
            unsafe { std::ptr::write_volatile(byte, 0) };
        }
        std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
    }
}

/// The passwords of a connection's password hops, by hop number.
#[derive(Clone)]
pub(super) struct SshPasswords(Arc<Vec<(u8, Secret)>>);

impl SshPasswords {
    /// Passwords for distinct hops, each one the driver accepts.
    pub(super) fn new(mut entries: Vec<(u8, String)>) -> Option<Self> {
        entries.sort_by_key(|(hop, _)| *hop);
        let valid =
            !entries.is_empty() && entries.windows(2).all(|pair| pair[0].0 < pair[1].0) && entries.iter().all(|(_, password)| valid_ssh_password(password));
        let entries: Vec<(u8, Secret)> = entries.into_iter().map(|(hop, password)| (hop, Secret(password))).collect();
        valid.then(|| Self(Arc::new(entries)))
    }

    pub(super) fn hops(&self) -> impl Iterator<Item = u8> + '_ {
        self.0.iter().map(|(hop, _)| *hop)
    }

    pub(super) fn get(&self, hop: u8) -> Option<&str> {
        self.0.iter().find(|(entry, _)| *entry == hop).map(|(_, password)| password.0.as_str())
    }

    /// These passwords with `hop`'s replaced or added.
    pub(super) fn with(&self, hop: u8, password: String) -> Option<Self> {
        let mut entries: Vec<(u8, String)> = self.0.iter().filter(|(entry, _)| *entry != hop).map(|(entry, secret)| (*entry, secret.0.clone())).collect();
        entries.push((hop, password));
        Self::new(entries)
    }
}

impl std::fmt::Debug for SshPasswords {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SshPasswords([redacted])")
    }
}

/// The credential store entry of one hop's password, next to the profile's own (`<profile key>:ssh-password-v1:<hop>`),
/// so it shares the profile's identity and state directory and goes when the profile's credentials are cleaned up.
pub(super) fn credential_key(profile_key: &str, hop: u8) -> String {
    format!("{profile_key}:ssh-password-v1:{hop}")
}

/// Every entry a profile key can own, for cleanup: one per possible hop.
pub(super) fn all_credential_keys(profile_key: &str) -> impl Iterator<Item = String> + '_ {
    (0..=super::MAX_SSH_JUMPS as u8).map(move |hop| credential_key(profile_key, hop))
}

/// An entry's bytes: the hop's alias, NUL, the password. The alias binds the password to the hop it was entered
/// for: a route edited to put another host at that place reads nothing and asks again.
pub(super) fn pack(alias: &str, password: &str) -> Option<Vec<u8>> {
    (valid_ssh_password(password) && !alias.contains('\0')).then(|| [alias.as_bytes(), b"\0", password.as_bytes()].concat())
}

/// The password of an entry written for `alias`.
pub(super) fn unpack(bytes: Vec<u8>, alias: &str) -> Option<String> {
    let text = String::from_utf8(bytes).ok().map(Secret)?;
    let (stored, password) = text.0.split_once('\0')?;
    (stored == alias && valid_ssh_password(password)).then(|| password.to_owned())
}

impl SshPasswords {
    /// These passwords without `hop`'s, or none when no other is left.
    pub(super) fn without(&self, hop: u8) -> Option<Self> {
        Self::new(self.0.iter().filter(|(entry, _)| *entry != hop).map(|(entry, secret)| (*entry, secret.0.clone())).collect())
    }
}

/// How a hop signs in, as the connection form and its picker show it.
pub(super) fn method_label(endpoint: &super::Endpoint, hop: u8) -> &'static str {
    match (endpoint.ssh_password_hops().contains(&hop), endpoint.ssh_interactive_hops().contains(&hop)) {
        (true, true) => super::t("Password and one-time code"),
        (false, true) => super::t("One-time code"),
        (true, false) => super::t("Password"),
        (false, false) => super::t("Key or agent"),
    }
}

impl super::DatabasePage {
    /// Ask for hop `hop`'s password, then go on connecting. `rejected` says the server refused the previous one.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn prompt_ssh_password(
        &mut self,
        target: super::ConnectionTarget,
        password: String,
        origin: super::PasswordOrigin,
        job: Option<super::schema_compare::data::OpenTransferJob>,
        hop: u8,
        rejected: Option<&'static str>,
        window: &mut super::Window,
        cx: &mut super::Context<Self>,
    ) {
        use super::{Picker, Source, t, tf};
        let hops = target.endpoint.ssh_hops();
        let Some(alias) = hops.get(usize::from(hop)).map(|alias| super::workspace::display_text(alias)) else { return };
        let title = tf("SSH password for {}", &[&alias]);
        let message = rejected.unwrap_or_else(|| t("The SSH password is kept in memory while connected."));
        let picker = cx.new(|cx| Picker::new(vec![Source::Secret { verb: t("Connect") }], &title, "", None, cx).with_message(message));
        let mut pending = Some((target, password, job));
        self.set_postgres_picker(
            picker,
            move |page, picker, _, window, cx| {
                let value = picker.read(cx).query().to_owned();
                picker.update(cx, |picker, cx| picker.set_query(String::new(), cx));
                if !valid_ssh_password(&value) {
                    page.postgres.notice = Some(super::Notice::InvalidSshPassword);
                    cx.notify();
                    return;
                }
                let Some((mut target, password, job)) = pending.take() else { return };
                page.dismiss_postgres_picker(window, cx);
                let passwords = match target.endpoint.ssh_passwords() {
                    Some(passwords) => passwords.with(hop, value),
                    None => SshPasswords::new(vec![(hop, value)]),
                };
                let Some(endpoint) = passwords.and_then(|passwords| target.endpoint.clone().with_ssh_passwords(passwords)) else { return };
                target.endpoint = endpoint;
                page.connect_postgres_for_job(target, password, origin, job, window, cx);
            },
            window,
            cx,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hops_and_passwords_are_bounded() {
        assert!(valid_ssh_password_hops(&[0], 0));
        assert!(valid_ssh_password_hops(&[0, 2, 3], 3));
        for (hops, jumps) in [(&[][..], 3), (&[1], 0), (&[1, 1], 3), (&[2, 1], 3), (&[4], 3)] {
            assert!(!valid_ssh_password_hops(hops, jumps), "{hops:?} {jumps}");
        }
        for password in ["", "a\nb", "a\rb", "a\0b", &"x".repeat(MAX_SSH_PASSWORD_BYTES + 1)] {
            assert!(!valid_ssh_password(password), "{password:?}");
            assert!(SshPasswords::new(vec![(0, password.to_owned())]).is_none());
        }
        assert!(SshPasswords::new(vec![]).is_none());
        assert!(SshPasswords::new(vec![(1, "a".into()), (1, "b".into())]).is_none());
        let passwords = SshPasswords::new(vec![(2, "two".into()), (0, "zero".into())]).unwrap();
        assert_eq!(passwords.hops().collect::<Vec<_>>(), [0, 2]);
        assert_eq!((passwords.get(0), passwords.get(1), passwords.get(2)), (Some("zero"), None, Some("two")));
        let replaced = passwords.with(2, "new".into()).unwrap().with(1, "one".into()).unwrap();
        assert_eq!(replaced.hops().collect::<Vec<_>>(), [0, 1, 2]);
        assert_eq!(replaced.get(2), Some("new"));
        assert_eq!(format!("{passwords:?}"), "SshPasswords([redacted])");
    }

    #[test]
    fn entries_bind_the_alias() {
        let bytes = pack("edge", "pa ss").unwrap();
        assert_eq!(unpack(bytes.clone(), "edge").as_deref(), Some("pa ss"));
        assert_eq!(unpack(bytes, "other"), None);
        assert_eq!(unpack(b"edge".to_vec(), "edge"), None);
        assert_eq!(unpack(b"edge\0".to_vec(), "edge"), None);
        assert!(pack("edge", "").is_none() && pack("ed\0ge", "p").is_none());
        assert_eq!(credential_key("dataflect-native-postgres@x:id", 2), "dataflect-native-postgres@x:id:ssh-password-v1:2");
        assert_eq!(all_credential_keys("k").count(), super::super::MAX_SSH_JUMPS + 1);
    }
}
