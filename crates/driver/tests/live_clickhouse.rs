//! Tests against a real ClickHouse: a disposable ClickHouse 25.8 LTS container (`DATAFLECT_TEST_CLICKHOUSE_IMAGE`,
//! else `clickhouse/clickhouse-server:25.8`) serving HTTPS on 8443 with a certificate from a CA made here, run with
//! `docker` (`DATAFLECT_TEST_DOCKER` names another binary). The image is never pulled here: without Docker or the
//! image the tests skip with a visible line, unless `DATAFLECT_REQUIRE_TOOLS=1`.
//!
//! ClickHouse has no Go reference: every reply is checked against what the fixture holds.

mod common;

use std::io::Read;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{certificates, run, run_timed, rust_driver};
use serde_json::{Value, json};

const IMAGE: &str = "clickhouse/clickhouse-server:25.8";
const APP_PASSWORD: &str = "App-Secret-1";
const OWNER_PASSWORD: &str = "Owner-Secret-1";

/// HTTPS on 8443 with the fixture's node certificate; plain HTTP stays inside the container.
const TLS_CONFIG: &str = "<clickhouse>
  <https_port>8443</https_port>
  <openSSL><server>
    <certificateFile>/etc/clickhouse-server/certs/server.pem</certificateFile>
    <privateKeyFile>/etc/clickhouse-server/certs/server-key.pem</privateKeyFile>
    <verificationMode>none</verificationMode>
    <disableProtocols>sslv2,sslv3,tlsv1,tlsv1_1</disableProtocols>
  </server></openSSL>
</clickhouse>
";

/// The data every test reads: MergeTree tables with and without a sorting key, a ReplacingMergeTree, a view, a
/// materialized view, a dictionary, every type whose values must stay exact, and a database with non-ASCII names.
/// `app` may read everything but `secret`; `owner` may do anything in `app`, so only `readonly=1` stops its writes.
const FIXTURE: &str = r#"
CREATE DATABASE app;
CREATE USER app IDENTIFIED WITH sha256_password BY 'App-Secret-1';
CREATE USER owner IDENTIFIED WITH sha256_password BY 'Owner-Secret-1';
CREATE TABLE app.items (
    id UInt64, name String, big UInt256, wide Int128, exact Decimal(38, 10), price Decimal(10, 2),
    ratio Float64 CODEC(Gorilla, ZSTD(1)), small Float32, at DateTime64(3, 'Asia/Istanbul'), day Date,
    tags Map(String, UInt64), list Array(Nullable(Int128)), pair Tuple(a Int8, b String), mood Enum8('sad' = 1, 'ok' = 2),
    u UUID, v4 IPv4, v6 IPv6, label LowCardinality(String), doc JSON, note Nullable(String), raw String,
    twice UInt64 MATERIALIZED id * 2, next UInt64 ALIAS id + 1,
    INDEX name_bloom name TYPE bloom_filter GRANULARITY 1
) ENGINE = MergeTree PARTITION BY toYYYYMM(day) ORDER BY id;
CREATE MATERIALIZED VIEW app.item_mv ENGINE = MergeTree ORDER BY id AS SELECT id, name FROM app.items;
INSERT INTO app.items (id, name, big, wide, exact, price, ratio, small, at, day, tags, list, pair, mood, u, v4, v6, label, doc, note, raw) VALUES
    (18446744073709551615, 'bir', 115792089237316195423570985008687907853269984665640564039457584007913129639935, -170141183460469231731687303715884105728,
     -1234567890123456789012345678.0123456789, 12.50, 0.1, 0.1, '2024-02-29 13:00:00.123', '2024-02-29', {'k': 18446744073709551615},
     [NULL, 170141183460469231731687303715884105727], (1, 'z'), 'ok', '0628ec47-f46f-4904-8646-92142f864841', '10.0.0.1', '2001:db8::1', 'lc',
     '{"a": {"b": 18446744073709551615}}', NULL, unhex('FF00')),
    (2, 'iki', 0, 0, 0, 0, nan, inf, '1970-01-01 02:00:00.000', '2024-03-01', {}, [], (0, ''), 'sad', '81b4a7d2-65ca-4ec0-9775-8ef0b8e2d8b9',
     '0.0.0.0', '::', '', '{}', 'tab\there', 'plain');
CREATE TABLE app.plain (id UInt64, name String, price Decimal(10, 2)) ENGINE = MergeTree ORDER BY id;
INSERT INTO app.plain VALUES (1, 'bir', 12.50), (2, 'iki', 3.00), (3, '=1+2', 0.10);
CREATE TABLE app.heap (name String, qty UInt32) ENGINE = MergeTree ORDER BY tuple();
INSERT INTO app.heap SELECT concat('n', leftPad(toString(number + 1), 2, '0')), number + 1 FROM numbers(60);
CREATE TABLE app.latest (k UInt32, v String, ver UInt32) ENGINE = ReplacingMergeTree(ver) ORDER BY k;
INSERT INTO app.latest VALUES (1, 'old', 1), (2, 'two', 1);
INSERT INTO app.latest VALUES (1, 'new', 2);
OPTIMIZE TABLE app.latest FINAL;
CREATE VIEW app.item_names AS SELECT id, name FROM app.items;
CREATE DICTIONARY app.item_dict (id UInt64, name String) PRIMARY KEY id SOURCE(CLICKHOUSE(TABLE 'plain' DB 'app' USER 'default')) LAYOUT(FLAT()) LIFETIME(0);
CREATE TABLE app.secret (id UInt8) ENGINE = Memory;
CREATE DATABASE `şema`;
CREATE TABLE `şema`.`Ürün` (`Adı` String, fiyat Decimal(10, 2)) ENGINE = MergeTree ORDER BY `Adı`;
INSERT INTO `şema`.`Ürün` VALUES ('çay', 3.50);
GRANT SELECT ON app.* TO app;
REVOKE SELECT ON app.secret FROM app;
GRANT SELECT ON `şema`.* TO app;
GRANT SELECT ON system.data_skipping_indices TO app;
GRANT SELECT ON system.numbers TO app;
GRANT SELECT ON system.numbers_mt TO app;
GRANT ALL ON app.* TO owner;
"#;

fn docker() -> PathBuf {
    std::env::var_os("DATAFLECT_TEST_DOCKER").map_or_else(|| PathBuf::from("docker"), PathBuf::from)
}

fn image() -> String {
    std::env::var("DATAFLECT_TEST_CLICKHOUSE_IMAGE").unwrap_or_else(|_| IMAGE.to_owned())
}

/// Whether a docker command succeeded and its output, or `None` when it could not run or outlived `limit`: the CLI
/// has hung on a wedged engine.
fn docker_run(args: &[&str], limit: Duration) -> Option<(bool, String)> {
    let mut child = Command::new(docker()).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        let _ = stdout.read_to_string(&mut text);
        text
    });
    let started = Instant::now();
    loop {
        if let Some(status) = child.try_wait().ok()? {
            let text = reader.join().ok()?;
            return Some((status.success(), text));
        }
        if started.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn docker_output(args: &[&str], limit: Duration) -> Option<String> {
    docker_run(args, limit).and_then(|(success, text)| success.then_some(text))
}

fn skip(reason: &str) -> Option<Server> {
    assert!(std::env::var_os("DATAFLECT_REQUIRE_TOOLS").is_none(), "{reason}");
    eprintln!("SKIPPED: {reason}");
    None
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

/// A running container, removed on drop, with the certificates it serves.
struct Server {
    name: String,
    port: u16,
    ca: String,
    /// Another CA, which did not sign the server certificate.
    other_ca: String,
    dir: tempfile::TempDir,
}

impl Server {
    fn start() -> Option<Self> {
        if docker_output(&["info", "--format", "{{.ServerVersion}}"], Duration::from_secs(20)).is_none() {
            return skip("docker is not running (set DATAFLECT_TEST_DOCKER)");
        }
        let image = image();
        if docker_output(&["image", "inspect", "--format", "{{.Id}}", &image], Duration::from_secs(20)).is_none() {
            return skip(&format!("the image {image} is missing (docker pull {image})"));
        }
        let dir = tempfile::tempdir().unwrap();
        certificates(dir.path());
        let certs = dir.path().join("certs");
        std::fs::create_dir(&certs).unwrap();
        std::fs::copy(dir.path().join("server.pem"), certs.join("server.pem")).unwrap();
        // The container's clickhouse user reads the key through the bind mount; it is a throwaway test key.
        std::fs::copy(dir.path().join("server.key"), certs.join("server-key.pem")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(certs.join("server-key.pem"), std::fs::Permissions::from_mode(0o644)).unwrap();
            std::fs::set_permissions(&certs, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        std::fs::write(dir.path().join("tls.xml"), TLS_CONFIG).unwrap();
        let port = free_port();
        let name = format!("dataflect-clickhouse-test-{}-{port}", std::process::id());
        let publish = format!("127.0.0.1:{port}:8443");
        let config = format!("{}:/etc/clickhouse-server/config.d/dataflect-tls.xml:ro", dir.path().join("tls.xml").display());
        let mount = format!("{}:/etc/clickhouse-server/certs:ro", certs.display());
        let started = docker_output(
            &["run", "-d", "--rm", "--name", &name, "-p", &publish, "-e", "CLICKHOUSE_DEFAULT_ACCESS_MANAGEMENT=1", "-v", &config, "-v", &mount, &image],
            Duration::from_secs(60),
        );
        let ca = std::fs::read_to_string(dir.path().join("ca.pem")).unwrap();
        let other_ca = std::fs::read_to_string(dir.path().join("other-ca.pem")).unwrap();
        let server = Self { name, port, ca, other_ca, dir };
        assert!(started.is_some(), "the ClickHouse container did not start");
        let deadline = Instant::now() + Duration::from_secs(120);
        while server.sql("SELECT 1").is_none()
            || server.send("verify-profile", |value| value["source"]["user"] = "default".into()).contains("connection_failed")
        {
            let logs = docker_output(&["logs", &server.name], Duration::from_secs(20)).unwrap_or_default();
            assert!(Instant::now() < deadline, "ClickHouse did not become ready:\n{logs}");
            std::thread::sleep(Duration::from_secs(1));
        }
        assert!(server.sql(FIXTURE).is_some(), "the fixture did not load");
        Some(server)
    }

    /// The output and error text of one statement run as `owner` with `readonly=1`, as the driver runs every request.
    fn owner_readonly(&self, statement: &str) -> String {
        let script = r#"clickhouse-client --user owner --password "$1" --readonly 1 -q "$2" 2>&1; true"#;
        docker_output(&["exec", &self.name, "sh", "-c", script, "sh", OWNER_PASSWORD, statement], Duration::from_secs(60)).unwrap_or_default()
    }

    /// Runs statements as the administrator inside the container, returning their output, or `None` when they failed.
    fn sql(&self, statements: &str) -> Option<String> {
        docker_output(&["exec", &self.name, "clickhouse-client", "--multiquery", "-q", statements], Duration::from_secs(60))
    }

    fn request(&self, operation: &str, edit: impl FnOnce(&mut Value)) -> Vec<u8> {
        let mut value = json!({
            "operation": operation,
            "source": {
                "engine": "clickhouse",
                "host": "127.0.0.1",
                "port": self.port,
                "database": "app",
                "user": "app",
                "password": APP_PASSWORD,
                "read_only": true,
                "ca_certificate_pem": self.ca,
            },
        });
        edit(&mut value);
        serde_json::to_vec(&value).unwrap()
    }

    /// The driver's reply line to `operation`, after its banner.
    fn send(&self, operation: &str, edit: impl FnOnce(&mut Value)) -> String {
        let outcome = run(&rust_driver(), &["--native-protocol=32", operation], &self.request(operation, edit), true);
        let reply =
            outcome.stdout.strip_prefix("dataflect-database-driver native-protocol=32\n").unwrap_or_else(|| panic!("{operation}: {:?}", outcome.stdout));
        reply.trim_end().to_owned()
    }

    fn json(&self, operation: &str, edit: impl FnOnce(&mut Value)) -> Value {
        let reply = self.send(operation, edit);
        serde_json::from_str(&reply).unwrap_or_else(|_| panic!("{operation}: {reply}"))
    }

    /// The file and row count of an export, or `None` when it failed.
    fn export(&self, operation: &str, edit: impl FnOnce(&mut Value)) -> Option<(String, u32)> {
        let outcome = run(&rust_driver(), &["--native-protocol=32", operation], &self.request(operation, edit), true);
        let mut rest = outcome.raw.strip_prefix(b"dataflect-database-driver native-protocol=32\n".as_slice())?.strip_prefix(b"CYDBEXP1".as_slice())?;
        let mut file = Vec::new();
        loop {
            let length = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
            rest = &rest[4..];
            if length == 0 {
                let count = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?);
                assert_eq!(outcome.code, Some(0));
                return (rest.len() == 4).then(|| (String::from_utf8(file).unwrap(), count));
            }
            file.extend_from_slice(rest.get(..length)?);
            rest = &rest[length..];
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = docker_output(&["rm", "-f", &self.name], Duration::from_secs(30));
    }
}

fn object(schema: &str, name: &str, kind: &str) -> Value {
    json!({"schema": schema, "name": name, "kind": kind})
}

fn issue(reply: &Value) -> &str {
    reply["native_read_issue"]["code"].as_str().unwrap_or_else(|| panic!("no read issue: {reply}"))
}

fn column<'a>(grid: &'a Value, index: usize) -> Vec<&'a str> {
    let rows = grid["rows"].as_array().unwrap_or_else(|| panic!("no rows: {grid}"));
    rows.iter().map(|row| row[index]["text"].as_str().unwrap_or_else(|| panic!("no cell {index}: {grid}"))).collect()
}

fn owner(value: &mut Value) {
    value["source"]["user"] = "owner".into();
    value["source"]["password"] = OWNER_PASSWORD.into();
}

#[test]
fn clickhouse_reads_its_catalog_and_rows() {
    let Some(server) = Server::start() else { return };
    connections(&server);
    catalog(&server);
    browsing(&server);
    structures(&server);
    queries(&server);
    read_only(&server);
    exports(&server);
    refusals(&server);
    timeout(&server);
}

/// Verified TLS with the fixture's CA, the login, and an endpoint that must be ClickHouse.
fn connections(server: &Server) {
    assert_eq!(server.send("verify-profile", |_| {}), r#"{"profile_verified":true}"#);
    let wrong_ca = server.other_ca.clone();
    assert_eq!(issue(&server.json("verify-profile", |value| value["source"]["ca_certificate_pem"] = wrong_ca.into())), "tls_failed");
    // Without a CA bundle the system trust store does not know the fixture's CA either.
    assert_eq!(
        issue(
            &server.json("verify-profile", |value| value.as_object_mut().unwrap()["source"]
                .as_object_mut()
                .unwrap()
                .remove("ca_certificate_pem")
                .map(drop)
                .unwrap())
        ),
        "tls_failed"
    );
    assert_eq!(issue(&server.json("verify-profile", |value| value["source"]["password"] = "wrong".into())), "authentication_failed");
    assert_eq!(issue(&server.json("verify-profile", |value| value["source"]["user"] = "nobody".into())), "authentication_failed");
    assert_eq!(issue(&server.json("verify-profile", |value| value["source"]["database"] = "missing".into())), "connection_failed");
    let closed = free_port();
    assert_eq!(issue(&server.json("verify-profile", |value| value["source"]["port"] = closed.into())), "connection_failed");
    // A TLS server with the same certificate that answers HTTP, but not as ClickHouse.
    let port = other_https(server);
    for operation in ["verify-profile", "objects"] {
        assert_eq!(issue(&server.json(operation, |value| value["source"]["port"] = port.into())), "not_clickhouse", "{operation}");
    }
}

/// An HTTPS server with the fixture's certificate that answers every request with a page and none of ClickHouse's
/// headers, as a web server on the profile's port would. It runs until the test process ends.
fn other_https(server: &Server) -> u16 {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    use std::io::Write;
    let certificate = CertificateDer::from_pem_file(server.dir.path().join("server.pem")).unwrap();
    let key = PrivateKeyDer::from_pem_file(server.dir.path().join("server.key")).unwrap();
    // ring, as the driver; its default provider is deprecated only for lacking post-quantum key exchange.
    #[allow(deprecated)]
    let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![certificate], key)
        .unwrap();
    let config = std::sync::Arc::new(config);
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let Ok(connection) = rustls::ServerConnection::new(config.clone()) else { continue };
            let mut tls = rustls::StreamOwned::new(connection, stream);
            let mut head = Vec::new();
            let mut byte = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") && head.len() < 65536 && matches!(tls.read(&mut byte), Ok(1)) {
                head.push(byte[0]);
            }
            let page = b"HTTP/1.1 200 OK\r\nServer: other\r\nContent-Type: text/html\r\nContent-Length: 13\r\nConnection: close\r\n\r\n<html></html>";
            let _ = tls.write_all(page);
            let _ = tls.flush();
            tls.conn.send_close_notify();
            let _ = tls.flush();
        }
    });
    port
}

fn catalog(server: &Server) {
    // Every kind the login may read, without the system databases, the materialized view's inner table or `secret`.
    let objects = server.json("objects", |_| {});
    assert_eq!(
        objects,
        json!({"objects": [
            object("app", "heap", "table"),
            object("app", "item_dict", "dictionary"),
            object("app", "item_mv", "materialized view"),
            object("app", "item_names", "view"),
            object("app", "items", "table"),
            object("app", "latest", "table"),
            object("app", "plain", "table"),
            object("şema", "Ürün", "table"),
        ]})
    );
    let lookup = |schema: &str, name: &str| server.json("lookup-object", |value| value["object"] = json!({"schema": schema, "name": name}));
    assert_eq!(lookup("şema", "Ürün"), json!({"objects": [object("şema", "Ürün", "table")]}));
    assert_eq!(lookup("app", "item_dict"), json!({"objects": [object("app", "item_dict", "dictionary")]}));
    // Names are case-sensitive; unreadable and system relations are not found.
    for (schema, name) in [("app", "secret"), ("APP", "items"), ("app", "ITEMS"), ("system", "tables"), ("app", "nope")] {
        assert_eq!(lookup(schema, name), json!({}), "{schema}.{name}");
    }
    let search = |query: &str| server.json("search-objects", |value| value["object_search"] = json!({"query": query}));
    assert_eq!(
        search("ITEM"),
        json!({"objects": [
            object("app", "item_dict", "dictionary"),
            object("app", "item_mv", "materialized view"),
            object("app", "item_names", "view"),
            object("app", "items", "table"),
        ]})
    );
    assert_eq!(search("ürün"), json!({"objects": [object("şema", "Ürün", "table")]}));
    assert_eq!(search("dictionary"), json!({"objects": [object("app", "item_dict", "dictionary")]}));
    assert_eq!(search("secret"), json!({}));
    let after =
        server.json("search-objects", |value| value["object_search"] = json!({"query": "item", "schema": "app", "after": object("app", "item_mv", "")}));
    assert_eq!(after, json!({"objects": [object("app", "item_names", "view"), object("app", "items", "table")]}));
    // Completion: every readable column, MATERIALIZED and ALIAS ones included as they can be named; the selected
    // relation first.
    let catalog = server.json("sql-catalog", |_| {});
    let tables = catalog["sql_catalog"]["tables"].as_array().unwrap();
    assert!(
        tables.iter().all(|table| table["schema"] != "system" && table["name"] != "secret" && !table["name"].as_str().unwrap().starts_with(".inner")),
        "{catalog}"
    );
    let items = tables.iter().find(|table| table["name"] == "items").unwrap();
    assert_eq!(items["columns"].as_array().unwrap().len(), 23);
    assert!(items["columns"].as_array().unwrap().contains(&json!("twice")));
    assert!(tables.iter().all(|table| table.get("unqualified_visible").is_none()), "{catalog}");
    let first = server.json("sql-catalog", |value| value["object"] = object("şema", "Ürün", "table"));
    assert_eq!(first["sql_catalog"]["tables"][0]["name"], "Ürün", "{first}");
}

fn browsing(server: &Server) {
    let open = |relation: Value, browse: Option<Value>| {
        server.json("open-object", |value| {
            value["object"] = relation;
            if let Some(browse) = browse {
                value["browse"] = browse;
            }
        })
    };
    // Values exactly as the server holds them: huge integers and decimals digit for digit, decimals with their scale,
    // instants in UTC, nested values as JSON text, bytes that are not UTF-8 as binary. MATERIALIZED and ALIAS columns
    // are not in `SELECT *`.
    let items = open(object("app", "items", "table"), None);
    let text = |text: &str| json!({"kind": "text", "text": text});
    let none = json!({"kind": "null", "text": ""});
    assert_eq!(
        items["grid"]["columns"],
        json!([
            "id", "name", "big", "wide", "exact", "price", "ratio", "small", "at", "day", "tags", "list", "pair", "mood", "u", "v4", "v6", "label", "doc",
            "note", "raw"
        ])
    );
    assert_eq!(
        items["grid"]["rows"][0],
        json!([
            text("2"),
            text("iki"),
            text("0"),
            text("0"),
            text("0.0000000000"),
            text("0.00"),
            text("nan"),
            text("inf"),
            text("1970-01-01T00:00:00.000Z"),
            text("2024-03-01"),
            text("{}"),
            text("[]"),
            text(r#"{"a":0,"b":""}"#),
            text("sad"),
            text("81b4a7d2-65ca-4ec0-9775-8ef0b8e2d8b9"),
            text("0.0.0.0"),
            text("::"),
            text(""),
            text("{}"),
            text("tab\there"),
            text("plain")
        ])
    );
    assert_eq!(
        items["grid"]["rows"][1],
        json!([
            text("18446744073709551615"),
            text("bir"),
            text("115792089237316195423570985008687907853269984665640564039457584007913129639935"),
            text("-170141183460469231731687303715884105728"),
            text("-1234567890123456789012345678.0123456789"),
            text("12.50"),
            text("0.1"),
            text("0.1"),
            text("2024-02-29T10:00:00.123Z"),
            text("2024-02-29"),
            text(r#"{"k":"18446744073709551615"}"#),
            text(r#"[null,"170141183460469231731687303715884105727"]"#),
            text(r#"{"a":1,"b":"z"}"#),
            text("ok"),
            text("0628ec47-f46f-4904-8646-92142f864841"),
            text("10.0.0.1"),
            text("2001:db8::1"),
            text("lc"),
            text(r#"{"a":{"b":"18446744073709551615"}}"#),
            none,
            json!({"kind": "blob", "text": "ff00"})
        ])
    );
    assert_eq!(items["grid"]["more_rows"], false);
    // As the app sends it: a search only when there is one.
    let browse = |search: Option<&str>, filters: Value, sorts: Value, page: u32| {
        let mut browse = json!({"page": page, "filters": filters, "sorts": sorts});
        if let Some(search) = search {
            browse["search"] = search.into();
        }
        browse
    };
    // The search reads every visible column as text, ignoring case.
    // Decimals with their scale, instants in ISO 8601 UTC and nested values as JSON, as the grid shows them.
    for term in ["2001:DB8", "0628EC47", "BIR", "12.50", "18446744073709551615", "\"k\"", "2024-02-29T10:00:00.123Z", r#"{"a":1,"b":"z"}"#] {
        let found = open(object("app", "items", "table"), Some(browse(Some(term), json!([]), json!([]), 0)));
        assert_eq!(column(&found["grid"], 1), ["bir"], "{term}");
    }
    let sorted = open(object("app", "plain", "table"), Some(browse(None, json!([]), json!([{"column": "price", "descending": true}]), 0)));
    assert_eq!(column(&sorted["grid"], 0), ["1", "2", "3"]);
    let filtered = open(object("app", "plain", "table"), Some(browse(None, json!([{"column": "name", "value": "IK"}]), json!([]), 0)));
    assert_eq!(column(&filtered["grid"], 0), ["2"]);
    // A table with `ORDER BY tuple()` pages in the order of its whole content: 60 rows, each once.
    let first = open(object("app", "heap", "table"), None);
    let second = open(object("app", "heap", "table"), Some(browse(None, json!([]), json!([]), 1)));
    assert_eq!((first["grid"]["columns"].clone(), first["grid"]["more_rows"].clone()), (json!(["name", "qty"]), json!(true)));
    assert_eq!((second["grid"]["rows"].as_array().unwrap().len(), second["grid"]["more_rows"].clone()), (10, json!(false)));
    let names: Vec<_> = column(&first["grid"], 0).into_iter().chain(column(&second["grid"], 0)).collect();
    let expected: Vec<String> = (1..=60).map(|index| format!("n{index:02}")).collect();
    assert_eq!(names, expected, "pages neither repeat nor lose rows");
    let sorted = open(object("app", "heap", "table"), Some(browse(None, json!([]), json!([{"column": "qty", "descending": true}]), 0)));
    assert_eq!(column(&sorted["grid"], 1)[..3], ["60", "59", "58"]);
    // MATERIALIZED and ALIAS columns, unknown columns and maps can be neither sorted nor filtered by.
    for browse in [
        browse(None, json!([]), json!([{"column": "twice", "descending": false}]), 0),
        browse(None, json!([{"column": "next", "value": "1"}]), json!([]), 0),
        browse(None, json!([]), json!([{"column": "tags", "descending": false}]), 0),
        browse(None, json!([]), json!([{"column": "nope", "descending": false}]), 0),
    ] {
        assert_eq!(issue(&open(object("app", "items", "table"), Some(browse))), "failed");
    }
    // A ReplacingMergeTree shows what its parts hold; the fixture merged them.
    let latest = open(object("app", "latest", "table"), None);
    assert_eq!((column(&latest["grid"], 0), column(&latest["grid"], 1)), (vec!["1", "2"], vec!["new", "two"]));
    assert_eq!(column(&open(object("app", "item_names", "view"), None)["grid"], 1), ["iki", "bir"]);
    let view = open(object("app", "item_mv", "materialized view"), None);
    assert_eq!((view["grid"]["columns"].clone(), column(&view["grid"], 1)), (json!(["id", "name"]), vec!["iki", "bir"]));
    let dictionary = open(object("app", "item_dict", "dictionary"), None);
    assert_eq!(column(&dictionary["grid"], 1), ["bir", "iki", "=1+2"]);
    assert_eq!(column(&open(object("şema", "Ürün", "table"), None)["grid"], 0), ["çay"]);
    // A relation must be listed with the kind asked for.
    assert_eq!(issue(&open(object("app", "item_names", "table"), None)), "failed");
    assert_eq!(issue(&open(object("app", "secret", "table"), None)), "failed");
}

fn structures(server: &Server) {
    let structure = |relation: Value| server.json("relation-structure", |value| value["object"] = relation)["structure"].clone();
    let items = structure(object("app", "items", "table"));
    let columns = items["columns"].as_array().unwrap();
    assert_eq!(columns.len(), 23);
    assert_eq!(columns[0], json!({"name": "id", "data_type": "UInt64", "nullable": false, "primary_key": 1, "identity": false, "generated": false}));
    assert_eq!(columns[8]["data_type"], "DateTime64(3, 'Asia/Istanbul')");
    assert_eq!(
        columns[19],
        json!({"name": "note", "data_type": "Nullable(String)", "nullable": true, "primary_key": 0, "identity": false, "generated": false})
    );
    assert_eq!(
        columns[21],
        json!({"name": "twice", "data_type": "UInt64", "nullable": false, "default": {"text": "id * 2", "truncated": false}, "primary_key": 0, "identity": false, "generated": true, "hidden": true})
    );
    assert_eq!(columns[22]["hidden"], true);
    assert_eq!(items["constraints"], json!([]));
    assert_eq!(
        items["indexes"],
        json!([
            {"name": "PRIMARY KEY", "kind": "Primary", "method": "sparse", "position": 1, "key_part": {"text": "id", "truncated": false}, "details": ""},
            {"name": "name_bloom", "kind": "Index", "method": "bloom_filter", "position": 1, "key_part": {"text": "name", "truncated": false}, "details": "Granularity 1"}
        ])
    );
    assert_eq!(items["indexes_truncated"], false);
    let details = &items["clickhouse"];
    assert_eq!(details["engine"], "MergeTree");
    assert_eq!(details["sorting_key"]["text"], "id");
    assert_eq!(details["primary_key"]["text"], "id");
    assert_eq!(details["partition_key"]["text"], "toYYYYMM(day)");
    assert!(details.get("sampling_key").is_none(), "{details}");
    assert!(details["engine_full"]["text"].as_str().unwrap().starts_with("MergeTree PARTITION BY toYYYYMM(day) ORDER BY id"), "{details}");
    assert_eq!(details["codecs"], json!([{"column": "ratio", "codec": {"text": "CODEC(Gorilla(8), ZSTD(1))", "truncated": false}}]));
    // A table without a sorting key has no primary key and no index.
    let heap = structure(object("app", "heap", "table"));
    assert_eq!(heap["indexes"], json!([]));
    assert!(heap["columns"].as_array().unwrap().iter().all(|column| column["primary_key"] == 0));
    let latest = structure(object("app", "latest", "table"));
    assert_eq!(latest["clickhouse"]["engine"], "ReplacingMergeTree");
    let view = structure(object("app", "item_names", "view"));
    assert_eq!(view["definition"]["text"], "SELECT id, name FROM app.items");
    assert_eq!(view["indexes"], json!([]));
    let materialized = structure(object("app", "item_mv", "materialized view"));
    assert_eq!(materialized["definition"]["text"], "SELECT id, name FROM app.items");
    assert_eq!(materialized["clickhouse"]["engine"], "MaterializedView");
    let dictionary = structure(object("app", "item_dict", "dictionary"));
    assert_eq!(dictionary["columns"].as_array().unwrap().len(), 2);
    assert!(dictionary.get("definition").is_none());
    // Data-skipping indexes need a grant of their own; without it the index list says it is incomplete.
    let unprivileged = server.json("relation-structure", |value| {
        owner(value);
        value["object"] = object("app", "items", "table");
    });
    assert_eq!(unprivileged["structure"]["indexes_truncated"], true, "{unprivileged}");
    assert_eq!(unprivileged["structure"]["indexes"].as_array().unwrap().len(), 1);
}

fn queries(server: &Server) {
    let query = |operation: &str, sql: &str, parameters: Option<Value>| {
        server.json(operation, |value| {
            value["sql"] = sql.into();
            if let Some(parameters) = parameters {
                value["parameters"] = parameters;
            }
        })
    };
    let rows = query("query", "SELECT id, name FROM items ORDER BY id", None);
    assert_eq!(rows["grid"]["columns"], json!(["id", "name"]));
    assert_eq!(column(&rows["grid"], 0), ["2", "18446744073709551615"]);
    // Values are bound by the server, never spliced into the text.
    let tricky = "it's \\ a\ttab\nline \"q\" {{x}}";
    let bound = query(
        "query",
        "SELECT {{v}} AS v, {{n}} AS n, {{z}} AS z, {{b}} AS b",
        Some(json!({
            "v": {"kind": "text", "text": tricky},
            "n": {"kind": "integer", "text": "-42"},
            "z": {"kind": "null", "text": ""},
            "b": {"kind": "boolean", "text": "true"},
        })),
    );
    assert_eq!(
        bound["grid"]["rows"][0],
        json!([{"kind": "text", "text": tricky}, {"kind": "text", "text": "-42"}, {"kind": "null", "text": ""}, {"kind": "text", "text": "true"}])
    );
    let keyed = query("query", "SELECT name FROM plain WHERE id = {{id}}", Some(json!({"id": {"kind": "integer", "text": "2"}})));
    assert_eq!(column(&keyed["grid"], 0), ["iki"]);
    assert_eq!(query("query", "SELECT id FROM items WHERE id = {{id}}", None), json!({"required_parameters": ["id"]}));
    // The preview stops at 200 rows.
    let many = query("query", "SELECT number FROM system.numbers LIMIT 100000", None);
    assert_eq!((many["grid"]["rows"].as_array().unwrap().len(), many["grid"]["more_rows"].clone()), (200, json!(true)));
    // The row limit stops only the result: a subquery's rows are all counted.
    let counted = query("query", "SELECT count() FROM (SELECT number FROM system.numbers LIMIT 1000000)", None);
    assert_eq!(column(&counted["grid"], 0), ["1000000"]);
    // ClickHouse's plan: text rows under `explain`.
    let plan = query("explain", "SELECT name FROM items WHERE id = 1", None);
    assert_eq!(plan["grid"]["columns"], json!(["explain"]));
    assert!(column(&plan["grid"], 0).iter().any(|line| line.contains("ReadFromMergeTree (app.items)")), "{plan}");
    assert_eq!(issue(&query("query", "SELECT * FROM items WHERE", None)), "syntax_error");
    assert_eq!(issue(&query("query", "SELECT * FROM secret", None)), "permission_denied");
    assert_eq!(issue(&query("query", "SELECT * FROM nope", None)), "failed");
    // A statement that picks its own output format is refused: the driver reads only its own.
    assert_eq!(issue(&query("query", "SELECT 1 FORMAT CSV", None)), "failed");
}

/// Writes are refused twice: by the driver's check of the statement, and by the server, which runs every request of
/// the driver with `readonly=1`. `owner` may write anything in `app`, so only those two stop it.
fn read_only(server: &Server) {
    let as_owner = |sql: &str| {
        server.json("query", |value| {
            owner(value);
            value["sql"] = sql.into();
        })
    };
    assert_eq!(column(&as_owner("SELECT toString(getSetting('readonly'))")["grid"], 0), ["1"]);
    // Refused by the driver's check before any request: the leading word or `INTO` is not a read.
    for sql in [
        "INSERT INTO items (id, name) VALUES (9, 'x')",
        "CREATE TABLE app.made (a UInt8) ENGINE = Memory",
        "ALTER TABLE items DELETE WHERE 1",
        "SYSTEM DROP DNS CACHE",
        "DROP TABLE plain",
        "TRUNCATE TABLE plain",
        "SELECT 1 INTO OUTFILE 'x'",
    ] {
        assert_eq!(issue(&as_owner(sql)), "failed", "{sql}");
    }
    // Passed by that check and refused by the server: a second statement, and any change of a setting.
    assert_eq!(issue(&as_owner("SELECT 1; ALTER TABLE items DELETE WHERE 1")), "syntax_error");
    assert_eq!(issue(&as_owner("SELECT 1 SETTINGS readonly = 0")), "permission_denied");
    assert_eq!(issue(&as_owner("SELECT * FROM items SETTINGS max_result_rows = 0")), "permission_denied");
    assert_eq!(issue(&as_owner("WITH 1 AS x SELECT x SETTINGS output_format_json_quote_64bit_integers = 0")), "permission_denied");
    // The server itself refuses every write under the setting the driver sends, even for `owner`, who may write.
    for sql in [
        "INSERT INTO app.items (id, name) VALUES (9, 'x')",
        "CREATE TABLE app.made (a UInt8) ENGINE = Memory",
        "ALTER TABLE app.items DELETE WHERE 1",
        // `owner` holds no global SYSTEM grant; a SYSTEM statement on its own tables is what it could run.
        "SYSTEM STOP MERGES app.items",
        "OPTIMIZE TABLE app.plain FINAL",
        "SET readonly = 0",
    ] {
        let refused = server.owner_readonly(sql);
        assert!(refused.contains("Code: 164") && refused.contains("(READONLY)"), "{sql}: {refused}");
    }
    assert_eq!(server.sql("SELECT count() FROM app.items").unwrap().trim(), "2");
    assert_eq!(server.sql("EXISTS TABLE app.made").unwrap().trim(), "0");
    assert_eq!(server.sql("SELECT count() FROM app.plain").unwrap().trim(), "3");
    // Every request the driver sent for `owner`, catalog reads included, ran with `readonly=1`.
    let log = server
        .sql("SYSTEM FLUSH LOGS; SELECT count(), countIf(Settings['readonly'] = '1') FROM system.query_log WHERE user = 'owner' AND type = 'QueryStart'")
        .unwrap();
    let counts: Vec<u64> = log.split_whitespace().map(|count| count.parse().unwrap()).collect();
    assert!(counts[0] > 0 && counts[0] == counts[1], "query_log: {log}");
}

fn exports(server: &Server) {
    let relation = |operation: &str, relation: Value| server.export(operation, |value| value["object"] = relation);
    let (file, count) = relation("native-export-csv", object("app", "plain", "table")).unwrap();
    // A formula-like text is protected; decimals keep their scale.
    assert_eq!((file.as_str(), count), ("id,name,price\n1,bir,12.50\n2,iki,3.00\n3,'=1+2,0.10\n", 3));
    let (file, count) = server
        .export("native-export-jsonl", |value| {
            value["object"] = object("app", "items", "table");
            value["browse"] = json!({"page": 0, "filters": [{"column": "name", "value": "bir"}], "sorts": []});
        })
        .unwrap();
    assert_eq!(count, 1);
    assert_eq!(
        file.trim_end(),
        r#"{"id":18446744073709551615,"name":"bir","big":115792089237316195423570985008687907853269984665640564039457584007913129639935,"wide":-170141183460469231731687303715884105728,"exact":-1234567890123456789012345678.0123456789,"price":12.50,"ratio":0.1,"small":0.1,"at":"2024-02-29T10:00:00.123Z","day":"2024-02-29","tags":"{\"k\":\"18446744073709551615\"}","list":"[null,\"170141183460469231731687303715884105727\"]","pair":"{\"a\":1,\"b\":\"z\"}","mood":"ok","u":"0628ec47-f46f-4904-8646-92142f864841","v4":"10.0.0.1","v6":"2001:db8::1","label":"lc","doc":"{\"a\":{\"b\":\"18446744073709551615\"}}","note":null,"raw":{"$binary":"/wA="}}"#
    );
    // A NaN or an infinity (the other row) has no exact form in either file, and bytes that are not UTF-8 have none in
    // CSV: such an export fails rather than write something else.
    assert!(relation("native-export-jsonl", object("app", "items", "table")).is_none());
    assert!(relation("native-export-csv", object("app", "items", "table")).is_none());
    let (file, count) = relation("native-export-csv", object("app", "item_names", "view")).unwrap();
    assert_eq!((file.as_str(), count), ("id,name\n2,iki\n18446744073709551615,bir\n", 2));
    let (file, count) = relation("native-export-jsonl", object("app", "item_mv", "materialized view")).unwrap();
    assert_eq!((file.as_str(), count), ("{\"id\":2,\"name\":\"iki\"}\n{\"id\":18446744073709551615,\"name\":\"bir\"}\n", 2));
    let (file, _) = relation("native-export-csv", object("app", "item_dict", "dictionary")).unwrap();
    assert_eq!(file, "id,name\n1,bir\n2,iki\n3,'=1+2\n");
    let (_, count) = relation("native-export-csv", object("app", "heap", "table")).unwrap();
    assert_eq!(count, 60);
    let (file, _) = server
        .export("native-export-csv", |value| {
            value["object"] = object("app", "heap", "table");
            value["browse"] = json!({"page": 0, "filters": [{"column": "name", "value": "n0"}], "sorts": [{"column": "qty", "descending": true}]});
        })
        .unwrap();
    assert_eq!(file.lines().take(3).collect::<Vec<_>>(), ["name,qty", "n09,9", "n08,8"]);
    let (file, count) = server
        .export("native-export-csv", |value| {
            value["sql"] = "SELECT id FROM plain WHERE name = {{name}}".into();
            value["parameters"] = json!({"name": {"kind": "text", "text": "iki"}});
        })
        .unwrap();
    assert_eq!((file.as_str(), count), ("id\n2\n", 1));
    // More rows than an export holds fail it.
    assert!(server.export("native-export-csv", |value| value["sql"] = "SELECT number FROM system.numbers LIMIT 100001".into()).is_none());
    let (_, count) = server.export("native-export-csv", |value| value["sql"] = "SELECT number FROM system.numbers LIMIT 100000".into()).unwrap();
    assert_eq!(count, 100_000);
    assert!(server.export("native-export-csv", |value| value["sql"] = "INSERT INTO plain VALUES (9, 'x', 1)".into()).is_none());
}

/// Every operation not verified against ClickHouse, and every connection it was not verified over, is refused
/// before connecting.
fn refusals(server: &Server) {
    let table = object("app", "items", "table");
    for (operation, extra) in [
        ("object-relationships", json!({"object": table})),
        ("native-schema-names", json!({})),
        ("native-schema-snapshot", json!({"schema_name": "app"})),
        ("native-data-snapshot", json!({"object": table})),
        ("native-data-scan", json!({"object": table, "native_data_scan": {"limit": 10}})),
        ("diagnose-query", json!({"sql": "SELECT 1"})),
        ("native-query-script", json!({"sql": "SELECT 1", "sql_script": [{"start": 0, "end": 8}]})),
        ("session-activity", json!({})),
        ("native-postgres-session-activity", json!({})),
        ("connection-diagnostics", json!({})),
        ("query", json!({"sql": "SELECT 1; SELECT 2", "sql_cursor": 0})),
    ] {
        let reply = server.send(operation, |value| {
            value.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        });
        assert!(
            matches!(
                reply.as_str(),
                r#"{"error":"Invalid database request."}"#
                    | r#"{"native_data_issue":{"code":"invalid_request"}}"#
                    | r#"{"query_script_issue":{"code":"invalid_request"}}"#
            ),
            "{operation}: {reply}"
        );
    }
    let writable = |value: &mut Value| value["source"]["read_only"] = false.into();
    assert_eq!(server.send("verify-profile", writable), r#"{"error":"Invalid database request."}"#);
    let plan = server.send("plan", |value| {
        writable(value);
        value["object"] = object("app", "items", "table");
        value["changes"] = json!([]);
        value["write_environment"] = "development".into();
    });
    assert_eq!(plan, r#"{"error":"Invalid database request."}"#);
    let write = server.send("native-sql-write-review", |value| {
        writable(value);
        value["sql"] = "INSERT INTO plain VALUES (9, 'x', 1)".into();
    });
    assert!(write.contains("invalid_request") || write == r#"{"error":"Invalid database request."}"#, "{write}");
    let import = server.send("native-import-inspect", |value| {
        writable(value);
        value["object"] = object("app", "plain", "table");
        value["native_import"] = json!({"format": "csv", "path": "/dev/null"});
    });
    assert!(import.contains("invalid_request"), "{import}");
    for operation in ["native-postgres-backup", "native-mysql-backup"] {
        let backup = run(&rust_driver(), &["--native-protocol=32", operation], &server.request(operation, |_| {}), true);
        assert_ne!(backup.code, Some(0), "{}", backup.stdout);
    }
    for edit in [
        (|value: &mut Value| value["source"]["ssh_bastion"] = "jump".into()) as fn(&mut Value),
        |value: &mut Value| value["source"]["client_certificate_pem"] = "x".into(),
        |value: &mut Value| value["source"]["local_plaintext"] = true.into(),
    ] {
        assert_eq!(server.send("objects", edit), r#"{"error":"Invalid database request."}"#);
    }
    assert_eq!(server.sql("SELECT count() FROM app.plain").unwrap().trim(), "3");
}

/// A read longer than the budget ends as a timeout at `max_execution_time`, a cancelled one as `cancelled`, and either
/// query leaves the server.
fn timeout(server: &Server) {
    let started = Instant::now();
    let reply = server.json("query", |value| value["sql"] = "SELECT count() FROM system.numbers_mt WHERE sipHash64(number) = 0".into());
    assert_eq!(issue(&reply), "timeout", "{reply}");
    assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let running = server.sql("SELECT count() FROM system.processes WHERE user = 'app'").unwrap();
        if running.trim() == "0" {
            break;
        }
        assert!(Instant::now() < deadline, "the timed-out query is still running");
        std::thread::sleep(Duration::from_millis(200));
    }
    // Cancelling (SIGTERM, as the app does) closes the connection, and ClickHouse stops the read-only query at once,
    // long before its own 10-second limit.
    let request = server.request("query", |value| value["sql"] = "SELECT count() FROM system.numbers_mt WHERE sipHash64(number) = 1".into());
    let (outcome, took) = run_timed(&rust_driver(), &["--native-protocol=32", "query"], &request, true, Some(Duration::from_millis(1500)), &[]);
    assert!(outcome.stdout.ends_with("{\"native_read_issue\":{\"code\":\"cancelled\"}}\n"), "{:?}", outcome.stdout);
    assert!(took < Duration::from_secs(5), "{took:?}");
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let running = server.sql("SELECT count() FROM system.processes WHERE user = 'app'").unwrap();
        if running.trim() == "0" {
            break;
        }
        assert!(Instant::now() < deadline, "the cancelled query is still running on the server");
        std::thread::sleep(Duration::from_millis(100));
    }
}
