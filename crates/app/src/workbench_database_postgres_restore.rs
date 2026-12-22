//! Review and restore a trusted server backup into a newly created database.

use gpui::EntityId;

use super::super::{recovery_jobs, recovery_jobs_store as jobs};
use super::driver::restore::{self, Issue, Outcome, Review, Target};
use super::*;

#[derive(Clone)]
struct RestoreSource {
    connection: EntityId,
    profile: Profile,
    environment: driver::WriteEnvironment,
}

impl RestoreSource {
    fn current(session: &workspace::Session) -> Option<Self> {
        if session.endpoint.ssh_bastion().is_some() {
            return None;
        }
        let (profile, environment) = edit::write_profile(session.profile.as_ref()?)?;
        (profile.endpoint == session.endpoint && profile.ca == session.ca).then_some(Self { connection: session.connection_id(), profile, environment })
    }

    fn matches(&self, session: &workspace::Session) -> bool {
        session.connection_id() == self.connection && session.profile.as_ref() == Some(&self.profile)
    }

    fn target<'a>(&'a self, password: &'a str, destination: &'a str) -> Target<'a> {
        Target { endpoint: &self.profile.endpoint, password, ca: self.profile.ca.as_deref(), destination, environment: self.environment }
    }
}

#[derive(Clone)]
struct Intent {
    source: RestoreSource,
    archive: PathBuf,
    destination: String,
}

impl DatabasePage {
    pub(super) fn can_restore_server(&self) -> bool {
        self.can_back_up_server() && self.postgres.reviewed_writes_available() && self.postgres.session.as_ref().and_then(RestoreSource::current).is_some()
    }

    pub(super) fn choose_server_restore_archive(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_restore_server() || !cx.global::<Settings>().database_enabled {
            return;
        }
        let Some(source) = self.postgres.session.as_ref().and_then(RestoreSource::current) else { return };
        let engine = source.profile.endpoint.engine;
        if recovery_runner::requires_explicit_ca(engine) && source.profile.ca.is_none() {
            self.dismiss_postgres_picker(window, cx);
            self.postgres.notice = Some(Notice::RecoveryCertificateRequired(engine));
            return;
        }
        if engine == Engine::Postgres {
            self.preflight_server_recovery(Self::prompt_server_restore_archive, window, cx);
        } else {
            self.dismiss_postgres_picker(window, cx);
            self.prompt_server_restore_archive(window, cx);
        }
    }

    fn prompt_server_restore_archive(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_restore_server() {
            return;
        }
        let Some(source) = self.postgres.session.as_ref().and_then(RestoreSource::current) else { return };
        let engine = source.profile.endpoint.engine;
        self.choosing_file = true;
        let reply = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(t("Choose a trusted server backup…").into()),
        });
        cx.spawn_in(window, async move |page, cx| {
            let reply = reply.await;
            page.update_in(cx, |page, window, cx| {
                page.choosing_file = false;
                if page.can_restore_server()
                    && cx.global::<Settings>().database_enabled
                    && page.postgres.session.as_ref().is_some_and(|session| source.matches(session))
                {
                    match reply {
                        Ok(Ok(Some(paths))) => {
                            if let Some(archive) = paths.into_iter().next() {
                                page.pick_server_restore_name(source, archive, window, cx);
                            }
                        }
                        Ok(Err(_)) => page.postgres.notice = Some(recovery_status(issue_label(engine, Issue::ArchiveInvalid), true)),
                        _ => {}
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn pick_server_restore_name(&mut self, source: RestoreSource, archive: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let engine = source.profile.endpoint.engine;
        let input = Source::Input { verb: t("Review restore"), kind: InputKind::Text };
        let title = tf("New {} database name", &[&engine.label()]);
        let message = match engine {
            Engine::Postgres => t("Use lowercase letters, digits and underscores. Restore only backups from a trusted source."),
            Engine::Mysql => t("Use lowercase letters and digits. Restore only backups from a trusted source."),
            Engine::SqlServer | Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => return,
        };
        let picker = cx.new(|cx| Picker::new(vec![input], &title, "", None, cx).with_message(message));
        self.set_postgres_picker(
            picker,
            move |page, picker, _, window, cx| {
                let destination = picker.read(cx).query().trim().to_owned();
                if !restore::valid_destination(engine, &destination) || destination == source.profile.endpoint.database {
                    page.postgres.notice = Some(recovery_status(t("Enter a different database name that starts with a lowercase letter."), true));
                    cx.notify();
                    return;
                }
                page.review_server_restore(Intent { source: source.clone(), archive: archive.clone(), destination }, window, cx);
            },
            window,
            cx,
        );
    }

    fn review_server_restore(&mut self, intent: Intent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_restore_server() || !cx.global::<Settings>().database_enabled {
            return;
        }
        let Some(session) = self.postgres.session.as_ref().filter(|session| intent.source.matches(session)) else { return };
        let password = session.password.clone();
        self.dismiss_postgres_picker(window, cx);
        let (id, cancellation) = self.postgres.start_work(WorkKind::ReviewingServerRestore);
        let pending = intent.clone();
        let engine = intent.source.profile.endpoint.engine;
        let task = cx.background_spawn(async move { restore::review(pending.source.target(&password, &pending.destination), &pending.archive, &cancellation) });
        cx.spawn_in(window, async move |page, cx| {
            let result = task.await;
            page.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(id) || !cx.global::<Settings>().database_enabled {
                    return;
                }
                match result {
                    Ok(review) => page.confirm_server_restore(intent, review, window, cx),
                    Err(issue) => page.postgres.notice = Some(recovery_status(issue_label(engine, issue), !matches!(issue, Issue::Cancelled))),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn confirm_server_restore(&mut self, intent: Intent, review: Review, window: &mut Window, cx: &mut Context<Self>) {
        let mut target = intent.source.profile.endpoint.clone();
        target.database.clone_from(&intent.destination);
        let effect = match target.engine {
            Engine::Postgres => t("PostgreSQL will execute statements from this archive in the new database."),
            Engine::Mysql => t("Dataflect will recreate the tables and load the archived rows in the new database."),
            Engine::SqlServer | Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => return,
        };
        let details = [
            tf("Destination {}", &[&ssh::address_label(&target)]),
            tf("Environment {}", &[&intent.source.profile.environment.label()]),
            tf("Archive {}", &[&display_text(&file_label(&intent.archive))]),
            tf("Verified archive size {} bytes", &[&review.bytes.to_string()]),
            tf("Archive entries {}", &[&review.objects.to_string()]),
            effect.into(),
        ]
        .join("\n");
        let items = vec![pick_item(t("Create database and restore"), None)];
        let title = tf("Confirm {} restore", &[&target.engine.label()]);
        let picker = cx.new(|cx| Picker::new(vec![Source::List { prefix: "", items }], &title, "", None, cx).with_message(details));
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| {
                if matches!(pick, Pick::Item { source: 0, index: 0 }) {
                    page.apply_server_restore(intent.clone(), target.clone(), review.clone(), window, cx);
                }
            },
            window,
            cx,
        );
    }

    fn apply_server_restore(&mut self, intent: Intent, target: Endpoint, review: Review, window: &mut Window, cx: &mut Context<Self>) {
        if !cx.global::<Settings>().database_enabled || self.postgres.running() || self.postgres.navigation_blocked() {
            return;
        }
        let Some(session) = self.postgres.session.as_ref().filter(|session| intent.source.matches(session)) else { return };
        let engine = target.engine;
        let Some(recovery_engine) = engine.recovery_engine() else { return };
        let password = session.password.clone();
        self.dismiss_postgres_picker(window, cx);
        let (id, cancellation) = self.postgres.start_work(WorkKind::ApplyingServerRestore);
        let destination = intent.destination.clone();
        let task = cx.background_spawn(async move {
            let profile = &intent.source.profile;
            recovery_jobs::manual(
                jobs::RunSource::Server(recovery_engine),
                jobs::Operation::Restore,
                || {
                    edit::audit_approved_write_at(
                        audit::Operation::Restore,
                        &target,
                        profile.environment,
                        || {
                            profiles::Store::open_default()?.with_current_profile(profile, || {
                                restore::apply(intent.source.target(&password, &intent.destination), &intent.archive, &review, &cancellation)
                            })
                        },
                        |outcome| match outcome {
                            Outcome::Restored { .. } => audit::Outcome::Applied,
                            Outcome::BeforeCreation(Issue::PolicyDenied) => audit::Outcome::Denied,
                            Outcome::BeforeCreation(_) => audit::Outcome::NotStarted,
                            Outcome::CreatedUnrestored(_) => audit::Outcome::CreatedUnrestored,
                            Outcome::Unknown => audit::Outcome::Unknown,
                        },
                    )
                },
                |result| match result {
                    Ok(Outcome::Restored { .. }) => jobs::Outcome::Succeeded,
                    Ok(Outcome::BeforeCreation(Issue::Cancelled)) => jobs::Outcome::Cancelled,
                    Ok(Outcome::CreatedUnrestored(_)) => jobs::Outcome::Partial,
                    Ok(Outcome::Unknown) => jobs::Outcome::Unknown,
                    _ => jobs::Outcome::Failed,
                },
            )
        });
        cx.spawn_in(window, async move |page, cx| {
            let result = task.await;
            page.update_in(cx, |page, _, cx| {
                if page.postgres.finish_work(id) {
                    page.postgres.notice = Some(match result {
                        Ok(Ok(Outcome::Restored { objects })) => recovery_status(
                            tf("Restored {} database {} and verified {} relations.", &[&engine.label(), &destination, &objects.to_string()]),
                            false,
                        ),
                        Ok(Ok(Outcome::BeforeCreation(issue))) => recovery_status(issue_label(engine, issue), true),
                        Ok(Ok(Outcome::CreatedUnrestored(issue))) => {
                            recovery_status(tf("Database {} was created. The restore is incomplete. {}", &[&destination, &issue_label(engine, issue)]), true)
                        }
                        Ok(Ok(Outcome::Unknown)) => {
                            recovery_status(tf("Restore outcome for {} is unconfirmed. Check the new database before retrying.", &[&destination]), true)
                        }
                        Ok(Err(error)) => profile_write_error(error.as_ref()),
                        Err(error) => recovery_status(recovery_jobs::error_label(&error), true),
                    });
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }
}

fn recovery_status(message: impl Into<String>, error: bool) -> Notice {
    Notice::RecoveryStatus { message: message.into(), error }
}

fn issue_label(engine: Engine, issue: Issue) -> &'static str {
    match issue {
        Issue::InvalidRequest => t("Check the connection and the new database name."),
        Issue::ArchiveInvalid => t("Choose a valid backup file for this database engine."),
        Issue::TooLarge => t("The backup exceeds the supported size or verification limit."),
        Issue::ToolsUnavailable | Issue::Failed if engine == Engine::Mysql => t("Could not verify or restore the backup. Check the connection."),
        Issue::ToolsUnavailable if engine == Engine::Postgres => backup::recovery_tools_guidance(engine),
        Issue::ToolsUnavailable => t("Install the database client tools to restore this backup."),
        Issue::DriverUnavailable => t("The database driver is missing from this Dataflect build."),
        Issue::IncompatibleDriver => t("The database driver is incompatible. Update or reinstall the complete Dataflect package."),
        Issue::Occupied => t("That database already exists. Choose a different name."),
        Issue::Permissions => match engine {
            Engine::Postgres => t("Restore requires a dedicated PostgreSQL login with CREATEDB and no elevated role privileges."),
            Engine::Mysql => t("Restore requires a dedicated login with exact grants on the maintenance and new databases."),
            Engine::SqlServer | Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => t("Read-only"),
        },
        Issue::ReviewChanged => t("The backup or destination changed. Review the restore again."),
        Issue::Unsupported => t("The archive contains objects or statements outside the supported restore scope."),
        Issue::PolicyDenied => t("Managed database policy blocks writes for this environment."),
        Issue::Cancelled => t("Restore review cancelled."),
        Issue::Failed => t("Could not verify or restore the backup. Check the connection and client tools."),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;
    use crate::workbench::database_glue::tests::report_recovery_sample;

    #[test]
    fn mysql_restore_errors_focus_on_the_connection() {
        let _english = crate::i18n::LangGuard::set("en");
        let guidance = "Could not verify or restore the backup. Check the connection.";
        assert_eq!(issue_label(Engine::Mysql, Issue::Failed), guidance);
        assert_eq!(issue_label(Engine::Mysql, Issue::ToolsUnavailable), guidance);
        assert_eq!(issue_label(Engine::Postgres, Issue::ToolsUnavailable), backup::recovery_tools_guidance(Engine::Postgres));
        assert_eq!(issue_label(Engine::Postgres, Issue::Failed), "Could not verify or restore the backup. Check the connection and client tools.");
    }

    #[gpui::test]
    fn native_workspace_reviews_and_restores_a_trusted_postgres_archive(cx: &mut gpui::TestAppContext) {
        let Ok(address) = std::env::var("DATAFLECT_TEST_NATIVE_PG_RECOVERY_MAINTENANCE") else {
            crate::test_sshd::skip_missing("native-postgres-recovery-fixture");
            return;
        };
        let _english = crate::i18n::LangGuard::set("en");
        let fixture = |suffix: &str| std::env::var(format!("DATAFLECT_TEST_NATIVE_PG_RECOVERY_{suffix}")).expect("PostgreSQL recovery fixture");
        let endpoint = Endpoint::parse_for(Engine::Postgres, &address).unwrap();
        let password = fixture("MAINTENANCE_PASSWORD");
        let ca = read_ca(Path::new(&fixture("CA"))).unwrap();
        let destination = fixture("NEW_DATABASE");
        let profile = Profile::new("Recovery fixture", endpoint, Some(ca.clone()), Environment::Development).unwrap();
        profiles::Store::open_default().unwrap().save(&profile).unwrap();
        let archive = PathBuf::from(fixture("ROOT")).join("reviewed-app-recovery.dump");
        let backup_source = Endpoint::parse_for(Engine::Postgres, &fixture("SOURCE")).unwrap();
        let source_password = fixture("SOURCE_PASSWORD");
        let mut file = std::fs::File::create(&archive).unwrap();
        driver::backup_server(backup_source.clone(), source_password.clone(), Some(&ca), &mut file, &QueryCancellation::default(), None).unwrap();
        let backup_ready = Instant::now();
        let archive_bytes = file.metadata().unwrap().len();
        drop(file);

        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(660.), px(800.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
            Some(Page::Database(page)) => page.clone(),
            _ => panic!("Database Manager did not open"),
        });
        page.update_in(cx, |page, window, cx| {
            page.connect_postgres(profile.endpoint.clone(), Some(ca.clone()), Some(profile.clone()), password.clone(), window, cx);
        });
        cx.run_until_parked();

        let mut target = profile.endpoint.clone();
        target.database.clone_from(&destination);
        let query = "SELECT count(*)::text FROM recovery_lab.events";
        let check_target = || driver::query(target.clone(), password.clone(), Some(&ca), query, &QueryCancellation::default());
        let button = cx.debug_bounds("postgres-probe").expect("database connections button is painted");
        cx.simulate_click(button.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        cx.simulate_input("Restore PostgreSQL backup");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        cx.simulate_path_selection(Some(vec![archive]));
        cx.run_until_parked();
        cx.simulate_input(&destination);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();

        let review = page.update_in(cx, |page, window, cx| page.postgres.picker.as_ref().expect("review picker").picker.read(cx).a11y_view(4, window));
        assert_eq!(review.placeholder, "Confirm PostgreSQL restore");
        assert!(review.message.as_deref().is_some_and(|message| message.contains(&destination)));
        assert!(check_target().is_err(), "review must not create the destination");
        assert!(audit::recent().unwrap().is_empty());

        let restore_started = Instant::now();
        let backup_age = restore_started.duration_since(backup_ready);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let restore_complete = restore_started.elapsed();
        let notice = page.read_with(cx, |page, _| page.postgres.notice.as_ref().map(|notice| notice.label().to_owned()));
        assert!(notice.is_some_and(|notice| notice.contains("Restored PostgreSQL database") && notice.contains(&destination)));
        assert_eq!(check_target().unwrap().rows, [vec![Cell::Text { value: "4".into(), complete: true }]]);
        let source_query = |sql| driver::query(backup_source.clone(), source_password.clone(), Some(&ca), sql, &QueryCancellation::default()).unwrap();
        let target_query = |sql| driver::query(target.clone(), password.clone(), Some(&ca), sql, &QueryCancellation::default()).unwrap();
        for sql in [
            "SELECT tenant_id, event_id, account_id, md5(label), note, encode(payload,'hex'), amount, sequence_id, label_chars \
             FROM recovery_lab.events ORDER BY tenant_id,event_id",
            "SELECT conname, pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 'recovery_lab.events'::regclass ORDER BY conname",
        ] {
            let original = source_query(sql);
            assert!(!original.rows.is_empty() && !original.more_rows);
            assert_eq!(target_query(sql), original);
        }
        let restore_verified = restore_started.elapsed();
        let entries = audit::recent().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].operation, audit::Operation::Restore);
        assert_eq!(entries[0].outcome, audit::Outcome::Applied);
        let version = source_query("SELECT current_setting('server_version')");
        let Cell::Text { value, complete: true } = &version.rows[0][0] else { panic!("expected a full PostgreSQL version") };
        report_recovery_sample("postgres", value, archive_bytes, backup_age, restore_complete, restore_verified);
    }

    #[gpui::test]
    fn native_workspace_backs_up_and_restores_mysql_family(cx: &mut gpui::TestAppContext) {
        let Ok(address) = std::env::var("DATAFLECT_TEST_NATIVE_MYSQL_RECOVERY_SOURCE") else {
            crate::test_sshd::skip_missing("native-mysql-recovery-fixture");
            return;
        };
        let _english = crate::i18n::LangGuard::set("en");
        let fixture = |suffix: &str| std::env::var(format!("DATAFLECT_TEST_NATIVE_MYSQL_RECOVERY_{suffix}")).expect("MySQL recovery fixture");
        let source = Endpoint::parse_for(Engine::Mysql, &address).unwrap();
        let source_password = fixture("SOURCE_PASSWORD");
        let maintenance = Endpoint::parse_for(Engine::Mysql, &fixture("MAINTENANCE")).unwrap();
        let ca = read_ca(Path::new(&fixture("CA"))).unwrap();
        let password = fixture("MAINTENANCE_PASSWORD");
        let destination = fixture("NEW_UI_DATABASE");
        let archive = PathBuf::from(fixture("ROOT")).join("ui-recovery.cydb");
        let profile = Profile::new("Recovery fixture", maintenance, Some(ca.clone()), Environment::Development).unwrap();

        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(660.), px(800.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
            Some(Page::Database(page)) => page.clone(),
            _ => panic!("Database Manager did not open"),
        });
        let choose = |cx: &mut gpui::VisualTestContext, query: &str| {
            let button = cx.debug_bounds("postgres-probe").expect("database connections button is painted");
            cx.simulate_click(button.center(), gpui::Modifiers::none());
            cx.run_until_parked();
            cx.simulate_input(query);
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
        };
        let notice = |cx: &gpui::VisualTestContext| page.read_with(cx, |page, _| page.postgres.notice.as_ref().map(|notice| notice.label().to_owned()));

        page.update_in(cx, |page, window, cx| page.connect_postgres(source.clone(), Some(ca.clone()), None, source_password.clone(), window, cx));
        cx.run_until_parked();
        choose(cx, "Back up MySQL / MariaDB database");
        assert!(cx.did_prompt_for_new_path());
        cx.simulate_new_path_selection(|_| Some(archive.clone()));
        cx.run_until_parked();
        assert_eq!(notice(cx).as_deref(), Some("Verified MySQL / MariaDB backup saved to ui-recovery.cydb."));
        assert!(std::fs::read(&archive).unwrap().starts_with(b"CYMYSQL1"));
        let backup_ready = Instant::now();
        let archive_bytes = archive.metadata().unwrap().len();

        profiles::Store::open_default().unwrap().save(&profile).unwrap();
        page.update_in(cx, |page, window, cx| {
            page.connect_postgres(profile.endpoint.clone(), Some(ca.clone()), Some(profile.clone()), password.clone(), window, cx);
        });
        cx.run_until_parked();
        choose(cx, "Restore MySQL / MariaDB backup");
        cx.simulate_path_selection(Some(vec![archive]));
        cx.run_until_parked();
        cx.simulate_input(&destination);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();

        let picker = page.update_in(cx, |page, window, cx| {
            page.postgres
                .picker
                .as_ref()
                .unwrap_or_else(|| panic!("restore review unavailable: {:?}", page.postgres.notice.as_ref().map(Notice::label)))
                .picker
                .read(cx)
                .a11y_view(4, window)
        });
        assert_eq!(picker.placeholder, "Confirm MySQL / MariaDB restore");
        assert!(picker.message.as_deref().is_some_and(|message| message.contains(&destination)));
        assert!(audit::recent().unwrap().is_empty());
        let restore_started = Instant::now();
        let backup_age = restore_started.duration_since(backup_ready);
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let restore_complete = restore_started.elapsed();
        assert!(notice(cx).is_some_and(|message| message.contains("Restored MySQL / MariaDB database") && message.contains(&destination)));

        let mut target = profile.endpoint.clone();
        target.database = destination;
        let source_query = |sql| driver::query(source.clone(), source_password.clone(), Some(&ca), sql, &QueryCancellation::default()).unwrap();
        let target_query = |sql| driver::query(target.clone(), password.clone(), Some(&ca), sql, &QueryCancellation::default()).unwrap();
        let query = "SELECT label, HEX(payload), CAST(amount AS CHAR), CAST(huge AS CHAR) FROM events ORDER BY tenant_id,event_id";
        let preview = target_query(query);
        assert_eq!(
            preview.rows.first().unwrap(),
            &["çağrı 🌊", "00FF80", "1234567890123456789012345.12345678901234567890", "18446744073709551615"]
                .map(|value| Cell::Text { value: value.into(), complete: true })
        );
        assert_eq!(preview, source_query(query));
        let constraints = "SELECT CONSTRAINT_NAME,CONSTRAINT_TYPE FROM information_schema.TABLE_CONSTRAINTS \
                           WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME='events' ORDER BY CONSTRAINT_NAME";
        let expected = source_query(constraints);
        assert!(!expected.rows.is_empty() && !expected.more_rows);
        assert_eq!(target_query(constraints), expected);
        let restore_verified = restore_started.elapsed();
        let entries = audit::recent().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].operation, audit::Operation::Restore);
        assert_eq!(entries[0].engine, Engine::Mysql);
        assert_eq!(entries[0].outcome, audit::Outcome::Applied);
        let version = source_query("SELECT VERSION()");
        let Cell::Text { value, complete: true } = &version.rows[0][0] else { panic!("expected a full MySQL-family version") };
        report_recovery_sample(&fixture("FLAVOR"), value, archive_bytes, backup_age, restore_complete, restore_verified);
    }
}
