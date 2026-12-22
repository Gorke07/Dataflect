use super::*;

#[test]
fn script_progress_accepts_only_an_exact_initial_marker() {
    for (payload, expected) in [
        (b"DATAFLECT_SQL_SCRIPT_STARTED\nignored diagnostics".as_slice(), true),
        (b"DATAFLECT_SQL_SCRIPT_STARTED".as_slice(), false),
        (b"diagnostics\nDATAFLECT_SQL_SCRIPT_STARTED\n".as_slice(), false),
        (b"".as_slice(), false),
    ] {
        let (send, mut receive) = oneshot::channel();
        let mut stream = io::Cursor::new(payload);
        read_script_progress(&mut stream, send);
        assert_eq!(receive.try_recv().is_ok(), expected);
        assert_eq!(stream.position(), payload.len() as u64);
    }
}

pub(super) fn endpoint() -> Endpoint {
    Endpoint::parse_for(Engine::Postgres, "db_reader@database.example:5432 inventory").unwrap()
}

#[test]
fn database_policy_receipt_is_explicit_and_fail_closed() {
    let valid = serde_json::to_vec(&serde_json::json!({"policy_denied":true,"error":DENIED_MESSAGE})).unwrap();
    assert!(is_policy_denied(&valid));
    assert!(is_policy_denied(br#"{"policy_denied":true}"#));
    for invalid in [
        br#"{"error":"This database write is disabled by the managed database policy."}"#.as_slice(),
        br#"{"policy_denied":false}"#,
        br#"{"policy_denied":true,"error":"sensitive error"}"#,
        br#"{"policy_denied":true,"change_outcome_unknown":true}"#,
        br#"{"policy_denied":true,"policy_denied":true}"#,
        br#"{"policy_denied":true}{"rows":2}"#,
    ] {
        assert!(!is_policy_denied(invalid));
    }
}

#[test]
fn ssh_bastion_scope_persists_without_changing_database_identity() {
    let direct = endpoint();
    let legacy = serde_json::to_value(&direct).unwrap();
    assert!(legacy.get("ssh_bastion").is_none());
    assert_eq!(serde_json::from_value::<Endpoint>(legacy).unwrap(), direct);
    let routed = direct.clone().with_ssh_bastion(Some("team-Bastion_1.office")).unwrap();
    assert_ne!(routed, direct);
    assert_eq!(routed.address(), direct.address());
    assert!(routed.validated());
    let persisted = serde_json::to_value(&routed).unwrap();
    assert_eq!(persisted["ssh_bastion"], "team-Bastion_1.office");
    assert_eq!(serde_json::from_value::<Endpoint>(persisted.clone()).unwrap(), routed);

    let request = serde_json::to_value(Request::new("verify-profile", &routed, "fixture", None, None)).unwrap();
    assert_eq!(request["source"]["ssh_bastion"], "team-Bastion_1.office");
    assert_eq!(request["source"]["host"], "database.example");
    assert_eq!(request["source"]["port"], 5432);
    assert_eq!(routed.with_ssh_bastion(None), Some(direct.clone()));

    for invalid in ["", "-oBad", "ssh://host", "user@server", "alias:22", "native?.org", "local alias", "ümlaut", "alias\n", &"z".repeat(129)] {
        assert!(direct.clone().with_ssh_bastion(Some(invalid)).is_none());
        let mut invalid_profile = persisted.clone();
        invalid_profile["ssh_bastion"] = serde_json::Value::String(invalid.to_owned());
        assert!(serde_json::from_value::<Endpoint>(invalid_profile).is_err());
    }
    assert!(direct.with_ssh_bastion(Some(&"z".repeat(128))).is_some());
}

/// Pinned before jump hosts existed: the saved endpoint and the request the driver gets, byte for byte, for a direct
/// and a bastion route.
#[test]
fn routes_keep_their_saved_and_wire_bytes() {
    let direct = endpoint();
    let routed = direct.clone().with_ssh_bastion(Some("edge")).unwrap();
    assert_eq!(
        serde_json::to_string(&direct).unwrap(),
        r#"{"engine":"postgres","user":"db_reader","host":"database.example","port":5432,"database":"inventory"}"#
    );
    assert_eq!(
        serde_json::to_string(&routed).unwrap(),
        r#"{"engine":"postgres","user":"db_reader","host":"database.example","port":5432,"database":"inventory","ssh_bastion":"edge"}"#
    );
    let wire = |endpoint: &Endpoint| serde_json::to_string(&Request::new("query", endpoint, "secret", Some("CA"), None)).unwrap();
    assert_eq!(
        wire(&direct),
        r#"{"operation":"query","source":{"engine":"postgres","host":"database.example","port":5432,"database":"inventory","user":"db_reader","password":"secret","read_only":true,"ca_certificate_pem":"CA"}}"#
    );
    assert_eq!(
        wire(&routed),
        r#"{"operation":"query","source":{"engine":"postgres","host":"database.example","port":5432,"database":"inventory","user":"db_reader","password":"secret","read_only":true,"ca_certificate_pem":"CA","ssh_bastion":"edge"}}"#
    );
}

fn jumps(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

/// Jump hosts belong to a bastion route: they need a bastion, go with it, are saved only when there are any and are
/// checked on load as the driver checks them.
#[test]
fn jump_hosts_persist_with_their_bastion() {
    let direct = endpoint();
    assert!(direct.clone().with_ssh_jumps(&jumps(&["outer"])).is_none(), "jump hosts need a bastion");
    let routed = direct.clone().with_ssh_bastion(Some("edge")).unwrap();
    let chain = routed.clone().with_ssh_jumps(&jumps(&["outer", "inner"])).unwrap();
    assert!(chain.validated());
    assert_ne!(chain, routed);
    assert_ne!(chain, routed.clone().with_ssh_jumps(&jumps(&["inner", "outer"])).unwrap());
    assert_eq!(chain.clone().with_ssh_jumps(&[]), Some(routed.clone()));
    // Another bastion keeps the chain; going direct drops it.
    assert_eq!(chain.clone().with_ssh_bastion(Some("other")).unwrap().ssh_jumps(), jumps(&["outer", "inner"]));
    assert_eq!(chain.clone().with_ssh_bastion(None), Some(direct.clone()));
    assert!(routed.clone().with_ssh_jumps(&jumps(&["a", "a", "a"])).is_some(), "a repeated alias is allowed");
    for invalid in [jumps(&["a", "b", "c", "d"]), jumps(&[""]), jumps(&["-o"]), jumps(&["user@host"])] {
        assert!(routed.clone().with_ssh_jumps(&invalid).is_none(), "{invalid:?}");
    }
    let saved = serde_json::to_value(&chain).unwrap();
    assert_eq!(saved["ssh_jumps"], serde_json::json!(["outer", "inner"]));
    assert_eq!(serde_json::from_value::<Endpoint>(saved.clone()).unwrap(), chain);
    for invalid in
        [serde_json::json!([]), serde_json::json!(null), serde_json::json!(["-o"]), serde_json::json!(["a", "b", "c", "d"]), serde_json::json!("outer")]
    {
        let mut broken = saved.clone();
        broken["ssh_jumps"] = invalid.clone();
        assert!(serde_json::from_value::<Endpoint>(broken).is_err(), "{invalid}");
    }
    // A file edited to name jump hosts without a bastion loads, but is no valid profile.
    let mut unrouted = saved;
    unrouted.as_object_mut().unwrap().remove("ssh_bastion");
    assert!(!serde_json::from_value::<Endpoint>(unrouted).unwrap().validated());
    // Never for SQL Server, which takes no SSH.
    let sqlserver = Endpoint::parse_for(Engine::SqlServer, "reader@db.example Fixture").unwrap();
    assert!(sqlserver.with_ssh_jumps(&jumps(&["outer"])).is_none());
}

/// The driver gets the chain right after the bastion, and only with one.
#[test]
fn jump_hosts_reach_the_driver_after_the_bastion() {
    let chain = endpoint().with_ssh_bastion(Some("edge")).unwrap().with_ssh_jumps(&jumps(&["outer", "inner"])).unwrap();
    let wire = serde_json::to_string(&Request::new("query", &chain, "secret", Some("CA"), None)).unwrap();
    assert_eq!(
        wire,
        r#"{"operation":"query","source":{"engine":"postgres","host":"database.example","port":5432,"database":"inventory","user":"db_reader","password":"secret","read_only":true,"ca_certificate_pem":"CA","ssh_bastion":"edge","ssh_jumps":["outer","inner"]}}"#
    );
    let forged = jumps(&["outer"]);
    let direct = endpoint();
    let mut unrouted = Request::new("query", &direct, "secret", None, None);
    unrouted.source.ssh_jumps = &forged;
    assert!(serde_json::to_vec(&unrouted).is_err(), "jump hosts without a bastion never reach the driver");
    let too_many = jumps(&["a", "b", "c", "d"]);
    let mut overlong = Request::new("query", &chain, "secret", None, None);
    overlong.source.ssh_jumps = &too_many;
    assert!(serde_json::to_vec(&overlong).is_err());
    // A chain refuses a TLS client certificate as a bastion does.
    assert!(Request::client_identity_verification(&chain, "secret", None, "cert", "key").is_err());
}

fn ssh_passwords(entries: &[(u8, &str)]) -> super::super::ssh_password::SshPasswords {
    super::super::ssh_password::SshPasswords::new(entries.iter().map(|(hop, password)| (*hop, (*password).to_owned())).collect()).unwrap()
}

/// Password hops are part of the saved route (which hops, never a password), only with a bastion and within its
/// hops; a changed route starts again with keys only; the passwords are runtime material that is never serialized,
/// compared or printed.
#[test]
fn ssh_password_hops_persist_without_passwords() {
    let routed = endpoint().with_ssh_bastion(Some("edge")).unwrap();
    let chain = routed.clone().with_ssh_jumps(&jumps(&["outer", "inner"])).unwrap();
    assert!(endpoint().with_ssh_password_hops(&[0]).is_none(), "password hops need a bastion");
    assert!(routed.clone().with_ssh_password_hops(&[1]).is_none(), "hop 1 is beyond a bastion alone");
    assert!(chain.clone().with_ssh_password_hops(&[2, 0]).is_none() && chain.clone().with_ssh_password_hops(&[3]).is_none());
    let marked = chain.clone().with_ssh_password_hops(&[0, 2]).unwrap();
    assert!(marked.validated());
    assert_ne!(marked, chain, "the sign-in method is part of the saved route");
    assert_eq!(marked.clone().with_ssh_password_hops(&[]), Some(chain.clone()));
    // Saved bytes: the hop numbers only, and nothing at all for a route without them.
    let with_passwords = marked.clone().with_ssh_passwords(ssh_passwords(&[(0, "outer-secret"), (2, "edge-secret")])).unwrap();
    let saved = serde_json::to_value(&with_passwords).unwrap();
    assert_eq!(saved["ssh_password_hops"], serde_json::json!([0, 2]));
    assert!(!saved.to_string().contains("secret\""), "{saved}");
    assert!(!serde_json::to_string(&with_passwords).unwrap().contains("outer-secret"));
    assert!(serde_json::to_value(&chain).unwrap().get("ssh_password_hops").is_none());
    let loaded: Endpoint = serde_json::from_value(saved.clone()).unwrap();
    assert_eq!(loaded, with_passwords, "runtime passwords take no part in equality");
    assert!(loaded.ssh_passwords().is_none());
    assert_eq!(loaded.missing_ssh_passwords(), [0, 2]);
    assert!(!format!("{with_passwords:?}").contains("outer-secret"));
    for invalid in [serde_json::json!([]), serde_json::json!([1, 1]), serde_json::json!([2, 1]), serde_json::json!([4]), serde_json::json!(null)] {
        let mut broken = saved.clone();
        broken["ssh_password_hops"] = invalid.clone();
        assert!(serde_json::from_value::<Endpoint>(broken).is_err(), "{invalid}");
    }
    // A file edited to name a hop past the route loads but is no valid profile.
    let mut beyond = saved.clone();
    beyond["ssh_password_hops"] = serde_json::json!([3]);
    assert!(!serde_json::from_value::<Endpoint>(beyond).unwrap().validated());
    // Another bastion or other jump hosts start again with keys only; the same route keeps its hops.
    assert!(with_passwords.clone().with_ssh_bastion(Some("other")).unwrap().ssh_password_hops().is_empty());
    assert!(with_passwords.clone().with_ssh_jumps(&jumps(&["outer"])).unwrap().ssh_password_hops().is_empty());
    let same = with_passwords.clone().with_ssh_bastion(Some("edge")).unwrap().with_ssh_jumps(&jumps(&["outer", "inner"])).unwrap();
    assert_eq!(same.ssh_password_hops(), [0, 2]);
    assert!(same.ssh_passwords().is_some());
    assert!(with_passwords.clone().with_ssh_bastion(None).unwrap().ssh_passwords().is_none());
    // Passwords only for password hops; a hop that goes back to keys drops its password.
    assert!(marked.clone().with_ssh_passwords(ssh_passwords(&[(1, "x")])).is_none());
    let partial = marked.clone().with_ssh_passwords(ssh_passwords(&[(2, "edge-secret")])).unwrap();
    assert_eq!(partial.missing_ssh_passwords(), [0]);
    let narrowed = with_passwords.clone().with_ssh_password_hops(&[2]).unwrap();
    assert_eq!((narrowed.ssh_passwords().unwrap().get(0), narrowed.ssh_passwords().unwrap().get(2)), (None, Some("edge-secret")));
    // Never for engines without SSH, and URL parsing never marks a hop.
    let sqlserver = Endpoint::parse_for(Engine::SqlServer, "reader@db.example Fixture").unwrap();
    assert!(sqlserver.with_ssh_password_hops(&[0]).is_none());
    assert!(Endpoint::parse("db_reader@database.example:5432 inventory").unwrap().ssh_password_hops().is_empty());
}

/// The driver gets each password hop's number, alias and password right after the route, only when there are
/// any; a route with a password hop but no password attached never reaches the driver.
#[test]
fn ssh_passwords_reach_the_driver_only_inside_the_request() {
    let chain = endpoint().with_ssh_bastion(Some("edge")).unwrap().with_ssh_jumps(&jumps(&["outer", "inner"])).unwrap();
    let keys = serde_json::to_string(&Request::new("query", &chain, "secret", Some("CA"), None)).unwrap();
    assert!(!keys.contains("ssh_auth"), "a key-only route keeps its bytes: {keys}");
    let marked = chain.clone().with_ssh_password_hops(&[0, 2]).unwrap();
    let with_passwords = marked.clone().with_ssh_passwords(ssh_passwords(&[(0, "outer \"pw\""), (2, "edge-pw")])).unwrap();
    let request = Request::new("query", &with_passwords, "secret", Some("CA"), None);
    assert_eq!(request.validate_wire(), Ok(()));
    assert_eq!(
        serde_json::to_string(&request).unwrap(),
        r#"{"operation":"query","source":{"engine":"postgres","host":"database.example","port":5432,"database":"inventory","user":"db_reader","password":"secret","read_only":true,"ca_certificate_pem":"CA","ssh_bastion":"edge","ssh_jumps":["outer","inner"],"ssh_auth":[{"hop":0,"alias":"outer","password":"outer \"pw\""},{"hop":2,"alias":"edge","password":"edge-pw"}]}}"#
    );
    assert!(!format!("{:?}", request.source.ssh_auth).contains("edge-pw"));
    // A bastion alone, hop 0.
    let alone = endpoint().with_ssh_bastion(Some("edge")).unwrap().with_ssh_password_hops(&[0]).unwrap();
    let alone = alone.with_ssh_passwords(ssh_passwords(&[(0, "p")])).unwrap();
    let wire = serde_json::to_string(&Request::new("verify-profile", &alone, "secret", None, None)).unwrap();
    assert!(wire.ends_with(r#""ssh_bastion":"edge","ssh_auth":[{"hop":0,"alias":"edge","password":"p"}]}}"#), "{wire}");
    // Missing passwords: never sent.
    for endpoint in [marked.clone(), marked.clone().with_ssh_passwords(ssh_passwords(&[(2, "edge-pw")])).unwrap()] {
        let request = Request::new("query", &endpoint, "secret", None, None);
        assert_eq!(request.validate_wire(), Err(ProbeError::Rejected));
        assert!(serde_json::to_vec(&request).is_err());
    }
    // Forged: passwords without a bastion.
    let direct = endpoint();
    let mut forged = Request::new("query", &direct, "secret", None, None);
    forged.source.ssh_auth = vec![SshAuth { hop: 0, alias: "edge", password: "p" }];
    assert!(serde_json::to_vec(&forged).is_err());
}

#[test]
fn ssh_password_failures_name_their_hop() {
    let parse = |response: &[u8]| parse_response::<Verification>(response, PROBE_RESPONSE_BYTES).map(|receipt| receipt.profile_verified);
    assert_eq!(
        parse(br#"{"ssh_issue":{"code":"ssh_auth_rejected","hop":2},"error":"The SSH server did not accept the password."}"#),
        Err(ProbeError::Ssh(SshIssue::AuthRejected { hop: 2 }))
    );
    assert_eq!(parse(br#"{"ssh_issue":{"code":"ssh_interactive_required","hop":0}}"#), Err(ProbeError::Ssh(SshIssue::InteractiveRequired { hop: 0 })));
    for invalid in [
        br#"{"ssh_issue":{"code":"ssh_auth_rejected"}}"#.as_slice(),
        br#"{"ssh_issue":{"code":"ssh_auth_rejected","hop":4}}"#,
        br#"{"ssh_issue":{"code":"connection_failed","hop":0}}"#,
        br#"{"ssh_issue":{"code":"ssh_interactive_required","hop":-1}}"#,
    ] {
        assert_eq!(parse(invalid), Err(ProbeError::InvalidResponse), "{}", String::from_utf8_lossy(invalid));
    }
}

#[test]
fn ssh_bastion_failures_expose_only_stable_transport_codes() {
    let parse = |response: &[u8]| parse_response::<Verification>(response, PROBE_RESPONSE_BYTES).map(|receipt| receipt.profile_verified);
    assert_eq!(parse(br#"{"ssh_issue":{"code":"connection_failed"}}"#), Err(ProbeError::Ssh(SshIssue::ConnectionFailed)));
    assert_eq!(parse(br#"{"ssh_issue":{"code":"client_unavailable"}}"#), Err(ProbeError::Ssh(SshIssue::ClientUnavailable)));
    assert_eq!(parse(br#"{"ssh_issue":{"code":"tls_required"}}"#), Err(ProbeError::Ssh(SshIssue::TlsRequired)));
    assert_eq!(parse(br#"{"ssh_issue":{"code":"invalid_alias"}}"#), Err(ProbeError::Ssh(SshIssue::InvalidAlias)));
    assert_eq!(parse(br#"{"error":"sensitive legacy detail","ssh_issue":{"code":"connection_failed"}}"#), Err(ProbeError::Ssh(SshIssue::ConnectionFailed)));
    for invalid in [
        br#"{"ssh_issue":{"code":"not_a_supported_code"}}"#.as_slice(),
        br#"{"ssh_issue":{"code":"connection_failed","message":"secret"}}"#,
        br#"{"ssh_issue":{"code":"connection_failed"},"profile_verified":true}"#,
    ] {
        assert_eq!(parse(invalid), Err(ProbeError::InvalidResponse));
    }
}

/// The two host key issues arrive with their host key and nothing else, consistently: an unknown key with the key
/// to store, a changed one with the keys on file and never a key to store. Any other shape is an invalid reply.
#[test]
fn ssh_host_key_issues_carry_a_checked_host_key() {
    use super::super::ssh_host_keys::HostKeyIssue;
    let parse = |response: &str| parse_response::<Verification>(response.as_bytes(), PROBE_RESPONSE_BYTES).map(|receipt| receipt.profile_verified);
    let key = "AAAAC3NzaC1lZDI1NTE5AAAAIO4OcnAqun4qx3msCUJ1pjByGeslO4ijo9ZnDon13rEm";
    let fingerprint = "SHA256:OGOam+TDw2mki3BeKFQa1sHrBxCUAbtHOLXfdS6TMts";
    let base = format!(
        r#""hop":0,"alias":"edge","known_hosts_name":"[127.0.0.1]:2222","host":"127.0.0.1","port":2222,"key_type":"ssh-ed25519","fingerprint":"{fingerprint}""#
    );
    let known = r#""known":[{"key_type":"ssh-ed25519","fingerprint":"SHA256:+ywXa3oBY84WrohjUzAU1JR9QuZ6Jv8hFO8FaKQosuk","file":"/home/me/.ssh/known_hosts"}]"#;
    let reply =
        |code: &str, host_key: &str| format!(r#"{{"ssh_issue":{{"code":"{code}","host_key":{{{host_key}}}}},"error":"An SSH host key is not trusted yet."}}"#);
    let unknown = parse(&reply("host_key_unknown", &format!(r#"{base},"key":"{key}""#)));
    assert!(matches!(unknown, Err(ProbeError::SshHostKey(HostKeyIssue::Unknown(_)))), "{unknown:?}");
    let changed = parse(&reply("host_key_changed", &format!("{base},{known}")));
    assert!(matches!(changed, Err(ProbeError::SshHostKey(HostKeyIssue::Changed(_)))), "{changed:?}");
    for invalid in [
        reply("host_key_unknown", &base),
        reply("host_key_unknown", &format!("{base},{known}")),
        reply("host_key_unknown", &format!(r#"{base},"key":"{key}",{known}"#)),
        reply("host_key_changed", &format!(r#"{base},"key":"{key}""#)),
        reply("host_key_changed", &format!(r#"{base},"key":"{key}",{known}"#)),
        reply("host_key_unknown", &format!(r#"{base},"key":"{key}","extra":1"#)),
        reply("connection_failed", &format!(r#"{base},"key":"{key}""#)),
        reply("host_key_unknown", &format!(r#"{},"key":"{key}""#, base.replace(fingerprint, "SHA256:+ywXa3oBY84WrohjUzAU1JR9QuZ6Jv8hFO8FaKQosuk"))),
        r#"{"ssh_issue":{"code":"host_key_unknown"}}"#.to_owned(),
        r#"{"ssh_issue":{"code":"host_key_changed"}}"#.to_owned(),
    ] {
        assert_eq!(parse(&invalid), Err(ProbeError::InvalidResponse), "{invalid}");
    }
}

#[test]
fn accepts_only_a_bounded_verification_receipt_and_discards_server_errors() {
    let parse = |bytes: &[u8]| parse_response::<Verification>(bytes, PROBE_RESPONSE_BYTES).map(|value| value.profile_verified);
    assert_eq!(parse(br#"{"profile_verified":true}"#), Ok(true));
    let error = parse(br#"{"error":"untrusted detail"}"#).unwrap_err();
    assert_eq!(error, ProbeError::Rejected);
    assert!(!error.to_string().contains("untrusted detail"));
    for invalid in
        ["{}", "{\"profile_verified\":true,\"error\":\"unexpected\"}", "{\"profile_verified\":true,\"error\":null}", "{\"profile_verified\":true} {}"]
    {
        assert_eq!(parse(invalid.as_bytes()), Err(ProbeError::InvalidResponse));
    }
    let too_large = format!("{{\"profile_verified\":true}}{}", " ".repeat(PROBE_RESPONSE_BYTES as usize));
    assert_eq!(parse(too_large.as_bytes()), Err(ProbeError::InvalidResponse));
}

#[test]
fn accepts_only_closed_native_read_failure_codes_and_envelopes() {
    let parse = |bytes: &[u8]| parse_response::<Verification>(bytes, PROBE_RESPONSE_BYTES).map(|receipt| receipt.profile_verified);
    for (code, expected) in [
        ("authentication_failed", ProbeError::ReadIssue(ReadIssue::AuthenticationFailed)),
        ("permission_denied", ProbeError::ReadIssue(ReadIssue::PermissionDenied)),
        ("tls_failed", ProbeError::ReadIssue(ReadIssue::TlsFailed)),
        ("connection_failed", ProbeError::ReadIssue(ReadIssue::ConnectionFailed)),
        ("syntax_error", ProbeError::ReadIssue(ReadIssue::SyntaxError)),
        ("cancelled", ProbeError::Cancelled),
        ("timeout", ProbeError::TimedOut),
        ("failed", ProbeError::ReadIssue(ReadIssue::Failed)),
        ("engine_mismatch", ProbeError::ReadIssue(ReadIssue::EngineMismatch)),
        ("unsupported_server_version", ProbeError::ReadIssue(ReadIssue::UnsupportedServerVersion)),
        ("transaction_retry", ProbeError::ReadIssue(ReadIssue::TransactionRetry)),
        ("not_clickhouse", ProbeError::ReadIssue(ReadIssue::NotClickHouse)),
        ("unsupported_clickhouse_version", ProbeError::ReadIssue(ReadIssue::UnsupportedClickHouseVersion)),
        ("not_duckdb", ProbeError::ReadIssue(ReadIssue::NotDuckDb)),
        ("unsupported_duckdb_storage", ProbeError::ReadIssue(ReadIssue::UnsupportedDuckDbStorage)),
        ("duckdb_file_locked", ProbeError::ReadIssue(ReadIssue::DuckDbFileLocked)),
        ("file_unavailable", ProbeError::ReadIssue(ReadIssue::FileUnavailable)),
    ] {
        let receipt = format!(r#"{{"native_read_issue":{{"code":"{code}"}}}}"#);
        assert_eq!(parse(receipt.as_bytes()), Err(expected));
    }
    for invalid in [
        r#"{"native_read_issue":{"code":"something_new"}}"#,
        r#"{"native_read_issue":{"code":"permission_denied","message":"fixture secret"}}"#,
        r#"{"native_read_issue":{"code":"permission_denied"},"error":"fixture secret"}"#,
        r#"{"native_read_issue":{"code":"permission_denied"},"profile_verified":true}"#,
    ] {
        assert_eq!(parse(invalid.as_bytes()), Err(ProbeError::InvalidResponse));
    }
}

#[test]
fn recognizes_the_companions_query_timeout_without_exposing_server_errors() {
    let parse = |bytes: &[u8]| parse_response::<SqlPreviewReply>(bytes, GRID_RESPONSE_BYTES).err();
    assert_eq!(parse(br#"{"error":"The SQL preview reached its time limit."}"#), Some(ProbeError::TimedOut));
    assert_eq!(parse(br#"{"error":"private server detail"}"#), Some(ProbeError::Rejected));
}

#[test]
fn sends_only_verified_read_only_probe_credentials_over_stdin() {
    let mut request = Vec::new();
    send_request(&mut request, &Request::new("verify-profile", &endpoint(), "fixture-pass\"word", None, None)).unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&request).unwrap(),
        serde_json::json!({"operation":"verify-profile", "source":{"engine":"postgres", "host":"database.example", "port":5432,
            "database":"inventory", "user":"db_reader", "password":"fixture-pass\"word", "read_only":true}}),
    );
}

#[test]
fn mysql_session_time_zone_is_sent_only_when_set_on_mysql() {
    let original = Endpoint::parse_for(Engine::Mysql, "db_reader@database.example:3306 inventory").unwrap();
    let mut legacy = Vec::new();
    send_request(&mut legacy, &Request::new("verify-profile", &original, "fixture", None, None)).unwrap();
    assert_eq!(
        legacy.as_slice(),
        br#"{"operation":"verify-profile","source":{"engine":"mysql","host":"database.example","port":3306,"database":"inventory","user":"db_reader","password":"fixture","read_only":true}}"#,
    );

    let configured = original.with_mysql_session_time_zone(Some("+05:30")).unwrap();
    let mut changed = Vec::new();
    send_request(&mut changed, &Request::new("verify-profile", &configured, "fixture", None, None)).unwrap();
    let mut expected: serde_json::Value = serde_json::from_slice(&legacy).unwrap();
    expected["source"]["mysql_session_time_zone"] = serde_json::json!("+05:30");
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&changed).unwrap(), expected);

    let postgres = endpoint();
    let mut invalid = Request::new("verify-profile", &postgres, "fixture", None, None);
    invalid.source.mysql_session_time_zone = Some("+05:30");
    assert_eq!(send_request(Vec::new(), &invalid), Err(ProbeError::Rejected));
    assert!(serde_json::to_value(&invalid.source).is_err());
}

#[test]
fn client_identity_preflight_sends_the_explicit_pair_in_read_only_verification() {
    let endpoint = endpoint();
    let cert = "fixture certificate chain\n";
    let key = "fixture private key\r\n";
    let probe = Request::client_identity_verification(&endpoint, "fixture password", Some("fixture CA"), cert, key).unwrap();
    let mut encoded = Vec::new();
    send_request(&mut encoded, &probe).unwrap();
    let wire: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(
        wire,
        serde_json::json!({"operation":"verify-profile","source":{
            "engine":"postgres", "host":"database.example", "port":5432, "database":"inventory", "user":"db_reader",
            "password":"fixture password", "read_only":true, "ca_certificate_pem":"fixture CA",
            "client_certificate_pem":cert, "client_private_key_pem":key,
        }}),
    );
}

#[test]
fn client_identity_requires_a_direct_route_and_bounded_pair() {
    let direct = endpoint();
    let ssh = direct.clone().with_ssh_bastion(Some("fixture-bastion")).unwrap();
    let exact_cert = "x".repeat(client_identity::MAX_CERTIFICATE_BYTES);
    let exact_key = "x".repeat(client_identity::MAX_PRIVATE_KEY_BYTES);
    let excess_cert = format!("{exact_cert}x");
    let excess_key = format!("{exact_key}x");
    assert!(Request::client_identity_verification(&direct, "", None, &exact_cert, &exact_key).is_ok());
    for (endpoint, cert, key) in [
        (&direct, "", &exact_key[..]),
        (&direct, &exact_cert[..], " \n"),
        (&direct, &excess_cert[..], &exact_key[..]),
        (&direct, &exact_cert[..], &excess_key[..]),
        (&direct, "certificate\0", &exact_key[..]),
        (&ssh, &exact_cert[..], &exact_key[..]),
    ] {
        assert!(matches!(Request::client_identity_verification(endpoint, "", None, cert, key), Err(ProbeError::Rejected)));
    }
}

#[test]
fn bound_client_identity_propagates_only_on_read_only_sources() {
    let endpoint = endpoint().with_client_identity(client_identity::Identity::new("cert".into(), "private fixture".into()).unwrap()).unwrap();
    let mut query = Request::new("query", &endpoint, "", None, None);
    let wire = serde_json::to_value(&query).unwrap();
    assert_eq!(wire["source"]["client_certificate_pem"], "cert");
    assert_eq!(wire["source"]["client_private_key_pem"], "private fixture");
    assert!(wire["source"].get("client_identity_digest").is_none());
    query.source.read_only = false;
    assert!(serde_json::to_vec(&query).is_err());
    assert_eq!(
        run_with_driver_tracked(Path::new("never-dispatched"), query, &QueryCancellation::default(), PROBE_TIMEOUT, PROBE_RESPONSE_BYTES),
        Err(DriverRunError::BeforeRequest(ProbeError::Rejected)),
    );
}

#[test]
fn unhydrated_client_identity_rejects_all_source_serialization() {
    #[derive(Serialize)]
    struct Nested<'a> {
        source: Source<'a>,
    }

    let endpoint =
        endpoint().with_client_identity(client_identity::Identity::new("cert".into(), "private fixture".into()).unwrap()).unwrap().without_client_identity();
    let query = Request::new("query", &endpoint, "", None, None);
    assert_eq!(send_request(Vec::new(), &query), Err(ProbeError::Rejected));
    assert!(serde_json::to_vec(&Nested { source: query.source }).is_err());
    assert!(serde_json::to_vec(&Request::new("native-postgres-backup", &endpoint, "", None, None)).is_err());
    assert!(matches!(Request::client_identity_verification(&endpoint, "", None, "different cert", "different key"), Err(ProbeError::Rejected)));
}

#[test]
fn mysql_browse_stays_read_only_and_views_cannot_be_edited() {
    let endpoint = Endpoint { engine: Engine::Mysql, port: 3306, ..endpoint() };
    let table = RemoteRelation { schema: "inventory".into(), name: "items".into(), kind: "table".into() };
    let pg_view = RemoteRelation { kind: "materialized view".into(), ..table.clone() };
    assert!(valid_relation(Engine::Mysql, &table));
    assert!(!valid_relation(Engine::Mysql, &pg_view));
    let request = Request::new("open-object", &endpoint, "fixture-only", Some("fixture CA"), Some(&table));
    assert_eq!(
        serde_json::to_value(request).unwrap(),
        serde_json::json!({"operation":"open-object", "source":{
        "engine":"mysql", "host":"database.example", "port":3306, "user":"db_reader", "database":"inventory",
        "password":"fixture-only", "ca_certificate_pem":"fixture CA", "read_only":true }, "object":table})
    );
    let token = QueryCancellation::default();
    let draft = EditDraft::insert(Default::default()).unwrap();
    assert!(matches!(plan_update(endpoint, String::new(), None, WriteEnvironment::Development, &pg_view, vec![draft], &token), Err(ProbeError::Rejected)));
}

#[test]
fn catalog_preserves_exact_identity_and_open_request_uses_provided_ca() {
    let parse = |bytes: &[u8]| parse_response::<CatalogReply>(bytes, CATALOG_RESPONSE_BYTES).and_then(|reply| reply.into_catalog(Engine::Postgres));
    assert!(parse(b"{}").unwrap().relations.is_empty());
    assert!(matches!(parse(br#"{"more_objects":true}"#), Err(ProbeError::InvalidResponse)));
    let catalog = parse(br#"{"objects":[{"schema":"Odd.Schema","name":"Orders \"Q","kind":"materialized view"}]}"#).unwrap();
    assert!(!catalog.more);
    let relation = &catalog.relations[0];
    let mut encoded = Vec::new();
    send_request(&mut encoded, &Request::new("open-object", &endpoint(), "fixture-only", Some("fixture CA"), Some(relation))).unwrap();
    let request: serde_json::Value = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(request["source"]["ca_certificate_pem"], "fixture CA");
    assert_eq!(request["source"]["read_only"], true);
    assert_eq!(request["object"], serde_json::json!({"schema":"Odd.Schema","name":"Orders \"Q","kind":"materialized view"}));
    assert!(request["source"].get("local_plaintext").is_none());
}

#[test]
fn grid_requires_consistent_shape_and_preserves_cached_value_boundaries() {
    let parse = |json: &str| parse_response::<GridReply>(json.as_bytes(), GRID_RESPONSE_BYTES).and_then(|reply| reply.grid.into_preview(PAGE_ROWS, false));
    let preview = parse(r#"{"grid":{"columns":["a","b","c"],"rows":[[{"kind":"null","text":""},{"kind":"blob","text":"00ff"},{"kind":"truncated","text":"more……"}]],"more_rows":false,"hidden_columns":0}}"#).unwrap();
    assert_eq!(preview.rows, [vec![Cell::Null, Cell::Blob { prefix: vec![0, 255], length: 2 }, Cell::Text { value: "more…".into(), complete: false }]]);
    assert!(matches!(parse(r#"{"grid":{"columns":["a"],"rows":[[]],"more_rows":false,"hidden_columns":0}}"#), Err(ProbeError::InvalidResponse)));
}

#[test]
fn sql_preview_distinguishes_byte_clipping_from_a_malformed_plan() {
    let json = br#"{"grid":{"columns":["a"],"rows":[[{"kind":"text","text":"one"}]],"more_rows":true,"hidden_columns":0},"query_elapsed_ms":0}"#;
    let SqlOutcome::Preview(query) = parse_response::<SqlPreviewReply>(json, GRID_RESPONSE_BYTES).unwrap().into_outcome(false, false).unwrap() else {
        panic!("expected query grid")
    };
    assert!(query.more_rows);
    assert_eq!(query.rows.len(), 1);
    let plan = parse_response::<SqlPreviewReply>(json, GRID_RESPONSE_BYTES).unwrap().into_outcome(true, false);
    assert_eq!(plan, Err(ProbeError::InvalidResponse));
    let reply = parse_response::<SqlPreviewReply>(br#"{"required_parameters":["item"]}"#, GRID_RESPONSE_BYTES).unwrap();
    assert_eq!(reply.into_outcome(false, false), Ok(SqlOutcome::Parameters(vec!["item".into()])));
    for json in [br#"{"required_parameters":["item","item"]}"#.as_slice(), br#"{"required_parameters":["9item"]}"#, br#"{"required_parameters":[]}"#] {
        let reply = parse_response::<SqlPreviewReply>(json, GRID_RESPONSE_BYTES).unwrap();
        assert_eq!(reply.into_outcome(false, false), Err(ProbeError::InvalidResponse));
    }
    let reply = parse_response::<SqlPreviewReply>(br#"{"required_parameters":["item"]}"#, GRID_RESPONSE_BYTES).unwrap();
    assert_eq!(reply.into_outcome(false, true), Err(ProbeError::InvalidResponse));
    assert_eq!(serde_json::to_value(Parameter::Text("")).unwrap(), serde_json::json!({"kind":"text","text":""}));
    assert_eq!(serde_json::to_value(Parameter::Null).unwrap(), serde_json::json!({"kind":"null"}));
}

#[test]
fn completion_catalog_preserves_search_path_and_rejects_duplicate_tables() {
    let parse = |json: &[u8]| parse_response::<SqlCatalogReply>(json, GRID_RESPONSE_BYTES).and_then(|reply| reply.sql_catalog.validate(Engine::Postgres));
    let catalog = parse(br#"{"sql_catalog":{"tables":[{"schema":"One","name":"Items","columns":["Lot"],"unqualified_visible":true},{"schema":"Two","name":"Items","columns":["Id"]}],"truncated":false}}"#).unwrap();
    assert!(!catalog.truncated);
    assert_eq!(catalog.tables[0].columns, ["Lot"]);
    assert!(catalog.tables[0].unqualified_visible);
    assert!(!catalog.tables[1].unqualified_visible);
    let duplicate =
        br#"{"sql_catalog":{"tables":[{"schema":"One","name":"Items","columns":["Lot"]},{"schema":"One","name":"Items","columns":["Id"]}],"truncated":false}}"#;
    assert!(matches!(parse(duplicate), Err(ProbeError::InvalidResponse)));
}

#[cfg(unix)]
#[test]
fn forced_driver_termination_closes_descendant_pipes() {
    use std::io::{BufRead, BufReader};
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let driver = directory.path().join("group-fixture");
    std::fs::write(&driver, "#!/bin/sh\ntrap '' TERM\n/bin/sleep 5 &\nprintf 'ready\\n'\nwait\n").unwrap();
    std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut child = spawn_driver(&driver, "verify-profile", None, false).unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    assert_eq!(line, "ready\n");
    let started = Instant::now();
    force_terminate(&mut child);
    assert_eq!(output.read_line(&mut line).unwrap(), 0);
    assert!(started.elapsed() < Duration::from_secs(2), "a descendant held the driver's pipe open");
}

#[cfg(unix)]
#[test]
fn child_probe_obeys_deadline_and_cancellation() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let driver = directory.path().join("probe-fixture");
    std::fs::write(&driver, "#!/bin/sh\nprintf 'dataflect-database-driver native-protocol=32\\n'\nwhile :; do :; done\n").unwrap();
    std::fs::set_permissions(&driver, std::fs::Permissions::from_mode(0o700)).unwrap();
    let endpoint = endpoint();
    let request = || Request::new("verify-profile", &endpoint, "fixture-only", None, None);
    assert_eq!(run_with_driver(&driver, request(), &QueryCancellation::default(), Duration::from_millis(500), PROBE_RESPONSE_BYTES), Err(ProbeError::TimedOut),);
    let cancellation = QueryCancellation::default();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            std::thread::sleep(Duration::from_millis(20));
            cancellation.cancel();
        });
        assert_eq!(run_with_driver(&driver, request(), &cancellation, Duration::from_secs(2), PROBE_RESPONSE_BYTES), Err(ProbeError::Cancelled));
    });
}

#[test]
fn hypertable_pages_send_the_cursor_of_the_page_asked_for() {
    let parse = |json: &str| parse_response::<GridReply>(json.as_bytes(), GRID_RESPONSE_BYTES).unwrap();
    let rows = vec![r#"[{"kind":"text","text":"x"},{"kind":"text","text":"1"}]"#; PAGE_ROWS].join(",");
    let reply = parse(&format!(
        r#"{{"grid":{{"columns":["ts","v"],"rows":[{rows}],"more_rows":true,"hidden_columns":0}},
            "time_order":{{"column":"ts","next":{{"time":"2026-01-01 11:00:00+00","skip":4}}}}}}"#
    ));
    let preview = reply.grid.into_preview(PAGE_ROWS, false).unwrap();
    let first = BrowseRequest::default();
    let order = checked_time_order(Engine::Postgres, &first, &preview, reply.time_order).unwrap().unwrap();
    let first = BrowseRequest { time_order: Some(order), ..first };
    assert_eq!(first.time_column(), Some("ts"));
    assert_eq!(serde_json::to_value(&first).unwrap(), serde_json::json!({"filters": [], "sorts": [], "page": 0}));

    // The next page carries the cursor the first page's reply gave; going back drops it again.
    let second = first.next_page();
    assert_eq!(
        serde_json::to_value(&second).unwrap(),
        serde_json::json!({"filters": [], "sorts": [], "page": 1, "after": {"time": "2026-01-01 11:00:00+00", "skip": 4}})
    );
    assert_eq!(second.time_column(), None, "known again once the reply comes");
    let third = BrowseRequest { time_order: Some(TimeOrder { column: "ts".into(), next: None }), ..second.clone() }.next_page();
    assert_eq!(third.page, 2);
    assert!(serde_json::to_value(&third).unwrap().get("after").is_none(), "a page without a cursor uses its number");
    assert_eq!(serde_json::to_value(third.previous_page()).unwrap(), serde_json::to_value(&second).unwrap());
    assert_eq!(serde_json::to_value(second.previous_page()).unwrap(), serde_json::json!({"filters": [], "sorts": [], "page": 0}));

    // A request reset to page 0, as a new filter or sort does, sends no cursor even with the stack kept.
    let reset = BrowseRequest { page: 0, search: Some("a".into()), ..second.clone() };
    assert_eq!(serde_json::to_value(&reset).unwrap(), serde_json::json!({"filters": [], "sorts": [], "page": 0, "search": "a"}));
    // With a sort the time order no longer applies.
    let sorted = BrowseRequest { sorts: vec![BrowseSort { column: "v".into(), descending: false }], ..first.clone() };
    assert_eq!(sorted.time_column(), None);

    // A time order is refused from another engine, with sorts, or with a cursor and no more rows. A time column
    // past the shown columns is kept: the page still opens, without an arrow.
    let order = |next: bool| Some(TimeOrder { column: "ts".into(), next: next.then(|| TimeCursor { time: "x".into(), skip: 0 }) });
    assert!(checked_time_order(Engine::Mysql, &BrowseRequest::default(), &preview, order(true)).is_err());
    assert!(checked_time_order(Engine::Postgres, &sorted, &preview, order(true)).is_err());
    let hidden = Some(TimeOrder { column: "past_the_shown_columns".into(), next: Some(TimeCursor { time: "x".into(), skip: 1 }) });
    assert_eq!(checked_time_order(Engine::Postgres, &BrowseRequest::default(), &preview, hidden.clone()).unwrap(), hidden);
    let last = Preview { more_rows: false, ..preview.clone() };
    assert!(checked_time_order(Engine::Postgres, &BrowseRequest::default(), &last, order(true)).is_err());
    assert_eq!(checked_time_order(Engine::Postgres, &BrowseRequest::default(), &last, order(false)).unwrap(), order(false));
    assert!(
        parse_response::<GridReply>(
            br#"{"grid":{"columns":[],"rows":[],"more_rows":false,"hidden_columns":0},"time_order":{"column":"ts","extra":1}}"#,
            GRID_RESPONSE_BYTES
        )
        .is_err()
    );
}

#[test]
fn catalog_marks_timescale_relations_it_lists() {
    let _english = crate::i18n::LangGuard::set("en");
    let parse = |marks: &str, engine: Engine| {
        let json = format!(
            r#"{{"objects":[{{"schema":"public","name":"metrics","kind":"table"}},{{"schema":"public","name":"hourly","kind":"view"}},{{"schema":"public","name":"plain","kind":"table"}}],"timescale_objects":{marks}}}"#
        );
        parse_response::<CatalogReply>(json.as_bytes(), GRID_RESPONSE_BYTES).unwrap().into_catalog(engine)
    };
    let catalog = parse(
        r#"[{"schema":"public","name":"metrics","role":"hypertable"},{"schema":"public","name":"hourly","role":"continuous aggregate"}]"#,
        Engine::Postgres,
    )
    .unwrap();
    let labels: Vec<&str> = catalog.relations.iter().map(|relation| catalog.kind_label(relation)).collect();
    assert_eq!(labels, ["Hypertable", "Continuous aggregate", "Table"]);
    for refused in [
        r#"[{"schema":"public","name":"hourly","role":"hypertable"}]"#,
        r#"[{"schema":"public","name":"missing","role":"hypertable"}]"#,
        r#"[{"schema":"public","name":"metrics","role":"chunk"}]"#,
        r#"[{"schema":"public","name":"metrics","role":"hypertable"},{"schema":"public","name":"metrics","role":"hypertable"}]"#,
    ] {
        assert!(parse(refused, Engine::Postgres).is_err(), "{refused}");
    }
    assert!(parse(r#"[{"schema":"public","name":"metrics","role":"hypertable"}]"#, Engine::Mysql).is_err());
    assert!(parse("[]", Engine::Mysql).is_ok());
}

fn interactive_route() -> Endpoint {
    let chain = endpoint().with_ssh_bastion(Some("edge")).unwrap().with_ssh_jumps(&jumps(&["outer", "inner"])).unwrap();
    let marked = chain.with_ssh_password_hops(&[0]).unwrap().with_ssh_interactive_hops(&[0, 2]).unwrap();
    marked.with_ssh_passwords(ssh_passwords(&[(0, "outer-pw")])).unwrap()
}

const MASTER_DIR: &str = "/tmp/dfm-0123456789ab";
const MASTER_ID: &str = "0123456789abcdef0123456789abcdef";

/// A route with question hops runs only through its master: every request built from the endpoint names it right
/// after the route's passwords, and without one nothing is sent at all.
#[test]
fn normal_runs_carry_the_ssh_master() {
    let route = interactive_route();
    let request = Request::new("query", &route, "secret", Some("CA"), None);
    assert_eq!(request.validate_wire(), Err(ProbeError::Ssh(SshIssue::MasterUnavailable)), "never without the master");
    assert!(serde_json::to_vec(&request).is_err());
    let master = super::super::ssh_master::Master::for_test(MASTER_DIR, MASTER_ID, &route);
    let bound = route.clone().with_ssh_master(master.clone()).unwrap();
    assert_eq!(bound, route, "the master takes no part in equality");
    assert!(!format!("{bound:?}").contains(MASTER_ID), "the id stays out of debug output");
    let request = Request::new("query", &bound, "secret", Some("CA"), None);
    assert_eq!(request.validate_wire(), Ok(()));
    assert_eq!(
        serde_json::to_string(&request).unwrap(),
        format!(
            r#"{{"operation":"query","source":{{"engine":"postgres","host":"database.example","port":5432,"database":"inventory","user":"db_reader","password":"secret","read_only":true,"ca_certificate_pem":"CA","ssh_bastion":"edge","ssh_jumps":["outer","inner"],"ssh_auth":[{{"hop":0,"alias":"outer","password":"outer-pw"}}],"ssh_master":{{"dir":"{MASTER_DIR}","id":"{MASTER_ID}"}}}}}}"#
        )
    );
    // A master started for another route is never attached, and a key-only route keeps its bytes.
    let other = endpoint().with_ssh_bastion(Some("edge")).unwrap().with_ssh_interactive_hops(&[0]).unwrap();
    assert!(other.clone().with_ssh_master(master.clone()).is_none());
    assert!(endpoint().with_ssh_bastion(Some("edge")).unwrap().with_ssh_master(master).is_none(), "no question hops, no master");
    let keys = serde_json::to_string(&Request::new("query", &endpoint().with_ssh_bastion(Some("edge")).unwrap(), "secret", None, None)).unwrap();
    assert!(!keys.contains("ssh_master"), "{keys}");
}

/// Question hops are saved with the route (which hops, never an answer), need a bastion and hops of the route, and
/// go when the route changes; a master goes with them.
#[test]
fn ssh_interactive_hops_persist_with_the_route() {
    let route = interactive_route();
    let saved = serde_json::to_value(&route).unwrap();
    assert_eq!(saved["ssh_interactive_hops"], serde_json::json!([0, 2]));
    assert_eq!(saved["ssh_password_hops"], serde_json::json!([0]));
    let loaded: Endpoint = serde_json::from_value(saved.clone()).unwrap();
    assert_eq!(loaded, route);
    assert!(loaded.validated() && loaded.ssh_master().is_none());
    assert!(serde_json::to_value(endpoint()).unwrap().get("ssh_interactive_hops").is_none());
    for invalid in [serde_json::json!([]), serde_json::json!([2, 0]), serde_json::json!([4])] {
        let mut broken = saved.clone();
        broken["ssh_interactive_hops"] = invalid.clone();
        assert!(serde_json::from_value::<Endpoint>(broken).is_err(), "{invalid}");
    }
    assert!(endpoint().with_ssh_interactive_hops(&[0]).is_none(), "question hops need a bastion");
    assert!(endpoint().with_ssh_bastion(Some("edge")).unwrap().with_ssh_interactive_hops(&[1]).is_none());
    assert_ne!(route.clone().with_ssh_interactive_hops(&[2]).unwrap(), route, "the hops are part of the saved route");
    let master = super::super::ssh_master::Master::for_test(MASTER_DIR, MASTER_ID, &route);
    let bound = route.clone().with_ssh_master(master).unwrap();
    assert!(bound.clone().with_ssh_bastion(Some("other")).unwrap().ssh_interactive_hops().is_empty());
    assert!(bound.clone().with_ssh_bastion(Some("other")).unwrap().ssh_master().is_none());
    assert!(bound.clone().with_ssh_jumps(&jumps(&["outer"])).unwrap().ssh_master().is_none());
    assert!(bound.clone().with_ssh_interactive_hops(&[2]).unwrap().ssh_master().is_none(), "other hops, another sign-in");
    assert!(bound.clone().with_ssh_interactive_hops(&[0, 2]).unwrap().ssh_master().is_some());
    let sqlserver = Endpoint::parse_for(Engine::SqlServer, "reader@db.example Fixture").unwrap();
    assert!(sqlserver.with_ssh_interactive_hops(&[0]).is_none());
}

#[test]
fn ssh_master_unavailable_is_a_stable_code() {
    let parse = |response: &[u8]| parse_response::<Verification>(response, PROBE_RESPONSE_BYTES).map(|receipt| receipt.profile_verified);
    let reply = br#"{"ssh_issue":{"code":"ssh_master_unavailable"},"error":"The SSH connection that answered the server's questions is closed."}"#;
    assert_eq!(parse(reply), Err(ProbeError::Ssh(SshIssue::MasterUnavailable)));
    assert!(ssh_master::master_unavailable(reply));
    assert!(!ssh_master::master_unavailable(br#"{"ssh_issue":{"code":"connection_failed"}}"#));
    assert!(!ssh_master::master_unavailable(br#"{"profile_verified":true}"#));
    assert_eq!(parse(br#"{"ssh_issue":{"code":"ssh_master_unavailable","hop":0}}"#), Err(ProbeError::InvalidResponse));
}
