//! Tests without a server: each invocation must give the stdout and exit status the Go build gave (`tests/golden`).

mod common;

use common::same;

#[test]
fn capabilities_match() {
    let _replies = common::replies();
    same(&["--capabilities"], b"", true);
    same(&["--capabilities", "extra"], b"", true);
    same(&["--capabilities=1"], b"", true);
}

#[test]
fn malformed_invocations_match() {
    let _replies = common::replies();
    same(&[], b"", false);
    same(&["--native-protocol=31", "objects"], b"{}", false);
    same(&["--native-protocol=32", "Objects"], b"{}", false);
    same(&["--native-protocol=32", "objects", "extra"], b"{}", false);
}

#[test]
fn invalid_requests_match() {
    let _replies = common::replies();
    for operation in ["objects", "query", "verify-profile", "native-sql-write", "native-data-transfer", "native-import-preview"] {
        same(&["--native-protocol=32", operation], b"not json", false);
        same(&["--native-protocol=32", operation], b"{\"operation\":\"other\"}", false);
    }
}

#[test]
fn profile_checks_that_fail_before_connecting_match() {
    let _replies = common::replies();
    let source = r#""engine":"postgres","host":"db.example","port":5432,"database":"app","user":"u","password":"p","read_only":true"#;
    for edit in [
        // Incomplete settings and hosts that are not a single server.
        ("\"host\":\"db.example\"", "\"host\":\"\""),
        ("\"port\":5432", "\"port\":0"),
        ("\"user\":\"u\"", "\"user\":\"\""),
        ("\"host\":\"db.example\"", "\"host\":\"a,b\""),
        ("\"host\":\"db.example\"", "\"host\":\"db:5432\""),
        // A CA bundle that is not one.
        ("\"read_only\":true", "\"read_only\":true,\"ca_certificate_pem\":\"not pem\""),
        ("\"read_only\":true", "\"read_only\":true,\"ca_certificate_pem\":\"-----BEGIN CERTIFICATE-----\\nAAAA\\n-----END CERTIFICATE-----\""),
    ] {
        let request = format!(r#"{{"operation":"verify-profile","source":{{{}}}}}"#, source.replace(edit.0, edit.1));
        same(&["--native-protocol=32", "verify-profile"], request.as_bytes(), true);
    }
    // Go rejects an explicit null time zone as an invalid request; the Rust driver hands it over.
    let request = format!(r#"{{"operation":"verify-profile","source":{{{source},"mysql_session_time_zone":null}}}}"#);
    same(&["--native-protocol=32", "verify-profile"], request.as_bytes(), false);
}

/// A server that accepts the connection and never answers.
fn silent_server() -> (std::net::TcpListener, u16) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

fn profile_request(port: u16) -> Vec<u8> {
    format!(
        r#"{{"operation":"verify-profile","source":{{"engine":"postgres","host":"127.0.0.1","port":{port},"database":"app","user":"u","password":"p","read_only":true}}}}"#
    )
    .into_bytes()
}

/// The same reply within about the same time: a limit that differs by seconds is a different behaviour.
fn same_in_time(stdin: &[u8], sigterm_after: Option<std::time::Duration>) -> Option<common::Outcome> {
    let go = common::reference();
    let args = ["--native-protocol=32", "verify-profile"];
    let (want, go_time) = common::run_timed(&go, &args, stdin, false, sigterm_after, &[]);
    let (have, rust_time) = common::run_timed(&common::rust_driver(), &args, stdin, true, sigterm_after, &[]);
    assert_eq!(have, want, "the Rust driver differs from the Go reference");
    // The Go build gave up after 5 s, or stopped as the signal came.
    let go_time = common::go_time(go_time, Some(sigterm_after.unwrap_or(std::time::Duration::from_secs(5))));
    assert!(rust_time.abs_diff(go_time) < std::time::Duration::from_millis(1500), "Go took {go_time:?}, Rust {rust_time:?}");
    Some(want)
}

#[test]
fn a_server_that_never_answers_times_out_as_in_go() {
    let _replies = common::replies();
    let (_listener, port) = silent_server();
    if let Some(outcome) = same_in_time(&profile_request(port), None) {
        assert!(outcome.stdout.ends_with("{\"native_read_issue\":{\"code\":\"timeout\"}}\n"), "{outcome:?}");
    }
}

#[test]
fn sigterm_cancels_a_profile_check_as_in_go() {
    let _replies = common::replies();
    let (_listener, port) = silent_server();
    if let Some(outcome) = same_in_time(&profile_request(port), Some(std::time::Duration::from_millis(700))) {
        assert!(outcome.stdout.ends_with("{\"native_read_issue\":{\"code\":\"cancelled\"}}\n"), "{outcome:?}");
    }
}

#[test]
fn sigterm_cancels_a_mysql_profile_check_as_in_go() {
    let _replies = common::replies();
    let (_listener, port) = silent_server();
    let request = String::from_utf8(profile_request(port)).unwrap().replace("postgres", "mysql");
    let go = common::reference();
    let args = ["--native-protocol=32", "verify-profile"];
    let delay = Some(std::time::Duration::from_millis(700));
    let (want, go_time) = common::run_timed(&go, &args, request.as_bytes(), false, delay, &[]);
    let (have, rust_time) = common::run_timed(&common::rust_driver(), &args, request.as_bytes(), false, delay, &[]);
    assert_eq!(have, want);
    let go_time = common::go_time(go_time, delay);
    assert!(rust_time.abs_diff(go_time) < std::time::Duration::from_millis(1500), "Go took {go_time:?}, Rust {rust_time:?}");
}
