//! Check a saved profile's password picker against an isolated companion.

#![cfg(unix)]

use super::*;
use std::{fs, os::unix::fs::PermissionsExt as _, process::Command};

const FIXTURE: &str = "DATAFLECT_TEST_SAVED_LOGIN_FIXTURE";
const TEST: &str = "workbench::database_glue::postgres::saved_login_tests::saved_login_password_picker";
const PASSWORD: &str = "manual-fixture-password";
const OLD_CA: &str = "-----BEGIN CERTIFICATE-----\nQUJD\n-----END CERTIFICATE-----\n";
const NEW_CA: &str = "-----BEGIN CERTIFICATE-----\nREVG\n-----END CERTIFICATE-----\n";

#[test]
fn saved_login_revalidates_profile_after_manual_password_prompt() {
    let executable = std::env::current_exe().unwrap();
    let fixture = tempfile::tempdir_in(executable.parent().unwrap()).unwrap();
    let staged = fixture.path().join("app-tests");
    fs::copy(executable, &staged).expect("stage the test beside its isolated companion");
    let companion = fixture.path().join("dataflect-database-driver");
    fs::write(
        &companion,
        r#"#!/bin/sh
set -eu
printf '%s\n' "${2:-unexpected}" >> "${0%/*}/operations"
[ "$#" -eq 2 ] && [ "$1" = '--native-protocol=32' ] || exit 1
printf 'dataflect-database-driver native-protocol=32\n'
request=$(/bin/cat)
case "$request" in
  *'"engine":"postgres","host":"127.0.0.1","port":15432,"database":"login_fixture","user":"reader","password":"manual-fixture-password","read_only":true'*'"ca_certificate_pem":"-----BEGIN CERTIFICATE-----\nQUJD\n-----END CERTIFICATE-----\n"'*) ;;
  *) exit 1 ;;
esac
case "$2" in
  verify-profile) printf '{"profile_verified":true}\n' ;;
  objects) printf '{"objects":[],"more_objects":false}\n' ;;
  sql-catalog) printf '{"sql_catalog":{"tables":[],"truncated":false}}\n' ;;
  *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&companion, fs::Permissions::from_mode(0o700)).unwrap();
    for scenario in ["changed", "unchanged"] {
        let scope = fixture.path().join(scenario);
        fs::create_dir(&scope).unwrap();
        let scope = scope.canonicalize().unwrap();
        let output = Command::new(&staged)
            .args(["--exact", TEST, "--ignored", "--test-threads=1"])
            .env(FIXTURE, scenario)
            .env("DATAFLECT_STATE_DIR", scope.join("state"))
            .env("DATAFLECT_CONFIG_DIR", scope.join("config"))
            .output()
            .unwrap();
        let report = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && report.lines().any(|line| line == format!("test {TEST} ... ok")),
            "{scenario} saved password fixture failed\n{report}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let operations = fixture.path().join("operations");
        if scenario == "changed" {
            assert!(!operations.exists(), "a stale prompt must not start the companion");
        } else {
            assert_eq!(fs::read_to_string(operations).unwrap(), "verify-profile\nobjects\nsql-catalog\n");
        }
    }
}

#[gpui::test]
#[ignore = "run through the isolated saved login fixture"]
fn saved_login_password_picker(cx: &mut gpui::TestAppContext) {
    let scenario = std::env::var(FIXTURE).expect("isolated saved login fixture");
    let changed = match scenario.as_str() {
        "changed" => true,
        "unchanged" => false,
        _ => panic!("unexpected saved login scenario"),
    };
    let executable = std::env::current_exe().unwrap().canonicalize().unwrap();
    let scope = executable.parent().unwrap().join(scenario);
    for (variable, directory) in [("DATAFLECT_STATE_DIR", "state"), ("DATAFLECT_CONFIG_DIR", "config")] {
        assert_eq!(std::env::var_os(variable).map(PathBuf::from), Some(scope.join(directory)));
    }
    let endpoint = Endpoint::parse_for(Engine::Postgres, "reader@127.0.0.1:15432 login_fixture").unwrap();
    let profile = Profile::new("Saved manual login", endpoint.clone(), Some(OLD_CA.into()), Environment::Unclassified).unwrap();
    let store = profiles::Store::open_default().unwrap();
    store.save(&profile).unwrap();
    let _english = crate::i18n::LangGuard::set("en");
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(900.), px(780.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    let button = cx.debug_bounds("database-saved-connection-0").expect("saved connection landing row");
    cx.simulate_click(button.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    let picker = page.update_in(cx, |page, window, cx| {
        let picker = page.postgres.active_picker().expect("missing credential prompts for a password");
        assert_eq!(picker.read(cx).a11y_view(1, window).placeholder, "Database password");
        picker.clone()
    });
    picker.update(cx, |picker, cx| picker.set_query(PASSWORD.into(), cx));
    cx.run_until_parked();
    assert_eq!(picker.read_with(cx, |picker, _| picker.shown_query()), "•".repeat(PASSWORD.chars().count()));
    if changed {
        store.transaction().unwrap().replace_saved_ca(&profile, Some(NEW_CA.into())).unwrap();
        let current = store.load().unwrap().remove(0);
        assert_eq!(current.id(), profile.id());
        assert_eq!(current.endpoint, endpoint);
        assert_eq!(current.ca.as_deref(), Some(NEW_CA));
    }
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    page.read_with(cx, |page, _| {
        assert!(page.postgres.active_picker().is_none());
        assert!(!page.postgres.running());
        if changed {
            assert!(page.postgres.session.is_none());
            assert_eq!(page.postgres.notice.as_ref().map(Notice::label), Some("This saved connection changed. Reconnect and try again."));
        } else {
            let session = page.postgres.session.as_ref().expect("the unchanged profile connects with the manually entered password");
            assert_eq!(session.profile.as_ref(), Some(&profile));
            assert!(session.entered_saved_password);
        }
    });
    assert!(picker.read_with(cx, |picker, _| picker.shown_query().is_empty()), "submitted password field is cleared");
}
