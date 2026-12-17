use super::*;

#[gpui::test]
fn native_workspace_connects_to_tls_databases_via_trusted_ssh_bastion(cx: &mut gpui::TestAppContext) {
    let Ok(engine) = std::env::var("DATAFLECT_TEST_NATIVE_DB_SSH_ENGINE") else {
        crate::test_sshd::skip_missing("native-database-ssh-fixture");
        return;
    };
    assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some(), "use disposable application state");
    assert!(std::env::var_os("DATAFLECT_SSH_CONFIG").is_some(), "use an isolated strict OpenSSH configuration");
    let _english = crate::i18n::LangGuard::set("en");
    let engine = match engine.as_str() {
        "postgres" => Engine::Postgres,
        "mysql" => Engine::Mysql,
        _ => panic!("unexpected SSH fixture database engine"),
    };
    let fixture = |name: &str| std::env::var(format!("DATAFLECT_TEST_NATIVE_DB_SSH_{name}")).expect("SSH fixture variable");
    let address = fixture("ADDRESS");
    let password = fixture("PASSWORD");
    let alias = fixture("ALIAS");
    let ca_file = PathBuf::from(fixture("CA"));
    let ca = read_ca(&ca_file).expect("fixture CA");
    let table = fixture("RELATION");
    let (schema, name) = table.split_once('.').expect("qualified relation");
    let relation = driver::RemoteRelation { schema: schema.into(), name: name.into(), kind: "table".into() };
    let audit = PathBuf::from(fixture("LOG"));
    let endpoint = Endpoint::parse_for(engine, &address).expect("numeric loopback fixture address");
    let destination = format!("target 127.0.0.1 port {}", endpoint.port);
    let forwards = |target: &str| std::fs::read_to_string(&audit).expect("scratch OpenSSH log").matches(target).count();
    let baseline = forwards(&destination);
    let token = QueryCancellation::default();
    driver::verify(endpoint.clone(), password.clone(), Some(&ca), &token).expect("direct TLS connection to the same database");
    assert_eq!(forwards(&destination), baseline, "direct mode must not open the bastion");

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1160.), px(820.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| page.prompt_postgres_address(engine, window, cx));
    cx.run_until_parked();

    let type_picker = |cx: &mut gpui::VisualTestContext, value: &str| {
        page.update_in(cx, |page, _, cx| {
            let picker = &page.postgres.picker.as_ref().expect("connection picker").picker;
            picker.update(cx, |picker, cx| picker.set_query(value.into(), cx));
        });
        cx.run_until_parked();
    };
    let confirm = |cx: &mut gpui::VisualTestContext| {
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    };
    let assert_visible_connection_context = |cx: &mut gpui::VisualTestContext| {
        let snapshot = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
        for expected in [format!("SSH via {alias}"), "TLS · Custom CA".into()] {
            assert!(
                snapshot.nodes.iter().any(|(_, node)| node.label().into_iter().chain(node.value()).any(|text| text.contains(&expected))),
                "connection context must expose {expected:?} in the accessibility tree"
            );
        }
    };
    for value in [address.as_str(), "SSH bastion", alias.as_str(), "PEM CA certificate"] {
        type_picker(cx, value);
        confirm(cx);
    }
    cx.simulate_path_selection(Some(vec![ca_file]));
    cx.run_until_parked();
    type_picker(cx, &password);
    assert!(page.read_with(cx, |page, cx| {
        let picker = &page.postgres.picker.as_ref().expect("password picker").picker;
        picker.read(cx).shown_query() == "•".repeat(password.chars().count())
    }));
    confirm(cx);
    page.read_with(cx, |page, _| {
        let session =
            page.postgres.session.as_ref().unwrap_or_else(|| panic!("SSH connection did not open: {:?}", page.postgres.notice.as_ref().map(Notice::label)));
        assert_eq!(session.endpoint.ssh_bastion(), Some(alias.as_str()));
        assert_eq!(session.endpoint.address(), address);
    });
    assert_visible_connection_context(cx);
    cx.simulate_resize(gpui::size(px(660.), px(780.)));
    cx.run_until_parked();
    assert_visible_connection_context(cx);
    let security_row = cx.debug_bounds("database-connection-security").expect("connection security is painted");
    assert!(security_row.size.width >= px(250.) && security_row.size.height > px(0.), "the compact status row needs room for the trust source and route");
    cx.simulate_resize(gpui::size(px(1160.), px(820.)));
    cx.run_until_parked();
    let connected = forwards(&destination);
    assert!(connected > baseline, "the selected route must actually open an SSH direct-tcpip channel");

    page.update_in(cx, |page, window, cx| page.open_postgres_relation(relation, window, cx));
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        let preview = page.postgres.session.as_ref().expect("SSH session").data.preview.as_ref().expect("table through SSH");
        assert_eq!(preview.rows.len(), 2);
        assert!(preview.columns.iter().any(|column| column == "label"));
    });
    assert!(forwards(&destination) > connected, "opening the table must also use the bastion");

    let store = profiles::Store::open_default().expect("disposable profile catalog");
    let ssh_endpoint = endpoint.clone().with_ssh_bastion(Some(&alias)).expect("verified bastion alias");
    let saved = Profile::new("Tunnel fixture", ssh_endpoint, Some(ca.clone()), Environment::Unclassified).expect("saved tunnel profile");
    store.save(&saved).expect("persist tunnel route without credentials");
    assert_eq!(store.load().expect("reload the profile catalog").as_slice(), std::slice::from_ref(&saved));
    let before_reconnect = forwards(&destination);
    page.update_in(cx, |page, window, cx| {
        page.disconnect_postgres(window, cx);
        page.refresh_saved_connection_list(cx);
    });
    cx.run_until_parked();
    let saved_row = cx.debug_bounds("database-saved-connection-0").expect("saved route on the landing page");
    cx.simulate_click(saved_row.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    type_picker(cx, &password);
    confirm(cx);
    page.read_with(cx, |page, _| {
        let session = page.postgres.session.as_ref().expect("reconnected via saved SSH profile");
        assert_eq!(session.profile.as_ref(), Some(&saved));
        assert_eq!(session.endpoint.ssh_bastion(), Some(alias.as_str()));
    });
    assert_visible_connection_context(cx);
    assert!(forwards(&destination) > before_reconnect, "reconnecting to the saved profile must reverify SSH");
    store.remove(&saved).expect("remove the disposable profile");

    let negatives = forwards(&destination);
    for kind in ["UNKNOWN", "CHANGED"] {
        let unavailable = endpoint.clone().with_ssh_bastion(Some(&fixture(kind))).expect("fixture SSH alias");
        assert_eq!(
            driver::verify(unavailable, password.clone(), Some(&ca), &token),
            Err(driver::ProbeError::Ssh(driver::SshIssue::ConnectionFailed)),
            "{kind} key cannot fall back to the otherwise reachable database"
        );
    }
    assert_eq!(forwards(&destination), negatives, "rejected keys cannot open a database channel");

    let wrong_host = address.replace("@127.0.0.1:", "@localhost:");
    let mismatched = Endpoint::parse_for(engine, &wrong_host).expect("mismatched TLS identity").with_ssh_bastion(Some(&alias)).expect("fixture SSH alias");
    let mismatch_destination = format!("target localhost port {}", endpoint.port);
    let before = forwards(&mismatch_destination);
    let tls_failure = driver::ProbeError::ReadIssue(driver::ReadIssue::TlsFailed);
    assert_eq!(driver::verify(mismatched.clone(), password.clone(), Some(&ca), &token), Err(tls_failure), "SSH must not bypass TLS hostname verification");
    assert!(forwards(&mismatch_destination) > before, "the hostname mismatch occurs over an actual SSH channel");

    let saved_mismatch = Profile::new("Wrong TLS identity fixture", mismatched, Some(ca), Environment::Unclassified).expect("saved wrong hostname fixture");
    store.save(&saved_mismatch).unwrap();
    page.update_in(cx, |page, window, cx| {
        page.disconnect_postgres(window, cx);
        page.refresh_saved_connection_list(cx);
    });
    cx.run_until_parked();
    let saved_row = cx.debug_bounds("database-saved-connection-0").expect("saved wrong hostname fixture on the landing page");
    cx.simulate_click(saved_row.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    type_picker(cx, &password);
    confirm(cx);
    page.read_with(cx, |page, _| {
        assert!(!page.postgres.connected());
        assert!(page.postgres.picker.is_none(), "a TLS identity failure must not request the password again");
        assert!(matches!(page.postgres.notice, Some(Notice::Failed(driver::ProbeError::ReadIssue(driver::ReadIssue::TlsFailed)))));
    });
    store.remove(&saved_mismatch).unwrap();
}
