use super::*;
use driver::ssh_master::wire_tests;

const DIR: &str = "/tmp/dfm-0123456789ab";
const ID: &str = "0123456789abcdef0123456789abcdef";
const DIGEST: &str = "4f1c0d2e9a8b7c6d5e4f3a2b1c0d9e8f7a6b5c4d3e2f1a0b9c8d7e6f5a4b3c2d";

fn route() -> Endpoint {
    let jumps: Vec<String> = ["outer", "inner"].map(str::to_owned).to_vec();
    let chain = Endpoint::parse_for(Engine::Postgres, "db_reader@database.example:5432 inventory")
        .unwrap()
        .with_ssh_bastion(Some("edge"))
        .unwrap()
        .with_ssh_jumps(&jumps)
        .unwrap();
    let marked = chain.with_ssh_password_hops(&[0]).unwrap().with_ssh_interactive_hops(&[0, 2]).unwrap();
    marked.with_ssh_passwords(ssh_password::SshPasswords::new(vec![(0, "outer-pw".into())]).unwrap()).unwrap()
}

fn answer(hop: u8, digest: &str, text: &str) -> Answer {
    Answer::new(&wire_tests::question(hop, digest), text.into()).unwrap()
}

/// The four operations' requests, built as a sign-in builds them and checked as a send checks them: a start names the
/// question hops under their aliases and the answers, with the route's passwords and no database password; a check
/// and a stop the route alone and the master; a sweep the directory alone.
#[test]
fn master_requests_take_the_drivers_shapes() {
    let route = route();
    let answers = [answer(2, DIGEST, "123 \"456\"")];
    assert_eq!(
        wire_tests::start_bytes(&route, DIR, ID, &answers).unwrap(),
        format!(
            r#"{{"operation":"ssh-master-start","source":{{"engine":"postgres","host":"database.example","port":5432,"database":"inventory","user":"db_reader","password":"","read_only":true,"ssh_bastion":"edge","ssh_jumps":["outer","inner"],"ssh_auth":[{{"hop":0,"alias":"outer","password":"outer-pw"}}]}},"ssh_master":{{"dir":"{DIR}","id":"{ID}","interactive":[{{"hop":0,"alias":"outer"}},{{"hop":2,"alias":"edge"}}],"answers":[{{"hop":2,"prompt_digest":"{DIGEST}","answer":"123 \"456\""}}]}}}}"#
        )
    );
    assert_eq!(
        wire_tests::start_bytes(&route, DIR, ID, &[]).unwrap(),
        format!(
            r#"{{"operation":"ssh-master-start","source":{{"engine":"postgres","host":"database.example","port":5432,"database":"inventory","user":"db_reader","password":"","read_only":true,"ssh_bastion":"edge","ssh_jumps":["outer","inner"],"ssh_auth":[{{"hop":0,"alias":"outer","password":"outer-pw"}}]}},"ssh_master":{{"dir":"{DIR}","id":"{ID}","interactive":[{{"hop":0,"alias":"outer"}},{{"hop":2,"alias":"edge"}}]}}}}"#
        )
    );
    let master = Master::for_test(DIR, ID, &route);
    let route_only = format!(
        r#""source":{{"engine":"postgres","host":"database.example","port":5432,"database":"inventory","user":"db_reader","password":"","read_only":true,"ssh_bastion":"edge","ssh_jumps":["outer","inner"]}},"ssh_master":{{"dir":"{DIR}","id":"{ID}"}}}}"#
    );
    for operation in [driver::ssh_master::CHECK, driver::ssh_master::STOP] {
        assert_eq!(wire_tests::named_bytes(operation, &master.0.route, DIR, ID).unwrap(), format!(r#"{{"operation":"{operation}",{route_only}"#));
    }
    assert_eq!(wire_tests::sweep_bytes(DIR).unwrap(), format!(r#"{{"operation":"ssh-master-sweep","ssh_master":{{"dir":"{DIR}"}}}}"#));
    // The answer never shows in debug output.
    assert!(!format!("{answers:?}").contains("456"));

    // Directories the driver would refuse are refused here first.
    for dir in ["tmp/dfm-x", "/", "/tmp/dfm x", "/tmp/../dfm", "/tmp//dfm", "/tmp/dfm-%h", &format!("/tmp/{}", "d".repeat(60))] {
        assert_eq!(wire_tests::sweep_bytes(dir), Err(driver::ProbeError::Rejected), "{dir}");
        assert_eq!(wire_tests::start_bytes(&route, dir, ID, &[]), Err(driver::ProbeError::Rejected), "{dir}");
    }
    for id in ["", "0123", &ID.to_uppercase(), &format!("{ID}0")] {
        assert_eq!(wire_tests::named_bytes(driver::ssh_master::STOP, &master.0.route, DIR, id), Err(driver::ProbeError::Rejected), "{id}");
    }
    // A route with a password hop whose password is missing, or with a master already bound, is not started.
    let missing = route.clone().without_ssh_passwords();
    assert_eq!(wire_tests::start_bytes(&missing, DIR, ID, &[]), Err(driver::ProbeError::Rejected));
    let bound = route.clone().with_ssh_master(master.clone()).unwrap();
    assert!(wire_tests::start_bytes(&bound, DIR, ID, &[]).is_ok(), "the master is never sent inside a start's source");
    // Hand-made shapes: an alias that is not the hop's, a hop twice, an answer for a hop that asks nothing, a malformed
    // digest, an answer OpenSSH cannot take, the same question twice, too many answers.
    let rejected = Err(driver::ProbeError::Rejected);
    assert_eq!(wire_tests::forged_start(&route, &[(0, "edge")], &[]), rejected);
    assert_eq!(wire_tests::forged_start(&route, &[(0, "outer"), (0, "outer")], &[]), rejected);
    assert_eq!(wire_tests::forged_start(&route, &[(0, "outer")], &[(1, DIGEST, "1")]), rejected);
    assert_eq!(wire_tests::forged_start(&route, &[(0, "outer")], &[(0, &DIGEST[1..], "1")]), rejected);
    assert_eq!(wire_tests::forged_start(&route, &[(0, "outer")], &[(0, DIGEST, "1\n2")]), rejected);
    assert_eq!(wire_tests::forged_start(&route, &[(0, "outer")], &[(0, DIGEST, "")]), rejected);
    assert_eq!(wire_tests::forged_start(&route, &[(0, "outer")], &[(0, DIGEST, "1"), (0, DIGEST, "2")]), rejected);
    let digests: Vec<String> = (0..9).map(|index| format!("{index:064x}")).collect();
    let many: Vec<(u8, &str, &str)> = digests.iter().map(|digest| (0, digest.as_str(), "1")).collect();
    assert_eq!(wire_tests::forged_start(&route, &[(0, "outer")], &many), rejected);
    assert!(wire_tests::forged_start(&route, &[(0, "outer")], &many[..8]).is_ok());
    // An answer is taken only as OpenSSH can send it.
    let question = wire_tests::question(0, DIGEST);
    assert!(Answer::new(&question, String::new()).is_none() && Answer::new(&question, "a\rb".into()).is_none());
    assert!(Answer::new(&question, "x".repeat(1025)).is_none());
}

/// Replies as the driver writes them, and the ones the app refuses: another id, a question that does not match the
/// issue or names a hop that asks nothing, text the driver would have cleaned.
#[test]
fn master_replies_are_read_strictly() {
    let interactive = [0, 2];
    let start = |reply: &str| wire_tests::start_reply(reply, ID, &interactive);
    assert_eq!(start(&format!(r#"{{"ssh_master":{{"id":"{ID}","live":true}}}}"#)), Ok(None));
    let question = format!(
        r#"{{"ssh_master":{{"id":"{ID}","live":false}},"ssh_question":{{"hop":2,"client":"me@edge","server_text":"Verification code:","digest":"{DIGEST}"}},"ssh_issue":{{"code":"ssh_interactive_required","hop":2}},"error":"The SSH server asked a question."}}"#
    );
    assert_eq!(start(&question), Ok(Some(Question { hop: 2, client: "me@edge".into(), server_text: "Verification code:".into(), digest: DIGEST.into() })));
    assert_eq!(
        start(&format!(r#"{{"ssh_master":{{"id":"{ID}","live":false}},"ssh_issue":{{"code":"ssh_auth_rejected","hop":2}},"error":"x"}}"#)),
        Err(driver::ProbeError::Ssh(driver::SshIssue::AuthRejected { hop: 2 }))
    );
    assert_eq!(
        start(&format!(r#"{{"ssh_master":{{"id":"{ID}","live":false}},"ssh_issue":{{"code":"connection_failed"}},"error":"x"}}"#)),
        Err(driver::ProbeError::Ssh(driver::SshIssue::ConnectionFailed))
    );
    assert_eq!(start(r#"{"ssh_issue":{"code":"client_unavailable"},"error":"x"}"#), Err(driver::ProbeError::Ssh(driver::SshIssue::ClientUnavailable)));
    assert_eq!(start(r#"{"error":"Invalid database request."}"#), Err(driver::ProbeError::Rejected));
    // A question for a hop the app did not mark is the stage 1 refusal, without a question to show.
    assert_eq!(
        start(&format!(r#"{{"ssh_master":{{"id":"{ID}","live":false}},"ssh_issue":{{"code":"ssh_interactive_required","hop":1}},"error":"x"}}"#)),
        Err(driver::ProbeError::Ssh(driver::SshIssue::InteractiveRequired { hop: 1 }))
    );
    let invalid = [
        format!(r#"{{"ssh_master":{{"id":"{}","live":true}}}}"#, "f".repeat(32)),
        format!(r#"{{"ssh_master":{{"id":"{ID}","live":false}}}}"#),
        format!(r#"{{"ssh_master":{{"id":"{ID}","live":true}},"extra":1}}"#),
        question.replace(r#""code":"ssh_interactive_required","hop":2"#, r#""code":"ssh_interactive_required","hop":0"#),
        question
            .replace(r#""hop":2,"client""#, r#""hop":1,"client""#)
            .replace(r#""ssh_interactive_required","hop":2"#, r#""ssh_interactive_required","hop":1"#),
        question.replace(DIGEST, &DIGEST.to_uppercase()),
        question.replace("Verification code:", "Code\\u001b[2J:"),
        question.replace("Verification code:", "Code\\u202e:"),
        question.replace("Verification code:", &"x".repeat(161)),
        question.replace("me@edge", ""),
        question.replace(r#""ssh_issue":{"code":"ssh_interactive_required","hop":2}"#, r#""ssh_issue":{"code":"connection_failed"}"#),
    ];
    for reply in invalid {
        assert_eq!(start(&reply), Err(driver::ProbeError::InvalidResponse), "{reply}");
    }
    assert_eq!(wire_tests::status_reply(&format!(r#"{{"ssh_master":{{"id":"{ID}","live":false}}}}"#), ID), Ok(false));
    assert_eq!(wire_tests::status_reply(&format!(r#"{{"ssh_master":{{"id":"{ID}","live":true}}}}"#), ID), Ok(true));
    assert_eq!(
        wire_tests::status_reply(r#"{"ssh_issue":{"code":"client_unavailable"},"error":"x"}"#, ID),
        Err(driver::ProbeError::Ssh(driver::SshIssue::ClientUnavailable))
    );
    assert_eq!(
        wire_tests::status_reply(&format!(r#"{{"ssh_master":{{"id":"{}","live":false}}}}"#, "e".repeat(32)), ID),
        Err(driver::ProbeError::InvalidResponse)
    );
    assert_eq!(wire_tests::sweep_reply(r#"{"ssh_master":{"swept":3}}"#), Ok(3));
    assert_eq!(wire_tests::sweep_reply(&format!(r#"{{"ssh_master":{{"id":"{ID}","swept":3}}}}"#)), Err(driver::ProbeError::InvalidResponse));
}

/// This instance's socket directory is one the driver takes (absolute, plain, short, owner-only 0700), its record
/// names it and stays locked while the instance lives.
#[cfg(unix)]
#[test]
fn instance_directories_pass_the_drivers_checks() {
    use std::os::unix::fs::MetadataExt;
    let state = tempfile::tempdir().unwrap();
    let records = state.path().join("ssh-masters");
    let made = instance::create(&records, instance::socket_parent()).unwrap();
    let cleanup = scopeguard(made.dir.clone());
    assert!(driver::ssh_master::valid_dir(&made.dir), "{}", made.dir);
    assert!(made.dir.starts_with("/tmp/dfm-") && made.dir.len() <= driver::ssh_master::DIR_LIMIT);
    let metadata = std::fs::symlink_metadata(&made.dir).unwrap();
    // SAFETY: geteuid only reads this process's credentials.
    assert!(metadata.is_dir() && metadata.mode() & 0o7777 == 0o700 && metadata.uid() == unsafe { libc::geteuid() });
    assert_eq!(std::fs::metadata(&records).unwrap().mode() & 0o777, 0o700);
    assert_eq!(std::fs::read_to_string(&made.record).unwrap(), made.dir);
    let other = std::fs::File::open(&made.record).unwrap();
    assert!(other.try_lock().is_err(), "the record is locked while the instance runs");
    drop(cleanup);
}

/// Removes a socket directory a test made under /tmp, whatever the test did.
#[cfg(unix)]
fn scopeguard(dir: String) -> impl Drop {
    struct Remove(String);
    impl Drop for Remove {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    Remove(dir)
}

/// At start, only instances that are gone are swept: a running instance's record is locked and its directory left
/// alone, this instance's own record is skipped, and a record naming a directory this app did not make has that
/// directory left alone and the record removed.
#[cfg(unix)]
#[test]
fn startup_sweep_targets_only_stale_instances() {
    let state = tempfile::tempdir().unwrap();
    let records = state.path().join("ssh-masters");
    let parent = std::path::Path::new("/tmp");
    let stale = instance::create(&records, parent).unwrap();
    let (stale_dir, stale_record) = (stale.dir.clone(), stale.record.clone());
    let _stale_cleanup = scopeguard(stale_dir.clone());
    drop(stale);
    let running = instance::create(&records, parent).unwrap();
    let _running_cleanup = scopeguard(running.dir.clone());
    let own = instance::create(&records, parent).unwrap();
    let _own_cleanup = scopeguard(own.dir.clone());
    let foreign = tempfile::Builder::new().prefix("not-ours-").tempdir_in(parent).unwrap();
    let foreign_record = records.join("0000000000000000.lock");
    std::fs::write(&foreign_record, foreign.path().to_str().unwrap()).unwrap();

    let calls = std::cell::RefCell::new(Vec::new());
    let swept = instance::sweep_stale(&records, &own.record, parent, |dir| {
        calls.borrow_mut().push(dir.to_owned());
        true
    });
    assert_eq!(swept, [stale_dir.clone()]);
    assert_eq!(calls.into_inner(), [stale_dir.clone()]);
    assert!(!std::path::Path::new(&stale_dir).exists() && !stale_record.exists(), "a swept instance leaves nothing");
    assert!(std::path::Path::new(&running.dir).is_dir() && running.record.exists());
    assert!(std::path::Path::new(&own.dir).is_dir() && own.record.exists());
    assert!(foreign.path().is_dir() && !foreign_record.exists());

    // A sweep that fails keeps the record, for the next start.
    let failing = instance::create(&records, parent).unwrap();
    let (failing_dir, failing_record) = (failing.dir.clone(), failing.record.clone());
    let _failing_cleanup = scopeguard(failing_dir.clone());
    drop(failing);
    assert!(instance::sweep_stale(&records, &own.record, parent, |_| false).is_empty());
    assert!(failing_record.exists() && std::path::Path::new(&failing_dir).is_dir());
}

/// The isolated fixture of the question flow test (see `question_flow_with_a_mock_driver`).
const FIXTURE: &str = "DATAFLECT_TEST_SSH_QUESTION_FIXTURE";
const QUESTION_TEST: &str = "workbench::database_glue::postgres::ssh_master::tests::question_flow_against_a_mock_driver";

/// The sign-in flow end to end, against a scripted driver beside a copy of this test binary: a question, the answer,
/// the connection through the master and the stop at disconnect; a wrong code, the same question again with the
/// refusal, then Escape (the dialog's cancel) and its stop; a cancel while a start runs and its stop; a master lost
/// during a run, the offer to sign in again and the new sign-in under the same id; and the stop handed off at quit.
#[cfg(unix)]
#[test]
fn question_flow_with_a_mock_driver() {
    use std::os::unix::fs::PermissionsExt;
    let executable = std::env::current_exe().unwrap();
    let fixture = tempfile::tempdir_in(executable.parent().unwrap()).unwrap();
    let staged = fixture.path().join("dataflect-tests");
    std::fs::copy(&executable, &staged).expect("stage isolated test beside mock driver");
    let companion = fixture.path().join("dataflect-database-driver");
    std::fs::write(
        &companion,
        format!(
            r#"#!/bin/sh
set -eu
[ "$#" -eq 2 ] && [ "$1" = '--native-protocol=32' ] || exit 1
fixture="${{0%/*}}"
printf 'dataflect-database-driver native-protocol=32\n'
request=$(/bin/cat)
log() {{ printf '%s\n' "$1" >> "$fixture/operations"; }}
id=$(printf '%s' "$request" | /usr/bin/sed -n 's/.*"ssh_master":{{"dir":"[^"]*","id":"\([0-9a-f]\{{32\}}\)".*/\1/p')
dir=$(printf '%s' "$request" | /usr/bin/sed -n 's/.*"ssh_master":{{"dir":"\([^"]*\)".*/\1/p')
case "$2" in
    ssh-master-start)
        # The socket directory must be the instance's own: a directory, owner-only.
        [ -d "$dir" ] && [ -n "$(/usr/bin/find "$dir" -maxdepth 0 -perm 700)" ] || {{ log 'bad dir'; exit 1; }}
        case "$request" in *'"password":"secret"'*) log 'database password sent'; exit 1 ;; esac
        printf '%s\n' "$id" >> "$fixture/ids"
        # A start that takes its time, for a cancel while it runs: the app must kill it and stop the masters.
        if [ -f "$fixture/slow" ]; then
            log 'start slow'
            i=0
            while [ -f "$fixture/slow" ] && [ "$i" -lt 1000 ]; do /bin/sleep 0.02; i=$((i + 1)); done
            log 'start not cancelled'
            exit 1
        fi
        case "$request" in
            *'"answers":[{{"hop":0,"prompt_digest":"{DIGEST}","answer":"123456"}}]'*)
                log 'start answered'
                printf '{{"ssh_master":{{"id":"%s","live":true}}}}\n' "$id"
                ;;
            *'"answer":'*)
                log 'start rejected'
                printf '{{"ssh_master":{{"id":"%s","live":false}},"ssh_issue":{{"code":"ssh_auth_rejected","hop":0}},"error":"The SSH server did not accept the password."}}\n' "$id"
                ;;
            *'"interactive":[{{"hop":0,"alias":"edge"}}]'*)
                log 'start question'
                printf '{{"ssh_master":{{"id":"%s","live":false}},"ssh_question":{{"hop":0,"client":"me@edge","server_text":"Verification code {{}}:","digest":"{DIGEST}"}},"ssh_issue":{{"code":"ssh_interactive_required","hop":0}},"error":"The SSH server asked a question."}}\n' "$id"
                ;;
            *) log 'start without interactive'; exit 1 ;;
        esac
        ;;
    ssh-master-stop)
        log "stop $id"
        printf '{{"ssh_master":{{"id":"%s","live":false}}}}\n' "$id"
        ;;
    verify-profile|objects)
        case "$request" in *'"ssh_master":{{"dir":"'*) ;; *) log "$2 without master"; exit 1 ;; esac
        if [ -f "$fixture/unavailable" ]; then
            log "$2 unavailable"
            printf '{{"ssh_issue":{{"code":"ssh_master_unavailable"}},"error":"The SSH connection that answered the server'"'"'s questions is closed."}}\n'
        elif [ "$2" = verify-profile ]; then
            log verified
            printf '{{"profile_verified":true}}\n'
        else
            log objects
            printf '{{"objects":[]}}\n'
        fi
        ;;
    *)
        # Other reads (the completion catalog) are not part of this flow; they still never run without the master.
        case "$request" in *'"ssh_master":{{"dir":"'*) ;; *) log "$2 without master"; exit 1 ;; esac
        printf '{{"error":"Invalid database request."}}\n'
        ;;
esac
"#
        ),
    )
    .unwrap();
    std::fs::set_permissions(&companion, std::fs::Permissions::from_mode(0o700)).unwrap();
    let output = std::process::Command::new(&staged)
        .args(["--exact", QUESTION_TEST, "--ignored", "--test-threads=1", "--nocapture"])
        .env(FIXTURE, fixture.path())
        .env("DATAFLECT_STATE_DIR", fixture.path().join("state"))
        .env("DATAFLECT_CONFIG_DIR", fixture.path().join("config"))
        .output()
        .expect("run isolated question flow test");
    let operations = std::fs::read_to_string(fixture.path().join("operations")).unwrap_or_default();
    // The instance's socket directory, named in the record under the isolated state directory.
    let record = std::fs::read_dir(fixture.path().join("state").join("ssh-masters")).ok().and_then(|mut entries| entries.next()).and_then(Result::ok);
    if let Some(dir) = record.and_then(|entry| std::fs::read_to_string(entry.path()).ok()) {
        let _ = std::fs::remove_dir_all(dir.trim());
    }
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "isolated question flow test failed ({})\n{}\n{}\n{operations}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let ids: Vec<String> = std::fs::read_to_string(fixture.path().join("ids")).unwrap().lines().map(str::to_owned).collect();
    // Four sign-ins (connect, wrong code then Escape, cancelled start, connect again), each under one id the app
    // chose; the sign-in again after the master was lost uses the last connection's id.
    let mut distinct = ids.clone();
    distinct.dedup();
    assert_eq!(distinct.len(), 4, "{ids:?}");
    let (first, second, third, fourth) = (&distinct[0], &distinct[1], &distinct[2], &distinct[3]);
    assert_eq!(
        operations,
        format!(
            "start question\nstart answered\nverified\nobjects\nstop {first}\n\
             start question\nstart rejected\nstart question\nstop {second}\n\
             start slow\nstop {third}\n\
             start question\nstart answered\nverified\nobjects\nobjects unavailable\n\
             start question\nstart answered\nobjects\n\
             stop {fourth}\n"
        )
    );
}

/// Polls the fixture's operations until `line` was logged, for stops the app runs in the background.
#[cfg(unix)]
fn wait_for_line(fixture: &std::path::Path, line: &str) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !std::fs::read_to_string(fixture.join("operations")).unwrap_or_default().lines().any(|logged| logged == line) {
        assert!(std::time::Instant::now() < deadline, "{line} was never logged");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[cfg(unix)]
#[gpui::test]
#[ignore = "run through the isolated question flow fixture"]
fn question_flow_against_a_mock_driver(cx: &mut gpui::TestAppContext) {
    use crate::workbench::{OpenDatabaseManager, Page};
    let fixture = PathBuf::from(std::env::var_os(FIXTURE).expect("isolated question flow fixture"));
    let _english = crate::i18n::LangGuard::set("en");
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1000.), px(780.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    let ca = "-----BEGIN CERTIFICATE-----\nQUJD\n-----END CERTIFICATE-----\n".to_owned();
    let endpoint = Endpoint::parse_for(Engine::Postgres, "reader@127.0.0.1:15432 app")
        .unwrap()
        .with_ssh_bastion(Some("edge"))
        .unwrap()
        .with_ssh_interactive_hops(&[0])
        .unwrap();
    // Each start runs in the background; wait for it as for any driver run.
    let settle = |cx: &mut gpui::VisualTestContext| {
        for _ in 0..200 {
            cx.run_until_parked();
            if page.read_with(cx, |page, _| page.postgres.work.is_none()) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("the driver run did not finish");
    };
    let connect = |cx: &mut gpui::VisualTestContext| {
        let (endpoint, ca) = (endpoint.clone(), ca.clone());
        page.update_in(cx, |page, window, cx| page.connect_postgres(endpoint, Some(ca), None, "secret".into(), window, cx));
        settle(cx);
    };
    let prompt = |cx: &mut gpui::VisualTestContext| {
        page.update_in(cx, |page, window, cx| page.postgres.active_picker().map(|picker| picker.read(cx).a11y_view(10, window)))
    };
    let answer = |cx: &mut gpui::VisualTestContext, text: &str| {
        let picker = page.read_with(cx, |page, _| page.postgres.active_picker().expect("the question").clone());
        picker.update(cx, |picker, cx| picker.set_query(text.to_owned(), cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("enter");
        settle(cx);
    };
    let connected = |cx: &mut gpui::VisualTestContext| page.read_with(cx, |page, _| page.postgres.session.is_some());

    // The question: hop and host from the driver, the server's text quoted as it sent it, a masked answer and Cancel.
    connect(cx);
    let view = prompt(cx).expect("the question dialog");
    assert_eq!(view.placeholder, "SSH sign-in for edge");
    let message = view.message.expect("the question is explained");
    for expected in ["edge (hop 1 of 1) asks, as me@edge:", "“Verification code {}:”", "comes from the server", "never stores it", "Escape to cancel"] {
        assert!(message.contains(expected), "{expected} in {message}");
    }
    assert_eq!(view.rows.into_iter().map(|(label, _)| label).collect::<Vec<_>>(), ["Send answer"]);
    // An empty answer is not sent.
    answer(cx, "");
    assert!(prompt(cx).is_some_and(|view| view.message.is_some_and(|message| message.contains("single line"))));
    answer(cx, "123456");
    assert!(connected(cx), "the answer signs in and the connection goes through the master");
    assert!(prompt(cx).is_none());
    // Disconnect: nothing uses the master any more, so it is stopped.
    page.update_in(cx, |page, window, cx| page.disconnect_postgres(window, cx));
    cx.run_until_parked();
    let ids = || std::fs::read_to_string(fixture.join("ids")).unwrap().lines().map(str::to_owned).collect::<Vec<_>>();
    wait_for_line(&fixture, &format!("stop {}", ids()[0]));

    // A wrong code: the server's question again, saying the answer was refused; Escape cancels and stops what was
    // started (the first hops' masters stay up between questions).
    connect(cx);
    answer(cx, "000000");
    let view = prompt(cx).expect("the question again");
    assert!(view.message.as_deref().is_some_and(|message| message.contains("did not accept the answer")), "{:?}", view.message);
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(prompt(cx).is_none() && !connected(cx));
    wait_for_line(&fixture, &format!("stop {}", ids().last().unwrap()));

    // A cancel while a start runs: the driver is killed, and the masters it may have started are stopped under the id
    // the app chose before sending anything.
    std::fs::write(fixture.join("slow"), "").unwrap();
    {
        let (endpoint, ca) = (endpoint.clone(), ca.clone());
        page.update_in(cx, |page, window, cx| page.connect_postgres(endpoint, Some(ca), None, "secret".into(), window, cx));
    }
    // The test executor runs the start inside `run_until_parked`, so the cancel comes from another thread once the
    // driver is under way, as the toolbar's Cancel would.
    let token = page.read_with(cx, |page, _| page.postgres.work.as_ref().expect("the start is queued").cancellation.clone());
    let canceller = {
        let fixture = fixture.clone();
        std::thread::spawn(move || {
            wait_for_line(&fixture, "start slow");
            token.cancel();
        })
    };
    settle(cx);
    canceller.join().unwrap();
    std::fs::remove_file(fixture.join("slow")).unwrap();
    assert!(prompt(cx).is_none() && !connected(cx));
    wait_for_line(&fixture, &format!("stop {}", ids().last().unwrap()));

    // Connected again; then the master goes away under a run. The connection is marked and offers to sign in again;
    // nothing connects without the master.
    connect(cx);
    answer(cx, "123456");
    assert!(connected(cx));
    let session_endpoint = page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().endpoint.clone());
    std::fs::write(fixture.join("unavailable"), "").unwrap();
    let catalog = driver::objects(session_endpoint.clone(), "secret".into(), Some(&ca), &QueryCancellation::default());
    assert_eq!(catalog.err(), Some(driver::ProbeError::Ssh(driver::SshIssue::MasterUnavailable)));
    // The run's own handler would show its error and redraw; this test ran it directly.
    page.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    assert!(page.read_with(cx, |page, _| page.postgres.ssh_reauth_needed()));
    assert!(cx.debug_bounds("postgres-ssh-reauth").is_some(), "the offer to sign in again is on screen");
    std::fs::remove_file(fixture.join("unavailable")).unwrap();
    page.update_in(cx, |page, window, cx| page.reauth_ssh_master(window, cx));
    settle(cx);
    answer(cx, "123456");
    assert!(!page.read_with(cx, |page, _| page.postgres.ssh_reauth_needed()));
    assert!(driver::objects(session_endpoint.clone(), "secret".into(), Some(&ca), &QueryCancellation::default()).is_ok());
    drop(session_endpoint);

    // Quit: the stop is handed to a driver that finishes it on its own.
    stop_all_for_quit();
    wait_for_line(&fixture, &format!("stop {}", ids().last().unwrap()));
}

/// The live fixture of the end-to-end test (see `masters_sign_in_against_a_live_sshd`).
const LIVE_FIXTURE: &str = "DATAFLECT_TEST_SSH_MASTER_LIVE";
const LIVE_TEST: &str = "workbench::database_glue::postgres::ssh_master::tests::masters_against_the_real_driver";
/// The fixed code of the test image's `pam_dataflect_code` server, and its question.
const LIVE_CODE: &str = "246810";

/// The app's master operations against the real driver and a real `sshd` that asks a one-time code
/// (`dataflect-test-sshd:2`, built with `docker build -t dataflect-test-sshd:2 crates/driver/tests/sshd`): the
/// question as the app reads it, a wrong code refused, the right one signing in, a normal run going through the
/// master, the stop, the run refused once the master is gone, and the startup sweep. Skipped without docker or the
/// image, unless `DATAFLECT_REQUIRE_TOOLS` is set. The app's own process environment names the client
/// configuration, so the requests run in a copy of this test binary beside the real driver.
#[cfg(unix)]
#[test]
fn masters_sign_in_against_a_live_sshd() {
    use std::process::{Command, Stdio};
    let docker = std::env::var_os("DATAFLECT_TEST_DOCKER").map_or_else(|| PathBuf::from("docker"), PathBuf::from);
    let ok = |args: &[&str]| Command::new(&docker).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|status| status.success());
    let image = std::env::var("DATAFLECT_TEST_SSHD_IMAGE").unwrap_or_else(|_| "dataflect-test-sshd:2".to_owned());
    if !ok(&["info", "--format", "{{.ServerVersion}}"]) || !ok(&["image", "inspect", &image]) {
        crate::test_sshd::skip_missing("docker,dataflect-test-sshd:2");
        return;
    }
    let executable = std::env::current_exe().unwrap();
    let driver = executable.parent().and_then(std::path::Path::parent).map(|dir| dir.join("dataflect-database-driver")).unwrap();
    if !driver.is_file() {
        crate::test_sshd::skip_missing("dataflect-database-driver (cargo build -p driver)");
        return;
    }
    let fixture = tempfile::tempdir_in(executable.parent().unwrap()).unwrap();
    std::fs::copy(&executable, fixture.path().join("dataflect-tests")).unwrap();
    std::fs::copy(&driver, fixture.path().join("dataflect-database-driver")).unwrap();
    let server = tempfile::tempdir().unwrap();
    let path = |name: &str| server.path().join(name).display().to_string();
    for key in ["host_key", "client_key"] {
        assert!(Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-C", "", "-f", &path(key)]).status().unwrap().success());
    }
    // A CA the driver can read (as the driver's own live tests make it), so a run gets past its TLS settings to the
    // SSH route.
    std::fs::write(path("ca.ext"), "basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\n").unwrap();
    let openssl = |args: &[&str]| {
        Command::new("openssl").current_dir(server.path()).args(args).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|status| status.success())
    };
    if !openssl(&["req", "-new", "-newkey", "rsa:2048", "-nodes", "-keyout", "ca.key", "-out", "ca.csr", "-subj", "/CN=Dataflect test ca"])
        || !openssl(&["x509", "-req", "-in", "ca.csr", "-signkey", "ca.key", "-out", "ca.pem", "-days", "2", "-extfile", "ca.ext"])
    {
        crate::test_sshd::skip_missing("openssl");
        return;
    }
    let script = format!(
        "#!/bin/sh\nset -e\nadduser -D -s /bin/sh dfcode\necho 'dfcode:Code-Hop-4' | chpasswd\n\
         install -m 600 /fixture/host_key /etc/ssh/fixture_host_key\n\
         printf 'auth required pam_dataflect_code.so code={LIVE_CODE}\\naccount required pam_permit.so\\nsession required pam_permit.so\\n' > /etc/pam.d/sshd-code\n\
         printf 'Port 2225\\nPidFile /run/code.pid\\nAllowUsers dfcode\\nUsePAM yes\\nPAMServiceName sshd-code\\nPasswordAuthentication no\\nKbdInteractiveAuthentication yes\\nHostKey /etc/ssh/fixture_host_key\\nPubkeyAuthentication yes\\nAllowTcpForwarding yes\\nPermitTTY no\\nPerSourcePenalties no\\nMaxAuthTries 10\\nLogLevel VERBOSE\\n' > /etc/ssh/code_config\n\
         /usr/sbin/sshd.pam -f /etc/ssh/code_config -E /fixture/code.log\ntouch /fixture/ready\nexec sleep 600\n"
    );
    std::fs::write(path("start.sh"), script).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path("start.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::set_permissions(server.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
    }
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let name = format!("dataflect-app-sshd-test-{}-{port}", std::process::id());
    struct Container(PathBuf, String);
    impl Drop for Container {
        fn drop(&mut self) {
            let _ = std::process::Command::new(&self.0)
                .args(["rm", "-f", &self.1])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }
    let mount = format!("{}:/fixture", server.path().display());
    let publish = format!("127.0.0.1:{port}:2225");
    assert!(ok(&["run", "-d", "--rm", "--name", &name, "-v", &mount, "-p", &publish, &image, "/fixture/start.sh"]), "the sshd container did not start");
    let _container = Container(docker.clone(), name);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    while !server.path().join("ready").exists() || std::net::TcpStream::connect(("127.0.0.1", port)).is_err() {
        assert!(std::time::Instant::now() < deadline, "the sshd container did not get ready");
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    std::thread::sleep(std::time::Duration::from_millis(500));
    let host_key = std::fs::read_to_string(path("host_key.pub")).unwrap();
    std::fs::write(path("known_hosts"), format!("[127.0.0.1]:{port} {host_key}")).unwrap();
    // A key the server does not know: public keys are tried and refused, then the server's question.
    std::fs::write(
        path("ssh_config"),
        format!(
            "Host code\n  HostName 127.0.0.1\n  Port {port}\n  User dfcode\n  IdentityFile {}\n  IdentitiesOnly yes\n  UserKnownHostsFile {}\n  GlobalKnownHostsFile /dev/null\n",
            path("client_key"),
            path("known_hosts")
        ),
    )
    .unwrap();
    let output = Command::new(fixture.path().join("dataflect-tests"))
        .args(["--exact", LIVE_TEST, "--ignored", "--test-threads=1", "--nocapture"])
        .env(LIVE_FIXTURE, server.path())
        .env("DATAFLECT_SSH_CONFIG", path("ssh_config"))
        .env("DATAFLECT_STATE_DIR", fixture.path().join("state"))
        .env("DATAFLECT_CONFIG_DIR", fixture.path().join("config"))
        .output()
        .expect("run the live master test");
    // The instance's socket directory: the master left at quit must be stopped by the driver the quit handler started,
    // after the app process ended. Its OpenSSH client names the directory in its control path.
    let record = std::fs::read_dir(fixture.path().join("state").join("ssh-masters")).ok().and_then(|mut entries| entries.next()).and_then(Result::ok);
    let socket_dir = record.and_then(|entry| std::fs::read_to_string(entry.path()).ok()).map(|dir| dir.trim().to_owned());
    let clients = |dir: &str| {
        let listing =
            Command::new("ps").args(["-axo", "command="]).output().map(|output| String::from_utf8_lossy(&output.stdout).into_owned()).unwrap_or_default();
        listing.lines().filter(|line| line.contains(dir) && line.contains("ssh")).count()
    };
    let mut quit_stopped = None;
    if let Some(dir) = &socket_dir {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while clients(dir) > 0 && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        quit_stopped = Some(clients(dir) == 0);
        let _ = std::fs::remove_dir_all(dir);
    }
    let log = std::fs::read_to_string(path("code.log")).unwrap_or_default();
    assert!(
        output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
        "live master test failed ({})\n{}\n{}\n{log}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(quit_stopped, Some(true), "the master left at quit still runs");
    // One refused code and three sign-ins on the server (the connection's master, the one left for the sweep and the
    // one stopped at quit): the runs through the master signed in nowhere.
    assert_eq!(log.matches("Accepted keyboard-interactive").count(), 3, "{log}");
    assert_eq!(log.matches("Disconnected from user dfcode").count(), 3, "{log}");
    assert_eq!(log.matches("PAM: Authentication failure").count(), 1, "{log}");
}

#[cfg(unix)]
#[test]
#[ignore = "run through the live master fixture"]
fn masters_against_the_real_driver() {
    let fixture = PathBuf::from(std::env::var_os(LIVE_FIXTURE).expect("the live master fixture"));
    let none = QueryCancellation::default();
    let ca = std::fs::read_to_string(fixture.join("ca.pem")).unwrap();
    let ca = ca.as_str();
    let endpoint = Endpoint::parse_for(Engine::Postgres, "reader@127.0.0.1:1 app")
        .unwrap()
        .with_ssh_bastion(Some("code"))
        .unwrap()
        .with_ssh_interactive_hops(&[0])
        .unwrap();
    let master = Master::new(&endpoint).expect("this instance's socket directory");
    master.starting();
    let (dir, id) = (master.dir().to_owned(), master.id().to_owned());
    // The question, as the app reads it.
    let question = driver::ssh_master::start(&endpoint, &dir, &id, &[], &none).unwrap().expect("the server's question");
    assert_eq!((question.hop, question.client.as_str(), question.server_text.as_str()), (0, "dfcode@127.0.0.1", "One-time code:"));
    // A wrong code is refused; the question comes again; the right code signs in.
    let wrong = Answer::new(&question, "000000".into()).unwrap();
    assert_eq!(driver::ssh_master::start(&endpoint, &dir, &id, &[wrong], &none), Err(driver::ProbeError::Ssh(driver::SshIssue::AuthRejected { hop: 0 })));
    let again = driver::ssh_master::start(&endpoint, &dir, &id, &[], &none).unwrap().expect("the question again");
    assert_eq!(again, question, "the same question, the same digest");
    let right = Answer::new(&again, LIVE_CODE.into()).unwrap();
    assert_eq!(driver::ssh_master::start(&endpoint, &dir, &id, &[right], &none), Ok(None));
    assert_eq!(driver::ssh_master::check(&master.0.route, &dir, &id, &none), Ok(true));
    // A normal run goes through the master: whatever the database says (nothing listens), never that it is gone.
    let bound = endpoint.clone().with_ssh_master(master.clone()).unwrap();
    let through = driver::verify(bound.clone(), "secret".into(), Some(ca), &none);
    // (The outer test counts the server's sign-ins: this run added none.)
    assert!(through.as_ref().is_err_and(|error| !matches!(error, driver::ProbeError::Ssh(driver::SshIssue::MasterUnavailable))), "{through:?}");
    assert!(!master.lost());
    // Stopped: nothing runs, and a run says the master is gone and marks the connection, without signing in.
    assert_eq!(driver::ssh_master::stop(&master.0.route, &dir, &id), Ok(false));
    assert_eq!(driver::ssh_master::check(&master.0.route, &dir, &id, &none), Ok(false));
    assert_eq!(driver::verify(bound.clone(), "secret".into(), Some(ca), &none), Err(driver::ProbeError::Ssh(driver::SshIssue::MasterUnavailable)));
    assert!(master.lost());
    // The export stream has no typed error reply: the app checks the master after the failure and says the same.
    master.signed_in();
    let mut written = Vec::new();
    let export = driver::export(bound, "secret".into(), Some(ca), driver::ExportSource::Query("select 1"), database::ExportFormat::Csv, &mut written, &none);
    assert_eq!(export, Err(driver::ProbeError::Ssh(driver::SshIssue::MasterUnavailable)));
    assert!(master.lost() && written.is_empty());
    // A master left running by an instance that is gone is swept at the next start.
    let left = Master::new(&endpoint).unwrap();
    let question = driver::ssh_master::start(&endpoint, left.dir(), left.id(), &[], &none).unwrap().expect("the question");
    let code = Answer::new(&question, LIVE_CODE.into()).unwrap();
    assert_eq!(driver::ssh_master::start(&endpoint, left.dir(), left.id(), &[code], &none), Ok(None));
    assert_eq!(driver::ssh_master::sweep(left.dir()), Ok(1));
    assert_eq!(driver::ssh_master::check(&left.0.route, left.dir(), left.id(), &none), Ok(false));
    // A master still running at quit: the quit handler hands its stop to a driver and this process ends at once. The
    // outer test waits for its OpenSSH client to go.
    let open = Master::new(&endpoint).unwrap();
    open.starting();
    let question = driver::ssh_master::start(&endpoint, open.dir(), open.id(), &[], &none).unwrap().expect("the question");
    let code = Answer::new(&question, LIVE_CODE.into()).unwrap();
    assert_eq!(driver::ssh_master::start(&endpoint, open.dir(), open.id(), &[code], &none), Ok(None));
    assert_eq!(driver::ssh_master::check(&open.0.route, open.dir(), open.id(), &none), Ok(true));
    super::stop_all_for_quit();
    // The stop owed was paid at quit, so the handle going sends no second one.
    assert!(!open.0.owed.load(Ordering::SeqCst));
}
