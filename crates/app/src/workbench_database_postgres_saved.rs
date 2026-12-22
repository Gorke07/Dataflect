//! Saved profiles and their independently stored credentials.

use super::profiles::{CatalogTransaction, CleanupIntent, CredentialMode, Environment, Profile, Store};
use super::*;

#[cfg(test)]
#[path = "workbench_database_postgres_credential_recovery_tests.rs"]
mod credential_recovery_tests;
#[path = "workbench_database_postgres_saved_identity.rs"]
mod saved_identity;

#[derive(Clone, Copy)]
enum CleanupTrigger {
    Background,
    UserAction,
}

struct SavedConnectionRow {
    profile: Profile,
    focus: FocusHandle,
}

#[derive(Default)]
pub(super) struct SavedConnectionList {
    refresh: u64,
    retry_focus: Option<FocusHandle>,
    items: Option<(Store, Vec<SavedConnectionRow>)>,
}

impl DatabasePage {
    pub(in super::super) fn refresh_saved_connection_list(&mut self, cx: &mut Context<Self>) {
        self.postgres.saved_connections.refresh = self.postgres.saved_connections.refresh.wrapping_add(1);
        let revision = self.postgres.saved_connections.refresh;
        cx.spawn(async move |this, cx| {
            let result = load_saved_connections(cx).await;
            this.update(cx, |page, cx| {
                if page.postgres.saved_connections.refresh == revision {
                    let list = &mut page.postgres.saved_connections;
                    match result {
                        Ok((store, profiles)) => {
                            let rows = profiles.into_iter().map(|profile| SavedConnectionRow { profile, focus: cx.focus_handle() }).collect();
                            list.items = Some((store, rows));
                            list.retry_focus = None;
                        }
                        Err(_) => {
                            list.retry_focus.get_or_insert_with(|| cx.focus_handle());
                        }
                    }
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    pub(in super::super) fn saved_connection_landing(&self, compact: bool, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let hint = t("Open a database to browse its tables and views.");
        div()
            .id("database-connection-landing")
            .debug_selector(|| "database-connection-landing".into())
            .flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .when(compact, |body| body.flex_col())
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_none()
                    .min_h_0()
                    .border_color(c(p.border))
                    .bg(c(p.surface))
                    .when_else(compact, |panel| panel.w_full().border_b_1(), |panel| desktop_catalog_width(panel).border_r_1())
                    .child(self.database_connection_tree(p, cx))
                    .child(chrome::catalog_heading("database-landing-tables", t("Tables and views"), p)),
            )
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_w_0()
                    .p(px(12.))
                    .text_color(c(p.text_muted))
                    .child(control(Control::text(t("Database Manager"), "database-landing-hint", accesskit::Role::Status, hint)))
                    .child(hint),
            )
            .into_any_element()
    }

    pub(in super::super) fn database_connection_tree(&self, p: &Palette, cx: &mut Context<Self>) -> impl IntoElement {
        let active = self.postgres.session.as_ref().and_then(|session| session.profile.as_ref());
        let rows = self.postgres.saved_connections.items.as_ref().map_or(&[][..], |(_, rows)| rows.as_slice());
        let local = self.catalog.as_ref().filter(|_| !self.postgres.connected()).map(|catalog| ("database", file_label(&catalog.path)));
        let fallback = local.or_else(|| {
            self.postgres
                .connection_label()
                .filter(|_| active.is_none_or(|profile| !rows.iter().any(|row| row.profile.id() == profile.id())))
                // A DuckDB file is shown as a local database, as a SQLite file is.
                .map(|label| (if self.postgres.connection_path().is_some() { "database" } else { "server" }, label.to_owned()))
        });
        let enabled = self.can_open_sidebar_connection(cx);
        div()
            .id("database-connection-tree")
            .debug_selector(|| "database-connection-tree".into())
            .flex_none()
            .min_w_0()
            .border_b_1()
            .border_color(c(p.border))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .flex_wrap()
                    .pr(px(5.))
                    .child(chrome::catalog_heading("database-connection-tree-heading", t("Connections"), p))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .child(self.button(ToolbarAction::NewConnectionForm, p, cx))
                            .when(!self.postgres.running(), |actions| actions.child(self.button(ToolbarAction::ProbePostgres, p, cx))),
                    ),
            )
            .when_some(self.postgres.saved_connections.retry_focus.as_ref(), |tree, focus| {
                let message = if rows.is_empty() {
                    t("Could not load saved connections.")
                } else {
                    t("Could not reload saved connections. Showing the last loaded list.")
                };
                tree.child(
                    div()
                        .relative()
                        .px(px(8.))
                        .py(px(4.))
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(4.))
                        .child(control(Control::live_status(t("Database Manager"), "database-connection-list-error", message)))
                        .child(div().text_color(c(p.text)).child(message))
                        .child(inspector::inspector_button("database-connection-list-retry", t("Retry"), focus, false, p, cx, |page, _, cx| {
                            page.refresh_saved_connection_list(cx)
                        })),
                )
            })
            .child(
                div()
                    .id("database-connection-tree-rows")
                    .when_else(
                        self.catalog.is_some() || self.postgres.connected(),
                        |list| list.h(self.connection_height(rows.len() + usize::from(fallback.is_some()))),
                        |list| list.max_h(px(260.)),
                    )
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .pb(px(4.))
                    .when_some(fallback, |list, (icon, label)| {
                        let active_label = label.clone();
                        list.child(
                            div()
                                .id("database-active-connection")
                                .relative()
                                .h(px(25.))
                                .flex_none()
                                .px(px(9.))
                                .flex()
                                .items_center()
                                .gap(px(6.))
                                .bg(c(p.surface_active))
                                .child(control(Control::text(t("Database Manager"), "database-connection-tree-current", accesskit::Role::Label, label.clone())))
                                .child(ui::icon(icon, 14., p.accent))
                                .tooltip(move |_, cx| cx.new(|_| Tooltip(label.clone().into())).into())
                                .child(div().min_w_0().truncate().child(active_label)),
                        )
                    })
                    .children(rows.iter().enumerate().map(|(index, row)| self.saved_connection_row(row, index, enabled, active, p, cx).into_any_element())),
            )
    }

    fn can_open_sidebar_connection(&self, cx: &App) -> bool {
        !self.busy
            && !self.choosing_file
            && self.inline_picker.is_none()
            && self.export_parameters.is_none()
            && !self.postgres.running()
            && !self.postgres.picker_is_open()
            && !self.postgres.navigation_blocked()
            && !self.sqlite_edit_navigation_blocked()
            && !self.sqlite_import_blocks_navigation()
            && cx.global::<Settings>().database_enabled
    }

    fn saved_connection_row(
        &self,
        row: &SavedConnectionRow,
        index: usize,
        enabled: bool,
        active: Option<&Profile>,
        p: &Palette,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = active.is_some_and(|profile| profile.id() == row.profile.id());
        let enabled = enabled && !selected;
        let profile_id = row.profile.id().to_owned();
        let activate = move |page: &mut DatabasePage, window: &mut Window, cx: &mut Context<DatabasePage>| {
            page.open_saved_connection_from_landing(&profile_id, window, cx);
        };
        let route = ssh::route_label(&row.profile.endpoint);
        let description = [
            Some(row.profile.endpoint.engine.label()),
            Some(effective_environment(&self.postgres.policy, &row.profile.endpoint, row.profile.environment).label()),
            route.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
        let tooltip = format!("{} · {description}", row.profile.name);
        let key = format!("database-saved-connection-{index}");
        let mut semantic = Control::new(t("Database Manager"), key.clone(), accesskit::Role::Button, row.profile.name.clone())
            .description(description.clone())
            .selected(selected)
            .focus(row.focus.clone());
        semantic.disabled = !enabled;
        if enabled {
            semantic = semantic.on_entity(cx.entity().downgrade(), activate.clone());
        }
        div()
            .id(("database-saved-connection", index))
            .debug_selector(move || key.clone())
            .relative()
            .flex()
            .items_center()
            .gap(px(6.))
            .h(px(25.))
            .flex_none()
            .max_w(px(420.))
            .min_w_0()
            .px(px(8.))
            .when(selected, |row| row.bg(c(p.surface_active)))
            .track_focus(&row.focus.clone().tab_stop(enabled))
            .focus(|element| element.bg(c(p.surface_active)))
            .child(control(semantic))
            .child(ui::icon("server", 14., if selected { p.accent } else { p.text_muted }))
            .child(div().min_w_0().truncate().child(row.profile.name.clone()))
            .tooltip(move |_, cx| cx.new(|_| Tooltip(tooltip.clone().into())).into())
            .when(enabled, |element| {
                let click = activate.clone();
                element
                    .cursor_pointer()
                    .hover(|element| element.bg(c(p.surface_hover)))
                    .on_click(cx.listener(move |page, event: &gpui::ClickEvent, window, cx| {
                        if !event.is_keyboard() {
                            click(page, window, cx);
                        }
                    }))
                    .on_key_down(cx.listener(move |page, event: &gpui::KeyDownEvent, window, cx| {
                        if !event.is_held && !event.keystroke.modifiers.modified() && matches!(event.keystroke.key.as_str(), "enter" | "space") {
                            cx.stop_propagation();
                            activate(page, window, cx);
                        }
                    }))
            })
    }

    fn open_saved_connection_from_landing(&mut self, profile_id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_open_sidebar_connection(cx)
            || self.postgres.session.as_ref().and_then(|session| session.profile.as_ref()).is_some_and(|profile| profile.id() == profile_id)
        {
            return;
        }
        let Some((store, rows)) = &self.postgres.saved_connections.items else { return };
        let Some(row) = rows.iter().find(|row| row.profile.id() == profile_id) else { return };
        if !driver::available() {
            self.postgres.notice = Some(Notice::Failed(driver::ProbeError::Unavailable));
            cx.notify();
            return;
        }
        self.read_postgres_credential(store.clone(), row.profile.clone(), window, cx);
    }

    pub(super) fn pick_postgres_profile(&mut self, store: Store, profiles: Vec<Profile>, window: &mut Window, cx: &mut Context<Self>) {
        let mut items: Vec<_> = profiles.iter().map(|profile| profile_item(profile, &self.postgres.policy)).collect();
        let new_postgres = items.len();
        let new_mysql = new_postgres + 1;
        let new_sqlserver = new_postgres + 2;
        let new_cockroach = new_postgres + 3;
        let new_clickhouse = new_postgres + 4;
        let new_duckdb = new_postgres + 5;
        let new_redis = new_postgres + 6;
        let new_mongodb = new_postgres + 7;
        items.extend([
            pick_item(t("New PostgreSQL connection…"), None),
            pick_item(t("New MySQL / MariaDB connection…"), None),
            pick_item(t("New SQL Server connection…"), Some(t("Read-only").into())),
            pick_item(t("New CockroachDB connection…"), Some(t("Read-only").into())),
            pick_item(t("New ClickHouse connection…"), Some(t("Read-only").into())),
            pick_item(t("Open DuckDB file…"), Some(t("Read-only").into())),
            pick_item(t("New Redis connection…"), Some(t("Read-only").into())),
            pick_item(t("New MongoDB connection…"), Some(t("Read-only").into())),
        ]);
        let saved_actions = (!profiles.is_empty()).then_some((items.len(), items.len() + 1));
        if !profiles.is_empty() {
            items.push(pick_item(t("Remove a saved connection…"), None));
            items.push(pick_item(t("Export connection template…"), None));
        }
        let import = items.len();
        items.push(pick_item(t("Import connection template…"), None));
        let audit = items.len();
        items.push(pick_item(t("Write audit history…"), None));
        let database_jobs = items.len();
        items.push(pick_item(t("Database jobs…"), None));
        let activity = self.can_open_session_activity(cx).then_some(items.len());
        if activity.is_some() {
            items.push(pick_item(t("Session activity…"), None));
        }
        let jobs = items.len();
        items.push(pick_item(t("Recovery jobs…"), None));
        let transfers = items.len();
        items.push(pick_item(t("Transfer jobs…"), None));
        let update_password = self.can_update_saved_postgres_password(cx).then_some(items.len());
        if update_password.is_some() {
            items.push(pick_item(t("Update saved password…"), None));
        }
        let edit_saved = self.can_edit_disconnected_saved_connection(cx);
        let update_tls = (edit_saved && profiles.iter().any(Profile::supports_saved_tls_update)).then_some(items.len());
        if update_tls.is_some() {
            items.push(pick_item(t("Update saved TLS trust…"), None));
        }
        let update_zone = (edit_saved && profiles.iter().any(|profile| profile.endpoint.engine == Engine::Mysql)).then_some(items.len());
        if update_zone.is_some() {
            items.push(pick_item(t("Change saved session time zone…"), None));
        }
        let recovery = (!self.postgres.connected()).then_some(items.len());
        if recovery.is_some() {
            items.push(pick_item(t("SQLite backup and restore…"), None));
        }
        let server_backup = self.can_back_up_server().then_some(items.len());
        let engine = self.postgres.session.as_ref().map_or(Engine::default(), |session| session.endpoint.engine);
        if server_backup.is_some() {
            let label = tf("Back up {} database…", &[&engine.label()]);
            items.push(pick_item(&label, self.postgres.session.as_ref().map(|session| display_text(session.endpoint.display_name()))));
        }
        let server_restore = self.can_restore_server().then_some(items.len());
        if server_restore.is_some() {
            let label = tf("Restore {} backup…", &[&engine.label()]);
            items.push(pick_item(&label, Some(t("Create a new database").into())));
        }
        let groups = [
            new_postgres,
            saved_actions.map_or(import, |(remove, _)| remove),
            audit,
            update_password.or(update_tls).or(update_zone).or(recovery).or(server_backup).or(server_restore).unwrap_or(items.len()),
        ];
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Database connections"), "", None, cx).with_action_menu(groups));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| match pick {
                Pick::Item { index, .. } if index == new_postgres => page.open_database_connection_form(Engine::Postgres, window, cx),
                Pick::Item { index, .. } if index == new_mysql => page.open_database_connection_form(Engine::Mysql, window, cx),
                Pick::Item { index, .. } if index == new_sqlserver => page.open_database_connection_form(Engine::SqlServer, window, cx),
                Pick::Item { index, .. } if index == new_cockroach => page.open_database_connection_form(Engine::Cockroach, window, cx),
                Pick::Item { index, .. } if index == new_clickhouse => page.open_database_connection_form(Engine::ClickHouse, window, cx),
                Pick::Item { index, .. } if index == new_duckdb => page.open_duckdb_file(window, cx),
                Pick::Item { index, .. } if index == new_redis => page.open_database_connection_form(Engine::Redis, window, cx),
                Pick::Item { index, .. } if index == new_mongodb => page.open_database_connection_form(Engine::MongoDb, window, cx),
                Pick::Item { index, .. } if index == import => page.import_postgres_template(store.clone(), window, cx),
                Pick::Item { index, .. } if index == audit => page.open_database_audit(window, cx),
                Pick::Item { index, .. } if Some(index) == activity => page.open_session_activity(window, cx),
                Pick::Item { index, .. } if index == database_jobs => page.open_database_jobs(window, cx),
                Pick::Item { index, .. } if index == jobs => page.open_recovery_jobs(window, cx),
                Pick::Item { index, .. } if index == transfers => page.open_transfer_jobs(window, cx),
                Pick::Item { index, .. } if Some(index) == update_password => page.prompt_update_saved_postgres_password(window, cx),
                Pick::Item { index, .. } if Some(index) == update_tls => page.pick_saved_tls_profile(store.clone(), &profiles, window, cx),
                Pick::Item { index, .. } if Some(index) == update_zone => page.pick_saved_mysql_session_time_zone(store.clone(), &profiles, window, cx),
                Pick::Item { index, .. } if Some(index) == recovery => page.open_sqlite_recovery(window, cx),
                Pick::Item { index, .. } if Some(index) == server_backup => page.choose_server_backup(window, cx),
                Pick::Item { index, .. } if Some(index) == server_restore => page.choose_server_restore_archive(window, cx),
                Pick::Item { index, .. } if saved_actions.is_some_and(|(remove, _)| index == remove) => {
                    page.pick_postgres_removal(store.clone(), profiles.clone(), window, cx);
                }
                Pick::Item { index, .. } if saved_actions.is_some_and(|(_, export)| index == export) => {
                    page.pick_postgres_template_export(store.clone(), profiles.clone(), window, cx);
                }
                Pick::Item { index, .. } => {
                    if let Some(profile) = profiles.get(index) {
                        page.read_postgres_credential(store.clone(), profile.clone(), window, cx);
                    }
                }
                _ => {}
            },
            window,
            cx,
        );
    }

    fn read_postgres_credential(&mut self, store: Store, profile: Profile, window: &mut Window, cx: &mut Context<Self>) {
        self.read_postgres_credential_for_job(store, profile, None, window, cx);
    }

    pub(super) fn read_postgres_credential_for_job(
        &mut self,
        store: Store,
        profile: Profile,
        job: Option<schema_compare::data::OpenTransferJob>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dismiss_postgres_picker(window, cx);
        if !driver::available() {
            self.postgres.notice = Some(Notice::Failed(driver::ProbeError::Unavailable));
            cx.notify();
            return;
        }
        let requires_identity = profile.endpoint.client_identity_required();
        if requires_identity && job.is_some() {
            self.postgres.notice = Some(schema_compare::data::transfer_job_changed_notice());
            cx.notify();
            return;
        }
        let (id, _) = self.postgres.start_work(WorkKind::Credentials);
        let selected = profile.clone();
        let check = cx.background_spawn(async move {
            let result = if job.as_ref().is_some_and(|job| !job.current()) {
                Err(schema_compare::data::transfer_job_changed_notice())
            } else {
                store
                    .lease_current_connection(&selected)
                    .map(|lease| (lease, store.credential_key(&selected)))
                    .map_err(|error| saved_connection_lease_notice(error, job.is_some()))
            };
            (result, job)
        });
        cx.spawn_in(window, async move |this, cx| {
            let (result, job) = check.await;
            let (lease, key) = match result {
                Ok(selected) => selected,
                Err(notice) => {
                    this.update_in(cx, |page, _, cx| {
                        if page.postgres.finish_work(id) {
                            page.postgres.notice = Some(notice);
                            cx.notify();
                        }
                    })
                    .ok();
                    return;
                }
            };
            let credentials = if requires_identity {
                let pending = this.update_in(cx, |page, _, _| page.postgres.work.as_ref().is_some_and(|work| work.id == id)).unwrap_or(false);
                if !pending {
                    return;
                }
                saved_identity::read(&key, &profile, cx)
                    .await
                    .and_then(|(password, identity)| profile.endpoint.clone().with_client_identity(identity).map(|endpoint| (endpoint, password)))
            } else {
                let read = this
                    .update_in(cx, |page, _, cx| match page.postgres.work.as_ref() {
                        Some(work) if work.id == id => Some(password::read_saved_password(cx, &key)),
                        _ => None,
                    })
                    .ok()
                    .flatten();
                match read {
                    Some(read) => read
                        .await
                        .ok()
                        .flatten()
                        .and_then(|(account, bytes)| (account == profile.endpoint.user).then_some(bytes))
                        .and_then(|bytes| String::from_utf8(bytes).ok())
                        .map(|password| (profile.endpoint.clone(), password)),
                    None => None,
                }
            };
            // The password hops' saved passwords; any that is missing is asked for before connecting.
            let ssh_saved = if profile.endpoint.ssh_password_hops().is_empty() { Vec::new() } else { read_ssh_passwords(&key, &profile.endpoint, cx).await };
            this.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(id) {
                    return;
                }
                if let Some((endpoint, password)) = credentials {
                    let endpoint = match ssh_password::SshPasswords::new(ssh_saved) {
                        Some(saved) => endpoint.clone().with_ssh_passwords(saved).unwrap_or(endpoint),
                        None => endpoint,
                    };
                    let target = ConnectionTarget { endpoint, ca: profile.ca.clone(), profile: Some(profile), lease: Some(lease) };
                    page.connect_postgres_for_job(target, password, PasswordOrigin::Supplied, job, window, cx);
                } else if requires_identity {
                    page.postgres.notice = Some(Notice::KeychainUnavailable);
                    cx.notify();
                } else {
                    page.prompt_postgres_password_for_job(profile.endpoint.clone(), profile.ca.clone(), Some(profile), job, window, cx);
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub(in super::super) fn prompt_save_postgres(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.postgres.can_save() {
            return;
        }
        let Some(session) = &self.postgres.session else { return };
        let identity = session.connection_id();
        let suggestion = session.endpoint.database.clone();
        let message = if session.endpoint.client_identity_required() {
            t("Dataflect saves the password and TLS client identity in the system credential store.")
        } else {
            t("Dataflect saves the password in the system credential store.")
        };
        let source = Source::Input { verb: t("Choose environment"), kind: InputKind::Text };
        let picker = cx.new(|cx| Picker::new(vec![source], t("Connection name"), &suggestion, None, cx).with_message(message));
        self.set_postgres_picker(
            picker,
            move |page, picker, _, window, cx| {
                if page.postgres.session.as_ref().is_some_and(|session| session.connection_id() == identity) {
                    page.pick_postgres_environment(picker.read(cx).query().to_owned(), identity, window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn pick_postgres_environment(&mut self, name: String, identity: gpui::EntityId, window: &mut Window, cx: &mut Context<Self>) {
        let items = Environment::CHOICES.iter().map(|environment| pick_item(environment.label(), None)).collect();
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Connection environment"), "", None, cx));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                if let Pick::Item { index, .. } = pick
                    && let Some(&environment) = Environment::CHOICES.get(index)
                    && page.postgres.session.as_ref().is_some_and(|session| session.connection_id() == identity)
                {
                    page.save_postgres_profile(&name, environment, window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn save_postgres_profile(&mut self, name: &str, environment: Environment, window: &mut Window, cx: &mut Context<Self>) {
        if !self.postgres.can_save() {
            return;
        }
        let Some(session) = &self.postgres.session else { return };
        let Ok(profile) = Profile::new(
            name,
            session.endpoint.clone().without_client_identity().without_ssh_passwords().without_ssh_master(),
            session.ca.clone(),
            environment,
        ) else {
            self.postgres.notice = Some(Notice::InvalidProfile);
            cx.notify();
            return;
        };
        let password = session.password.clone();
        let client_identity = session.endpoint.client_identity().cloned();
        let ssh_passwords = session.endpoint.ssh_passwords().cloned();
        self.dismiss_postgres_picker(window, cx);
        let (id, _) = self.postgres.start_work(WorkKind::Saving);
        let store_task = cx.background_spawn(async move { Store::open_default() });
        cx.spawn(async move |this, cx| {
            let (profile, notice) = match store_task.await {
                Ok(store) => persist_postgres_profile(store, profile, password, client_identity, ssh_passwords, cx).await,
                Err(_) => (None, Notice::ProfileSaveFailed),
            };
            this.update(cx, |page, cx| {
                if !page.postgres.finish_work(id) {
                    return;
                }
                if let Some(mut profile) = profile
                    && let Some(session) = &mut page.postgres.session
                {
                    // The saved profile never holds SSH passwords; operations on it during this connection use the
                    // session's, as a profile connected from the list does.
                    if let Some(passwords) = session.endpoint.ssh_passwords() {
                        profile.endpoint = profile.endpoint.clone().with_ssh_passwords(passwords.clone()).unwrap_or(profile.endpoint);
                    }
                    if let Some(master) = session.endpoint.ssh_master() {
                        profile.endpoint = profile.endpoint.clone().with_ssh_master(master.clone()).unwrap_or(profile.endpoint);
                    }
                    session.profile = Some(profile);
                    session.disarm_edits();
                }
                page.postgres.notice = Some(notice);
                page.refresh_saved_connection_list(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn pick_postgres_removal(&mut self, store: Store, profiles: Vec<Profile>, window: &mut Window, cx: &mut Context<Self>) {
        let items = profiles.iter().map(|profile| profile_item(profile, &self.postgres.policy)).collect();
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Choose a saved connection to remove"), "", None, cx));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                if let Pick::Item { index, .. } = pick
                    && let Some(profile) = profiles.get(index)
                {
                    page.confirm_postgres_removal(store.clone(), profile.clone(), window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn confirm_postgres_removal(&mut self, store: Store, profile: Profile, window: &mut Window, cx: &mut Context<Self>) {
        let items = vec![pick_item(t("Cancel"), None), pick_item(t("Remove connection"), None)];
        let picker =
            cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], t("Remove saved connection?"), "", None, cx).with_message(profile.name.clone()));
        let mut target = Some((store, profile));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                page.dismiss_postgres_picker(window, cx);
                if matches!(pick, Pick::Item { index: 1, .. })
                    && let Some((store, profile)) = target.take()
                {
                    page.remove_postgres_profile(store, profile, cx);
                }
            },
            window,
            cx,
        );
    }

    fn remove_postgres_profile(&mut self, store: Store, profile: Profile, cx: &mut Context<Self>) {
        let (id, _) = self.postgres.start_work(WorkKind::Removing);
        let task = cx.background_spawn(async move {
            let staged = (|| {
                let tx = store.transaction()?;
                let intent = tx.remove_for_cleanup(&profile)?;
                gpui::Result::<_>::Ok((tx, intent))
            })();
            (profile, staged)
        });
        cx.spawn(async move |this, cx| {
            let (profile, staged) = task.await;
            let (removed, notice) = match staged {
                Ok((tx, intent)) => {
                    let cleaned = complete_credential_cleanup(tx, vec![intent], CleanupTrigger::UserAction, cx).await;
                    (true, if cleaned { Notice::ProfileRemoved } else { Notice::KeychainUnavailable })
                }
                Err(_) => (false, Notice::ProfilesUnavailable),
            };
            this.update(cx, |page, cx| {
                if !page.postgres.finish_work(id) {
                    return;
                }
                if removed {
                    page.postgres.forget_connection_drafts(&profile);
                }
                if removed
                    && let Some(session) = &mut page.postgres.session
                    && session.profile.as_ref() == Some(&profile)
                {
                    session.profile = None;
                    session.disarm_edits();
                }
                page.postgres.notice = Some(notice);
                page.refresh_saved_connection_list(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}

pub(super) fn saved_connection_lease_notice(error: profiles::ConnectionLeaseError, for_transfer: bool) -> Notice {
    match error {
        profiles::ConnectionLeaseError::Busy => Notice::SavedConnectionBusy,
        profiles::ConnectionLeaseError::Changed if for_transfer => schema_compare::data::transfer_job_changed_notice(),
        profiles::ConnectionLeaseError::Changed => Notice::PasswordProfileChanged,
        profiles::ConnectionLeaseError::Unavailable => Notice::ProfilesUnavailable,
    }
}

pub(super) fn profile_item(profile: &Profile, policy: &policy::Policy) -> PickItem {
    let mut detail = format!(
        "{} · {} · {}",
        profile.endpoint.engine.label(),
        ssh::address_label(&profile.endpoint),
        effective_environment(policy, &profile.endpoint, profile.environment).label()
    );
    if let Some(zone) = profile.endpoint.mysql_session_time_zone() {
        detail.push_str(&format!(" · UTC{zone}"));
    }
    pick_item(&profile.name, Some(detail))
}

pub(super) async fn load_saved_connections(cx: &mut gpui::AsyncApp) -> gpui::Result<(Store, Vec<Profile>)> {
    let (store, profiles, cleanup) = cx
        .background_spawn(async {
            let store = Store::open_default()?;
            let profiles = store.load()?;
            let cleanup = if cfg!(any(target_os = "macos", target_os = "windows")) {
                store.transaction().ok().and_then(|tx| tx.pending_cleanup().ok().map(|intents| (tx, intents)))
            } else {
                None
            };
            gpui::Result::<_>::Ok((store, profiles, cleanup))
        })
        .await?;
    if let Some((tx, intents)) = cleanup
        && !intents.is_empty()
    {
        complete_credential_cleanup(tx, intents, CleanupTrigger::Background, cx).await;
    }
    Ok((store, profiles))
}

async fn complete_credential_cleanup(tx: CatalogTransaction, intents: Vec<CleanupIntent>, trigger: CleanupTrigger, cx: &mut gpui::AsyncApp) -> bool {
    let mut removed = Vec::with_capacity(intents.len());
    let total = intents.len();
    for intent in intents {
        let key = tx.credential_key(&intent);
        let account = intent.account();
        let mut success = match intent.mode() {
            CredentialMode::Password => delete_vault_entry(&key, account, trigger, cx).await,
            CredentialMode::ClientIdentity => saved_identity::sweep_with(&key, async |part| delete_vault_entry(part, account, trigger, cx).await).await,
        };
        // A profile's SSH passwords sit next to its own entry and go with it; deleting an absent entry succeeds.
        for ssh_key in ssh_password::all_credential_keys(&key) {
            success &= delete_vault_entry(&ssh_key, account, trigger, cx).await;
        }
        if success {
            removed.push(intent);
        }
    }
    let complete = total == removed.len();
    if !removed.is_empty() {
        cx.background_spawn(async move {
            for intent in removed {
                let _ = tx.finish_cleanup(&intent);
            }
        })
        .await;
    }
    complete
}

async fn delete_vault_entry(key: &str, account: &str, trigger: CleanupTrigger, cx: &mut gpui::AsyncApp) -> bool {
    if cfg!(any(target_os = "linux", target_os = "freebsd")) && matches!(trigger, CleanupTrigger::UserAction) {
        // Preserve explicit removal where Secret Service can ask the user to unlock the collection.
        return match cx.update(|cx| cx.delete_credentials(key)) {
            Ok(delete) => delete.await.is_ok(),
            Err(_) => false,
        };
    }
    let key = key.to_owned();
    let account = account.to_owned();
    cx.background_spawn(async move { gpui::delete_credentials_noninteractive(&key, &account).await.is_ok() }).await
}

/// Save the password of each of the route's password hops next to the profile's entry `key`.
async fn write_ssh_passwords(key: &str, endpoint: &Endpoint, passwords: Option<&ssh_password::SshPasswords>, cx: &mut gpui::AsyncApp) -> bool {
    let Some(passwords) = passwords else { return endpoint.ssh_password_hops().is_empty() };
    for hop in passwords.hops() {
        if !write_ssh_password(key, endpoint, hop, passwords, cx).await {
            return false;
        }
    }
    true
}

async fn write_ssh_password(key: &str, endpoint: &Endpoint, hop: u8, passwords: &ssh_password::SshPasswords, cx: &mut gpui::AsyncApp) -> bool {
    let hops = endpoint.ssh_hops();
    let Some(bytes) = hops.get(usize::from(hop)).zip(passwords.get(hop)).and_then(|(alias, password)| ssh_password::pack(alias, password)) else {
        return false;
    };
    let entry = ssh_password::credential_key(key, hop);
    let written = match cx.update(|cx| cx.write_credentials(&entry, &endpoint.user, &bytes)) {
        Ok(write) => write.await.is_ok(),
        Err(_) => false,
    };
    drop(bytes);
    written
}

/// The saved passwords of the route's password hops, those that are there and still belong to the same hop alias
/// and account. A hop without one is asked for at connect time.
pub(super) async fn read_ssh_passwords(key: &str, endpoint: &Endpoint, cx: &mut gpui::AsyncApp) -> Vec<(u8, String)> {
    let hops = endpoint.ssh_hops();
    let mut found = Vec::new();
    for &hop in endpoint.ssh_password_hops() {
        let Some(alias) = hops.get(usize::from(hop)) else { continue };
        let entry = ssh_password::credential_key(key, hop);
        let Ok(read) = cx.update(|cx| password::read_saved_password(cx, &entry)) else { continue };
        if let Ok(Some((account, bytes))) = read.await
            && account == endpoint.user
            && let Some(password) = ssh_password::unpack(bytes, alias)
        {
            found.push((hop, password));
        }
    }
    found
}

/// After a saved profile connected: a hop whose saved password differs from the one the server just accepted (the
/// saved one was refused and the user typed another) gets the new one. A hop without a saved password keeps none:
/// a password typed at connect time is remembered only where one was remembered before.
pub(super) async fn update_saved_ssh_passwords(key: &str, endpoint: &Endpoint, cx: &mut gpui::AsyncApp) {
    let Some(passwords) = endpoint.ssh_passwords().cloned() else { return };
    for (hop, saved) in read_ssh_passwords(key, endpoint, cx).await {
        if passwords.get(hop).is_some_and(|accepted| accepted != saved) {
            write_ssh_password(key, endpoint, hop, &passwords, cx).await;
        }
    }
}

pub(super) async fn persist_postgres_profile(
    store: Store,
    profile: Profile,
    password: String,
    client_identity: Option<client_identity::Identity>,
    ssh_passwords: Option<ssh_password::SshPasswords>,
    cx: &mut gpui::AsyncApp,
) -> (Option<Profile>, Notice) {
    if profile.endpoint.client_identity_required() && client_identity.is_none() {
        return (None, Notice::KeychainUnavailable);
    }
    // Every password hop's password is saved with the profile, or the profile is not saved.
    let ssh_passwords = match (profile.endpoint.ssh_password_hops().is_empty(), ssh_passwords) {
        (true, _) => None,
        (false, Some(passwords)) if passwords.hops().eq(profile.endpoint.ssh_password_hops().iter().copied()) => Some(passwords),
        (false, _) => return (None, Notice::KeychainUnavailable),
    };
    let key = store.credential_key(&profile);
    let begin = cx.background_spawn(async move {
        let tx = store.transaction()?;
        let intent = tx.stage_save(&profile)?;
        gpui::Result::<_>::Ok((tx, intent, profile))
    });
    let Ok((tx, intent, profile)) = begin.await else { return (None, Notice::ProfileSaveFailed) };
    let written = if let Some(identity) = client_identity {
        saved_identity::write(&key, &profile, &password, &identity, cx).await.is_some()
    } else {
        match cx.update(|cx| cx.write_credentials(&key, &profile.endpoint.user, password.as_bytes())) {
            Ok(write) => write.await.is_ok(),
            Err(_) => false,
        }
    };
    drop(password);
    let written = written && write_ssh_passwords(&key, &profile.endpoint, ssh_passwords.as_ref(), cx).await;
    if !written {
        complete_credential_cleanup(tx, vec![intent], CleanupTrigger::UserAction, cx).await;
        return (None, Notice::KeychainUnavailable);
    }
    let (tx, profile, intent, published, orphaned) = cx
        .background_spawn(async move {
            let published = tx.save(&profile).is_ok();
            let orphaned = !published && tx.pending_cleanup().is_ok_and(|pending| pending.contains(&intent));
            if published {
                let _ = tx.finish_cleanup(&intent);
            }
            (tx, profile, intent, published, orphaned)
        })
        .await;
    if published {
        (Some(profile), Notice::ProfileSaved)
    } else {
        if orphaned {
            complete_credential_cleanup(tx, vec![intent], CleanupTrigger::UserAction, cx).await;
        }
        (None, Notice::ProfileSaveFailed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn connection_picker_prioritizes_saved_connections(cx: &mut gpui::TestAppContext) {
        let _english = crate::i18n::LangGuard::set("en");
        let scratch = tempfile::tempdir().unwrap();
        let store = Store::open_for_test(scratch.path()).unwrap();
        let profile = Profile::new("Saved reporting", Endpoint::parse("reader@127.0.0.1 reporting").unwrap(), None, Environment::Unclassified).unwrap();
        store.save(&profile).unwrap();

        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(660.), px(780.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        cx.run_until_parked();
        let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
            Some(Page::Database(page)) => page.clone(),
            _ => panic!("Database Manager did not open"),
        });
        let open = |cx: &mut gpui::VisualTestContext, profiles| {
            page.update_in(cx, |page, window, cx| page.pick_postgres_profile(store.clone(), profiles, window, cx));
            cx.run_until_parked();
        };
        let picker = |cx: &mut gpui::VisualTestContext| {
            page.update_in(cx, |page, window, cx| page.postgres.active_picker().expect("open picker").read(cx).a11y_view(30, window))
        };
        open(cx, Vec::new());
        assert_eq!(picker(cx).rows[0].0, "New PostgreSQL connection…");

        open(cx, vec![profile]);
        let view = picker(cx);
        assert_eq!(view.rows[0].0, "Saved reporting");
        assert_eq!(view.selected, Some(0));
        assert!(view.rows.iter().any(|(label, _)| label == "Remove a saved connection…"));
        assert!(view.rows.iter().any(|(label, _)| label == "Recovery jobs…"));
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        open(cx, Vec::new());
        cx.simulate_keystrokes("down enter");
        cx.run_until_parked();
        assert!(cx.debug_bounds("database-connection-form").is_some());
        let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
        for label in ["New database connection", "General", "Security", "Advanced"] {
            assert!(tree.nodes.iter().any(|(_, node)| node.label() == Some(label)), "{label} should be visible in the new connection form");
        }
        assert!(tree.nodes.iter().any(|(_, node)| node.label() == Some("Port") && node.value() == Some("3306")));
        let snapshot = |cx: &mut gpui::VisualTestContext| workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
        let disabled = |cx: &mut gpui::VisualTestContext, label| {
            snapshot(cx).nodes.iter().find(|(_, node)| node.label() == Some(label)).expect("form button").1.is_disabled()
        };
        let edit = |cx: &mut gpui::VisualTestContext, selector, value| {
            let point = cx.debug_bounds(selector).expect("form input").center();
            cx.simulate_click(point, gpui::Modifiers::none());
            cx.simulate_keystrokes(if cfg!(target_os = "macos") { "cmd-a" } else { "ctrl-a" });
            cx.simulate_input(value);
            cx.run_until_parked();
        };
        for width in [660., 1280., 1920., 3840.] {
            cx.simulate_resize(gpui::size(px(width), px(800.)));
            cx.run_until_parked();
            let form = cx.debug_bounds("database-connection-form").unwrap();
            let name = cx.debug_bounds("database-connection-form-name").unwrap();
            assert!(name.size.width <= px(601.) && name.left() >= form.left() && name.right() <= form.right());
            for field in ["database-connection-form-port", "database-connection-form-user"] {
                let bounds = cx.debug_bounds(field).unwrap();
                assert!(bounds.left() >= name.left() && bounds.right() <= name.right() + px(1.), "{field}: {bounds:?} outside {name:?}");
            }
        }
        cx.simulate_resize(gpui::size(px(660.), px(780.)));
        cx.run_until_parked();
        assert!(disabled(cx, "Test Connection"));
        edit(cx, "database-connection-form-host", "localhost");
        edit(cx, "database-connection-form-database", "reporting");
        edit(cx, "database-connection-form-user", "reader");
        edit(cx, "database-connection-form-port", "65536");
        assert!(disabled(cx, "Connect without saving"));
        assert!(snapshot(cx).nodes.iter().any(|(_, node)| node.label() == Some("Use a port from 1 to 65535.")));
        edit(cx, "database-connection-form-port", "3306");
        assert!(!disabled(cx, "Test Connection"));
        assert!(!disabled(cx, "Connect without saving"));
        assert!(disabled(cx, "Save"));
        edit(cx, "database-connection-form-name", "Reporting");
        assert!(!disabled(cx, "Save"));
        let expanded = |cx: &mut gpui::VisualTestContext| {
            snapshot(cx)
                .nodes
                .iter()
                .find(|(_, node)| node.role() == accesskit::Role::Button && node.label() == Some("Advanced"))
                .and_then(|(_, node)| node.is_expanded())
        };
        assert_eq!(expanded(cx), Some(false));
        let toggle = cx.debug_bounds("database-connection-form-advanced").expect("advanced disclosure is visible");
        cx.simulate_click(toggle.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(expanded(cx), Some(true));
        assert!(snapshot(cx).nodes.iter().any(|(_, node)| node.label() == Some("Host") && node.value() == Some("localhost")));
        let toggle = cx.debug_bounds("database-connection-form-advanced").unwrap();
        let time_zone = cx.debug_bounds("database-connection-form-time-zone").expect("MySQL session settings are shown");
        assert!(toggle.bottom() <= time_zone.top(), "the settings must open below the disclosure");
        cx.simulate_keystrokes("space");
        cx.run_until_parked();
        assert_eq!(expanded(cx), Some(false));

        cx.simulate_keystrokes("space");
        cx.run_until_parked();
        let trigger = "database-connection-form-environment";
        let trigger_center = cx.debug_bounds(trigger).expect("environment selector is visible").center();
        cx.simulate_click(trigger_center, gpui::Modifiers::none());
        cx.run_until_parked();
        let environment = cx.debug_bounds(trigger).unwrap();
        let first_option = cx.debug_bounds("database-connection-environment-unclassified").expect("inline environment options are visible");
        assert!(environment.bottom() <= first_option.top() && environment.left() <= first_option.left());
        assert!(page.read_with(cx, |page, _| page.a11y_picker().is_none()));
        cx.simulate_keystrokes("down down enter");
        cx.run_until_parked();
        assert!(
            snapshot(cx)
                .nodes
                .iter()
                .any(|(_, node)| { node.label() == Some("Staging") && node.role() == accesskit::Role::Button && node.is_expanded() == Some(false) })
        );
        cx.simulate_keystrokes("space escape");
        cx.run_until_parked();
        assert_eq!(expanded(cx), Some(true), "Escape closes the options and leaves the form open");
    }

    #[gpui::test]
    fn turkish_landing_shows_the_new_connection_label(cx: &mut gpui::TestAppContext) {
        let _turkish = crate::i18n::LangGuard::set("tr");
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        for width in [980., 660.] {
            cx.simulate_resize(gpui::size(px(width), px(780.)));
            cx.run_until_parked();
            let button = cx.debug_bounds("database-new-connection").expect("new connection action");
            let tree_bounds = cx.debug_bounds("database-connection-tree").expect("connections panel");
            assert!(button.size.width > px(60.), "the Turkish action must show text alongside its icon");
            assert!(tree_bounds.contains(&button.origin) && button.right() <= tree_bounds.right(), "the action must fit the connection panel");
            let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
            assert!(tree.nodes.iter().any(|(_, node)| node.label() == Some("Yeni Bağlantı…")));
        }
    }

    #[test]
    fn saved_connection_catalog_recovers_after_read_errors() {
        let scratch = tempfile::tempdir().unwrap();
        let test_name = concat!(module_path!(), "::saved_connection_catalog_error_fixture").split_once("::").unwrap().1;
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test_name, "--ignored", "--nocapture"])
            .env("DATAFLECT_STATE_DIR", scratch.path().join("state"))
            .env("DATAFLECT_CONFIG_DIR", scratch.path().join("config"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{}\n{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }

    #[gpui::test]
    #[ignore = "initialized by saved_connection_catalog_recovers_after_read_errors"]
    fn saved_connection_catalog_error_fixture(cx: &mut gpui::TestAppContext) {
        let _english = crate::i18n::LangGuard::set("en");
        let store = Store::open_default().unwrap();
        let endpoint = Endpoint::parse("reader@127.0.0.1 reporting").unwrap();
        let profile = Profile::new("Retained reporting profile", endpoint.clone(), None, Environment::Unclassified).unwrap();
        store.save(&profile).unwrap();
        let file = crate::workbench::state_path().unwrap().parent().unwrap().join("database-postgres/profiles.json");
        let original = std::fs::read(&file).unwrap();
        std::fs::write(&file, b"{").unwrap();

        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(980.), px(780.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        cx.run_until_parked();
        let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
            Some(Page::Database(page)) => page.clone(),
            _ => panic!("database page did not open"),
        });
        let has = |cx: &mut gpui::VisualTestContext, label: &str| {
            let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
            tree.nodes.iter().any(|(_, node)| node.label() == Some(label) || node.value() == Some(label))
        };
        let retry = |cx: &mut gpui::VisualTestContext| {
            let button = cx.debug_bounds("database-connection-list-retry").expect("visible retry");
            cx.simulate_click(button.center(), gpui::Modifiers::none());
            cx.run_until_parked();
        };

        assert!(has(cx, "Could not load saved connections."));
        std::fs::write(&file, original).unwrap();
        retry(cx);
        assert!(has(cx, "Retained reporting profile"));
        assert!(!has(cx, "Retry"));

        std::fs::write(&file, b"{").unwrap();
        page.update_in(cx, |page, window, cx| {
            let catalog = driver::RemoteCatalog { relations: Vec::new(), more: false, timescale: Vec::new() };
            page.postgres.session = Some(workspace::Session::new(endpoint, None, String::new(), catalog, Some(profile), window, cx));
            page.refresh_saved_connection_list(cx);
        });
        cx.run_until_parked();
        assert!(has(cx, "Could not reload saved connections. Showing the last loaded list."));
        assert!(has(cx, "Retained reporting profile"));
        let connection = page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().connection_id());
        std::fs::remove_file(&file).unwrap();
        retry(cx);
        page.read_with(cx, |page, _| {
            assert!(page.postgres.saved_connections.items.as_ref().unwrap().1.is_empty());
            assert!(page.postgres.session.as_ref().unwrap().connection_id() == connection);
        });
        assert!(!has(cx, "Retry"));
    }

    #[gpui::test]
    fn saved_connection_rows_follow_tab_order_and_activate_once(cx: &mut gpui::TestAppContext) {
        let _english = crate::i18n::LangGuard::set("en");
        let scratch = tempfile::tempdir().unwrap();
        let store = Store::open_for_test(scratch.path()).unwrap();
        let first = Profile::new("First connection", Endpoint::parse("reader@127.0.0.1 first").unwrap(), None, Environment::Unclassified).unwrap();
        let second = Profile::new("Second connection", Endpoint::parse("reader@127.0.0.1 second").unwrap(), None, Environment::Unclassified).unwrap();
        for profile in [&first, &second] {
            store.save(profile).unwrap();
        }

        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(660.), px(780.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
            Some(Page::Database(page)) => page.clone(),
            _ => panic!("Database Manager did not open"),
        });
        cx.run_until_parked();
        let (connections, first, second) = page.update_in(cx, |page, window, cx| {
            let rows = [first, second].map(|profile| SavedConnectionRow { profile, focus: cx.focus_handle() });
            let [first, second] = rows.each_ref().map(|row| row.focus.clone());
            page.postgres.saved_connections.items = Some((store, Vec::from(rows)));
            let connections = page.toolbar_focus[ToolbarAction::ProbePostgres as usize].clone();
            window.focus(&connections);
            cx.notify();
            (connections, first, second)
        });
        let focused = |cx: &mut gpui::VisualTestContext, handle: &FocusHandle| cx.update(|window, _| handle.is_focused(window));
        cx.run_until_parked();
        let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
        assert!(tree.nodes.iter().any(|(_, node)| node.label() == Some("Connections") && node.role() == accesskit::Role::Heading));
        for (key, handle) in [("tab", &first), ("tab", &second), ("shift-tab", &first)] {
            cx.simulate_keystrokes(key);
            assert!(focused(cx, handle), "{key} must reach the adjacent saved connection");
        }

        let generation = |cx: &gpui::VisualTestContext| page.read_with(cx, |page, _| page.postgres.item_generation);
        let before = generation(cx);
        let release = |cx: &mut gpui::VisualTestContext, key| {
            cx.simulate_event(gpui::KeyUpEvent { keystroke: gpui::Keystroke::parse(key).unwrap() });
        };
        page.update(cx, |page, cx| {
            page.choosing_file = true;
            cx.notify();
        });
        cx.run_until_parked();
        let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
        assert!(tree.nodes.iter().any(|(_, node)| node.label() == Some("First connection") && node.is_disabled()));
        cx.simulate_keystrokes("enter");
        release(cx, "enter");
        assert_eq!(generation(cx), before, "a disabled saved connection must not read credentials");
        assert!(page.read_with(cx, |page, _| !page.postgres.picker_is_open() && page.postgres.notice.is_none()));
        cx.simulate_keystrokes("tab");
        assert!(!focused(cx, &second), "Tab must skip other disabled saved connections");

        page.update_in(cx, |page, window, cx| {
            page.choosing_file = false;
            window.focus(&connections);
            cx.notify();
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("tab tab");
        assert!(focused(cx, &second));
        cx.simulate_keystrokes("enter");
        if driver::available() {
            assert_eq!(generation(cx), before + 1);
            release(cx, "enter");
            assert_eq!(generation(cx), before + 1, "key release cannot start another connection");
            page.update_in(cx, |page, window, cx| {
                let picker = page.postgres.active_picker().expect("the selected connection requests its password").read(cx);
                assert_eq!(picker.a11y_view(1, window).placeholder, "Database password");
                assert!(picker.query().is_empty());
            });
            cx.simulate_keystrokes("escape");
            assert!(page.read_with(cx, |page, _| !page.postgres.picker_is_open()));
            assert!(focused(cx, &connections), "Escape must return to the database connections control");
            cx.simulate_keystrokes("tab");
            assert!(focused(cx, &first), "saved connections remain reachable after Escape");
        } else {
            assert!(page.read_with(cx, |page, _| matches!(page.postgres.notice, Some(Notice::Failed(driver::ProbeError::Unavailable)))));
        }
    }
}
