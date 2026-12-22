//! Dedicated editor for a new native database connection.

use super::profiles::Store;
use super::*;

#[path = "workbench_database_connection_url.rs"]
mod connection_url;
#[path = "workbench_database_connection_form_view.rs"]
mod view;

pub(super) struct ConnectionForm {
    engine: Engine,
    section: Section,
    section_focus: [FocusHandle; 2],
    advanced_open: bool,
    general_scroll: gpui::ScrollHandle,
    environment: Environment,
    environment_open: bool,
    environment_focus: FocusHandle,
    environment_options: [FocusHandle; Environment::CHOICES.len()],
    mysql_session_time_zone: Option<String>,
    ssh_bastion: Option<String>,
    /// The jump hosts before the bastion, in order; empty without a bastion.
    ssh_jumps: Vec<String>,
    /// The hops that sign in with a password (jump hosts from 0, the bastion last), and the passwords typed for them.
    ssh_password_hops: Vec<u8>,
    ssh_passwords: Option<ssh_password::SshPasswords>,
    /// The hops whose servers ask questions such as a one-time code, and the master a Test signed in to: kept while
    /// the form is open, so another Test or Connect does not ask for a new code; dropped (stopped) with the form or
    /// when the route changes.
    ssh_interactive_hops: Vec<u8>,
    ssh_master: Option<ssh_master::Master>,
    focus: FocusHandle,
    name: Entity<TextField>,
    host: Entity<TextField>,
    port: Entity<TextField>,
    database: Entity<TextField>,
    user: Entity<TextField>,
    _fields_changed: [Subscription; 5],
    _host_url: Subscription,
    /// The Host text at its last change, to tell a paste from typing.
    host_seen: String,
    password: Option<String>,
    remember: bool,
    ca: Option<String>,
    client_identity: Option<client_identity::Identity>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Section {
    General,
    Security,
}

impl Section {
    fn for_error(notice: &Notice) -> Option<Self> {
        match notice {
            Notice::InvalidAddress
            | Notice::InvalidProfile
            | Notice::Failed(driver::ProbeError::ReadIssue(driver::ReadIssue::AuthenticationFailed | driver::ReadIssue::ConnectionFailed)) => {
                Some(Self::General)
            }
            Notice::InvalidCertificate
            | Notice::InvalidSshPassword
            | Notice::InvalidClientIdentity
            | Notice::Failed(driver::ProbeError::ReadIssue(driver::ReadIssue::TlsFailed) | driver::ProbeError::Ssh(_) | driver::ProbeError::SshHostKey(_)) => {
                Some(Self::Security)
            }
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
enum FormAction {
    SelectSection(Section),
    ToggleAdvanced,
    Engine(Engine),
    ToggleEnvironment,
    SetEnvironment(Environment),
    TimeZone,
    Password,
    ToggleRemember,
    Certificate,
    ChooseClientIdentity,
    ClearClientIdentity,
    ChooseSshBastion,
    ChooseSshJumps,
    ChooseSshSignIn,
    ClearSshBastion,
    Test,
    Save,
    Connect,
    Close,
    CancelVerification,
}

/// The database a new connection starts with: ClickHouse's own `default` database, which every server has and
/// where it resolves unqualified names, and Redis's logical database 0, which every server has; other engines have no
/// such name, so the user types one.
fn default_database(engine: Engine) -> &'static str {
    match engine {
        Engine::ClickHouse => "default",
        Engine::Redis => "0",
        // MongoDB's `admin`, where server-wide users are defined: the profile's database is the authentication
        // database (`authSource`).
        Engine::MongoDb => "admin",
        _ => "",
    }
}

/// The user a new connection starts with: Redis's `default` user, which a server without ACL users logs in as with its
/// `requirepass` password; other engines have no such user.
fn default_user(engine: Engine) -> &'static str {
    if engine == Engine::Redis { "default" } else { "" }
}

impl ConnectionForm {
    fn new(engine: Engine, cx: &mut Context<DatabasePage>) -> Self {
        let field = |cx: &mut Context<DatabasePage>, placeholder: &str, value: &str| {
            cx.new(|cx| {
                let mut field = TextField::new(placeholder, cx).with_tab_stop();
                field.set_text(value, cx);
                field
            })
        };
        let [name, host, port, database, user] = [
            field(cx, t("Optional unless saving"), ""),
            field(cx, "localhost", ""),
            field(cx, "", &engine.port().to_string()),
            field(cx, "", default_database(engine)),
            field(cx, "", default_user(engine)),
        ];
        let fields_changed = [&name, &host, &port, &database, &user].map(|field| cx.observe(field, |_, _, cx| cx.notify()));
        let host_url = cx.observe(&host, |page, host, cx| page.fill_connection_form_from_url(&host, cx));
        Self {
            engine,
            section: Section::General,
            section_focus: std::array::from_fn(|_| cx.focus_handle()),
            advanced_open: false,
            general_scroll: gpui::ScrollHandle::new(),
            environment: Environment::default(),
            environment_open: false,
            environment_focus: cx.focus_handle(),
            environment_options: std::array::from_fn(|_| cx.focus_handle()),
            mysql_session_time_zone: None,
            ssh_bastion: None,
            ssh_jumps: Vec::new(),
            ssh_password_hops: Vec::new(),
            ssh_passwords: None,
            ssh_interactive_hops: Vec::new(),
            ssh_master: None,
            focus: cx.focus_handle(),
            name,
            host,
            port,
            database,
            user,
            _fields_changed: fields_changed,
            _host_url: host_url,
            host_seen: String::new(),
            password: None,
            remember: false,
            ca: None,
            client_identity: None,
        }
    }

    fn validation(&self, cx: &App) -> FieldValidation {
        let [host, port, database, user, name] = [&self.host, &self.port, &self.database, &self.user, &self.name].map(|field| field.read(cx).text().trim());
        FieldValidation {
            host: check_field(host, valid_endpoint_host, t("Enter a host to continue."), t("Enter a hostname or IP address.")),
            port: check_field(port, |value| value.parse::<u16>().is_ok_and(|port| port > 0), t("Enter a port to continue."), t("Use a port from 1 to 65535.")),
            database: check_field(
                database,
                |value| Endpoint::valid_database(self.engine, value),
                t("Enter a database name to continue."),
                t("This database name is invalid."),
            ),
            user: check_field(
                user,
                |value| Endpoint::valid_user(self.engine, value),
                t("Enter a username to continue."),
                t("This username is invalid for the selected engine."),
            ),
            name: check_field(
                name,
                profiles::valid_profile_name,
                t("Enter a connection name to save."),
                t("Use a connection name of 1–80 printable characters."),
            ),
        }
    }

    fn set_engine(&mut self, engine: Engine, cx: &mut Context<DatabasePage>) {
        let previous = self.engine;
        self.engine = engine;
        self.mysql_session_time_zone = None;
        self.ssh_bastion = None;
        self.ssh_jumps.clear();
        self.clear_ssh_sign_in();
        if self.client_identity.take().is_some() {
            self.remember = false;
        }
        self.port.update(cx, |field, cx| field.set_text(&engine.port().to_string(), cx));
        // A default the previous engine filled in is replaced by this engine's; a value the user typed stays.
        let database = self.database.read(cx).text().trim().to_owned();
        if database.is_empty() || database == default_database(previous) {
            self.database.update(cx, |field, cx| field.set_text(default_database(engine), cx));
        }
        let user = self.user.read(cx).text().trim().to_owned();
        if user.is_empty() || user == default_user(previous) {
            self.user.update(cx, |field, cx| field.set_text(default_user(engine), cx));
        }
    }

    /// Spread a connection URL pasted into the Host field over the form. The password moves to the masked password
    /// and the Host field keeps only the host, so the secret is never left in plain text.
    fn apply_url(&mut self, url: connection_url::ConnectionUrl, cx: &mut Context<DatabasePage>) {
        if url.engine != self.engine {
            self.set_engine(url.engine, cx);
        }
        self.host.update(cx, |field, cx| field.set_text(&url.host, cx));
        if let Some(port) = url.port {
            self.port.update(cx, |field, cx| field.set_text(&port.to_string(), cx));
        }
        for (field, value) in [(&self.database, url.database), (&self.user, url.user)] {
            if let Some(value) = value {
                field.update(cx, |field, cx| field.set_text(&value, cx));
            }
        }
        if let Some(password) = url.password {
            self.password = Some(password);
        }
    }

    fn section_focus(&self, section: Section) -> &FocusHandle {
        &self.section_focus[section as usize]
    }

    fn reveal_error_section(&mut self, notice: &Notice) -> Option<FocusHandle> {
        let section = Section::for_error(notice).filter(|&section| section != self.section)?;
        self.section = section;
        Some(self.section_focus(section).clone())
    }

    fn endpoint(&self, cx: &App) -> Option<Endpoint> {
        let endpoint = Endpoint::from_parts(
            self.engine,
            self.user.read(cx).text().trim(),
            self.host.read(cx).text().trim(),
            self.port.read(cx).text().trim().parse().ok()?,
            self.database.read(cx).text().trim(),
        )?
        .with_mysql_session_time_zone(self.mysql_session_time_zone.as_deref())?
        .with_ssh_bastion(self.ssh_bastion.as_deref())?
        .with_ssh_jumps(&self.ssh_jumps)?
        .with_ssh_password_hops(&self.ssh_password_hops)?
        .with_ssh_interactive_hops(&self.ssh_interactive_hops)?;
        let endpoint = match &self.ssh_passwords {
            Some(passwords) => endpoint.with_ssh_passwords(passwords.clone())?,
            None => endpoint,
        };
        // The master signed in for this very route, if any; a route edited since then signs in anew.
        let endpoint = match &self.ssh_master {
            Some(master) => endpoint.clone().with_ssh_master(master.clone()).unwrap_or(endpoint),
            None => endpoint,
        };
        if let Some(identity) = &self.client_identity { endpoint.with_client_identity(identity.clone()) } else { Some(endpoint) }
    }

    /// Keep the master a sign-in just started for this form's route, for its Test and Connect; `false` when the
    /// route changed meanwhile.
    pub(super) fn keep_ssh_master(&mut self, master: ssh_master::Master) -> bool {
        let fits = self.ssh_bastion.is_some() && {
            let hops: Vec<&str> = self.ssh_jumps.iter().map(String::as_str).chain(self.ssh_bastion.as_deref()).collect();
            master.fits_hops(&hops)
        };
        if fits {
            self.ssh_master = Some(master);
        }
        fits
    }

    fn clear_ssh_sign_in(&mut self) {
        self.ssh_password_hops.clear();
        self.ssh_passwords = None;
        self.ssh_interactive_hops.clear();
        self.ssh_master = None;
    }

    /// Take the route a picker returned: its bastion, jump hosts and password hops, keeping typed passwords only for
    /// hops that still sign in with one.
    fn set_ssh_route(&mut self, endpoint: &Endpoint) {
        self.ssh_bastion = endpoint.ssh_bastion().map(str::to_owned);
        self.ssh_jumps = endpoint.ssh_jumps().to_vec();
        self.ssh_password_hops = endpoint.ssh_password_hops().to_vec();
        self.ssh_interactive_hops = endpoint.ssh_interactive_hops().to_vec();
        if self.ssh_master.as_ref().is_some_and(|master| !master.fits(endpoint)) {
            self.ssh_master = None;
        }
        let hops = &self.ssh_password_hops;
        self.ssh_passwords = self.ssh_passwords.take().and_then(|passwords| {
            let kept = passwords.hops().filter(|hop| hops.contains(hop)).filter_map(|hop| Some((hop, passwords.get(hop)?.to_owned()))).collect();
            ssh_password::SshPasswords::new(kept)
        });
    }
}

#[derive(Clone, Copy)]
enum FieldIssue {
    Missing(&'static str),
    Invalid(&'static str),
}

impl FieldIssue {
    fn message(self) -> &'static str {
        match self {
            Self::Missing(message) | Self::Invalid(message) => message,
        }
    }

    fn inline(self) -> Option<&'static str> {
        match self {
            Self::Invalid(message) => Some(message),
            Self::Missing(_) => None,
        }
    }
}

struct FieldValidation {
    host: Option<FieldIssue>,
    port: Option<FieldIssue>,
    database: Option<FieldIssue>,
    user: Option<FieldIssue>,
    name: Option<FieldIssue>,
}

impl FieldValidation {
    fn endpoint_issue(&self) -> Option<FieldIssue> {
        self.host.or(self.port).or(self.database).or(self.user)
    }
}

fn check_field(value: &str, valid: impl FnOnce(&str) -> bool, missing: &'static str, invalid: &'static str) -> Option<FieldIssue> {
    if value.is_empty() { Some(FieldIssue::Missing(missing)) } else { (!valid(value)).then_some(FieldIssue::Invalid(invalid)) }
}

impl DatabasePage {
    pub(in super::super) fn render_database_connection_form(&self, p: &Palette, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        self.postgres.connection_form.as_ref().map(|form| view::render(form, self, p, cx))
    }

    fn can_use_database_connection_form(&self, cx: &App) -> bool {
        !self.busy
            && self.document_switch_allowed(cx)
            && !self.postgres.navigation_blocked()
            && !self.sqlite_edit_navigation_blocked()
            && !self.sqlite_import_blocks_navigation()
    }

    pub(in super::super) fn can_open_database_connection_form(&self, cx: &App) -> bool {
        self.can_use_database_connection_form(cx) && self.inline_picker.is_none() && self.export_parameters.is_none()
    }

    pub(in super::super) fn open_new_database_connection_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_database_connection_form(Engine::Postgres, window, cx);
    }

    pub(super) fn open_database_connection_form(&mut self, engine: Engine, window: &mut Window, cx: &mut Context<Self>) {
        // A DuckDB file has no server to describe: choosing it opens the file picker instead of the form.
        if engine.is_local_file() {
            self.open_duckdb_file(window, cx);
            return;
        }
        self.dismiss_postgres_picker(window, cx);
        if !self.can_open_database_connection_form(cx) {
            return;
        }
        self.postgres.notice = None;
        let form = ConnectionForm::new(engine, cx);
        window.focus(&form.name.focus_handle(cx));
        self.postgres.connection_form = Some(form);
        cx.notify();
    }

    fn fill_connection_form_from_url(&mut self, host: &Entity<TextField>, cx: &mut Context<Self>) {
        let Some(form) = self.postgres.connection_form.as_mut().filter(|form| &form.host == host) else { return };
        let text = host.read(cx).text().to_owned();
        // Only a paste adds several characters in one change. Reacting to typing would split
        // `postgres://u` into a host of `u` before the rest of the URL is typed.
        let pasted = text.chars().count() > form.host_seen.chars().count() + 1;
        form.host_seen.clone_from(&text);
        let Some(url) = connection_url::parse(&text).filter(|_| pasted) else { return };
        form.apply_url(url, cx);
        self.postgres.notice = None;
        cx.notify();
    }

    fn connection_form_action(&mut self, action: FormAction, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(action, FormAction::CancelVerification) && self.postgres.can_cancel() {
            self.postgres.cancel_work();
            // A connection or its test is being cancelled here, not a query.
            self.postgres.notice = Some(Notice::Failed(driver::ProbeError::Cancelled));
            cx.notify();
            return;
        }
        if !self.can_use_database_connection_form(cx) {
            return;
        }
        let Some(form) = self.postgres.connection_form.as_mut() else { return };
        match action {
            FormAction::SelectSection(section) => {
                form.environment_open = false;
                form.section = section;
                window.focus(form.section_focus(section));
            }
            FormAction::ToggleAdvanced => {
                form.environment_open = false;
                form.advanced_open = !form.advanced_open;
                if form.advanced_open {
                    form.general_scroll.scroll_to_bottom();
                }
            }
            FormAction::Engine(engine) if form.engine != engine => {
                form.set_engine(engine, cx);
                self.postgres.notice = None;
            }
            FormAction::ToggleEnvironment if form.advanced_open && form.section == Section::General => {
                form.environment_open = !form.environment_open;
                if form.environment_open {
                    let index = Environment::CHOICES.iter().position(|choice| *choice == form.environment).unwrap_or(0);
                    form.general_scroll.scroll_to_bottom();
                    window.focus(&form.environment_options[index]);
                } else {
                    window.focus(&form.environment_focus);
                }
            }
            FormAction::SetEnvironment(environment) if form.environment_open => {
                form.environment = environment;
                form.environment_open = false;
                window.focus(&form.environment_focus);
            }
            FormAction::TimeZone if form.engine == Engine::Mysql => self.pick_connection_form_time_zone(window, cx),
            FormAction::Password => self.pick_connection_form_password(None, window, cx),
            FormAction::ToggleRemember => form.remember = !form.remember,
            FormAction::Certificate => self.pick_connection_form_certificate(window, cx),
            FormAction::ChooseSshBastion if form.engine.supports_full_workspace() && form.client_identity.is_none() => {
                self.pick_connection_form_ssh(window, cx)
            }
            FormAction::ChooseSshJumps if form.ssh_bastion.is_some() => self.pick_connection_form_ssh_jumps(window, cx),
            FormAction::ChooseSshSignIn if form.ssh_bastion.is_some() => self.pick_connection_form_ssh_sign_in(window, cx),
            FormAction::ClearSshBastion => {
                form.ssh_bastion = None;
                form.ssh_jumps.clear();
                form.clear_ssh_sign_in();
            }
            FormAction::ChooseClientIdentity if form.engine.supports_full_workspace() && form.ssh_bastion.is_none() => {
                self.pick_connection_form_client_identity(window, cx);
            }
            FormAction::ClearClientIdentity => {
                form.client_identity = None;
                form.remember = false;
            }
            FormAction::Test => self.verify_connection_form(false, window, cx),
            FormAction::Save => self.verify_connection_form(true, window, cx),
            FormAction::Connect => self.connect_from_connection_form(window, cx),
            FormAction::Close => {
                self.postgres.connection_form = None;
                self.postgres.notice = None;
                window.focus(&self.toolbar_focus[ToolbarAction::NewConnectionForm as usize]);
            }
            _ => return,
        }
        cx.notify();
    }

    fn pick_connection_form_time_zone(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &self.postgres.connection_form else { return };
        let Some(endpoint) = form.endpoint(cx) else {
            self.show_connection_form_error(Notice::InvalidAddress, window);
            return;
        };
        let return_focus = window.focused(cx);
        self.prompt_mysql_session_time_zone(
            endpoint,
            move |page, endpoint, window, cx| {
                page.dismiss_postgres_picker(window, cx);
                if let Some(form) = &mut page.postgres.connection_form {
                    form.mysql_session_time_zone = endpoint.mysql_session_time_zone().map(str::to_owned);
                }
                if let Some(focus) = &return_focus {
                    window.focus(focus);
                }
                cx.notify();
            },
            window,
            cx,
        );
    }

    pub(super) fn verify_connection_form(&mut self, saving: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &self.postgres.connection_form else { return };
        let Some(endpoint) = form.endpoint(cx) else {
            self.show_connection_form_error(Notice::InvalidAddress, window);
            return;
        };
        let Some(password) = form.password.clone() else {
            self.pick_connection_form_password(Some(if saving { FormAction::Save } else { FormAction::Test }), window, cx);
            return;
        };
        if let Some(&hop) = endpoint.missing_ssh_passwords().first() {
            self.pick_connection_form_ssh_password(hop, Some(if saving { FormAction::Save } else { FormAction::Test }), window, cx);
            return;
        }
        // A route whose servers ask questions is tested through a master the user signs in to first; the form keeps
        // it until it closes.
        if !endpoint.ssh_interactive_hops().is_empty() && endpoint.ssh_master().is_none() {
            self.begin_ssh_sign_in(endpoint, ssh_master::AfterSignIn::Retry(ssh_host_keys::Retry::VerifyForm { saving }), window, cx);
            return;
        }
        let ca = form.ca.clone();
        let remember = form.remember;
        let identity = endpoint.client_identity().cloned();
        let ssh_passwords = endpoint.ssh_passwords().cloned();
        if saving && identity.is_some() && !remember {
            return;
        }
        let profile = if saving {
            match Profile::new(
                form.name.read(cx).text(),
                endpoint.clone().without_client_identity().without_ssh_passwords().without_ssh_master(),
                ca.clone(),
                form.environment,
            ) {
                Ok(profile) => Some(profile),
                Err(_) => {
                    self.show_connection_form_error(Notice::InvalidProfile, window);
                    return;
                }
            }
        } else {
            None
        };
        let (work, cancellation) = self.postgres.start_work(WorkKind::TestingConnection);
        let window_handle = window.window_handle();
        cx.spawn(async move |this, cx| {
            let result = async {
                let secret = password.clone();
                let verification = cancellation.clone();
                cx.background_spawn(async move { driver::verify(endpoint, secret, ca.as_deref(), &verification) }).await.map_err(Notice::Failed)?;
                let Some(profile) = profile else { return Ok(Notice::ConnectionTestPassed) };
                let save_allowed = this
                    .update(cx, |page, cx| {
                        if !cx.global::<Settings>().database_enabled {
                            return false;
                        }
                        let Some(current) = page.postgres.work.as_mut().filter(|current| current.id == work && !current.cancellation.is_cancelled()) else {
                            return false;
                        };
                        current.kind = WorkKind::Saving;
                        cx.notify();
                        true
                    })
                    .unwrap_or(false);
                if !save_allowed {
                    return Err(Notice::Failed(driver::ProbeError::Cancelled));
                }
                let store = cx.background_spawn(async { Store::open_default().map_err(|_| Notice::ProfilesUnavailable) }).await?;
                if remember {
                    Ok(saved::persist_postgres_profile(store, profile, password, identity, ssh_passwords, cx).await.1)
                } else {
                    cx.background_spawn(async move { store.save(&profile).map_err(|_| Notice::ProfileSaveFailed) }).await?;
                    Ok(Notice::ProfileSaved)
                }
            }
            .await;
            let _ = window_handle.update(cx, |_, window, cx| {
                this.update(cx, |page, cx| {
                    if !page.postgres.finish_work(work) {
                        return;
                    }
                    match result {
                        Ok(Notice::ProfileSaved) => {
                            page.postgres.approved_host_key = None;
                            page.postgres.connection_form = None;
                            page.postgres.notice = Some(Notice::ProfileSaved);
                            page.refresh_saved_connection_list(cx);
                            window.focus(&page.toolbar_focus[ToolbarAction::NewConnectionForm as usize]);
                        }
                        Ok(notice) => {
                            page.postgres.approved_host_key = None;
                            page.postgres.notice = Some(notice);
                        }
                        Err(notice) if page.postgres.offers_host_key(&notice) => {
                            page.prompt_host_key(notice, ssh_host_keys::Retry::VerifyForm { saving }, window, cx);
                        }
                        Err(notice) => page.show_connection_form_error(notice, window),
                    }
                    cx.notify();
                })
            });
        })
        .detach();
        cx.notify();
    }

    fn pick_connection_form_password(&mut self, action: Option<FormAction>, window: &mut Window, cx: &mut Context<Self>) {
        let verb = if matches!(action, Some(FormAction::Connect)) { t("Connect without saving") } else { t("Use password") };
        let picker = cx.new(|cx| Picker::new(vec![Source::Secret { verb }], t("Database password"), "", None, cx));
        let focus = window.focused(cx);
        self.set_postgres_picker_with_focus(
            picker,
            focus.clone(),
            move |page, picker, _, window, cx| {
                let value = picker.read(cx).query().to_owned();
                picker.update(cx, |picker, cx| picker.set_query(String::new(), cx));
                page.dismiss_postgres_picker(window, cx);
                if let Some(focus) = &focus {
                    window.focus(focus);
                }
                if let Some(form) = &mut page.postgres.connection_form {
                    form.password = Some(value);
                    page.postgres.notice = None;
                }
                if let Some(action) = action {
                    page.connection_form_action(action, window, cx);
                }
                cx.notify();
            },
            window,
            cx,
        );
    }

    fn pick_connection_form_ssh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = self.postgres.connection_form.as_ref() else { return };
        let Some(endpoint) = form.endpoint(cx) else {
            self.show_connection_form_error(Notice::InvalidAddress, window);
            return;
        };
        let owner = form.name.entity_id();
        let engine = form.engine;
        let focus = window.focused(cx);
        self.choose_postgres_ssh(endpoint, window, cx, move |page, endpoint, window, cx| {
            if let Some(form) = &mut page.postgres.connection_form
                && form.name.entity_id() == owner
                && form.engine == engine
                && form.client_identity.is_none()
            {
                form.set_ssh_route(&endpoint);
                page.dismiss_postgres_picker(window, cx);
                if let Some(focus) = &focus {
                    window.focus(focus);
                }
            }
        });
    }

    fn pick_connection_form_ssh_jumps(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = self.postgres.connection_form.as_ref() else { return };
        let Some(endpoint) = form.endpoint(cx) else {
            self.show_connection_form_error(Notice::InvalidAddress, window);
            return;
        };
        let owner = form.name.entity_id();
        let engine = form.engine;
        let focus = window.focused(cx);
        self.edit_postgres_ssh_jumps(endpoint, window, cx, move |page, endpoint, window, cx| {
            if let Some(form) = &mut page.postgres.connection_form
                && form.name.entity_id() == owner
                && form.engine == engine
                && form.ssh_bastion.as_deref() == endpoint.ssh_bastion()
            {
                form.set_ssh_route(&endpoint);
                page.dismiss_postgres_picker(window, cx);
                if let Some(focus) = &focus {
                    window.focus(focus);
                }
            }
        });
    }

    fn pick_connection_form_certificate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (work, _) = self.postgres.start_work(WorkKind::Certificate);
        let mut result = cx.prompt_for_paths(connection_pem_path_prompt(t("Choose a PEM CA certificate…")));
        cx.spawn_in(window, async move |this, cx| {
            let certificate = if let Ok(Ok(Some(paths))) = (&mut result).await
                && let Some(path) = paths.into_iter().next()
            {
                Some(cx.background_spawn(async move { read_ca(&path) }).await)
            } else {
                None
            };
            this.update_in(cx, |page, _, cx| {
                if !page.postgres.finish_work(work) {
                    return;
                }
                if let Some(form) = &mut page.postgres.connection_form {
                    match certificate {
                        Some(Ok(ca)) => {
                            form.ca = Some(ca);
                            page.postgres.notice = None;
                        }
                        Some(Err(_)) => page.postgres.notice = Some(Notice::InvalidCertificate),
                        None => {}
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn pick_connection_form_client_identity(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (work, _) = self.postgres.start_work(WorkKind::ClientIdentityFiles);
        let certificate = cx.prompt_for_paths(connection_pem_path_prompt(t("Choose a PEM client certificate…")));
        cx.spawn_in(window, async move |this, cx| {
            let load = async {
                let certificate = match certificate.await {
                    Ok(Ok(Some(paths))) => paths.into_iter().next(),
                    Ok(Err(_)) => return Some(Err(Notice::InvalidClientIdentity)),
                    _ => None,
                }?;
                let certificate = match cx.background_spawn(async move { read_ca(&certificate) }).await {
                    Ok(certificate) => certificate,
                    Err(_) => return Some(Err(Notice::InvalidClientIdentity)),
                };
                let key_prompt = this
                    .update_in(cx, |page, _, cx| {
                        (page.postgres.work.as_ref().is_some_and(|current| current.id == work) && cx.global::<Settings>().database_enabled)
                            .then(|| cx.prompt_for_paths(connection_pem_path_prompt(t("Choose a PEM client private key…"))))
                    })
                    .ok()
                    .flatten()?;
                let key = match key_prompt.await {
                    Ok(Ok(Some(paths))) => paths.into_iter().next(),
                    Ok(Err(_)) => return Some(Err(Notice::InvalidClientIdentity)),
                    _ => None,
                }?;
                Some(
                    cx.background_spawn(async move { read_pem_file(&key, client_identity::MAX_PRIVATE_KEY_BYTES as u64) })
                        .await
                        .ok()
                        .and_then(|key| client_identity::Identity::new(certificate, key))
                        .ok_or(Notice::InvalidClientIdentity),
                )
            };
            let identity = load.await;
            this.update_in(cx, |page, _, cx| {
                if !page.postgres.finish_work(work) {
                    return;
                }
                if cx.global::<Settings>().database_enabled
                    && let Some(form) = &mut page.postgres.connection_form
                {
                    match identity {
                        Some(Ok(identity)) => {
                            form.client_identity = Some(identity);
                            form.remember = false;
                        }
                        Some(Err(notice)) => page.postgres.notice = Some(notice),
                        None => {}
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Choose how each hop of the route signs in: pick a hop, then keys or the agent, or a password.
    fn pick_connection_form_ssh_sign_in(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = self.postgres.connection_form.as_ref() else { return };
        let Some(endpoint) = form.endpoint(cx) else {
            self.show_connection_form_error(Notice::InvalidAddress, window);
            return;
        };
        let hops: Vec<String> = endpoint.ssh_hops().into_iter().map(str::to_owned).collect();
        let items = hops
            .iter()
            .enumerate()
            .map(|(hop, alias)| pick_item(&workspace::display_text(alias), Some(ssh_password::method_label(&endpoint, hop as u8).to_owned())))
            .collect();
        let owner = form.name.entity_id();
        let picker = cx.new(|cx| {
            Picker::new(vec![Source::List { prefix: "", items }], t("SSH sign-in"), "", None, cx)
                .with_message(t("Choose how each SSH host signs in. Keys and the SSH agent are always tried first."))
        });
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                if let Pick::Item { source: 0, index } = pick
                    && let Ok(hop) = u8::try_from(index)
                    && index < hops.len()
                    && page.postgres.connection_form.as_ref().is_some_and(|form| form.name.entity_id() == owner)
                {
                    page.pick_connection_form_ssh_method(hop, window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn pick_connection_form_ssh_method(&mut self, hop: u8, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = self.postgres.connection_form.as_ref() else { return };
        let Some(endpoint) = form.endpoint(cx) else { return };
        let Some(alias) = endpoint.ssh_hops().get(usize::from(hop)).map(|alias| workspace::display_text(alias)) else { return };
        // A server that asks a one-time code may ask for the password first; the driver answers that from the hop's
        // password and the code from the user, so the code choice comes with and without a password.
        let items = vec![
            pick_item(t("Key or agent"), None),
            pick_item(t("Password…"), None),
            pick_item(t("One-time code"), Some(t("The server's question is shown at connect time.").to_owned())),
            pick_item(t("Password and one-time code…"), None),
        ];
        let current = match (endpoint.ssh_password_hops().contains(&hop), endpoint.ssh_interactive_hops().contains(&hop)) {
            (false, false) => 0,
            (true, false) => 1,
            (false, true) => 2,
            (true, true) => 3,
        };
        let picker = cx.new(|cx| {
            Picker::new(vec![Source::List { prefix: "", items }], &tf("Sign-in for {}", &[&alias]), "", Some(Pick::Item { source: 0, index: current }), cx)
        });
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| match pick {
                Pick::Item { source: 0, index: index @ 0..=3 } => {
                    let (password, interactive) = (index % 2 == 1, index >= 2);
                    if let Some(form) = page.postgres.connection_form.as_mut() {
                        if !password {
                            form.ssh_password_hops.retain(|&entry| entry != hop);
                            form.ssh_passwords = form.ssh_passwords.take().and_then(|passwords| passwords.without(hop));
                        }
                        let marked = form.ssh_interactive_hops.contains(&hop);
                        if interactive && !marked {
                            form.ssh_interactive_hops.push(hop);
                            form.ssh_interactive_hops.sort_unstable();
                        } else if !interactive {
                            form.ssh_interactive_hops.retain(|&entry| entry != hop);
                        }
                        // The master was signed in with the hops marked before.
                        if interactive != marked {
                            form.ssh_master = None;
                        }
                    }
                    if password {
                        page.pick_connection_form_ssh_password(hop, None, window, cx);
                    } else {
                        page.dismiss_postgres_picker(window, cx);
                    }
                }
                _ => {}
            },
            window,
            cx,
        );
    }

    /// Ask for hop `hop`'s password; the hop signs in with a password from then on. `action` goes on afterwards.
    fn pick_connection_form_ssh_password(&mut self, hop: u8, action: Option<FormAction>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = self.postgres.connection_form.as_ref() else { return };
        let Some(endpoint) = form.endpoint(cx) else { return };
        let Some(alias) = endpoint.ssh_hops().get(usize::from(hop)).map(|alias| workspace::display_text(alias)) else { return };
        let owner = form.name.entity_id();
        let verb = if matches!(action, Some(FormAction::Connect)) { t("Connect without saving") } else { t("Use password") };
        let picker = cx.new(|cx| {
            Picker::new(vec![Source::Secret { verb }], &tf("SSH password for {}", &[&alias]), "", None, cx)
                .with_message(t("Saved in the system credential store only when the connection is saved with its password."))
        });
        self.set_postgres_picker(
            picker,
            move |page, picker, _, window, cx| {
                let value = picker.read(cx).query().to_owned();
                picker.update(cx, |picker, cx| picker.set_query(String::new(), cx));
                if !ssh_password::valid_ssh_password(&value) {
                    page.postgres.notice = Some(Notice::InvalidSshPassword);
                    cx.notify();
                    return;
                }
                page.dismiss_postgres_picker(window, cx);
                let Some(form) = page.postgres.connection_form.as_mut().filter(|form| form.name.entity_id() == owner) else { return };
                if !form.ssh_password_hops.contains(&hop) {
                    form.ssh_password_hops.push(hop);
                    form.ssh_password_hops.sort_unstable();
                }
                form.ssh_passwords = match form.ssh_passwords.take() {
                    Some(passwords) => passwords.with(hop, value),
                    None => ssh_password::SshPasswords::new(vec![(hop, value)]),
                };
                page.postgres.notice = None;
                if let Some(action) = action {
                    page.connection_form_action(action, window, cx);
                }
                cx.notify();
            },
            window,
            cx,
        );
    }

    fn connect_from_connection_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(form) = &self.postgres.connection_form else { return };
        let Some(endpoint) = form.endpoint(cx) else {
            self.show_connection_form_error(Notice::InvalidAddress, window);
            return;
        };
        let Some(password) = form.password.clone() else {
            self.pick_connection_form_password(Some(FormAction::Connect), window, cx);
            return;
        };
        if let Some(&hop) = endpoint.missing_ssh_passwords().first() {
            self.pick_connection_form_ssh_password(hop, Some(FormAction::Connect), window, cx);
            return;
        }
        let target = ConnectionTarget { endpoint, ca: form.ca.clone(), profile: None, lease: None };
        self.connect_postgres_for_job(target, password, PasswordOrigin::ConnectionForm, None, window, cx);
    }

    pub(super) fn show_connection_form_error(&mut self, notice: Notice, window: &mut Window) {
        if let Some(form) = &mut self.postgres.connection_form {
            if matches!(notice, Notice::Failed(driver::ProbeError::ReadIssue(driver::ReadIssue::AuthenticationFailed))) {
                form.password = None;
            }
            // A refused SSH password is asked for again when the form is next used.
            if let Notice::Failed(driver::ProbeError::Ssh(driver::SshIssue::AuthRejected { hop })) = notice {
                form.ssh_passwords = form.ssh_passwords.take().and_then(|passwords| passwords.without(hop));
            }
            if let Some(focus) = form.reveal_error_section(&notice) {
                window.focus(&focus);
            }
        }
        self.postgres.notice = Some(notice);
    }
}

fn connection_pem_path_prompt(prompt: &'static str) -> gpui::PathPromptOptions {
    gpui::PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some(prompt.into()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The form's Test with an unknown SSH host key, run by `ssh_host_keys::tests` against its scripted driver: the
    /// prompt opens, Trust writes the key, and the one more check passes with the form still open.
    #[cfg(unix)]
    #[gpui::test]
    #[ignore = "run through the isolated host key prompt fixture"]
    fn the_form_test_trusts_an_unknown_host_key_once(cx: &mut gpui::TestAppContext) {
        use crate::workbench::{OpenDatabaseManager, Page};
        let fixture = PathBuf::from(std::env::var_os(ssh_host_keys::PROMPT_FIXTURE).expect("isolated host key prompt fixture"));
        assert_eq!(std::env::var_os("DATAFLECT_STATE_DIR").map(PathBuf::from), Some(fixture.join("state")));
        let _english = crate::i18n::LangGuard::set("en");
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        cx.run_until_parked();
        let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
            Some(Page::Database(page)) => page,
            _ => panic!("Database Manager did not open"),
        });
        page.update_in(cx, |page, window, cx| page.open_new_database_connection_form(window, cx));
        page.update_in(cx, |page, _, cx| {
            let form = page.postgres.connection_form.as_mut().expect("connection form");
            for (field, value) in [(&form.host, "127.0.0.1"), (&form.port, "15432"), (&form.database, "app"), (&form.user, "reader")] {
                field.update(cx, |field, cx| field.set_text(value, cx));
            }
            form.ssh_bastion = Some("edge".into());
            form.ca = Some("-----BEGIN CERTIFICATE-----\nQUJD\n-----END CERTIFICATE-----\n".into());
            form.password = Some("fixture-password".into());
        });
        cx.run_until_parked();
        page.update_in(cx, |page, window, cx| page.verify_connection_form(false, window, cx));
        cx.run_until_parked();
        let placeholder = page.update_in(cx, |page, window, cx| page.postgres.active_picker().map(|picker| picker.read(cx).a11y_view(4, window).placeholder));
        assert_eq!(placeholder.as_deref(), Some("Unknown SSH host key"));
        let picker = page.read_with(cx, |page, _| page.postgres.active_picker().expect("the host key prompt").clone());
        picker.update(cx, |picker, cx| picker.set_query("Trust and connect".to_owned(), cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let trust = ssh_host_keys::trust_file().expect("the app's trust file");
        assert_eq!(trust, fixture.join("state").join("ssh_known_hosts"));
        assert_eq!(std::fs::read_to_string(&trust).unwrap(), std::fs::read_to_string(fixture.join("line")).unwrap() + "\n");
        page.read_with(cx, |page, _| {
            assert!(matches!(page.postgres.notice, Some(Notice::ConnectionTestPassed)), "the retried check passes");
            assert!(page.postgres.connection_form.is_some(), "a test leaves the form open");
            assert!(page.postgres.active_picker().is_none());
        });
    }

    /// The connection form edits the jump hosts before its bastion through the picker: add from an alias, move,
    /// remove, at most three, and Done carries them into the endpoint; going direct drops them.
    #[gpui::test]
    fn the_form_edits_jump_hosts_in_order(cx: &mut gpui::TestAppContext) {
        use crate::workbench::{OpenDatabaseManager, Page};
        let _english = crate::i18n::LangGuard::set("en");
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        cx.run_until_parked();
        let page = workbench.read_with(cx, |workbench, _| match workbench.tabs.page.clone() {
            Some(Page::Database(page)) => page,
            _ => panic!("Database Manager did not open"),
        });
        page.update_in(cx, |page, window, cx| page.open_new_database_connection_form(window, cx));
        page.update_in(cx, |page, _, cx| {
            let form = page.postgres.connection_form.as_mut().expect("connection form");
            for (field, value) in [(&form.host, "db.example"), (&form.database, "inventory"), (&form.user, "reader")] {
                field.update(cx, |field, cx| field.set_text(value, cx));
            }
            form.ssh_bastion = Some("edge".into());
        });
        cx.run_until_parked();
        let action = |cx: &mut gpui::VisualTestContext, action: FormAction| {
            page.update_in(cx, |page, window, cx| page.connection_form_action(action, window, cx));
            cx.run_until_parked();
        };
        let rows = |cx: &mut gpui::VisualTestContext| {
            page.update_in(cx, |page, window, cx| {
                let view = page.postgres.picker.as_ref().expect("jump host picker").picker.read(cx).a11y_view(12, window);
                (view.placeholder, view.rows.into_iter().map(|(label, _)| label).collect::<Vec<_>>())
            })
        };
        let choose = |cx: &mut gpui::VisualTestContext, query: &str| {
            page.update_in(cx, |page, _, cx| {
                let picker = &page.postgres.picker.as_ref().expect("jump host picker").picker;
                picker.update(cx, |picker, cx| picker.set_query(query.into(), cx));
            });
            cx.run_until_parked();
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
        };
        let add = |cx: &mut gpui::VisualTestContext, alias: &str| {
            choose(cx, "Add a jump host");
            assert_eq!(rows(cx).0, "Choose a jump host");
            choose(cx, "Enter an SSH alias");
            assert_eq!(rows(cx).0, "Jump host alias");
            choose(cx, alias);
        };
        let jumps = |cx: &mut gpui::VisualTestContext| page.read_with(cx, |page, _| page.postgres.connection_form.as_ref().unwrap().ssh_jumps.clone());

        action(cx, FormAction::ChooseSshJumps);
        assert_eq!(rows(cx), ("SSH jump hosts".to_owned(), vec!["Add a jump host…".to_owned(), "Done".to_owned()]));
        add(cx, "outer");
        add(cx, "inner");
        assert_eq!(rows(cx).1, ["1. outer", "2. inner", "Add a jump host…", "Done"]);
        // An alias OpenSSH would read as an option is refused and the list stays as it was.
        choose(cx, "Add a jump host");
        choose(cx, "Enter an SSH alias");
        choose(cx, "-oProxyCommand=x");
        assert!(page.read_with(cx, |page, _| page.postgres.notice.is_some()));
        assert_eq!(rows(cx).0, "Jump host alias");
        choose(cx, "third");
        assert_eq!(rows(cx).1, ["1. outer", "2. inner", "3. third", "Done"], "no fourth jump host");
        choose(cx, "1. outer");
        assert_eq!(rows(cx), ("Jump host outer".to_owned(), vec!["Move later".to_owned(), "Remove jump host".to_owned(), "Back".to_owned()]));
        choose(cx, "Move later");
        assert_eq!(rows(cx).1, ["1. inner", "2. outer", "3. third", "Done"]);
        choose(cx, "3. third");
        choose(cx, "Remove jump host");
        assert_eq!(rows(cx).1, ["1. inner", "2. outer", "Add a jump host…", "Done"]);
        assert!(jumps(cx).is_empty(), "nothing changes before Done");
        choose(cx, "Done");
        assert!(page.read_with(cx, |page, _| page.postgres.picker.is_none()));
        assert_eq!(jumps(cx), ["inner", "outer"]);
        let endpoint = page.read_with(cx, |page, cx| page.postgres.connection_form.as_ref().unwrap().endpoint(cx)).expect("a valid endpoint");
        assert_eq!((endpoint.ssh_bastion(), endpoint.ssh_jumps()), (Some("edge"), ["inner".to_owned(), "outer".to_owned()].as_slice()));
        assert_eq!(ssh::route_label(&endpoint).as_deref(), Some("SSH via inner → outer → edge"));
        action(cx, FormAction::ClearSshBastion);
        assert!(jumps(cx).is_empty());
        let direct = page.read_with(cx, |page, cx| page.postgres.connection_form.as_ref().unwrap().endpoint(cx)).expect("a valid endpoint");
        assert!(direct.ssh_bastion().is_none() && direct.ssh_jumps().is_empty());
    }
}
