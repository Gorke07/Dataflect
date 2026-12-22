//! Tests against a real Redis: a disposable Redis 8 container (`DATAFLECT_TEST_REDIS_IMAGE`, else `redis:8`) serving
//! only TLS on 6379 (`port 0`) with a certificate from a CA made here, run with `docker` (`DATAFLECT_TEST_DOCKER` names
//! another binary). The image is never pulled here: without Docker or the image the tests skip with a visible line,
//! unless `DATAFLECT_REQUIRE_TOOLS=1`.
//!
//! Redis has no Go reference: every reply is checked against what the fixture holds.

mod common;

use std::io::Read;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{certificates, run, run_timed, rust_driver};
use serde_json::{Value, json};

const IMAGE: &str = "redis:8";
const ADMIN_PASSWORD: &str = "Admin-Secret-1";
const READER_PASSWORD: &str = "Reader-Secret-1";

/// TLS only, and the logins the tests use:
///
/// - `default` administers the fixture and is never used by the driver.
/// - `reader` may read every key, list the databases and ask `COMMAND INFO`, as a read-only profile's login would.
/// - `narrow` may only run read commands: no `COMMAND INFO`, `INFO`, `CONFIG GET` or `SELECT`.
/// - `public` may read only keys under `public:`.
///
/// `UNLINK` is renamed to `EXISTS`, so the allowlisted name `EXISTS` deletes keys on this server: the console must ask
/// the server what the command is and refuse it.
const CONFIG: &str = "port 0
tls-port 6379
tls-cert-file /conf/server.pem
tls-key-file /conf/server-key.pem
tls-ca-cert-file /conf/ca.pem
tls-auth-clients no
rename-command EXISTS DATAFLECT_EXISTS
rename-command UNLINK EXISTS
user default on >Admin-Secret-1 ~* &* +@all
user reader on >Reader-Secret-1 ~* resetchannels -@all +@read +@connection +info
user narrow on >Narrow-Secret-1 ~* resetchannels -@all +@read
user public on >Public-Secret-1 ~public:* resetchannels -@all +@read +@connection +info
";

/// The data every test reads, run by `redis-cli` as `default`: every key type the driver reads, binary keys and
/// values, collections of 2500 elements (several pages, and past the compact encodings), a key that expires, a JSON
/// document, keys in databases 3, 4 and 9, a key whose type is not read (a Bloom filter) and the empty key.
const FIXTURE: &str = r#"
SET greeting "merhaba dünya"
SET "bin:\xff\x00" "\xff\x00\x01"
SET formula "=1+2"
SET empty ""
EVAL "redis.call('SET', KEYS[1], string.rep('a', 1000))" 1 long
SET ttl "soon"
EXPIRE ttl 3600
SET "a*b" 1
SET "a?b" 2
SET axb 3
SET "back\\slash" 4
SET public:note "açık"
HSET hash f1 v1 f2 "\xff"
LPUSH list c b a
SADD set y x
ZADD zset 1.5 a 0.1 b
XADD stream 1-1 f v
XADD stream 1-2 a b c "d\"e"
JSON.SET json $ "{\"a\":[1,2.5,\"x\"],\"b\":null}"
EVAL "for i = 1, 2500 do redis.call('HSET', KEYS[1], string.format('f%04d', i), 'v' .. i) end" 1 big:hash
EVAL "for i = 1, 2500 do redis.call('RPUSH', KEYS[1], string.format('e%04d', i)) end" 1 big:list
EVAL "for i = 1, 2500 do redis.call('SADD', KEYS[1], string.format('m%04d', i)) end" 1 big:set
EVAL "for i = 1, 2500 do redis.call('ZADD', KEYS[1], i, string.format('m%04d', i)) end" 1 big:zset
EVAL "for i = 1, 2500 do redis.call('XADD', KEYS[1], i .. '-1', 'n', i) end" 1 big:stream
SELECT 3
SET other "üç"
SELECT 4
SET "" "empty key"
BF.ADD bloom x
SELECT 9
EVAL "for i = 1, 1100 do redis.call('SET', string.format('k:%04d', i), i) end" 0
"#;

fn docker() -> PathBuf {
    std::env::var_os("DATAFLECT_TEST_DOCKER").map_or_else(|| PathBuf::from("docker"), PathBuf::from)
}

fn image() -> String {
    std::env::var("DATAFLECT_TEST_REDIS_IMAGE").unwrap_or_else(|_| IMAGE.to_owned())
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
        let conf = dir.path().join("conf");
        std::fs::create_dir(&conf).unwrap();
        for (from, to) in [("server.pem", "server.pem"), ("server.key", "server-key.pem"), ("ca.pem", "ca.pem")] {
            std::fs::copy(dir.path().join(from), conf.join(to)).unwrap();
        }
        std::fs::write(conf.join("redis.conf"), CONFIG).unwrap();
        std::fs::write(conf.join("fixture.txt"), FIXTURE).unwrap();
        // The container's redis user reads the key through the bind mount; it is a throwaway test key.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for entry in std::fs::read_dir(&conf).unwrap() {
                std::fs::set_permissions(entry.unwrap().path(), std::fs::Permissions::from_mode(0o644)).unwrap();
            }
            std::fs::set_permissions(&conf, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let port = free_port();
        let name = format!("dataflect-redis-test-{}-{port}", std::process::id());
        let publish = format!("127.0.0.1:{port}:6379");
        let mount = format!("{}:/conf:ro", conf.display());
        let started = docker_output(
            &["run", "-d", "--rm", "--name", &name, "-p", &publish, "-v", &mount, &image, "redis-server", "/conf/redis.conf"],
            Duration::from_secs(60),
        );
        let ca = std::fs::read_to_string(dir.path().join("ca.pem")).unwrap();
        let other_ca = std::fs::read_to_string(dir.path().join("other-ca.pem")).unwrap();
        let server = Self { name, port, ca, other_ca, dir };
        assert!(started.is_some(), "the Redis container did not start");
        let deadline = Instant::now() + Duration::from_secs(60);
        while server.admin(&["PING"]).trim() != "PONG" || server.send("verify-profile", |_| {}).contains("connection_failed") {
            let logs = docker_output(&["logs", &server.name], Duration::from_secs(20)).unwrap_or_default();
            assert!(Instant::now() < deadline, "Redis did not become ready:\n{logs}");
            std::thread::sleep(Duration::from_millis(500));
        }
        let script = "redis-cli --tls --cacert /conf/ca.pem -p 6379 --no-auth-warning --user default --pass \"$1\" < /conf/fixture.txt 2>&1";
        let loaded = docker_output(&["exec", &server.name, "sh", "-c", script, "sh", ADMIN_PASSWORD], Duration::from_secs(60)).unwrap_or_default();
        assert!(!loaded.contains("ERR") && !loaded.contains("WRONGTYPE"), "the fixture did not load:\n{loaded}");
        Some(server)
    }

    /// One command's raw output as `default`, the administrator.
    fn admin(&self, command: &[&str]) -> String {
        let mut args =
            vec!["exec", &self.name, "redis-cli", "--tls", "--cacert", "/conf/ca.pem", "-p", "6379", "--no-auth-warning", "--user", "default", "--pass"];
        args.push(ADMIN_PASSWORD);
        args.extend(command);
        docker_output(&args, Duration::from_secs(30)).unwrap_or_default()
    }

    fn request(&self, operation: &str, edit: impl FnOnce(&mut Value)) -> Vec<u8> {
        let mut value = json!({
            "operation": operation,
            "source": {
                "engine": "redis",
                "host": "127.0.0.1",
                "port": self.port,
                "database": "0",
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
    fn console(&self, line: &str) -> Value {
        self.json("query", |value| value["sql"] = line.into())
    }

    /// One page of a key's value.
    fn open(&self, schema: &str, name: &str, kind: &str, page: u64) -> Value {
        self.json("open-object", |value| {
            value["object"] = object(schema, name, kind);
            value["browse"] = json!({"filters": [], "sorts": [], "page": page});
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

fn issue(reply: &Value) -> &str {
    reply["native_read_issue"]["code"].as_str().unwrap_or_else(|| panic!("no read issue: {reply}"))
}

fn cell(text: &str) -> Value {
    json!({"kind": "text", "text": text})
}

fn column<'a>(grid: &'a Value, index: usize) -> Vec<&'a str> {
    let rows = grid["grid"]["rows"].as_array().unwrap_or_else(|| panic!("no rows: {grid}"));
    rows.iter().map(|row| row[index]["text"].as_str().unwrap_or_else(|| panic!("no cell {index}: {grid}"))).collect()
}

/// Whether the driver refused the request as one it does not take.
fn refused(reply: &str) -> bool {
    reply == r#"{"error":"Invalid database request."}"#
}

fn login(user: &str, password: &str) -> impl FnOnce(&mut Value) {
    let (user, password) = (user.to_owned(), password.to_owned());
    move |value: &mut Value| {
        value["source"]["user"] = user.into();
        value["source"]["password"] = password.into();
    }
}

#[test]
fn redis_reads_its_keys_and_values() {
    let Some(server) = Server::start() else { return };
    connections(&server);
    catalog(&server);
    values(&server);
    paging(&server);
    structures(&server);
    console(&server);
    exports(&server);
    permissions(&server);
    refusals(&server);
    timeout(&server);
}

/// Verified TLS with the fixture's CA, the login, the database number, and an endpoint that must be Redis.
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
    // Databases 0 to 15 exist; 16 does not.
    assert_eq!(server.send("verify-profile", |value| value["source"]["database"] = "15".into()), r#"{"profile_verified":true}"#);
    assert_eq!(issue(&server.json("verify-profile", |value| value["source"]["database"] = "16".into())), "connection_failed");
    // A login without SELECT may still use database 0, which needs none.
    assert_eq!(server.send("verify-profile", login("narrow", "Narrow-Secret-1")), r#"{"profile_verified":true}"#);
    assert_eq!(
        issue(&server.json("verify-profile", |value| {
            login("narrow", "Narrow-Secret-1")(value);
            value["source"]["database"] = "3".into();
        })),
        "permission_denied"
    );
    let closed = free_port();
    assert_eq!(issue(&server.json("verify-profile", |value| value["source"]["port"] = closed.into())), "connection_failed");
    // A TLS server with the same certificate that answers in HTTP, not RESP.
    let port = other_tls(server);
    for operation in ["verify-profile", "objects"] {
        assert_eq!(issue(&server.json(operation, |value| value["source"]["port"] = port.into())), "not_redis", "{operation}");
    }
    // A writable profile, or one through an SSH bastion, is refused before any traffic.
    assert!(refused(&server.send("verify-profile", |value| value["source"]["read_only"] = false.into())));
}

/// A TLS server with the fixture's certificate that answers every connection with an HTTP page, as a web server on
/// the profile's port would. It runs until the test process ends.
fn other_tls(server: &Server) -> u16 {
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
            let mut byte = [0u8; 1];
            let _ = tls.read(&mut byte);
            let _ = tls.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = tls.flush();
            tls.conn.send_close_notify();
            let _ = tls.flush();
        }
    });
    port
}

/// Keys of every read type in every database, in key order and capped; search; lookup.
fn catalog(server: &Server) {
    let listed = server.json("objects", |_| {});
    let objects = listed["objects"].as_array().unwrap();
    // 1000 objects of databases 0, 3 and 9: database 4 holds only the empty key and a Bloom filter, which are not
    // listed, and database 9 holds more keys than fit.
    assert_eq!(objects.len(), 1000, "{listed}");
    assert_eq!(listed["more_objects"], true);
    let first: Vec<&Value> = objects.iter().take(23).collect();
    assert_eq!(
        first,
        [
            object("0", "a*b", "string"),
            object("0", "a?b", "string"),
            object("0", "axb", "string"),
            object("0", "back\\\\slash", "string"),
            object("0", "big:hash", "hash"),
            object("0", "big:list", "list"),
            object("0", "big:set", "set"),
            object("0", "big:stream", "stream"),
            object("0", "big:zset", "sorted set"),
            object("0", "bin:\\xff\\x00", "string"),
            object("0", "empty", "string"),
            object("0", "formula", "string"),
            object("0", "greeting", "string"),
            object("0", "hash", "hash"),
            object("0", "json", "json"),
            object("0", "list", "list"),
            object("0", "long", "string"),
            object("0", "public:note", "string"),
            object("0", "set", "set"),
            object("0", "stream", "stream"),
            object("0", "ttl", "string"),
            object("0", "zset", "sorted set"),
            object("3", "other", "string"),
        ]
        .iter()
        .collect::<Vec<_>>()
    );
    assert!(objects[23..].iter().all(|object| object["schema"] == "9" && object["kind"] == "string"), "{listed}");
    // Search matches the text literally, with case, in every database.
    let search = |query: &str| server.json("search-objects", |value| value["object_search"] = json!({"query": query}));
    assert_eq!(search("a*b"), json!({"objects": [object("0", "a*b", "string")]}));
    assert_eq!(search("a?b"), json!({"objects": [object("0", "a?b", "string")]}));
    assert_eq!(search("\\"), json!({"objects": [object("0", "back\\\\slash", "string")]}));
    assert_eq!(search("ÜÇ"), json!({}));
    assert_eq!(search("othe"), json!({"objects": [object("3", "other", "string")]}));
    assert_eq!(
        search("big:"),
        json!({"objects": [
            object("0", "big:hash", "hash"),
            object("0", "big:list", "list"),
            object("0", "big:set", "set"),
            object("0", "big:stream", "stream"),
            object("0", "big:zset", "sorted set"),
        ]})
    );
    let page = search("k:");
    assert_eq!((page["objects"].as_array().unwrap().len(), &page["more_objects"]), (100, &json!(true)), "{page}");
    // The Bloom filter's type is not read, so the search says it is not complete.
    assert_eq!(search("bloom"), json!({"more_objects": true}));
    let lookup = |schema: &str, name: &str| server.json("lookup-object", |value| value["object"] = json!({"schema": schema, "name": name, "kind": ""}));
    assert_eq!(lookup("0", "bin:\\xff\\x00"), json!({"objects": [object("0", "bin:\\xff\\x00", "string")]}));
    assert_eq!(lookup("3", "other"), json!({"objects": [object("3", "other", "string")]}));
    assert_eq!(lookup("0", "zset"), json!({"objects": [object("0", "zset", "sorted set")]}));
    for (schema, name) in [("0", "other"), ("0", "GREETING"), ("4", "bloom"), ("0", "nope")] {
        assert_eq!(lookup(schema, name), json!({}), "{schema}.{name}");
    }
    // A name that is not the canonical escape of a key, and a schema that is not a database number.
    assert!(server.send("lookup-object", |value| value["object"] = json!({"schema": "0", "name": "\\xFF", "kind": ""})).contains("\"failed\""));
    assert!(server.send("lookup-object", |value| value["object"] = json!({"schema": "zero", "name": "a", "kind": ""})).contains("\"failed\""));
    // The profile's database is listed for a login that may not list the others.
    let narrow = server.json("objects", login("narrow", "Narrow-Secret-1"));
    assert_eq!(narrow["objects"].as_array().unwrap().len(), 22, "{narrow}");
    assert!(narrow["objects"].as_array().unwrap().iter().all(|object| object["schema"] == "0"));
}

/// The value of every key type, binary safe.
fn values(server: &Server) {
    let grid = |schema: &str, name: &str, kind: &str| server.open(schema, name, kind, 0)["grid"].clone();
    assert_eq!(grid("0", "greeting", "string"), json!({"columns": ["value"], "rows": [[cell("merhaba dünya")]], "more_rows": false, "hidden_columns": 0}));
    assert_eq!(grid("0", "bin:\\xff\\x00", "string")["rows"], json!([[{"kind": "blob", "text": "ff0001"}]]));
    assert_eq!(grid("0", "empty", "string")["rows"], json!([[cell("")]]));
    assert_eq!(grid("3", "other", "string")["rows"], json!([[cell("üç")]]));
    let long = grid("0", "long", "string");
    assert_eq!(long["rows"][0][0]["kind"], "truncated", "{long}");
    assert!(long["rows"][0][0]["text"].as_str().unwrap().starts_with("aaaa"));
    let hash = grid("0", "hash", "hash");
    assert_eq!(hash["columns"], json!(["field", "value"]));
    let mut rows: Vec<String> = hash["rows"].as_array().unwrap().iter().map(|row| format!("{}={}", row[0]["text"], row[1]["text"])).collect();
    rows.sort();
    assert_eq!(rows, ["\"f1\"=\"v1\"", "\"f2\"=\"ff\""]);
    assert_eq!(
        grid("0", "list", "list"),
        json!({"columns": ["index", "value"], "rows": [[cell("0"), cell("a")], [cell("1"), cell("b")], [cell("2"), cell("c")]], "more_rows": false, "hidden_columns": 0})
    );
    let set = grid("0", "set", "set");
    let mut members = column(&json!({"grid": set}), 0).into_iter().map(str::to_owned).collect::<Vec<_>>();
    members.sort();
    assert_eq!(members, ["x", "y"]);
    // Scores keep their exact text, in rank order.
    assert_eq!(
        grid("0", "zset", "sorted set"),
        json!({"columns": ["member", "score"], "rows": [[cell("b"), cell("0.1")], [cell("a"), cell("1.5")]], "more_rows": false, "hidden_columns": 0})
    );
    assert_eq!(
        grid("0", "stream", "stream"),
        json!({"columns": ["id", "fields"], "rows": [[cell("1-1"), cell(r#""f": "v""#)], [cell("1-2"), cell(r#""a": "b", "c": "d\"e""#)]], "more_rows": false, "hidden_columns": 0})
    );
    assert_eq!(grid("0", "json", "json")["rows"], json!([[cell(r#"{"a":[1,2.5,"x"],"b":null}"#)]]));
    // The kind must still match the key's type, and a key that is gone fails.
    assert_eq!(issue(&server.open("0", "hash", "list", 0)), "failed");
    assert_eq!(issue(&server.open("0", "missing", "string", 0)), "failed");
    // Strings and documents are one row: there is no second page.
    assert_eq!(issue(&server.open("0", "greeting", "string", 1)), "failed");
}

/// Pages of 50 elements through every collection of 2500.
fn paging(server: &Server) {
    let list = server.open("0", "big:list", "list", 3);
    assert_eq!(list["grid"]["more_rows"], true);
    assert_eq!(column(&list, 0).first(), Some(&"150"));
    assert_eq!(column(&list, 1), (151..=200).map(|index| format!("e{index:04}")).collect::<Vec<_>>());
    let last = server.open("0", "big:list", "list", 49);
    assert_eq!((column(&last, 1).len(), &last["grid"]["more_rows"]), (50, &json!(false)));
    assert_eq!(column(&server.open("0", "big:list", "list", 50), 1).len(), 0);
    let zset = server.open("0", "big:zset", "sorted set", 10);
    assert_eq!(column(&zset, 0), (501..=550).map(|index| format!("m{index:04}")).collect::<Vec<_>>());
    assert_eq!(column(&zset, 1), (501..=550).map(|index| index.to_string()).collect::<Vec<_>>());
    let stream = server.open("0", "big:stream", "stream", 2);
    assert_eq!(column(&stream, 0), (101..=150).map(|index| format!("{index}-1")).collect::<Vec<_>>());
    // A hash or a set is read in the server's scan order: the pages together hold every element once.
    for (name, kind) in [("big:hash", "hash"), ("big:set", "set")] {
        let mut seen = std::collections::BTreeSet::new();
        for page in 0..50 {
            let grid = server.open("0", name, kind, page);
            assert_eq!(grid["grid"]["more_rows"], page < 49, "{name} {page}");
            for member in column(&grid, 0) {
                assert!(seen.insert(member.to_owned()), "{name}: {member} twice");
            }
        }
        assert_eq!(seen.len(), 2500, "{name}");
    }
    // Past 100,000 skipped elements a hash, set or stream page is refused rather than read.
    assert_eq!(issue(&server.open("0", "big:hash", "hash", 2001)), "failed");
    // Filters, sorts and searches are not offered for Redis values.
    let filtered = server.json("open-object", |value| {
        value["object"] = object("0", "hash", "hash");
        value["browse"] = json!({"filters": [{"column": "field", "value": "f1"}], "sorts": [], "page": 0});
    });
    assert_eq!(issue(&filtered), "failed");
}

/// Columns and Redis's own description of each key.
fn structures(server: &Server) {
    let structure =
        |schema: &str, name: &str, kind: &str| server.json("relation-structure", |value| value["object"] = object(schema, name, kind))["structure"].clone();
    let hash = structure("0", "hash", "hash");
    assert_eq!(hash["relation"], object("0", "hash", "hash"));
    assert_eq!(
        hash["columns"].as_array().unwrap().iter().map(|column| (column["name"].as_str().unwrap(), column["data_type"].as_str().unwrap())).collect::<Vec<_>>(),
        [("field", "bytes"), ("value", "bytes")]
    );
    assert_eq!(hash["redis"]["type"], "hash");
    assert_eq!(hash["redis"]["encoding"], "listpack");
    assert_eq!(hash["redis"]["length"], 2);
    assert!(hash["redis"]["memory_bytes"].as_i64().unwrap() > 0);
    assert!(hash["redis"].get("ttl_ms").is_none(), "{hash}");
    let big = structure("0", "big:hash", "hash");
    assert_eq!((big["redis"]["encoding"].as_str(), big["redis"]["length"].as_i64()), (Some("hashtable"), Some(2500)));
    let ttl = structure("0", "ttl", "string")["redis"]["ttl_ms"].as_i64().unwrap();
    assert!((3_000_000..=3_600_000).contains(&ttl), "{ttl}");
    assert_eq!(structure("0", "greeting", "string")["redis"]["length"], "merhaba dünya".len());
    let zset = structure("0", "zset", "sorted set");
    assert_eq!((zset["redis"]["type"].as_str(), zset["redis"]["length"].as_i64()), (Some("zset"), Some(2)));
    let json = structure("0", "json", "json");
    assert_eq!(json["redis"]["type"], "ReJSON-RL");
    assert!(json["redis"].get("length").is_none());
    assert_eq!(structure("0", "stream", "stream")["redis"]["length"], 2);
    assert_eq!(structure("3", "other", "string")["redis"]["type"], "string");
    // Redis keys have no relationships.
    assert!(refused(&server.send("object-relationships", |value| value["object"] = object("0", "hash", "hash"))));
}

/// Allowlisted reads the server also flags read-only, as rows.
fn console(server: &Server) {
    assert_eq!(server.console("GET greeting")["grid"]["rows"], json!([[cell("merhaba dünya")]]));
    assert_eq!(server.console(r#"GET "bin:\xff\x00""#)["grid"]["rows"], json!([[{"kind": "blob", "text": "ff0001"}]]));
    assert_eq!(server.console("GET missing")["grid"]["rows"], json!([[{"kind": "null", "text": ""}]]));
    let all = server.console("HGETALL hash");
    assert_eq!(all["grid"]["columns"], json!(["key", "value"]));
    assert_eq!(all["grid"]["rows"].as_array().unwrap().len(), 2);
    assert!(all["query_elapsed_ms"].is_number());
    assert_eq!(
        server.console("LRANGE list 0 -1")["grid"],
        json!({"columns": ["index", "value"], "rows": [[cell("0"), cell("a")], [cell("1"), cell("b")], [cell("2"), cell("c")]], "more_rows": false, "hidden_columns": 0})
    );
    assert_eq!(server.console("ZRANGE zset 0 -1 WITHSCORES")["grid"]["rows"], json!([[cell("0"), cell(r#"["b", 0.1]"#)], [cell("1"), cell(r#"["a", 1.5]"#)]]));
    assert_eq!(server.console("ZSCORE zset a")["grid"]["rows"], json!([[cell("1.5")]]));
    assert_eq!(server.console("XRANGE stream - + COUNT 1")["grid"]["rows"], json!([[cell("0"), cell(r#"["1-1", ["f", "v"]]"#)]]));
    assert_eq!(server.console("type zset")["grid"]["rows"], json!([[cell("zset")]]));
    assert_eq!(server.console("OBJECT ENCODING big:list")["grid"]["rows"], json!([[cell("quicklist")]]));
    assert_eq!(server.console("DBSIZE")["grid"]["rows"], json!([[cell("22")]]));
    assert_eq!(server.console("JSON.GET json $.a")["grid"]["rows"], json!([[cell(r#"[[1,2.5,"x"]]"#)]]));
    let info = server.console("XINFO STREAM stream");
    assert_eq!(info["grid"]["columns"], json!(["key", "value"]));
    // Big replies stop at 200 rows.
    let many = server.console("LRANGE big:list 0 -1");
    assert_eq!((many["grid"]["rows"].as_array().unwrap().len(), &many["grid"]["more_rows"]), (200, &json!(true)));
    // The console runs in the profile's database.
    assert_eq!(
        server.json("query", |value| {
            value["sql"] = "GET other".into();
            value["source"]["database"] = "3".into();
        })["grid"]["rows"],
        json!([[cell("üç")]])
    );
    // A wrong type, a syntax error and a wrong argument count are the server's refusals, mapped by code.
    assert_eq!(issue(&server.console("HGETALL list")), "failed");
    assert_eq!(issue(&server.console("GET")), "syntax_error");
    assert_eq!(issue(&server.console("ZRANGE zset 0 -1 BOGUS")), "syntax_error");
}

/// CSV and JSON Lines of a key's whole value and of a console command's whole result.
fn exports(server: &Server) {
    let key = |operation: &str, object: Value| server.export(operation, |value| value["object"] = object);
    assert_eq!(key("native-export-csv", object("0", "list", "list")), Some(("index,value\n0,a\n1,b\n2,c\n".to_owned(), 3)));
    assert_eq!(key("native-export-csv", object("0", "formula", "string")), Some(("value\n'=1+2\n".to_owned(), 1)));
    assert_eq!(key("native-export-jsonl", object("0", "bin:\\xff\\x00", "string")), Some(("{\"value\":{\"$binary\":\"/wAB\"}}\n".to_owned(), 1)));
    // Bytes that are not UTF-8 have no CSV form.
    assert_eq!(key("native-export-csv", object("0", "bin:\\xff\\x00", "string")), None);
    assert_eq!(
        key("native-export-jsonl", object("0", "zset", "sorted set")),
        Some(("{\"member\":\"b\",\"score\":\"0.1\"}\n{\"member\":\"a\",\"score\":\"1.5\"}\n".to_owned(), 2))
    );
    assert_eq!(key("native-export-jsonl", object("0", "stream", "stream")).unwrap().1, 2);
    // A long value is written whole, not as its preview.
    assert_eq!(key("native-export-csv", object("0", "long", "string")), Some((format!("value\n{}\n", "a".repeat(1000)), 1)));
    for (name, kind) in [("big:hash", "hash"), ("big:list", "list"), ("big:set", "set"), ("big:zset", "sorted set"), ("big:stream", "stream")] {
        let (file, count) = key("native-export-csv", object("0", name, kind)).unwrap_or_else(|| panic!("{name}"));
        assert_eq!((count, file.lines().count()), (2500, 2501), "{name}");
        let mut lines: Vec<&str> = file.lines().skip(1).collect();
        lines.sort_unstable();
        lines.dedup();
        assert_eq!(lines.len(), 2500, "{name}: an element twice");
    }
    let query = |operation: &str, sql: &str| server.export(operation, |value| value["sql"] = sql.into());
    assert_eq!(query("native-export-csv", "LRANGE big:list 0 -1").unwrap().1, 2500);
    assert_eq!(query("native-export-jsonl", "ZRANGE zset 0 -1"), Some(("{\"index\":0,\"value\":\"b\"}\n{\"index\":1,\"value\":\"a\"}\n".to_owned(), 2)));
    assert_eq!(query("native-export-csv", "SET k v"), None);
}

/// Logins without `COMMAND INFO`, `SELECT` or every key.
fn permissions(server: &Server) {
    let narrow = login("narrow", "Narrow-Secret-1");
    // The console cannot ask the server about the command, so it runs nothing.
    assert_eq!(
        issue(&server.json("query", |value| {
            login("narrow", "Narrow-Secret-1")(value);
            value["sql"] = "GET greeting".into();
        })),
        "permission_denied"
    );
    assert_eq!(
        server.json("open-object", |value| {
            narrow(value);
            value["object"] = object("0", "greeting", "string");
        })["grid"]["rows"],
        json!([[cell("merhaba dünya")]])
    );
    // `public` lists only the keys it may read, and says the list is not complete.
    let public = server.json("objects", login("public", "Public-Secret-1"));
    assert_eq!(public, json!({"objects": [object("0", "public:note", "string")], "more_objects": true}));
    let open = |name: &str| {
        server.json("open-object", |value| {
            login("public", "Public-Secret-1")(value);
            value["object"] = object("0", name, "string");
        })
    };
    assert_eq!(open("public:note")["grid"]["rows"], json!([[cell("açık")]]));
    assert_eq!(issue(&open("greeting")), "permission_denied");
    // Structure details the login may not read are left out, not failed.
    let structure = server.json("relation-structure", |value| {
        login("narrow", "Narrow-Secret-1")(value);
        value["object"] = object("0", "hash", "hash");
    });
    assert_eq!(structure["structure"]["redis"]["length"], 2, "{structure}");
}

/// Every refused command category, writes smuggled through quoting, and a command the server does not flag read-only.
fn refusals(server: &Server) {
    for line in [
        "SET greeting x",
        "DEL greeting",
        "UNLINK greeting",
        "HSET hash f v",
        "ZRANGESTORE dst zset 0 -1",
        "GETDEL greeting",
        "GETEX greeting PX 1",
        "MULTI",
        "EXEC",
        "EVAL \"return redis.call('SET','greeting','x')\" 0",
        "EVALSHA 0000000000000000000000000000000000000000 0",
        "FUNCTION LIST",
        "SCRIPT FLUSH",
        "MODULE LIST",
        "CONFIG SET maxmemory 1",
        "CONFIG GET databases",
        "DEBUG SLEEP 1",
        "MONITOR",
        "SUBSCRIBE c",
        "SELECT 3",
        "CLIENT LIST",
        "KEYS *",
        "FLUSHALL",
        "FLUSHDB",
        "SHUTDOWN NOSAVE",
        "XREAD STREAMS stream 0",
        "BLPOP list 1",
        "OBJECT FREQ greeting",
        "MEMORY PURGE",
        "XINFO GROUPS stream",
        "INFO",
        "\"SET\" greeting x",
        "S\"ET\" greeting x",
    ] {
        assert_eq!(issue(&server.console(line)), "redis_command_refused", "{line}");
    }
    // A second command is not run, neither split by a line break nor hidden in a quoted argument.
    assert_eq!(issue(&server.console("GET greeting\r\nSET greeting x")), "syntax_error");
    assert_eq!(issue(&server.console("GET greeting\nDEL greeting")), "syntax_error");
    assert_eq!(issue(&server.console("\"GET greeting\r\nSET greeting x\"")), "redis_command_refused");
    assert_eq!(server.console("GET \"x\r\nSET greeting x\"")["grid"]["rows"], json!([[{"kind": "null", "text": ""}]]));
    assert_eq!(issue(&server.console("GET \"greeting")), "syntax_error");
    assert_eq!(issue(&server.console("")), "syntax_error");
    // On this server `EXISTS` is `UNLINK` renamed: allowlisted by name, but the server says it writes.
    assert_eq!(issue(&server.console("EXISTS greeting")), "redis_command_refused");
    assert_eq!(server.admin(&["GET", "greeting"]).trim(), "merhaba dünya", "a refused command changed the data");
    // Redis has no plan, parameters, scripts or edits.
    assert!(refused(&server.send("explain", |value| value["sql"] = "GET greeting".into())));
    assert!(refused(&server.send("query", |value| {
        value["sql"] = "GET greeting".into();
        value["parameters"] = json!({"a": {"kind": "text", "text": "x"}});
    })));
    assert!(refused(&server.send("native-schema-names", |_| {})));
    assert!(refused(&server.send("session-activity", |_| {})));
}

/// A server that stops answering: the request times out, and SIGTERM cancels it at once.
fn timeout(server: &Server) {
    assert_eq!(server.admin(&["CLIENT", "PAUSE", "40000", "ALL"]).trim(), "OK");
    let started = Instant::now();
    assert_eq!(issue(&server.console("GET greeting")), "timeout");
    let took = started.elapsed();
    assert!((Duration::from_secs(10)..Duration::from_secs(20)).contains(&took), "{took:?}");
    let request = server.request("query", |value| value["sql"] = "GET greeting".into());
    let (outcome, took) = run_timed(&rust_driver(), &["--native-protocol=32", "query"], &request, true, Some(Duration::from_millis(1500)), &[]);
    assert!(outcome.stdout.ends_with("{\"native_read_issue\":{\"code\":\"cancelled\"}}\n"), "{:?}", outcome.stdout);
    assert!(took < Duration::from_secs(5), "{took:?}");
    assert_eq!(server.admin(&["CLIENT", "UNPAUSE"]).trim(), "OK");
    assert_eq!(server.console("GET greeting")["grid"]["rows"], json!([[cell("merhaba dünya")]]));
}
