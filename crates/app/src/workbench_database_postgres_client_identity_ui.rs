//! Select a direct connection's client certificate and private key.

use super::*;

const MAX_PRIVATE_KEY_BYTES: u64 = 16 * 1024;

enum Document {
    ServerCa,
    Certificate,
    PrivateKey(String),
}

impl Document {
    fn label(&self) -> &'static str {
        match self {
            Self::ServerCa => t("Choose a PEM CA certificate…"),
            Self::Certificate => t("Choose a PEM client certificate…"),
            Self::PrivateKey(_) => t("Choose a PEM client private key…"),
        }
    }
}

impl DatabasePage {
    pub(super) fn prompt_postgres_trust(&mut self, endpoint: Endpoint, window: &mut Window, cx: &mut Context<Self>) {
        self.postgres.notice = None;
        let mut items = vec![pick_item(t("Use system trust store"), None), pick_item(t("Choose a PEM CA certificate…"), None)];
        let extended_security = endpoint.engine.supports_full_workspace();
        if extended_security {
            items.push(pick_item(t("SSH bastion…"), None));
            items.push(pick_item(if endpoint.ssh_bastion().is_some() { t("Connect directly") } else { t("Use a TLS client certificate…") }, None));
        }
        let jumps = (extended_security && endpoint.ssh_bastion().is_some()).then(|| {
            items.push(pick_item(t("SSH jump hosts…"), Some(ssh::jumps_label(&endpoint))));
            items.len() - 1
        });
        let mysql_time_zone = (endpoint.engine == Engine::Mysql).then_some(items.len());
        if mysql_time_zone.is_some() {
            let detail = endpoint.mysql_session_time_zone().map_or_else(|| t("Server default").into(), |zone| format!("UTC{zone}"));
            items.push(pick_item(t("Session time zone…"), Some(detail)));
        }
        let picker = cx.new(|cx| {
            let picker = Picker::new(vec![Source::List { prefix: "", items }], t("Database connection security"), "", None, cx);
            if let Some(route) = ssh::route_label(&endpoint) { picker.with_message(route) } else { picker }
        });
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| match pick {
                Pick::Item { index: 0, .. } => page.prompt_postgres_password(endpoint.clone(), None, None, window, cx),
                Pick::Item { index: 1, .. } => page.choose_postgres_ca(endpoint.clone(), window, cx),
                Pick::Item { index: 2, .. } if extended_security => page.prompt_postgres_ssh(endpoint.clone(), window, cx),
                Pick::Item { index: 3, .. } if extended_security && let Some(direct) = endpoint.clone().with_ssh_bastion(None) => {
                    if endpoint.ssh_bastion().is_some() {
                        page.prompt_postgres_trust(direct, window, cx);
                    } else {
                        page.prompt_postgres_client_trust(direct, window, cx);
                    }
                }
                Pick::Item { index, .. } if Some(index) == jumps => page.edit_postgres_ssh_jumps(endpoint.clone(), window, cx, Self::prompt_postgres_trust),
                Pick::Item { index, .. } if Some(index) == mysql_time_zone => {
                    page.prompt_mysql_session_time_zone(endpoint.clone(), Self::prompt_postgres_trust, window, cx);
                }
                _ => {}
            },
            window,
            cx,
        );
    }

    pub(super) fn prompt_postgres_client_trust(&mut self, endpoint: Endpoint, window: &mut Window, cx: &mut Context<Self>) {
        let items = vec![pick_item(t("Use system trust store"), None), pick_item(t("Choose a PEM CA certificate…"), None)];
        let picker = cx.new(|cx| {
            Picker::new(vec![Source::List { prefix: "", items }], t("Server trust for client certificate"), "", None, cx)
                .with_message(t("Client certificate profiles use read-only connections."))
        });
        self.set_postgres_picker(
            picker,
            move |page, _, pick, window, cx| match pick {
                Pick::Item { index: 0, .. } => page.choose_postgres_client_file(endpoint.clone(), None, Document::Certificate, window, cx),
                Pick::Item { index: 1, .. } => page.choose_postgres_client_file(endpoint.clone(), None, Document::ServerCa, window, cx),
                _ => {}
            },
            window,
            cx,
        );
    }

    fn choose_postgres_client_file(&mut self, endpoint: Endpoint, ca: Option<String>, document: Document, window: &mut Window, cx: &mut Context<Self>) {
        self.dismiss_postgres_picker(window, cx);
        let (id, _) = self.postgres.start_work(WorkKind::ClientIdentityFiles);
        let selected = cx.prompt_for_paths(gpui::PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some(document.label().into()) });
        cx.spawn_in(window, async move |page, cx| {
            let result = match selected.await {
                Ok(Ok(Some(paths))) => {
                    if let Some(path) = paths.into_iter().next() {
                        let is_key = matches!(document, Document::PrivateKey(_));
                        Some(cx.background_spawn(async move { if is_key { read_pem_file(&path, MAX_PRIVATE_KEY_BYTES) } else { read_ca(&path) } }).await)
                    } else {
                        None
                    }
                }
                Ok(Err(_)) => Some(Err(std::io::Error::other("TLS client identity file selection failed"))),
                _ => None,
            };
            page.update_in(cx, |page, window, cx| {
                if !page.postgres.finish_work(id) || !cx.global::<Settings>().database_enabled {
                    return;
                }
                match (document, result) {
                    (Document::ServerCa, Some(Ok(selected_ca))) => {
                        page.choose_postgres_client_file(endpoint, Some(selected_ca), Document::Certificate, window, cx);
                    }
                    (Document::Certificate, Some(Ok(certificate))) => {
                        page.choose_postgres_client_file(endpoint, ca, Document::PrivateKey(certificate), window, cx);
                    }
                    (Document::PrivateKey(certificate), Some(Ok(key))) => {
                        if let Some(endpoint) =
                            client_identity::Identity::new(certificate, key).and_then(|identity| endpoint.clone().with_client_identity(identity))
                        {
                            page.prompt_postgres_password(endpoint, ca, None, window, cx);
                        } else {
                            page.prompt_postgres_client_trust(endpoint, window, cx);
                            page.postgres.notice = Some(Notice::InvalidClientIdentity);
                        }
                    }
                    (document, result) => {
                        page.prompt_postgres_client_trust(endpoint, window, cx);
                        if result.is_some() {
                            page.postgres.notice = Some(match document {
                                Document::ServerCa => Notice::InvalidCertificate,
                                _ => Notice::InvalidClientIdentity,
                            });
                        }
                    }
                }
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

    #[gpui::test]
    fn saved_tls_client_profile_keeps_the_sql_editor_read_only(cx: &mut gpui::TestAppContext) {
        let _english = crate::i18n::LangGuard::set("en");
        let scratch = tempfile::tempdir().unwrap();
        let policy_path = scratch.path().join("database-policy.json");
        std::fs::write(
            &policy_path,
            br#"{"version":2,"allowed_write_environments":["development"],"endpoints":[{"engine":"postgres","host":"127.0.0.1","port":5432,"database":"fixture","environment":"development"}]}"#,
        )
        .unwrap();
        let policy = policy::Policy::read_paths(&policy_path, None);

        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(660.), px(780.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
            Some(Page::Database(page)) => page.clone(),
            _ => panic!("Database Manager did not open"),
        });
        cx.run_until_parked();

        let direct = Endpoint::parse("reader@127.0.0.1 fixture").unwrap();
        let identity = client_identity::Identity::new("fixture certificate".into(), "fixture key".into()).unwrap();
        let certificate = direct.clone().with_client_identity(identity).unwrap();
        for (name, endpoint, access, review) in
            [("Client certificate profile", certificate, "Read-only", false), ("Password profile", direct, "Writes require review", true)]
        {
            let profile = Profile::new(name, endpoint.clone().without_client_identity(), None, Environment::Development).unwrap();
            assert!(policy.allows_for(&profile.endpoint, profile.environment));
            page.update_in(cx, |page, window, cx| {
                page.postgres.policy = policy.clone();
                let catalog = driver::RemoteCatalog { relations: Vec::new(), more: false, timescale: Vec::new() };
                page.postgres.session = Some(workspace::Session::new(endpoint, None, String::new(), catalog, Some(profile), window, cx));
                page.open_remote_saved_query("SELECT 42;", window, cx);
                assert_eq!(page.postgres.write_access_label(), access);
                cx.notify();
            });
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear());
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear());
            let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
            let button = |label| tree.nodes.iter().find(|(_, node)| node.role() == accesskit::Role::Button && node.label() == Some(label));
            assert!(button("Run selection").is_some_and(|(_, node)| node.supports_action(accesskit::Action::Click)), "{name} can run read-only SQL");
            assert_eq!(button("Review write…").is_some(), review, "wrong accessible write control for {name}");
        }
    }

    #[gpui::test]
    fn native_workspace_reads_with_a_tls_client_certificate(cx: &mut gpui::TestAppContext) {
        let Some(engine) = std::env::var_os("DATAFLECT_TEST_CLIENT_TLS_ENGINE") else {
            crate::test_sshd::skip_missing("native-database-client-certificate-fixture");
            return;
        };
        assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some());
        assert!(std::env::var_os("DATAFLECT_CONFIG_DIR").is_some());
        let _english = crate::i18n::LangGuard::set("en");
        let engine = match engine.to_str() {
            Some("postgres") => Engine::Postgres,
            Some("mysql") => Engine::Mysql,
            _ => panic!("unexpected client certificate fixture engine"),
        };
        let fixture = |name: &str| std::env::var(format!("DATAFLECT_TEST_CLIENT_TLS_{name}")).expect("client certificate fixture variable");
        let address = fixture("ADDRESS");
        let password = std::fs::read_to_string(fixture("PASSWORD_FILE")).unwrap();
        let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
        cx.simulate_resize(gpui::size(px(660.), px(780.)));
        workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
        cx.run_until_parked();
        let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
            Some(Page::Database(page)) => page.clone(),
            _ => panic!("Database Manager did not open"),
        });
        page.update_in(cx, |page, window, cx| page.prompt_postgres_address(engine, window, cx));
        let accept = |cx: &mut gpui::VisualTestContext, value: &str| {
            page.update_in(cx, |page, _, cx| {
                let picker = &page.postgres.picker.as_ref().expect("connection picker").picker;
                picker.update(cx, |picker, cx| picker.set_query(value.into(), cx));
            });
            cx.run_until_parked();
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
        };
        for value in [address.as_str(), "Use a TLS client certificate", "Choose a PEM CA certificate"] {
            accept(cx, value);
        }
        for field in ["CA_FILE", "CERT_FILE", "KEY_FILE"] {
            cx.simulate_path_selection(Some(vec![PathBuf::from(fixture(field))]));
            cx.run_until_parked();
        }
        accept(cx, password.trim_end());

        let relation = fixture("RELATION");
        let (schema, table) = relation.split_once('.').expect("qualified test relation");
        page.update_in(cx, |page, window, cx| {
            let session = page
                .postgres
                .session
                .as_ref()
                .unwrap_or_else(|| panic!("TLS client connection failed: {:?}", page.postgres.notice.as_ref().map(Notice::label)));
            assert!(session.endpoint.client_identity().is_some());
            assert_eq!(page.postgres.write_access_label(), "Read-only");
            assert!(!page.postgres.reviewed_writes_available() && !page.can_back_up_server());
            page.open_postgres_relation(driver::RemoteRelation { schema: schema.into(), name: table.into(), kind: "table".into() }, window, cx);
        });
        cx.run_until_parked();
        page.read_with(cx, |page, _| {
            let session = page.postgres.session.as_ref().unwrap();
            let preview = session.data.preview.as_ref().expect("table read with client certificate");
            assert_eq!(preview.rows.len(), 1);
            assert!(preview.rows[0].contains(&Cell::Text { value: "verified client identity".into(), complete: true }));
        });

        let profile = page.read_with(cx, |page, _| {
            let session = page.postgres.session.as_ref().unwrap();
            Profile::new("Missing client identity", session.endpoint.clone().without_client_identity(), session.ca.clone(), Environment::Unclassified).unwrap()
        });
        profiles::Store::open_default().unwrap().save(&profile).unwrap();
        page.update_in(cx, |page, window, cx| {
            page.disconnect_postgres(window, cx);
            page.refresh_saved_connection_list(cx);
        });
        cx.run_until_parked();
        let saved = cx.debug_bounds("database-saved-connection-0").expect("certificate profile on the landing page");
        cx.simulate_click(saved.center(), gpui::Modifiers::none());
        cx.run_until_parked();
        page.read_with(cx, |page, _| {
            assert!(!page.postgres.connected());
            assert!(matches!(page.postgres.notice, Some(Notice::KeychainUnavailable)));
            assert!(!page.postgres.picker_is_open(), "a missing client identity must never open a password-only prompt");
        });
    }
}
