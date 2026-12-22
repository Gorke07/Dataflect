//! SSH sign-in with the server's questions, such as one-time codes (stage 2 of `docs/design/2026-12-21-ssh-parola-2fa.md`).
//!
//! The driver runs once per operation and never waits for a person, while a one-time code is good for one sign-in.
//! So a connection whose route has hops marked "one-time code" signs in once, before anything else, into OpenSSH
//! masters the driver starts and leaves running ([`Master`]); every request of that connection names them and goes
//! through them. The app owns their lifetime:
//!
//! - **Start.** Each start that ends at a server question shows the question ([`DatabasePage::prompt_ssh_question`])
//!   and starts again with the answer, until every hop's master runs. Answers live in memory for that sign-in only.
//! - **Stop.** A master is stopped when nothing can use it any more: the last copy of the connection's endpoint goes
//!   (disconnect, another connection, a failed connect, a closed form), a sign-in is cancelled, or the app quits.
//! - **Sweep.** Masters live in a socket directory private to this app instance; at start, the directories of
//!   instances that are gone (killed, crashed) are swept. Two running instances never sweep each other: each holds a
//!   lock on its own record for as long as it runs.
//! - **Lost.** When a run reports the master gone (`ssh_master_unavailable`), the connection is marked as needing to
//!   sign in again and offers it; nothing ever connects without the master.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use super::*;
use driver::ssh_master::{Answer, MAX_ANSWERS, Question};

/// The most starts one sign-in makes (questions answered and answers refused together) before it gives up: a server
/// that keeps asking is not going to accept.
const MAX_ROUNDS: usize = 6;

/// A signed-in (or signing-in) set of masters for one route: its socket directory, the id the app chose for it, and
/// the route it was started for. Clones share it; when the last one goes, its masters are stopped in the background.
#[derive(Clone)]
pub(super) struct Master(Arc<Inner>);

struct Inner {
    dir: String,
    id: String,
    /// The route without passwords, question hops or master: all a check or stop needs.
    route: Endpoint,
    /// A start was sent and no stop yet: the masters may run, and a stop is owed.
    owed: AtomicBool,
    /// A run reported the masters gone.
    lost: AtomicBool,
}

/// Every master of this app instance that may still run, for the stop at quit.
static LIVE: Mutex<Vec<Weak<Inner>>> = Mutex::new(Vec::new());

impl Master {
    /// A new master for `endpoint`'s route, in this instance's socket directory, under an id the app chooses. The
    /// app chooses it, not the driver, so that a start cancelled before any reply can still be stopped.
    pub(super) fn new(endpoint: &Endpoint) -> Result<Self, driver::ProbeError> {
        let unavailable = || driver::ProbeError::Ssh(driver::SshIssue::ClientUnavailable);
        if endpoint.ssh_hops().is_empty() || endpoint.ssh_interactive_hops().is_empty() {
            return Err(driver::ProbeError::Rejected);
        }
        let dir = instance::current().ok_or_else(unavailable)?.dir.clone();
        let id = instance::random_hex(driver::ssh_master::ID_LENGTH / 2).ok_or_else(unavailable)?;
        Ok(Self::with(dir, id, endpoint))
    }

    fn with(dir: String, id: String, endpoint: &Endpoint) -> Self {
        let route = endpoint
            .clone()
            .without_ssh_master()
            .without_ssh_passwords()
            .with_ssh_password_hops(&[])
            .and_then(|route| route.with_ssh_interactive_hops(&[]))
            .unwrap_or_else(|| endpoint.clone().without_ssh_master());
        let inner = Arc::new(Inner { dir, id, route, owed: AtomicBool::new(false), lost: AtomicBool::new(false) });
        if let Ok(mut live) = LIVE.lock() {
            live.retain(|entry| entry.strong_count() > 0);
            live.push(Arc::downgrade(&inner));
        }
        Self(inner)
    }

    pub(super) fn dir(&self) -> &str {
        &self.0.dir
    }

    pub(super) fn id(&self) -> &str {
        &self.0.id
    }

    /// Whether this master was started for `endpoint`'s route: the same hops, in order. Socket names are bound to
    /// them, so a master of another route would never be found.
    pub(super) fn fits(&self, endpoint: &Endpoint) -> bool {
        self.fits_hops(&endpoint.ssh_hops())
    }

    pub(super) fn fits_hops(&self, hops: &[&str]) -> bool {
        self.0.route.ssh_hops() == hops
    }

    pub(super) fn mark_lost(&self) {
        self.0.lost.store(true, Ordering::SeqCst);
    }

    pub(super) fn lost(&self) -> bool {
        self.0.lost.load(Ordering::SeqCst)
    }

    /// After a run that failed without a typed reply (the framed export and backup streams have none): ask the driver
    /// whether the masters still run, and mark the connection lost if not. `true` when they are gone.
    pub(super) fn confirm_lost(&self, driver: &Path) -> bool {
        let gone = driver::ssh_master::check_with(driver, &self.0.route, &self.0.dir, &self.0.id, &QueryCancellation::default()) == Ok(false);
        if gone {
            self.mark_lost();
        }
        gone
    }

    /// A start is about to be sent: from now on a stop is owed.
    fn starting(&self) {
        self.0.owed.store(true, Ordering::SeqCst);
    }

    /// Every hop's master runs again.
    fn signed_in(&self) {
        self.0.lost.store(false, Ordering::SeqCst);
    }

    /// Stop the masters now, in the background, if a stop is owed.
    fn stop_now(&self) {
        self.0.stop_in_background();
    }

    #[cfg(test)]
    /// A master that never started anything, so dropping it sends no stop.
    pub(super) fn for_test(dir: &str, id: &str, endpoint: &Endpoint) -> Self {
        Self::with(dir.into(), id.into(), endpoint)
    }
}

impl Inner {
    fn stop_in_background(&self) {
        if !self.owed.swap(false, Ordering::SeqCst) {
            return;
        }
        let (route, dir, id) = (self.route.clone(), self.dir.clone(), self.id.clone());
        // `-O exit` and the directory lock can take a while; never on the UI thread.
        let _ = std::thread::Builder::new().name("ssh-master-stop".into()).spawn(move || {
            let _ = driver::ssh_master::stop(&route, &dir, &id);
        });
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        self.stop_in_background();
    }
}

impl std::fmt::Debug for Master {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The id makes the socket names unguessable; it stays out of debug output.
        formatter.debug_struct("Master").field("dir", &self.0.dir).finish_non_exhaustive()
    }
}

/// Stop every master of this instance that may still run, handing each stop to a driver that finishes it after the
/// app has gone. GPUI gives quit handlers a moment only, and `-O exit` must not depend on it.
pub(super) fn stop_all_for_quit() {
    let live: Vec<Arc<Inner>> = LIVE.lock().map(|live| live.iter().filter_map(Weak::upgrade).collect()).unwrap_or_default();
    for inner in live {
        if inner.owed.swap(false, Ordering::SeqCst) {
            let _ = driver::ssh_master::stop_detached(&inner.route, &inner.dir, &inner.id);
        }
    }
}

/// The app's master lifecycle: the stop at quit, and the sweep of instances that are gone. Started once at launch.
pub(crate) fn start(cx: &mut App) {
    struct Lifecycle {
        _quit: gpui::Subscription,
    }
    impl gpui::Global for Lifecycle {}
    if cx.has_global::<Lifecycle>() {
        return;
    }
    let quit = cx.on_app_quit(|_| {
        stop_all_for_quit();
        std::future::ready(())
    });
    cx.set_global(Lifecycle { _quit: quit });
    cx.background_spawn(async {
        // Our own record is created and locked first, so the sweep can never take it for a stale one.
        if let Some(instance) = instance::current() {
            instance::sweep_stale(&instance.records, &instance.record, instance::socket_parent(), |dir| driver::ssh_master::sweep(dir).is_ok());
        }
    })
    .detach();
}

/// This app instance's socket directory and its record.
///
/// The directory cannot be under the state directory: the driver writes it into OpenSSH options and proxy commands
/// and binds sockets inside it, so it must be plain words and at most 59 bytes, and the state directory on macOS is
/// `~/Library/Application Support/…`. So the sockets go in a fresh `/tmp/dfm-<random>` (owner-only, 0700), and the
/// state directory holds, per running instance, a record that names it: `ssh-masters/<random>.lock`, locked for as
/// long as the instance runs. A record whose lock can be taken belongs to an instance that is gone.
#[cfg(unix)]
mod instance {
    use std::io::{Read, Write};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;

    pub(in super::super) struct Instance {
        pub(in super::super) dir: String,
        pub(in super::super) records: PathBuf,
        pub(in super::super) record: PathBuf,
        /// Held, locked, until the process exits; the lock tells other instances this one runs.
        _lock: std::fs::File,
    }

    const SOCKET_PARENT: &str = "/tmp";
    const SOCKET_PREFIX: &str = "dfm-";
    const RECORD_SUFFIX: &str = ".lock";
    const RECORD_LIMIT: u64 = 256;

    pub(in super::super) fn socket_parent() -> &'static Path {
        Path::new(SOCKET_PARENT)
    }

    pub(in super::super) fn current() -> Option<&'static Instance> {
        static INSTANCE: OnceLock<Option<Instance>> = OnceLock::new();
        INSTANCE
            .get_or_init(|| {
                let records = crate::workbench::state_path()?.parent()?.join("ssh-masters");
                create(&records, Path::new(SOCKET_PARENT)).ok()
            })
            .as_ref()
    }

    /// `bytes` random bytes from the operating system, as lowercase hexadecimal.
    pub(in super::super) fn random_hex(bytes: usize) -> Option<String> {
        let mut buffer = vec![0; bytes];
        std::fs::File::open("/dev/urandom").and_then(|mut random| random.read_exact(&mut buffer)).ok()?;
        Some(buffer.iter().map(|byte| format!("{byte:02x}")).collect())
    }

    fn euid() -> u32 {
        // SAFETY: geteuid only reads this process's credentials.
        unsafe { libc::geteuid() }
    }

    /// A directory of this user, not a link, that nobody else can enter.
    fn private_dir(path: &Path) -> bool {
        std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir() && metadata.uid() == euid() && metadata.mode() & 0o077 == 0)
    }

    /// Whether `file`, as opened, is still the file at `path`: a sweeper removes a record only while it holds its
    /// lock, so a record locked after being removed is not the one at the path any more.
    fn same_file(file: &std::fs::File, path: &Path) -> bool {
        match (file.metadata(), std::fs::symlink_metadata(path)) {
            (Ok(open), Ok(named)) => open.dev() == named.dev() && open.ino() == named.ino(),
            _ => false,
        }
    }

    pub(in super::super) fn create(records: &Path, parent: &Path) -> std::io::Result<Instance> {
        let refused = || std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        crate::fsutil::create_private_dir(records)?;
        if !private_dir(records) {
            return Err(refused());
        }
        for _ in 0..8 {
            let token = random_hex(8).ok_or_else(refused)?;
            let record = records.join(format!("{token}{RECORD_SUFFIX}"));
            let mut lock = match crate::fsutil::create_private(&record) {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            };
            // A sweeper that found the record before it was locked owns it now and will remove it: pick another.
            if lock.try_lock().is_err() || !same_file(&lock, &record) {
                continue;
            }
            let dir = match socket_dir(parent) {
                Ok(dir) => dir,
                Err(error) => {
                    let _ = std::fs::remove_file(&record);
                    return Err(error);
                }
            };
            if lock.write_all(dir.as_bytes()).and_then(|()| lock.sync_all()).is_err() {
                let _ = std::fs::remove_dir(&dir);
                let _ = std::fs::remove_file(&record);
                return Err(refused());
            }
            return Ok(Instance { dir, records: records.to_owned(), record, _lock: lock });
        }
        Err(refused())
    }

    /// A new owner-only directory `<parent>/dfm-<random>`, as `mkdtemp` would make it.
    fn socket_dir(parent: &Path) -> std::io::Result<String> {
        for _ in 0..8 {
            let name = format!("{SOCKET_PREFIX}{}", random_hex(6).ok_or(std::io::ErrorKind::Other)?);
            let path = parent.join(name);
            let Some(text) = path.to_str().filter(|text| super::driver::ssh_master::valid_dir(text)).map(str::to_owned) else {
                return Err(std::io::ErrorKind::InvalidInput.into());
            };
            match std::fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
            // The umask can only take bits away; the driver wants exactly 0700.
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))?;
            if !std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_dir() && metadata.uid() == euid() && metadata.mode() & 0o7777 == 0o700) {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            return Ok(text);
        }
        Err(std::io::ErrorKind::AlreadyExists.into())
    }

    /// Sweep the socket directory of every instance that is gone, then remove the directory and its record. A record
    /// that is locked belongs to a running instance and is left alone, as is `own`. A directory the sweep could not
    /// empty keeps its record, for the next start. Returns the directories swept.
    pub(in super::super) fn sweep_stale(records: &Path, own: &Path, parent: &Path, sweep: impl Fn(&str) -> bool) -> Vec<String> {
        let mut swept = Vec::new();
        let Ok(entries) = std::fs::read_dir(records) else { return swept };
        for entry in entries.filter_map(Result::ok) {
            let path = entry.path();
            if path == own || !path.to_str().is_some_and(|name| name.ends_with(RECORD_SUFFIX)) {
                continue;
            }
            if !std::fs::symlink_metadata(&path).is_ok_and(|metadata| metadata.is_file() && metadata.uid() == euid()) {
                continue;
            }
            let Ok(mut file) = std::fs::OpenOptions::new().read(true).open(&path) else { continue };
            if crate::fsutil::try_lock_settled(&file).is_err() || !same_file(&file, &path) {
                continue;
            }
            let mut text = String::new();
            if (&mut file).take(RECORD_LIMIT).read_to_string(&mut text).is_err() {
                continue;
            }
            let dir = text.trim();
            let named = Path::new(dir);
            // Only a directory this app makes: under the socket parent, with its prefix, private to this user.
            let ours = super::driver::ssh_master::valid_dir(dir)
                && named.parent() == Some(parent)
                && named.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.starts_with(SOCKET_PREFIX));
            if ours && private_dir(named) {
                if !sweep(dir) {
                    continue;
                }
                swept.push(dir.to_owned());
                // Only an empty directory goes: a socket that still accepts was left by the sweep on purpose.
                if std::fs::remove_dir(named).is_err() {
                    continue;
                }
            }
            // The record goes last, still locked: a directory never outlives the record that names it.
            let _ = std::fs::remove_file(&path);
        }
        swept
    }
}

/// Without unix sockets there are no masters (the driver refuses them on Windows): every question hop is refused
/// before anything is sent.
#[cfg(not(unix))]
mod instance {
    pub(in super::super) struct Instance {
        pub(in super::super) dir: String,
        pub(in super::super) records: std::path::PathBuf,
        pub(in super::super) record: std::path::PathBuf,
    }

    pub(in super::super) fn current() -> Option<&'static Instance> {
        None
    }

    pub(in super::super) fn socket_parent() -> &'static std::path::Path {
        std::path::Path::new("")
    }

    pub(in super::super) fn random_hex(_: usize) -> Option<String> {
        None
    }

    pub(in super::super) fn sweep_stale(_: &std::path::Path, _: &std::path::Path, _: &std::path::Path, _: impl Fn(&str) -> bool) -> Vec<String> {
        Vec::new()
    }
}

/// What a sign-in goes on to once every hop's master runs.
pub(super) enum AfterSignIn {
    /// Connect, or test the connection form, through the new master (the same retries a trusted host key makes).
    Retry(ssh_host_keys::Retry),
    /// The open connection's master was lost: sign it in again, under the same id, for the same connection.
    Reauth { master: Master },
}

/// One sign-in in progress: the route with its passwords, the master, the answers given so far (for hops that ask
/// more than one question, every answer goes with each start), and what comes after. Dropped before it succeeded,
/// it stops the masters it may have started: a cancelled question, a dismissed prompt, a failure.
struct SignIn {
    endpoint: Endpoint,
    master: Master,
    answers: Vec<Answer>,
    rounds: usize,
    after: Option<AfterSignIn>,
}

impl Drop for SignIn {
    fn drop(&mut self) {
        if self.after.is_some() {
            self.master.stop_now();
        }
    }
}

impl DatabasePage {
    /// Sign in to `endpoint`'s route, answering the server's questions, then go on with `after`.
    pub(super) fn begin_ssh_sign_in(&mut self, endpoint: Endpoint, after: AfterSignIn, window: &mut Window, cx: &mut Context<Self>) {
        let master = match &after {
            AfterSignIn::Reauth { master } => Ok(master.clone()),
            AfterSignIn::Retry(_) => Master::new(&endpoint),
        };
        let master = match master {
            Ok(master) => master,
            Err(error) => {
                self.fail_ssh_sign_in(after, Notice::Failed(error), window, cx);
                return;
            }
        };
        let sign_in = SignIn { endpoint: endpoint.without_ssh_master(), master, answers: Vec::new(), rounds: 0, after: Some(after) };
        self.run_ssh_sign_in(sign_in, None, window, cx);
    }

    /// One start: every master that does not run yet, with the answers so far. `refused` says the server did not
    /// accept the last answer, for the question that follows.
    fn run_ssh_sign_in(&mut self, sign_in: SignIn, refused: Option<&'static str>, window: &mut Window, cx: &mut Context<Self>) {
        let (id, token) = self.postgres.start_work(WorkKind::SigningInSsh);
        sign_in.master.starting();
        let task = cx.background_spawn(async move {
            let result = driver::ssh_master::start(&sign_in.endpoint, sign_in.master.dir(), sign_in.master.id(), &sign_in.answers, &token);
            (sign_in, result)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (mut sign_in, result) = task.await;
            this.update_in(cx, |page, window, cx| {
                // Cancelled or replaced: dropping the sign-in stops what it started.
                if !page.postgres.finish_work(id) {
                    return;
                }
                sign_in.rounds += 1;
                match result {
                    Ok(None) => page.finish_ssh_sign_in(sign_in, window, cx),
                    Ok(Some(_)) | Err(driver::ProbeError::Ssh(driver::SshIssue::AuthRejected { .. })) if sign_in.rounds >= MAX_ROUNDS => {
                        let after = sign_in.after.take();
                        drop(sign_in);
                        if let Some(after) = after {
                            page.fail_ssh_sign_in(after, Notice::SshTooManyQuestions, window, cx);
                        }
                    }
                    Ok(Some(question)) => page.prompt_ssh_question(sign_in, question, refused, window, cx),
                    // The server refused an answer: ask its question again, without that hop's answers. When no answer
                    // went to that hop it was the password, and the sign-in fails as stage 1's would.
                    Err(driver::ProbeError::Ssh(driver::SshIssue::AuthRejected { hop })) if sign_in.answers.iter().any(|answer| answer.hop() == hop) => {
                        sign_in.answers.retain(|answer| answer.hop() != hop);
                        let refused = t("The SSH server did not accept the answer. Check it and try again.");
                        page.run_ssh_sign_in(sign_in, Some(refused), window, cx);
                    }
                    Err(error) => {
                        let after = sign_in.after.take();
                        // Stop first: a later step (another prompt) must not find these masters running.
                        sign_in.master.stop_now();
                        drop(sign_in);
                        if let Some(after) = after {
                            page.fail_ssh_sign_in(after, Notice::Failed(error), window, cx);
                        }
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn finish_ssh_sign_in(&mut self, mut sign_in: SignIn, window: &mut Window, cx: &mut Context<Self>) {
        let Some(after) = sign_in.after.take() else { return };
        let master = sign_in.master.clone();
        // The answers are wiped here; only the master goes on.
        drop(sign_in);
        master.signed_in();
        match after {
            AfterSignIn::Retry(ssh_host_keys::Retry::Connect { mut target, password, origin, job }) => {
                let Some(endpoint) = target.endpoint.clone().without_ssh_master().with_ssh_master(master) else {
                    self.postgres.notice = Some(Notice::Failed(driver::ProbeError::Rejected));
                    return;
                };
                target.endpoint = endpoint;
                self.connect_postgres_for_job(target, password, origin, job, window, cx);
            }
            AfterSignIn::Retry(ssh_host_keys::Retry::VerifyForm { saving }) => {
                if let Some(form) = self.postgres.connection_form.as_mut()
                    && form.keep_ssh_master(master)
                {
                    self.verify_connection_form(saving, window, cx);
                }
            }
            AfterSignIn::Reauth { .. } => self.postgres.notice = None,
        }
    }

    fn fail_ssh_sign_in(&mut self, after: AfterSignIn, notice: Notice, window: &mut Window, cx: &mut Context<Self>) {
        match after {
            AfterSignIn::Retry(retry) if self.postgres.offers_host_key(&notice) => self.prompt_host_key(notice, retry, window, cx),
            AfterSignIn::Retry(ssh_host_keys::Retry::Connect { target, password, origin, job }) => {
                if matches!(origin, PasswordOrigin::ConnectionForm) {
                    self.show_connection_form_error(notice, window);
                    return;
                }
                // A refused password on a hop that also asks a code is asked for again, as stage 1 asks it.
                if let Notice::Failed(driver::ProbeError::Ssh(driver::SshIssue::AuthRejected { hop })) = notice
                    && target.endpoint.ssh_password_hops().contains(&hop)
                {
                    let endpoint = match target.endpoint.ssh_passwords().map(|passwords| passwords.without(hop)) {
                        Some(Some(rest)) => target.endpoint.clone().without_ssh_passwords().with_ssh_passwords(rest),
                        _ => Some(target.endpoint.clone().without_ssh_passwords()),
                    };
                    if let Some(endpoint) = endpoint {
                        let target = ConnectionTarget { endpoint, lease: None, ..target };
                        let refused = t("The SSH server did not accept the password. Check the SSH password and try again.");
                        self.prompt_ssh_password(target, password, origin, job, hop, Some(refused), window, cx);
                        return;
                    }
                }
                self.postgres.notice = Some(notice);
            }
            AfterSignIn::Retry(ssh_host_keys::Retry::VerifyForm { .. }) => self.show_connection_form_error(notice, window),
            AfterSignIn::Reauth { .. } => self.postgres.notice = Some(notice),
        }
    }

    /// Show a server question and take the answer, masked. The hop and `user@host` come from the driver and the
    /// route; the server's own text is untrusted, so it is shown as a quoted line in the message only, never as a
    /// title, a row or a template.
    fn prompt_ssh_question(&mut self, sign_in: SignIn, question: Question, refused: Option<&'static str>, window: &mut Window, cx: &mut Context<Self>) {
        let hops: Vec<String> = sign_in.endpoint.ssh_hops().into_iter().map(workspace::display_text).collect();
        let Some(alias) = hops.get(usize::from(question.hop)).cloned() else { return };
        let title = tf("SSH sign-in for {}", &[&alias]);
        let mut message = String::new();
        if let Some(refused) = refused {
            message.push_str(refused);
            message.push('\n');
        }
        message.push_str(&tf(
            "{} (hop {} of {}) asks, as {}:",
            &[&alias, &(usize::from(question.hop) + 1), &hops.len(), &workspace::display_text(&question.client)],
        ));
        message.push_str("\n“");
        message.push_str(&workspace::display_text(&question.server_text));
        message.push_str("”\n");
        message.push_str(t("This text comes from the server. Dataflect sends your answer once and never stores it. Press Escape to cancel."));
        // One masked input; Escape dismisses the prompt, which drops the sign-in and stops what it started.
        let picker = cx.new(|cx| Picker::new(vec![Source::Secret { verb: t("Send answer") }], &title, "", None, cx).with_message(message));
        let mut pending = Some((sign_in, question));
        self.set_postgres_picker(
            picker,
            move |page, picker, pick, window, cx| match pick {
                Pick::Input => {
                    let value = picker.read(cx).query().to_owned();
                    picker.update(cx, |picker, cx| picker.set_query(String::new(), cx));
                    let Some((_, question)) = pending.as_ref() else { return };
                    let Some(answer) = Answer::new(question, value) else {
                        picker.update(cx, |picker, cx| picker.set_message(t("Enter an answer of up to 1024 bytes on a single line."), cx));
                        return;
                    };
                    let Some((mut sign_in, _)) = pending.take() else { return };
                    // At most as many answers as the driver takes; the oldest is the least likely to be asked again.
                    if sign_in.answers.len() >= MAX_ANSWERS {
                        sign_in.answers.remove(0);
                    }
                    sign_in.answers.push(answer);
                    page.dismiss_postgres_picker(window, cx);
                    page.run_ssh_sign_in(sign_in, None, window, cx);
                }
                _ => {}
            },
            window,
            cx,
        );
    }

    /// The open connection's master is gone: sign in again, under the same id, answering the server's questions.
    pub(super) fn reauth_ssh_master(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(session) = &self.postgres.session else { return };
        let Some(master) = session.endpoint.ssh_master().filter(|master| master.lost()).cloned() else { return };
        let endpoint = session.endpoint.clone();
        self.begin_ssh_sign_in(endpoint, AfterSignIn::Reauth { master }, window, cx);
    }
}

impl DatabasePage {
    /// The offer to sign in again, under the status line, while the open connection's master is lost.
    pub(in super::super) fn ssh_reauth_row(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let id = "postgres-ssh-reauth";
        let label = t("Sign in to SSH again");
        let button = crate::a11y_controls::press_on(
            div()
                .id(id)
                .debug_selector(|| "postgres-ssh-reauth".into())
                .flex()
                .flex_none()
                .items_center()
                .h(px(26.))
                .px(px(9.))
                .rounded(px(theme::radius::SM))
                .border_1()
                .border_color(c(p.border))
                .cursor_pointer()
                .hover(|button| button.bg(c(p.surface_hover)))
                .child(label),
            crate::a11y_controls::Control::button(t("Database Manager"), id, label, |_, _| {}),
            cx,
            |page, window, cx| page.reauth_ssh_master(window, cx),
        );
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.))
            .px(px(10.))
            .py(px(5.))
            .border_b_1()
            .border_color(c(p.border))
            .child(div().min_w_0().text_color(c(p.text_muted)).child(t("This connection's SSH sign-in has ended. Nothing runs until you sign in again.")))
            .child(button)
    }
}

impl PostgresPreview {
    /// Whether the open connection must sign in to SSH again before anything else can run.
    pub(in super::super) fn ssh_reauth_needed(&self) -> bool {
        self.work.is_none() && self.session.as_ref().and_then(|session| session.endpoint.ssh_master()).is_some_and(Master::lost)
    }
}

#[cfg(test)]
#[path = "workbench_database_postgres_ssh_master_tests.rs"]
mod tests;
