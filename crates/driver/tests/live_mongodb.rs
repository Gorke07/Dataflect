//! Tests against a real MongoDB: a disposable MongoDB 8 container (`DATAFLECT_TEST_MONGODB_IMAGE`, else `mongo:8`)
//! serving only TLS (`--tlsMode requireTLS`) with a certificate from a CA made here, with authentication on, run with
//! `docker` (`DATAFLECT_TEST_DOCKER` names another binary). The image is never pulled here: without Docker or the image
//! the tests skip with a visible line, unless `DATAFLECT_REQUIRE_TOOLS=1`.
//!
//! MongoDB has no Go reference: every reply is checked against what the fixture holds.

mod common;

use std::io::Read;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{certificates, run, run_timed, rust_driver};
use serde_json::{Value, json};

const IMAGE: &str = "mongo:8";
const ADMIN_PASSWORD: &str = "Admin-Secret-1";
const READER_PASSWORD: &str = "Reader-Secret-1";
const WRITER_PASSWORD: &str = "Writer-Secret-1";
const NARROW_PASSWORD: &str = "Narrow-Secret-1";

/// The logins, made through the localhost exception before any user exists:
///
/// - `admin` (root) administers the fixture and is never used by the driver.
/// - `reader` may read every database, as a read-only profile's login would.
/// - `writer` may write every database: the refusal tests run as this login, so only the driver keeps them read-only,
///   and the fixture is checked afterwards for writes.
/// - `narrow`, defined in `app`, may read only the `public` database.
const USERS: &str = r#"
const admin = db.getSiblingDB("admin");
admin.createUser({user: "admin", pwd: "Admin-Secret-1", roles: ["root"]});
"#;

/// The data every test reads, run by `mongosh` as `admin`: heterogeneous documents, every BSON type the shell can
/// write (with Int64 and Decimal128 extremes, binary subtypes and a date before 1970), a view, a capped, a time
/// series and a validated collection, indexes, 1200 documents to page through, `_id`s of several types, and two more
/// databases.
const FIXTURE: &str = r#"
const admin = db.getSiblingDB("admin");
admin.createUser({user: "reader", pwd: "Reader-Secret-1", roles: ["readAnyDatabase"]});
admin.createUser({user: "writer", pwd: "Writer-Secret-1", roles: ["readWriteAnyDatabase", "dbAdminAnyDatabase"]});
db.getSiblingDB("app").createUser({user: "narrow", pwd: "Narrow-Secret-1", roles: [{role: "read", db: "public"}]});
const app = db.getSiblingDB("app");
app.people.insertMany([
  {_id: 1, name: "Ada", age: 36, tags: ["math", "code"], address: {city: "London"}},
  {_id: 2, name: "Grace", age: 85},
  {_id: 3, email: "x@example.com", active: true},
  {_id: 4, name: "=1+2", age: null},
]);
app.people.createIndex({age: -1, name: 1}, {name: "age_name"});
app.people.createIndex({email: 1}, {unique: true, sparse: true});
app.types.insertOne({
  _id: "all",
  oid: ObjectId("56e1fc72e0c917e9c4714161"),
  long_max: NumberLong("9223372036854775807"),
  long_min: NumberLong("-9223372036854775808"),
  long_unsafe: NumberLong("9007199254740993"),
  int_min: NumberInt(-2147483648),
  double: 1.5,
  big_double: 1e300,
  dec: NumberDecimal("1.10"),
  dec_max: NumberDecimal("9.999999999999999999999999999999999E+6144"),
  dec_tiny: NumberDecimal("-1E-6176"),
  dec_nan: NumberDecimal("NaN"),
  moon: ISODate("1969-07-20T20:17:40Z"),
  leap: ISODate("2024-02-29T12:00:00.123Z"),
  ts: Timestamp({t: 1700000000, i: 7}),
  uuid: UUID("73ffd264-44b3-4c69-90e8-e7d1dfc035d4"),
  bin: BinData(0, "AQID"),
  bin_user: BinData(128, "/w=="),
  regex: /a+b/i,
  min: MinKey(),
  max: MaxKey(),
  nothing: null,
  nested: {a: [1, {b: "c"}]},
  flag: false,
  text: "merhaba dünya",
  code: Code("function () { return 1; }"),
});
app.createCollection("log", {capped: true, size: 65536, max: 100});
app.log.insertMany([{_id: 1, line: "first"}, {_id: 2, line: "second"}]);
app.createCollection("metrics", {timeseries: {timeField: "ts", metaField: "sensor", granularity: "minutes"}});
app.metrics.insertMany([
  {ts: ISODate("2024-01-01T00:00:00Z"), sensor: "a", value: 1},
  {ts: ISODate("2024-01-01T00:01:00Z"), sensor: "a", value: 2},
  {ts: ISODate("2024-01-01T00:00:00Z"), sensor: "b", value: 3},
]);
app.createView("adults", "people", [{$match: {age: {$gte: 18}}}, {$project: {name: 1, age: 1}}]);
app.createCollection("validated", {validator: {$jsonSchema: {required: ["name"]}}, validationLevel: "strict", validationAction: "error"});
const big = [];
for (let i = 1; i <= 1200; i++) big.push({_id: i, n: i, even: i % 2 == 0});
app.big.insertMany(big);
const mixed = [];
for (let i = 1; i <= 60; i++) mixed.push({_id: i, kind: "number"});
for (let i = 1; i <= 60; i++) mixed.push({_id: "s" + String(i).padStart(3, "0"), kind: "string"});
for (let i = 1; i <= 10; i++) mixed.push({_id: ObjectId("56e1fc72e0c917e9c47141" + String(i).padStart(2, "0")), kind: "objectId"});
for (let i = 1; i <= 5; i++) mixed.push({_id: new Date(Date.UTC(2020, 0, i)), kind: "date"});
mixed.push({_id: NumberDecimal("60.5"), kind: "number"});
mixed.push({_id: {k: 1}, kind: "object"});
app.mixed.insertMany(mixed);
db.getSiblingDB("other").things.insertOne({_id: 1, x: "y"});
db.getSiblingDB("public").notes.insertOne({_id: 1, text: "açık"});
print("FIXTURE-LOADED");
"#;

fn docker() -> PathBuf {
    std::env::var_os("DATAFLECT_TEST_DOCKER").map_or_else(|| PathBuf::from("docker"), PathBuf::from)
}

fn image() -> String {
    std::env::var("DATAFLECT_TEST_MONGODB_IMAGE").unwrap_or_else(|_| IMAGE.to_owned())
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
    _dir: tempfile::TempDir,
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
        let conf = dir.path().join("conf");
        std::fs::create_dir(&conf).unwrap();
        // mongod reads the certificate and its key from one file.
        let combined = std::fs::read_to_string(dir.path().join("server.pem")).unwrap() + &std::fs::read_to_string(dir.path().join("server.key")).unwrap();
        std::fs::write(conf.join("server.pem"), combined).unwrap();
        std::fs::copy(dir.path().join("ca.pem"), conf.join("ca.pem")).unwrap();
        std::fs::write(conf.join("users.js"), USERS).unwrap();
        std::fs::write(conf.join("fixture.js"), FIXTURE).unwrap();
        // The container's mongodb user reads the key through the bind mount; it is a throwaway test key.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for entry in std::fs::read_dir(&conf).unwrap() {
                std::fs::set_permissions(entry.unwrap().path(), std::fs::Permissions::from_mode(0o644)).unwrap();
            }
            std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let port = free_port();
        let name = format!("dataflect-mongodb-test-{}-{port}", std::process::id());
        let publish = format!("127.0.0.1:{port}:27017");
        let mount = format!("{}:/conf:ro", conf.display());
        // `enableTestCommands` allows the fail points the timeout test uses.
        let started = docker_output(
            &[
                "run",
                "-d",
                "--rm",
                "--name",
                &name,
                "-p",
                &publish,
                "-v",
                &mount,
                &image,
                "--auth",
                "--bind_ip_all",
                "--tlsMode",
                "requireTLS",
                "--tlsCertificateKeyFile",
                "/conf/server.pem",
                // mongod 8 needs a chain of trust even when clients present no certificate.
                "--tlsCAFile",
                "/conf/ca.pem",
                "--tlsAllowConnectionsWithoutCertificates",
                "--setParameter",
                "enableTestCommands=1",
            ],
            Duration::from_secs(60),
        );
        let ca = std::fs::read_to_string(dir.path().join("ca.pem")).unwrap();
        let other_ca = std::fs::read_to_string(dir.path().join("other-ca.pem")).unwrap();
        let server = Self { name, port, ca, other_ca, _dir: dir };
        assert!(started.is_some(), "the MongoDB container did not start");
        let deadline = Instant::now() + Duration::from_secs(90);
        while server.shell(None, "db.adminCommand({ping: 1}).ok").trim() != "1" {
            let logs = docker_output(&["logs", "--tail", "40", &server.name], Duration::from_secs(20)).unwrap_or_default();
            assert!(Instant::now() < deadline, "MongoDB did not become ready:\n{logs}");
            std::thread::sleep(Duration::from_millis(500));
        }
        let users = server.shell_file(None, "/conf/users.js");
        assert!(!users.contains("Error"), "the administrator was not created:\n{users}");
        let loaded = server.shell_file(Some(ADMIN_PASSWORD), "/conf/fixture.js");
        assert!(loaded.contains("FIXTURE-LOADED"), "the fixture did not load:\n{loaded}");
        Some(server)
    }

    fn shell_args<'a>(&'a self, password: Option<&'a str>) -> Vec<&'a str> {
        let mut args = vec!["exec", &self.name, "mongosh", "--quiet", "--tls", "--tlsCAFile", "/conf/ca.pem", "--host", "127.0.0.1"];
        if let Some(password) = password {
            args.extend(["-u", "admin", "-p", password, "--authenticationDatabase", "admin"]);
        }
        args
    }

    /// The output of a `mongosh --eval`, as `admin` once the fixture has its users.
    fn shell(&self, password: Option<&str>, script: &str) -> String {
        let mut args = self.shell_args(password);
        args.extend(["--eval", script]);
        docker_run(&args, Duration::from_secs(60)).map(|(_, text)| text).unwrap_or_default()
    }

    fn shell_file(&self, password: Option<&str>, file: &str) -> String {
        let mut args = self.shell_args(password);
        args.push(file);
        docker_run(&args, Duration::from_secs(120)).map(|(_, text)| text).unwrap_or_default()
    }

    fn admin(&self, script: &str) -> String {
        self.shell(Some(ADMIN_PASSWORD), script).trim().to_owned()
    }

    fn request(&self, operation: &str, edit: impl FnOnce(&mut Value)) -> Vec<u8> {
        let mut value = json!({
            "operation": operation,
            "source": {
                "engine": "mongodb",
                "host": "127.0.0.1",
                "port": self.port,
                "database": "admin",
                "user": "reader",
                "password": READER_PASSWORD,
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

    /// A console command's reply.
    fn console(&self, text: &str) -> Value {
        self.json("query", |value| value["sql"] = text.into())
    }

    /// One page of an object, with the grid's settings.
    fn open(&self, schema: &str, name: &str, kind: &str, browse: Value) -> Value {
        self.json("open-object", |value| {
            value["object"] = object(schema, name, kind);
            value["browse"] = browse;
        })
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

fn page(page: u64) -> Value {
    json!({"filters": [], "sorts": [], "page": page})
}

fn issue(reply: &Value) -> &str {
    reply["native_read_issue"]["code"].as_str().unwrap_or_else(|| panic!("no read issue: {reply}"))
}

fn cell(text: &str) -> Value {
    json!({"kind": "text", "text": text})
}

fn absent() -> Value {
    json!({"kind": "null", "text": ""})
}

fn columns(reply: &Value) -> Vec<&str> {
    reply["grid"]["columns"].as_array().unwrap_or_else(|| panic!("no grid: {reply}")).iter().map(|column| column.as_str().unwrap()).collect()
}

fn column<'a>(reply: &'a Value, index: usize) -> Vec<&'a str> {
    let rows = reply["grid"]["rows"].as_array().unwrap_or_else(|| panic!("no rows: {reply}"));
    rows.iter().map(|row| row[index]["text"].as_str().unwrap_or_else(|| panic!("no cell {index}: {reply}"))).collect()
}

/// The cell under `name` in the first row.
fn first<'a>(reply: &'a Value, name: &str) -> &'a Value {
    let index = columns(reply).iter().position(|column| *column == name).unwrap_or_else(|| panic!("no column {name}: {reply}"));
    &reply["grid"]["rows"][0][index]
}

/// Whether the driver refused the request as one it does not take.
fn refused(reply: &str) -> bool {
    reply == r#"{"error":"Invalid database request."}"#
}

fn login(user: &str, password: &str, database: &str) -> impl FnOnce(&mut Value) {
    let (user, password, database) = (user.to_owned(), password.to_owned(), database.to_owned());
    move |value: &mut Value| {
        value["source"]["user"] = user.into();
        value["source"]["password"] = password.into();
        value["source"]["database"] = database.into();
    }
}

#[test]
fn mongodb_reads_its_collections() {
    let Some(server) = Server::start() else { return };
    connections(&server);
    catalog(&server);
    values(&server);
    paging(&server);
    filters(&server);
    structures(&server);
    console(&server);
    exports(&server);
    permissions(&server);
    refusals(&server);
    timeout(&server);
}

/// Verified TLS with the fixture's CA, the login and its authentication database, and a MongoDB release the driver
/// reads.
fn connections(server: &Server) {
    assert_eq!(server.send("verify-profile", |_| {}), r#"{"profile_verified":true}"#);
    let wrong_ca = server.other_ca.clone();
    assert_eq!(issue(&server.json("verify-profile", |value| value["source"]["ca_certificate_pem"] = wrong_ca.into())), "tls_failed");
    // Without a CA bundle the system trust store does not know the fixture's CA either.
    assert_eq!(
        issue(&server.json("verify-profile", |value| {
            value["source"].as_object_mut().unwrap().remove("ca_certificate_pem");
        })),
        "tls_failed"
    );
    assert_eq!(issue(&server.json("verify-profile", |value| value["source"]["password"] = "wrong".into())), "authentication_failed");
    assert_eq!(issue(&server.json("verify-profile", |value| value["source"]["user"] = "nobody".into())), "authentication_failed");
    // `reader` is defined in `admin`, not in `app`.
    assert_eq!(issue(&server.json("verify-profile", |value| value["source"]["database"] = "app".into())), "authentication_failed");
    assert_eq!(server.send("verify-profile", login("narrow", NARROW_PASSWORD, "app")), r#"{"profile_verified":true}"#);
    // Nothing listens on the port any more.
    let closed = free_port();
    assert_eq!(issue(&server.json("verify-profile", |value| value["source"]["port"] = closed.into())), "connection_failed");
    // A writable profile, a client certificate and an SSH hop are not read by this driver.
    assert!(refused(&server.send("verify-profile", |value| value["source"]["read_only"] = false.into())));
    assert!(refused(&server.send("verify-profile", |value| value["source"]["ssh_bastion"] = "jump".into())));
    // The server's release is MongoDB 8.x.
    let version = server.admin("db.version()");
    assert!(version.starts_with("8."), "{version}");
}

/// Databases as schemas, collections and views as objects; the server's own databases and `system.*` are not listed.
fn catalog(server: &Server) {
    let listed = server.json("objects", |_| {});
    assert_eq!(
        listed,
        json!({"objects": [
            object("app", "adults", "view"),
            object("app", "big", "collection"),
            object("app", "log", "collection"),
            object("app", "metrics", "time series"),
            object("app", "mixed", "collection"),
            object("app", "people", "collection"),
            object("app", "types", "collection"),
            object("app", "validated", "collection"),
            object("other", "things", "collection"),
            object("public", "notes", "collection"),
        ]})
    );
    let search = |text: &str| server.json("search-objects", |value| value["object_search"] = json!({"query": text}));
    assert_eq!(search("PEO"), json!({"objects": [object("app", "people", "collection")]}));
    // A regular expression character is matched as itself.
    assert_eq!(search("."), json!({}));
    assert_eq!(
        search("i"),
        json!({"objects": [object("app", "big", "collection"), object("app", "metrics", "time series"), object("app", "mixed", "collection"), object("app", "validated", "collection"), object("other", "things", "collection")]})
    );
    let lookup = |schema: &str, name: &str| server.json("lookup-object", |value| value["object"] = json!({"schema": schema, "name": name}));
    assert_eq!(lookup("app", "people"), json!({"objects": [object("app", "people", "collection")]}));
    assert_eq!(lookup("app", "adults"), json!({"objects": [object("app", "adults", "view")]}));
    assert_eq!(lookup("app", "missing"), json!({}));
    assert_eq!(lookup("app", "system.views"), json!({}));
}

/// Heterogeneous documents as a grid, and every BSON type as exact Extended JSON.
fn values(server: &Server) {
    let people = server.open("app", "people", "collection", page(0));
    assert_eq!(columns(&people), ["_id", "name", "age", "tags", "address", "email", "active"]);
    assert_eq!(
        people["grid"]["rows"],
        json!([
            [cell("1"), cell("\"Ada\""), cell("36"), cell(r#"["math", "code"]"#), cell(r#"{"city": "London"}"#), absent(), absent()],
            [cell("2"), cell("\"Grace\""), cell("85"), absent(), absent(), absent(), absent()],
            [cell("3"), absent(), absent(), absent(), absent(), cell("\"x@example.com\""), cell("true")],
            [cell("4"), cell("\"=1+2\""), cell("null"), absent(), absent(), absent(), absent()],
        ])
    );
    assert_eq!(people["time_order"], json!({"column": "_id"}));
    let types = server.open("app", "types", "collection", page(0));
    for (name, text) in [
        ("_id", "\"all\""),
        ("oid", r#"{"$oid": "56e1fc72e0c917e9c4714161"}"#),
        ("long_max", "9223372036854775807"),
        ("long_min", "-9223372036854775808"),
        ("long_unsafe", "9007199254740993"),
        ("int_min", "-2147483648"),
        ("double", "1.5"),
        ("big_double", "1.0E+300"),
        ("dec", r#"{"$numberDecimal": "1.10"}"#),
        ("dec_max", r#"{"$numberDecimal": "9.999999999999999999999999999999999E+6144"}"#),
        ("dec_tiny", r#"{"$numberDecimal": "-1E-6176"}"#),
        ("dec_nan", r#"{"$numberDecimal": "NaN"}"#),
        ("moon", r#"{"$date": {"$numberLong":"-14182940000"}}"#),
        ("leap", r#"{"$date": "2024-02-29T12:00:00.123Z"}"#),
        ("ts", r#"{"$timestamp": {"t":1700000000,"i":7}}"#),
        ("uuid", r#"{"$binary": {"base64":"c//SZESzTGmQ6OfR38A11A==","subType":"04"}}"#),
        ("bin", r#"{"$binary": {"base64":"AQID","subType":"00"}}"#),
        ("bin_user", r#"{"$binary": {"base64":"/w==","subType":"80"}}"#),
        ("regex", r#"{"$regularExpression": {"pattern":"a+b","options":"i"}}"#),
        ("min", r#"{"$minKey":1}"#),
        ("max", r#"{"$maxKey":1}"#),
        ("nothing", "null"),
        ("nested", r#"{"a": [1, {"b": "c"}]}"#),
        ("flag", "false"),
        ("text", "\"merhaba dünya\""),
        ("code", r#"{"$code": "function () { return 1; }"}"#),
    ] {
        assert_eq!(first(&types, name), &cell(text), "{name}");
    }
    // A capped collection, a view and a time series collection open too; a view and a time series collection page
    // without an `_id` cursor.
    assert_eq!(column(&server.open("app", "log", "collection", page(0)), 1), ["\"first\"", "\"second\""]);
    let adults = server.open("app", "adults", "view", page(0));
    assert_eq!(columns(&adults), ["_id", "name", "age"]);
    // A view's documents come in the server's order.
    let mut names = column(&adults, 1);
    names.sort_unstable();
    assert_eq!(names, ["\"Ada\"", "\"Grace\""]);
    assert!(adults.get("time_order").is_none(), "{adults}");
    let metrics = server.open("app", "metrics", "time series", page(0));
    assert_eq!(metrics["grid"]["rows"].as_array().unwrap().len(), 3);
    assert!(columns(&metrics).contains(&"sensor") && columns(&metrics).contains(&"ts"), "{metrics}");
    // An empty collection shows `_id`.
    assert_eq!(
        server.open("app", "validated", "collection", page(0))["grid"],
        json!({"columns": ["_id"], "rows": [], "more_rows": false, "hidden_columns": 0})
    );
    // A kind MongoDB does not have is refused before any traffic.
    assert_eq!(issue(&server.open("app", "people", "table", page(0))), "failed");
}

/// The `_id` keyset through 1200 documents and across `_id` types, skipping for sorted pages and views.
fn paging(server: &Server) {
    let mut seen: Vec<String> = Vec::new();
    let mut browse = page(0);
    let mut pages = 0;
    loop {
        let reply = server.open("app", "big", "collection", browse.clone());
        seen.extend(column(&reply, 0).into_iter().map(str::to_owned));
        pages += 1;
        let Some(next) = reply["time_order"].get("next") else {
            assert_eq!(reply["grid"]["more_rows"], false, "{reply}");
            break;
        };
        assert_eq!(reply["grid"]["more_rows"], true);
        browse = json!({"filters": [], "sorts": [], "page": pages, "after": next});
    }
    assert_eq!(pages, 24);
    assert_eq!(seen, (1..=1200).map(|id| id.to_string()).collect::<Vec<_>>());

    let mut seen: Vec<String> = Vec::new();
    let mut browse = page(0);
    let mut pages = 0;
    loop {
        let reply = server.open("app", "mixed", "collection", browse.clone());
        seen.extend(column(&reply, 0).into_iter().map(str::to_owned));
        pages += 1;
        let Some(next) = reply["time_order"].get("next") else { break };
        browse = json!({"filters": [], "sorts": [], "page": pages, "after": next});
    }
    assert_eq!(seen.len(), 137, "{seen:?}");
    // BSON order: numbers (with the decimal among them), strings, objects, ObjectIds, dates.
    assert_eq!(&seen[59..62], ["60", r#"{"$numberDecimal": "60.5"}"#, "\"s001\""]);
    assert_eq!(seen[121], r#"{"k": 1}"#);
    assert_eq!(seen[122], r#"{"$oid": "56e1fc72e0c917e9c4714101"}"#);
    assert_eq!(seen[136], r#"{"$date": "2020-01-05T00:00:00.000Z"}"#);

    // A sorted page skips, with `_id` breaking ties, and has no cursor.
    let sorted = server.open("app", "big", "collection", json!({"filters": [], "sorts": [{"column": "even", "descending": true}], "page": 2}));
    assert!(sorted.get("time_order").is_none());
    assert_eq!(column(&sorted, 0)[..3], ["202", "204", "206"]);
    // Past the skip cap.
    assert_eq!(issue(&server.open("app", "big", "collection", json!({"filters": [], "sorts": [{"column": "n", "descending": true}], "page": 201}))), "failed");
    // A later page without a cursor skips by `_id`.
    assert_eq!(column(&server.open("app", "big", "collection", page(3)), 0)[0], "151");
    // A cursor from another collection's `_id` type still pages.
    let after = json!({"filters": [], "sorts": [], "page": 1, "after": {"time": "{\"$numberLong\":\"1198\"}", "skip": 0}});
    assert_eq!(column(&server.open("app", "big", "collection", after), 0), ["1199", "1200"]);
}

/// The grid's search box as an Extended JSON filter document, read-only operators only.
fn filters(server: &Server) {
    let filtered = |filter: &str| server.open("app", "people", "collection", json!({"filters": [], "sorts": [], "page": 0, "search": filter}));
    assert_eq!(column(&filtered(r#"{"age": {"$gte": 40}}"#), 0), ["2"]);
    assert_eq!(column(&filtered(r#"{"name": {"$regex": "^g", "$options": "i"}}"#), 0), ["2"]);
    assert_eq!(column(&filtered(r#"{"_id": {"$in": [{"$numberLong": "1"}, 3]}}"#), 0), ["1", "3"]);
    assert_eq!(
        column(
            &server.open(
                "app",
                "types",
                "collection",
                json!({"filters": [], "sorts": [], "page": 0, "search": r#"{"moon": {"$lt": {"$date": "1970-01-01T00:00:00Z"}}}"#})
            ),
            0
        ),
        ["\"all\""]
    );
    assert_eq!(column(&filtered(r#"{"$expr": {"$gt": ["$age", 50]}}"#), 0), ["2"]);
    assert_eq!(issue(&filtered(r#"{"$where": "true"}"#)), "mongodb_command_refused");
    assert_eq!(issue(&filtered(r#"{"$expr": {"$function": {"body": "function() { return true; }", "args": [], "lang": "js"}}}"#)), "mongodb_command_refused");
    assert_eq!(issue(&filtered("{name: 1}")), "syntax_error");
    // An operator the server does not know.
    assert_eq!(issue(&filtered(r#"{"age": {"$bogus": 1}}"#)), "syntax_error");
    // The filter and the keyset together.
    let even = |page_number: u64, after: Option<Value>| {
        let mut browse = json!({"filters": [], "sorts": [], "page": page_number, "search": r#"{"even": true}"#});
        if let Some(after) = after {
            browse["after"] = after;
        }
        server.open("app", "big", "collection", browse)
    };
    let first_page = even(0, None);
    assert_eq!(column(&first_page, 0)[49], "100");
    let second = even(1, Some(first_page["time_order"]["next"].clone()));
    assert_eq!(column(&second, 0)[0], "102");
}

/// Sampled fields with their types, indexes and the collection's options.
fn structures(server: &Server) {
    let structure =
        |schema: &str, name: &str, kind: &str| server.json("relation-structure", |value| value["object"] = object(schema, name, kind))["structure"].clone();
    let people = structure("app", "people", "collection");
    assert_eq!(people["columns"][0], json!({"name": "_id", "data_type": "int", "nullable": false, "primary_key": 1, "identity": false, "generated": false}));
    assert_eq!(
        people["columns"][2],
        json!({"name": "age", "data_type": "int, null", "nullable": true, "primary_key": 0, "identity": false, "generated": false})
    );
    let details = &people["mongodb"];
    assert_eq!(details["type"], "collection");
    assert_eq!(details["estimated_count"], 4);
    assert_eq!(details["sampled"], 4);
    assert_eq!(details["fields"][2], json!({"name": "age", "count": 3, "types": [{"type": "int", "count": 2}, {"type": "null", "count": 1}]}));
    let indexes = people["indexes"].as_array().unwrap();
    let parts: Vec<(&str, &str, &str, &str)> = indexes
        .iter()
        .map(|part| {
            (part["name"].as_str().unwrap(), part["kind"].as_str().unwrap(), part["key_part"]["text"].as_str().unwrap(), part["method"].as_str().unwrap())
        })
        .collect();
    assert_eq!(
        parts,
        [
            ("_id_", "Unique", "_id", "btree"),
            ("age_name", "Index", "age DESC", "btree"),
            ("age_name", "Index", "name", "btree"),
            ("email_1", "Unique", "email", "btree")
        ]
    );
    assert_eq!(indexes[3]["details"], "sparse");
    let log = structure("app", "log", "collection");
    assert_eq!(log["mongodb"]["capped"], json!({"size": 65536, "max": 100}));
    let metrics = structure("app", "metrics", "time series");
    assert_eq!(metrics["mongodb"]["type"], "timeseries");
    assert_eq!(metrics["mongodb"]["timeseries"], json!({"time_field": "ts", "meta_field": "sensor", "granularity": "minutes"}));
    assert!(metrics["mongodb"].get("estimated_count").is_none());
    let adults = structure("app", "adults", "view");
    assert_eq!(adults["mongodb"]["view_on"], "people");
    assert!(adults["mongodb"]["pipeline"]["text"].as_str().unwrap().contains("\"$gte\": 18"), "{adults}");
    assert_eq!(adults["indexes"], json!([]));
    assert_eq!(adults["columns"][0]["primary_key"], 0);
    let validated = structure("app", "validated", "collection");
    assert!(validated["mongodb"]["validator"]["text"].as_str().unwrap().contains("$jsonSchema"), "{validated}");
    assert_eq!(validated["mongodb"]["validation_level"], "strict");
    assert_eq!(validated["mongodb"]["sampled"], 0);
    assert_eq!(validated["columns"], json!([]));
    let types = structure("app", "types", "collection");
    let names: Vec<&str> = types["mongodb"]["fields"].as_array().unwrap().iter().map(|field| field["types"][0]["type"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        [
            "string",
            "objectId",
            "long",
            "long",
            "long",
            "int",
            "double",
            "double",
            "decimal",
            "decimal",
            "decimal",
            "decimal",
            "date",
            "date",
            "timestamp",
            "binData",
            "binData",
            "binData",
            "regex",
            "minKey",
            "maxKey",
            "null",
            "object",
            "bool",
            "string",
            "javascript"
        ]
    );
}

/// The read-only console: the mini syntax and command documents, their plans, and their results as documents.
fn console(server: &Server) {
    // The profile's database is `admin`; these read `app`.
    let app = |text: &str| server.console(&text.replacen("db.", "db.getSiblingDB(\"app\").", 1));
    let found = app(r#"db.people.find({"age": {"$gt": 30}}, {"name": 1}).sort({"age": -1}).limit(5)"#);
    assert_eq!(found["grid"]["columns"], json!(["_id", "name"]));
    assert_eq!(found["grid"]["rows"], json!([[cell("2"), cell("\"Grace\"")], [cell("1"), cell("\"Ada\"")]]));
    assert!(found["query_elapsed_ms"].is_u64());
    assert_eq!(app(r#"db.people.findOne({"_id": 3})"#)["grid"]["rows"][0][0], cell("3"));
    let grouped = app(r#"db.mixed.aggregate([{"$group": {"_id": "$kind", "n": {"$sum": 1}}}, {"$sort": {"_id": 1}}])"#);
    assert_eq!(
        grouped["grid"]["rows"],
        json!([
            [cell("\"date\""), cell("5")],
            [cell("\"number\""), cell("61")],
            [cell("\"object\""), cell("1")],
            [cell("\"objectId\""), cell("10")],
            [cell("\"string\""), cell("60")]
        ])
    );
    assert_eq!(
        app(r#"db.big.countDocuments({"even": true})"#)["grid"],
        json!({"columns": ["count"], "rows": [[cell("600")]], "more_rows": false, "hidden_columns": 0})
    );
    assert_eq!(app("db.big.estimatedDocumentCount()")["grid"]["rows"], json!([[cell("1200")]]));
    let distinct = app(r#"db.people.distinct("name")"#);
    let mut names = column(&distinct, 0);
    names.sort_unstable();
    assert_eq!((columns(&distinct), names), (vec!["value"], vec!["\"=1+2\"", "\"Ada\"", "\"Grace\""]));
    assert_eq!(column(&app("db.people.getIndexes()"), 1).len(), 3);
    assert_eq!(app("db.people.stats()")["grid"]["rows"].as_array().unwrap().len(), 1);
    assert_eq!(first(&server.console("db.getSiblingDB(\"app\").stats()"), "db"), &cell("\"app\""));
    assert_eq!(server.console("db.getSiblingDB(\"other\").things.find()")["grid"]["rows"], json!([[cell("1"), cell("\"y\"")]]));
    let names = server.console(r#"db.getSiblingDB("app").getCollectionNames()"#);
    assert_eq!(columns(&names), ["name", "type"]);
    let listed = column(&names, 0);
    assert!(listed.contains(&"\"people\"") && listed.contains(&"\"adults\""), "{names}");
    // Command documents, with `$db`.
    let command = server.console(r#"{"find": "people", "filter": {"_id": {"$lte": 2}}, "projection": {"age": 1}, "$db": "app"}"#);
    assert_eq!(command["grid"]["rows"], json!([[cell("1"), cell("36")], [cell("2"), cell("85")]]));
    assert_eq!(server.console(r#"{"count": "people", "query": {"name": {"$exists": true}}, "$db": "app"}"#)["grid"]["rows"], json!([[cell("3")]]));
    assert_eq!(server.console(r#"{"aggregate": "people", "pipeline": [{"$count": "n"}], "cursor": {}, "$db": "app"}"#)["grid"]["rows"], json!([[cell("4")]]));
    assert_eq!(first(&server.console(r#"{"dbStats": 1, "$db": "app"}"#), "db"), &cell("\"app\""));
    assert_eq!(server.console(r#"{"listIndexes": "big", "$db": "app"}"#)["grid"]["rows"].as_array().unwrap().len(), 1);
    // A collection that does not exist reads as empty; the profile's database is the default.
    assert_eq!(server.console(r#"db.nothing.find()"#)["grid"], json!({"columns": ["_id"], "rows": [], "more_rows": false, "hidden_columns": 0}));
    // The indexes of one that does not exist fail as the server says (NamespaceNotFound).
    assert_eq!(issue(&server.console("db.nothing.getIndexes()")), "failed");
    // More rows than a preview holds.
    let many = server.console(r#"db.getSiblingDB("app").big.find()"#);
    assert_eq!((many["grid"]["rows"].as_array().unwrap().len(), &many["grid"]["more_rows"]), (200, &json!(true)));
    // A plan, never a run: the Explain button and `.explain()`.
    let plan = server.json("explain", |value| value["sql"] = r#"db.getSiblingDB("app").people.find({"age": {"$gt": 30}})"#.into());
    assert_eq!(plan["grid"]["columns"], json!(["plan"]));
    let text: Vec<&str> = column(&plan, 0);
    assert!(text.iter().any(|line| line.contains("\"queryPlanner\"")), "{plan}");
    assert!(text.iter().any(|line| line.contains("IXSCAN")), "{plan}");
    assert!(!text.iter().any(|line| line.contains("executionStats")), "{plan}");
    let inline = server.console(r#"db.getSiblingDB("app").people.aggregate([{"$match": {"age": 36}}]).explain()"#);
    assert_eq!(inline["grid"]["columns"], json!(["plan"]));
    assert_eq!(issue(&server.json("explain", |value| value["sql"] = "db.people.getIndexes()".into())), "mongodb_command_refused");
    // Malformed text and namespaces that cannot exist.
    assert_eq!(issue(&server.console("db.people.find({age: 1})")), "syntax_error");
    assert_eq!(issue(&server.console("show dbs")), "syntax_error");
    assert_eq!(issue(&server.console(r#"db.getSiblingDB("app").people.aggregate([{"$project": {"x": {"$bogus": 1}}}])"#)), "syntax_error");
}

/// CSV and JSON Lines of an object with the grid's filter and sorts, and of a console command.
fn exports(server: &Server) {
    let relation = |format: &str, browse: Value| {
        server.export(format, |value| {
            value["object"] = object("app", "people", "collection");
            value["browse"] = browse;
        })
    };
    let (jsonl, count) = relation("native-export-jsonl", page(0)).unwrap();
    assert_eq!(count, 4);
    assert_eq!(
        jsonl.lines().next().unwrap(),
        r#"{"_id":{"$numberInt":"1"},"name":"Ada","age":{"$numberInt":"36"},"tags":["math","code"],"address":{"city":"London"}}"#
    );
    let (csv, count) = relation("native-export-csv", page(0)).unwrap();
    assert_eq!(count, 4);
    assert_eq!(
        csv,
        "_id,name,age,tags,address,email,active\n1,Ada,36,\"[\"\"math\"\",\"\"code\"\"]\",\"{\"\"city\"\":\"\"London\"\"}\",\\N,\\N\n2,Grace,85,\\N,\\N,\\N,\\N\n3,\\N,\\N,\\N,\\N,x@example.com,true\n4,'=1+2,null,\\N,\\N,\\N,\\N\n"
    );
    let (filtered, count) = relation(
        "native-export-jsonl",
        json!({"filters": [], "sorts": [{"column": "age", "descending": true}], "page": 0, "search": r#"{"age": {"$type": "int"}}"#}),
    )
    .unwrap();
    assert_eq!(count, 2);
    assert!(filtered.starts_with(r#"{"_id":{"$numberInt":"2"}"#), "{filtered}");
    // Every document of a big collection, past one batch.
    let (big, count) = server
        .export("native-export-csv", |value| {
            value["object"] = object("app", "big", "collection");
        })
        .unwrap();
    assert_eq!(count, 1200);
    assert_eq!(big.lines().nth(1200), Some("1200,1200,true"));
    // Exact values in canonical Extended JSON.
    let (types, _) = server
        .export("native-export-jsonl", |value| {
            value["object"] = object("app", "types", "collection");
        })
        .unwrap();
    for exact in [
        r#""long_max":{"$numberLong":"9223372036854775807"}"#,
        r#""dec_max":{"$numberDecimal":"9.999999999999999999999999999999999E+6144"}"#,
        r#""moon":{"$date":{"$numberLong":"-14182940000"}}"#,
        r#""bin_user":{"$binary":{"base64":"/w==","subType":"80"}}"#,
        r#""double":{"$numberDouble":"1.5"}"#,
    ] {
        assert!(types.contains(exact), "{exact} in {types}");
    }
    // A console command's whole result, run again.
    let (console, count) = server
        .export("native-export-jsonl", |value| value["sql"] = r#"db.getSiblingDB("app").big.find({}, {"n": 1}).sort({"_id": -1}).limit(3)"#.into())
        .unwrap();
    assert_eq!(count, 3);
    assert_eq!(
        console,
        "{\"_id\":{\"$numberInt\":\"1200\"},\"n\":{\"$numberInt\":\"1200\"}}\n{\"_id\":{\"$numberInt\":\"1199\"},\"n\":{\"$numberInt\":\"1199\"}}\n{\"_id\":{\"$numberInt\":\"1198\"},\"n\":{\"$numberInt\":\"1198\"}}\n"
    );
    let (distinct, count) = server.export("native-export-csv", |value| value["sql"] = r#"db.getSiblingDB("app").people.distinct("name")"#.into()).unwrap();
    let mut lines: Vec<&str> = distinct.split('\n').collect();
    assert_eq!((lines.remove(0), lines.pop(), count), ("value", Some(""), 3));
    lines.sort_unstable();
    assert_eq!(lines, ["'=1+2", "Ada", "Grace"]);
    // A field first seen after the CSV header was fixed (from the first 1000 documents) fails a CSV export; JSON Lines
    // keeps every field.
    let late = r#"db.getSiblingDB("app").big.aggregate([{"$sort": {"_id": 1}}, {"$set": {"late": {"$cond": [{"$gt": ["$_id", 1100]}, 1, "$$REMOVE"]}}}])"#;
    assert_eq!(server.export("native-export-csv", |value| value["sql"] = late.into()), None);
    let (all, count) = server.export("native-export-jsonl", |value| value["sql"] = late.into()).unwrap();
    assert_eq!(count, 1200);
    assert!(all.lines().last().unwrap().ends_with(r#""late":{"$numberInt":"1"}}"#), "{}", all.lines().last().unwrap());
    // Writes, plans and refused stages export nothing.
    for sql in [r#"db.people.insertOne({})"#, r#"db.people.find().explain()"#, r#"db.people.aggregate([{"$out": "x"}])"#] {
        assert_eq!(server.export("native-export-jsonl", |value| value["sql"] = sql.into()), None, "{sql}");
    }
}

/// A login that may not read a database sees what it may read and a permission issue for the rest.
fn permissions(server: &Server) {
    let narrow = || login("narrow", NARROW_PASSWORD, "app");
    // `narrow` may not list databases: it sees `public`, which its role names, only if the server lists it.
    let listed = server.json("objects", narrow());
    assert_eq!(listed, json!({"objects": [object("public", "notes", "collection")]}));
    let open = |schema: &str, name: &str| {
        server.json("open-object", |value| {
            narrow()(value);
            value["object"] = object(schema, name, "collection");
        })
    };
    assert_eq!(open("public", "notes")["grid"]["rows"], json!([[cell("1"), cell("\"açık\"")]]));
    assert_eq!(issue(&open("app", "people")), "permission_denied");
    assert_eq!(
        issue(&server.json("query", |value| {
            narrow()(value);
            value["sql"] = "db.people.find()".into();
        })),
        "permission_denied"
    );
    assert_eq!(
        issue(&server.json("relation-structure", |value| {
            narrow()(value);
            value["object"] = object("app", "people", "collection");
        })),
        "permission_denied"
    );
}

/// Writes and everything else the console does not read are refused before any traffic, even for a login that may
/// write; and nothing was written.
fn refusals(server: &Server) {
    let writer = || login("writer", WRITER_PASSWORD, "admin");
    let as_writer = |sql: &str| {
        server.json("query", |value| {
            writer()(value);
            value["sql"] = sql.into();
        })
    };
    for sql in [
        r#"db.getSiblingDB("app").people.insertOne({"_id": 9})"#,
        r#"db.getSiblingDB("app").people.deleteMany({})"#,
        r#"db.getSiblingDB("app").people.drop()"#,
        r#"db.getSiblingDB("app").people.aggregate([{"$out": "copied"}])"#,
        r#"db.getSiblingDB("app").people.aggregate([{"$merge": {"into": "copied"}}])"#,
        r#"db.getSiblingDB("app").people.aggregate([{"$match": {"$expr": {"$function": {"body": "function() { return true; }", "args": [], "lang": "js"}}}}])"#,
        r#"db.getSiblingDB("app").people.aggregate([{"$lookup": {"from": "big", "pipeline": [{"$merge": {"into": "copied"}}], "as": "x"}}])"#,
        r#"db.getSiblingDB("app").people.find({"$where": "true"})"#,
        r#"db.getSiblingDB("app").dropDatabase()"#,
        r#"{"insert": "people", "documents": [{"_id": 9}], "$db": "app"}"#,
        r#"{"findAndModify": "people", "query": {}, "remove": true, "$db": "app"}"#,
        r#"{"create": "copied", "$db": "app"}"#,
        r#"{"aggregate": 1, "pipeline": [{"$currentOp": {}}], "cursor": {}}"#,
        r#"{"explain": {"delete": "people", "deletes": [{"q": {}, "limit": 0}]}, "$db": "app"}"#,
        r#"{"hello": 1}"#,
        r#"{"shutdown": 1}"#,
    ] {
        assert_eq!(issue(&as_writer(sql)), "mongodb_command_refused", "{sql}");
    }
    assert_eq!(server.admin(r#"db.getSiblingDB("app").people.countDocuments({})"#), "4");
    assert_eq!(server.admin(r#"db.getSiblingDB("app").getCollectionNames().includes("copied")"#), "false");
    // Operations MongoDB has no read path for are refused as requests.
    for (operation, extra) in [
        ("sql-catalog", json!({})),
        ("object-relationships", json!({"object": object("app", "people", "collection")})),
        ("native-schema-names", json!({})),
        ("native-data-snapshot", json!({"object": object("app", "people", "collection")})),
        ("session-activity", json!({})),
        ("native-query-script", json!({"sql": "db.people.find()", "sql_script": [{"start": 0, "end": 16}]})),
        ("query", json!({"sql": "db.people.find()", "sql_cursor": 3})),
        ("query", json!({"sql": "db.people.find()", "parameters": {"a": {"kind": "text", "value": "1"}}})),
    ] {
        let reply = server.send(operation, |value| {
            for (key, item) in extra.as_object().unwrap() {
                value[key] = item.clone();
            }
        });
        // Some operations answer their refusal in their own reply field.
        let own = serde_json::from_str::<Value>(&reply).ok().and_then(|value| {
            let fields = value.as_object()?.clone();
            (fields.len() == 1).then(|| fields.values().next().unwrap() == &json!({"code": "invalid_request"}))
        });
        assert!(refused(&reply) || own == Some(true), "{operation}: {reply}");
    }
}

/// The operation budget, the server's own time limit and cancellation.
fn timeout(server: &Server) {
    // `maxTimeMS` is sent with every read: a server that runs out of it answers code 50.
    assert_eq!(server.admin(r#"db.adminCommand({configureFailPoint: "maxTimeAlwaysTimeOut", mode: "alwaysOn"}).ok"#), "1");
    assert_eq!(issue(&server.console(r#"db.getSiblingDB("app").people.find()"#)), "timeout");
    assert_eq!(server.admin(r#"db.adminCommand({configureFailPoint: "maxTimeAlwaysTimeOut", mode: "off"}).ok"#), "1");
    // A server that holds the read past the budget.
    let block = r#"db.adminCommand({configureFailPoint: "failCommand", mode: "alwaysOn", data: {failCommands: ["find"], blockConnection: true, blockTimeMS: 40000, appName: "Dataflect"}}).ok"#;
    assert_eq!(server.admin(block), "1");
    let started = Instant::now();
    assert_eq!(issue(&server.console(r#"db.getSiblingDB("app").people.find()"#)), "timeout");
    let took = started.elapsed();
    assert!((Duration::from_secs(10)..Duration::from_secs(20)).contains(&took), "{took:?}");
    let request = server.request("query", |value| value["sql"] = r#"db.getSiblingDB("app").people.find()"#.into());
    let (outcome, took) = run_timed(&rust_driver(), &["--native-protocol=32", "query"], &request, true, Some(Duration::from_millis(1500)), &[]);
    assert!(outcome.stdout.ends_with("{\"native_read_issue\":{\"code\":\"cancelled\"}}\n"), "{:?}", outcome.stdout);
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert_eq!(server.admin(r#"db.adminCommand({configureFailPoint: "failCommand", mode: "off"}).ok"#), "1");
    assert_eq!(server.console(r#"db.getSiblingDB("app").people.countDocuments({})"#)["grid"]["rows"], json!([[cell("4")]]));
}
