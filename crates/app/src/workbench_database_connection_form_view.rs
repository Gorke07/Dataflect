//! The connection editor shares the Database Manager's controls and theme.

use gpui::{AnyElement, App, ClickEvent, Focusable, KeyDownEvent, RenderOnce, SharedString, WeakEntity};

use super::*;

const FORM_ID: &str = "database-connection-form";
const ENGINE_ID: &str = "database-connection-form-engine";
const ENVIRONMENT_CHOICES: &str = "database-connection-environment-choices";
const ENVIRONMENT_IDS: [&str; Environment::CHOICES.len()] = [
    "database-connection-environment-unclassified",
    "database-connection-environment-development",
    "database-connection-environment-staging",
    "database-connection-environment-production",
];

const SECTION_LIST: &str = "database-connection-form-sections";
const SECTIONS: [(Section, &str); 2] = [(Section::General, "database-connection-section-general"), (Section::Security, "database-connection-section-security")];

pub(super) fn render(form: &ConnectionForm, page: &DatabasePage, p: &Palette, cx: &mut Context<DatabasePage>) -> AnyElement {
    let environment = form.environment;
    let actions = Actions { page: cx.entity().downgrade(), palette: *p, enabled: !page.postgres.running() };
    let title = t("New database connection");
    let close = actions.page.clone();
    let escape = if form.environment_open { FormAction::ToggleEnvironment } else { FormAction::Close };
    let dismissible = actions.enabled && !page.postgres.picker_is_open();
    let can_cancel = page.postgres.can_cancel();
    let cancel_actions = Actions { enabled: true, ..actions.clone() };
    let needs_identity_consent = form.client_identity.is_some() && !form.remember;
    let validation = form.validation(cx);
    let endpoint_issue = validation.endpoint_issue();
    let connection_actions = Actions { enabled: actions.enabled && endpoint_issue.is_none(), ..actions.clone() };
    let save_actions = Actions { enabled: connection_actions.enabled && validation.name.is_none() && !needs_identity_consent, ..actions.clone() };
    let fields = match form.section {
        Section::General => general(form, &validation, &actions, cx),
        Section::Security => security(form, &actions),
    };
    div()
        .id(FORM_ID)
        .debug_selector(|| FORM_ID.into())
        .track_focus(&form.focus)
        .relative()
        .size_full()
        .min_w_0()
        .min_h_0()
        .flex()
        .flex_col()
        .bg(c(p.bg))
        .child(control(Control::new(t("Database Manager"), FORM_ID, accesskit::Role::Group, title).focus(form.focus.clone())))
        .capture_key_down(move |event: &KeyDownEvent, window, cx| {
            if dismissible && event.keystroke.key == "escape" {
                cx.stop_propagation();
                let _ = close.update(cx, |page, cx| page.connection_form_action(escape, window, cx));
            }
        })
        .child(
            div().flex_none().pt(px(16.)).px(px(16.)).border_b_1().border_color(c(p.border)).child(
                div()
                    .w_full()
                    .max_w(px(600.))
                    .mx_auto()
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .child(
                        div()
                            .relative()
                            .flex()
                            .items_center()
                            .flex_wrap()
                            .gap(px(8.))
                            .child(ui::icon("server", 16., p.accent))
                            .child(control(
                                Control::text(t("Database Manager"), "database-connection-form-title", accesskit::Role::Heading, title).child_of(FORM_ID),
                            ))
                            .child(div().text_size(px(theme::text::LG.0)).font_weight(gpui::FontWeight::SEMIBOLD).child(title))
                            .when(environment == Environment::Production, |header| {
                                let label = environment.label();
                                header.child(
                                    div()
                                        .relative()
                                        .text_color(c(p.danger))
                                        .text_size(px(theme::text::SM.0))
                                        .child(control(
                                            Control::text(t("Database Manager"), "database-connection-form-production", accesskit::Role::Label, label)
                                                .child_of(FORM_ID),
                                        ))
                                        .child(label),
                                )
                            }),
                    )
                    .child(section_tabs(form, &actions)),
            ),
        )
        .child(
            div()
                .id(("database-connection-form-scroll", form.section as usize))
                .when(form.section == Section::General, |scroll| scroll.track_scroll(&form.general_scroll))
                .flex()
                .flex_col()
                .items_center()
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .px(px(16.))
                .py(px(14.))
                .child(fields.w_full().max_w(px(600.)).flex_none()),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .flex_none()
                .items_center()
                .justify_end()
                .gap(px(8.))
                .px(px(20.))
                .py(px(10.))
                .bg(c(p.surface))
                .border_t_1()
                .border_color(c(p.border))
                .when_some(endpoint_issue.map(FieldIssue::message).or_else(|| validation.name.map(FieldIssue::message)), |footer, message| {
                    footer.child(
                        div()
                            .relative()
                            .w_full()
                            .text_size(px(theme::text::SM.0))
                            .text_color(c(p.text_muted))
                            .child(control(Control::live_status(t("Database Manager"), "database-connection-form-validation", message).child_of(FORM_ID)))
                            .child(message),
                    )
                })
                .when(needs_identity_consent, |footer| {
                    let hint = t("To save this connection, select Save password and client identity in General.");
                    footer.child(
                        div()
                            .relative()
                            .w_full()
                            .text_size(px(theme::text::SM.0))
                            .text_color(c(p.text_muted))
                            .child(control(
                                Control::text(t("Database Manager"), "database-connection-form-client-identity-consent", accesskit::Role::Label, hint)
                                    .child_of(FORM_ID),
                            ))
                            .child(hint),
                    )
                })
                .child(div().flex_1())
                .child(connection_actions.button("database-connection-form-test", t("Test Connection"), FormAction::Test))
                .when_else(
                    can_cancel,
                    |footer| {
                        footer.child(cancel_actions.button(
                            "database-connection-form-cancel-work",
                            t("Cancel database operation"),
                            FormAction::CancelVerification,
                        ))
                    },
                    |footer| footer.child(actions.button("database-connection-form-close", t("Cancel"), FormAction::Close)),
                )
                .child(save_actions.button("database-connection-form-save", t("Save"), FormAction::Save))
                .child(connection_actions.button("database-connection-form-connect", t("Connect without saving"), FormAction::Connect).primary()),
        )
        .into_any_element()
}

fn section_tabs(form: &ConnectionForm, actions: &Actions) -> impl IntoElement {
    let page = actions.page.clone();
    let enabled = actions.enabled;
    let selected = form.section;
    let index = selected as usize;
    div()
        .id(SECTION_LIST)
        .relative()
        .flex()
        .flex_wrap()
        .gap(px(6.))
        .pb(px(7.))
        .child(control(Control::text(t("Database Manager"), SECTION_LIST, accesskit::Role::TabList, t("Connection sections")).child_of(FORM_ID)))
        .on_key_down(move |event: &KeyDownEvent, window, cx| {
            if !enabled || event.keystroke.modifiers.modified() {
                return;
            }
            let next = match event.keystroke.key.as_str() {
                "left" => (index + SECTIONS.len() - 1) % SECTIONS.len(),
                "right" => (index + 1) % SECTIONS.len(),
                "home" => 0,
                "end" => SECTIONS.len() - 1,
                _ => return,
            };
            cx.stop_propagation();
            let _ = page.update(cx, |page, cx| page.connection_form_action(FormAction::SelectSection(SECTIONS[next].0), window, cx));
        })
        .children(SECTIONS.map(|(section, id)| {
            let label = match section {
                Section::General => t("General"),
                Section::Security => t("Security"),
            };
            actions.button(id, label, FormAction::SelectSection(section)).tab(form.section_focus(section).clone(), section == selected)
        }))
}

fn general(form: &ConnectionForm, validation: &FieldValidation, actions: &Actions, cx: &App) -> gpui::Div {
    let p = &actions.palette;
    let field = |id, label, input, issue: Option<FieldIssue>| field(id, label, input, issue.and_then(FieldIssue::inline), actions, cx);
    let name = field("database-connection-form-name", t("Connection name"), &form.name, validation.name);
    let host = field("database-connection-form-host", t("Host"), &form.host, validation.host);
    let port = field("database-connection-form-port", t("Port"), &form.port, validation.port);
    // A MongoDB profile's database is where its user is defined, and the console's default database.
    let database_label = if form.engine == Engine::MongoDb { t("Authentication database") } else { t("Database") };
    let database = field("database-connection-form-database", database_label, &form.database, validation.database);
    let user = field("database-connection-form-user", t("Username"), &form.user, validation.user);
    let status = if form.password.is_some() { t("Password entered") } else { t("No password entered") };
    div()
        .flex()
        .flex_col()
        .gap(px(10.))
        .child(EngineSelector { selected: form.engine, actions: actions.clone() })
        .child(name)
        .child(div().flex().flex_wrap().gap(px(10.)).child(host.flex_1().min_w(px(180.))).child(port.flex_none().w(px(100.))))
        .child(div().flex().flex_wrap().gap(px(10.)).child(database.flex_1().min_w(px(180.))).child(user.flex_1().min_w(px(180.))))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .pt(px(10.))
                .border_t_1()
                .border_color(c(p.border))
                .child(setting_row(
                    t("Database password"),
                    Some(status),
                    Some(actions.button("database-connection-form-password", t("Enter password…"), FormAction::Password)),
                    p,
                ))
                .child(
                    actions
                        .button(
                            "database-connection-form-remember",
                            if form.client_identity.is_some() { t("Save password and client identity") } else { t("Save password") },
                            FormAction::ToggleRemember,
                        )
                        .checkbox(form.remember),
                ),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(actions.button("database-connection-form-advanced", t("Advanced"), FormAction::ToggleAdvanced).disclosure(form.advanced_open))
                .when(form.advanced_open, |section| section.child(div().px(px(10.)).child(advanced(form, actions)))),
        )
}

fn security(form: &ConnectionForm, actions: &Actions) -> gpui::Div {
    let p = &actions.palette;
    let transport = if form.ca.is_some() { t("Custom CA certificate") } else { t("Use system trust store") };
    div()
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(setting_row(
            t("Connection security"),
            Some(transport),
            Some(actions.button("database-connection-form-certificate", t("Choose a PEM CA certificate…"), FormAction::Certificate)),
            p,
        ))
        .children(connection_route(form, actions, p))
}

fn advanced(form: &ConnectionForm, actions: &Actions) -> gpui::Div {
    let p = &actions.palette;
    div().flex().flex_col().gap(px(12.)).child(environment_selector(form, actions)).when(form.engine == Engine::Mysql, |section| {
        let label = t("Session UTC offset");
        let zone = form.mysql_session_time_zone.as_deref().map_or_else(|| t("Server default").to_owned(), |zone| format!("UTC{zone}"));
        section.child(setting_row(
            label,
            None,
            Some(actions.button("database-connection-form-time-zone", zone, FormAction::TimeZone).description(Some(label))),
            p,
        ))
    })
}

fn environment_selector(form: &ConnectionForm, actions: &Actions) -> gpui::Div {
    let label = t("Connection environment");
    let p = &actions.palette;
    div().flex().items_start().gap(px(8.)).child(div().min_w_0().flex_1().py(px(5.)).child(label)).child(
        div()
            .w(px(168.))
            .max_w(gpui::relative(0.55))
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(
                actions
                    .button("database-connection-form-environment", form.environment.label(), FormAction::ToggleEnvironment)
                    .description(Some(label))
                    .disclosure_with_focus(form.environment_open, form.environment_focus.clone()),
            )
            .when(form.environment_open, |selector| {
                let focus = form.environment_options.clone();
                selector.child(
                    div()
                        .id(ENVIRONMENT_CHOICES)
                        .relative()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .p(px(3.))
                        .border_1()
                        .border_color(c(p.border))
                        .rounded(px(theme::radius::SM))
                        .child(control(Control::text(t("Database Manager"), ENVIRONMENT_CHOICES, accesskit::Role::RadioGroup, label).child_of(FORM_ID)))
                        .on_key_down(move |event, window, cx| {
                            if event.keystroke.modifiers.modified() {
                                return;
                            }
                            let current = focus.iter().position(|handle| handle.is_focused(window)).unwrap_or(0);
                            let next = match event.keystroke.key.as_str() {
                                "up" => (current + focus.len() - 1) % focus.len(),
                                "down" => (current + 1) % focus.len(),
                                "home" => 0,
                                "end" => focus.len() - 1,
                                _ => return,
                            };
                            cx.stop_propagation();
                            window.focus(&focus[next]);
                        })
                        .children(Environment::CHOICES.into_iter().zip(ENVIRONMENT_IDS).enumerate().map(|(index, (environment, id))| {
                            actions
                                .button(id, environment.label(), FormAction::SetEnvironment(environment))
                                .environment_option(form.environment_options[index].clone(), form.environment == environment)
                        })),
                )
            }),
    )
}

fn connection_route(form: &ConnectionForm, actions: &Actions, p: &Palette) -> Option<gpui::Div> {
    let alias = form.ssh_bastion.as_deref();
    let label = t("SSH bastion alias");
    if !form.engine.supports_full_workspace() {
        return None;
    }
    if form.client_identity.is_some() {
        return Some(
            div()
                .flex()
                .flex_col()
                .gap(px(10.))
                .child(setting_row(
                    t("TLS client certificate"),
                    Some(t("Client certificate profiles use read-only connections.")),
                    Some(actions.button("database-connection-form-client-identity", t("Replace TLS client certificate…"), FormAction::ChooseClientIdentity)),
                    p,
                ))
                .child(div().flex().justify_end().child(actions.button(
                    "database-connection-form-clear-client-identity",
                    t("Remove TLS client certificate"),
                    FormAction::ClearClientIdentity,
                ))),
        );
    }

    let ssh_value = alias.map_or_else(|| t("SSH bastion…").to_owned(), workspace::display_text);
    let jumps = alias.is_some().then(|| {
        let value = if form.ssh_jumps.is_empty() {
            t("None").to_owned()
        } else {
            form.ssh_jumps.iter().map(|jump| workspace::display_text(jump)).collect::<Vec<_>>().join(" → ")
        };
        setting_row(
            t("SSH jump hosts"),
            Some(t("Jump hosts connect in this order before the SSH bastion, up to three.")),
            Some(actions.button("database-connection-form-ssh-jumps", value, FormAction::ChooseSshJumps).description(Some(t("SSH jump hosts")))),
            p,
        )
    });
    let bastion = Some(
        div()
            .flex()
            .flex_wrap()
            .justify_end()
            .items_center()
            .gap(px(8.))
            .when(alias.is_some(), |row| row.child(div().flex_1().child(label)))
            .child(actions.button("database-connection-form-ssh", ssh_value, FormAction::ChooseSshBastion).description(alias.map(|_| label)))
            .when_else(
                alias.is_some(),
                |row| row.child(actions.button("database-connection-form-clear-ssh", t("Connect directly"), FormAction::ClearSshBastion)),
                |row| {
                    row.child(actions.button(
                        "database-connection-form-client-identity",
                        t("Choose a PEM client certificate…"),
                        FormAction::ChooseClientIdentity,
                    ))
                },
            ),
    );
    // How each hop signs in: keys or the agent unless the user chose a password for it.
    let sign_in = alias.is_some().then(|| {
        let value = if form.ssh_password_hops.is_empty() && form.ssh_interactive_hops.is_empty() {
            t("Key or agent").to_owned()
        } else {
            let hops: Vec<&str> = form.ssh_jumps.iter().map(String::as_str).chain(alias).collect();
            let named = |marked: &[u8]| -> String {
                marked.iter().filter_map(|&hop| hops.get(usize::from(hop))).map(|alias| workspace::display_text(alias)).collect::<Vec<_>>().join(", ")
            };
            let mut parts = Vec::new();
            if !form.ssh_password_hops.is_empty() {
                parts.push(tf("Password: {}", &[&named(&form.ssh_password_hops)]));
            }
            if !form.ssh_interactive_hops.is_empty() {
                parts.push(tf("One-time code: {}", &[&named(&form.ssh_interactive_hops)]));
            }
            parts.join(" · ")
        };
        setting_row(
            t("SSH sign-in"),
            Some(t("Keys and the SSH agent are tried first. Choose a password or a one-time code for hosts that need one.")),
            Some(actions.button("database-connection-form-ssh-sign-in", value, FormAction::ChooseSshSignIn).description(Some(t("SSH sign-in")))),
            p,
        )
    });
    match (bastion, jumps, sign_in) {
        (Some(bastion), Some(jumps), Some(sign_in)) => Some(div().flex().flex_col().gap(px(10.)).child(bastion).child(jumps).child(sign_in)),
        (Some(bastion), Some(jumps), None) => Some(div().flex().flex_col().gap(px(10.)).child(bastion).child(jumps)),
        (bastion, _, _) => bastion,
    }
}

fn field(id: &'static str, label: &'static str, field: &Entity<TextField>, error: Option<&'static str>, actions: &Actions, cx: &App) -> gpui::Div {
    let text = field.read(cx).text();
    let p = &actions.palette;

    let focus = field.focus_handle(cx);
    let mut semantic = Control::new(t("Database Manager"), id, accesskit::Role::TextInput, label).child_of(FORM_ID).value(text);
    if let Some(error) = error {
        semantic = semantic.description(error);
    }
    semantic.disabled = !actions.enabled;
    if actions.enabled {
        semantic = semantic.focus(focus.clone());
    }
    field_label(label, p)
        .child(
            div()
                .id(id)
                .debug_selector(move || id.into())
                .relative()
                .h(px(32.))
                .min_w_0()
                .flex()
                .items_center()
                .border_1()
                .border_color(c(if error.is_some() { p.danger } else { p.border }))
                .rounded(px(theme::radius::SM))
                .bg(c(p.surface))
                .overflow_hidden()
                .child(control(semantic))
                .when_else(
                    actions.enabled,
                    |input| input.on_mouse_down(gpui::MouseButton::Left, move |_, window, _| window.focus(&focus)).child(field.clone()),
                    |input| input.child(div().px(px(8.)).h_full().flex().items_center().truncate().child(text.to_owned())),
                ),
        )
        .when_some(error, |container, message| container.child(div().text_size(px(theme::text::XS.0)).text_color(c(p.danger)).child(message)))
}

fn field_label(label: &'static str, p: &Palette) -> gpui::Div {
    div().min_w_0().flex().flex_col().gap(px(4.)).child(div().text_color(c(p.text_muted)).child(label))
}

fn setting_row(label: &'static str, status: Option<&'static str>, button: Option<ActionButton>, p: &Palette) -> gpui::Div {
    div()
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(8.))
        .child(div().flex().flex_col().gap(px(3.)).child(label).children(status.map(|status| div().text_color(c(p.text_muted)).child(status))))
        .children(button.map(|button| match status {
            Some(status) => button.description(Some(status)),
            None => button,
        }))
}

const ENGINES: [(Engine, &str); 7] = [
    (Engine::Postgres, "database-connection-form-engine-postgres"),
    (Engine::Mysql, "database-connection-form-engine-mysql"),
    (Engine::SqlServer, "database-connection-form-engine-sqlserver"),
    (Engine::Cockroach, "database-connection-form-engine-cockroach"),
    (Engine::ClickHouse, "database-connection-form-engine-clickhouse"),
    (Engine::Redis, "database-connection-form-engine-redis"),
    (Engine::MongoDb, "database-connection-form-engine-mongodb"),
];

#[derive(IntoElement)]
struct EngineSelector {
    selected: Engine,
    actions: Actions,
}

impl RenderOnce for EngineSelector {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self { selected, actions } = self;
        let label = t("Database engine");
        let p = &actions.palette;
        let selected_index = ENGINES.iter().position(|(engine, _)| *engine == selected).unwrap_or(0);
        let focus = window.use_keyed_state(ENGINE_ID, cx, |_, cx| ENGINES.map(|_| cx.focus_handle())).read(cx).clone();
        let move_focus = focus.clone();
        let page = actions.page.clone();
        let enabled = actions.enabled;
        field_label(label, p).child(
            div()
                .id(ENGINE_ID)
                .relative()
                .flex()
                .flex_wrap()
                .gap(px(6.))
                .child(control(Control::text(t("Database Manager"), ENGINE_ID, accesskit::Role::RadioGroup, label).child_of(FORM_ID)))
                .on_key_down(move |event: &KeyDownEvent, window, cx| {
                    if !enabled || event.keystroke.modifiers.modified() {
                        return;
                    }
                    let direction = match event.keystroke.key.as_str() {
                        "left" | "up" => ENGINES.len() - 1,
                        "right" | "down" => 1,
                        _ => return,
                    };
                    cx.stop_propagation();
                    let next = (selected_index + direction) % ENGINES.len();
                    window.focus(&move_focus[next]);
                    let _ = page.update(cx, |page, cx| page.connection_form_action(FormAction::Engine(ENGINES[next].0), window, cx));
                })
                .children(
                    ENGINES
                        .into_iter()
                        .zip(focus)
                        .map(|((engine, id), focus)| actions.button(id, engine.label(), FormAction::Engine(engine)).radio(focus, engine == selected)),
                ),
        )
    }
}

#[derive(Clone)]
struct Actions {
    page: WeakEntity<DatabasePage>,
    palette: Palette,
    enabled: bool,
}

impl Actions {
    fn button(&self, id: &'static str, label: impl Into<SharedString>, action: FormAction) -> ActionButton {
        ActionButton { actions: self.clone(), id, label: label.into(), action, style: ButtonStyle::Default, description: None }
    }
}

enum ButtonStyle {
    Default,
    Primary,
    Checkbox(bool),
    Radio(gpui::FocusHandle, bool),
    Tab(gpui::FocusHandle, bool),
    Disclosure(bool, Option<gpui::FocusHandle>),
    EnvironmentOption(gpui::FocusHandle, bool),
}

#[derive(IntoElement)]
struct ActionButton {
    actions: Actions,
    id: &'static str,
    label: SharedString,
    action: FormAction,
    style: ButtonStyle,
    description: Option<&'static str>,
}

impl ActionButton {
    fn primary(mut self) -> Self {
        self.style = ButtonStyle::Primary;
        self
    }

    fn checkbox(mut self, checked: bool) -> Self {
        self.style = ButtonStyle::Checkbox(checked);
        self
    }

    fn radio(mut self, focus: gpui::FocusHandle, selected: bool) -> Self {
        self.style = ButtonStyle::Radio(focus, selected);
        self
    }

    fn tab(mut self, focus: gpui::FocusHandle, selected: bool) -> Self {
        self.style = ButtonStyle::Tab(focus, selected);
        self
    }

    fn disclosure(mut self, expanded: bool) -> Self {
        self.style = ButtonStyle::Disclosure(expanded, None);
        self
    }

    fn disclosure_with_focus(mut self, expanded: bool, focus: gpui::FocusHandle) -> Self {
        self.style = ButtonStyle::Disclosure(expanded, Some(focus));
        self
    }

    fn environment_option(mut self, focus: gpui::FocusHandle, selected: bool) -> Self {
        self.style = ButtonStyle::EnvironmentOption(focus, selected);
        self
    }

    fn description(mut self, status: Option<&'static str>) -> Self {
        self.description = status;
        self
    }
}

impl RenderOnce for ActionButton {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self { actions: Actions { page, palette: p, enabled }, id, label, action, style, description } = self;
        let focus = if let ButtonStyle::Radio(focus, _)
        | ButtonStyle::Tab(focus, _)
        | ButtonStyle::EnvironmentOption(focus, _)
        | ButtonStyle::Disclosure(_, Some(focus)) = &style
        {
            focus.clone()
        } else {
            window.use_keyed_state(id, cx, |_, cx| cx.focus_handle()).read(cx).clone()
        };
        let (role, parent, checked, tab_stop) = match style {
            ButtonStyle::Radio(_, selected) => (accesskit::Role::RadioButton, ENGINE_ID, Some(selected), selected),
            ButtonStyle::EnvironmentOption(_, selected) => (accesskit::Role::RadioButton, ENVIRONMENT_CHOICES, Some(selected), selected),
            ButtonStyle::Tab(_, selected) => (accesskit::Role::Tab, SECTION_LIST, None, selected),
            ButtonStyle::Checkbox(checked) => (accesskit::Role::CheckBox, FORM_ID, Some(checked), true),
            _ => (accesskit::Role::Button, FORM_ID, None, true),
        };
        let primary = enabled && matches!(style, ButtonStyle::Primary);
        let tab = role == accesskit::Role::Tab;
        let selected = checked == Some(true) || matches!(style, ButtonStyle::Tab(_, true));
        let mut semantic = Control::new(t("Database Manager"), id, role, label.clone()).child_of(parent).focus(focus.clone());
        if let Some(status) = description {
            semantic = semantic.description(status);
        }
        if tab {
            semantic = semantic.selected(selected);
        }
        if let Some(checked) = checked {
            semantic = semantic.toggled(checked);
        }
        let disclosure = match style {
            ButtonStyle::Disclosure(expanded, _) => {
                semantic = semantic.expanded(expanded);
                Some(expanded)
            }
            _ => None,
        };
        semantic.disabled = !enabled;
        let pressed = move |page: &mut DatabasePage, window: &mut Window, cx: &mut Context<DatabasePage>| page.connection_form_action(action, window, cx);
        if enabled {
            semantic = semantic.on_entity(page.clone(), pressed);
        }
        let activate = move |window: &mut Window, cx: &mut App| {
            let _ = page.update(cx, |page, cx| pressed(page, window, cx));
        };
        let click = activate.clone();
        let click_focus = focus.clone();
        div()
            .id(id)
            .debug_selector(move || id.into())
            .relative()
            .track_focus(&focus.tab_stop(enabled && tab_stop))
            .flex()
            .flex_none()
            .items_center()
            .gap(px(6.))
            .h(px(30.))
            .px(px(9.))
            .rounded(px(theme::radius::SM))
            .border_1()
            .border_color(c(if tab {
                p.bg
            } else if primary || selected {
                p.accent
            } else {
                p.border
            }))
            .text_color(c(if primary {
                p.on_accent
            } else if enabled {
                p.text
            } else {
                p.text_muted
            }))
            .bg(c(if tab {
                p.bg
            } else if primary {
                p.accent
            } else if selected {
                p.surface_active
            } else {
                p.surface
            }))
            .focus(|button| button.border_color(c(if primary { p.on_accent } else { p.accent })))
            .when(enabled, |button| {
                button
                    .cursor_pointer()
                    .hover(|button| if primary { button.opacity(0.9) } else { button.bg(c(p.surface_hover)) })
                    .on_click(move |event: &ClickEvent, window, cx| {
                        if !event.is_keyboard() {
                            window.focus(&click_focus);
                            click(window, cx);
                        }
                    })
                    .on_key_down(move |event: &KeyDownEvent, window, cx| {
                        if !event.is_held && !event.keystroke.modifiers.modified() && matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            cx.stop_propagation();
                            activate(window, cx);
                        }
                    })
            })
            .child(control(semantic))
            .when_some(disclosure, |button, expanded| {
                button.w_full().child(ui::icon(if expanded { "chevron-down" } else { "chevron-right" }, 13., p.text_muted))
            })
            .when(tab && selected, |tab| tab.child(div().absolute().left_1().right_1().bottom_0().h(px(2.)).bg(c(p.accent))))
            .when(role == accesskit::Role::CheckBox, |button| {
                button.child(
                    div()
                        .size(px(13.))
                        .flex()
                        .items_center()
                        .justify_center()
                        .border_1()
                        .border_color(c(p.border))
                        .when(selected, |check| check.child(ui::icon("check", 10., p.text))),
                )
            })
            .child(label)
    }
}
