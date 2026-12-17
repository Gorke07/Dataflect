use serde::Deserialize;
use serde_json::json;

use super::super::Engine;
use super::*;

const INSTALLATION: &str = "0123456789abcdef0123456789abcdef";

fn event(previous: &wire::Head, id: &str) -> wire::Envelope {
    let event = serde_json::from_value(json!({
        "id": id,
        "operation": "sql_write",
        "outcome": "started",
        "engine": "postgres",
        "environment": "staging",
        "started_at_ms": 1_700_000_000_000u64,
    }))
    .unwrap();
    wire::Envelope::new(&previous.installation, previous.sequence + 1, &previous.digest, event).unwrap()
}

#[test]
fn remote_head_must_match_the_acknowledged_or_pending_prefix() {
    let initial = wire::Head::initial(INSTALLATION);
    let first = event(&initial, &"1".repeat(32));
    let second = event(&first.head(), &"2".repeat(32));
    let divergent = event(&first.head(), &"3".repeat(32));

    assert_eq!(checkpoint_advance(&initial, &[], &initial), Ok(false));
    assert_eq!(checkpoint_advance(&initial, &[first.clone(), second.clone()], &second.head()), Ok(true));
    assert_eq!(checkpoint_advance(&first.head(), std::slice::from_ref(&second), &initial), Err(Unavailable));
    assert_eq!(checkpoint_advance(&first.head(), &[], &second.head()), Err(Unavailable));
    assert_eq!(checkpoint_advance(&first.head(), std::slice::from_ref(&second), &divergent.head()), Err(Unavailable));
    assert_eq!(checkpoint_advance(&second.head(), &[], &divergent.head()), Err(Unavailable));
    assert_eq!(checkpoint_advance(&initial, &[first], &wire::Head::initial(&"0".repeat(32))), Err(Unavailable));
}

#[test]
fn native_client_delivers_to_a_tls_collector_and_rejects_divergence() {
    let Some(fixture_path) = std::env::var_os("DATAFLECT_TEST_AUDIT_RECEIVER_CONFIG") else { return };
    assert!(std::env::var_os("DATAFLECT_STATE_DIR").is_some(), "use disposable application state");
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Fixture {
        url: String,
        installation: String,
        ca_pem: String,
        token: String,
        head_before: u64,
        #[serde(default)]
        unavailable: bool,
        #[serde(default)]
        divergent: bool,
    }
    let fixture: Fixture = serde_json::from_slice(&std::fs::read(fixture_path).unwrap()).unwrap();
    let config = || Config::from_fixture(&fixture.url, &fixture.installation, &fixture.ca_pem, &fixture.token).unwrap();
    let endpoint = Endpoint::parse_for(Engine::Postgres, "fixture@localhost:5432 audit_test").unwrap();
    if !fixture.unavailable {
        assert_eq!(config().head().unwrap().sequence, fixture.head_before);
    }
    let start = start_required(config(), Operation::SqlWrite, &endpoint, Environment::Staging);
    if fixture.unavailable || fixture.divergent {
        assert!(matches!(start, Err(Unavailable)));
        if !fixture.unavailable {
            assert_eq!(config().head().unwrap().sequence, fixture.head_before);
        }
        return;
    }
    assert_eq!(config().head().unwrap().sequence, fixture.head_before + 1, "Started must be durable before writing");
    start.unwrap().finish(Outcome::Applied).unwrap();
    assert_eq!(config().head().unwrap().sequence, fixture.head_before + 2);
    assert!(audit::recent().unwrap().iter().any(|entry| entry.operation == Operation::SqlWrite && entry.outcome == Outcome::Applied));
}
