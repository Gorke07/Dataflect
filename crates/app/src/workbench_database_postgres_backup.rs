//! Back up the active server database to a verified archive.

use super::super::export_file::{PublishError, publish_export};
use super::super::{recovery_jobs, recovery_jobs_store as jobs};
use super::*;

impl DatabasePage {
    pub(super) fn can_back_up_server(&self) -> bool {
        !self.busy
            && !self.choosing_file
            && !self.postgres.running()
            && !self.postgres.navigation_blocked()
            && self.postgres.session.as_ref().is_some_and(|session| {
                session.endpoint.engine.recovery_engine().is_some() && session.endpoint.ssh_bastion().is_none() && !session.endpoint.client_identity_required()
            })
    }

    pub(super) fn choose_server_backup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_back_up_server() || !cx.global::<Settings>().database_enabled {
            return;
        }
        let Some(session) = self.postgres.session.as_ref() else { return };
        let engine = session.endpoint.engine;
        if recovery_runner::requires_explicit_ca(engine) && session.ca.is_none() {
            self.dismiss_postgres_picker(window, cx);
            self.postgres.notice = Some(Notice::RecoveryCertificateRequired(engine));
            return;
        }
        self.preflight_server_recovery(Self::choose_server_backup_destination, window, cx);
    }

    pub(super) fn preflight_server_recovery(
        &mut self,
        ready: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.preflight_server_recovery_with(driver::check_recovery_tools, ready, window, cx);
    }

    fn preflight_server_recovery_with(
        &mut self,
        check: impl FnOnce(&QueryCancellation) -> Result<Option<driver::RecoveryTools>, driver::ProbeError> + Send + 'static,
        ready: impl FnOnce(&mut Self, &mut Window, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.postgres.session.as_ref() else { return };
        let connection = session.connection_id();
        let engine = session.endpoint.engine;
        self.dismiss_postgres_picker(window, cx);
        let (id, cancellation) = self.postgres.start_work(WorkKind::CheckingRecoveryTools);
        let task = cx.background_spawn(async move { check(&cancellation) });
        cx.spawn_in(window, async move |page, cx| {
            let result = task.await;
            page.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(id) {
                    return;
                }
                if !cx.global::<Settings>().database_enabled || !page.postgres.session.as_ref().is_some_and(|session| session.connection_id() == connection) {
                    cx.notify();
                    return;
                }
                match result {
                    Ok(Some(tools)) if !tools.available(engine) => page.postgres.notice = Some(missing_recovery_tools(engine)),
                    Ok(_) => ready(page, window, cx),
                    Err(error) => page.postgres.notice = Some(Notice::Failed(error)),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn choose_server_backup_destination(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.can_back_up_server() {
            return;
        }
        let Some(session) = self.postgres.session.as_ref() else { return };
        let connection = session.connection_id();
        let (filename, extension) = match session.endpoint.engine {
            Engine::Postgres => ("postgres-backup.dump", "dump"),
            Engine::Mysql => ("mysql-backup.cydb", "cydb"),
            Engine::SqlServer | Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => return,
        };
        let folder = dirs::download_dir().or_else(dirs::home_dir).unwrap_or_else(|| PathBuf::from("."));
        self.choosing_file = true;
        let reply = cx.prompt_for_new_path(&folder, Some(filename));
        cx.spawn_in(window, async move |page, cx| {
            let reply = reply.await;
            page.update_in(cx, |page, window, cx| {
                page.choosing_file = false;
                window.focus(&page.toolbar_focus[ToolbarAction::ProbePostgres as usize]);
                if page.can_back_up_server()
                    && cx.global::<Settings>().database_enabled
                    && let Some(session) = page.postgres.session.as_ref().filter(|session| session.connection_id() == connection)
                {
                    match reply {
                        Ok(Ok(Some(mut destination))) => {
                            if destination.extension().is_none() {
                                destination.set_extension(extension);
                            }
                            let (endpoint, password, ca) = (session.endpoint.clone(), session.password.clone(), session.ca.clone());
                            page.start_server_backup(endpoint, password, ca, destination, window, cx);
                        }
                        Ok(Err(_)) => page.postgres.notice = Some(backup_status(t("Could not choose a backup destination."), true)),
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

    fn start_server_backup(
        &mut self,
        endpoint: Endpoint,
        password: String,
        ca: Option<String>,
        destination: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let engine = endpoint.engine;
        let Some(recovery_engine) = engine.recovery_engine() else { return };
        let (id, cancellation) = self.postgres.start_work(WorkKind::BackingUpServer);
        let name = file_label(&destination);
        let task = cx.background_spawn(async move {
            recovery_jobs::manual(
                jobs::RunSource::Server(recovery_engine),
                jobs::Operation::Backup,
                || publish_export(&destination, &cancellation, |writer| driver::backup_server(endpoint, password, ca.as_deref(), writer, &cancellation, None)),
                |result| match result {
                    Ok(_) => jobs::Outcome::Succeeded,
                    Err(PublishError::Cancelled | PublishError::Producer(driver::ProbeError::Cancelled)) => jobs::Outcome::Cancelled,
                    Err(_) => jobs::Outcome::Failed,
                },
            )
        });
        cx.spawn_in(window, async move |page, cx| {
            let result = task.await;
            page.update_in(cx, |page, _, cx| {
                if page.postgres.finish_work(id) {
                    page.postgres.notice = Some(match result {
                        Ok(Ok(_)) => backup_status(tf("Verified {} backup saved to {}.", &[&engine.label(), &name]), false),
                        Ok(Err(PublishError::DestinationExists)) => backup_status(t("The backup file already exists. Choose a new filename."), true),
                        Ok(Err(PublishError::Cancelled | PublishError::Producer(driver::ProbeError::Cancelled))) => {
                            backup_status(t("Database backup cancelled."), false)
                        }
                        Ok(Err(PublishError::Io(_) | PublishError::Producer(driver::ProbeError::OutputFailed))) => {
                            backup_status(t("Could not save the backup. Check the destination and available space."), true)
                        }
                        Ok(Err(PublishError::Producer(driver::ProbeError::BackupToolsUnavailable))) => missing_recovery_tools(engine),
                        Ok(Err(PublishError::Producer(error))) => Notice::Failed(error),
                        Err(error) => backup_status(recovery_jobs::error_label(&error), true),
                    });
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }
}

pub(super) fn missing_recovery_tools(engine: Engine) -> Notice {
    backup_status(recovery_tools_guidance(engine), true)
}

pub(super) fn recovery_tools_guidance(engine: Engine) -> &'static str {
    match engine {
        Engine::Postgres => t(
            "Install PostgreSQL client tools (pg_dump and pg_restore). Use version 16 or later for system trust, or add the issuer’s CA certificate when using older tools.",
        ),
        Engine::Mysql => t(
            "Install a matching client pair from one installation. MySQL 8.4 uses mysql and mysqldump. MariaDB 10.11, 11.4 and 11.8 use mariadb and mariadb-dump.",
        ),
        Engine::SqlServer | Engine::Cockroach | Engine::ClickHouse | Engine::DuckDb | Engine::Redis | Engine::MongoDb => t("Read-only"),
    }
}

fn backup_status(message: impl Into<String>, error: bool) -> Notice {
    Notice::RecoveryStatus { message: message.into(), error }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn native_recovery_tools_gate_only_the_current_backup_dialog(cx: &mut gpui::TestAppContext) {
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
            Some(Page::Database(page)) => page.clone(),
            _ => panic!("Database Manager did not open"),
        });
        let set_session = |page: &mut DatabasePage, window: &mut Window, cx: &mut Context<DatabasePage>| {
            let endpoint = Endpoint::parse("reader@127.0.0.1 fixture").unwrap();
            let catalog = driver::RemoteCatalog { relations: Vec::new(), more: false, timescale: Vec::new() };
            page.postgres.session = Some(workspace::Session::new(endpoint, Some("fixture-ca".into()), String::new(), catalog, None, window, cx));
            cx.notify();
        };
        page.update_in(cx, |page, window, cx| {
            set_session(page, window, cx);
            page.preflight_server_recovery_with(
                |_| Ok(Some(serde_json::from_str(r#"{"version":1,"postgres":false,"mysql":true,"mariadb":true}"#).unwrap())),
                DatabasePage::choose_server_backup_destination,
                window,
                cx,
            );
        });
        cx.run_until_parked();
        assert!(!cx.did_prompt_for_new_path());
        page.read_with(cx, |page, _| {
            let notice = page.postgres.notice.as_ref().unwrap();
            assert_eq!(notice.label(), recovery_tools_guidance(Engine::Postgres));
            assert!(!page.postgres.running());
        });
        page.update_in(cx, |page, window, cx| {
            page.preflight_server_recovery_with(|_| Ok(None), DatabasePage::choose_server_backup_destination, window, cx);
            set_session(page, window, cx);
        });
        cx.run_until_parked();
        assert!(!cx.did_prompt_for_new_path());
        page.update_in(cx, |page, window, cx| {
            page.preflight_server_recovery_with(|_| Ok(None), DatabasePage::choose_server_backup_destination, window, cx);
        });
        cx.run_until_parked();
        assert!(cx.did_prompt_for_new_path());
        cx.simulate_new_path_selection(|_| None);
        cx.run_until_parked();
    }

    #[gpui::test]
    fn native_workspace_creates_a_verified_postgres_archive_without_overwriting(cx: &mut gpui::TestAppContext) {
        let Ok(address) = std::env::var("DATAFLECT_TEST_NATIVE_PG_RECOVERY_SOURCE") else {
            crate::test_sshd::skip_missing("native-postgres-recovery-fixture");
            return;
        };
        let fixture = |suffix: &str| std::env::var(format!("DATAFLECT_TEST_NATIVE_PG_RECOVERY_{suffix}")).expect("PostgreSQL recovery fixture");
        let endpoint = Endpoint::parse_for(Engine::Postgres, &address).unwrap();
        let ca = read_ca(Path::new(&fixture("CA"))).unwrap();
        let root = PathBuf::from(fixture("ROOT"));
        let destination = root.join("app-archive.dump");

        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(660.), px(800.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
            Some(Page::Database(page)) => page.clone(),
            _ => panic!("Database Manager did not open"),
        });
        page.update_in(cx, |page, window, cx| page.connect_postgres(endpoint, Some(ca), None, fixture("SOURCE_PASSWORD"), window, cx));
        cx.run_until_parked();
        let start = |cx: &mut gpui::VisualTestContext| {
            let button = cx.debug_bounds("postgres-probe").expect("database connections button is painted");
            cx.simulate_click(button.center(), gpui::Modifiers::none());
            cx.run_until_parked();
            cx.simulate_input("Back up PostgreSQL database");
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            assert!(cx.did_prompt_for_new_path());
            cx.simulate_new_path_selection(|_| Some(destination.clone()));
            cx.run_until_parked();
        };
        let notice = |cx: &gpui::VisualTestContext| page.read_with(cx, |page, _| page.postgres.notice.as_ref().map(|notice| notice.label().to_owned()));
        start(cx);
        assert_eq!(notice(cx).as_deref(), Some("Verified PostgreSQL backup saved to app-archive.dump."));
        let archive = std::fs::read(&destination).unwrap();
        assert!(archive.starts_with(b"PGDMP"));
        let decoded =
            std::process::Command::new(Path::new(&fixture("BIN")).join("pg_restore")).args(["--file=-", "--no-password"]).arg(&destination).output().unwrap();
        assert!(decoded.status.success());
        let sql = String::from_utf8(decoded.stdout).unwrap();
        assert!(sql.contains("FOREIGN KEY") && sql.contains("CREATE INDEX recovery_event_label"));

        start(cx);
        assert_eq!(notice(cx).as_deref(), Some("The backup file already exists. Choose a new filename."));
        assert_eq!(std::fs::read(&destination).unwrap(), archive);
    }
}
