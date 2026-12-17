//! Differential tests against real MySQL and MariaDB servers: disposable instances with TLS from a test CA, started
//! from the local Homebrew builds (`DATAFLECT_TEST_MYSQL_BIN`, else `mysql@8.4`; `DATAFLECT_TEST_MARIADB_BIN`, else
//! `mariadb@11.8`). Without them the tests skip with a visible line, unless `DATAFLECT_REQUIRE_TOOLS=1`.

mod common;

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::{certificates, checked, client_certificates};

/// Which server a test runs against.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Flavor {
    MySql,
    MariaDb,
}

impl Flavor {
    fn bin(self) -> Option<PathBuf> {
        let (variable, default, server) = match self {
            Self::MySql => ("DATAFLECT_TEST_MYSQL_BIN", "/opt/homebrew/opt/mysql@8.4/bin", "mysqld"),
            Self::MariaDb => ("DATAFLECT_TEST_MARIADB_BIN", "/opt/homebrew/opt/mariadb@11.8/bin", "mariadbd"),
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
                    .arg("--no-defaults")
                    .arg("--initialize-insecure")
                    .arg(format!("--datadir={}", data.display()))
                    .arg(format!("--basedir={}", base.display())),
            ),
            Flavor::MariaDb => checked(
                Command::new(bin.join("mariadb-install-db"))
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
            .args(if self.flavor == Flavor::MariaDb { &["--skip-ssl"][..] } else { &[] })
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
    let request = request.to_string();
    let outcome = common::same(&["--native-protocol=32", operation], request.as_bytes(), true)?;
    Some(outcome.stdout)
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
    profile_verification_matches(Flavor::MySql);
}

#[test]
fn mariadb_profile_verification_matches_the_go_driver() {
    profile_verification_matches(Flavor::MariaDb);
}

/// Every authentication plugin go-sql-driver speaks over TLS, on the server that offers it.
#[test]
fn authentication_plugins_match_the_go_driver() {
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
    for flavor in [Flavor::MySql, Flavor::MariaDb] {
        let Some(server) = Server::start_with(flavor, false) else { continue };
        let Some(answer) = verify(server.source()) else { return };
        assert_eq!(reply(&answer), serde_json::json!({"native_read_issue": {"code": "tls_failed"}}), "{flavor:?}");
    }
}

/// Run a `query` or `explain` through both drivers as `app`: the same reply up to the elapsed time, which the Rust
/// code answered. The Go reply.
fn sql_operation(server: &Server, operation: &str, sql: &str) -> Option<String> {
    let go = common::go_driver()?;
    let request = serde_json::json!({"operation": operation, "source": server.source(), "sql": sql}).to_string();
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
    // The session's sql_mode decides how quoted text lexes.
    server.sql("SET GLOBAL sql_mode = 'NO_BACKSLASH_ESCAPES,ANSI_QUOTES'");
    for sql in ["SELECT 'a\\', 'INTO'", "SELECT \"a\\\" INTO\"", "SELECT \"id\" FROM types ORDER BY 1"] {
        sql_operation(&server, "query", sql).unwrap();
    }
    let codes: Vec<&str> = codes.iter().map(String::as_str).collect();
    assert!(codes.contains(&"grid") && codes.contains(&"failed") && codes.contains(&"syntax_error") && codes.contains(&"permission_denied"), "{codes:?}");
}

#[test]
fn mysql_query_previews_match_the_go_driver() {
    query_previews_match(Flavor::MySql);
}

#[test]
fn mariadb_query_previews_match_the_go_driver() {
    query_previews_match(Flavor::MariaDb);
}

/// A statement that outlasts the budget: the server's own limit (MySQL `max_execution_time`, MariaDB
/// `max_statement_time`) or the client's deadline ends it, and both drivers report a timeout.
#[test]
fn query_time_limits_match_the_go_driver() {
    for flavor in [Flavor::MySql, Flavor::MariaDb] {
        let Some(server) = Server::start(flavor) else { continue };
        let sql = "SELECT COUNT(*) FROM information_schema.columns a, information_schema.columns b, information_schema.columns c, information_schema.columns d";
        let Some(answer) = sql_operation(&server, "query", sql) else { return };
        assert_eq!(reply(&answer), serde_json::json!({"native_read_issue": {"code": "timeout"}}), "{flavor:?}");
    }
}
