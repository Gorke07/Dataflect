//! Differential tests against real MySQL and MariaDB servers: disposable instances with TLS from a test CA, started
//! from the local Homebrew builds (`DATAFLECT_TEST_MYSQL_BIN`, else `mysql@8.4`; `DATAFLECT_TEST_MARIADB_BIN`, else
//! `mariadb@11.8`; the older long-term MariaDB lines from `DATAFLECT_TEST_MARIADB_11_4_BIN`, else `mariadb@11.4`, and
//! `DATAFLECT_TEST_MARIADB_10_11_BIN`, else `mariadb@10.11`). Without them the tests skip with a visible line, unless
//! `DATAFLECT_REQUIRE_TOOLS=1`.

mod common;

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::{Bastion, certificates, checked, client_certificates};

/// Which server a test runs against: MySQL 8.4, or one of the supported MariaDB long-term lines. `MariaDb` is 11.8,
/// the line the Go build's replies were recorded on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flavor {
    MySql,
    MariaDb,
    MariaDb114,
    MariaDb1011,
}

impl Flavor {
    fn mariadb(self) -> bool {
        self != Self::MySql
    }

    fn bin(self) -> Option<PathBuf> {
        let (variable, default, server) = match self {
            Self::MySql => ("DATAFLECT_TEST_MYSQL_BIN", "/opt/homebrew/opt/mysql@8.4/bin", "mysqld"),
            Self::MariaDb => ("DATAFLECT_TEST_MARIADB_BIN", "/opt/homebrew/opt/mariadb@11.8/bin", "mariadbd"),
            Self::MariaDb114 => ("DATAFLECT_TEST_MARIADB_11_4_BIN", "/opt/homebrew/opt/mariadb@11.4/bin", "mariadbd"),
            Self::MariaDb1011 => ("DATAFLECT_TEST_MARIADB_10_11_BIN", "/opt/homebrew/opt/mariadb@10.11/bin", "mariadbd"),
        };
        let bin = std::env::var_os(variable).map_or_else(|| PathBuf::from(default), PathBuf::from);
        if bin.join(server).is_file() {
            return Some(bin);
        }
        assert!(std::env::var_os("DATAFLECT_REQUIRE_TOOLS").is_none(), "{server} is missing");
        eprintln!("SKIPPED: {server} is missing (set {variable})");
        None
    }
}

/// A running server, stopped on drop.
struct Server {
    flavor: Flavor,
    bin: PathBuf,
    dir: tempfile::TempDir,
    port: u16,
    process: Child,
}

impl Server {
    /// A server that requires TLS from the test CA and asks clients for a certificate from it, with a database
    /// `app` and a user `app` (password `secret`) that may use it.
    fn start(flavor: Flavor) -> Option<Self> {
        Self::start_with(flavor, true)
    }

    fn start_with(flavor: Flavor, tls: bool) -> Option<Self> {
        let bin = flavor.bin()?;
        let dir = tempfile::tempdir().unwrap();
        certificates(dir.path());
        client_certificates(dir.path());
        let data = dir.path().join("data");
        let base = bin.parent().unwrap();
        // Parallel installs would share the system temporary directory.
        let tmp = dir.path().join("tmp");
        std::fs::create_dir(&tmp).unwrap();
        match flavor {
            Flavor::MySql => checked(
                Command::new(bin.join("mysqld"))
                    .env("TZ", common::ZONE)
                    .arg("--no-defaults")
                    .arg("--initialize-insecure")
                    .arg(format!("--datadir={}", data.display()))
                    .arg(format!("--basedir={}", base.display())),
            ),
            Flavor::MariaDb | Flavor::MariaDb114 | Flavor::MariaDb1011 => checked(
                Command::new(bin.join("mariadb-install-db"))
                    .env("TZ", common::ZONE)
                    .arg("--no-defaults")
                    .arg(format!("--datadir={}", data.display()))
                    .arg(format!("--basedir={}", base.display()))
                    .arg(format!("--tmpdir={}", tmp.display()))
                    .args(["--auth-root-authentication-method=normal", "--skip-test-db"]),
            ),
        }
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let path = |name: &str| dir.path().join(name).display().to_string();
        let mut command = Command::new(bin.join(if flavor == Flavor::MySql { "mysqld" } else { "mariadbd" }));
        command
            .env("TZ", common::ZONE)
            .arg("--no-defaults")
            .arg(format!("--datadir={}", data.display()))
            .arg(format!("--basedir={}", base.display()))
            .arg(format!("--tmpdir={}", tmp.display()))
            .arg(format!("--port={port}"))
            .arg("--bind-address=127.0.0.1")
            .arg(format!("--socket={}", path("server.sock")))
            .arg(format!("--pid-file={}", path("server.pid")))
            .arg(format!("--log-error={}", path("error.log")))
            .arg("--skip-log-bin");
        if flavor == Flavor::MySql {
            command.arg("--mysqlx=OFF");
        }
        if tls {
            command
                .arg(format!("--ssl-ca={}", path("ca.pem")))
                .arg(format!("--ssl-cert={}", path("server.pem")))
                .arg(format!("--ssl-key={}", path("server.key")))
                .arg("--require-secure-transport=ON");
        } else if flavor == Flavor::MySql {
            command.arg("--tls-version=");
        } else {
            command.arg("--skip-ssl");
        }
        let process = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
        let server = Self { flavor, bin, dir, port, process };
        let started = Instant::now();
        while server.try_sql("SELECT 1").is_err() {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "the server did not start: {}",
                std::fs::read_to_string(server.dir.path().join("error.log")).unwrap_or_default()
            );
            std::thread::sleep(Duration::from_millis(200));
        }
        server.sql("CREATE DATABASE app");
        server.sql("CREATE USER 'app'@'%' IDENTIFIED BY 'secret'");
        server.sql("GRANT ALL ON app.* TO 'app'@'%'");
        Some(server)
    }

    /// Run SQL as root over the server's socket.
    fn try_sql(&self, sql: &str) -> Result<String, String> {
        let client = self.bin.join(if self.flavor == Flavor::MySql { "mysql" } else { "mariadb" });
        let output = Command::new(client)
            .arg("--no-defaults")
            .arg(format!("--socket={}", self.dir.path().join("server.sock").display()))
            .args(["-uroot", "--batch", "--skip-column-names"])
            // The MariaDB client asks for TLS even on the socket; a server without it would refuse the setup.
            .args(if self.flavor.mariadb() { &["--skip-ssl"][..] } else { &[] })
            .args(["-e", sql])
            .output()
            .unwrap();
        if output.status.success() {
            Ok(String::from_utf8_lossy(&output.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&output.stderr).into_owned())
        }
    }

    fn sql(&self, sql: &str) -> String {
        self.try_sql(sql).unwrap_or_else(|error| panic!("{sql}: {error}"))
    }

    fn file(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(name)).unwrap()
    }

    /// A read-only connection to `app` as `app`.
    fn source(&self) -> serde_json::Value {
        serde_json::json!({
            "engine": "mysql", "host": "127.0.0.1", "port": self.port, "database": "app",
            "user": "app", "password": "secret", "read_only": true, "ca_certificate_pem": self.file("ca.pem"),
        })
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.process.kill();
        let _ = self.process.wait();
    }
}

/// A change to the base connection of a case.
type Edit<'a> = &'a dyn Fn(&mut serde_json::Value);

/// Run `operation` through both drivers: the same reply, which the Rust code answered. The Go reply.
fn compare(operation: &str, request: &serde_json::Value) -> Option<String> {
    compare_in(operation, request, &[])
}

/// [`compare`] with extra environment variables for both drivers.
fn compare_in(operation: &str, request: &serde_json::Value, env: &[(&str, &str)]) -> Option<String> {
    let go = common::reference();
    let (args, request) = (["--native-protocol=32", operation], request.to_string());
    let want = common::run_timed(&go, &args, request.as_bytes(), false, None, env).0;
    let have = common::run_timed(&common::rust_driver(), &args, request.as_bytes(), true, None, env).0;
    // A query's elapsed time differs between any two runs.
    let reply = |outcome: &common::Outcome| (common::without_elapsed(&outcome.stdout), outcome.code);
    assert_eq!(reply(&have), reply(&want), "request {request}: the Rust driver differs from the Go reference");
    Some(want.stdout)
}

fn verify(source: serde_json::Value) -> Option<String> {
    compare("verify-profile", &serde_json::json!({"operation": "verify-profile", "source": source}))
}

fn reply(stdout: &str) -> serde_json::Value {
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

fn profile_verification_matches(flavor: Flavor) {
    let Some(server) = Server::start(flavor) else { return };
    let Some(verified) = verify(server.source()) else { return };
    assert_eq!(reply(&verified), serde_json::json!({"profile_verified": true}));
    server.sql("CREATE USER 'stranger'@'%' IDENTIFIED BY 'secret'");
    server.sql("CREATE USER 'certuser'@'%' IDENTIFIED BY 'secret' REQUIRE X509");
    server.sql("GRANT ALL ON app.* TO 'certuser'@'%'");
    let (certificate, key) = (server.file("client.pem"), server.file("client.key"));
    let other_ca = server.file("other-ca.pem");
    let cases: &[Edit] = &[
        &|source| source["password"] = "wrong".into(),
        &|source| source["password"] = "".into(),
        &|source| source["password"] = "sécret\u{2028}:\\".into(),
        &|source| source["user"] = "nobody".into(),
        &|source| source["user"] = "stranger".into(),
        &|source| source["database"] = "missing".into(),
        &|source| source["database"] = "mysql".into(),
        &|source| source["host"] = "localhost".into(),
        &|source| source["port"] = 1.into(),
        &|source| source["ca_certificate_pem"] = other_ca.clone().into(),
        &|source| source["ca_certificate_pem"] = "not a certificate".into(),
        &|source| {
            source.as_object_mut().unwrap().remove("ca_certificate_pem");
        },
        &|source| source["user"] = "certuser".into(),
        &|source| {
            source["user"] = "certuser".into();
            source["client_certificate_pem"] = certificate.clone().into();
            source["client_private_key_pem"] = key.clone().into();
        },
        &|source| {
            source["client_certificate_pem"] = certificate.clone().into();
            source["client_private_key_pem"] = key.clone().into();
        },
        &|source| {
            source["user"] = "certuser".into();
            source["password"] = "wrong".into();
            source["client_certificate_pem"] = certificate.clone().into();
            source["client_private_key_pem"] = key.clone().into();
        },
    ];
    let mut codes = std::collections::BTreeSet::new();
    for edit in cases {
        let mut source = server.source();
        edit(&mut source);
        let answer = reply(&verify(source).unwrap());
        codes.insert(answer["native_read_issue"]["code"].as_str().unwrap_or("verified").to_owned());
    }
    let codes: Vec<&str> = codes.iter().map(String::as_str).collect();
    assert_eq!(codes, ["authentication_failed", "connection_failed", "permission_denied", "tls_failed", "verified"], "{flavor:?}");
}

#[test]
fn mysql_profile_verification_matches_the_go_driver() {
    let _replies = common::replies();
    profile_verification_matches(Flavor::MySql);
}

#[test]
fn mariadb_profile_verification_matches_the_go_driver() {
    let _replies = common::replies();
    profile_verification_matches(Flavor::MariaDb);
}

/// Every authentication plugin go-sql-driver speaks over TLS, on the server that offers it.
#[test]
fn authentication_plugins_match_the_go_driver() {
    let _replies = common::replies();
    if let Some(server) = Server::start(Flavor::MySql) {
        server.sql("CREATE USER 'sha256'@'%' IDENTIFIED WITH sha256_password BY 'secret'");
        server.sql("GRANT ALL ON app.* TO 'sha256'@'%'");
        for (user, password, verified) in [("sha256", "secret", true), ("sha256", "wrong", false), ("app", "secret", true)] {
            let mut source = server.source();
            source["user"] = user.into();
            source["password"] = password.into();
            let Some(answer) = verify(source) else { return };
            assert_eq!(reply(&answer).get("profile_verified").is_some(), verified, "{user} {password}: {answer}");
        }
    }
    if let Some(server) = Server::start(Flavor::MariaDb) {
        server.sql("INSTALL SONAME 'auth_ed25519'");
        server.sql("CREATE USER 'ed'@'%' IDENTIFIED VIA ed25519 USING PASSWORD('secret')");
        server.sql("GRANT ALL ON app.* TO 'ed'@'%'");
        for (user, password, verified) in [("ed", "secret", true), ("ed", "wrong", false), ("app", "secret", true)] {
            let mut source = server.source();
            source["user"] = user.into();
            source["password"] = password.into();
            let Some(answer) = verify(source) else { return };
            assert_eq!(reply(&answer).get("profile_verified").is_some(), verified, "{user} {password}: {answer}");
        }
    }
}

/// A server without TLS: both drivers refuse it before the login.
#[test]
fn servers_without_tls_match_the_go_driver() {
    let _replies = common::replies();
    for flavor in [Flavor::MySql, Flavor::MariaDb] {
        let Some(server) = Server::start_with(flavor, false) else { continue };
        let Some(answer) = verify(server.source()) else { return };
        assert_eq!(reply(&answer), serde_json::json!({"native_read_issue": {"code": "tls_failed"}}), "{flavor:?}");
    }
}

/// Run a `query` or `explain` through both drivers as `app`: the same reply up to the elapsed time, which the Rust
/// code answered. The Go reply.
fn sql_operation(server: &Server, operation: &str, sql: &str) -> Option<String> {
    sql_request(server, operation, sql, serde_json::json!({}))
}

/// [`sql_operation`] with more request fields: a cursor, its span or parameters.
fn sql_request(server: &Server, operation: &str, sql: &str, extra: serde_json::Value) -> Option<String> {
    let go = common::reference();
    let mut request = serde_json::json!({"operation": operation, "source": server.source(), "sql": sql});
    request.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
    let request = request.to_string();
    let args = ["--native-protocol=32", operation];
    let want = common::run(&go, &args, request.as_bytes(), false);
    let have = common::run(&common::rust_driver(), &args, request.as_bytes(), true);
    assert_eq!(have.code, want.code, "{sql}: {} / {}", have.stdout, want.stdout);
    let (have, want) = (common::without_elapsed(&have.stdout), common::without_elapsed(&want.stdout));
    assert_eq!(have, want, "{:?} {sql}", server.flavor);
    Some(want)
}

const TYPES_FIXTURE: &str = "SET SESSION sql_mode = '';
CREATE TABLE app.types (
    id int PRIMARY KEY, ti tinyint, tu tinyint unsigned, si smallint, su smallint unsigned, mi mediumint,
    mu mediumint unsigned, i int, iu int unsigned, bi bigint, bu bigint unsigned, f float, d double,
    de decimal(30,8), b8 bit(8), b64 bit(64), yr year, dt date, tm time, tm6 time(6), dtm datetime, dtm3 datetime(3),
    ts timestamp(6) NULL, ch char(5), vc varchar(300), bn binary(4), vb varbinary(80), tb tinyblob, bl blob,
    mb mediumblob, tt tinytext, tx text, lt longtext, en enum('a','b'), st set('x','y'), js json, geo geometry NULL,
    bo boolean
) DEFAULT CHARSET utf8mb4;
INSERT INTO app.types VALUES
(1, -128, 255, -32768, 65535, -8388608, 16777215, -2147483648, 4294967295, -9223372036854775808,
 18446744073709551615, 3.4e38, 1e300, -12345678901234567890.12345678, b'10101010', b'1', 2155, '2024-02-29',
 '-838:59:59', '12:34:56.123456', '9999-12-31 23:59:59', '2024-01-02 03:04:05.678', '2024-01-02 03:04:05.000001',
 'ab', REPEAT('é', 150), X'00ff10', X'deadbeef', X'00', REPEAT(X'ab', 100), X'', 'tiny', 'çğü 日本', REPEAT('<', 300),
 'b', 'x,y', '{\"a\": [1, 2.5, null]}', ST_GeomFromText('POINT(1 2)'), TRUE),
(2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1e-10, 0.1, 0, b'0', b'0', 1901, '0000-00-00', '838:59:59', '00:00:00',
 '0000-00-00 00:00:00', '2024-01-02 00:00:00', NULL, '', '', X'', X'', NULL, NULL, NULL, '', '', 'line\nbreak\ttab', 'a', '',
 '[]', NULL, FALSE),
(3, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, -0.0, -1.5e-7, NULL, NULL, NULL, NULL, NULL, '-00:00:01',
 '100:00:00.5', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, CONCAT('a', CHAR(0), 'b'), NULL, NULL, NULL,
 NULL, NULL, NULL);";

fn query_previews_match(flavor: Flavor) {
    let Some(server) = Server::start(flavor) else { return };
    server.sql(TYPES_FIXTURE);
    let Some(types) = sql_operation(&server, "query", "SELECT * FROM types ORDER BY id") else { return };
    assert!(reply(&types)["grid"]["rows"].as_array().is_some_and(|rows| rows.len() == 3), "{types}");
    let wide: Vec<String> = (1..=40).map(|index| format!("{index} AS c{index}")).collect();
    let wide = format!("SELECT {}", wide.join(", "));
    let mut codes = std::collections::BTreeSet::new();
    for sql in [
        "SELECT 1, 1.5, -0.0e0, 1e300, 2.5e-5, CAST(1 AS UNSIGNED), NULL, 'x', X'00ff', b'101', CAST(1.5 AS FLOAT)",
        "SELECT CAST('2024-01-02 03:04:05.5' AS DATETIME(1)), CAST('12:00' AS TIME(2)), CAST(18446744073709551615 AS UNSIGNED)",
        "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 250) SELECT i, REPEAT('x', i) FROM n",
        &wide,
        "  -- note\n# hash\nSELECT id FROM types /* c */ ORDER BY id;",
        "SHOW TABLES",
        "SHOW CREATE TABLE types",
        "EXPLAIN SELECT * FROM types WHERE id = 1",
        "TABLE types",
        "VALUES ROW(1, 'a')",
        "SELECT * FROM types FOR UPDATE",
        "SELECT * FROM types LOCK IN SHARE MODE",
        "SELECT 1; SELECT 2",
        "SELECT FROM",
        "SELEC 1",
        "SELECT * FROM missing",
        "SELECT * FROM mysql.user",
        "SELECT 1 INTO @a",
        "INSERT INTO types (id) VALUES (9)",
        "/*!50000 SELECT 1 */",
        "SELECT 'open",
        "SELECT 'a\\', 'INTO'",
        "SELECT \"a\\\" INTO\"",
        "DO 1",
        "",
        "   ",
    ] {
        let answer = sql_operation(&server, "query", sql).unwrap();
        let answer = reply(&answer);
        codes.insert(answer["native_read_issue"]["code"].as_str().unwrap_or("grid").to_owned());
    }
    for sql in [
        "SELECT * FROM types WHERE id = 1",
        "WITH a AS (SELECT 1 AS x) SELECT x FROM a",
        "SHOW TABLES",
        "INSERT INTO types (id) VALUES (9)",
        "SELECT 1; SELECT 2",
        "SELECT * FROM missing",
    ] {
        sql_operation(&server, "explain", sql).unwrap();
    }
    // The statement at the cursor, and `{{name}}` parameters.
    let script = "SELECT 1 AS a;\n# note\nSELECT id, 'x;y' FROM types WHERE id = {{id}} ORDER BY id;\nSHOW TABLES;\nINSERT INTO types (id) VALUES (8)";
    let second = script.find("SELECT id").unwrap();
    let span = serde_json::json!({"start": second, "end": script.find("\nSHOW").unwrap()});
    let int = |text: &str| serde_json::json!({"kind": "integer", "text": text});
    let values = |kind: &str, text: &str| serde_json::json!({"kind": kind, "text": text});
    let parameterized = "SELECT {{t}} AS t, {{i}} AS i, {{r}} AS r, {{b}} AS b, {{n}} AS n, {{t}} = 'é' AS same";
    let all = serde_json::json!({
        "t": values("text", "é 'quoted' \\ {{x}}"), "i": int("-9223372036854775808"), "r": values("real", "1.5e-7"),
        "b": values("boolean", "true"), "n": values("null", ""),
    });
    let cases = [
        (script, serde_json::json!({"sql_cursor": 0})),
        (script, serde_json::json!({"sql_cursor": second + 3})),
        (script, serde_json::json!({"sql_cursor": second + 3, "parameters": {"id": int("1")}})),
        (script, serde_json::json!({"sql_cursor": second + 3, "sql_span": span, "parameters": {"id": int("2")}})),
        (script, serde_json::json!({"sql_cursor": second + 3, "sql_span": {"start": 0, "end": 14}, "parameters": {"id": int("2")}})),
        (script, serde_json::json!({"sql_cursor": script.find("SHOW").unwrap()})),
        (script, serde_json::json!({"sql_cursor": script.find("INSERT").unwrap()})),
        (script, serde_json::json!({"sql_cursor": script.find("# note").unwrap()})),
        (script, serde_json::json!({"sql_cursor": script.len()})),
        ("SELECT `a;b` FROM (SELECT 1 AS `a;b`) t; IF 1 THEN", serde_json::json!({"sql_cursor": 2})),
        ("SELECT 1\nDELIMITER //", serde_json::json!({"sql_cursor": 0})),
        ("/*!50000 SELECT 1 */", serde_json::json!({"sql_cursor": 0})),
        (parameterized, serde_json::json!({})),
        (parameterized, serde_json::json!({"parameters": all.clone()})),
        (parameterized, serde_json::json!({"parameters": {"t": values("text", "x")}})),
        ("SELECT {{a}}", serde_json::json!({"parameters": {"a": int("1"), "b": int("2")}})),
        ("SELECT {{a}}", serde_json::json!({"parameters": {"a": values("integer", "1.5")}})),
        ("SELECT {{a}}", serde_json::json!({"parameters": {"a": values("boolean", "TRUE")}})),
        ("SELECT {{a}}, ?", serde_json::json!({"parameters": {"a": int("1")}})),
        ("SELECT 1", serde_json::json!({"parameters": {"a": int("1")}})),
        ("SELECT '{{a}}', `{{b}}` # {{c}}", serde_json::json!({})),
        ("SELECT * FROM types WHERE id IN ({{a}}, {{b}}) ORDER BY id", serde_json::json!({"parameters": {"a": int("1"), "b": values("text", "3")}})),
        ("SHOW TABLES LIKE {{p}}", serde_json::json!({"parameters": {"p": values("text", "ty%")}})),
        ("TABLE types", serde_json::json!({"parameters": {}})),
        ("INSERT INTO types (id) VALUES ({{a}})", serde_json::json!({"parameters": {"a": int("7")}})),
        ("SELECT {{a}} FROM types FOR UPDATE", serde_json::json!({"parameters": {"a": int("7")}})),
        ("SELECT {{a}} LOCK IN SHARE MODE", serde_json::json!({"parameters": {"a": int("7")}})),
    ];
    let mut grids = 0;
    let mut required = 0;
    for (sql, extra) in cases {
        let answer = reply(&sql_request(&server, "query", sql, extra).unwrap());
        grids += usize::from(answer["grid"]["rows"].as_array().is_some_and(|rows| !rows.is_empty()));
        required += usize::from(answer["required_parameters"].is_array());
    }
    let bound = reply(&sql_request(&server, "query", parameterized, serde_json::json!({"parameters": all.clone()})).unwrap());
    assert_eq!(bound["grid"]["rows"][0][3]["text"], "1", "{bound}");
    assert!(grids >= 6 && required >= 2, "{grids} {required}");
    sql_request(&server, "explain", "SELECT * FROM types WHERE id = {{id}}", serde_json::json!({"parameters": {"id": int("1")}})).unwrap();
    sql_request(&server, "explain", "SELECT * FROM types WHERE id = {{id}}", serde_json::json!({})).unwrap();
    // The session's sql_mode decides how quoted text lexes.
    server.sql("SET GLOBAL sql_mode = 'NO_BACKSLASH_ESCAPES,ANSI_QUOTES'");
    for sql in ["SELECT 'a\\', 'INTO'", "SELECT \"a\\\" INTO\"", "SELECT \"id\" FROM types ORDER BY 1"] {
        sql_operation(&server, "query", sql).unwrap();
    }
    for (sql, cursor) in [("SELECT 'a\\'; SELECT 2", 14), ("SELECT {{a}}, 'b\\', {{c}}", 0)] {
        let parameters = serde_json::json!({"a": int("1"), "c": int("2")});
        sql_request(&server, "query", sql, serde_json::json!({"sql_cursor": cursor})).unwrap();
        sql_request(&server, "query", sql, serde_json::json!({"parameters": parameters})).unwrap();
    }
    let codes: Vec<&str> = codes.iter().map(String::as_str).collect();
    assert!(codes.contains(&"grid") && codes.contains(&"failed") && codes.contains(&"syntax_error") && codes.contains(&"permission_denied"), "{codes:?}");
}

#[test]
fn mysql_query_previews_match_the_go_driver() {
    let _replies = common::replies();
    query_previews_match(Flavor::MySql);
}

#[test]
fn mariadb_query_previews_match_the_go_driver() {
    let _replies = common::replies();
    query_previews_match(Flavor::MariaDb);
}

/// A statement that outlasts the budget: the server's own limit (MySQL `max_execution_time`, MariaDB
/// `max_statement_time`) or the client's deadline ends it, and both drivers report a timeout.
#[test]
fn query_time_limits_match_the_go_driver() {
    let _replies = common::replies();
    for flavor in [Flavor::MySql, Flavor::MariaDb] {
        let Some(server) = Server::start(flavor) else { continue };
        let sql = "SELECT COUNT(*) FROM information_schema.columns a, information_schema.columns b, information_schema.columns c, information_schema.columns d";
        let Some(answer) = sql_operation(&server, "query", sql) else { return };
        assert_eq!(reply(&answer), serde_json::json!({"native_read_issue": {"code": "timeout"}}), "{flavor:?}");
    }
}

/// Run any request through both drivers: the same reply, which the Rust code answered. The Go reply as JSON.
fn same_reply(operation: &str, request: serde_json::Value) -> Option<serde_json::Value> {
    compare(operation, &request).map(|stdout| reply(&stdout))
}

fn object_catalog_matches(flavor: Flavor) {
    let Some(server) = Server::start(flavor) else { return };
    server.sql(
        "CREATE TABLE app.types (id int PRIMARY KEY); CREATE TABLE app.`Mixed Case` (a int); CREATE TABLE app.`ÉTÉ` (a int);
         CREATE VIEW app.v_types AS SELECT id FROM app.types; CREATE DATABASE other; CREATE TABLE other.hidden (a int);
         GRANT SELECT ON other.* TO 'app'@'%'",
    );
    let source = server.source();
    let request = |operation: &str, extra: serde_json::Value| {
        let mut request = serde_json::json!({"operation": operation, "source": source.clone()});
        request.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        request
    };
    let Some(listed) = same_reply("objects", request("objects", serde_json::json!({}))) else { return };
    assert_eq!(listed["objects"].as_array().map(Vec::len), Some(4), "{listed}");
    let object = |schema: &str, name: &str, kind: &str| serde_json::json!({"schema": schema, "name": name, "kind": kind});
    for item in [
        object("app", "types", ""),
        object("app", "Mixed Case", ""),
        object("app", "mixed case", ""),
        object("app", "ÉTÉ", ""),
        object("app", "v_types", ""),
        object("other", "hidden", ""),
        object("app", "missing", ""),
        object("app", "types", "table"),
        object("", "types", ""),
        object("app", "ty\u{7}pes", ""),
        object("app", "ty\u{2028}pes", ""),
    ] {
        same_reply("lookup-object", request("lookup-object", serde_json::json!({"object": item}))).unwrap();
    }
    let search = |value: serde_json::Value| same_reply("search-objects", request("search-objects", serde_json::json!({"object_search": value}))).unwrap();
    for value in [
        serde_json::json!({"query": "typ"}),
        serde_json::json!({"query": "VIEW"}),
        serde_json::json!({"query": "été"}),
        serde_json::json!({"query": "app.m"}),
        serde_json::json!({"query": ""}),
        serde_json::json!({"query": "", "schema": "app"}),
        serde_json::json!({"query": "", "schema": "other"}),
        serde_json::json!({"query": "", "after": object("app", "Mixed Case", "table")}),
        serde_json::json!({"query": "", "schema": "app", "after": object("other", "x", "table")}),
        serde_json::json!({"query": "", "after": object("app", "", "table")}),
        serde_json::json!({"query": "a\u{0}"}),
        serde_json::json!({"query": "x".repeat(1025)}),
        serde_json::json!({"query": "x".repeat(1024)}),
    ] {
        search(value);
    }
    let catalog = |priority: Option<serde_json::Value>| {
        let mut extra = serde_json::json!({});
        if let Some(priority) = priority {
            extra["object"] = priority;
        }
        same_reply("sql-catalog", request("sql-catalog", extra)).unwrap()
    };
    let priorities =
        [None, Some(object("app", "v_types", "view")), Some(object("app", "ÉTÉ", "")), Some(object("other", "hidden", "")), Some(object("", "bad\u{7}", ""))];
    for priority in priorities.clone() {
        catalog(priority);
    }
    // More objects than a list or a search page holds.
    let tables: Vec<String> = (0..1005).map(|index| format!("CREATE TABLE app.t{index:04} (a int);")).collect();
    server.sql(&tables.join("\n"));
    let listed = same_reply("objects", request("objects", serde_json::json!({}))).unwrap();
    assert_eq!(listed["more_objects"], true, "{}", listed["more_objects"]);
    let page = search(serde_json::json!({"query": "t0"}));
    assert_eq!(page["more_objects"], true);
    search(serde_json::json!({"query": "t0", "after": page["objects"][99].clone()}));
    for priority in priorities {
        let answer = catalog(priority);
        assert_eq!(answer["sql_catalog"]["truncated"], true, "{}", answer["sql_catalog"]["truncated"]);
    }
}

#[test]
fn mysql_object_catalog_matches_the_go_driver() {
    let _replies = common::replies();
    object_catalog_matches(Flavor::MySql);
}

#[test]
fn mariadb_object_catalog_matches_the_go_driver() {
    let _replies = common::replies();
    object_catalog_matches(Flavor::MariaDb);
}

fn open_object_matches(flavor: Flavor) {
    let Some(server) = Server::start(flavor) else { return };
    server.sql(TYPES_FIXTURE);
    server.sql(
        "CREATE TABLE app.pairs (tenant int, id int, `Name``s` varchar(20), hidden int INVISIBLE, PRIMARY KEY (tenant, id));
         INSERT INTO app.pairs (tenant, id, `Name``s`, hidden) VALUES (2, 1, 'Beta', 1), (1, 2, 'alpha', 2), (1, 1, 'ALPHA%', 3), (3, 9, NULL, 4);
         CREATE VIEW app.`v pairs` AS SELECT tenant, `Name``s` FROM app.pairs;
         CREATE TABLE app.many (n int PRIMARY KEY);
         INSERT INTO app.many WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 120) SELECT n FROM s;
         CREATE TABLE app.secret (a int); CREATE USER 'narrow'@'%' IDENTIFIED BY 'secret'; GRANT SELECT (id) ON app.types TO 'narrow'@'%';",
    );
    let object = |name: &str, kind: &str| serde_json::json!({"schema": "app", "name": name, "kind": kind});
    let open = |item: serde_json::Value, browse: Option<serde_json::Value>| {
        let mut request = serde_json::json!({"operation": "open-object", "source": server.source(), "object": item});
        if let Some(browse) = browse {
            request["browse"] = browse;
        }
        same_reply("open-object", request)
    };
    let Some(types) = open(object("types", "table"), None) else { return };
    assert_eq!(types["grid"]["rows"].as_array().map(Vec::len), Some(3), "{types}");
    let filter = |column: &str, value: &str| serde_json::json!({"column": column, "value": value});
    let sort = |column: &str, descending: bool| serde_json::json!({"column": column, "descending": descending});
    let cases = [
        (object("types", "table"), Some(serde_json::json!({"search": "é"}))),
        (object("types", "table"), Some(serde_json::json!({"filters": [filter("vc", "ÉÉ")], "sorts": [sort("id", true)]}))),
        (object("types", "table"), Some(serde_json::json!({"filters": [filter("bu", "1844")]}))),
        (object("types", "table"), Some(serde_json::json!({"filters": [filter("missing", "x")]}))),
        (object("types", "table"), Some(serde_json::json!({"sorts": [sort("missing", false)]}))),
        (object("types", "view"), None),
        (object("Types", "table"), None),
        (object("pairs", "table"), None),
        (object("pairs", "table"), Some(serde_json::json!({"sorts": [sort("id", false)]}))),
        (object("pairs", "table"), Some(serde_json::json!({"search": "alpha"}))),
        (object("pairs", "table"), Some(serde_json::json!({"search": "%"}))),
        (object("pairs", "table"), Some(serde_json::json!({"search": "4"}))),
        (object("pairs", "table"), Some(serde_json::json!({"filters": [filter("hidden", "3")]}))),
        (object("pairs", "table"), Some(serde_json::json!({"filters": [filter("Name`s", "a"), filter("tenant", "1")], "sorts": [sort("Name`s", true)]}))),
        (object("v pairs", "view"), Some(serde_json::json!({"sorts": [sort("Name`s", false)]}))),
        (object("many", "table"), None),
        (object("many", "table"), Some(serde_json::json!({"page": 1}))),
        (object("many", "table"), Some(serde_json::json!({"page": 2}))),
        (object("many", "table"), Some(serde_json::json!({"page": 1000000}))),
        (object("many", "table"), Some(serde_json::json!({"page": 1000001}))),
        (object("many", "table"), Some(serde_json::json!({"page": -1}))),
        (object("missing", "table"), None),
        (object("", "table"), None),
        (serde_json::json!({"schema": "", "name": "types", "kind": "table"}), None),
    ];
    for (item, browse) in cases {
        open(item, browse).unwrap();
    }
    // A user who sees the table only through a column grant cannot select every column.
    let mut source = server.source();
    source["user"] = "narrow".into();
    let request = serde_json::json!({"operation": "open-object", "source": source, "object": object("types", "table")});
    let narrow = same_reply("open-object", request).unwrap();
    assert!(narrow["native_read_issue"].is_object(), "{narrow}");
}

#[test]
fn mysql_open_object_matches_the_go_driver() {
    let _replies = common::replies();
    open_object_matches(Flavor::MySql);
}

#[test]
fn mariadb_open_object_matches_the_go_driver() {
    let _replies = common::replies();
    open_object_matches(Flavor::MariaDb);
}

/// The session activity reply with each session's age, which moves between two runs, set to 0.
fn without_ages(mut answer: serde_json::Value) -> serde_json::Value {
    if let Some(rows) = answer["grid"]["rows"].as_array_mut() {
        for row in rows {
            row[2]["text"] = "0".into();
        }
    }
    answer
}

fn session_activity_matches(flavor: Flavor) {
    let Some(server) = Server::start(flavor) else { return };
    let go = common::reference();
    let activity = || {
        let request = serde_json::json!({"operation": "session-activity", "source": server.source()}).to_string();
        let args = ["--native-protocol=32", "session-activity"];
        let want = common::run(&go, &args, request.as_bytes(), false);
        let have = common::run(&common::rust_driver(), &args, request.as_bytes(), true);
        assert_eq!(have.code, want.code);
        let (have, want) = (without_ages(reply(&have.stdout)), without_ages(reply(&want.stdout)));
        assert_eq!(have, want, "{flavor:?}");
        want
    };
    assert_eq!(activity()["grid"]["rows"], serde_json::json!([]));
    // Another session of the same login in the same database, and one elsewhere.
    let client = server.bin.join(if flavor == Flavor::MySql { "mysql" } else { "mariadb" });
    let session = |database: &str| {
        Command::new(&client)
            .arg("--no-defaults")
            .arg(format!("--socket={}", server.dir.path().join("server.sock").display()))
            .args(["-uapp", "-psecret", database, "-e", "SELECT SLEEP(30)"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    server.sql("CREATE DATABASE elsewhere; GRANT ALL ON elsewhere.* TO 'app'@'%'");
    let mut sessions = [session("app"), session("elsewhere")];
    let started = Instant::now();
    while server.sql("SELECT COUNT(*) FROM information_schema.PROCESSLIST WHERE USER = 'app'").trim() != "2" {
        assert!(started.elapsed() < Duration::from_secs(10));
        std::thread::sleep(Duration::from_millis(100));
    }
    let listed = activity();
    assert_eq!(listed["grid"]["rows"].as_array().map(Vec::len), Some(1), "{listed}");
    // With performance_schema readable, MySQL reads it instead.
    server.sql("GRANT SELECT ON performance_schema.* TO 'app'@'%'");
    activity();
    for session in &mut sessions {
        let _ = session.kill();
        let _ = session.wait();
    }
}

#[test]
fn mysql_session_activity_matches_the_go_driver() {
    let _replies = common::replies();
    session_activity_matches(Flavor::MySql);
}

#[test]
fn mariadb_session_activity_matches_the_go_driver() {
    let _replies = common::replies();
    session_activity_matches(Flavor::MariaDb);
}

/// The Go driver diagnoses only PostgreSQL; MySQL statements are unsupported without a connection.
#[test]
fn query_diagnoses_match_the_go_driver() {
    let _replies = common::replies();
    let source = serde_json::json!({
        "engine": "mysql", "host": "127.0.0.1", "port": 1, "database": "app", "user": "app", "password": "secret",
        "read_only": true,
    });
    for sql in ["SELECT 1", "SELECT 'open", "SELECT {{a}}", "", "DELETE FROM t"] {
        let request = serde_json::json!({"operation": "diagnose-query", "source": source, "sql": sql});
        let Some(answer) = same_reply("diagnose-query", request) else { return };
        assert_eq!(answer, serde_json::json!({"sql_diagnosis": {"kind": "unsupported"}}), "{sql}");
    }
}

/// Statement spans as the editor computes them for scripts without `;` in quoted text: each up to and including its
/// semicolon.
fn script_spans(script: &str) -> serde_json::Value {
    let mut spans = Vec::new();
    let mut start = None;
    for (index, char) in script.char_indices() {
        if start.is_none() && !char.is_whitespace() {
            start = Some(index);
        }
        if char == ';' {
            spans.push(serde_json::json!({"start": start.take().unwrap(), "end": index + 1}));
        }
    }
    if let Some(start) = start {
        spans.push(serde_json::json!({"start": start, "end": script.trim_end().len()}));
    }
    serde_json::json!(spans)
}

fn query_scripts_match(flavor: Flavor) {
    let Some(server) = Server::start(flavor) else { return };
    let go = common::reference();
    server.sql(TYPES_FIXTURE);
    server.sql(
        "CREATE TABLE app.orders (id int PRIMARY KEY, label varchar(20));
         INSERT INTO app.orders WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 600) SELECT n, CONCAT('label ', n) FROM s;
         CREATE TABLE app.secret (a int); CREATE USER 'reader'@'%' IDENTIFIED BY 'secret'; GRANT SELECT ON app.orders TO 'reader'@'%';",
    );
    let source = server.source();
    let args = ["--native-protocol=32", "native-query-script"];
    let exchange = |request: &serde_json::Value, delay: Option<Duration>| {
        let request = request.to_string();
        let want = common::run_timed(&go, &args, request.as_bytes(), false, delay, &[]).0;
        let have = common::run_timed(&common::rust_driver(), &args, request.as_bytes(), true, delay, &[]).0;
        assert_eq!(have.code, want.code, "{request}");
        assert_eq!(common::without_script_elapsed(&have.stdout), common::without_script_elapsed(&want.stdout), "{flavor:?} {request}");
        reply(&want.stdout)
    };
    let script = |sql: &str, extra: serde_json::Value| {
        let mut request = serde_json::json!({"operation": "native-query-script", "source": source, "sql": sql, "sql_script": script_spans(sql)});
        for (key, value) in extra.as_object().unwrap() {
            request[key] = value.clone();
        }
        request
    };
    let param = |kind: &str, text: &str| serde_json::json!({"kind": kind, "text": text});
    let ran = exchange(
        &script(
            "SELECT 1 AS one; SELECT label FROM orders WHERE id = {{id}}; SELECT * FROM types ORDER BY id",
            serde_json::json!({"parameters": {"id": param("integer", "7")}}),
        ),
        None,
    );
    assert_eq!(ran["query_script"].as_array().map(Vec::len), Some(3), "{ran}");
    let required = exchange(&script("SELECT {{b}}; SELECT {{a}}, {{b}}", serde_json::json!({})), None);
    assert_eq!(required["required_parameters"], serde_json::json!(["b", "a"]));
    for (sql, extra) in [
        ("SELECT * FROM orders ORDER BY id", serde_json::json!({"query_row_limit": 500})),
        ("SELECT * FROM orders ORDER BY id", serde_json::json!({"query_row_limit": 1000})),
        ("SELECT * FROM orders ORDER BY id", serde_json::json!({"query_row_limit": 50})),
        ("SELECT * FROM orders", serde_json::json!({"query_row_limit": 7})),
        ("SELECT REPEAT('x', 400000) FROM orders LIMIT 4", serde_json::json!({})),
        ("SELECT 1", serde_json::json!({"query_timeout_seconds": 5})),
        ("SELECT 1", serde_json::json!({"query_timeout_seconds": 91})),
        (
            "SELECT 1; SELECT COUNT(*) FROM information_schema.columns a, information_schema.columns b, information_schema.columns c, information_schema.columns d",
            serde_json::json!({"query_timeout_seconds": 2}),
        ),
        ("SELECT 1; SELECT nope FROM orders; SELECT 3", serde_json::json!({})),
        ("SELECT 1; SELECT * FROM secret", serde_json::json!({})),
        ("SELECT 1; DELETE FROM orders", serde_json::json!({})),
        ("SELECT 1; SELECT ?", serde_json::json!({})),
        ("SELECT 1; SELECT $1", serde_json::json!({})),
        ("SELECT 1; TABLE orders", serde_json::json!({})),
        ("SHOW TABLES; VALUES ROW(1, 'a')", serde_json::json!({})),
        ("SELECT * FROM orders FOR UPDATE", serde_json::json!({})),
        ("SELECT {{a}}", serde_json::json!({"parameters": {"a": param("text", "x"), "b": param("text", "y")}})),
        ("SELECT {{a}}", serde_json::json!({"parameters": {"b": param("text", "y")}})),
        ("SELECT {{a}}", serde_json::json!({"parameters": {"a": param("integer", "x")}})),
        ("SELECT 1", serde_json::json!({"parameters": {"a": param("text", "x")}})),
        (
            "SELECT {{a}} + {{b}}, {{c}}, {{d}}, {{e}}",
            serde_json::json!({"parameters": {"a": param("text", "4"), "b": param("real", "0.5"), "c": param("boolean", "true"), "d": param("null", ""), "e": param("integer", "-9223372036854775808")}}),
        ),
        ("SELECT 1; SELECT 2; SELECT 3; SELECT 4; SELECT 5; SELECT 6; SELECT 7; SELECT 8", serde_json::json!({})),
        ("CREATE TABLE x (a int)", serde_json::json!({})),
        ("SELECT (1; 2)", serde_json::json!({})),
        ("SELECT 'open", serde_json::json!({})),
        ("SELECT `a` FROM (SELECT 1 AS a) t # note\n", serde_json::json!({})),
        ("/*!50000 SELECT 1 */", serde_json::json!({})),
    ] {
        exchange(&script(sql, extra), None);
    }
    let mut wrong = script("SELECT 1; SELECT 2", serde_json::json!({}));
    wrong["sql_script"] = serde_json::json!([{"start": 0, "end": 18}]);
    exchange(&wrong, None);
    // Connection failures carry no statement; other users see their own permissions.
    let mut reader = script("SELECT 1; SELECT * FROM secret", serde_json::json!({}));
    reader["source"]["user"] = "reader".into();
    exchange(&reader, None);
    reader["source"]["password"] = "wrong".into();
    exchange(&reader, None);
    reader["source"]["port"] = 1.into();
    exchange(&reader, None);
    // A signal during the second statement ends it and names it.
    let cancelled = exchange(&script("SELECT 1; SELECT SLEEP(8) FROM orders LIMIT 1", serde_json::json!({})), Some(Duration::from_millis(1500)));
    assert_eq!(cancelled, serde_json::json!({"query_script_issue": {"code": "cancelled", "statement": 2}}));
}

#[test]
fn mysql_query_scripts_match_the_go_driver() {
    let _replies = common::replies();
    query_scripts_match(Flavor::MySql);
}

#[test]
fn mariadb_query_scripts_match_the_go_driver() {
    let _replies = common::replies();
    query_scripts_match(Flavor::MariaDb);
}

fn relation_structures_match(flavor: Flavor) {
    let Some(server) = Server::start(flavor) else { return };
    let mysql = flavor == Flavor::MySql;
    server.sql(
        "CREATE TABLE app.parents (a int, b varchar(10), note text, PRIMARY KEY (a, b), UNIQUE KEY `u note` (note(20)));
         CREATE TABLE app.children (
           id int AUTO_INCREMENT PRIMARY KEY, pa int, pb varchar(10), qty int DEFAULT 3 CHECK (qty > 0),
           doubled int AS (qty * 2) VIRTUAL, label varchar(40) DEFAULT 'it''s, (here)',
           CONSTRAINT `child``fk` FOREIGN KEY (pa, pb) REFERENCES parents (a, b) ON DELETE CASCADE ON UPDATE SET NULL,
           CONSTRAINT positive CHECK (label <> ''), KEY descending (label DESC, qty));
         CREATE TABLE app.plain (x int);
         CREATE VIEW app.`v children` AS SELECT id, label FROM app.children;
         CREATE USER 'tabled'@'%' IDENTIFIED BY 'secret'; GRANT SELECT ON app.children TO 'tabled'@'%';
         CREATE USER 'narrow'@'%' IDENTIFIED BY 'secret'; GRANT SELECT (id, label) ON app.children TO 'narrow'@'%';
         GRANT SELECT (id) ON app.`v children` TO 'narrow'@'%'; GRANT SELECT (x) ON app.plain TO 'narrow'@'%';",
    );
    if mysql {
        server.sql("CREATE TABLE app.modern (a int, b int, INDEX expression ((a + b)), INDEX hidden (b) INVISIBLE)");
    } else {
        server.sql("CREATE TABLE app.modern (a int, b int, INDEX hidden (b) IGNORED)");
    }
    let wide: Vec<String> = (0..230).map(|index| format!("c{index} int")).collect();
    server.sql(&format!("CREATE TABLE app.wide ({}, PRIMARY KEY (c0))", wide.join(", ")));
    let object = |name: &str, kind: &str| serde_json::json!({"schema": "app", "name": name, "kind": kind});
    let structure = |user: &str, item: serde_json::Value| {
        let mut source = server.source();
        source["user"] = user.into();
        same_reply("relation-structure", serde_json::json!({"operation": "relation-structure", "source": source, "object": item}))
    };
    let Some(children) = structure("app", object("children", "table")) else { return };
    assert_eq!(children["structure"]["constraints"].as_array().map(Vec::len), Some(4), "{children}");
    for (user, item) in [
        ("app", object("parents", "table")),
        ("app", object("plain", "table")),
        ("app", object("v children", "view")),
        ("app", object("modern", "table")),
        ("app", object("wide", "table")),
        ("app", object("children", "view")),
        ("app", object("missing", "table")),
        ("app", object("", "table")),
        ("tabled", object("children", "table")),
        ("narrow", object("children", "table")),
        ("narrow", object("v children", "view")),
        ("narrow", object("plain", "table")),
    ] {
        let answer = structure(user, item.clone()).unwrap();
        assert!(answer["structure"].is_object() || answer["error"].is_string(), "{user} {item}: {answer}");
    }
}

#[test]
fn mysql_relation_structures_match_the_go_driver() {
    let _replies = common::replies();
    relation_structures_match(Flavor::MySql);
}

#[test]
fn mariadb_relation_structures_match_the_go_driver() {
    let _replies = common::replies();
    relation_structures_match(Flavor::MariaDb);
}

fn schema_names_match(flavor: Flavor) {
    let Some(server) = Server::start(flavor) else { return };
    server.sql("CREATE DATABASE `Odd``Name`; GRANT ALL ON `Odd``Name`.* TO 'app'@'%'; GRANT SELECT ON mysql.* TO 'app'@'%'");
    let names = |database: &str| {
        let mut source = server.source();
        source["database"] = database.into();
        same_reply("native-schema-names", serde_json::json!({"operation": "native-schema-names", "source": source}))
    };
    let Some(app) = names("app") else { return };
    assert_eq!(app, serde_json::json!({"schema_names": ["app"]}));
    assert_eq!(names("Odd`Name").unwrap(), serde_json::json!({"schema_names": ["Odd`Name"]}));
    assert_eq!(names("mysql").unwrap(), serde_json::json!({"schema_names": []}));
    assert!(names("absent").unwrap()["error"].is_string());
}

#[test]
fn mysql_schema_names_match_the_go_driver() {
    let _replies = common::replies();
    schema_names_match(Flavor::MySql);
}

#[test]
fn mariadb_schema_names_match_the_go_driver() {
    let _replies = common::replies();
    schema_names_match(Flavor::MariaDb);
}

fn relationships_match(flavor: Flavor) {
    let Some(server) = Server::start(flavor) else { return };
    server.sql(
        "CREATE TABLE app.parents (a int, b int, PRIMARY KEY (a, b));
         CREATE TABLE app.children (id int PRIMARY KEY, pa int, pb int, up int,
           CONSTRAINT `to parent` FOREIGN KEY (pa, pb) REFERENCES parents (a, b) ON DELETE CASCADE,
           CONSTRAINT self FOREIGN KEY (up) REFERENCES children (id));
         CREATE TABLE app.grandchildren (id int, child int, CONSTRAINT `g``c` FOREIGN KEY (child) REFERENCES children (id) ON UPDATE SET NULL);
         CREATE TABLE app.lonely (x int);
         CREATE VIEW app.v AS SELECT id FROM app.children;
         CREATE USER 'tabled'@'%' IDENTIFIED BY 'secret';
         GRANT SELECT ON app.children TO 'tabled'@'%'; GRANT SELECT ON app.parents TO 'tabled'@'%';
         GRANT SELECT (id, child) ON app.grandchildren TO 'tabled'@'%';
         CREATE USER 'narrow'@'%' IDENTIFIED BY 'secret';
         GRANT SELECT (id, pa) ON app.children TO 'narrow'@'%'; GRANT SELECT (a) ON app.parents TO 'narrow'@'%';",
    );
    let object = |name: &str, kind: &str| serde_json::json!({"schema": "app", "name": name, "kind": kind});
    let relationships = |user: &str, item: serde_json::Value| {
        let mut source = server.source();
        source["user"] = user.into();
        same_reply("object-relationships", serde_json::json!({"operation": "object-relationships", "source": source, "object": item}))
    };
    let Some(children) = relationships("app", object("children", "table")) else { return };
    assert_eq!(children["snapshot"]["tables"].as_array().map(Vec::len), Some(3), "{children}");
    for (user, item) in [
        ("app", object("parents", "table")),
        ("app", object("grandchildren", "table")),
        ("app", object("lonely", "table")),
        ("app", object("v", "view")),
        ("app", object("missing", "table")),
        ("tabled", object("children", "table")),
        ("tabled", object("parents", "table")),
        ("narrow", object("children", "table")),
        ("narrow", object("parents", "table")),
    ] {
        let answer = relationships(user, item.clone()).unwrap();
        assert!(answer["snapshot"].is_object() || answer["error"].is_string(), "{user} {item}: {answer}");
    }
}

#[test]
fn mysql_relationships_match_the_go_driver() {
    let _replies = common::replies();
    relationships_match(Flavor::MySql);
}

#[test]
fn mariadb_relationships_match_the_go_driver() {
    let _replies = common::replies();
    relationships_match(Flavor::MariaDb);
}

fn schema_snapshots_match(flavor: Flavor) {
    let Some(server) = Server::start(flavor) else { return };
    server.sql(
        "CREATE TABLE app.parents (a int, b int, label varchar(20) NOT NULL DEFAULT 'x', PRIMARY KEY (a, b));
         CREATE TABLE app.children (
           id int AUTO_INCREMENT PRIMARY KEY, pa int, pb int, qty int NOT NULL DEFAULT -5, small tinyint NOT NULL DEFAULT 7,
           price decimal(10,2), seen datetime(3), born date, stamp timestamp NULL DEFAULT NULL, note text,
           big bigint, CONSTRAINT `to parent` FOREIGN KEY (pa, pb) REFERENCES parents (a, b) ON DELETE CASCADE,
           CONSTRAINT positive CHECK (qty <> 0), KEY by_parent (pa, pb), KEY by_note (note(10)), UNIQUE KEY one_big (big),
           KEY `by qty` (qty DESC));
         INSERT INTO app.parents VALUES (1, 1, 'a');
         INSERT INTO app.children (pa, pb) VALUES (1, 1), (1, 1);
         CREATE TABLE app.plain (x int, y varchar(3)) ENGINE=MyISAM;
         CREATE TABLE app.solo (k int PRIMARY KEY, v int, KEY by_v (v));
         CREATE TRIGGER app.bump BEFORE INSERT ON app.solo FOR EACH ROW SET NEW.v = NEW.v + 1;
         CREATE VIEW app.v AS SELECT id, note FROM app.children;
         CREATE USER 'tabled'@'%' IDENTIFIED BY 'secret';
         GRANT SELECT ON app.children TO 'tabled'@'%'; GRANT SELECT, TRIGGER ON app.solo TO 'tabled'@'%';
         GRANT SELECT ON app.v TO 'tabled'@'%';
         CREATE USER 'narrow'@'%' IDENTIFIED BY 'secret';
         GRANT SELECT (id, pa) ON app.children TO 'narrow'@'%'; GRANT SELECT (id) ON app.v TO 'narrow'@'%';",
    );
    let snapshot = |user: &str, schema: &str| {
        let mut source = server.source();
        source["user"] = user.into();
        same_reply("native-schema-snapshot", serde_json::json!({"operation": "native-schema-snapshot", "source": source, "schema_name": schema}))
    };
    let Some(app) = snapshot("app", "app") else { return };
    let tables = app["snapshot"]["tables"].as_array().cloned().unwrap_or_default();
    assert_eq!(tables.len(), 5, "{app}");
    assert!(tables.iter().any(|table| table["migration_append"].is_object()), "{app}");
    assert!(tables.iter().any(|table| table["migration_indexes"]["indexes"].as_array().is_some_and(|indexes| !indexes.is_empty())), "{app}");
    for (user, schema) in [("tabled", "app"), ("narrow", "app"), ("app", "missing"), ("app", "App")] {
        let answer = snapshot(user, schema).unwrap();
        assert!(answer["snapshot"].is_object() || answer["error"].is_string(), "{user} {schema}: {answer}");
    }
    // Server settings that change what SHOW CREATE TABLE writes.
    server.sql("SET GLOBAL sql_mode = CONCAT(@@GLOBAL.sql_mode, ',ANSI_QUOTES')");
    snapshot("app", "app").unwrap();
    server.sql("SET GLOBAL sql_mode = 'NO_BACKSLASH_ESCAPES'");
    snapshot("app", "app").unwrap();
}

#[test]
fn mysql_schema_snapshots_match_the_go_driver() {
    let _replies = common::replies();
    schema_snapshots_match(Flavor::MySql);
}

#[test]
fn mariadb_schema_snapshots_match_the_go_driver() {
    let _replies = common::replies();
    schema_snapshots_match(Flavor::MariaDb);
}

fn data_snapshots_match(flavor: Flavor) {
    let Some(server) = Server::start(flavor) else { return };
    server.sql(TYPES_FIXTURE);
    server.sql(
        "CREATE TABLE app.keyed (
           id bigint unsigned PRIMARY KEY, tiny tinyint, flag tinyint(1), small smallint unsigned, f float, d double,
           price decimal(12,4), name varchar(30), body text, raw varbinary(20), blobby blob, bits bit(10), born date,
           seen datetime(3), stamp timestamp(6) NULL, span time(2), doc json, kind enum('a','b'), tags set('x','y'));
         INSERT INTO app.keyed VALUES
           (18446744073709551615, -128, 1, 65535, 3.14159, 2.718281828459045, -12.5000, 'é ünicode', REPEAT('t', 50), 0x00ff10, 0xdeadbeef, b'1010101010',
            '2024-02-29', '2024-02-29 12:34:56.789', '2024-01-02 03:04:05.123456', '-12:34:56.78', '{\"a\": [1, 2]}', 'b', 'x,y'),
           (1, NULL, NULL, NULL, 1e-7, 1e300, 0, '', NULL, '', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL),
           (2, 0, 0, 0, 100000, 1234567.5, 99999999.9999, 'x', 'y', 0x01, 0x02, b'0', '0001-01-01', '9999-12-31 23:59:59', NULL, '838:59:59', 'null', 'a', '');
         CREATE TABLE app.composite (a int, b varchar(10), v int, PRIMARY KEY (b, a));
         INSERT INTO app.composite VALUES (1, 'x', 1), (2, 'x', 2), (1, 'y', 3);
         CREATE TABLE app.nokey (a int);
         CREATE TABLE app.floatkey (f float PRIMARY KEY);
         CREATE TABLE app.yearly (id int PRIMARY KEY, y year);
         CREATE TABLE app.myisam (id int PRIMARY KEY) ENGINE=MyISAM;
         CREATE TABLE app.parent (id int PRIMARY KEY);
         CREATE TABLE app.child (id int PRIMARY KEY, p int, FOREIGN KEY (p) REFERENCES app.parent (id));
         CREATE TABLE app.big (id int PRIMARY KEY, body longtext);
         INSERT INTO app.big VALUES (1, REPEAT('x', 1048577));
         CREATE VIEW app.v AS SELECT id FROM app.parent;
         CREATE USER 'narrow'@'%' IDENTIFIED BY 'secret'; GRANT SELECT (a, b) ON app.composite TO 'narrow'@'%';
         CREATE USER 'tabled'@'%' IDENTIFIED BY 'secret'; GRANT SELECT ON app.composite TO 'tabled'@'%';
         CREATE USER 'wide'@'%' IDENTIFIED BY 'secret'; GRANT SELECT ON app.* TO 'wide'@'%'; GRANT PROCESS ON *.* TO 'wide'@'%';",
    );
    let object = |name: &str, kind: &str| serde_json::json!({"schema": "app", "name": name, "kind": kind});
    let snapshot = |user: &str, item: serde_json::Value| {
        let mut source = server.source();
        source["user"] = user.into();
        same_reply("native-data-snapshot", serde_json::json!({"operation": "native-data-snapshot", "source": source, "object": item}))
    };
    let Some(keyed) = snapshot("app", object("keyed", "table")) else { return };
    assert_eq!(keyed["native_data_snapshot"]["rows"].as_array().map(Vec::len), Some(3), "{keyed}");
    let types = snapshot("app", object("types", "table")).unwrap();
    assert!(types["native_data_snapshot"].is_object() || types["native_data_issue"].is_object(), "{types}");
    for (user, item) in [
        ("app", object("composite", "table")),
        ("app", object("nokey", "table")),
        ("app", object("floatkey", "table")),
        ("app", object("yearly", "table")),
        ("app", object("myisam", "table")),
        ("app", object("parent", "table")),
        ("app", object("child", "table")),
        ("app", object("big", "table")),
        ("app", object("v", "table")),
        ("app", object("v", "view")),
        ("app", object("missing", "table")),
        ("narrow", object("composite", "table")),
        ("tabled", object("composite", "table")),
    ] {
        let answer = snapshot(user, item.clone()).unwrap();
        assert!(answer["native_data_snapshot"].is_object() || answer["native_data_issue"].is_object(), "{user} {item}: {answer}");
    }
    // With the InnoDB dictionary readable, MySQL offers deletions unless another table references the rows.
    let deletable = |name: &str| snapshot("wide", object(name, "table")).unwrap()["native_data_snapshot"]["deletion_supported"].clone();
    let (composite, parent) = (deletable("composite"), deletable("parent"));
    if flavor == Flavor::MySql {
        assert_eq!((composite, parent), (serde_json::json!(true), serde_json::json!(false)));
    }
}

#[test]
fn mysql_data_snapshots_match_the_go_driver() {
    let _replies = common::replies();
    data_snapshots_match(Flavor::MySql);
}

#[test]
fn mariadb_data_snapshots_match_the_go_driver() {
    let _replies = common::replies();
    data_snapshots_match(Flavor::MariaDb);
}

fn data_scans_match(flavor: Flavor) {
    let Some(server) = Server::start(flavor) else { return };
    let mut fixture = String::from(
        "CREATE TABLE app.single (id int PRIMARY KEY, v varchar(10));
         CREATE TABLE app.pair (a smallint, b bigint, v int, PRIMARY KEY (a, b));
         CREATE TABLE app.ubig (id bigint unsigned PRIMARY KEY, v int);
         INSERT INTO app.ubig VALUES (0, 1), (9223372036854775807, 2), (9223372036854775808, 3), (18446744073709551615, 4);
         CREATE TABLE app.utiny (id tinyint(3) unsigned PRIMARY KEY);
         INSERT INTO app.utiny VALUES (0), (1), (255);
         CREATE TABLE app.downward (a int, b int, PRIMARY KEY (a DESC, b DESC));
         INSERT INTO app.downward VALUES (1, 1), (1, 2), (2, 1);
         CREATE TABLE app.mixed (a int, b int, PRIMARY KEY (a, b DESC));
         INSERT INTO app.mixed VALUES (1, 1);
         CREATE TABLE app.zero (id int(5) zerofill PRIMARY KEY);
         INSERT INTO app.zero VALUES (1);
         CREATE TABLE app.texts (id varchar(5) PRIMARY KEY);
         INSERT INTO app.texts VALUES ('a');
         CREATE TABLE app.nokey (id int);
         CREATE TABLE app.empty (id int PRIMARY KEY);",
    );
    for id in 1..=23 {
        fixture.push_str(&format!("INSERT INTO app.single VALUES ({id}, 'r{id}');"));
    }
    for a in -2..=2 {
        for b in [i64::MIN, -1, 0, 5, i64::MAX] {
            fixture.push_str(&format!("INSERT INTO app.pair VALUES ({a}, {b}, {a});"));
        }
    }
    server.sql(&fixture);
    let source = server.source();
    let table = |name: &str| serde_json::json!({"schema": "app", "name": name, "kind": "table"});
    let run = |operation: &str, fields: serde_json::Value| {
        let mut request = serde_json::json!({"operation": operation, "source": source.clone()});
        request.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        same_reply(operation, request)
    };
    let Some(_) = run("native-data-scan", serde_json::json!({"object": table("single"), "native_data_scan": {"limit": 5}})) else { return };
    // Every page of each table, following the cursor the first page hands out.
    for (name, limit) in [("single", 7), ("pair", 4), ("ubig", 1), ("ubig", 3), ("utiny", 2), ("downward", 1), ("empty", 5), ("single", 1024)] {
        let first = run("native-data-scan", serde_json::json!({"object": table(name), "native_data_scan": {"limit": limit}})).unwrap();
        let page = &first["native_data_scan"];
        assert!(page.is_object(), "{name}: {first}");
        let (through, shape) = (page["through"].clone(), page["shape"].clone());
        let mut after = page["rows"].as_array().unwrap().last().map(|row| row["key"].clone());
        let mut more = page["has_more"].as_bool().unwrap();
        let mut seen = page["rows"].as_array().unwrap().len();
        while more {
            let next = run(
                "native-data-scan",
                serde_json::json!({"object": table(name), "native_data_scan": {"limit": limit, "after": after, "through": through, "shape": shape}}),
            )
            .unwrap();
            let page = &next["native_data_scan"];
            assert!(page.is_object(), "{name}: {next}");
            seen += page["rows"].as_array().unwrap().len();
            after = page["rows"].as_array().unwrap().last().map(|row| row["key"].clone());
            more = page["has_more"].as_bool().unwrap();
        }
        let _ = seen;
        // Probes of present and missing rows by the first page's layout.
        let layout = page["layout_revision"].as_str().unwrap_or_default().to_owned();
        assert!(name == "empty" || !layout.is_empty(), "{name}: {first}");
        if let Some(row) = page["rows"].as_array().unwrap().first() {
            let mut missing = row["key"].clone();
            missing[0] = match missing[0].as_i64() {
                Some(0) => serde_json::json!(100),
                Some(number) => serde_json::json!(number - 1),
                None => serde_json::json!({"unsigned": "17"}),
            };
            let probe = run(
                "native-data-probe",
                serde_json::json!({"object": table(name), "native_data_probe": {"layout_revision": layout, "keys": [row["key"], missing]}}),
            )
            .unwrap();
            let revisions = &probe["native_data_probe"]["revisions"];
            assert!(revisions[0] == row["revision"] && revisions[1].is_null(), "{name} {row} {missing} {probe}");
            for keys in [
                serde_json::json!([row["key"], row["key"]]),
                serde_json::json!([[2147483648i64]]),
                serde_json::json!([[1, 2, 3]]),
                serde_json::json!([[{"unsigned": "18446744073709551615"}]]),
                serde_json::json!([[{"uuid": "00000000-0000-0000-0000-00000000000a"}]]),
            ] {
                run("native-data-probe", serde_json::json!({"object": table(name), "native_data_probe": {"layout_revision": layout, "keys": keys}}));
            }
            run(
                "native-data-probe",
                serde_json::json!({"object": table(name), "native_data_probe": {"layout_revision": "0".repeat(64), "keys": [row["key"]]}}),
            );
        }
    }
    let shape = "a".repeat(64);
    for (name, input) in [
        ("texts", serde_json::json!({"limit": 5})),
        ("nokey", serde_json::json!({"limit": 5})),
        ("mixed", serde_json::json!({"limit": 5})),
        ("zero", serde_json::json!({"limit": 5})),
        ("missing", serde_json::json!({"limit": 5})),
        ("single", serde_json::json!({"limit": 0})),
        ("single", serde_json::json!({"limit": 1025})),
        ("single", serde_json::json!({"limit": 5, "after": [3], "through": [9], "shape": shape})),
        ("single", serde_json::json!({"limit": 5, "after": [9], "through": [3], "shape": shape})),
        ("single", serde_json::json!({"limit": 5, "after": [3], "through": [3, 4], "shape": shape})),
        (
            "single",
            serde_json::json!({"limit": 5, "after": [{"uuid": "00000000-0000-0000-0000-00000000000a"}], "through": [{"uuid": "00000000-0000-0000-0000-00000000000b"}], "shape": shape}),
        ),
        ("ubig", serde_json::json!({"limit": 5, "after": [{"unsigned": "3"}], "through": [{"unsigned": "9"}], "shape": shape})),
        ("texts", serde_json::json!({"limit": 5, "after": [1], "through": [2], "shape": shape})),
        ("mixed", serde_json::json!({"limit": 5, "after": [1], "through": [2], "shape": shape})),
    ] {
        run("native-data-scan", serde_json::json!({"object": table(name), "native_data_scan": input}));
    }
    for name in ["mixed", "zero", "texts", "nokey"] {
        run("native-data-probe", serde_json::json!({"object": table(name), "native_data_probe": {"layout_revision": "0".repeat(64), "keys": [[1]]}}));
    }
    // A changed table makes the next page stale.
    let first = run("native-data-scan", serde_json::json!({"object": table("single"), "native_data_scan": {"limit": 5}})).unwrap();
    let page = &first["native_data_scan"];
    server.sql("ALTER TABLE app.single ADD COLUMN extra int");
    let stale = run(
        "native-data-scan",
        serde_json::json!({"object": table("single"),
        "native_data_scan": {"limit": 5, "after": page["rows"][4]["key"], "through": page["through"], "shape": page["shape"]}}),
    )
    .unwrap();
    assert_eq!(stale["native_data_issue"]["code"], "stale", "{stale}");
}

#[test]
fn mysql_data_scans_match_the_go_driver() {
    let _replies = common::replies();
    data_scans_match(Flavor::MySql);
}

#[test]
fn mariadb_data_scans_match_the_go_driver() {
    let _replies = common::replies();
    data_scans_match(Flavor::MariaDb);
}

/// The file and row count of an export's frames.
fn deframe(raw: &[u8]) -> Option<(Vec<u8>, u32)> {
    let rest = raw.strip_prefix(b"dataflect-database-driver native-protocol=32\n".as_slice())?;
    let mut rest = rest.strip_prefix(b"CYDBEXP1".as_slice())?;
    let mut file = Vec::new();
    loop {
        let length = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        rest = &rest[4..];
        if length == 0 {
            let count = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?);
            return (rest.len() == 4).then_some((file, count));
        }
        assert!(length <= 64 * 1024);
        file.extend_from_slice(rest.get(..length)?);
        rest = &rest[length..];
    }
}

/// Run an export through both drivers: the same status, and on success the same file and row count.
fn compare_export(server: &Server, user: &str, operation: &str, fields: &serde_json::Value) -> Option<(String, u32, i32)> {
    compare_export_in(server, user, operation, fields, &[])
}

fn compare_export_in(server: &Server, user: &str, operation: &str, fields: &serde_json::Value, env: &[(&str, &str)]) -> Option<(String, u32, i32)> {
    let go = common::reference();
    let mut request = serde_json::json!({"operation": operation, "source": server.source()});
    request["source"]["user"] = user.into();
    for (key, value) in fields.as_object().unwrap() {
        request[key] = value.clone();
    }
    let request = request.to_string();
    let args = ["--native-protocol=32", operation];
    let want = common::run_timed(&go, &args, request.as_bytes(), false, None, env).0;
    let have = common::run_timed(&common::rust_driver(), &args, request.as_bytes(), true, None, env).0;
    assert_eq!(have.code, want.code, "{request}");
    let (want_frames, have_frames) = (deframe(&want.raw), deframe(&have.raw));
    assert_eq!(have_frames.is_some(), want_frames.is_some(), "{request}");
    let code = want.code.unwrap_or(-1);
    let Some((want_file, want_count)) = want_frames else { return Some((String::new(), u32::MAX, code)) };
    let (have_file, have_count) = have_frames.unwrap();
    assert_eq!(String::from_utf8_lossy(&have_file), String::from_utf8_lossy(&want_file), "{request}");
    assert_eq!(have_count, want_count, "{request}");
    Some((String::from_utf8(want_file).unwrap(), want_count, code))
}

fn exports_match(flavor: Flavor) {
    let Some(server) = Server::start(flavor) else { return };
    server.sql(
        "CREATE TABLE app.kinds (id int PRIMARY KEY, tiny tinyint, small smallint unsigned, medium mediumint, big bigint,
           ubig bigint unsigned, f float, d double, price decimal(12,4), yr year, flag bit(3), name varchar(40), body text,
           fixed char(3), born date, seen datetime(6), span time(3), doc json, kind enum('a','=b'), tags set('x','y'));
         INSERT INTO app.kinds VALUES
           (1, -128, 65535, -8388608, -9223372036854775808, 18446744073709551615, 3.14159, 2.718281828459045, -12.5000,
            2024, NULL, '=SUM(A1)', 'line\\r\\nnext', 'abc', '2024-02-29', '2024-02-29 12:34:56.789000', '-838:59:59.000',
            '{\"a\": \"<b>&\"}', '=b', 'x,y'),
           (2, NULL, 0, 0, 0, 9223372036854775807, 1e-7, 1e300, 0, 1901, NULL, '', '\\\\back', '', '1000-01-01',
            '9999-12-31 23:59:59', '00:00:00', 'null', 'a', ''),
           (3, 5, 1, 1, 1, 0, 100000, 1234567.5, 99999999.9999, NULL, NULL, ' \\t-lead, \"q\"', NULL, NULL, NULL, NULL, NULL,
            NULL, NULL, NULL),
           (4, -5, 2, 2, -7, 1, -0.5, -1e-7, -0.0001, NULL, NULL, '-5', '+x', '@', NULL, NULL, NULL, NULL, NULL, NULL);
         CREATE TABLE app.blobs (id int PRIMARY KEY, b varbinary(10), bl blob, bits bit(10));
         INSERT INTO app.blobs VALUES (1, 0x00ff10, 0xdeadbeef, b'1010101010'), (2, '', '', b'0'), (3, NULL, NULL, NULL);
         CREATE TABLE app.stamps (id int PRIMARY KEY, at timestamp(6) NULL);
         INSERT INTO app.stamps VALUES (1, '2024-01-02 03:04:05.123456'), (2, NULL), (3, '2038-01-19 03:14:07');
         CREATE TABLE app.nostamps (id int PRIMARY KEY, at timestamp NULL);
         INSERT INTO app.nostamps VALUES (1, NULL);
         CREATE VIEW app.kinds_view AS SELECT id, name FROM app.kinds;
         CREATE TABLE app.`=odd` (`=name` varchar(5), ` spaced` int, dup int);
         INSERT INTO app.`=odd` VALUES ('@a', 1, 2);",
    );
    let table = |name: &str, kind: &str| serde_json::json!({"schema": "app", "name": name, "kind": kind});
    let both = |fields: serde_json::Value| {
        let csv = compare_export(&server, "app", "native-export-csv", &fields);
        let jsonl = compare_export(&server, "app", "native-export-jsonl", &fields);
        (csv, jsonl)
    };
    // Every type family through the text protocol (an unfiltered relation) and the binary one (a query).
    let (csv, jsonl) = both(serde_json::json!({"object": table("kinds", "table")}));
    let Some(csv) = csv else { return };
    assert_eq!((csv.1, jsonl.unwrap().1), (4, 4));
    let (csv, jsonl) = both(serde_json::json!({"sql": "SELECT * FROM app.kinds ORDER BY id"}));
    assert_eq!((csv.unwrap().1, jsonl.unwrap().1), (4, 4));
    // Binary columns cannot be CSV and are base64 in JSON Lines.
    let (csv, jsonl) = both(serde_json::json!({"object": table("blobs", "table")}));
    assert_eq!(csv.unwrap().2, 1);
    assert!(jsonl.unwrap().0.contains("$binary"));
    // TIMESTAMP values need a fixed session zone; without one the export exits with its own status.
    let (csv, jsonl) = both(serde_json::json!({"object": table("stamps", "table")}));
    assert_eq!((csv.unwrap().2, jsonl.unwrap().2), (24, 24));
    let (csv, _) = both(serde_json::json!({"object": table("nostamps", "table")}));
    assert_eq!(csv.unwrap().1, 1);
    for zone in ["'+00:00'", "'+05:30'", "'-03:00'", "'UTC'"] {
        if zone == "'UTC'" && server.try_sql(&format!("SET GLOBAL time_zone={zone}")).is_err() {
            continue;
        }
        server.sql(&format!("SET GLOBAL time_zone={zone}"));
        let (csv, jsonl) = both(serde_json::json!({"sql": "SELECT * FROM app.stamps"}));
        assert_eq!((csv.unwrap().1, jsonl.unwrap().1), (3, 3), "{zone}");
    }
    server.sql("SET GLOBAL time_zone='SYSTEM'");
    // Relations with the grid's settings, a view, odd names, and refusals.
    for fields in [
        serde_json::json!({"object": table("kinds", "table"), "browse": {"filters": [{"column": "name", "value": "u"}], "sorts": [{"column": "big", "descending": true}], "page": 0, "search": ""}}),
        serde_json::json!({"object": table("kinds", "table"), "browse": {"filters": [], "sorts": [], "page": 0, "search": "2"}}),
        serde_json::json!({"object": table("kinds", "table"), "browse": {"filters": [], "sorts": [{"column": "f", "descending": false}], "page": 0, "search": ""}}),
        serde_json::json!({"object": table("kinds", "table"), "browse": {"filters": [], "sorts": [], "page": 1, "search": ""}}),
        serde_json::json!({"object": table("kinds", "table"), "browse": {"filters": [{"column": "missing", "value": "e"}], "sorts": [], "page": 0, "search": ""}}),
        serde_json::json!({"object": table("kinds_view", "view")}),
        serde_json::json!({"object": table("kinds_view", "table")}),
        serde_json::json!({"object": table("kinds", "materialized view")}),
        serde_json::json!({"object": table("missing", "table")}),
        serde_json::json!({"object": table("=odd", "table")}),
        serde_json::json!({"sql": "SELECT id, id FROM app.kinds"}),
        serde_json::json!({"sql": "SELECT * FROM app.kinds WHERE id = {{id}}", "parameters": {"id": {"kind": "integer", "text": "1"}}}),
        serde_json::json!({"sql": "SELECT * FROM app.kinds WHERE name = {{name}}", "parameters": {"name": {"kind": "text", "text": "=SUM(A1)"}}}),
        serde_json::json!({"sql": "SELECT * FROM app.kinds WHERE id = {{id}}"}),
        serde_json::json!({"sql": "SELECT 1 AS `=x`, NULL AS n, 1.5 AS dec_lit, 1e3 AS dbl, CAST(1 AS UNSIGNED) AS u"}),
        serde_json::json!({"sql": "DELETE FROM app.kinds"}),
        serde_json::json!({"sql": "SELECT * FROM app.kinds; SELECT 1"}),
        serde_json::json!({"sql": "SELECT * FROM app.missing"}),
        serde_json::json!({"sql": "SELECT * FROM app.kinds WHERE name = \"=SUM(A1)\""}),
    ] {
        both(fields);
    }
}

#[test]
fn mysql_exports_match_the_go_driver() {
    let _replies = common::replies();
    exports_match(Flavor::MySql);
}

#[test]
fn mariadb_exports_match_the_go_driver() {
    let _replies = common::replies();
    exports_match(Flavor::MariaDb);
}

fn session_time_zones_match(flavor: Flavor) {
    let Some(server) = Server::start(flavor) else { return };
    server.sql(
        "CREATE TABLE app.stamps (id int PRIMARY KEY, at timestamp(3) NULL, local datetime NULL);
         INSERT INTO app.stamps VALUES (1, '2024-01-02 03:04:05.250', '2024-01-02 03:04:05'), (2, NULL, NULL);",
    );
    let table = serde_json::json!({"schema": "app", "name": "stamps", "kind": "table"});
    for zone in ["+00:00", "+05:30", "-13:59", "+14:00", "-03:00"] {
        let mut source = server.source();
        source["mysql_session_time_zone"] = zone.into();
        let run = |operation: &str, fields: serde_json::Value| {
            let mut request = serde_json::json!({"operation": operation, "source": source.clone()});
            request.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
            same_reply(operation, request)
        };
        let Some(verified) = run("verify-profile", serde_json::json!({})) else { return };
        // MariaDB accepts offsets from -12:59 to +13:00 only, so the login itself fails at the edges.
        let refused = flavor.mariadb() && matches!(zone, "-13:59" | "+14:00");
        assert_eq!(verified.get("profile_verified").is_some(), !refused, "{zone}: {verified}");
        run("query", serde_json::json!({"sql": "SELECT @@session.time_zone, at, local, UNIX_TIMESTAMP(at) FROM app.stamps ORDER BY id"}));
        run("open-object", serde_json::json!({"object": table}));
        run("native-data-snapshot", serde_json::json!({"object": table}));
        run("native-data-scan", serde_json::json!({"object": table, "native_data_scan": {"limit": 5}}));
        for operation in ["native-export-csv", "native-export-jsonl"] {
            compare_export(&server, "app", operation, &serde_json::json!({"object": table, "source": source.clone()}));
        }
    }
}

#[test]
fn mysql_session_time_zones_match_the_go_driver() {
    let _replies = common::replies();
    session_time_zones_match(Flavor::MySql);
}

#[test]
fn mariadb_session_time_zones_match_the_go_driver() {
    let _replies = common::replies();
    session_time_zones_match(Flavor::MariaDb);
}

/// Reads through an SSH bastion (`sshDatabaseConnector`): each operation through `jump`, and the same replies when
/// the bastion refuses the host key, the alias is invalid, the configuration is missing, or the database behind it
/// fails.
fn ssh_bastions_match(flavor: Flavor) {
    let Some(server) = Server::start(flavor) else { return };
    let Some(bastion) = Bastion::start() else { return };
    server.sql(
        "CREATE TABLE app.items (id int PRIMARY KEY, name varchar(20)); INSERT INTO app.items VALUES (1, 'a'), (2, 'b'); GRANT SELECT ON app.* TO 'app'@'%'",
    );
    let config = bastion.config();
    let env = [("DATAFLECT_SSH_CONFIG", config.as_str())];
    let object = serde_json::json!({"schema": "app", "name": "items", "kind": "table"});
    let operations = [
        ("verify-profile", serde_json::json!({})),
        ("query", serde_json::json!({"sql": "SELECT id, name FROM items ORDER BY id"})),
        ("objects", serde_json::json!({})),
        ("lookup-object", serde_json::json!({"object": {"schema": "app", "name": "items", "kind": ""}})),
        ("open-object", serde_json::json!({"object": object})),
        ("native-schema-names", serde_json::json!({})),
        ("relation-structure", serde_json::json!({"object": object})),
        ("object-relationships", serde_json::json!({"object": object})),
        ("native-query-script", serde_json::json!({"sql": "SELECT 1", "sql_script": [{"start": 0, "end": 8}]})),
        ("native-data-snapshot", serde_json::json!({"object": object})),
        ("native-data-scan", serde_json::json!({"object": object, "native_data_scan": {"limit": 1}})),
    ];
    let run = |operation: &str, source: &serde_json::Value, fields: &serde_json::Value, env: &[(&str, &str)]| {
        let mut request = fields.clone();
        request["operation"] = operation.into();
        request["source"] = server.source();
        for (key, value) in source.as_object().unwrap() {
            request["source"][key] = value.clone();
        }
        compare_in(operation, &request, env)
    };
    let jump = serde_json::json!({"ssh_bastion": "jump"});
    for (operation, fields) in &operations {
        let Some(answer) = run(operation, &jump, fields, &env) else { return };
        assert!(!answer.contains("issue") && !answer.contains("\"error\""), "{operation}: {answer}");
    }
    let export = |source: &serde_json::Value, env: &[(&str, &str)]| {
        for operation in ["native-export-csv", "native-export-jsonl"] {
            for fields in [serde_json::json!({"object": object}), serde_json::json!({"sql": "SELECT * FROM items"})] {
                let mut fields = fields;
                fields["source"] = server.source();
                for (key, value) in source.as_object().unwrap() {
                    fields["source"][key] = value.clone();
                }
                compare_export_in(&server, "app", operation, &fields, env);
            }
        }
    };
    export(&jump, &env);
    let refused = |code: &str| {
        let text = match code {
            "invalid_alias" => "Enter a valid OpenSSH host alias.",
            "client_unavailable" => "The system OpenSSH client or selected configuration is unavailable.",
            _ => "The SSH bastion could not connect to the database endpoint.",
        };
        format!("dataflect-database-driver native-protocol=32\n{{\"ssh_issue\":{{\"code\":\"{code}\"}},\"error\":\"{text}\"}}\n")
    };
    for (alias, code) in [("unknown", "connection_failed"), ("changed", "connection_failed"), ("-jump", "invalid_alias")] {
        assert_eq!(run("verify-profile", &serde_json::json!({"ssh_bastion": alias}), &serde_json::json!({}), &env).unwrap(), refused(code), "{alias}");
    }
    let closed = serde_json::json!({"ssh_bastion": "jump", "port": 1});
    assert_eq!(run("query", &closed, &serde_json::json!({"sql": "SELECT 1"}), &env).unwrap(), refused("connection_failed"));
    for (source, env) in [
        (serde_json::json!({"ssh_bastion": "unknown"}), &env[..]),
        (serde_json::json!({"ssh_bastion": "changed"}), &env[..]),
        (serde_json::json!({"ssh_bastion": "-jump"}), &env[..]),
        (serde_json::json!({"ssh_bastion": "jump"}), &[("DATAFLECT_SSH_CONFIG", "relative/config")][..]),
        (serde_json::json!({"ssh_bastion": "jump"}), &[("DATAFLECT_SSH_CONFIG", "/missing/config")][..]),
        (serde_json::json!({"ssh_bastion": "jump"}), &[][..]),
        (serde_json::json!({"ssh_bastion": "jump", "password": "wrong"}), &env[..]),
        (serde_json::json!({"ssh_bastion": "jump", "host": "localhost"}), &env[..]),
        (closed.clone(), &env[..]),
        (serde_json::json!({"ssh_bastion": "jump", "ca_certificate_pem": server.file("other-ca.pem")}), &env[..]),
        (serde_json::json!({"ssh_bastion": "jump", "mysql_session_time_zone": "+03:00"}), &env[..]),
    ] {
        for (operation, fields) in &operations {
            run(operation, &source, fields, env);
        }
        export(&source, env);
    }
}

#[test]
fn mysql_ssh_bastions_match_the_go_driver() {
    let _replies = common::replies();
    ssh_bastions_match(Flavor::MySql);
}

#[test]
fn mariadb_ssh_bastions_match_the_go_driver() {
    let _replies = common::replies();
    ssh_bastions_match(Flavor::MariaDb);
}

/// Jump hosts before the bastion, which the Go driver never had, with the fixture's server as every hop: MySQL
/// reads through each chain over verified TLS, a bad host key on the first hop or on the bastion is the bastion's own
/// failure, no OpenSSH client outlives its run, and a backup refuses jump hosts as it refuses a bastion.
#[test]
fn mysql_ssh_jump_chains_reach_the_database() {
    let Some(server) = Server::start(Flavor::MySql) else { return };
    let Some(bastion) = Bastion::start() else { return };
    server.sql("CREATE TABLE app.items (id int PRIMARY KEY, name varchar(20)); INSERT INTO app.items VALUES (1, 'a'); GRANT SELECT ON app.* TO 'app'@'%'");
    let config = bastion.config();
    let env = [("DATAFLECT_SSH_CONFIG", config.as_str())];
    let run = |operation: &str, route: serde_json::Value, fields: serde_json::Value| {
        let mut request = fields;
        request["operation"] = operation.into();
        request["source"] = server.source();
        for (key, value) in route.as_object().unwrap() {
            request["source"][key] = value.clone();
        }
        let request = request.to_string();
        common::run_timed(&common::rust_driver(), &["--native-protocol=32", operation], request.as_bytes(), true, None, &env).0
    };
    let reply = |operation: &str, route: serde_json::Value, fields: serde_json::Value| {
        let outcome = run(operation, route.clone(), fields);
        assert_eq!(outcome.code, Some(0), "{route}: {}", outcome.stdout);
        outcome.stdout
    };
    let quick = Duration::from_secs(1);
    for count in 1..=3 {
        let route = serde_json::json!({"ssh_bastion": "jump", "ssh_jumps": vec!["jump"; count]});
        let verified = reply("verify-profile", route.clone(), serde_json::json!({}));
        assert!(verified.contains("profile_verified"), "{route}: {verified}");
        let grid = reply("query", route.clone(), serde_json::json!({"sql": "SELECT name FROM items"}));
        assert!(grid.contains("\"grid\"") && grid.contains("\"a\""), "{route}: {grid}");
        bastion.assert_no_clients(quick, &route.to_string());
    }
    let failed = reply("verify-profile", serde_json::json!({"ssh_bastion": "unknown"}), serde_json::json!({}));
    assert!(failed.contains(r#""ssh_issue":{"code":"connection_failed"}"#), "{failed}");
    for (jumps, alias) in [(vec!["unknown"], "jump"), (vec!["changed", "jump"], "jump"), (vec!["jump"], "unknown"), (vec!["jump", "jump"], "changed")] {
        let route = serde_json::json!({"ssh_bastion": alias, "ssh_jumps": jumps});
        assert_eq!(reply("verify-profile", route.clone(), serde_json::json!({})), failed, "{route}");
        bastion.assert_no_clients(quick, &route.to_string());
    }
    let route = serde_json::json!({"ssh_bastion": "jump", "ssh_jumps": ["jump", "stall"]});
    let stalled = reply("verify-profile", route.clone(), serde_json::json!({}));
    assert!(!stalled.contains("profile_verified"), "{stalled}");
    bastion.assert_no_clients(quick, &route.to_string());
    let backup = |route: serde_json::Value| run("native-mysql-backup", route, serde_json::json!({}));
    let refused = backup(serde_json::json!({"ssh_bastion": "jump"}));
    assert!(refused.code != Some(0) && refused.raw == common::BANNER.as_bytes(), "{refused:?}");
    for route in [serde_json::json!({"ssh_jumps": ["jump"]}), serde_json::json!({"ssh_bastion": "jump", "ssh_jumps": ["jump"]})] {
        assert_eq!(backup(route.clone()), refused, "{route}");
    }
}

/// In-app host key approval (stage 2) through MySQL: see [`common::check_host_key_approval`].
#[test]
fn mysql_ssh_host_keys_can_be_approved_in_the_app() {
    let Some(server) = Server::start(Flavor::MySql) else { return };
    let Some(bastion) = Bastion::start_without_penalties() else { return };
    let run = |operation: &str, route: serde_json::Value, fields: serde_json::Value, env: &[(&str, &str)]| {
        let mut request = serde_json::json!({"operation": operation});
        request["source"] = server.source();
        for (key, value) in fields.as_object().unwrap() {
            request[key] = value.clone();
        }
        for (key, value) in route.as_object().unwrap() {
            request["source"][key] = value.clone();
        }
        common::run_timed(&common::rust_driver(), &["--native-protocol=32", operation], request.to_string().as_bytes(), true, None, env).0
    };
    let object = serde_json::json!({"schema": "app", "name": "items", "kind": "table"});
    let probes = [
        ("query", serde_json::json!({"sql": "SELECT 1"})),
        ("native-schema-names", serde_json::json!({})),
        ("native-query-script", serde_json::json!({"sql": "SELECT 1", "sql_script": [{"start": 0, "end": 8}]})),
        ("native-data-snapshot", serde_json::json!({"object": object})),
        ("native-export-csv", serde_json::json!({"sql": "SELECT 1"})),
    ];
    common::check_host_key_approval(&bastion, &run, "profile_verified", &probes);
}

/// SIGTERM through a bastion: the same reply as Go, about as soon, and no OpenSSH process left behind.
#[test]
fn sigterm_cancels_a_mysql_query_through_a_bastion_as_in_go() {
    let _replies = common::replies();
    let Some(server) = Server::start(Flavor::MySql) else { return };
    let Some(bastion) = Bastion::start() else { return };
    let go = common::reference();
    let config = bastion.config();
    let env = [("DATAFLECT_SSH_CONFIG", config.as_str())];
    let mut request = serde_json::json!({"operation": "query", "source": server.source(), "sql": "SELECT SLEEP(30)"});
    request["source"]["ssh_bastion"] = "jump".into();
    let (args, request) = (["--native-protocol=32", "query"], request.to_string());
    let delay = Some(std::time::Duration::from_millis(2000));
    let (want, go_time) = common::run_timed(&go, &args, request.as_bytes(), false, delay, &env);
    let (have, rust_time) = common::run_timed(&common::rust_driver(), &args, request.as_bytes(), true, delay, &env);
    assert_eq!(have, want);
    assert!(want.stdout.contains("cancelled"), "{}", want.stdout);
    let go_time = common::go_time(go_time, delay);
    assert!(rust_time.abs_diff(go_time) < std::time::Duration::from_millis(1500), "Go took {go_time:?}, Rust {rust_time:?}");
    std::thread::sleep(std::time::Duration::from_millis(300));
    let leftover = Command::new("pgrep").args(["-f", &format!("-F {config}")]).output().unwrap();
    assert!(leftover.stdout.is_empty(), "{}", String::from_utf8_lossy(&leftover.stdout));
}

const EDIT_FIXTURE: &str = "
    CREATE TABLE app.people (id int PRIMARY KEY, name varchar(20) NOT NULL, note text, score decimal(6,2), twice int AS (id * 2));
    CREATE TABLE app.floaty (k float PRIMARY KEY, v int);
    CREATE TABLE app.pairs (a int, b varchar(10), v int, PRIMARY KEY (b, a));
    CREATE TABLE app.wide (id bigint unsigned PRIMARY KEY, d decimal(9,3), v int);
    CREATE TABLE app.counted (id int AUTO_INCREMENT PRIMARY KEY, v int DEFAULT 7);
    CREATE TABLE app.nokey (v int);
    CREATE TABLE app.old (id int PRIMARY KEY) ENGINE=MyISAM;
    CREATE TABLE app.watched (id int PRIMARY KEY, v int);
    CREATE TRIGGER app.watched_audit BEFORE UPDATE ON app.watched FOR EACH ROW SET NEW.v = NEW.v;
    CREATE VIEW app.people_view AS SELECT id, name FROM app.people;
    CREATE USER 'plain'@'%' IDENTIFIED BY 'secret';
    GRANT SELECT, INSERT, UPDATE, DELETE ON app.* TO 'plain'@'%';";

const EDIT_RESET: &str = "
    DELETE FROM app.people; INSERT INTO app.people (id, name, note, score) VALUES (1, 'a', NULL, 1.50), (2, 'b', 'é<&>', -3.25);
    DELETE FROM app.floaty; INSERT INTO app.floaty VALUES (1.1, 1), (-2.5, 2);
    DELETE FROM app.pairs; INSERT INTO app.pairs VALUES (1, 'x', 10), (2, 'x', 20);
    DELETE FROM app.wide; INSERT INTO app.wide VALUES (18446744073709551615, 1.5, 1);
    DELETE FROM app.counted; ALTER TABLE app.counted AUTO_INCREMENT = 1; INSERT INTO app.counted (v) VALUES (1)";

const EDIT_DUMP: &str = "SELECT * FROM app.people ORDER BY id; SELECT * FROM app.floaty ORDER BY k; SELECT * FROM app.pairs ORDER BY b, a;
    SELECT * FROM app.wide; SELECT * FROM app.counted ORDER BY id";

/// A staged edit request: `fields` over a writable `app` connection with a native review.
fn edit_request(server: &Server, operation: &str, fields: serde_json::Value) -> serde_json::Value {
    let mut request = serde_json::json!({"operation": operation, "source": server.source(), "native_review": "development"});
    request["source"]["read_only"] = (operation == "check-row-edits").into();
    for (key, value) in fields.as_object().unwrap() {
        if key == "source" {
            for (key, value) in value.as_object().unwrap() {
                request["source"][key] = value.clone();
            }
        } else {
            request[key] = value.clone();
        }
    }
    request
}

/// An apply through each driver from the same starting rows: the same reply and the same rows after it.
fn compare_apply(server: &Server, request: &serde_json::Value) -> Option<serde_json::Value> {
    compare_write(server, "apply", request, EDIT_RESET, EDIT_DUMP)
}

/// A write through each driver after `reset`: the same reply and the same `dump` after it.
fn compare_write(server: &Server, operation: &str, request: &serde_json::Value, reset: &str, dump: &str) -> Option<serde_json::Value> {
    compare_write_in(server, operation, request, reset, dump, &[])
}

/// `compare_write` with `env` set for both drivers.
fn compare_write_in(server: &Server, operation: &str, request: &serde_json::Value, reset: &str, dump: &str, env: &[(&str, &str)]) -> Option<serde_json::Value> {
    let go = common::reference();
    let (args, request) = (["--native-protocol=32", operation], request.to_string());
    server.sql(reset);
    let want = common::run_timed(&go, &args, request.as_bytes(), false, None, env).0;
    let want_rows = server.sql(dump);
    common::observed(&want_rows);
    server.sql(reset);
    let have = common::run_timed(&common::rust_driver(), &args, request.as_bytes(), true, None, env).0;
    let have_rows = server.sql(dump);
    assert_eq!((have.code, &have.stdout), (want.code, &want.stdout), "{request}");
    assert_eq!(have_rows, want_rows, "{request}");
    Some(reply(&want.stdout))
}

fn native_edits_match(flavor: Flavor) {
    let Some(server) = Server::start(flavor) else { return };
    server.sql(EDIT_FIXTURE);
    server.sql(EDIT_RESET);
    let table = |name: &str| serde_json::json!({"schema": "app", "name": name, "kind": "table"});
    let text = |value: &str| serde_json::json!({"kind": "text", "text": value});
    let null = serde_json::json!({"kind": "null", "text": ""});
    let update = |column: &str, original: serde_json::Value, replacement: serde_json::Value| serde_json::json!({"kind": "update", "column": column, "original": original, "replacement": replacement});
    let insert = |values: serde_json::Value| serde_json::json!({"kind": "insert", "column": "", "values": values});
    let delete = |original: serde_json::Value| serde_json::json!({"kind": "delete", "column": "", "original": original});
    let person = serde_json::json!({"id": text("1"), "name": text("a"), "note": (null.clone()), "score": text("1.50"), "twice": text("2")});
    let rename = update("name", serde_json::json!({"id": text("1"), "name": text("a")}), text("z"));

    for (name, source) in [
        ("people", serde_json::json!({})),
        ("nokey", serde_json::json!({})),
        ("old", serde_json::json!({})),
        ("watched", serde_json::json!({})),
        ("missing", serde_json::json!({})),
        ("people", serde_json::json!({"user": "plain"})),
        ("people", serde_json::json!({"password": "wrong"})),
    ] {
        let request = edit_request(&server, "check-row-edits", serde_json::json!({"object": table(name), "source": source}));
        let Some(answer) = same_reply("check-row-edits", request) else { return };
        if name == "people" && source.as_object().unwrap().is_empty() {
            assert_eq!(answer, serde_json::json!({"editable": true, "has_primary_key": true}));
        }
    }
    let view = edit_request(&server, "check-row-edits", serde_json::json!({"object": {"schema": "app", "name": "people_view", "kind": "view"}}));
    same_reply("check-row-edits", view).unwrap();

    let plans = [
        ("people", vec![rename.clone()], serde_json::json!({})),
        ("people", vec![update("name", serde_json::json!({"id": text("1"), "name": text("a")}), null.clone())], serde_json::json!({})),
        ("people", vec![update("note", serde_json::json!({"id": text("2"), "note": text("é<&>")}), text("n")), rename.clone()], serde_json::json!({})),
        ("people", vec![update("id", serde_json::json!({"id": text("1")}), text("5"))], serde_json::json!({})),
        ("people", vec![update("twice", serde_json::json!({"id": text("1"), "twice": text("2")}), text("5"))], serde_json::json!({})),
        ("people", vec![update("name", serde_json::json!({"id": (null.clone()), "name": text("a")}), text("z"))], serde_json::json!({})),
        ("people", vec![update("name", serde_json::json!({"id": text("x"), "name": text("a")}), text("z"))], serde_json::json!({})),
        ("people", vec![rename.clone(), rename.clone()], serde_json::json!({})),
        ("people", vec![rename.clone(), delete(person.clone())], serde_json::json!({})),
        ("people", vec![insert(serde_json::json!({"id": text("9"), "name": text("n"), "score": text("2.5")}))], serde_json::json!({})),
        ("people", vec![insert(serde_json::json!({"id": text("9"), "twice": text("1")}))], serde_json::json!({})),
        ("people", vec![insert(serde_json::json!({"id": text("9"), "nope": text("1")}))], serde_json::json!({})),
        ("people", vec![insert(serde_json::json!({"id": text("9"), "name": (null.clone())}))], serde_json::json!({})),
        ("people", vec![insert(serde_json::json!({"id": text("9"), "name": {"kind": "binary", "text": "00"}}))], serde_json::json!({})),
        ("people", vec![delete(person.clone())], serde_json::json!({})),
        ("people", vec![delete(serde_json::json!({"id": text("1")}))], serde_json::json!({})),
        ("people", vec![serde_json::json!({"kind": "merge", "column": "name"})], serde_json::json!({})),
        ("people", vec![rename.clone(); 51], serde_json::json!({})),
        ("people", vec![], serde_json::json!({})),
        ("people", vec![rename.clone()], serde_json::json!({"user": "plain"})),
        ("people", vec![rename.clone()], serde_json::json!({"mysql_session_time_zone": "+03:00"})),
        ("floaty", vec![update("v", serde_json::json!({"k": text("1.1"), "v": text("1")}), text("5"))], serde_json::json!({})),
        ("floaty", vec![update("v", serde_json::json!({"k": text("inf"), "v": text("1")}), text("5"))], serde_json::json!({})),
        ("floaty", vec![delete(serde_json::json!({"k": text("-2.5"), "v": text("2")}))], serde_json::json!({})),
        ("pairs", vec![update("v", serde_json::json!({"a": text("2"), "b": text("x"), "v": text("20")}), text("21"))], serde_json::json!({})),
        ("wide", vec![update("v", serde_json::json!({"id": text("18446744073709551615"), "v": text("1")}), text("2"))], serde_json::json!({})),
        ("wide", vec![update("v", serde_json::json!({"id": text("-1"), "v": text("1")}), text("2"))], serde_json::json!({})),
        ("counted", vec![insert(serde_json::json!({}))], serde_json::json!({})),
        ("nokey", vec![update("v", serde_json::json!({"v": text("1")}), text("2"))], serde_json::json!({})),
        ("nokey", vec![insert(serde_json::json!({"v": text("1")}))], serde_json::json!({})),
        ("old", vec![insert(serde_json::json!({"id": text("1")}))], serde_json::json!({})),
        ("watched", vec![insert(serde_json::json!({"id": text("1")}))], serde_json::json!({})),
    ];
    for (name, changes, source) in &plans {
        let request = edit_request(&server, "plan", serde_json::json!({"object": table(name), "changes": changes, "source": source}));
        let answer = same_reply("plan", request).unwrap();
        if *name == "floaty" && changes[0]["original"]["k"]["text"] == "1.1" {
            assert!(answer.to_string().contains("1.100000023841858"), "{answer}");
        }
    }

    // Applies of reviewed plans: each driver from the same rows, with the same reply and the same rows after.
    let reviewed = |name: &str, changes: &serde_json::Value| {
        let request = edit_request(&server, "plan", serde_json::json!({"object": table(name), "changes": changes}));
        let digest = same_reply("plan", request).unwrap()["change_digest"].clone();
        edit_request(&server, "apply", serde_json::json!({"object": table(name), "changes": changes, "reviewed_change_digest": digest}))
    };
    let applies = [
        (
            "people",
            serde_json::json!([
                rename,
                insert(serde_json::json!({"id": text("9"), "name": text("n")})),
                delete(serde_json::json!({"id": text("2"), "name": text("b"), "note": text("é<&>"), "score": text("-3.25"), "twice": text("4")}))
            ]),
        ),
        // A value the column rounds: MySQL notes the truncation, and the batch is rolled back.
        ("people", serde_json::json!([update("score", serde_json::json!({"id": text("1"), "score": text("1.50")}), text("1.234"))])),
        // A row that no longer holds the loaded value.
        ("people", serde_json::json!([update("name", serde_json::json!({"id": text("1"), "name": text("changed")}), text("z"))])),
        ("people", serde_json::json!([insert(serde_json::json!({"id": text("1"), "name": text("dup")}))])),
        ("people", serde_json::json!([update("name", serde_json::json!({"id": text("1"), "name": text("a")}), text("way too long for twenty"))])),
        (
            "floaty",
            serde_json::json!([
                update("v", serde_json::json!({"k": text("1.1"), "v": text("1")}), text("5")),
                delete(serde_json::json!({"k": text("-2.5"), "v": text("2")}))
            ]),
        ),
        ("pairs", serde_json::json!([update("v", serde_json::json!({"a": text("2"), "b": text("x"), "v": text("20")}), text("21"))])),
        ("wide", serde_json::json!([update("v", serde_json::json!({"id": text("18446744073709551615"), "v": text("1")}), text("2"))])),
        ("counted", serde_json::json!([insert(serde_json::json!({})), insert(serde_json::json!({"v": (null.clone())}))])),
    ];
    for (name, changes) in &applies {
        server.sql(EDIT_RESET);
        let request = reviewed(name, changes);
        if compare_apply(&server, &request).is_none() {
            return;
        }
    }
    server.sql(EDIT_RESET);
    let mut stale = reviewed("people", &serde_json::json!([update("name", serde_json::json!({"id": text("1"), "name": text("a")}), text("z"))]));
    stale["reviewed_change_digest"] = "0".repeat(64).into();
    let answer = compare_apply(&server, &stale).unwrap();
    assert_eq!(answer["error"], "The staged plan changed after review. Review it again before applying.");
}

#[test]
fn mysql_native_edits_match_the_go_driver() {
    let _replies = common::replies();
    native_edits_match(Flavor::MySql);
}

#[test]
fn mariadb_native_edits_match_the_go_driver() {
    let _replies = common::replies();
    native_edits_match(Flavor::MariaDb);
}

const SQL_WRITE_FIXTURE: &str = "
    CREATE TABLE app.items (id int PRIMARY KEY, name varchar(10) NOT NULL, note text, price decimal(6,2), flag tinyint(1),
      data varbinary(4), fixed binary(2), born date, seen datetime(3), doc json, big bigint unsigned, f float, d double, idx int, KEY (idx));
    CREATE TABLE app.stamped (id int PRIMARY KEY, v int, changed timestamp DEFAULT CURRENT_TIMESTAMP ON UPDATE CURRENT_TIMESTAMP);
    CREATE TABLE app.counted (id int AUTO_INCREMENT PRIMARY KEY, v int);
    CREATE TABLE app.many (id int PRIMARY KEY, v int);
    CREATE TABLE app.old (id int PRIMARY KEY, v int) ENGINE=MyISAM;
    CREATE TABLE app.watched (id int PRIMARY KEY, v int);
    CREATE TRIGGER app.watched_audit BEFORE UPDATE ON app.watched FOR EACH ROW SET NEW.v = NEW.v;
    CREATE USER 'inserter'@'%' IDENTIFIED BY 'secret';
    GRANT INSERT ON app.items TO 'inserter'@'%';";

const SQL_WRITE_RESET: &str = "
    DELETE FROM app.items; INSERT INTO app.items (id, name, note, price, flag, data, fixed, big) VALUES
      (1, 'a', NULL, 1.50, 1, X'01', X'0102', 18446744073709551615), (2, 'b', 'é', NULL, NULL, NULL, NULL, 0), (3, 'c', NULL, NULL, NULL, NULL, NULL, 1);
    DELETE FROM app.counted; INSERT INTO app.counted VALUES (1, 1);
    DELETE FROM app.many; INSERT INTO app.many WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 60) SELECT n, 1 FROM s";

const SQL_WRITE_DUMP: &str = "SELECT id, name, note, price, flag, HEX(data), HEX(fixed), born, seen, doc, big, f, d, idx FROM app.items ORDER BY id;
    SELECT * FROM app.counted ORDER BY id; SELECT COUNT(*) FROM app.many";

fn sql_write_request(server: &Server, apply: bool, sql: &str, extra: serde_json::Value) -> serde_json::Value {
    let operation = if apply { "native-sql-write-apply" } else { "native-sql-write-review" };
    let mut request = serde_json::json!({"operation": operation, "source": server.source(), "sql": sql, "native_sql_write": {"environment": "development"}});
    request["source"]["read_only"] = (!apply).into();
    for (key, value) in extra.as_object().unwrap() {
        if key == "source" {
            for (key, value) in value.as_object().unwrap() {
                request["source"][key] = value.clone();
            }
        } else {
            request[key] = value.clone();
        }
    }
    request
}

fn sql_writes_match(flavor: Flavor) {
    let Some(server) = Server::start(flavor) else { return };
    server.sql(SQL_WRITE_FIXTURE);
    server.sql(SQL_WRITE_RESET);
    let none = serde_json::json!({});
    let reviews = [
        ("UPDATE app.items SET name = 'z', note = NULL WHERE id = 1", none.clone()),
        ("UPDATE `app`.`items` SET `name` = 'z' WHERE note IS NULL AND flag IS NOT NULL;", none.clone()),
        ("UPDATE app.items SET idx = 5 WHERE id = 1", none.clone()),
        ("UPDATE app.items SET id = 5 WHERE id = 1", none.clone()),
        ("DELETE FROM app.items WHERE flag IS NULL", none.clone()),
        ("DELETE FROM app.items WHERE id = 99", none.clone()),
        (
            "INSERT INTO app.items (id, name, flag, data, fixed, born, seen, doc, big, f, d) VALUES (9, 'n', TRUE, X'0aFF', x'0102', '2024-02-29', '2024-02-29 12:00:00.123', '{\"a\": [1]}', 18446744073709551615, 0.5, 1e300)",
            none.clone(),
        ),
        ("INSERT INTO app.items (id, name) VALUES (1, 'dup')", none.clone()),
        ("INSERT INTO app.items (name) VALUES ('nokey')", none.clone()),
        ("INSERT INTO app.items (id) VALUES (9)", none.clone()),
        ("UPDATE app.items SET name = 'way too long' WHERE id = 1", none.clone()),
        ("UPDATE app.items SET price = 1.234 WHERE id = 1", none.clone()),
        ("UPDATE app.items SET price = -9999.99 WHERE id = 1", none.clone()),
        ("UPDATE app.items SET data = X'0102030405' WHERE id = 1", none.clone()),
        ("UPDATE app.items SET fixed = X'01' WHERE id = 1", none.clone()),
        ("UPDATE app.items SET big = -1 WHERE id = 1", none.clone()),
        ("UPDATE app.items SET f = 0.1 WHERE id = 1", none.clone()),
        ("UPDATE app.items SET seen = '2024-01-01 00:00:00.1234' WHERE id = 1", none.clone()),
        ("UPDATE app.items SET born = '2024-02-30' WHERE id = 1", none.clone()),
        ("UPDATE app.items SET doc = '{bad' WHERE id = 1", none.clone()),
        ("UPDATE app.items SET flag = 'yes' WHERE id = 1", none.clone()),
        ("UPDATE app.items SET name = 'a\\b' WHERE id = 1", none.clone()),
        ("UPDATE \"app\".items SET name = 'z' WHERE id = 1", none.clone()),
        ("UPDATE app.items SET name = {{n}} WHERE id = {{id}}", none.clone()),
        (
            "UPDATE app.items SET name = {{n}} WHERE id = {{id}}",
            serde_json::json!({"parameters": {"n": {"kind": "text", "text": "p"}, "id": {"kind": "integer", "text": "2"}}}),
        ),
        (
            "UPDATE app.items SET name = {{n}} WHERE id = {{id}}",
            serde_json::json!({"parameters": {"n": {"kind": "integer", "text": "5"}, "id": {"kind": "integer", "text": "2"}}}),
        ),
        ("UPDATE app.items SET name = {{n}} WHERE id = {{id}}", serde_json::json!({"parameters": {"n": {"kind": "text", "text": "p"}}})),
        ("UPDATE app.items SET name = 'z' WHERE id = 1", serde_json::json!({"object": {"schema": "app", "name": "other", "kind": "table"}})),
        ("UPDATE app.stamped SET v = 1 WHERE id = 1", none.clone()),
        ("DELETE FROM app.stamped WHERE id = 1", none.clone()),
        ("UPDATE app.watched SET v = 1 WHERE id = 1", none.clone()),
        ("UPDATE app.old SET v = 1 WHERE id = 1", none.clone()),
        ("UPDATE app.missing SET v = 1 WHERE id = 1", none.clone()),
        ("DELETE FROM app.many WHERE v = 1", none.clone()),
        ("INSERT INTO app.counted (id, v) VALUES (0, 5)", none.clone()),
        ("INSERT INTO app.items (id, name) VALUES (9, 'n')", serde_json::json!({"source": {"user": "inserter"}})),
        ("UPDATE app.items SET name = 'z' WHERE id = 1", serde_json::json!({"source": {"password": "wrong"}})),
        ("UPDATE app.items SET name = 'z' WHERE id = 1", serde_json::json!({"native_sql_write": {"environment": "production"}})),
    ];
    for (sql, extra) in &reviews {
        let request = sql_write_request(&server, false, sql, extra.clone());
        let Some(answer) = same_reply("native-sql-write-review", request) else { return };
        eprintln!("review {sql}: {answer}");
    }
    let applies = [
        ("UPDATE app.items SET name = 'z', note = NULL WHERE id = 1", none.clone()),
        ("DELETE FROM app.items WHERE flag IS NULL", none.clone()),
        (
            "INSERT INTO app.items (id, name, flag, data, fixed, born, seen, doc, big, f, d) VALUES (9, 'n', TRUE, X'0aFF', x'0102', '2024-02-29', '2024-02-29 12:00:00.123', '{\"a\": [1]}', 18446744073709551615, 0.5, 1e300)",
            none.clone(),
        ),
        ("INSERT INTO app.counted (id, v) VALUES (0, 5)", none.clone()),
        (
            "UPDATE app.items SET name = {{n}} WHERE id = {{id}}",
            serde_json::json!({"parameters": {"n": {"kind": "text", "text": "p"}, "id": {"kind": "integer", "text": "2"}}}),
        ),
    ];
    for (sql, extra) in &applies {
        server.sql(SQL_WRITE_RESET);
        let review = same_reply("native-sql-write-review", sql_write_request(&server, false, sql, extra.clone())).unwrap();
        let digest = review["native_sql_write"]["digest"].clone();
        assert!(digest.is_string(), "{sql}: {review}");
        let mut extra = extra.clone();
        extra["native_sql_write"] = serde_json::json!({"environment": "development", "digest": digest});
        let request = sql_write_request(&server, true, sql, extra.clone());
        let Some(answer) = compare_write(&server, "native-sql-write-apply", &request, SQL_WRITE_RESET, SQL_WRITE_DUMP) else { return };
        eprintln!("apply {sql}: {answer}");
        extra["native_sql_write"]["digest"] = "0".repeat(64).into();
        let stale = sql_write_request(&server, true, sql, extra);
        let answer = compare_write(&server, "native-sql-write-apply", &stale, SQL_WRITE_RESET, SQL_WRITE_DUMP).unwrap();
        assert_eq!(answer["native_sql_write_issue"]["code"], "conflict", "{sql}");
    }
}

#[test]
fn mysql_sql_writes_match_the_go_driver() {
    let _replies = common::replies();
    sql_writes_match(Flavor::MySql);
}

#[test]
fn mariadb_sql_writes_match_the_go_driver() {
    let _replies = common::replies();
    sql_writes_match(Flavor::MariaDb);
}

const IMPORT_FIXTURE: &str = "
    CREATE TABLE app.imported (id int PRIMARY KEY, name varchar(10) NOT NULL, note text, price decimal(6,2), flag tinyint(1),
      data varbinary(4), fixed binary(2), born date, seen datetime(3), stamp timestamp(3) NULL, doc json, big bigint unsigned,
      f float, d double, small tinyint unsigned, gen int AS (id + 1), tiny tinytext);
    CREATE TABLE app.required (id int PRIMARY KEY, kind enum('a','b') NOT NULL);";

const IMPORT_RESET: &str = "DELETE FROM app.imported; INSERT INTO app.imported (id, name) VALUES (1, 'one')";

const IMPORT_DUMP: &str = "SELECT id, name, note, price, flag, HEX(data), HEX(fixed), born, seen, CAST(stamp AS CHAR), doc, big, f, d, small, gen,
    tiny FROM app.imported ORDER BY id";

const IMPORT_FIELDS: &[&str] = &["id", "name", "note", "price", "flag", "data", "fixed", "born", "seen", "stamp", "doc", "big", "f", "d", "small", "tiny"];

fn import_request(server: &Server, operation: &str, format: &str, document: &str, mapping: Option<&[&str]>, zone: Option<&str>) -> serde_json::Value {
    use base64::Engine;
    let mut input = serde_json::json!({
        "format": format, "contents": base64::engine::general_purpose::STANDARD.encode(document), "environment": "development",
    });
    if let Some(names) = mapping {
        input["mapping"] = names.iter().map(|name| serde_json::json!({"source": name, "target": name})).collect();
    }
    let mut request = serde_json::json!({
        "operation": operation, "source": server.source(), "object": {"schema": "app", "name": "imported", "kind": "table"},
        "native_import": input,
    });
    request["source"]["read_only"] = (operation != "native-import-apply").into();
    if let Some(zone) = zone {
        request["source"]["mysql_session_time_zone"] = zone.into();
    }
    request
}

/// Preview a document in both drivers, then apply it with the reviewed digest from the same rows in both.
fn import_matches(server: &Server, format: &str, document: &str, mapping: &[&str], zone: Option<&str>) -> serde_json::Value {
    server.sql(IMPORT_RESET);
    let preview = import_request(server, "native-import-preview", format, document, Some(mapping), zone);
    let reviewed = same_reply("native-import-preview", preview.clone()).unwrap();
    let digest = reviewed["native_import"]["digest"].as_str().map_or("0".repeat(64), str::to_owned);
    let mut apply = preview;
    apply["operation"] = "native-import-apply".into();
    apply["source"]["read_only"] = false.into();
    apply["native_import"]["digest"] = digest.into();
    let applied = compare_write(server, "native-import-apply", &apply, IMPORT_RESET, IMPORT_DUMP).unwrap();
    eprintln!("import {format} {zone:?}: {reviewed} -> {applied}");
    applied
}

fn imports_match(flavor: Flavor) {
    let Some(server) = Server::start(flavor) else { return };
    server.sql(IMPORT_FIXTURE);
    server.sql(IMPORT_RESET);
    let header = IMPORT_FIELDS.join(",");
    let csv = format!(
        "{header}\n\
         2,plain,\"a, \"\"b\"\"\",12.5,1,\\N,\\N,2024-02-29,2024-01-02 03:04:05.123,2024-01-02 03:04:05.5,\"{{\"\"a\"\": [1]}}\",18446744073709551615,0.5,1e300,255,tiny\n\
         3,\\N2,\\N,-9999.99,0,\\N,\\N,\\N,\\N,\\N,null,0,-0,-1.5e-10,0,\\N\n"
    );
    let jsonl = concat!(
        r#"{"id": 4, "name": "json", "note": null, "price": 1.25, "flag": true, "data": {"$binary": "AAEC"}, "fixed": {"$binary": "AAE="}, "born": "2020-01-01", "seen": "2020-01-01T00:00:00", "stamp": "2024-06-01T12:00:00.25+03:00", "doc": "{\"k\": \"v\"}", "big": 5, "f": 1, "d": 2, "small": 3, "tiny": "é"}"#,
        "\n",
        r#"{"id": 5, "name": "z", "note": "x", "price": null, "flag": false, "data": null, "fixed": null, "born": null, "seen": null, "stamp": "2024-06-01T00:30:00Z", "doc": null, "big": null, "f": null, "d": null, "small": null, "tiny": null}"#,
        "\n",
    );
    for operation in ["native-import-inspect", "native-import-preview"] {
        let mapping = (operation != "native-import-inspect").then_some(IMPORT_FIELDS);
        for (format, document) in [("csv", csv.as_str()), ("jsonl", jsonl)] {
            same_reply(operation, import_request(&server, operation, format, document, mapping, Some("+03:00"))).unwrap();
        }
    }
    import_matches(&server, "csv", &csv, IMPORT_FIELDS, None);
    for zone in [Some("+03:00"), Some("-05:30"), Some("+00:00"), None] {
        let applied = import_matches(&server, "jsonl", jsonl, IMPORT_FIELDS, zone);
        // The explicit instants need a fixed session zone.
        assert_eq!(applied["native_import_issue"].is_object(), zone.is_none(), "{applied}");
    }
    // Cells refused, each against the field it is in.
    let refused = [
        r#"{"id": 9, "name": "x", "price": 1.234}"#,
        r#"{"id": 9, "name": "x", "price": 10000}"#,
        r#"{"id": 9, "name": "way too long"}"#,
        r#"{"id": 9, "name": "x", "flag": 2}"#,
        r#"{"id": 9, "name": "x", "flag": "yes"}"#,
        r#"{"id": 9, "name": "x", "data": {"$binary": "AAECAwQ="}}"#,
        r#"{"id": 9, "name": "x", "data": "text"}"#,
        r#"{"id": 9, "name": "x", "fixed": {"$binary": "AA=="}}"#,
        r#"{"id": 9, "name": "x", "big": -1}"#,
        r#"{"id": 9, "name": "x", "small": 256}"#,
        r#"{"id": 9, "name": "x", "seen": "2024-01-01 00:00:00.1234"}"#,
        r#"{"id": 9, "name": "x", "seen": "2024-01-01T00:00:00Z"}"#,
        r#"{"id": 9, "name": "x", "stamp": "2024-01-01T00:00:00-00:00"}"#,
        r#"{"id": 9, "name": "x", "stamp": "2024-02-30T00:00:00+01:00"}"#,
        r#"{"id": 9, "name": "x", "stamp": "2024-01-01T00:00:00.0001+01:00"}"#,
        r#"{"id": 9, "name": "x", "stamp": "1970-01-01T00:00:00Z"}"#,
        r#"{"id": 9, "name": "x", "born": "0000-01-01"}"#,
        r#"{"id": 9, "name": "x", "doc": "{bad"}"#,
        r#"{"id": 9, "name": "x", "tiny": "€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€€"}"#,
        r#"{"id": 9, "name": null}"#,
        r#"{"id": 1, "name": "duplicate"}"#,
        r#"{"id": 9, "name": "x"}"#,
    ];
    for document in refused {
        let names: Vec<String> = serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(document).unwrap().keys().cloned().collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        import_matches(&server, "jsonl", &format!("{document}\n"), &names, Some("+03:00"));
    }
    // Mappings, targets and requests refused.
    import_matches(&server, "jsonl", "{\"id\": 9, \"name\": \"x\", \"gen\": 1}\n", &["id", "name", "gen"], None);
    import_matches(&server, "jsonl", "{\"id\": 9}\n", &["id"], None);
    import_matches(&server, "csv", "id,name\n9,x\n", &["id", "nope"], None);
    let mut copy = import_request(&server, "native-import-preview", "sqlite-jsonl", "{\"id\": 9}\n", Some(&["id"]), None);
    same_reply("native-import-preview", copy.clone()).unwrap();
    copy["object"]["name"] = "required".into();
    copy["native_import"]["format"] = "jsonl".into();
    same_reply("native-import-preview", copy.clone()).unwrap();
    copy["object"]["name"] = "missing".into();
    same_reply("native-import-inspect", {
        let mut inspect = copy.clone();
        inspect["operation"] = "native-import-inspect".into();
        inspect["native_import"].as_object_mut().unwrap().remove("mapping");
        inspect
    })
    .unwrap();
}

#[test]
fn mysql_imports_match_the_go_driver() {
    let _replies = common::replies();
    imports_match(Flavor::MySql);
}

#[test]
fn mariadb_imports_match_the_go_driver() {
    let _replies = common::replies();
    imports_match(Flavor::MariaDb);
}

const TRANSFER_COLUMNS: &str = "id int PRIMARY KEY, name varchar(20), price decimal(6,2), f float, d double, b bit(8), u bigint unsigned,
    bin varbinary(8), at datetime(3), doc json";

fn transfer_fixture() -> String {
    format!(
        "CREATE TABLE app.src ({TRANSFER_COLUMNS});
         CREATE TABLE app.dst ({TRANSFER_COLUMNS});
         CREATE TABLE app.indexed ({TRANSFER_COLUMNS}, KEY (name));
         CREATE TABLE app.other (id int PRIMARY KEY, name varchar(20));
         CREATE TABLE app.generated (id int PRIMARY KEY, name varchar(20) AS (CONCAT('g', id)), price decimal(6,2), f float, d double,
           b bit(8), u bigint unsigned, bin varbinary(8), at datetime(3), doc json);
         CREATE TABLE app.stamped (id int PRIMARY KEY, name varchar(20), price decimal(6,2), f float, d double, b bit(8), u bigint unsigned,
           bin varbinary(8), at datetime(3) ON UPDATE CURRENT_TIMESTAMP(3), doc json);
         CREATE TABLE app.parent ({TRANSFER_COLUMNS});
         CREATE TABLE app.child (id int PRIMARY KEY, parent int, FOREIGN KEY (parent) REFERENCES app.parent (id));
         CREATE TABLE app.usrc (id bigint unsigned PRIMARY KEY, v int);
         CREATE TABLE app.udst (id bigint unsigned PRIMARY KEY, v int);"
    )
}

const TRANSFER_RESET: &str = "
    DELETE FROM app.child;
    DELETE FROM app.src; DELETE FROM app.dst; DELETE FROM app.indexed; DELETE FROM app.generated; DELETE FROM app.stamped; DELETE FROM app.parent;
    INSERT INTO app.src VALUES (1, 'same', 1.50, 0.1, 1e300, b'10101010', 18446744073709551615, X'00FF', '2024-01-02 03:04:05.250', '{\"a\": [1]}'),
      (2, 'new', -2.25, -0.5, -1.5e-10, b'1', 0, X'', '2024-02-29 00:00:00', 'null'), (3, 'only source', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL);
    INSERT INTO app.dst SELECT * FROM app.src WHERE id = 1;
    INSERT INTO app.dst VALUES (2, 'old', 9, 9, 9, b'0', 9, X'09', '2000-01-01 00:00:00', '{}'), (4, 'only target', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL);
    INSERT INTO app.indexed SELECT * FROM app.dst;
    INSERT INTO app.stamped SELECT * FROM app.dst;
    INSERT INTO app.generated (id, price, f, d, b, u, bin, at, doc) SELECT id, price, f, d, b, u, bin, at, doc FROM app.dst;
    INSERT INTO app.parent SELECT * FROM app.dst; INSERT INTO app.child VALUES (1, 4);
    DELETE FROM app.usrc; DELETE FROM app.udst;
    INSERT INTO app.usrc VALUES (18446744073709551615, 1), (1, 2); INSERT INTO app.udst VALUES (18446744073709551615, 5)";

const TRANSFER_DUMP: &str = "
    SELECT 'dst', id, name, price, f, d, HEX(b), u, HEX(bin), at, doc FROM app.dst ORDER BY id;
    SELECT 'indexed', id, name, price, f, d, HEX(b), u, HEX(bin), at, doc FROM app.indexed ORDER BY id;
    SELECT 'stamped', id, name, at FROM app.stamped ORDER BY id;
    SELECT 'parent', id, name FROM app.parent ORDER BY id; SELECT 'udst', id, v FROM app.udst ORDER BY id";

fn data_digest(kind: &str, payload: &str) -> String {
    use sha2::Digest;
    let mut hash = sha2::Sha256::new();
    hash.update(format!("codeyard-data-v1\0{kind}\0{payload}").as_bytes());
    hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A row to transfer: its key in one of the request's forms.
#[derive(Clone, Copy)]
enum TransferKey {
    Digest(i64),
    Signed(i64),
    Unsigned(u64),
}

impl TransferKey {
    fn identity(self) -> String {
        match self {
            Self::Digest(id) | Self::Signed(id) => data_digest("integer", &id.to_string()),
            Self::Unsigned(id) => data_digest("integer", &id.to_string()),
        }
    }

    fn field(self) -> (&'static str, serde_json::Value) {
        match self {
            Self::Digest(id) => ("key", serde_json::json!([data_digest("integer", &id.to_string())])),
            Self::Signed(id) => ("signed_key", serde_json::json!([id])),
            Self::Unsigned(id) => ("typed_key", serde_json::json!([{"unsigned": id.to_string()}])),
        }
    }
}

/// The Rust driver's snapshot of a table: its layout and each row's revision by key digest.
fn transfer_snapshot(server: &Server, table: &str) -> (String, std::collections::HashMap<String, String>) {
    let request = serde_json::json!({
        "operation": "native-data-snapshot", "source": server.source(), "object": {"schema": "app", "name": table, "kind": "table"},
    });
    let outcome = common::run(&common::rust_driver(), &["--native-protocol=32", "native-data-snapshot"], request.to_string().as_bytes(), true);
    let snapshot = reply(&outcome.stdout)["native_data_snapshot"].clone();
    let layout = snapshot["layout_revision"].as_str().unwrap_or_default().to_owned();
    let rows = snapshot["rows"].as_array().cloned().unwrap_or_default();
    let revisions = rows
        .iter()
        .map(|row| (row["key"].as_array().unwrap().iter().map(|key| key.as_str().unwrap()).collect::<String>(), row["revision"].as_str().unwrap().to_owned()))
        .collect();
    (layout, revisions)
}

/// A transfer of `rows` from `from` to `to` in both drivers from the same starting rows: the same reply and end state.
fn compare_transfer(server: &Server, from: &str, to: &str, rows: &[TransferKey], review: bool, edit: &dyn Fn(&mut serde_json::Value)) -> serde_json::Value {
    server.sql(TRANSFER_RESET);
    let (source_layout, source_rows) = transfer_snapshot(server, from);
    let (target_layout, target_rows) = transfer_snapshot(server, to);
    let rows: Vec<serde_json::Value> = rows
        .iter()
        .map(|key| {
            let (name, value) = key.field();
            let mut row = serde_json::json!({name: value});
            if let Some(revision) = source_rows.get(&key.identity()) {
                row["source_revision"] = revision.clone().into();
            }
            if let Some(revision) = target_rows.get(&key.identity()) {
                row["target_revision"] = revision.clone().into();
            }
            row
        })
        .collect();
    let mut source = server.source();
    source["read_only"] = true.into();
    let mut request = serde_json::json!({
        "operation": "native-data-transfer", "source": server.source(), "object": {"schema": "app", "name": to, "kind": "table"},
        "native_data_transfer": {
            "source": source, "object": {"schema": "app", "name": from, "kind": "table"}, "environment": "development",
            "source_layout": source_layout, "target_layout": target_layout, "rows": rows, "review": review,
        },
    });
    request["source"]["read_only"] = review.into();
    edit(&mut request);
    let answer = compare_write(server, "native-data-transfer", &request, TRANSFER_RESET, TRANSFER_DUMP).unwrap();
    eprintln!("transfer {from}->{to} {review}: {answer}");
    answer
}

fn transfers_match(flavor: Flavor) {
    let Some(server) = Server::start(flavor) else { return };
    server.sql(&transfer_fixture());
    // Deletions read the InnoDB dictionary, which needs PROCESS.
    server.sql("GRANT PROCESS ON *.* TO 'app'@'%'");
    use TransferKey::{Digest, Signed, Unsigned};
    let none = |_: &mut serde_json::Value| {};
    let code = |answer: &serde_json::Value| answer["native_data_transfer_issue"]["code"].as_str().unwrap_or_default().to_owned();
    for review in [true, false] {
        let mixed = compare_transfer(&server, "src", "dst", &[Digest(2), Digest(3), Digest(4)], review, &none);
        // MariaDB cannot fence incoming foreign keys under the write lock, so it refuses deletions.
        let refused = !review && flavor.mariadb();
        assert_eq!(code(&mixed), if refused { "delete_verification" } else { "" }, "{mixed}");
        let written = compare_transfer(&server, "src", "dst", &[Signed(2), Signed(3)], review, &none);
        // Go's MariaDB apply finds a changed postimage here too; the drivers agree on that and on the rows left.
        assert_eq!(code(&written), if refused { "conflict" } else { "" }, "{written}");
        compare_transfer(&server, "usrc", "udst", &[Unsigned(18_446_744_073_709_551_615), Unsigned(1)], review, &none);
        for (to, rows, expected) in [
            ("dst", vec![Digest(1)], "conflict"),
            ("other", vec![Digest(3)], "incompatible"),
            ("generated", vec![Digest(3)], "unsupported_target"),
            ("indexed", vec![Digest(2)], "unsupported_target"),
            ("indexed", vec![Digest(3)], ""),
            ("stamped", vec![Digest(2)], "unsupported_target"),
            (
                "parent",
                vec![Digest(4)],
                if review {
                    ""
                } else if flavor.mariadb() {
                    "delete_verification"
                } else {
                    "delete_dependencies"
                },
            ),
        ] {
            let answer = compare_transfer(&server, "src", to, &rows, review, &none);
            assert_eq!(code(&answer), expected, "{to}: {answer}");
        }
        // Requests refused before or while reading.
        let edits: [&dyn Fn(&mut serde_json::Value); 6] = [
            &|request| request["native_data_transfer"]["environment"] = "production".into(),
            &|request| request["native_data_transfer"]["source_layout"] = "0".repeat(64).into(),
            &|request| request["native_data_transfer"]["target_layout"] = "0".repeat(64).into(),
            &|request| request["native_data_transfer"]["rows"][0]["source_revision"] = "0".repeat(64).into(),
            &|request| request["native_data_transfer"]["source"]["password"] = "wrong".into(),
            &|request| request["native_data_transfer"]["object"]["name"] = "dst".into(),
        ];
        for edit in edits {
            compare_transfer(&server, "src", "dst", &[Digest(2)], review, edit);
        }
    }
    // Without PROCESS the dictionary cannot prove a deletion safe.
    server.sql("REVOKE PROCESS ON *.* FROM 'app'@'%'");
    let answer = compare_transfer(&server, "src", "dst", &[Digest(4)], false, &none);
    assert_eq!(code(&answer), "delete_verification", "{answer}");
}

#[test]
fn mysql_transfers_match_the_go_driver() {
    let _replies = common::replies();
    transfers_match(Flavor::MySql);
}

#[test]
fn mariadb_transfers_match_the_go_driver() {
    let _replies = common::replies();
    transfers_match(Flavor::MariaDb);
}

/// `nativeMigrationWitness` of a snapshot table's append proof, or a well-formed stand-in when it has none.
fn migration_witness(table: &serde_json::Value) -> String {
    use sha2::Digest;
    let proof = &table["migration_append"];
    if !proof.is_object() {
        return "a".repeat(64);
    }
    let mut hash = sha2::Sha256::new();
    hash.update(b"codeyard-native-migration-append-v1");
    hash.update(proof["structure"].as_str().unwrap().as_bytes());
    for column in proof["columns"].as_array().unwrap() {
        hash.update(column["declaration"].as_str().unwrap().as_bytes());
    }
    hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The table `t` of `schema` in the Rust driver's schema snapshot, or null.
fn migration_table(server: &Server, schema: &str) -> serde_json::Value {
    let mut source = server.source();
    source["database"] = schema.into();
    let request = serde_json::json!({"operation": "native-schema-snapshot", "source": source, "schema_name": schema});
    let outcome = common::run(&common::rust_driver(), &["--native-protocol=32", "native-schema-snapshot"], request.to_string().as_bytes(), true);
    let tables = reply(&outcome.stdout)["snapshot"]["tables"].as_array().cloned().unwrap_or_default();
    tables.into_iter().find(|table| table["object"]["name"] == "t").unwrap_or_default()
}

/// A migration request adding to `mdst.t` the columns `msrc.t` has after it, as the snapshots show them.
fn migration_request(server: &Server, apply: bool, digest: &str) -> serde_json::Value {
    let (want, got) = (migration_table(server, "msrc"), migration_table(server, "mdst"));
    let (source_witness, target_witness) = (migration_witness(&want), migration_witness(&got));
    let names = |table: &serde_json::Value| -> Vec<String> {
        table["columns"].as_array().map(|columns| columns.iter().map(|column| column["name"].as_str().unwrap().to_owned()).collect()).unwrap_or_default()
    };
    let existing = names(&got).len();
    let mut added: Vec<String> = names(&want).into_iter().skip(existing).collect();
    if added.is_empty() {
        added.push("extra".into());
    }
    let steps: Vec<serde_json::Value> = added
        .iter()
        .map(|column| {
            serde_json::json!({"table": "t", "column": column, "add_type": "int", "data_type": "int",
                "source_witness": source_witness, "target_witness": target_witness})
        })
        .collect();
    let mut source = server.source();
    source["database"] = "msrc".into();
    let mut target = server.source();
    target["database"] = "mdst".into();
    target["read_only"] = (!apply).into();
    let mut migration = serde_json::json!({"source": source, "source_schema": "msrc", "target_schema": "mdst", "environment": "development", "steps": steps});
    if apply {
        migration["digest"] = digest.into();
    }
    let operation = if apply { "native-migration-apply" } else { "native-migration-review" };
    serde_json::json!({"operation": operation, "source": target, "native_migration": migration})
}

/// A review through each driver, then an apply of the reviewed digest through each from the same tables: the same
/// replies and the same table afterwards. The Go apply's reply.
fn compare_migration(server: &Server, source: &str, target: &str, edit: &dyn Fn(&mut serde_json::Value, bool)) -> serde_json::Value {
    let go = common::reference();
    let reset = format!("DROP DATABASE IF EXISTS msrc; DROP DATABASE IF EXISTS mdst; CREATE DATABASE msrc; CREATE DATABASE mdst; {source}; {target}");
    const DUMP: &str = "SELECT GROUP_CONCAT(CONCAT(COLUMN_NAME,' ',COLUMN_TYPE,' ',IS_NULLABLE) ORDER BY ORDINAL_POSITION) FROM INFORMATION_SCHEMA.COLUMNS WHERE TABLE_SCHEMA='mdst'";
    let run = |driver: &std::path::PathBuf, request: &serde_json::Value, rust: bool| {
        let operation = request["operation"].as_str().unwrap().to_owned();
        common::run(driver, &["--native-protocol=32", &operation], request.to_string().as_bytes(), rust)
    };
    // The digest binds the target table's dictionary id, which each reset renews.
    let apply = |driver: &std::path::PathBuf, rust: bool| {
        server.sql(&reset);
        let mut review = migration_request(server, false, "");
        edit(&mut review, false);
        let reviewed = run(&go, &review, false);
        assert_eq!(run(&common::rust_driver(), &review, true), reviewed, "{review}");
        let digest = reply(&reviewed.stdout)["native_migration"]["digest"].as_str().map_or_else(|| "b".repeat(64), str::to_owned);
        let mut request = migration_request(server, true, &digest);
        edit(&mut request, true);
        let applied = run(driver, &request, rust);
        let columns = server.sql(DUMP);
        common::observed(&columns);
        (reviewed, applied, columns)
    };
    let (go_review, want, want_columns) = apply(&go, false);
    let (_, have, have_columns) = apply(&common::rust_driver(), true);
    assert_eq!(have, want, "{source} / {target}");
    assert_eq!(have_columns, want_columns, "{source} / {target}");
    let answer = reply(&want.stdout);
    eprintln!("migration review {} apply {answer}", reply(&go_review.stdout));
    answer
}

/// A change to a migration request, told whether it is the apply.
type MigrationEdit<'a> = &'a dyn Fn(&mut serde_json::Value, bool);

fn migrations_match(flavor: Flavor) {
    let Some(server) = Server::start(flavor) else { return };
    // The InnoDB dictionary needs PROCESS.
    server.sql(
        "GRANT ALL ON msrc.* TO 'app'@'%'; GRANT ALL ON mdst.* TO 'app'@'%'; GRANT PROCESS ON *.* TO 'app'@'%';
         CREATE USER 'viewer'@'%' IDENTIFIED BY 'secret'; GRANT ALL ON msrc.* TO 'viewer'@'%';
         GRANT SELECT ON mdst.* TO 'viewer'@'%'; GRANT PROCESS ON *.* TO 'viewer'@'%'",
    );
    let none = |_: &mut serde_json::Value, _: bool| {};
    let code = |answer: &serde_json::Value| answer["native_migration_issue"]["code"].as_str().unwrap_or_default().to_owned();
    let (wide, narrow) = ("CREATE TABLE msrc.t (id int PRIMARY KEY, a int, b int, c int NULL DEFAULT NULL)", "CREATE TABLE mdst.t (id int PRIMARY KEY, a int)");
    let applied = compare_migration(&server, wide, narrow, &none);
    assert_eq!(applied["native_migration"]["applied"], 2, "{applied}");
    for (source, target, expected) in [
        ("CREATE TABLE msrc.t (id int PRIMARY KEY, a int, b varchar(10))", narrow, "unsupported_plan"),
        ("CREATE TABLE msrc.t (id int PRIMARY KEY, a int, b int DEFAULT 5)", narrow, "unsupported_plan"),
        ("CREATE TABLE msrc.t (id int PRIMARY KEY, a int, b int NOT NULL)", narrow, "unsupported_plan"),
        (wide, "CREATE TABLE mdst.other (id int)", "stale"),
        (wide, "CREATE TABLE mdst.t (id int PRIMARY KEY, a int) ENGINE=MyISAM", "unsupported_plan"),
        (wide, "CREATE TABLE mdst.t (id int PRIMARY KEY, a bigint)", "unsupported_plan"),
        (
            wide,
            "CREATE TABLE mdst.t (id int PRIMARY KEY, a int); CREATE TRIGGER mdst.tr BEFORE INSERT ON mdst.t FOR EACH ROW SET NEW.a = 1",
            "unsupported_plan",
        ),
        ("CREATE TABLE msrc.t (id int PRIMARY KEY)", narrow, "unsupported_plan"),
    ] {
        let answer = compare_migration(&server, source, target, &none);
        assert_eq!(code(&answer), expected, "{source} / {target}: {answer}");
    }
    let edits: [(MigrationEdit, &str); 7] = [
        (&|request, _| request["native_migration"]["environment"] = "production".into(), "invalid_request"),
        (
            &|request, apply| {
                if apply {
                    request["native_migration"]["digest"] = "c".repeat(64).into()
                }
            },
            "stale",
        ),
        (
            &|request, _| {
                for step in request["native_migration"]["steps"].as_array_mut().unwrap() {
                    step["source_witness"] = "d".repeat(64).into();
                }
            },
            "stale",
        ),
        (&|request, _| request["native_migration"]["source"]["password"] = "wrong".into(), "source_unavailable"),
        (&|request, _| request["source"]["password"] = "wrong".into(), "target_unavailable"),
        (&|request, _| request["source"]["user"] = "viewer".into(), "requires_review_privileges"),
        (
            &|request, _| {
                request["native_migration"]["target_schema"] = "msrc".into();
                request["source"]["database"] = "msrc".into();
            },
            "invalid_request",
        ),
    ];
    for (edit, expected) in edits {
        let answer = compare_migration(&server, wide, narrow, edit);
        assert_eq!(code(&answer), expected, "{answer}");
    }
}

#[test]
fn mysql_migrations_match_the_go_driver() {
    let _replies = common::replies();
    migrations_match(Flavor::MySql);
}

#[test]
fn mariadb_migrations_match_the_go_driver() {
    let _replies = common::replies();
    migrations_match(Flavor::MariaDb);
}

/// Run a recovery command in a private temporary directory, which must be left empty.
fn run_scratched(driver: &PathBuf, args: &[&str], input: &[u8], answer_here: bool) -> common::Outcome {
    let scratch = tempfile::tempdir().unwrap();
    let env = [("TMPDIR", scratch.path().to_str().unwrap())];
    let outcome = common::run_timed(driver, args, input, answer_here, None, &env).0;
    let left: Vec<_> = std::fs::read_dir(scratch.path()).unwrap().map(|entry| entry.unwrap().file_name()).collect();
    assert!(left.is_empty(), "{} left {left:?}", driver.display());
    outcome
}

/// The archive inside a backup's frames.
fn mysql_backup_archive(raw: &[u8]) -> Option<Vec<u8>> {
    let rest = raw.strip_prefix(b"dataflect-database-driver native-protocol=32\n".as_slice())?;
    let mut rest = rest.strip_prefix(b"CYDBBKP1".as_slice())?;
    let mut file = Vec::new();
    loop {
        let length = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        rest = &rest[4..];
        if length == 0 {
            let size = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?);
            return (rest.len() == 4 && size as usize == file.len()).then_some(file);
        }
        file.extend_from_slice(rest.get(..length)?);
        rest = &rest[length..];
    }
}

/// A backup request for the `recsrc` database.
fn mysql_backup_request(server: &Server, edit: Edit) -> String {
    let mut source = server.source();
    source["database"] = "recsrc".into();
    let mut request = serde_json::json!({"operation": "native-mysql-backup", "source": source});
    edit(&mut request);
    request.to_string()
}

/// A backup through both drivers: the same exit status and the same bytes. The archive, on success.
fn compare_mysql_backup(request: &str) -> Option<Vec<u8>> {
    let go = common::reference();
    let args = ["--native-protocol=32", "native-mysql-backup"];
    let want = run_scratched(&go, &args, request.as_bytes(), false);
    let have = run_scratched(&common::rust_driver(), &args, request.as_bytes(), true);
    assert_eq!((have.code, &have.raw), (want.code, &want.raw), "{request}");
    eprintln!("backup {:?}: {} bytes", want.code, want.raw.len());
    (want.code == Some(0)).then(|| mysql_backup_archive(&want.raw).expect("frames"))
}

/// A restore header: a review into `destination`, or an apply of `review`.
fn mysql_restore_input(server: &Server, destination: &str, review: Option<&serde_json::Value>, edit: Edit, archive: &[u8]) -> Vec<u8> {
    let mut source = server.source();
    (source["database"], source["user"], source["read_only"]) = ("restmaint".into(), "restorer".into(), review.is_none().into());
    let mut header = serde_json::json!({
        "operation": if review.is_some() { "native-mysql-restore-apply" } else { "native-mysql-restore-review" },
        "source": source, "destination": destination, "environment": "development",
    });
    if let Some(review) = review {
        header["review"] = review.clone();
    }
    edit(&mut header);
    let header = header.to_string();
    let mut input = (header.len() as u32).to_be_bytes().to_vec();
    input.extend_from_slice(header.as_bytes());
    input.extend_from_slice(archive);
    input
}

fn run_mysql_restore(driver: &PathBuf, input: &[u8], answer_here: bool) -> serde_json::Value {
    let outcome = run_scratched(driver, &["--native-protocol=32", "--native-mysql-restore"], input, answer_here);
    assert_eq!(outcome.code, Some(0), "{}", outcome.stdout);
    let line = outcome.stdout.strip_prefix("dataflect-database-driver native-protocol=32\n").expect("banner");
    serde_json::from_str(line).unwrap()
}

/// The same restore through both drivers, `reset` before each: the same reply and the same destination. Go's reply.
fn compare_mysql_restore(server: &Server, input: &[u8], reset: &str) -> serde_json::Value {
    let go = common::reference();
    const STATE: &str =
        "SELECT COALESCE(GROUP_CONCAT(CONCAT(TABLE_NAME,':',COLUMN_NAME,':',COLUMN_TYPE,':',IS_NULLABLE) ORDER BY TABLE_NAME,ORDINAL_POSITION),'')
        FROM INFORMATION_SCHEMA.COLUMNS WHERE TABLE_SCHEMA='restdest'";
    // The constraints and rows of a complete restore, else -1.
    let rows = |server: &Server| {
        let complete = "SELECT COUNT(*) FROM INFORMATION_SCHEMA.TABLES WHERE TABLE_SCHEMA='restdest' AND TABLE_NAME IN ('parent','child','big')";
        if server.sql(complete).trim() != "3" {
            return "-1".to_owned();
        }
        server.sql(&format!(
            "SELECT CONCAT((SELECT COUNT(*) FROM INFORMATION_SCHEMA.TABLE_CONSTRAINTS WHERE TABLE_SCHEMA='restdest'), ' ', {})",
            recovery_checksum("restdest")
        ))
    };
    server.sql(reset);
    let want = run_mysql_restore(&go, input, false);
    let want_state = (server.sql(STATE), rows(server));
    common::observed(&format!("{want_state:?}"));
    server.sql(reset);
    let have = run_mysql_restore(&common::rust_driver(), input, true);
    assert_eq!(have, want);
    assert_eq!((server.sql(STATE), rows(server)), want_state);
    eprintln!("restore: {want}");
    want
}

/// The rows of the recovery tables of `database`, as one value.
fn recovery_checksum(database: &str) -> String {
    format!(
        "(SELECT CONCAT_WS(' ',
          (SELECT CONCAT(COUNT(*), ':', COALESCE(SUM(CRC32(CONCAT_WS('|', id, HEX(name)))), 0)) FROM {database}.parent),
          (SELECT CONCAT(COUNT(*), ':', COALESCE(SUM(CRC32(CONCAT_WS('|', id, COALESCE(parent_id, 'N'), COALESCE(HEX(note), 'N'),
             COALESCE(HEX(data), 'N'), amount))), 0)) FROM {database}.child),
          (SELECT CONCAT(COUNT(*), ':', COALESCE(SUM(CRC32(CONCAT_WS('|', id, HEX(label), HEX(payload)))), 0)) FROM {database}.big)))"
    )
}

/// An archive with its manifest edited and the SQL replaced, with a consistent length, size and digest.
fn rewrite_mysql_archive(archive: &[u8], manifest: &dyn Fn(&mut serde_json::Value), sql: &dyn Fn(&mut Vec<u8>)) -> Vec<u8> {
    use sha2::Digest;
    let length = u32::from_be_bytes(archive[8..12].try_into().unwrap()) as usize;
    let mut fields: serde_json::Value = serde_json::from_slice(&archive[12..12 + length]).unwrap();
    let mut body = archive[12 + length..].to_vec();
    sql(&mut body);
    fields["sql_bytes"] = body.len().into();
    fields["sha256"] = sha2::Sha256::digest(&body).iter().map(|byte| format!("{byte:02x}")).collect::<String>().into();
    manifest(&mut fields);
    let fields = fields.to_string();
    let mut rewritten = b"CYMYSQL1".to_vec();
    rewritten.extend_from_slice(&(fields.len() as u32).to_be_bytes());
    rewritten.extend_from_slice(fields.as_bytes());
    rewritten.extend_from_slice(&body);
    rewritten
}

fn mysql_recovery_matches(flavor: Flavor) {
    let Some(server) = Server::start(flavor) else { return };
    let fence = if flavor == Flavor::MySql { "BACKUP_ADMIN" } else { "RELOAD" };
    // A bare `DEFAULT CHARSET=utf8mb4` takes utf8mb4_uca1400_ai_ci on 11.8 and utf8mb4_general_ci on 10.11 and 11.4;
    // naming 11.8's collation keeps the archive byte for byte the one the Go build made on 11.8.
    let big_collation = if matches!(flavor, Flavor::MariaDb114 | Flavor::MariaDb1011) { " COLLATE=utf8mb4_uca1400_ai_ci" } else { "" };
    server.sql(&format!(
        "CREATE DATABASE recsrc DEFAULT CHARACTER SET utf8mb4 COLLATE utf8mb4_bin;
         CREATE TABLE recsrc.parent (id int PRIMARY KEY, name varchar(20) NOT NULL, UNIQUE KEY name (name));
         CREATE TABLE recsrc.child (id int NOT NULL AUTO_INCREMENT, parent_id int DEFAULT NULL, note text, data blob,
           amount decimal(10,2) NOT NULL DEFAULT '0.00', PRIMARY KEY (id), KEY parent_id (parent_id),
           CONSTRAINT child_parent FOREIGN KEY (parent_id) REFERENCES parent (id) ON DELETE CASCADE,
           CONSTRAINT positive CHECK ((amount >= 0))) ENGINE=InnoDB;
         INSERT INTO recsrc.parent VALUES (1,'one'),(2,'two');
         INSERT INTO recsrc.child (parent_id,note,data,amount) VALUES (1,'it''s;fine',0x00FF10,1.50),(2,NULL,NULL,0),(NULL,'\\\\n','',3);
         CREATE TABLE recsrc.big (id int PRIMARY KEY, label varchar(200) NOT NULL, payload mediumblob) DEFAULT CHARSET=utf8mb4{big_collation};
         INSERT INTO recsrc.big SELECT n, CONCAT('şğü «', n, '» ', REPEAT('é', n % 50)), UNHEX(REPEAT(SHA2(n, 256), 1 + n % 4))
           FROM (SELECT a.d + 10*b.d + 100*c.d + 1000*e.d + 10000*f.d AS n FROM
             (SELECT 0 d UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9) a,
             (SELECT 0 d UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9) b,
             (SELECT 0 d UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9) c,
             (SELECT 0 d UNION ALL SELECT 1 UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4 UNION ALL SELECT 5 UNION ALL SELECT 6 UNION ALL SELECT 7 UNION ALL SELECT 8 UNION ALL SELECT 9) e,
             (SELECT 0 d UNION ALL SELECT 1 UNION ALL SELECT 2) f) digits WHERE n < 25000;
         GRANT ALL ON recsrc.* TO 'app'@'%'; GRANT {fence} ON *.* TO 'app'@'%';
         CREATE DATABASE restmaint;
         CREATE USER 'restorer'@'%' IDENTIFIED BY 'secret';
         GRANT SELECT ON restmaint.* TO 'restorer'@'%';
         GRANT CREATE, SELECT, INSERT, ALTER, REFERENCES ON restdest.* TO 'restorer'@'%';
         CREATE USER 'wider'@'%' IDENTIFIED BY 'secret';
         GRANT SELECT ON restmaint.* TO 'wider'@'%';
         GRANT CREATE, SELECT, INSERT, ALTER, REFERENCES, DROP ON restdest.* TO 'wider'@'%';
         CREATE USER 'elsewhere'@'%' IDENTIFIED BY 'secret';
         GRANT SELECT ON restmaint.* TO 'elsewhere'@'%';
         GRANT CREATE, SELECT, INSERT, ALTER, REFERENCES ON restdest.* TO 'elsewhere'@'%';
         GRANT SELECT ON recsrc.* TO 'elsewhere'@'%';
         CREATE USER 'many'@'%' IDENTIFIED BY 'secret';
         GRANT SELECT ON restmaint.* TO 'many'@'%';
         GRANT CREATE, SELECT, INSERT, ALTER, REFERENCES ON restdest.* TO 'many'@'%';
         GRANT SELECT ON recsrc.* TO 'many'@'%';
         GRANT SELECT ON mysql.* TO 'many'@'%';
         CREATE USER 'nomaint'@'%' IDENTIFIED BY 'secret';
         GRANT CREATE, SELECT, INSERT, ALTER, REFERENCES ON restdest.* TO 'nomaint'@'%';"
    ));
    let Some(archive) = compare_mysql_backup(&mysql_backup_request(&server, &|_| {})) else { panic!("the backup failed") };
    assert!(archive.starts_with(b"CYMYSQL1"));
    // Large enough for several INSERT statements, frames of 64 KiB and the reader's refills.
    assert!(archive.len() > 4 << 20, "{}", archive.len());
    // Backups the drivers refuse or cannot make.
    let refused: &[Edit] = &[
        &|request| request["source"]["read_only"] = false.into(),
        &|request| request["source"]["engine"] = "postgres".into(),
        &|request| request["operation"] = "native-postgres-backup".into(),
        &|request| request["source"]["local_plaintext"] = true.into(),
        &|request| request["source"]["ca_certificate_pem"] = "".into(),
        &|request| request["source"]["password"] = "wrong".into(),
        &|request| request["source"]["database"] = "app".into(),
        &|request| request["source"]["database"] = "missing".into(),
        &|request| request["source"]["mysql_session_time_zone"] = "+00:00".into(),
        &|request| request["extra"] = 1.into(),
        &|request| request["source"]["ssh_bastion"] = "jump".into(),
        &|request| request["source"]["path"] = "/tmp/x".into(),
        &|request| request["source"]["client_certificate_pem"] = "x".into(),
    ];
    for edit in refused {
        compare_mysql_backup(&mysql_backup_request(&server, edit));
    }
    server.sql("CREATE TRIGGER recsrc.audit BEFORE INSERT ON recsrc.parent FOR EACH ROW SET NEW.name = NEW.name");
    assert!(compare_mysql_backup(&mysql_backup_request(&server, &|_| {})).is_none());
    server.sql("DROP TRIGGER recsrc.audit");

    let drop = "DROP DATABASE IF EXISTS restdest";
    let none = |_: &mut serde_json::Value| {};
    let review = compare_mysql_restore(&server, &mysql_restore_input(&server, "restdest", None, &none, &archive), drop);
    let review = review["review"].clone();
    assert_eq!(review["objects"], 3, "{review}");
    let applied = compare_mysql_restore(&server, &mysql_restore_input(&server, "restdest", Some(&review), &none, &archive), drop);
    assert_eq!(applied["result"], serde_json::json!({"outcome": "restored", "objects": 3}), "{applied}");
    assert_eq!(server.sql("SELECT COUNT(*) FROM restdest.child").trim(), "3");
    // Every row arrived as it was, multibyte text and binary values included.
    let restored = server.sql(&format!("SELECT {}", recovery_checksum("restdest")));
    assert_eq!(restored, server.sql(&format!("SELECT {}", recovery_checksum("recsrc"))));
    assert!(restored.contains("25000:"), "{restored}");
    // The destination now exists.
    let occupied = compare_mysql_restore(&server, &mysql_restore_input(&server, "restdest", None, &none, &archive), "");
    assert_eq!(occupied["issue"]["code"], "occupied", "{occupied}");
    // Refused requests and changed inputs.
    let mut changed = archive.clone();
    let last = changed.len() - 2;
    changed[last] ^= 1;
    let other_flavor = if flavor == Flavor::MySql { "mariadb" } else { "mysql" };
    let flavored = rewrite_mysql_archive(&archive, &|manifest| manifest["flavor"] = other_flavor.into(), &|_| {});
    let dropping = rewrite_mysql_archive(&archive, &|_| {}, &|sql| sql.extend_from_slice(b"DROP TABLE `parent`;\n"));
    let commented = rewrite_mysql_archive(&archive, &|_| {}, &|sql| sql.extend_from_slice(b"/*!50000 DROP TABLE `parent` */;\n"));
    let trailing = rewrite_mysql_archive(&archive, &|_| {}, &|sql| sql.extend_from_slice(b"-- done\n# end"));
    let unterminated = rewrite_mysql_archive(&archive, &|_| {}, &|sql| sql.extend_from_slice(b"INSERT INTO `parent` VALUES (9,'x"));
    let collation = rewrite_mysql_archive(&archive, &|manifest| manifest["collation"] = "utf8mb4_nonexistent_ci".into(), &|_| {});
    let user = |name: &'static str| -> Box<dyn Fn(&mut serde_json::Value)> { Box::new(move |header| header["source"]["user"] = name.into()) };
    let (wider, elsewhere, many, nomaint) = (user("wider"), user("elsewhere"), user("many"), user("nomaint"));
    let cases: Vec<(Option<&serde_json::Value>, Edit, &[u8])> = vec![
        (None, &*wider, &archive),
        (None, &*elsewhere, &archive),
        (None, &*many, &archive),
        (None, &*nomaint, &archive),
        (None, &none, &flavored),
        (None, &none, &dropping),
        (None, &none, &commented),
        (None, &none, &trailing),
        (None, &none, &unterminated),
        (None, &none, &collation),
        (Some(&review), &|header| header["review"]["objects"] = 3.into(), &archive),
        (Some(&review), &|header| header["review"]["digest"] = "0".repeat(64).into(), &archive),
        (Some(&review), &|header| header["review"]["environment"] = "staging".into(), &archive),
        (None, &|header| header["source"]["read_only"] = false.into(), &archive),
        (None, &|header| header["destination"] = "restmaint".into(), &archive),
        (None, &|header| header["destination"] = "Upper".into(), &archive),
        (None, &|header| header["source"]["password"] = "wrong".into(), &archive),
        (None, &|header| header["source"]["user"] = "app".into(), &archive),
        (None, &|header| header["source"]["database"] = "app".into(), &archive),
        (None, &|header| header["source"]["mysql_session_time_zone"] = "+00:00".into(), &archive),
        (None, &none, &changed),
        (None, &none, &archive[..archive.len() - 1]),
        (None, &none, b"CYMYSQL1\0\0\0\0"),
    ];
    for (review, edit, archive) in cases {
        compare_mysql_restore(&server, &mysql_restore_input(&server, "restdest", review, edit, archive), drop);
    }
}

#[test]
fn mysql_recovery_matches_the_go_driver() {
    let _replies = common::replies();
    mysql_recovery_matches(Flavor::MySql);
}

#[test]
fn mariadb_recovery_matches_the_go_driver() {
    let _replies = common::replies();
    mysql_recovery_matches(Flavor::MariaDb);
}

#[test]
fn recovery_tool_reports_match_the_go_driver() {
    let _replies = common::replies();
    let go = common::reference();
    for args in [
        &["--check-database-recovery-tools"][..],
        &["--check-database-recovery-tools", "--identity=mysql"],
        &["--check-database-recovery-tools", "--identity=mariadb"],
        &["--check-database-recovery-tools", "--identity=postgres"],
        &["--check-database-recovery-tools", "--identity=sqlserver"],
        &["--check-database-recovery-tools", "--identity="],
        &["--check-database-recovery-tools", "x", "y"],
        &["--check-database-recovery-toolsx"],
    ] {
        let want = common::run_timed(&go, args, b"", false, None, &[]).0;
        let have = common::run_timed(&common::rust_driver(), args, b"", true, None, &[]).0;
        assert_eq!((have.code, &have.raw), (want.code, &want.raw), "{args:?}");
        eprintln!("{args:?}: {:?} {}", want.code, want.stdout);
    }
}

const CLASSIFIED_RESET: &str = "
    DELETE FROM app.kids; DELETE FROM app.parents;
    INSERT INTO app.parents VALUES (1, 10, 'a'), (2, 20, 'b'); INSERT INTO app.kids VALUES (1, 10), (2, NULL);
    DELETE FROM app.people; INSERT INTO app.people (id, name, note, score) VALUES (1, 'a', NULL, 1.50), (2, 'b', 'é<&>', -3.25)";

const CLASSIFIED_DUMP: &str = "SELECT * FROM app.parents ORDER BY id; SELECT * FROM app.kids ORDER BY id; SELECT * FROM app.people ORDER BY id";

/// Staged edits and SQL writes under a policy that classifies the endpoint: Oracle MySQL proves a delete has no
/// inbound foreign key, MariaDB cannot, and no update may set an indexed or generated column.
fn classified_writes_match(flavor: Flavor) {
    let Some(server) = Server::start(flavor) else { return };
    server.sql(EDIT_FIXTURE);
    server.sql(
        "CREATE TABLE app.parents (id int PRIMARY KEY, code int NOT NULL UNIQUE, label varchar(10));
         CREATE TABLE app.kids (id int PRIMARY KEY, parent_code int, FOREIGN KEY (parent_code) REFERENCES app.parents (code) ON UPDATE CASCADE ON DELETE CASCADE);
         GRANT PROCESS ON *.* TO 'app'@'%'",
    );
    server.sql(CLASSIFIED_RESET);
    let dir = tempfile::tempdir().unwrap();
    let policy = dir.path().join("classified.json");
    std::fs::write(
        &policy,
        format!(
            r#"{{"version":2,"allowed_write_environments":["development"],"endpoints":[{{"engine":"mysql","host":"127.0.0.1","port":{},"database":"app","environment":"development"}}]}}"#,
            server.port
        ),
    )
    .unwrap();
    let env = [("DATAFLECT_DATABASE_POLICY", policy.to_str().unwrap())];
    let table = |name: &str| serde_json::json!({"schema": "app", "name": name, "kind": "table"});
    let text = |value: &str| serde_json::json!({"kind": "text", "text": value});
    let update = |column: &str, original: serde_json::Value, replacement: &str| serde_json::json!({"kind": "update", "column": column, "original": original, "replacement": text(replacement)});
    let delete = |original: serde_json::Value| serde_json::json!({"kind": "delete", "column": "", "original": original});
    let mysql = flavor == Flavor::MySql;
    let edits = [
        ("parents", serde_json::json!([update("label", serde_json::json!({"id": text("1"), "label": text("a")}), "z")]), true),
        ("parents", serde_json::json!([update("code", serde_json::json!({"id": text("1"), "code": text("10")}), "11")]), false),
        ("parents", serde_json::json!([delete(serde_json::json!({"id": text("2"), "code": text("20"), "label": text("b")}))]), false),
        ("kids", serde_json::json!([delete(serde_json::json!({"id": text("2"), "parent_code": {"kind": "null", "text": ""}}))]), mysql),
        ("people", serde_json::json!([update("name", serde_json::json!({"id": text("1"), "name": text("a")}), "z")]), false),
    ];
    for (name, changes, applied) in &edits {
        server.sql(CLASSIFIED_RESET);
        let plan = edit_request(&server, "plan", serde_json::json!({"object": table(name), "changes": changes}));
        let digest = same_reply("plan", plan).unwrap()["change_digest"].clone();
        let request = edit_request(&server, "apply", serde_json::json!({"object": table(name), "changes": changes, "reviewed_change_digest": digest}));
        let answer = compare_write_in(&server, "apply", &request, CLASSIFIED_RESET, CLASSIFIED_DUMP, &env).unwrap();
        eprintln!("classified edit {changes}: {answer}");
        assert_eq!(answer == serde_json::json!({}), *applied, "{changes}: {answer}");
    }
    let writes = [
        ("UPDATE app.parents SET label = 'z' WHERE id = 1", true),
        ("DELETE FROM app.parents WHERE id = 2", false),
        ("DELETE FROM app.kids WHERE id = 2", mysql),
        ("INSERT INTO app.kids (id, parent_code) VALUES (3, 20)", true),
    ];
    for (sql, applied) in writes {
        server.sql(CLASSIFIED_RESET);
        let review = same_reply("native-sql-write-review", sql_write_request(&server, false, sql, serde_json::json!({}))).unwrap();
        let digest = review["native_sql_write"]["digest"].clone();
        let extra = serde_json::json!({"native_sql_write": {"environment": "development", "digest": digest}});
        let request = sql_write_request(&server, true, sql, extra);
        let answer = compare_write_in(&server, "native-sql-write-apply", &request, CLASSIFIED_RESET, CLASSIFIED_DUMP, &env).unwrap();
        eprintln!("classified write {sql}: {answer}");
        assert_eq!(answer["native_sql_write"]["rows"] == 1, applied, "{sql}: {answer}");
    }
}

#[test]
fn mysql_classified_writes_match_the_go_driver() {
    let _replies = common::replies();
    classified_writes_match(Flavor::MySql);
}

#[test]
fn mariadb_classified_writes_match_the_go_driver() {
    let _replies = common::replies();
    classified_writes_match(Flavor::MariaDb);
}

/// The MariaDB 10.11 and 11.4 runs of each MariaDB check. Each must give the replies the Go build gave on 11.8 (the
/// named recording), except where it has a recording of its own because that line answers otherwise.
macro_rules! older_mariadb_lines {
    ($($check:ident, $recorded:literal => $lts_10_11:ident, $lts_11_4:ident;)*) => {$(
        #[test]
        fn $lts_10_11() {
            let _replies = common::replies_like($recorded);
            $check(Flavor::MariaDb1011);
        }

        #[test]
        fn $lts_11_4() {
            let _replies = common::replies_like($recorded);
            $check(Flavor::MariaDb114);
        }
    )*};
}

older_mariadb_lines! {
    profile_verification_matches, "mariadb_profile_verification_matches_the_go_driver" => mariadb_10_11_profile_verification, mariadb_11_4_profile_verification;
    query_previews_match, "mariadb_query_previews_match_the_go_driver" => mariadb_10_11_query_previews, mariadb_11_4_query_previews;
    object_catalog_matches, "mariadb_object_catalog_matches_the_go_driver" => mariadb_10_11_object_catalog, mariadb_11_4_object_catalog;
    open_object_matches, "mariadb_open_object_matches_the_go_driver" => mariadb_10_11_open_object, mariadb_11_4_open_object;
    session_activity_matches, "mariadb_session_activity_matches_the_go_driver" => mariadb_10_11_session_activity, mariadb_11_4_session_activity;
    query_scripts_match, "mariadb_query_scripts_match_the_go_driver" => mariadb_10_11_query_scripts, mariadb_11_4_query_scripts;
    relation_structures_match, "mariadb_relation_structures_match_the_go_driver" => mariadb_10_11_relation_structures, mariadb_11_4_relation_structures;
    schema_names_match, "mariadb_schema_names_match_the_go_driver" => mariadb_10_11_schema_names, mariadb_11_4_schema_names;
    relationships_match, "mariadb_relationships_match_the_go_driver" => mariadb_10_11_relationships, mariadb_11_4_relationships;
    schema_snapshots_match, "mariadb_schema_snapshots_match_the_go_driver" => mariadb_10_11_schema_snapshots, mariadb_11_4_schema_snapshots;
    data_snapshots_match, "mariadb_data_snapshots_match_the_go_driver" => mariadb_10_11_data_snapshots, mariadb_11_4_data_snapshots;
    data_scans_match, "mariadb_data_scans_match_the_go_driver" => mariadb_10_11_data_scans, mariadb_11_4_data_scans;
    exports_match, "mariadb_exports_match_the_go_driver" => mariadb_10_11_exports, mariadb_11_4_exports;
    session_time_zones_match, "mariadb_session_time_zones_match_the_go_driver" => mariadb_10_11_session_time_zones, mariadb_11_4_session_time_zones;
    ssh_bastions_match, "mariadb_ssh_bastions_match_the_go_driver" => mariadb_10_11_ssh_bastions, mariadb_11_4_ssh_bastions;
    native_edits_match, "mariadb_native_edits_match_the_go_driver" => mariadb_10_11_native_edits, mariadb_11_4_native_edits;
    sql_writes_match, "mariadb_sql_writes_match_the_go_driver" => mariadb_10_11_sql_writes, mariadb_11_4_sql_writes;
    imports_match, "mariadb_imports_match_the_go_driver" => mariadb_10_11_imports, mariadb_11_4_imports;
    transfers_match, "mariadb_transfers_match_the_go_driver" => mariadb_10_11_transfers, mariadb_11_4_transfers;
    migrations_match, "mariadb_migrations_match_the_go_driver" => mariadb_10_11_migrations, mariadb_11_4_migrations;
    mysql_recovery_matches, "mariadb_recovery_matches_the_go_driver" => mariadb_10_11_recovery, mariadb_11_4_recovery;
    classified_writes_match, "mariadb_classified_writes_match_the_go_driver" => mariadb_10_11_classified_writes, mariadb_11_4_classified_writes;
}

/// `verify-profile` through the Rust driver alone, for the checks no recording covers.
fn rust_verify(source: &serde_json::Value) -> serde_json::Value {
    let request = serde_json::json!({"operation": "verify-profile", "source": source}).to_string();
    let outcome = common::run(&common::rust_driver(), &["--native-protocol=32", "verify-profile"], request.as_bytes(), true);
    reply(&outcome.stdout)
}

/// On the older long-term lines, the cases the shared recordings do not cover: the server reports its own version (no
/// `5.5.5-` replication prefix reaches `VERSION()`), the logins MariaDB offers work over verified TLS (ed25519 and
/// mysql_native_password; MariaDB has no caching_sha2_password), the server-side preview limit applies, and a server
/// without TLS, which is 10.11's default, is refused before the login.
#[test]
fn older_mariadb_lines_log_in_only_over_verified_tls() {
    for (flavor, line) in [(Flavor::MariaDb1011, "10.11."), (Flavor::MariaDb114, "11.4.")] {
        let Some(server) = Server::start(flavor) else { continue };
        let version = server.sql("SELECT VERSION()");
        assert!(version.starts_with(line) && version.contains("MariaDB"), "{flavor:?}: {version}");
        server.sql("INSTALL SONAME 'auth_ed25519'");
        server.sql("CREATE USER 'ed'@'%' IDENTIFIED VIA ed25519 USING PASSWORD('secret')");
        server.sql("CREATE USER 'native'@'%' IDENTIFIED VIA mysql_native_password USING PASSWORD('secret')");
        server.sql("GRANT ALL ON app.* TO 'ed'@'%'; GRANT ALL ON app.* TO 'native'@'%'");
        for (user, password, verified) in
            [("ed", "secret", true), ("ed", "wrong", false), ("native", "secret", true), ("native", "wrong", false), ("app", "secret", true)]
        {
            let mut source = server.source();
            source["user"] = user.into();
            source["password"] = password.into();
            let answer = rust_verify(&source);
            let expected = if verified {
                serde_json::json!({"profile_verified": true})
            } else {
                serde_json::json!({"native_read_issue": {"code": "authentication_failed"}})
            };
            assert_eq!(answer, expected, "{flavor:?} {user} {password}");
        }
        // A preview past its budget is stopped by the server's own limit (`max_statement_time`).
        let mut request = serde_json::json!({"operation": "query", "source": server.source()});
        request["sql"] =
            "SELECT COUNT(*) FROM information_schema.columns a, information_schema.columns b, information_schema.columns c, information_schema.columns d"
                .into();
        let outcome = common::run(&common::rust_driver(), &["--native-protocol=32", "query"], request.to_string().as_bytes(), true);
        assert_eq!(reply(&outcome.stdout), serde_json::json!({"native_read_issue": {"code": "timeout"}}), "{flavor:?}");
        // The same line started without TLS: refused before the password is sent.
        drop(server);
        let Some(plain) = Server::start_with(flavor, false) else { continue };
        assert_eq!(rust_verify(&plain.source()), serde_json::json!({"native_read_issue": {"code": "tls_failed"}}), "{flavor:?}");
    }
}
