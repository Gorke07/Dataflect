use super::*;
use serde_json::{Value, json};

const SUFFIX: &str = "dataflect-connection.json";
const ORIGINAL_CA: &str = "-----BEGIN CERTIFICATE-----\nQUJD\n-----END CERTIFICATE-----\n";
const LOCAL_CA: &str = "-----BEGIN CERTIFICATE-----\nREVG\n-----END CERTIFICATE-----\n";

#[gpui::test]
fn native_workspace_exchanges_portable_connection_profiles(cx: &mut gpui::TestAppContext) {
    if std::env::var_os("DATAFLECT_TEST_NATIVE_PROFILE_TEMPLATES").is_none() {
        crate::test_sshd::skip_missing("native-profile-template-fixture");
        return;
    }
    assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some(), "use a disposable application state directory");
    let directory = tempfile::tempdir().expect("temporary template files");
    let files = directory.path();
    let local_ca = files.join("local-ca.pem");
    std::fs::write(&local_ca, LOCAL_CA).expect("test certificate");

    let store = profiles::Store::open_default().expect("disposable profile store");
    assert!(store.load().expect("initial catalog").is_empty(), "the fixture requires an empty local profile catalog");
    let direct = Profile::new(
        "Inventory direct",
        Endpoint::parse_for(Engine::Postgres, "reader@db.example.invalid:5544 ledger").expect("direct endpoint"),
        Some(ORIGINAL_CA.into()),
        Environment::Production,
    )
    .expect("direct fixture profile");
    let tunnel = Profile::new(
        "Inventory tunnel",
        Endpoint::parse_for(Engine::Mysql, "reporter@warehouse.example.invalid:3307 analytics")
            .expect("tunnel endpoint")
            .with_ssh_bastion(Some("warehouse-bastion"))
            .expect("bastion alias"),
        Some(ORIGINAL_CA.into()),
        Environment::Staging,
    )
    .expect("tunneled fixture profile");
    store.save(&direct).expect("save direct fixture profile");
    store.save(&tunnel).expect("save tunneled fixture profile");

    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1160.), px(820.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let picker = |cx: &mut gpui::VisualTestContext| {
        page.update_in(cx, |page, window, cx| page.postgres.picker.as_ref().expect("connection template picker open").picker.read(cx).a11y_view(12, window))
    };
    let enter = |cx: &mut gpui::VisualTestContext| {
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
    };
    let choose = |cx: &mut gpui::VisualTestContext, value: &str| {
        page.update_in(cx, |page, _, cx| {
            let picker = &page.postgres.picker.as_ref().expect("connection template picker open").picker;
            picker.update(cx, |picker, cx| picker.set_query(value.into(), cx));
        });
        cx.run_until_parked();
        enter(cx);
    };
    let menu = |cx: &mut gpui::VisualTestContext, action: &str| {
        click(cx, "postgres-probe");
        choose(cx, action);
    };
    let notice = |cx: &gpui::VisualTestContext| page.read_with(cx, |page, _| page.postgres.notice.as_ref().map(|value| value.label().to_owned()));
    let exported = |cx: &mut gpui::VisualTestContext, profile: &Profile, path: &Path| {
        menu(cx, "Export connection template");
        assert_eq!(picker(cx).placeholder, "Choose connection to export");
        choose(cx, &profile.name);
        assert!(cx.did_prompt_for_new_path(), "export should ask for a destination");
        cx.simulate_new_path_selection(|_| Some(path.to_owned()));
        cx.run_until_parked();
    };
    let inspect = |cx: &mut gpui::VisualTestContext, path: &Path| {
        menu(cx, "Import connection template");
        cx.simulate_path_selection(Some(vec![path.to_owned()]));
        cx.run_until_parked();
    };
    let import_name = |cx: &mut gpui::VisualTestContext, suggested: &str, chosen: &str| {
        let input = picker(cx);
        assert_eq!(input.placeholder, "Name imported connection");
        assert_eq!(input.query, suggested);
        choose(cx, chosen);
        assert_eq!(picker(cx).placeholder, "Environment for imported connection");
    };

    let old = files.join(format!("older.{SUFFIX}"));
    exported(cx, &direct, &old);
    let direct_json = json!({
        "version": 1, "name": direct.name, "engine": "postgres", "host": "db.example.invalid",
        "port": 5544, "database": "ledger", "user": "reader", "environment": "production"
    });
    let read_json = |path: &Path| {
        let bytes = std::fs::read(path).unwrap_or_else(|error| panic!("missing template {}: {error}", path.display()));
        serde_json::from_slice::<Value>(&bytes).expect("valid portable JSON")
    };
    assert_eq!(read_json(&old), direct_json, "export must contain exactly portable metadata, including no certificate, password or profile ID");

    let newer = files.join(format!("newer.{SUFFIX}"));
    exported(cx, &tunnel, &newer);
    assert_eq!(
        read_json(&newer),
        json!({
            "version": 2, "name": tunnel.name, "engine": "mysql", "host": "warehouse.example.invalid",
            "port": 3307, "database": "analytics", "user": "reporter", "environment": "staging",
            "ssh_bastion": "warehouse-bastion"
        }),
        "an SSH template carries only the alias, never authentication or host trust"
    );

    let occupied = files.join(format!("occupied.{SUFFIX}"));
    std::fs::write(&occupied, "existing file").expect("sentinel destination");
    exported(cx, &tunnel, &occupied);
    assert_eq!(std::fs::read_to_string(&occupied).expect("read sentinel"), "existing file");
    assert!(page.read_with(cx, |page, _| page.postgres.notice.as_ref().is_some_and(Notice::is_error)));

    inspect(cx, &old);
    let review = picker(cx);
    assert_eq!(review.placeholder, "Review connection template");
    let detail = review.message.expect("visible endpoint details");
    assert!(detail.contains("db.example.invalid") && detail.contains("Production"));
    choose(cx, "Use system trust store");
    import_name(cx, &direct.name, "Imported inventory");
    enter(cx); // The file suggests Production, but Enter accepts the local Unclassified default.
    assert_eq!(notice(cx).as_deref(), Some("Connection template imported."));
    let all = store.load().expect("direct import persists metadata");
    let imported = all.iter().find(|entry| entry.name == "Imported inventory").expect("new imported direct profile");
    assert_ne!(imported.id(), direct.id());
    assert_eq!(imported.endpoint, direct.endpoint);
    assert_eq!(imported.environment, Environment::Unclassified);
    assert!(imported.ca.is_none(), "the incoming file cannot select trust");

    inspect(cx, &newer);
    let review = picker(cx);
    assert_eq!(review.placeholder, "Review connection template");
    let detail = review.message.expect("visible route details");
    assert!(detail.contains("warehouse.example.invalid") && detail.contains("warehouse-bastion") && detail.contains("Staging"));
    assert!(review.rows.iter().any(|(label, _)| label == "Connect directly"));
    choose(cx, "Choose a PEM CA certificate");
    cx.simulate_path_selection(Some(vec![local_ca]));
    cx.run_until_parked();
    import_name(cx, &tunnel.name, "Imported tunnel");
    choose(cx, "Development");
    assert_eq!(notice(cx).as_deref(), Some("Connection template imported."));
    let all = store.load().expect("SSH import persists metadata");
    let imported = all.iter().find(|entry| entry.name == "Imported tunnel").expect("new imported SSH profile");
    assert_ne!(imported.id(), tunnel.id());
    assert_eq!(imported.endpoint, tunnel.endpoint);
    assert_eq!(imported.environment, Environment::Development);
    assert_eq!(imported.ca.as_deref(), Some(LOCAL_CA));
    assert!(page.read_with(cx, |page, _| page.postgres.session.is_none() && page.postgres.picker.is_none()));

    inspect(cx, &newer);
    choose(cx, "SSH bastion");
    assert_eq!(picker(cx).placeholder, "Choose an SSH bastion");
    choose(cx, "Enter an SSH alias");
    choose(cx, "local-bastion-for-testing");
    let detail = picker(cx).message.expect("updated SSH route");
    assert!(detail.contains("local-bastion-for-testing") && !detail.contains("warehouse-bastion"));
    choose(cx, "Use system trust store");
    import_name(cx, &tunnel.name, &direct.name);
    enter(cx);
    assert!(page.read_with(cx, |page, _| matches!(page.postgres.notice, Some(Notice::ProfileNameExists))));
    assert_eq!(store.load().expect("name conflict must not save profile"), all);
    import_name(cx, &direct.name, "Local SSH profile");
    enter(cx); // Local default must stay read-only even though the V2 file suggests Staging.
    assert_eq!(notice(cx).as_deref(), Some("Connection template imported."));
    let all = store.load().expect("locally mapped SSH profile");
    let mapped = all.iter().find(|entry| entry.name == "Local SSH profile").expect("new local route");
    assert_eq!(mapped.endpoint.ssh_bastion(), Some("local-bastion-for-testing"));
    assert_eq!(mapped.environment, Environment::Unclassified);

    let invalid = files.join(format!("invalid.{SUFFIX}"));
    let mut includes_password = direct_json;
    includes_password["password"] = json!("test-only credential");
    for bad in [b"{not valid JSON".to_vec(), serde_json::to_vec(&includes_password).expect("invalid fixture JSON")] {
        std::fs::write(&invalid, bad).expect("untrusted JSON fixture");
        inspect(cx, &invalid);
        assert!(page.read_with(cx, |page, _| {
            page.postgres.session.is_none() && page.postgres.picker.is_none() && page.postgres.notice.as_ref().is_some_and(Notice::is_error)
        }));
        assert_eq!(store.load().expect("catalog reload"), all, "an invalid template must have no side effects");
    }

    for entry in all {
        store.remove(&entry).expect("remove disposable profile");
    }
}
