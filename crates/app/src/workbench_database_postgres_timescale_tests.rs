//! A TimescaleDB hypertable's newest-first pages, and the structure view of a hypertable and continuous aggregate,
//! against an isolated companion.

#![cfg(unix)]

use super::*;
use std::{fs, os::unix::fs::PermissionsExt as _, process::Command};

const FIXTURE: &str = "DATAFLECT_TEST_TIMESCALE_FIXTURE";
const TEST: &str = "workbench::database_glue::postgres::timescale_tests::timescale_structure_view";
const CA: &str = "-----BEGIN CERTIFICATE-----\nQUJD\n-----END CERTIFICATE-----\n";

const HYPERTABLE: &str = r#"{"structure":{"relation":{"schema":"public","name":"metrics","kind":"table"},
"columns":[{"name":"ts","data_type":"timestamp with time zone","nullable":false,"primary_key":0,"identity":false,"generated":false},
{"name":"device","data_type":"integer","nullable":true,"primary_key":0,"identity":false,"generated":false}],
"constraints":[],"indexes":[],"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false,
"timescale":{"kind":"hypertable","dimensions":[{"column":"ts","data_type":"timestamp with time zone","kind":"time","interval":"1 day"},
{"column":"device","data_type":"integer","kind":"space","partitions":4}],"chunks":12,"total_bytes":450560,"compression_enabled":true,
"compression":{"segment_by":"device","order_by":"ts DESC","compressed_chunks":6,"before_bytes":147456,"after_bytes":245760},
"jobs":[{"id":1000,"procedure":"_timescaledb_functions.policy_retention","schedule_interval":"1 day","scheduled":true,
"config":{"text":"{\"drop_after\": \"90 days\"}","truncated":false},"status":"Scheduled","last_run_status":"Success","failures":2}],
"jobs_truncated":false}}}"#;

const AGGREGATE: &str = r#"{"structure":{"relation":{"schema":"public","name":"metrics_hourly","kind":"view"},
"columns":[{"name":"bucket","data_type":"timestamp with time zone","nullable":true,"primary_key":0,"identity":false,"generated":false}],
"constraints":[],"indexes":[],"definition":{"text":" SELECT bucket FROM _timescaledb_internal._materialized_hypertable_2;","truncated":false},
"columns_truncated":false,"constraints_truncated":false,"indexes_truncated":false,
"timescale":{"kind":"continuous aggregate","source":{"schema":"public","name":"metrics","kind":"table"},"materialized_only":false,
"query":{"text":"SELECT public.time_bucket('01:00:00'::interval, ts) AS bucket FROM public.metrics GROUP BY 1","truncated":false},
"dimensions":[{"column":"bucket","data_type":"timestamp with time zone","kind":"time","interval":"10 days"}],"chunks":1,"compression_enabled":false,
"jobs":[],"jobs_truncated":false}}}"#;

#[test]
fn timescale_structure_shows_hypertable_and_continuous_aggregate_details() {
    let executable = std::env::current_exe().unwrap();
    let fixture = tempfile::tempdir_in(executable.parent().unwrap()).unwrap();
    let staged = fixture.path().join("app-tests");
    fs::copy(executable, &staged).expect("stage the test beside its isolated companion");
    fs::write(fixture.path().join("hypertable.json"), format!("{}\n", HYPERTABLE.replace('\n', ""))).unwrap();
    fs::write(fixture.path().join("aggregate.json"), format!("{}\n", AGGREGATE.replace('\n', ""))).unwrap();
    // The first page ends inside a run of equal times; the driver says where the next one starts.
    let row = |index: usize| format!(r#"[{{"kind":"text","text":"T{index}"}},{{"kind":"text","text":"{}"}}]"#, index % 4);
    let page = |rows: std::ops::Range<usize>, more: bool, order: &str| {
        let rows = rows.map(row).collect::<Vec<_>>().join(",");
        format!(r#"{{"grid":{{"columns":["ts","device"],"rows":[{rows}],"more_rows":{more},"hidden_columns":0}},"time_order":{order}}}"#) + "\n"
    };
    fs::write(fixture.path().join("page0.json"), page(0..50, true, r#"{"column":"ts","next":{"time":"T49","skip":4}}"#)).unwrap();
    fs::write(fixture.path().join("page1.json"), page(50..53, false, r#"{"column":"ts"}"#)).unwrap();
    let companion = fixture.path().join("dataflect-database-driver");
    fs::write(
        &companion,
        r#"#!/bin/sh
set -eu
[ "$#" -eq 2 ] && [ "$1" = '--native-protocol=32' ] || exit 1
printf 'dataflect-database-driver native-protocol=32\n'
request=$(/bin/cat)
directory=${0%/*}
case "$request" in *'"engine":"postgres"'*'"read_only":true'*) ;; *) exit 1 ;; esac
case "$2" in
  verify-profile) printf '{"profile_verified":true}\n' ;;
  objects) printf '{"objects":[{"schema":"public","name":"metrics","kind":"table"},{"schema":"public","name":"metrics_hourly","kind":"view"}],"more_objects":false,"timescale_objects":[{"schema":"public","name":"metrics","role":"hypertable"},{"schema":"public","name":"metrics_hourly","role":"continuous aggregate"}]}\n' ;;
  sql-catalog) printf '{"sql_catalog":{"tables":[],"truncated":false}}\n' ;;
  open-object)
    case "$request" in
      *'"name":"metrics","kind":"table"'*'"page":1,"after":{"time":"T49","skip":4}}'*) /bin/cat "$directory/page1.json" ;;
      *'"name":"metrics","kind":"table"'*'"browse"'*) exit 1 ;;
      *'"name":"metrics","kind":"table"'*) /bin/cat "$directory/page0.json" ;;
      *) printf '{"grid":{"columns":["ts"],"rows":[],"more_rows":false,"hidden_columns":0}}\n' ;;
    esac ;;
  relation-structure)
    case "$request" in
      *'"name":"metrics","kind":"table"'*) /bin/cat "$directory/hypertable.json" ;;
      *'"name":"metrics_hourly","kind":"view"'*) /bin/cat "$directory/aggregate.json" ;;
      *) exit 1 ;;
    esac ;;
  *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&companion, fs::Permissions::from_mode(0o700)).unwrap();
    let scope = fixture.path().canonicalize().unwrap();
    let output = Command::new(&staged)
        .args(["--exact", TEST, "--ignored", "--test-threads=1"])
        .env(FIXTURE, "1")
        .env("DATAFLECT_STATE_DIR", scope.join("state"))
        .env("DATAFLECT_CONFIG_DIR", scope.join("config"))
        .output()
        .unwrap();
    let report = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && report.lines().any(|line| line == format!("test {TEST} ... ok")),
        "TimescaleDB structure fixture failed\n{report}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[gpui::test]
#[ignore = "run through the isolated TimescaleDB fixture"]
fn timescale_structure_view(cx: &mut gpui::TestAppContext) {
    std::env::var(FIXTURE).expect("isolated TimescaleDB fixture");
    let _english = crate::i18n::LangGuard::set("en");
    let endpoint = Endpoint::parse_for(Engine::Postgres, "reader@127.0.0.1:15432 metrics_fixture").unwrap();
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    // Tall enough that the whole section is painted without scrolling.
    cx.simulate_resize(gpui::size(px(1280.), px(1600.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| page.connect_postgres(endpoint, Some(CA.into()), None, "fixture".into(), window, cx));
    cx.run_until_parked();
    let label = |workbench: &Entity<Workbench>, cx: &mut gpui::VisualTestContext, needle: &str| -> Option<String> {
        let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
        // Status notes carry their text as a value.
        tree.nodes.iter().filter_map(|(_, node)| node.label().or(node.value()).map(str::to_owned)).find(|label| label.contains(needle))
    };
    let open = |cx: &mut gpui::VisualTestContext, name: &str, kind: &str| {
        let relation = driver::RemoteRelation { schema: "public".into(), name: name.into(), kind: kind.into() };
        page.update_in(cx, |page, window, cx| page.open_postgres_relation(relation, window, cx));
        cx.run_until_parked();
        // Each relation opens in its own tab, on its data view.
        if !page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().structure_active()) {
            let bounds = cx.debug_bounds("postgres-structure-view").expect("structure toggle");
            cx.simulate_click(bounds.center(), gpui::Modifiers::none());
            cx.run_until_parked();
        }
        assert!(cx.debug_bounds("postgres-structure").is_some(), "the structure of {name} is painted");
    };

    // The hypertable's data reads newest first; Next sends the cursor the first page gave, Previous drops it.
    let relation = driver::RemoteRelation { schema: "public".into(), name: "metrics".into(), kind: "table".into() };
    page.update_in(cx, |page, window, cx| page.open_postgres_relation(relation, window, cx));
    cx.run_until_parked();
    let shown = |cx: &mut gpui::VisualTestContext| {
        page.read_with(cx, |page, _| {
            let session = page.postgres.session.as_ref().unwrap();
            let preview = session.data.preview.as_ref().expect("hypertable rows");
            (session.data.browse.request.page, preview.rows.len(), preview.rows[0][0].clone())
        })
    };
    let text = |value: &str| Cell::Text { value: value.into(), complete: true };
    assert_eq!(shown(cx), (0, 50, text("T0")));
    // The object tree marks the hypertable and the continuous aggregate.
    let labels = page.read_with(cx, |page, _| {
        let catalog = &page.postgres.session.as_ref().unwrap().catalog;
        catalog.relations.iter().map(|relation| catalog.kind_label(relation)).collect::<Vec<_>>()
    });
    assert_eq!(labels, ["Hypertable", "Continuous aggregate"]);
    // Expanded, the schema's rows carry those names as their descriptions.
    let schema = cx.debug_bounds("postgres-schema-0").expect("public schema group");
    cx.simulate_click(schema.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    let row = |label: &str| {
        tree.nodes
            .iter()
            .find(|(_, node)| node.role() == accesskit::Role::Button && node.label() == Some(label) && node.description().is_some())
            .and_then(|(_, node)| node.description().map(str::to_owned))
    };
    assert_eq!(row("public.metrics").as_deref(), Some("Hypertable"));
    assert_eq!(row("public.metrics_hourly").as_deref(), Some("Continuous aggregate"));
    let header = &tree.nodes.iter().find(|(_, node)| node.role() == accesskit::Role::ColumnHeader && node.label() == Some("ts")).expect("ts header").1;
    assert_eq!(header.description(), Some("Newest first · Sort by column"));
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    click(cx, "postgres-page-next");
    assert_eq!(shown(cx), (1, 3, text("T50")));
    assert!(page.read_with(cx, |page, _| page.postgres.notice.is_none()));
    click(cx, "postgres-page-previous");
    assert_eq!(shown(cx), (0, 50, text("T0")));

    open(cx, "metrics", "table");
    assert_eq!(label(&workbench, cx, "TimescaleDB").as_deref(), Some("TimescaleDB"));
    let overview = label(&workbench, cx, "Hypertable").expect("hypertable overview");
    assert_eq!(overview, "Hypertable · 12 chunks · 440.0 KB");
    assert_eq!(label(&workbench, cx, "chunk interval").unwrap(), "ts · Time · timestamp with time zone · chunk interval 1 day");
    assert_eq!(label(&workbench, cx, "partitions").unwrap(), "device · Space · integer · 4 partitions");
    assert_eq!(
        label(&workbench, cx, "Compression ·").unwrap(),
        "Compression · Enabled · 6 of 12 chunks compressed · 144.0 KB → 240.0 KB · Segment by: device\nOrder by: ts DESC"
    );
    assert_eq!(
        label(&workbench, cx, "Retention policy").unwrap(),
        "Retention policy · #1000 · Every 1 day · Scheduled · Last run Success · 2 failures · {\"drop_after\": \"90 days\"}"
    );

    open(cx, "metrics_hourly", "view");
    assert_eq!(label(&workbench, cx, "Continuous aggregate").unwrap(), "Continuous aggregate · 1 chunk · Real-time aggregation on · Reads public.metrics");
    assert!(label(&workbench, cx, "Query · As written").unwrap().contains("public.time_bucket"));
    assert!(label(&workbench, cx, "No policies or jobs.").is_some());
    assert!(label(&workbench, cx, "Compression · Not enabled").is_some());
}

const LIVE: &str = "DATAFLECT_TEST_TIMESCALE_LIVE";
const LIVE_TEST: &str = "workbench::database_glue::postgres::timescale_tests::timescale_real_driver_view";

/// The same views against a real TimescaleDB server through the real driver, without a window. Set
/// `DATAFLECT_TEST_TIMESCALE_LIVE` to `user@127.0.0.1:port database` for a TLS server whose CA is at
/// `DATAFLECT_TEST_TIMESCALE_CA`, whose password is `DATAFLECT_TEST_TIMESCALE_PASSWORD`, and whose `public.metrics`
/// hypertable and `public.metrics_hourly` continuous aggregate hold the rows `docs/design` describes. Without it the
/// test does nothing.
#[test]
fn timescale_views_read_a_real_server_through_the_real_driver() {
    let Ok(endpoint) = std::env::var(LIVE) else { return };
    let executable = std::env::current_exe().unwrap();
    let driver = executable.parent().unwrap().parent().unwrap().join("dataflect-database-driver");
    assert!(driver.is_file(), "build the driver first: cargo build -p driver");
    let fixture = tempfile::tempdir_in(executable.parent().unwrap()).unwrap();
    let staged = fixture.path().join("app-tests");
    fs::copy(&executable, &staged).unwrap();
    fs::copy(&driver, fixture.path().join("dataflect-database-driver")).unwrap();
    let scope = fixture.path().canonicalize().unwrap();
    let output = Command::new(&staged)
        .args(["--exact", LIVE_TEST, "--ignored", "--test-threads=1"])
        .env(LIVE, endpoint)
        .env("DATAFLECT_STATE_DIR", scope.join("state"))
        .env("DATAFLECT_CONFIG_DIR", scope.join("config"))
        .output()
        .unwrap();
    let report = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && report.lines().any(|line| line == format!("test {LIVE_TEST} ... ok")),
        "real-driver TimescaleDB run failed\n{report}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[gpui::test]
#[ignore = "run through timescale_views_read_a_real_server_through_the_real_driver"]
fn timescale_real_driver_view(cx: &mut gpui::TestAppContext) {
    let endpoint = Endpoint::parse_for(Engine::Postgres, &std::env::var(LIVE).expect("live endpoint")).unwrap();
    let ca = fs::read_to_string(std::env::var("DATAFLECT_TEST_TIMESCALE_CA").expect("CA path")).unwrap();
    let password = std::env::var("DATAFLECT_TEST_TIMESCALE_PASSWORD").expect("password");
    let _english = crate::i18n::LangGuard::set("en");
    let (workbench, cx) = crate::qa_workbench_tests::setup(cx);
    cx.simulate_resize(gpui::size(px(1280.), px(1600.)));
    workbench.update_in(cx, |_, window, cx| window.dispatch_action(Box::new(OpenDatabaseManager), cx));
    cx.run_until_parked();
    let page = workbench.read_with(cx, |workbench, _| match &workbench.tabs.page {
        Some(Page::Database(page)) => page.clone(),
        _ => panic!("Database Manager did not open"),
    });
    page.update_in(cx, |page, window, cx| page.connect_postgres(endpoint, Some(ca), None, password, window, cx));
    // The real driver answers on its own threads.
    let settle = |cx: &mut gpui::VisualTestContext, done: &dyn Fn(&mut gpui::VisualTestContext) -> bool| {
        for _ in 0..200 {
            cx.run_until_parked();
            if done(cx) {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!(
            "the driver did not answer: {:?}",
            page.read_with(cx, |page, _| format!("{:?}", page.postgres.notice.as_ref().map(|notice| notice.label().to_owned())))
        );
    };
    settle(cx, &|cx| page.read_with(cx, |page, _| page.postgres.session.as_ref().is_some_and(|session| !session.catalog.relations.is_empty())));

    // The tree names the hypertable and the continuous aggregate; chunks and internal schemas stay out.
    let names = page.read_with(cx, |page, _| {
        let catalog = &page.postgres.session.as_ref().unwrap().catalog;
        catalog.relations.iter().map(|relation| format!("{}.{} {}", relation.schema, relation.name, catalog.kind_label(relation))).collect::<Vec<_>>()
    });
    assert_eq!(names, ["public.metrics Hypertable", "public.metrics_hourly Continuous aggregate", "public.plain Table"]);
    let schema = cx.debug_bounds("postgres-schema-0").expect("public schema group");
    cx.simulate_click(schema.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    let row = |label: &str| {
        tree.nodes
            .iter()
            .find(|(_, node)| node.role() == accesskit::Role::Button && node.label() == Some(label) && node.description().is_some())
            .and_then(|(_, node)| node.description().map(str::to_owned))
    };
    assert_eq!(row("public.metrics").as_deref(), Some("Hypertable"));
    assert_eq!(row("public.metrics_hourly").as_deref(), Some("Continuous aggregate"));

    // Newest first, 50 rows a page, Next continues where the page ended and Previous comes back.
    let relation = driver::RemoteRelation { schema: "public".into(), name: "metrics".into(), kind: "table".into() };
    page.update_in(cx, |page, window, cx| page.open_postgres_relation(relation, window, cx));
    let shown = |cx: &mut gpui::VisualTestContext| {
        page.read_with(cx, |page, _| {
            let session = page.postgres.session.as_ref()?;
            let preview = session.data.preview.as_ref()?;
            let first = match &preview.rows.first()?[0] {
                Cell::Text { value, .. } => value.to_string(),
                other => format!("{other:?}"),
            };
            Some((session.data.browse.request.page, preview.rows.len(), first))
        })
    };
    settle(cx, &|cx| shown(cx).is_some());
    // Times show in the machine's zone: compare the instants.
    let newest = at("2026-01-07T22:39:00+00:00");
    let (index, rows, first) = shown(cx).unwrap();
    assert_eq!((index, rows), (0, 50));
    assert_eq!(at(&first), newest, "{first}");
    let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
    let header = &tree.nodes.iter().find(|(_, node)| node.role() == accesskit::Role::ColumnHeader && node.label() == Some("ts")).expect("ts header").1;
    assert_eq!(header.description(), Some("Newest first · Sort by column"));
    let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not painted"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
    };
    click(cx, "postgres-page-next");
    settle(cx, &|cx| shown(cx).is_some_and(|(index, _, _)| index == 1));
    let (_, rows, first) = shown(cx).unwrap();
    assert_eq!(rows, 50);
    assert_eq!(at(&first), newest - 50 * 60, "{first}");
    assert!(page.read_with(cx, |page, _| page.postgres.notice.is_none()));
    click(cx, "postgres-page-previous");
    settle(cx, &|cx| shown(cx).is_some_and(|(index, _, _)| index == 0));
    assert_eq!(at(&shown(cx).unwrap().2), newest);

    // The structure view reads TimescaleDB's details from the server.
    if !page.read_with(cx, |page, _| page.postgres.session.as_ref().unwrap().structure_active()) {
        click(cx, "postgres-structure-view");
    }
    let label = |cx: &mut gpui::VisualTestContext, needle: &str| -> Option<String> {
        let tree = workbench.update_in(cx, |workbench, window, cx| workbench.a11y_snapshot(window, cx)).to_tree();
        tree.nodes.iter().filter_map(|(_, node)| node.label().or(node.value()).map(str::to_owned)).find(|label| label.contains(needle))
    };
    settle(cx, &|cx| label(cx, "Hypertable ·").is_some());
    assert!(label(cx, "Hypertable ·").unwrap().starts_with("Hypertable · 7 chunks"), "{:?}", label(cx, "Hypertable ·"));
    assert_eq!(label(cx, "chunk interval").unwrap(), "ts · Time · timestamp with time zone · chunk interval 1 day");
    assert!(label(cx, "Compression ·").unwrap().contains("4 of 7 chunks compressed"), "{:?}", label(cx, "Compression ·"));
}

/// Seconds since 1970 of an RFC 3339 time with a numeric offset, such as `2026-01-08T01:39:00+03:00`.
fn at(text: &str) -> i64 {
    let number = |range: std::ops::Range<usize>| text.get(range).and_then(|part| part.parse::<i64>().ok()).unwrap_or_else(|| panic!("{text}"));
    let (year, month, day) = (number(0..4), number(5..7), number(8..10));
    // Days from the civil date (Howard Hinnant's algorithm).
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let of_era = year - era * 400;
    let of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let days = era * 146_097 + of_era * 365 + of_era / 4 - of_era / 100 + of_year - 719_468;
    let offset = (number(20..22) * 60 + number(23..25)) * 60 * if &text[19..20] == "-" { -1 } else { 1 };
    days * 86_400 + number(11..13) * 3600 + number(14..16) * 60 + number(17..19) - offset
}

#[test]
fn rfc3339_instants_ignore_the_zone() {
    assert_eq!(at("2026-01-08T01:39:00+03:00"), at("2026-01-07T22:39:00+00:00"));
    assert_eq!(at("1970-01-01T00:00:00+00:00"), 0);
    assert_eq!(at("2000-03-01T00:00:00-01:30"), 951_874_200);
}
