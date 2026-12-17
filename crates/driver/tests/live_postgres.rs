//! Differential tests against a real PostgreSQL server: a disposable cluster with TLS from a test CA, started from
//! the local PostgreSQL binaries (`DATAFLECT_TEST_POSTGRES_BIN`, else Homebrew's `postgresql@18` or `@17`). Without
//! them the tests skip with a visible line, unless `DATAFLECT_REQUIRE_TOOLS=1`.

mod common;

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::same;

fn postgres_bin() -> Option<PathBuf> {
    let candidates = std::env::var_os("DATAFLECT_TEST_POSTGRES_BIN")
        .map(PathBuf::from)
        .into_iter()
        .chain(["/opt/homebrew/opt/postgresql@18/bin", "/opt/homebrew/opt/postgresql@17/bin"].map(PathBuf::from));
    for bin in candidates {
        if bin.join("initdb").is_file() && bin.join("pg_ctl").is_file() {
            return Some(bin);
        }
    }
    assert!(std::env::var_os("DATAFLECT_REQUIRE_TOOLS").is_none(), "PostgreSQL binaries are missing");
    eprintln!("SKIPPED: PostgreSQL binaries are missing (set DATAFLECT_TEST_POSTGRES_BIN)");
    None
}

fn checked(command: &mut Command) {
    let output = command.output().unwrap();
    assert!(output.status.success(), "{command:?}: {}", String::from_utf8_lossy(&output.stderr));
}

fn openssl(dir: &Path, args: &[&str]) {
    checked(Command::new("openssl").current_dir(dir).args(args));
}

/// A test CA and a server certificate it signed for `127.0.0.1` only, plus an unrelated CA.
fn certificates(dir: &Path) {
    std::fs::write(dir.join("ca.ext"), "basicConstraints=critical,CA:TRUE\nkeyUsage=critical,keyCertSign,cRLSign\n").unwrap();
    std::fs::write(dir.join("server.ext"), "basicConstraints=CA:FALSE\nsubjectAltName=IP:127.0.0.1\nextendedKeyUsage=serverAuth\n").unwrap();
    for ca in ["ca", "other-ca"] {
        openssl(
            dir,
            &[
                "req",
                "-new",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                &format!("{ca}.key"),
                "-out",
                &format!("{ca}.csr"),
                "-subj",
                &format!("/CN=Dataflect test {ca}"),
            ],
        );
        openssl(
            dir,
            &["x509", "-req", "-in", &format!("{ca}.csr"), "-signkey", &format!("{ca}.key"), "-out", &format!("{ca}.pem"), "-days", "2", "-extfile", "ca.ext"],
        );
    }
    openssl(dir, &["req", "-new", "-newkey", "rsa:2048", "-nodes", "-keyout", "server.key", "-out", "server.csr", "-subj", "/CN=127.0.0.1"]);
    openssl(
        dir,
        &[
            "x509",
            "-req",
            "-in",
            "server.csr",
            "-CA",
            "ca.pem",
            "-CAkey",
            "ca.key",
            "-CAcreateserial",
            "-out",
            "server.pem",
            "-days",
            "2",
            "-extfile",
            "server.ext",
        ],
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.join("server.key"), std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

/// A running cluster, stopped on drop.
struct Cluster {
    bin: PathBuf,
    dir: tempfile::TempDir,
    port: u16,
}

impl Cluster {
    fn start() -> Option<Self> {
        Self::start_with_ssl(true)
    }

    /// A cluster with TLS on, or one that refuses TLS (`ssl = off`, plain `host` rules).
    fn start_with_ssl(ssl: bool) -> Option<Self> {
        let bin = postgres_bin()?;
        let dir = tempfile::tempdir().unwrap();
        certificates(dir.path());
        std::fs::write(dir.path().join("password"), "secret\n").unwrap();
        let data = dir.path().join("data");
        checked(
            Command::new(bin.join("initdb"))
                .arg("-D")
                .arg(&data)
                .args(["-U", "postgres", "--auth=scram-sha-256", "--no-sync"])
                .arg(format!("--pwfile={}", dir.path().join("password").display())),
        );
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let conf = format!(
            "port = {port}\nlisten_addresses = '127.0.0.1'\nunix_socket_directories = '{dir}'\nssl = {ssl}\nlog_disconnections = on\nlc_messages = 'C'\nssl_cert_file = '{dir}/server.pem'\nssl_key_file = '{dir}/server.key'\nfsync = off\n",
            dir = dir.path().display(),
            ssl = if ssl { "on" } else { "off" },
        );
        let mut postgresql_conf = std::fs::read_to_string(data.join("postgresql.conf")).unwrap();
        postgresql_conf.push_str(&conf);
        std::fs::write(data.join("postgresql.conf"), postgresql_conf).unwrap();
        let host_rule = if ssl { "hostssl" } else { "host" };
        std::fs::write(data.join("pg_hba.conf"), format!("local all all scram-sha-256\n{host_rule} all all 127.0.0.1/32 scram-sha-256\n")).unwrap();
        checked(Command::new(bin.join("pg_ctl")).arg("-D").arg(&data).arg("-l").arg(dir.path().join("log")).args(["-w", "start"]));
        let cluster = Self { bin, dir, port };
        cluster.psql("CREATE DATABASE app");
        Some(cluster)
    }

    fn psql(&self, sql: &str) {
        self.psql_in("postgres", sql);
    }

    fn psql_in(&self, database: &str, sql: &str) {
        checked(Command::new(self.bin.join("psql")).env("PGPASSWORD", "secret").args(["-X", "-v", "ON_ERROR_STOP=1", "-h"]).arg(self.dir.path()).args([
            "-p",
            &self.port.to_string(),
            "-U",
            "postgres",
            "-d",
            database,
            "-c",
            sql,
        ]));
    }

    fn ca(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(format!("{name}.pem"))).unwrap()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("log")).unwrap()
    }
}

impl Drop for Cluster {
    fn drop(&mut self) {
        let _ = Command::new(self.bin.join("pg_ctl")).arg("-D").arg(self.dir.path().join("data")).args(["-m", "immediate", "-w", "stop"]).output();
    }
}

/// A change to the base connection of a case.
type Edit<'a> = &'a dyn Fn(&mut serde_json::Value);

fn verify(source: serde_json::Value) -> Option<String> {
    let request = serde_json::json!({"operation": "verify-profile", "source": source}).to_string();
    same(&["--native-protocol=32", "verify-profile"], request.as_bytes(), true).map(|outcome| {
        assert_eq!(outcome.code, Some(0));
        outcome.stdout
    })
}

#[test]
fn profile_verification_matches_the_go_driver() {
    let Some(cluster) = Cluster::start() else { return };
    let source = |edit: Edit| {
        let mut source = serde_json::json!({
            "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": "app",
            "user": "postgres", "password": "secret", "read_only": true, "ca_certificate_pem": cluster.ca("ca"),
        });
        edit(&mut source);
        source
    };
    let banner = "dataflect-database-driver native-protocol=32\n";
    let cases: [(&str, Edit); 11] = [
        ("{\"profile_verified\":true}", &|_| {}),
        ("{\"native_read_issue\":{\"code\":\"authentication_failed\"}}", &|source| source["password"] = "wrong".into()),
        ("{\"native_read_issue\":{\"code\":\"authentication_failed\"}}", &|source| source["password"] = "".into()),
        ("{\"native_read_issue\":{\"code\":\"connection_failed\"}}", &|source| source["database"] = "missing".into()),
        // The certificate names 127.0.0.1 only, and must chain to the connection's CA, or the system's without one.
        ("{\"native_read_issue\":{\"code\":\"tls_failed\"}}", &|source| source["host"] = "localhost".into()),
        ("{\"native_read_issue\":{\"code\":\"tls_failed\"}}", &|source| source["ca_certificate_pem"] = cluster.ca("other-ca").into()),
        ("{\"native_read_issue\":{\"code\":\"tls_failed\"}}", &|source| {
            source.as_object_mut().unwrap().remove("ca_certificate_pem");
        }),
        // Bundles: Windows line ends, a second CA, and a server certificate, which is not a CA.
        ("{\"profile_verified\":true}", &|source| source["ca_certificate_pem"] = cluster.ca("ca").replace('\n', "\r\n").into()),
        ("{\"profile_verified\":true}", &|source| source["ca_certificate_pem"] = format!("{}\n{}", cluster.ca("other-ca"), cluster.ca("ca")).into()),
        ("{\"native_read_issue\":{\"code\":\"tls_failed\"}}", &|source| source["ca_certificate_pem"] = cluster.ca("server").into()),
        ("{\"native_read_issue\":{\"code\":\"tls_failed\"}}", &|source| {
            source["ca_certificate_pem"] = format!("{}\n{}", cluster.ca("ca"), cluster.ca("server")).into();
        }),
    ];
    for (want, edit) in cases {
        let Some(stdout) = verify(source(edit)) else { return };
        assert_eq!(stdout, format!("{banner}{want}\n"), "{}", source(edit));
    }
    // Nothing listens on a port just released.
    let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let stdout = verify(source(&|source| source["port"] = closed.into())).unwrap();
    assert_eq!(stdout, format!("{banner}{{\"native_read_issue\":{{\"code\":\"connection_failed\"}}}}\n"));
    // Both drivers end their sessions with Terminate: the server saw no dropped connection.
    let log = cluster.log();
    for dropped in ["unexpected EOF", "could not receive data", "connection reset"] {
        assert!(!log.contains(dropped), "{dropped}: {log}");
    }
    assert!(log.contains("disconnection: session time"), "{log}");
}

#[test]
fn a_server_without_tls_matches_the_go_driver() {
    let Some(cluster) = Cluster::start_with_ssl(false) else { return };
    let source = serde_json::json!({
        "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": "app",
        "user": "postgres", "password": "secret", "read_only": true, "ca_certificate_pem": cluster.ca("ca"),
    });
    let Some(stdout) = verify(source) else { return };
    assert_eq!(stdout, "dataflect-database-driver native-protocol=32\n{\"native_read_issue\":{\"code\":\"connection_failed\"}}\n");
}

/// Expressions whose values the Go driver prints in every way it has: each type pgx hands over as a Go value, and a
/// sample of those it hands over as PostgreSQL text.
const VALUES: &[&str] = &[
    "true",
    "false",
    r"'\xdeadbeef'::bytea",
    "''::bytea",
    "decode(repeat('ab', 70), 'hex')",
    "42::int2",
    "-42::int4",
    "9223372036854775807::int8",
    "1.5::float4",
    "0.1::float4",
    "'NaN'::float4",
    "'-Infinity'::float4",
    "0.1::float8",
    "1e20::float8",
    "1e-5::float8",
    "123456789.125::float8",
    "1e15::float8",
    "999999999999999::float8",
    "-0.0::float8",
    "'Infinity'::float8",
    "12.50::numeric",
    "'NaN'::numeric",
    "123::numeric(10,3)",
    "'2024-01-02'::date",
    "'infinity'::date",
    "'-infinity'::date",
    "'0044-03-15 BC'::date",
    "'4713-01-01 BC'::date",
    "'12345-01-01'::date",
    "'2024-01-02 03:04:05.123456'::timestamp",
    "'2024-01-02 03:04:05'::timestamp",
    "'1999-12-31 23:59:59.999999'::timestamp",
    "'-infinity'::timestamp",
    "'0001-01-01 00:00:00 BC'::timestamp",
    "'2024-07-02 03:04:05.5+00'::timestamptz",
    "'2024-01-02 03:04:05+00'::timestamptz",
    "'1900-01-01 00:00:00+00'::timestamptz",
    "'1850-06-01 12:00:00+00'::timestamptz",
    "'2100-06-01 12:00:00+00'::timestamptz",
    "'infinity'::timestamptz",
    "'03:04:05.5'::time",
    "'03:04:05+05:30'::timetz",
    "'1 year 2 mons 3 days 04:05:06.5'::interval",
    "'-1 day'::interval",
    "'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid",
    r#"'{"b": 1, "a": [1, 2], "c": "<&>"}'::jsonb"#,
    r#"'{"b": 1,  "a": [1,2]}'::json"#,
    "'<a>x</a>'::xml",
    "'192.168.1.1/24'::inet",
    "'08:00:2b:01:02:03'::macaddr",
    "B'1010'::bit(4)",
    "'((0,0),(1,1))'::box",
    "'[2024-01-01,2024-02-01)'::daterange",
    "'[2024-01-01 10:00+00,2024-02-01 00:00+00)'::tstzrange",
    "ARRAY['a','b c',NULL]",
    "ARRAY['2024-01-02 03:04:05+00'::timestamptz]",
    "ARRAY[true,false]",
    "'ab'::char(4)",
    "'x'::\"char\"",
    "12.34::money",
    "'a b'::tsvector",
    "'pg_class'::regclass",
    "(1,'a')",
    "NULL",
    "NULL::timestamptz",
    "repeat('x', 200)",
    "repeat('é', 100)",
    "repeat('<', 300)",
    "'line' || chr(8232) || 'break'",
    "'tab\tquote\"back\\slash'",
    "E'ctrl\\x01\\x1f'",
    "'日本語'",
];

/// The reply with the elapsed time, which differs between any two runs, set to 0.
fn without_elapsed(stdout: &str) -> String {
    let Some(start) = stdout.find("\"query_elapsed_ms\":") else { return stdout.to_owned() };
    let digits = start + "\"query_elapsed_ms\":".len();
    let end = stdout[digits..].find(|char: char| !char.is_ascii_digit()).map_or(stdout.len(), |end| digits + end);
    format!("{}0{}", &stdout[..digits], &stdout[end..])
}

/// The Go reply to a query, after checking the Rust driver answers it the same without the Go build.
fn query(cluster: &Cluster, database: &str, sql: &str) -> Option<String> {
    query_in(cluster, database, sql, &[])
}

/// [`query`] with variables added to both drivers' environment.
fn query_in(cluster: &Cluster, database: &str, sql: &str, env: &[(&str, &str)]) -> Option<String> {
    let go = common::go_driver()?;
    let request = serde_json::json!({
        "operation": "query",
        "source": {
            "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": database,
            "user": "postgres", "password": "secret", "read_only": true, "ca_certificate_pem": cluster.ca("ca"),
        },
        "sql": sql,
    })
    .to_string();
    let args = ["--native-protocol=32", "query"];
    let want = common::run_timed(&go, &args, request.as_bytes(), false, None, env).0;
    let have = common::run_timed(&common::rust_driver(), &args, request.as_bytes(), true, None, env).0;
    assert_eq!(have.code, want.code, "{sql}");
    let (have, want) = (without_elapsed(&have.stdout), without_elapsed(&want.stdout));
    assert_eq!(have, want, "{sql}");
    Some(want)
}

fn issue(code: &str) -> String {
    format!("dataflect-database-driver native-protocol=32\n{{\"native_read_issue\":{{\"code\":\"{code}\"}}}}\n")
}

#[test]
fn query_previews_match_the_go_driver() {
    let Some(cluster) = Cluster::start() else { return };
    cluster.psql("CREATE ROLE reader LOGIN PASSWORD 'secret'");
    cluster.psql("CREATE TABLE public.secret (a int)");
    for chunk in VALUES.chunks(30) {
        let Some(stdout) = query(&cluster, "app", &format!("SELECT {}", chunk.join(", "))) else { return };
        assert!(stdout.contains("\"grid\""), "{stdout}");
    }
    let wide: Vec<String> = (0..40).map(|index| format!("{index} AS c{index}")).collect();
    for sql in [
        // Shapes: more columns than shown, more rows than shown, no rows, duplicate names, the byte budget.
        format!("SELECT {}", wide.join(", ")),
        "SELECT x FROM generate_series(1, 250) x".into(),
        "SELECT 1 WHERE false".into(),
        "SELECT 1 AS a, 2 AS a".into(),
        format!("SELECT {} FROM generate_series(1, 200)", vec!["repeat('<', 190)"; 32].join(", ")),
        // Statement kinds the workspace accepts.
        "  -- note\n  TABLE pg_namespace".into(),
        "VALUES (1, 'a'), (2, 'b')".into(),
        "SHOW standard_conforming_strings".into(),
        "EXPLAIN (COSTS OFF) SELECT 1".into(),
        "WITH a AS (SELECT 1 AS x) SELECT * FROM a".into(),
        "SELECT E'it\\'s', $$dollar$$, 1 AS \"Quoted\"".into(),
    ] {
        let Some(stdout) = query(&cluster, "app", &sql) else { return };
        assert!(stdout.contains("\"grid\""), "{sql}: {stdout}");
    }
    for (sql, code) in [
        ("SELEC 1", "failed"),
        ("SELECT 1 FROM", "syntax_error"),
        ("SELECT 1; SELECT 2", "syntax_error"),
        ("SELECT * FROM missing", "failed"),
        ("SELECT 1/0", "failed"),
        // The error comes after the preview is full; the Go driver still reads to it.
        ("SELECT CASE WHEN x = 300 THEN 1/0 END FROM generate_series(1, 400) x", "failed"),
        ("INSERT INTO secret VALUES (1)", "failed"),
        ("SELECT 1 INTO other", "failed"),
        ("SELECT nextval('s')", "failed"),
        ("SELECT $1", "failed"),
        ("SELECT", "failed"),
        ("   ", "failed"),
        ("SELECT 'open", "failed"),
    ] {
        assert_eq!(query(&cluster, "app", sql).unwrap(), issue(code), "{sql}");
    }
    cluster.psql("REVOKE ALL ON public.secret FROM PUBLIC");
    let request = |sql: &str| {
        serde_json::json!({"operation": "query", "source": {
            // The table was created in the cluster's maintenance database.
            "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": "postgres",
            "user": "reader", "password": "secret", "read_only": true, "ca_certificate_pem": cluster.ca("ca"),
        }, "sql": sql})
        .to_string()
    };
    let outcome = same(&["--native-protocol=32", "query"], request("SELECT * FROM public.secret").as_bytes(), true).unwrap();
    assert_eq!(outcome.stdout, issue("permission_denied"));
}

#[test]
fn query_values_follow_the_go_driver_under_other_session_styles() {
    let Some(cluster) = Cluster::start() else { return };
    cluster.psql("ALTER DATABASE app SET datestyle = 'SQL, DMY'");
    cluster.psql("ALTER DATABASE app SET intervalstyle = 'iso_8601'");
    cluster.psql("ALTER DATABASE app SET timezone = 'America/New_York'");
    cluster.psql("ALTER DATABASE app SET extra_float_digits = 0");
    for chunk in VALUES.chunks(30) {
        if query(&cluster, "app", &format!("SELECT {}", chunk.join(", "))).is_none() {
            return;
        }
    }
}

#[test]
fn sigterm_cancels_a_query_on_the_server_as_in_go() {
    let Some(cluster) = Cluster::start() else { return };
    let Some(go) = common::go_driver() else { return };
    let request = serde_json::json!({"operation": "query", "source": {
        "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": "app",
        "user": "postgres", "password": "secret", "read_only": true, "ca_certificate_pem": cluster.ca("ca"),
    }, "sql": "SELECT pg_sleep(8)"})
    .to_string();
    let args = ["--native-protocol=32", "query"];
    let delay = Some(std::time::Duration::from_millis(1500));
    let (want, go_time) = common::run_timed(&go, &args, request.as_bytes(), false, delay, &[]);
    let (have, rust_time) = common::run_timed(&common::rust_driver(), &args, request.as_bytes(), true, delay, &[]);
    assert_eq!(have, want);
    assert_eq!(want.stdout, issue("cancelled"));
    assert!(rust_time.abs_diff(go_time) < std::time::Duration::from_millis(1500), "Go took {go_time:?}, Rust {rust_time:?}");
    // Both asked the server to stop the statement rather than leaving it to sleep on.
    let log = cluster.log();
    assert_eq!(log.matches("canceling statement due to user request").count(), 2, "{log}");
}

#[test]
fn user_defined_types_match_the_go_driver() {
    let Some(cluster) = Cluster::start() else { return };
    for sql in [
        "CREATE TYPE mood AS ENUM ('sad', 'happy')",
        "CREATE DOMAIN positive AS int CHECK (VALUE > 0)",
        "CREATE TYPE pair AS (a int, b text)",
        "CREATE TABLE t (id int, m mood, d positive, p pair, ms mood[], at timestamptz)",
        "INSERT INTO t VALUES (1, 'happy', 5, ROW(1, 'x y'), ARRAY['sad', 'happy']::mood[], '2024-03-10 07:30:00+00')",
    ] {
        cluster.psql_in("app", sql);
    }
    for sql in [
        "SELECT 'happy'::mood, 5::positive, ROW(1, 'x')::pair, ARRAY['sad']::mood[]",
        "SELECT * FROM t",
        "SELECT t FROM t",
        "SELECT d + 1, (p).b, ms[1] FROM t",
    ] {
        let Some(stdout) = query(&cluster, "app", sql) else { return };
        assert!(stdout.contains("\"grid\""), "{sql}: {stdout}");
    }
}

#[test]
fn timestamps_follow_the_local_zone_as_in_go() {
    let Some(cluster) = Cluster::start() else { return };
    let stamps = VALUES.iter().filter(|value| value.contains("timestamp")).copied().collect::<Vec<_>>().join(", ");
    // Zones with daylight saving time and a half-hour offset, around their changes and far from now.
    let extra = "'2024-03-10 06:59:59+00'::timestamptz, '2024-03-10 07:00:00+00'::timestamptz, \
                 '2024-11-03 05:30:00+00'::timestamptz, '1883-11-18 17:00:00+00'::timestamptz, \
                 '2300-07-01 00:00:00+00'::timestamptz, '1969-12-31 23:59:59.5+00'::timestamptz";
    for zone in ["America/New_York", "America/St_Johns", "Australia/Lord_Howe", "UTC", "Asia/Kathmandu"] {
        let Some(stdout) = query_in(&cluster, "app", &format!("SELECT {stamps}, {extra}"), &[("TZ", zone)]) else { return };
        assert!(stdout.contains("\"grid\""), "{zone}: {stdout}");
    }
}

#[test]
fn sql_with_a_nul_byte_matches_the_go_driver() {
    let Some(cluster) = Cluster::start() else { return };
    query(&cluster, "app", "SELECT 1\0");
}

/// A deliberate difference: the Rust driver asks the server for UTF-8 (`client_encoding`), so text from a database
/// in another encoding arrives converted. The Go driver asks for nothing and gets the database's own bytes, so
/// non-ASCII LATIN1 text shows as U+FFFD there.
#[test]
fn a_latin1_database_reads_correctly_where_the_go_driver_garbles() {
    let Some(cluster) = Cluster::start() else { return };
    let Some(go) = common::go_driver() else { return };
    cluster.psql("CREATE DATABASE latin TEMPLATE template0 ENCODING 'LATIN1' LC_COLLATE 'C' LC_CTYPE 'C'");
    let request = serde_json::json!({"operation": "query", "source": {
        "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": "latin",
        "user": "postgres", "password": "secret", "read_only": true, "ca_certificate_pem": cluster.ca("ca"),
    }, "sql": "SELECT chr(233) AS letter, 'plain' AS ascii"})
    .to_string();
    let args = ["--native-protocol=32", "query"];
    let go = without_elapsed(&common::run(&go, &args, request.as_bytes(), false).stdout);
    let rust = without_elapsed(&common::run(&common::rust_driver(), &args, request.as_bytes(), true).stdout);
    let cells = |letter: &str| format!(r#"[{{"kind":"text","text":"{letter}"}},{{"kind":"text","text":"plain"}}]"#);
    assert!(go.contains(&cells("\u{FFFD}")), "{go}");
    assert!(rust.contains(&cells("é")), "{rust}");
    assert_eq!(rust.replace('é', "\u{FFFD}"), go);
}
