//! Tests against a real CockroachDB: a disposable single-node CockroachDB v25.4 container
//! (`DATAFLECT_TEST_COCKROACH_IMAGE`, else `cockroachdb/cockroach:latest-v25.4`) that makes its own CA and node
//! certificate and requires TLS, run with `docker` (`DATAFLECT_TEST_DOCKER` names another binary). The image is never
//! pulled here: without Docker or the image the tests skip with a visible line, unless `DATAFLECT_REQUIRE_TOOLS=1`.
//!
//! CockroachDB has no Go reference: every reply is checked against what the fixture holds.

mod common;

use std::io::Read;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{certificates, run, rust_driver};
use serde_json::{Value, json};

const IMAGE: &str = "cockroachdb/cockroach:latest-v25.4";
const APP_PASSWORD: &str = "App-Secret-1";
const RETRY_PASSWORD: &str = "Retry-Secret-1";

/// The schema every test reads: typed, keyed and keyless tables, a view, a materialized view, a sequence, a foreign
/// key and a schema with non-ASCII names. Values are fixed, so replies can be compared exactly.
const FIXTURE: &str = r#"
CREATE DATABASE app;
CREATE USER app WITH PASSWORD 'App-Secret-1';
CREATE USER retry WITH PASSWORD 'Retry-Secret-1';
ALTER ROLE retry SET inject_retry_errors_enabled = true;
USE app;
CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy');
CREATE TABLE items (
    id INT8 PRIMARY KEY, name STRING NOT NULL, total INT8 AS (id * 2) STORED, m mood, doc JSONB, tags STRING[],
    u UUID DEFAULT gen_random_uuid(), price DECIMAL(10,2), at TIMESTAMPTZ, span INTERVAL, addr INET, raw BYTES,
    CONSTRAINT items_u UNIQUE (u)
);
CREATE INDEX items_doc ON items USING GIN (doc);
CREATE INDEX items_name_idx ON items (name DESC, price) STORING (m) WHERE price > 0;
INSERT INTO items (id, name, m, doc, tags, u, price, at, span, addr, raw) VALUES
    (1, 'bir', 'ok', '{"a": 1}', ARRAY['x', 'y'], '0628ec47-f46f-4904-8646-92142f864841', 12.50, '2024-02-29 10:00:00+00', '1 day 02:00:00', '10.0.0.1', b'\x01\x02'),
    (2, 'iki', NULL, NULL, NULL, '81b4a7d2-65ca-4ec0-9775-8ef0b8e2d8b9', NULL, NULL, NULL, NULL, NULL);
CREATE TABLE nopk (name STRING, qty INT8);
INSERT INTO nopk SELECT 'n' || lpad(i::STRING, 2, '0'), i FROM generate_series(1, 60) AS g(i);
CREATE TABLE pairs (a INT8, b STRING, v INT8, PRIMARY KEY (a, b));
INSERT INTO pairs VALUES (1, 'x', 10), (1, 'y', 20), (2, 'x', 30);
CREATE TABLE orders (id INT8 PRIMARY KEY, item_id INT8 REFERENCES items (id), note STRING);
INSERT INTO orders VALUES (1, 1, 'first');
CREATE SEQUENCE seq1;
CREATE VIEW item_names AS SELECT id, name FROM items;
CREATE MATERIALIZED VIEW item_mv AS SELECT id FROM items;
CREATE SCHEMA "şema";
CREATE TABLE "şema"."Ürün" ("Adı" STRING PRIMARY KEY, fiyat DECIMAL(10,2));
INSERT INTO "şema"."Ürün" VALUES ('çay', 3.50);
CREATE TABLE secret (id INT8 PRIMARY KEY);
GRANT CONNECT ON DATABASE app TO app, retry;
GRANT USAGE ON SCHEMA public, "şema" TO app;
GRANT SELECT ON items, nopk, pairs, orders, item_names, item_mv, seq1 TO app;
GRANT SELECT ON "şema"."Ürün" TO app;
GRANT SELECT ON items TO retry;
"#;

fn docker() -> PathBuf {
    std::env::var_os("DATAFLECT_TEST_DOCKER").map_or_else(|| PathBuf::from("docker"), PathBuf::from)
}

fn image() -> String {
    std::env::var("DATAFLECT_TEST_COCKROACH_IMAGE").unwrap_or_else(|_| IMAGE.to_owned())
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

/// A running container, removed on drop.
struct Server {
    name: String,
    port: u16,
    ca: String,
    /// Another CA, which did not sign the node certificate.
    other_ca: String,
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
        let other_ca = std::fs::read_to_string(dir.path().join("other-ca.pem")).unwrap();
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let name = format!("dataflect-cockroach-test-{}-{port}", std::process::id());
        let publish = format!("127.0.0.1:{port}:26257");
        // The node certificate names 127.0.0.1, where the published port is reached; the store lives in memory.
        let script = "set -e; mkdir -p /certs /ca; \
            cockroach cert create-ca --certs-dir=/certs --ca-key=/ca/ca.key; \
            cockroach cert create-node 127.0.0.1 localhost --certs-dir=/certs --ca-key=/ca/ca.key; \
            cockroach cert create-client root --certs-dir=/certs --ca-key=/ca/ca.key; \
            exec cockroach start-single-node --certs-dir=/certs --listen-addr=0.0.0.0:26257 --http-addr=127.0.0.1:8080 --store=type=mem,size=1GiB";
        let started =
            docker_output(&["run", "-d", "--rm", "--name", &name, "-p", &publish, "--entrypoint", "bash", &image, "-c", script], Duration::from_secs(60));
        let mut server = Self { name, port, ca: String::new(), other_ca };
        assert!(started.is_some(), "the CockroachDB container did not start");
        let deadline = Instant::now() + Duration::from_secs(120);
        while server.sql("SELECT 1").is_none() {
            let logs = docker_output(&["logs", &server.name], Duration::from_secs(20)).unwrap_or_default();
            assert!(Instant::now() < deadline, "CockroachDB did not become ready:\n{logs}");
            std::thread::sleep(Duration::from_secs(1));
        }
        server.ca = docker_output(&["exec", &server.name, "cat", "/certs/ca.crt"], Duration::from_secs(20)).expect("the node's CA");
        assert!(server.sql(FIXTURE).is_some(), "the fixture did not load");
        Some(server)
    }

    /// Runs statements as root, returning their output, or `None` when they failed.
    fn sql(&self, statements: &str) -> Option<String> {
        docker_output(&["exec", &self.name, "cockroach", "sql", "--certs-dir=/certs", "--format=csv", "-e", statements], Duration::from_secs(60))
    }

    fn request(&self, operation: &str, edit: impl FnOnce(&mut Value)) -> Vec<u8> {
        let mut value = json!({
            "operation": operation,
            "source": {
                "engine": "cockroach",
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

#[test]
fn cockroach_reads_its_catalog_and_rows() {
    let Some(server) = Server::start() else { return };
    connections(&server);
    catalog(&server);
    browsing(&server);
    structures(&server);
    queries(&server);
    exports(&server);
    refusals(&server);
    retries(&server);
}

/// Verified TLS with the node's CA; the engine named must be the server's.
fn connections(server: &Server) {
    assert_eq!(server.send("verify-profile", |_| {}), r#"{"profile_verified":true}"#);
    let wrong_ca = server.other_ca.clone();
    assert_eq!(issue(&server.json("verify-profile", |value| value["source"]["ca_certificate_pem"] = wrong_ca.into())), "tls_failed");
    assert_eq!(issue(&server.json("verify-profile", |value| value["source"]["password"] = "wrong".into())), "authentication_failed");
    // CockroachDB reached as PostgreSQL is refused at login, for reads and scripts alike, so no PostgreSQL path runs.
    let postgres = |value: &mut Value| value["source"]["engine"] = "postgres".into();
    for operation in ["verify-profile", "objects", "sql-catalog"] {
        assert_eq!(issue(&server.json(operation, postgres)), "engine_mismatch", "{operation}");
    }
    let reply = server.json("query", |value| {
        postgres(value);
        value["sql"] = "SELECT 1".into();
    });
    assert_eq!(issue(&reply), "engine_mismatch");
    let script = server.json("native-query-script", |value| {
        postgres(value);
        value["sql"] = "SELECT 1".into();
        value["sql_script"] = json!([{"start": 0, "end": 8}]);
    });
    assert_eq!(script["query_script_issue"]["code"], "engine_mismatch", "{script}");
    let structure = server.send("relation-structure", |value| {
        postgres(value);
        value["object"] = object("public", "items", "table");
    });
    assert_eq!(structure, r#"{"error":"failed to connect: the server is not the database engine the connection names"}"#);
}

fn catalog(server: &Server) {
    // Tables, views and materialized views the login may read, without CockroachDB's internal schema or sequences.
    let objects = server.json("objects", |_| {});
    assert_eq!(
        objects,
        json!({"objects": [
            object("public", "item_mv", "materialized view"),
            object("public", "item_names", "view"),
            object("public", "items", "table"),
            object("public", "nopk", "table"),
            object("public", "orders", "table"),
            object("public", "pairs", "table"),
            object("şema", "Ürün", "table"),
        ]})
    );
    let lookup = |schema: &str, name: &str| server.json("lookup-object", |value| value["object"] = json!({"schema": schema, "name": name}));
    assert_eq!(lookup("şema", "Ürün"), json!({"objects": [object("şema", "Ürün", "table")]}));
    assert_eq!(lookup("public", "item_mv"), json!({"objects": [object("public", "item_mv", "materialized view")]}));
    for (schema, name) in [("public", "secret"), ("public", "seq1"), ("crdb_internal", "tables"), ("PUBLIC", "ITEMS")] {
        assert_eq!(lookup(schema, name), json!({}), "{schema}.{name}");
    }
    let search = |query: &str| server.json("search-objects", |value| value["object_search"] = json!({"query": query}));
    assert_eq!(
        search("ITEM"),
        json!({"objects": [object("public", "item_mv", "materialized view"), object("public", "item_names", "view"), object("public", "items", "table")]})
    );
    assert_eq!(search("ürün"), json!({"objects": [object("şema", "Ürün", "table")]}));
    assert_eq!(search("tables"), json!({}));
    // Completion names visible columns only; the selected relation comes first.
    let catalog = server.json("sql-catalog", |_| {});
    let tables = catalog["sql_catalog"]["tables"].as_array().unwrap();
    assert!(tables.iter().all(|table| table["schema"] != "crdb_internal" && table["name"] != "secret"), "{catalog}");
    let nopk = tables.iter().find(|table| table["name"] == "nopk").unwrap();
    assert_eq!(nopk["columns"], json!(["name", "qty"]));
    assert_eq!(catalog["sql_catalog"]["timescale"], Value::Null, "{catalog}");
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
    // Every typed column reads as text, binary as a blob, and a timestamptz in the local zone (`common::ZONE`).
    let items = open(object("public", "items", "table"), None);
    assert_eq!(
        items["grid"],
        json!({
            "columns": ["id", "name", "total", "m", "doc", "tags", "u", "price", "at", "span", "addr", "raw"],
            "rows": [
                [
                    {"kind": "text", "text": "1"}, {"kind": "text", "text": "bir"}, {"kind": "text", "text": "2"}, {"kind": "text", "text": "ok"},
                    {"kind": "text", "text": "{\"a\": 1}"}, {"kind": "text", "text": "{x,y}"},
                    {"kind": "text", "text": "0628ec47-f46f-4904-8646-92142f864841"}, {"kind": "text", "text": "12.50"},
                    {"kind": "text", "text": "2024-02-29T13:00:00+03:00"}, {"kind": "text", "text": "1 day 02:00:00"},
                    {"kind": "text", "text": "10.0.0.1"}, {"kind": "blob", "text": "0102"}
                ],
                [
                    {"kind": "text", "text": "2"}, {"kind": "text", "text": "iki"}, {"kind": "text", "text": "4"}, {"kind": "null", "text": ""},
                    {"kind": "null", "text": ""}, {"kind": "null", "text": ""},
                    {"kind": "text", "text": "81b4a7d2-65ca-4ec0-9775-8ef0b8e2d8b9"}, {"kind": "null", "text": ""},
                    {"kind": "null", "text": ""}, {"kind": "null", "text": ""}, {"kind": "null", "text": ""}, {"kind": "null", "text": ""}
                ]
            ],
            "more_rows": false,
            "hidden_columns": 0
        })
    );
    // The grid's search casts every column; filters and sorts name visible columns.
    // As the app sends it: a search only when there is one.
    let browse = |search: Option<&str>, filters: Value, sorts: Value, page: u32| {
        let mut browse = json!({"page": page, "filters": filters, "sorts": sorts});
        if let Some(search) = search {
            browse["search"] = search.into();
        }
        browse
    };
    for term in ["10.0", "0628EC47", "1 day", "ok", "12.5"] {
        let found = open(object("public", "items", "table"), Some(browse(Some(term), json!([]), json!([]), 0)));
        assert_eq!(column(&found["grid"], 0), ["1"], "{term}");
    }
    let sorted = open(object("public", "pairs", "table"), Some(browse(None, json!([]), json!([{"column": "v", "descending": true}]), 0)));
    assert_eq!(column(&sorted["grid"], 2), ["30", "20", "10"]);
    let filtered = open(object("public", "pairs", "table"), Some(browse(None, json!([{"column": "b", "value": "Y"}]), json!([]), 0)));
    assert_eq!(column(&filtered["grid"], 2), ["20"]);
    // A table without a primary key pages in the order of its hidden rowid, which no page shows: 60 rows, each once.
    let first = open(object("public", "nopk", "table"), None);
    let second = open(object("public", "nopk", "table"), Some(browse(None, json!([]), json!([]), 1)));
    assert_eq!((first["grid"]["columns"].clone(), first["grid"]["more_rows"].clone()), (json!(["name", "qty"]), json!(true)));
    assert_eq!((second["grid"]["rows"].as_array().unwrap().len(), second["grid"]["more_rows"].clone()), (10, json!(false)));
    let mut names: Vec<_> = column(&first["grid"], 0).into_iter().chain(column(&second["grid"], 0)).collect();
    assert_eq!(names.len(), 60);
    names.sort_unstable();
    names.dedup();
    assert_eq!(names.len(), 60, "pages neither repeat nor lose rows");
    let sorted = open(object("public", "nopk", "table"), Some(browse(None, json!([]), json!([{"column": "qty", "descending": true}]), 0)));
    assert_eq!(column(&sorted["grid"], 1)[..3], ["60", "59", "58"]);
    // The hidden rowid can be neither sorted nor filtered by.
    for browse in
        [browse(None, json!([]), json!([{"column": "rowid", "descending": false}]), 0), browse(None, json!([{"column": "rowid", "value": "1"}]), json!([]), 0)]
    {
        assert_eq!(issue(&open(object("public", "nopk", "table"), Some(browse))), "failed");
    }
    // Views and materialized views open; a materialized view is keyed by its own hidden rowid.
    assert_eq!(column(&open(object("public", "item_names", "view"), None)["grid"], 1), ["bir", "iki"]);
    let view = open(object("public", "item_mv", "materialized view"), None);
    assert_eq!((view["grid"]["columns"].clone(), column(&view["grid"], 0)), (json!(["id"]), vec!["1", "2"]));
    assert_eq!(column(&open(object("şema", "Ürün", "table"), None)["grid"], 0), ["çay"]);
    // A relation must be listed with the kind asked for.
    assert_eq!(issue(&open(object("public", "item_names", "table"), None)), "failed");
    assert_eq!(issue(&open(object("public", "secret", "table"), None)), "failed");
}

fn structures(server: &Server) {
    let structure = |relation: Value| server.json("relation-structure", |value| value["object"] = relation)["structure"].clone();
    let items = structure(object("public", "items", "table"));
    let columns = items["columns"].as_array().unwrap();
    assert_eq!(columns.len(), 12);
    assert_eq!(columns[0], json!({"name": "id", "data_type": "bigint", "nullable": false, "primary_key": 1, "identity": false, "generated": false}));
    assert_eq!(
        columns[2],
        json!({"name": "total", "data_type": "bigint", "nullable": true, "default": {"text": "id * 2", "truncated": false}, "primary_key": 0, "identity": false, "generated": true})
    );
    let types: Vec<_> = columns.iter().map(|column| column["data_type"].as_str().unwrap()).collect();
    assert_eq!(
        types,
        ["bigint", "text", "bigint", "mood", "jsonb", "text[]", "uuid", "numeric(10,2)", "timestamp with time zone", "interval", "inet", "bytea"]
    );
    assert_eq!(
        items["constraints"],
        json!([
            {"name": "items_pkey", "kind": "Primary key", "definition": {"text": "PRIMARY KEY (id ASC)", "truncated": false}},
            {"name": "items_u", "kind": "Unique", "definition": {"text": "UNIQUE (u ASC)", "truncated": false}}
        ])
    );
    let indexes: Vec<_> = items["indexes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|index| (index["name"].as_str().unwrap(), index["method"].as_str().unwrap(), index["details"].as_str().unwrap()))
        .collect();
    assert_eq!(
        indexes,
        [
            ("items_pkey", "prefix", "Ascending, NULLs first"),
            ("items_doc", "inverted", ""),
            ("items_name_idx", "prefix", "Descending, NULLs last, Partial"),
            ("items_name_idx", "prefix", "Ascending, NULLs first, Partial"),
            ("items_name_idx", "prefix", "Included column, Partial"),
            ("items_u", "prefix", "Ascending, NULLs first"),
        ]
    );
    // The hidden rowid is the key of a table created without one, and only its structure shows it.
    let nopk = structure(object("public", "nopk", "table"));
    assert_eq!(
        nopk["columns"][2],
        json!({"name": "rowid", "data_type": "bigint", "nullable": false, "default": {"text": "unique_rowid()", "truncated": false}, "primary_key": 1, "identity": false, "generated": false, "hidden": true})
    );
    let pairs = structure(object("public", "pairs", "table"));
    let keys: Vec<_> = pairs["columns"].as_array().unwrap().iter().map(|column| column["primary_key"].as_u64().unwrap()).collect();
    assert_eq!(keys, [1, 2, 0]);
    let view = structure(object("public", "item_names", "view"));
    assert_eq!(view["definition"], json!({"text": "SELECT id, name FROM app.public.items", "truncated": false}));
    let materialized = structure(object("public", "item_mv", "materialized view"));
    assert_eq!(materialized["definition"]["text"], "SELECT id FROM app.public.items");
    // Relationships: the foreign key of orders, from either end.
    let relationships = server.json("object-relationships", |value| value["object"] = object("public", "orders", "table"));
    assert_eq!(relationships["snapshot"]["engine"], "cockroach");
    let keys = &relationships["snapshot"]["tables"][0]["foreign_keys"];
    assert_eq!(
        keys,
        &json!([{"name": "orders_item_id_fkey", "target_schema": "public", "target_name": "items", "columns": [{"from": "item_id", "to": "id"}], "on_update": "NO ACTION", "on_delete": "NO ACTION", "match": "SIMPLE"}])
    );
    let inbound = server.json("object-relationships", |value| value["object"] = object("public", "items", "table"));
    assert!(inbound["snapshot"]["tables"].as_array().unwrap().iter().any(|table| table["object"]["name"] == "orders"), "{inbound}");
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
    let rows = query("query", "SELECT id, name FROM public.items ORDER BY id", None);
    assert_eq!(rows["grid"]["columns"], json!(["id", "name"]));
    assert_eq!(column(&rows["grid"], 1), ["bir", "iki"]);
    let bound = query("query", "SELECT id FROM items WHERE name = {{name}}", Some(json!({"name": {"kind": "text", "text": "iki"}})));
    assert_eq!(column(&bound["grid"], 0), ["2"]);
    assert_eq!(query("query", "SELECT id FROM items WHERE id = {{id}}", None), json!({"required_parameters": ["id"]}));
    // CockroachDB's plan: text rows under `info`.
    let plan = query("explain", "SELECT name FROM items WHERE id = 1", None);
    assert_eq!(plan["grid"]["columns"], json!(["info"]));
    assert!(column(&plan["grid"], 0).iter().any(|line| line.contains("table: items@items_pkey")), "{plan}");
    // Reads only: a write, a write inside a read and a sequence advance are refused.
    for sql in ["DELETE FROM items", "SELECT * FROM [DELETE FROM items RETURNING id]", "SELECT nextval('seq1')"] {
        assert!(query("query", sql, None)["native_read_issue"].is_object(), "{sql}");
    }
    assert_eq!(server.sql("SELECT count(*) FROM app.items").unwrap(), "count\n2\n");
    assert_eq!(issue(&query("query", "SELECT * FROM items WHERE", None)), "syntax_error");
    assert_eq!(issue(&query("query", "SELECT * FROM secret", None)), "permission_denied");
    // The statement timeout below the budget ends a long read as a timeout.
    assert_eq!(issue(&query("query", "SELECT pg_sleep(30)", None)), "timeout");
}

fn exports(server: &Server) {
    let relation = |operation: &str, relation: Value| server.export(operation, |value| value["object"] = relation);
    let (file, count) = relation("native-export-csv", object("public", "pairs", "table")).unwrap();
    assert_eq!((file.as_str(), count), ("a,b,v\n1,x,10\n1,y,20\n2,x,30\n", 3));
    let (file, count) = relation("native-export-jsonl", object("public", "items", "table")).unwrap();
    assert_eq!(count, 2);
    assert_eq!(
        file.lines().next().unwrap(),
        r#"{"id":1,"name":"bir","total":2,"m":"ok","doc":"{\"a\": 1}","tags":"{x,y}","u":"0628ec47-f46f-4904-8646-92142f864841","price":12.50,"at":"2024-02-29T13:00:00+03:00","span":"1 day 02:00:00","addr":"10.0.0.1","raw":{"$binary":"AQI="}}"#
    );
    // CSV carries no binary column, as for PostgreSQL.
    assert!(relation("native-export-csv", object("public", "items", "table")).is_none());
    let (file, count) = relation("native-export-csv", object("public", "item_names", "view")).unwrap();
    assert_eq!((file.as_str(), count), ("id,name\n1,bir\n2,iki\n", 2));
    let (file, count) = relation("native-export-jsonl", object("public", "item_mv", "materialized view")).unwrap();
    assert_eq!((file.as_str(), count), ("{\"id\":1}\n{\"id\":2}\n", 2));
    let (_, count) = relation("native-export-csv", object("public", "nopk", "table")).unwrap();
    assert_eq!(count, 60);
    // The grid's rules apply to an export of a relation; a query export binds its values.
    let (file, _) = server
        .export("native-export-csv", |value| {
            value["object"] = object("public", "pairs", "table");
            value["browse"] = json!({"page": 0, "filters": [{"column": "b", "value": "x"}], "sorts": [{"column": "v", "descending": true}]});
        })
        .unwrap();
    assert_eq!(file, "a,b,v\n2,x,30\n1,x,10\n");
    let (file, count) = server
        .export("native-export-csv", |value| {
            value["sql"] = "SELECT id FROM items WHERE name = {{name}}".into();
            value["parameters"] = json!({"name": {"kind": "text", "text": "bir"}});
        })
        .unwrap();
    assert_eq!((file.as_str(), count), ("id\n1\n", 1));
    assert!(server.export("native-export-csv", |value| value["sql"] = "SELECT * FROM [DELETE FROM items RETURNING id]".into()).is_none());
}

/// Every operation not verified against CockroachDB, and every connection it was not verified over, is refused
/// before connecting.
fn refusals(server: &Server) {
    let table = object("public", "items", "table");
    for (operation, extra) in [
        ("native-schema-names", json!({})),
        ("native-schema-snapshot", json!({"schema_name": "public"})),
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
    // Writes: a writable connection, row edits and SQL writes.
    let writable = |value: &mut Value| value["source"]["read_only"] = false.into();
    assert_eq!(server.send("verify-profile", writable), r#"{"error":"Invalid database request."}"#);
    let plan = server.send("plan", |value| {
        writable(value);
        value["object"] = object("public", "items", "table");
        value["changes"] = json!([]);
        value["write_environment"] = "development".into();
    });
    assert_eq!(plan, r#"{"error":"Invalid database request."}"#);
    let write = server.send("native-sql-write-review", |value| {
        writable(value);
        value["sql"] = "DELETE FROM items".into();
    });
    assert!(write.contains("invalid_request") || write == r#"{"error":"Invalid database request."}"#, "{write}");
    // Recovery: CockroachDB has its own BACKUP, which the companion does not drive.
    let backup = run(&rust_driver(), &["--native-protocol=32", "native-postgres-backup"], &server.request("native-postgres-backup", |_| {}), true);
    assert_ne!(backup.code, Some(0), "{}", backup.stdout);
    // Connections: SSH hops and client certificates were not verified against CockroachDB.
    for edit in [
        (|value: &mut Value| value["source"]["ssh_bastion"] = "jump".into()) as fn(&mut Value),
        |value: &mut Value| value["source"]["client_certificate_pem"] = "x".into(),
        |value: &mut Value| value["source"]["local_plaintext"] = true.into(),
    ] {
        assert_eq!(server.send("objects", edit), r#"{"error":"Invalid database request."}"#);
    }
    assert_eq!(server.sql("SELECT count(*) FROM app.items").unwrap(), "count\n2\n");
}

/// CockroachDB asks a contended serializable transaction to be retried (40001). The companion never retries: it
/// reports the retry and the user runs the read again.
fn retries(server: &Server) {
    let retry = |value: &mut Value| {
        value["source"]["user"] = "retry".into();
        value["source"]["password"] = RETRY_PASSWORD.into();
    };
    assert_eq!(issue(&server.json("verify-profile", retry)), "transaction_retry");
    let reply = server.json("query", |value| {
        retry(value);
        value["sql"] = "SELECT id FROM items".into();
    });
    assert_eq!(issue(&reply), "transaction_retry");
    let reply = server.json("open-object", |value| {
        retry(value);
        value["object"] = object("public", "items", "table");
    });
    assert_eq!(issue(&reply), "transaction_retry");
    // An enum column makes the client look its type up inside the aborted transaction first: the server then reports
    // the abort (25P02) instead of the retry, which reads as a plain failure. Nothing is retried either way.
    let reply = server.json("query", |value| {
        retry(value);
        value["sql"] = "SELECT m FROM items".into();
    });
    assert_eq!(issue(&reply), "failed");
}
