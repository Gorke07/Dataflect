//! Differential tests against a real PostgreSQL server: a disposable cluster with TLS from a test CA, started from
//! the local PostgreSQL binaries (`DATAFLECT_TEST_POSTGRES_BIN`, else Homebrew's `postgresql@18` or `@17`). Without
//! them the tests skip with a visible line, unless `DATAFLECT_REQUIRE_TOOLS=1`.

mod common;

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::{Bastion, certificates, checked, client_certificates, same, without_elapsed, without_script_elapsed};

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

/// A running cluster, stopped on drop.
struct Cluster {
    bin: PathBuf,
    dir: tempfile::TempDir,
    port: u16,
    /// The extension directory of a TimescaleDB cluster.
    _shelf: Option<tempfile::TempDir>,
}

impl Cluster {
    fn start() -> Option<Self> {
        Self::start_with(true, false)
    }

    fn start_with_ssl(ssl: bool) -> Option<Self> {
        Self::start_with(ssl, false)
    }

    /// A cluster with TLS on, or one that refuses TLS (`ssl = off`, plain `host` rules). With `client_ca`, the
    /// server asks every client for a certificate from the test CA, and `certuser` must present one.
    fn start_with(ssl: bool, client_ca: bool) -> Option<Self> {
        Self::start_in(postgres_bin()?, ssl, client_ca, "")
    }

    /// A cluster with the TimescaleDB extension loaded from its own directory (`DATAFLECT_TEST_TIMESCALEDB`, else
    /// Homebrew's `timescaledb`) through `extension_control_path`, so nothing is installed into PostgreSQL. Needs
    /// PostgreSQL 18 or later and a TimescaleDB build for that major version; without them the test skips.
    fn start_timescale() -> Option<Self> {
        let bin = postgres_bin()?;
        let version = Command::new(bin.join("pg_config")).arg("--version").output().ok()?;
        let version = String::from_utf8_lossy(&version.stdout).into_owned();
        let major: u32 = version.split_whitespace().nth(1)?.split('.').next()?.parse().ok()?;
        let root = std::env::var_os("DATAFLECT_TEST_TIMESCALEDB").map_or_else(|| PathBuf::from("/opt/homebrew/opt/timescaledb"), PathBuf::from);
        let libraries = root.join(format!("lib/timescaledb/postgresql@{major}"));
        let scripts = root.join("share/timescaledb");
        if major < 18
            || !libraries.join("timescaledb.dylib").is_file() && !libraries.join("timescaledb.so").is_file()
            || !scripts.join("timescaledb.control").is_file()
        {
            assert!(std::env::var_os("DATAFLECT_REQUIRE_TOOLS").is_none(), "TimescaleDB for PostgreSQL {major} is missing");
            eprintln!("SKIPPED: TimescaleDB for PostgreSQL {major} (18 or later) is missing (set DATAFLECT_TEST_TIMESCALEDB)");
            return None;
        }
        // `extension_control_path` looks in an `extension` directory under each entry.
        let shelf = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&scripts, shelf.path().join("extension")).unwrap();
        let conf = format!(
            "extension_control_path = '{}:$system'\ndynamic_library_path = '{}:$libdir'\nshared_preload_libraries = 'timescaledb'\n\
             timescaledb.telemetry_level = off\n",
            shelf.path().display(),
            libraries.display()
        );
        let mut cluster = Self::start_in(bin, true, false, &conf)?;
        cluster._shelf = Some(shelf);
        Some(cluster)
    }

    fn start_in(bin: PathBuf, ssl: bool, client_ca: bool, extra_conf: &str) -> Option<Self> {
        let dir = tempfile::tempdir().unwrap();
        certificates(dir.path());
        std::fs::write(dir.path().join("password"), "secret\n").unwrap();
        let data = dir.path().join("data");
        checked(
            Command::new(bin.join("initdb"))
                .env("TZ", common::ZONE)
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
        postgresql_conf.push_str(extra_conf);
        std::fs::write(data.join("postgresql.conf"), postgresql_conf).unwrap();
        let host_rule = if ssl { "hostssl" } else { "host" };
        let mut hba = String::from("local all all scram-sha-256\n");
        if client_ca {
            client_certificates(dir.path());
            let mut postgresql_conf = std::fs::read_to_string(data.join("postgresql.conf")).unwrap();
            postgresql_conf.push_str(&format!("ssl_ca_file = '{}/ca.pem'\n", dir.path().display()));
            std::fs::write(data.join("postgresql.conf"), postgresql_conf).unwrap();
            hba.push_str("hostssl all certuser 127.0.0.1/32 scram-sha-256 clientcert=verify-full\n");
        }
        hba.push_str(&format!("{host_rule} all all 127.0.0.1/32 scram-sha-256\n"));
        std::fs::write(data.join("pg_hba.conf"), hba).unwrap();
        checked(Command::new(bin.join("pg_ctl")).env("TZ", common::ZONE).arg("-D").arg(&data).arg("-l").arg(dir.path().join("log")).args(["-w", "start"]));
        let cluster = Self { bin, dir, port, _shelf: None };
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
    let _replies = common::replies();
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
    let _replies = common::replies();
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

/// The Go reply to a query, after checking the Rust driver answers it the same without the Go build.
fn query(cluster: &Cluster, database: &str, sql: &str) -> Option<String> {
    query_in(cluster, database, sql, &[])
}

/// [`query`] with variables added to both drivers' environment.
fn query_in(cluster: &Cluster, database: &str, sql: &str, env: &[(&str, &str)]) -> Option<String> {
    sql_operation(cluster, "query", database, sql, env)
}

/// [`query`] for `operation`, `query` or `explain`.
fn sql_operation(cluster: &Cluster, operation: &str, database: &str, sql: &str, env: &[(&str, &str)]) -> Option<String> {
    let go = common::reference();
    let request = serde_json::json!({
        "operation": operation,
        "source": {
            "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": database,
            "user": "postgres", "password": "secret", "read_only": true, "ca_certificate_pem": cluster.ca("ca"),
        },
        "sql": sql,
    })
    .to_string();
    let args = ["--native-protocol=32", operation];
    let want = common::run_timed(&go, &args, request.as_bytes(), false, None, env).0;
    let have = common::run_timed(&common::rust_driver(), &args, request.as_bytes(), true, None, env).0;
    assert_eq!(have.code, want.code, "{sql}: {} / {}", have.stdout, want.stdout);
    let (have, want) = (without_elapsed(&have.stdout), without_elapsed(&want.stdout));
    assert_eq!(have, want, "{sql}");
    Some(want)
}

fn issue(code: &str) -> String {
    format!("dataflect-database-driver native-protocol=32\n{{\"native_read_issue\":{{\"code\":\"{code}\"}}}}\n")
}

#[test]
fn query_previews_match_the_go_driver() {
    let _replies = common::replies();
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
    let _replies = common::replies();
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
    let _replies = common::replies();
    let Some(cluster) = Cluster::start() else { return };
    let go = common::reference();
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
    let go_time = common::go_time(go_time, delay);
    assert!(rust_time.abs_diff(go_time) < std::time::Duration::from_millis(1500), "Go took {go_time:?}, Rust {rust_time:?}");
    // Both asked the server to stop the statement rather than leaving it to sleep on.
    let log = cluster.log();
    assert_eq!(log.matches("canceling statement due to user request").count(), 2, "{log}");
}

#[test]
fn user_defined_types_match_the_go_driver() {
    let _replies = common::replies();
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
    let _replies = common::replies();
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
    let _replies = common::replies();
    let Some(cluster) = Cluster::start() else { return };
    query(&cluster, "app", "SELECT 1\0");
}

/// A deliberate difference: the Rust driver asks the server for UTF-8 (`client_encoding`), so text from a database
/// in another encoding arrives converted. The Go driver asks for nothing and gets the database's own bytes, so
/// non-ASCII LATIN1 text shows as U+FFFD there.
#[test]
fn a_latin1_database_reads_correctly_where_the_go_driver_garbles() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start() else { return };
    cluster.psql("CREATE DATABASE latin TEMPLATE template0 ENCODING 'LATIN1' LC_COLLATE 'C' LC_CTYPE 'C'");
    let request = serde_json::json!({"operation": "query", "source": {
        "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": "latin",
        "user": "postgres", "password": "secret", "read_only": true, "ca_certificate_pem": cluster.ca("ca"),
    }, "sql": "SELECT chr(233) AS letter, 'plain' AS ascii"})
    .to_string();
    let args = ["--native-protocol=32", "query"];
    let rust = without_elapsed(&common::run(&common::rust_driver(), &args, request.as_bytes(), true).stdout);
    // The Go build answered the same with U+FFFD in place of the letter.
    assert_eq!(
        rust,
        without_elapsed(
            "dataflect-database-driver native-protocol=32\n{\"grid\":{\"columns\":[\"letter\",\"ascii\"],\"rows\":[[{\"kind\":\"text\",\"text\":\"é\"},{\"kind\":\"text\",\"text\":\"plain\"}]],\"more_rows\":false,\"hidden_columns\":0},\"query_elapsed_ms\":0}\n"
        )
    );
}

/// The Rust reply to `operation` as `user` in `database`, for behaviour the Go driver never had.
fn rust_only(cluster: &Cluster, user: &str, database: &str, operation: &str, fields: serde_json::Value) -> serde_json::Value {
    let mut request = serde_json::json!({"operation": operation, "source": {
        "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": database,
        "user": user, "password": "secret", "read_only": true, "ca_certificate_pem": cluster.ca("ca"),
    }});
    for (key, value) in fields.as_object().unwrap() {
        request[key] = value.clone();
    }
    let request = request.to_string();
    let outcome = common::run(&common::rust_driver(), &["--native-protocol=32", operation], request.as_bytes(), true);
    assert_eq!(outcome.code, Some(0), "{request}\n{}", outcome.stdout);
    let reply = outcome.stdout.strip_prefix(common::BANNER).unwrap_or_else(|| panic!("{}", outcome.stdout));
    serde_json::from_str(reply).unwrap()
}

/// A PostgreSQL server named as CockroachDB is refused at login, before any CockroachDB catalog SQL runs against it.
#[test]
fn a_postgres_server_named_as_cockroachdb_is_refused() {
    let Some(cluster) = Cluster::start() else { return };
    for (operation, fields) in [
        ("verify-profile", serde_json::json!({})),
        ("objects", serde_json::json!({})),
        ("sql-catalog", serde_json::json!({})),
        ("query", serde_json::json!({"sql": "SELECT 1"})),
    ] {
        let mut request = serde_json::json!({"operation": operation, "source": {
            "engine": "cockroach", "host": "127.0.0.1", "port": cluster.port, "database": "app",
            "user": "postgres", "password": "secret", "read_only": true, "ca_certificate_pem": cluster.ca("ca"),
        }});
        for (key, value) in fields.as_object().unwrap() {
            request[key] = value.clone();
        }
        let request = request.to_string();
        let outcome = common::run(&common::rust_driver(), &["--native-protocol=32", operation], request.as_bytes(), true);
        assert_eq!(outcome.stdout, format!("{}{{\"native_read_issue\":{{\"code\":\"engine_mismatch\"}}}}\n", common::BANNER), "{operation}");
    }
}

fn names(reply: &serde_json::Value) -> Vec<String> {
    reply["objects"].as_array().map_or_else(Vec::new, |objects| {
        objects
            .iter()
            .map(|object| format!("{}.{} {}", object["schema"].as_str().unwrap(), object["name"].as_str().unwrap(), object["kind"].as_str().unwrap()))
            .collect()
    })
}

/// TimescaleDB's own schemas, chunks and compressed chunks stay out of the object list and search, also when chunks
/// live in a schema of the user's; the hypertables and a continuous aggregate stay in. A chunk still opens by name.
#[test]
fn timescaledb_internals_stay_out_of_the_object_list() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start_timescale() else { return };
    for sql in [
        "CREATE ROLE reader LOGIN PASSWORD 'secret'",
        "CREATE EXTENSION timescaledb",
        "CREATE SCHEMA chunks",
        "CREATE TABLE public.metrics (ts timestamptz NOT NULL, device int, value float8)",
        "SELECT create_hypertable('public.metrics', by_range('ts', interval '1 day'))",
        "INSERT INTO public.metrics SELECT '2026-01-01 00:00+00'::timestamptz + x * interval '1 hour', x % 4, x FROM generate_series(0, 95) x",
        "ALTER TABLE public.metrics SET (timescaledb.compress, timescaledb.compress_segmentby = 'device')",
        "SELECT count(compress_chunk(c)) FROM show_chunks('public.metrics', older_than => '2026-01-03 00:00+00'::timestamptz) c",
        "CREATE TABLE public.events (ts timestamptz NOT NULL, v int)",
        "SELECT create_hypertable('public.events', 'ts', associated_schema_name => 'chunks', chunk_time_interval => interval '1 day')",
        "INSERT INTO public.events SELECT '2026-01-01 00:00+00'::timestamptz + x * interval '1 hour', x FROM generate_series(0, 71) x",
        "ALTER TABLE public.events SET (timescaledb.compress)",
        "SELECT count(compress_chunk(c)) FROM show_chunks('public.events', older_than => '2026-01-02 00:00+00'::timestamptz) c",
        "CREATE TABLE chunks._hyper_note (a int)",
        "CREATE MATERIALIZED VIEW public.metrics_hourly WITH (timescaledb.continuous) AS \
         SELECT time_bucket('1 hour', ts) AS bucket, device, avg(value) FROM public.metrics GROUP BY 1, 2 WITH NO DATA",
        "CREATE TABLE public.plain (id int PRIMARY KEY)",
        "GRANT USAGE ON SCHEMA chunks TO reader",
        "GRANT SELECT ON ALL TABLES IN SCHEMA public, chunks TO reader",
    ] {
        cluster.psql_in("app", sql);
    }
    let want = ["chunks._hyper_note table", "public.events table", "public.metrics table", "public.metrics_hourly view", "public.plain table"];
    for user in ["postgres", "reader"] {
        let listed = rust_only(&cluster, user, "app", "objects", serde_json::json!({}));
        assert_eq!(names(&listed), want, "{user}");
        // The object tree marks hypertables and continuous aggregates.
        assert_eq!(
            listed["timescale_objects"],
            serde_json::json!([
                {"schema": "public", "name": "events", "role": "hypertable"},
                {"schema": "public", "name": "metrics", "role": "hypertable"},
                {"schema": "public", "name": "metrics_hourly", "role": "continuous aggregate"},
            ]),
            "{user}"
        );
        let found = rust_only(&cluster, user, "app", "search-objects", serde_json::json!({"object_search": {"query": "hyper"}}));
        assert_eq!(names(&found), ["chunks._hyper_note table"], "{user}");
        let found = rust_only(&cluster, user, "app", "search-objects", serde_json::json!({"object_search": {"query": "", "schema": "chunks"}}));
        assert_eq!(names(&found), ["chunks._hyper_note table"], "{user}");
    }
    // Chunk numbers differ between TimescaleDB releases: ask for the uncompressed chunk with the newest day.
    let named = rust_only(
        &cluster,
        "postgres",
        "app",
        "query",
        serde_json::json!({"sql": "SELECT c.relname::text FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace JOIN pg_inherits i ON i.inhrelid = c.oid WHERE n.nspname = 'chunks' AND i.inhparent = 'public.events'::regclass ORDER BY c.relname DESC LIMIT 1"}),
    );
    let name = named["grid"]["rows"][0][0]["text"].as_str().unwrap_or_else(|| panic!("{named}")).to_owned();
    let chunk = rust_only(&cluster, "postgres", "app", "lookup-object", serde_json::json!({"object": {"schema": "chunks", "name": name}}));
    assert_eq!(names(&chunk), [format!("chunks.{name} table")]);
    let opened = rust_only(&cluster, "postgres", "app", "open-object", serde_json::json!({"object": {"schema": "chunks", "name": name, "kind": "table"}}));
    assert_eq!(opened["grid"]["rows"].as_array().unwrap().len(), 24, "{opened}");
}

/// The structure report of a hypertable and a continuous aggregate carries their TimescaleDB details; a plain table
/// and a plain view carry none. A user with only SELECT gets the details too, less any part they may not read.
#[test]
fn timescaledb_structure_reports_hypertables_and_continuous_aggregates() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start_timescale() else { return };
    for sql in [
        "CREATE ROLE reader LOGIN PASSWORD 'secret'",
        "CREATE EXTENSION timescaledb",
        "CREATE TABLE public.metrics (ts timestamptz NOT NULL, device int, value float8)",
        "SELECT create_hypertable('public.metrics', by_range('ts', interval '1 day'))",
        "SELECT add_dimension('public.metrics', by_hash('device', 4))",
        "INSERT INTO public.metrics SELECT '2026-01-01 00:00+00'::timestamptz + x * interval '1 hour', x % 4, x FROM generate_series(0, 95) x",
        "ALTER TABLE public.metrics SET (timescaledb.compress, timescaledb.compress_segmentby = 'device', timescaledb.compress_orderby = 'ts DESC')",
        "SELECT count(compress_chunk(c)) FROM show_chunks('public.metrics', older_than => '2026-01-03 00:00+00'::timestamptz) c",
        "SELECT add_retention_policy('public.metrics', interval '90 days')",
        "CREATE MATERIALIZED VIEW public.metrics_hourly WITH (timescaledb.continuous) AS \
         SELECT time_bucket('1 hour', ts) AS bucket, device, avg(value) FROM public.metrics GROUP BY 1, 2",
        "SELECT add_continuous_aggregate_policy('public.metrics_hourly', start_offset => interval '3 days', end_offset => interval '1 hour', schedule_interval => interval '1 hour')",
        "CREATE TABLE public.plain (id int PRIMARY KEY)",
        "CREATE VIEW public.plain_view AS SELECT id FROM public.plain",
        "GRANT SELECT ON ALL TABLES IN SCHEMA public TO reader",
    ] {
        cluster.psql_in("app", sql);
    }
    let structure = |user: &str, schema: &str, name: &str, kind: &str| {
        rust_only(&cluster, user, "app", "relation-structure", serde_json::json!({"object": {"schema": schema, "name": name, "kind": kind}}))["structure"]
            .clone()
    };
    let hypertable = structure("postgres", "public", "metrics", "table");
    let details = &hypertable["timescale"];
    assert_eq!(details["kind"], "hypertable", "{hypertable}");
    assert_eq!(
        details["dimensions"],
        serde_json::json!([
            {"column": "ts", "data_type": "timestamp with time zone", "kind": "time", "interval": "1 day"},
            {"column": "device", "data_type": "integer", "kind": "space", "partitions": 4},
        ])
    );
    // Two of the four devices hash to the same partition: three chunks a day for four days.
    assert_eq!(details["chunks"], 12, "{details}");
    assert!(details["total_bytes"].as_i64().unwrap() > 0, "{details}");
    assert_eq!(details["compression_enabled"], true);
    assert_eq!(details["compression"]["segment_by"], "device");
    assert_eq!(details["compression"]["order_by"], "ts DESC");
    assert_eq!(details["compression"]["compressed_chunks"], 6, "{details}");
    assert!(details["compression"]["before_bytes"].as_i64().unwrap() > 0, "{details}");
    let jobs = details["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 1, "{details}");
    assert_eq!(jobs[0]["procedure"], "_timescaledb_functions.policy_retention");
    assert_eq!(jobs[0]["schedule_interval"], "1 day");
    assert!(jobs[0]["config"]["text"].as_str().unwrap().contains("90 days"), "{details}");
    // The rest of the report is the same as for a plain table.
    assert!(hypertable["columns"].as_array().unwrap().len() == 3 && hypertable["indexes"].as_array().is_some(), "{hypertable}");

    let aggregate = structure("postgres", "public", "metrics_hourly", "view");
    let details = &aggregate["timescale"];
    assert_eq!(details["kind"], "continuous aggregate", "{aggregate}");
    assert_eq!(details["source"], serde_json::json!({"schema": "public", "name": "metrics", "kind": "table"}));
    assert_eq!(details["materialized_only"], true);
    assert_eq!(details["dimensions"][0]["column"], "bucket");
    assert!(details["chunks"].as_i64().unwrap() > 0, "{details}");
    let jobs = details["jobs"].as_array().unwrap();
    assert_eq!(jobs.len(), 1, "{details}");
    assert_eq!(jobs[0]["procedure"], "_timescaledb_functions.policy_refresh_continuous_aggregate");
    let query = details["query"]["text"].as_str().unwrap();
    // Names come qualified: the report reads with `search_path` set to `pg_catalog`.
    assert!(query.starts_with("SELECT public.time_bucket(") && query.contains("FROM public.metrics"), "{query}");

    for (schema, name, kind) in [("public", "plain", "table"), ("public", "plain_view", "view")] {
        let plain = structure("postgres", schema, name, kind);
        assert!(plain.get("timescale").is_none(), "{plain}");
    }
    let read = structure("reader", "public", "metrics", "table");
    assert_eq!(read["timescale"]["kind"], "hypertable", "{read}");
    assert!(read["timescale"]["total_bytes"].as_i64().is_some(), "{read}");
    // A function the user may not call leaves its part out; the rest of the report stays.
    cluster.psql_in("app", "REVOKE EXECUTE ON FUNCTION public.hypertable_size(regclass) FROM PUBLIC");
    let read = structure("reader", "public", "metrics", "table");
    assert!(read["timescale"].get("total_bytes").is_none() && read["timescale"]["chunks"] == 12, "{read}");
    assert_eq!(read["timescale"]["dimensions"].as_array().unwrap().len(), 2, "{read}");
    assert_eq!(read["timescale"]["jobs"].as_array().unwrap().len(), 1, "{read}");
}

/// The Go reply to `operation` as `user` with `fields` added to the request, after checking the Rust driver answers
/// it the same without the Go build.
fn compare(cluster: &Cluster, user: &str, database: &str, operation: &str, fields: serde_json::Value) -> Option<String> {
    compare_with(cluster, user, database, operation, fields, true)
}

/// [`compare`] for a request the Rust driver hands to the Go build.
fn compare_delegated(cluster: &Cluster, operation: &str, fields: serde_json::Value) -> Option<String> {
    compare_with(cluster, "postgres", "app", operation, fields, false)
}

fn compare_with(cluster: &Cluster, user: &str, database: &str, operation: &str, fields: serde_json::Value, answer_here: bool) -> Option<String> {
    compare_in(cluster, user, database, operation, fields, answer_here, &[])
}

/// [`compare_with`] with variables added to both drivers' environment.
fn compare_in(
    cluster: &Cluster,
    user: &str,
    database: &str,
    operation: &str,
    fields: serde_json::Value,
    answer_here: bool,
    env: &[(&str, &str)],
) -> Option<String> {
    let go = common::reference();
    let mut request = serde_json::json!({
        "operation": operation,
        "source": {
            "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": database,
            "user": user, "password": "secret", "read_only": true, "ca_certificate_pem": cluster.ca("ca"),
        },
    });
    for (key, value) in fields.as_object().unwrap() {
        if key == "source" {
            // Fields of the connection to change, such as a closed port.
            for (key, value) in value.as_object().unwrap() {
                request["source"][key] = value.clone();
            }
        } else {
            request[key] = value.clone();
        }
    }
    let request = request.to_string();
    let args = ["--native-protocol=32", operation];
    let want = common::run_timed(&go, &args, request.as_bytes(), false, None, env).0;
    let have = common::run_timed(&common::rust_driver(), &args, request.as_bytes(), answer_here, None, env).0;
    if !common::compare_left_to_go(&have, &want, operation, answer_here, &request) {
        return Some(have.stdout);
    }
    assert_eq!(have.code, want.code, "{request}");
    assert_eq!(without_elapsed(&have.stdout), without_elapsed(&want.stdout), "{request}");
    Some(want.stdout)
}

const BROWSE_FIXTURE: &[&str] = &[
    "CREATE ROLE reader LOGIN PASSWORD 'secret'",
    "CREATE SCHEMA \"Odd.Schema\"",
    "CREATE SCHEMA hidden",
    "GRANT USAGE ON SCHEMA \"Odd.Schema\" TO reader",
    "CREATE TABLE \"Odd.Schema\".\"Orders \"\"Q\" (tenant int, id int, note text, made timestamptz, PRIMARY KEY (tenant, id))",
    "INSERT INTO \"Odd.Schema\".\"Orders \"\"Q\" SELECT x % 3, x, 'note ' || x || CASE WHEN x % 7 = 0 THEN ' Ünlü' ELSE '' END, \
     '2024-01-01 00:00+00'::timestamptz + x * interval '1 hour' FROM generate_series(1, 175) x",
    "GRANT SELECT ON \"Odd.Schema\".\"Orders \"\"Q\" TO reader",
    "CREATE TABLE public.plain (b bytea, f float8, flag bool)",
    "INSERT INTO public.plain VALUES ('\\x00ff', 1e20, true), (NULL, NULL, NULL)",
    "CREATE TABLE public.nothing ()",
    "CREATE TABLE public.empty (a int)",
    "CREATE VIEW public.v AS SELECT tenant, id FROM \"Odd.Schema\".\"Orders \"\"Q\"",
    "CREATE MATERIALIZED VIEW public.mv AS SELECT 1 AS one",
    "CREATE TABLE public.parted (k int, v text) PARTITION BY RANGE (k)",
    "CREATE TABLE public.parted_low PARTITION OF public.parted FOR VALUES FROM (0) TO (10)",
    "INSERT INTO public.parted VALUES (1, 'a'), (2, 'b')",
    "CREATE TABLE hidden.h (a int)",
    "CREATE TABLE public.\"Wide\" AS SELECT 1 AS c1, 2 AS c2, 3 AS c3, 4 AS c4, 5 AS c5, 6 AS c6, 7 AS c7, 8 AS c8, 9 AS c9, \
     10 AS c10, 11 AS c11, 12 AS c12, 13 AS c13, 14 AS c14, 15 AS c15, 16 AS c16, 17 AS c17, 18 AS c18, 19 AS c19, 20 AS c20, \
     21 AS c21, 22 AS c22, 23 AS c23, 24 AS c24, 25 AS c25, 26 AS c26, 27 AS c27, 28 AS c28, 29 AS c29, 30 AS c30, 31 AS c31, \
     32 AS c32, 33 AS c33",
    // Fails on a row after the first page, which the Go driver still reads.
    "CREATE VIEW public.fails AS SELECT CASE WHEN x = 55 THEN 1/0 END AS v FROM generate_series(1, 60) x",
];

#[test]
fn object_lists_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start() else { return };
    let Some(empty) = compare(&cluster, "postgres", "app", "objects", serde_json::json!({})) else { return };
    assert_eq!(empty, "dataflect-database-driver native-protocol=32\n{}\n");
    for sql in BROWSE_FIXTURE {
        cluster.psql_in("app", sql);
    }
    for user in ["postgres", "reader"] {
        let stdout = compare(&cluster, user, "app", "objects", serde_json::json!({})).unwrap();
        assert!(stdout.contains("\"objects\""), "{stdout}");
    }
    cluster.psql_in("app", "CREATE SCHEMA many");
    cluster.psql_in("app", "DO $$BEGIN FOR x IN 1..1000 LOOP EXECUTE format('CREATE TABLE many.t%s (a int)', x); END LOOP; END$$");
    let stdout = compare(&cluster, "postgres", "app", "objects", serde_json::json!({})).unwrap();
    assert!(stdout.contains("\"more_objects\":true"), "{stdout}");
    // Fields the Rust driver does not take go to the Go build, which ignores an object here.
    compare_delegated(&cluster, "objects", serde_json::json!({"object": {"schema": "public", "name": "v", "kind": "view"}}));
}

#[test]
fn opened_objects_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start() else { return };
    for sql in BROWSE_FIXTURE {
        cluster.psql_in("app", sql);
    }
    let orders = serde_json::json!({"schema": "Odd.Schema", "name": "Orders \"Q", "kind": "table"});
    let open = |user: &str, object: serde_json::Value, browse: Option<serde_json::Value>| {
        let mut fields = serde_json::json!({"object": object});
        if let Some(browse) = browse {
            fields["browse"] = browse;
        }
        compare(&cluster, user, "app", "open-object", fields).unwrap()
    };
    let object = |schema: &str, name: &str, kind: &str| serde_json::json!({"schema": schema, "name": name, "kind": kind});
    // Readable relations of every kind, paging past the end, and the column limit.
    for (target, page) in [
        (orders.clone(), 0),
        (orders.clone(), 3),
        (orders.clone(), 4),
        (object("public", "plain", "table"), 0),
        (object("public", "empty", "table"), 0),
        (object("public", "v", "view"), 0),
        (object("public", "mv", "materialized view"), 0),
        (object("public", "parted", "table"), 0),
        (object("public", "Wide", "table"), 0),
    ] {
        let stdout = open("postgres", target.clone(), Some(serde_json::json!({"page": page})));
        assert!(stdout.contains("\"grid\""), "{target}: {stdout}");
    }
    let stdout = open("postgres", orders.clone(), None);
    assert!(stdout.contains("\"more_rows\":true"), "{stdout}");
    // Filters, sorts and search, alone and together.
    for browse in [
        serde_json::json!({"filters": [{"column": "note", "value": "ÜNLÜ"}]}),
        serde_json::json!({"filters": [{"column": "note", "value": "1"}, {"column": "tenant", "value": "2"}], "page": 1}),
        serde_json::json!({"sorts": [{"column": "id", "descending": true}]}),
        serde_json::json!({"sorts": [{"column": "note"}, {"column": "tenant", "descending": true}]}),
        serde_json::json!({"search": "17"}),
        serde_json::json!({"search": "%", "filters": [{"column": "note", "value": "_"}]}),
        serde_json::json!({"search": "2024-01-02", "sorts": [{"column": "made", "descending": true}], "page": 0}),
        serde_json::json!({"filters": [], "sorts": [], "page": 0, "search": ""}),
    ] {
        let stdout = open("postgres", orders.clone(), Some(browse.clone()));
        assert!(stdout.contains("\"grid\""), "{browse}: {stdout}");
    }
    let failed = issue("failed");
    for (target, browse) in [
        // Not in the catalog with this identity, or not visible to the user.
        (object("public", "v", "table"), None),
        (object("public", "missing", "table"), None),
        (object("Public", "plain", "table"), None),
        (object("pg_catalog", "pg_class", "table"), None),
        (object("public", "", "table"), None),
        (object("public", "a\u{0}", "table"), None),
        (object("", "plain", "table"), None),
        // Settings the Go driver refuses.
        (orders.clone(), Some(serde_json::json!({"page": -1}))),
        (orders.clone(), Some(serde_json::json!({"page": 1_000_001}))),
        (orders.clone(), Some(serde_json::json!({"filters": [{"column": "missing", "value": "x"}]}))),
        (orders.clone(), Some(serde_json::json!({"filters": [{"column": "note", "value": ""}]}))),
        (orders.clone(), Some(serde_json::json!({"sorts": [{"column": "missing"}]}))),
        (orders.clone(), Some(serde_json::json!({"sorts": [{"column": "id"}, {"column": "id"}]}))),
        (orders.clone(), Some(serde_json::json!({"search": "x".repeat(257)}))),
        (orders.clone(), Some(serde_json::json!({"filters": vec![serde_json::json!({"column": "note", "value": "x"}); 6]}))),
        (object("public", "fails", "view"), None),
        (object("public", "nothing", "table"), None),
        (object("public", "nothing", "table"), Some(serde_json::json!({"search": "x"}))),
    ] {
        assert_eq!(open("postgres", target.clone(), browse.clone()), failed, "{target} {browse:?}");
    }
    // The reader sees the granted table only.
    assert!(open("reader", orders.clone(), None).contains("\"grid\""));
    assert_eq!(open("reader", object("public", "plain", "table"), None), failed);
    assert_eq!(open("reader", object("hidden", "h", "table"), None), failed);
    // Requests the Rust driver does not take still get the Go answer.
    compare_delegated(&cluster, "open-object", serde_json::json!({"object": orders.clone(), "page": 1}));
    compare_delegated(&cluster, "open-object", serde_json::json!({"object": null}));
    compare_delegated(&cluster, "open-object", serde_json::json!({}));
}

const SCHEMA_FIXTURE: &[&str] = &[
    "CREATE ROLE reader LOGIN PASSWORD 'secret'",
    "CREATE SCHEMA shop",
    "CREATE SCHEMA \"Ödeme <&> Şema\"",
    "CREATE SCHEMA locked",
    "GRANT USAGE ON SCHEMA shop TO reader",
    "CREATE TYPE shop.mood AS ENUM ('sad', 'happy')",
    "CREATE SEQUENCE shop.counter",
    "CREATE TABLE shop.customers (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, email text NOT NULL UNIQUE, \
     name text COLLATE \"C\", score int NOT NULL DEFAULT 0, debt int NOT NULL DEFAULT -5, big bigint NOT NULL DEFAULT 3000000000, \
     total numeric(12,2), seen timestamptz, mood shop.mood, upper_name text GENERATED ALWAYS AS (upper(name)) STORED, \
     n int DEFAULT nextval('shop.counter'), CHECK (score >= 0))",
    "COMMENT ON TABLE shop.customers IS 'People <who> buy & pay'",
    "COMMENT ON COLUMN shop.customers.email IS 'contact'",
    "CREATE INDEX customers_seen ON shop.customers (seen)",
    "CREATE INDEX customers_lower ON shop.customers (lower(email))",
    "CREATE INDEX customers_partial ON shop.customers (score) WHERE score > 10",
    "CREATE INDEX customers_two ON shop.customers (name, total)",
    "CREATE TABLE shop.orders (tenant int, id int, customer bigint REFERENCES shop.customers ON DELETE CASCADE, \
     placed date NOT NULL, amount float8, note varchar(20), flags bool, data jsonb, PRIMARY KEY (tenant, id))",
    "CREATE TABLE shop.lines (tenant int, order_id int, line int, sku uuid, qty smallint NOT NULL DEFAULT 1, \
     PRIMARY KEY (tenant, order_id, line), FOREIGN KEY (tenant, order_id) REFERENCES shop.orders MATCH FULL ON UPDATE RESTRICT)",
    "CREATE TABLE locked.audit (id int PRIMARY KEY)",
    "CREATE TABLE shop.refers_locked (id int PRIMARY KEY, audit int REFERENCES locked.audit)",
    "CREATE FUNCTION shop.touch() RETURNS trigger LANGUAGE plpgsql AS $$BEGIN RETURN NEW; END$$",
    "CREATE TRIGGER orders_touch BEFORE UPDATE ON shop.orders FOR EACH ROW EXECUTE FUNCTION shop.touch()",
    "CREATE VIEW shop.big_orders AS SELECT * FROM shop.orders WHERE amount > 100",
    "CREATE MATERIALIZED VIEW shop.totals AS SELECT customer, sum(amount) FROM shop.orders GROUP BY customer",
    "CREATE TABLE shop.events (at timestamptz NOT NULL, kind text) PARTITION BY RANGE (at)",
    "CREATE TABLE shop.events_2024 PARTITION OF shop.events FOR VALUES FROM ('2024-01-01') TO ('2025-01-01')",
    "CREATE UNLOGGED TABLE shop.scratch (a int)",
    "CREATE TABLE shop.nothing ()",
    "CREATE TABLE shop.\"Mixed \"\"Case\" (\"Weird col\" int, x text DEFAULT 'a<b')",
    "CREATE TABLE \"Ödeme <&> Şema\".\"Ürün\" (\"kimlik\" int PRIMARY KEY, \"ad\" text)",
    "GRANT SELECT ON shop.customers, shop.orders, shop.refers_locked TO reader",
];

#[test]
fn native_schema_snapshots_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start() else { return };
    for sql in SCHEMA_FIXTURE {
        cluster.psql_in("app", sql);
    }
    let names = |user: &str| compare(&cluster, user, "app", "native-schema-names", serde_json::json!({})).unwrap();
    assert!(names("postgres").contains("\"schema_names\":[\"locked\",\"public\",\"shop\",\"Ödeme \\u003c\\u0026\\u003e Şema\"]"), "{}", names("postgres"));
    assert!(names("reader").contains("\"schema_names\":[\"public\",\"shop\"]"), "{}", names("reader"));
    let snapshot = |user: &str, schema: &str| compare(&cluster, user, "app", "native-schema-snapshot", serde_json::json!({"schema_name": schema})).unwrap();
    for (user, schema) in
        [("postgres", "shop"), ("postgres", "public"), ("postgres", "locked"), ("postgres", "Ödeme <&> Şema"), ("reader", "shop"), ("reader", "public")]
    {
        let stdout = snapshot(user, schema);
        assert!(stdout.contains("\"snapshot\""), "{user} {schema}: {stdout}");
    }
    assert!(snapshot("postgres", "shop").contains("\"migration_append\""));
    assert!(snapshot("postgres", "shop").contains("\"migration_indexes\""));
    assert!(snapshot("reader", "shop").contains("\"scope_complete\":false"));
    // The reader cannot see the referenced table, so that foreign key is left out and marked.
    assert!(snapshot("reader", "shop").contains("\"limitations\":[\"foreign_keys\"]"));
    // Namespaces that are missing, not usable or not namable.
    for (user, schema) in [("postgres", "missing"), ("postgres", "SHOP"), ("reader", "locked"), ("postgres", "pg_catalog")] {
        let stdout = snapshot(user, schema);
        assert!(stdout.contains("\"error\":\"The selected namespace is no longer available with the same name.\""), "{stdout}");
    }
    for schema in [String::new(), "a\u{0}".into(), "x".repeat(513)] {
        assert!(snapshot("postgres", &schema).contains("\"error\""));
    }
    // More than 1000 tables in one namespace.
    cluster.psql_in("app", "CREATE SCHEMA many");
    cluster.psql_in("app", "DO $$BEGIN FOR x IN 1..1001 LOOP EXECUTE format('CREATE TABLE many.t%s (a int)', x); END LOOP; END$$");
    assert!(snapshot("postgres", "many").contains("supports up to 1000 visible tables"));
    // Requests the Rust driver does not take still get the Go answer.
    compare_delegated(&cluster, "native-schema-names", serde_json::json!({"schema_name": "shop"}));
    compare_delegated(&cluster, "native-schema-snapshot", serde_json::json!({}));
}

const DATA_FIXTURE: &[&str] = &[
    "CREATE ROLE reader LOGIN PASSWORD 'secret'",
    "ALTER DATABASE app SET datestyle = 'SQL, DMY'",
    "ALTER DATABASE app SET timezone = 'America/New_York'",
    "CREATE TABLE public.everything (tenant int, id bigint, small smallint, amount numeric(14,4), plain numeric, \
     ratio real, measure double precision, flag boolean, name text, code varchar(12), blob bytea, \
     day date, at_time time, local_at timestamp, instant timestamptz, uid uuid, doc json, docb jsonb, \
     PRIMARY KEY (tenant, id))",
    "INSERT INTO public.everything VALUES \
     (1, 1, 7, 12.5, 0.001, 0.1, 1e20, true, 'Ünlü <&> \"q\"', 'abc', '\\xdeadbeef', '2024-02-29', '13:45:01.5', \
      '2024-01-02 03:04:05.123456', '2024-07-01 12:00:00+03', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', '{\"b\": 1,  \"a\": 2}', '{\"b\": 1, \"a\": 2}'), \
     (1, 2, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL), \
     (2, -9223372036854775808, -32768, -0.00, 100, -0.0, 1234567.5, false, repeat('x', 300), '', '', \
      '0044-03-15 BC', '00:00', '1999-12-31 23:59:59.999999', '1900-01-01 00:00+00', '00000000-0000-0000-0000-000000000000', '[]', 'null')",
    "CREATE TABLE public.nokey (a int)",
    "INSERT INTO public.nokey VALUES (1)",
    "CREATE TABLE public.floatkey (f float8 PRIMARY KEY)",
    "CREATE TABLE public.oddtype (id int PRIMARY KEY, addr inet)",
    // format_type without a modifier names char(n) bpchar, which the Go driver does not take.
    "CREATE TABLE public.fixedchar (id int PRIMARY KEY, c char(5))",
    "CREATE TABLE public.nan (id int PRIMARY KEY, n numeric)",
    "INSERT INTO public.nan VALUES (1, 'NaN')",
    "CREATE TABLE public.infinite (id int PRIMARY KEY, f float8)",
    "INSERT INTO public.infinite VALUES (1, 'Infinity')",
    "CREATE TABLE public.big (id int PRIMARY KEY, t text)",
    "INSERT INTO public.big VALUES (1, repeat('y', 1048577))",
    "CREATE TABLE public.many (id int PRIMARY KEY)",
    "INSERT INTO public.many SELECT generate_series(1, 10001)",
    "CREATE TABLE public.exactly (id int PRIMARY KEY)",
    "INSERT INTO public.exactly SELECT generate_series(1, 10000)",
    "CREATE TABLE public.parent (id int PRIMARY KEY)",
    "CREATE TABLE public.child (id int PRIMARY KEY, parent int REFERENCES public.parent ON DELETE CASCADE)",
    "CREATE TABLE public.restricted (id int PRIMARY KEY, parent int REFERENCES public.child ON DELETE RESTRICT)",
    "CREATE TABLE public.parted (id int, PRIMARY KEY (id)) PARTITION BY RANGE (id)",
    "CREATE TABLE public.parted_low PARTITION OF public.parted FOR VALUES FROM (0) TO (10)",
    "CREATE TABLE public.secured (id int PRIMARY KEY, owner text)",
    "ALTER TABLE public.secured ENABLE ROW LEVEL SECURITY",
    "CREATE POLICY mine ON public.secured USING (owner = current_user)",
    "GRANT SELECT ON public.secured, public.everything TO reader",
    "CREATE VIEW public.v AS SELECT 1 AS id",
    // Fits the row limit, but quotes double in the JSON reply and push it past 32 MiB (`actual serialized bytes`).
    "CREATE TABLE public.quotes AS SELECT x AS id, repeat('\"', 192) AS t0, repeat('\"', 192) AS t1, repeat('\"', 192) AS t2, \
     repeat('\"', 192) AS t3, repeat('\"', 192) AS t4, repeat('\"', 192) AS t5, repeat('\"', 192) AS t6, repeat('\"', 192) AS t7, \
     repeat('\"', 192) AS t8, repeat('\"', 192) AS t9 FROM generate_series(1, 10000) x",
    "ALTER TABLE public.quotes ADD PRIMARY KEY (id)",
    "CREATE TABLE public.expression_key (a int, b int)",
    "CREATE UNIQUE INDEX expression_key_idx ON public.expression_key ((a + b))",
];

#[test]
fn native_data_snapshots_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start() else { return };
    for sql in DATA_FIXTURE {
        cluster.psql_in("app", sql);
    }
    let wide: Vec<String> = (0..129).map(|index| format!("c{index} int")).collect();
    cluster.psql_in("app", &format!("CREATE TABLE public.wide (id int PRIMARY KEY, {})", wide.join(", ")));
    let snapshot = |user: &str, schema: &str, name: &str, kind: &str| {
        let object = serde_json::json!({"schema": schema, "name": name, "kind": kind});
        compare(&cluster, user, "app", "native-data-snapshot", serde_json::json!({"object": object})).unwrap()
    };
    let issue = |code: &str| format!("dataflect-database-driver native-protocol=32\n{{\"native_data_issue\":{{\"code\":\"{code}\"}}}}\n");
    let everything = snapshot("postgres", "public", "everything", "table");
    assert!(everything.contains("\"layout_revision\"") && everything.contains("\"deletion_supported\":true"), "{everything}");
    assert!(snapshot("reader", "public", "everything", "table").contains("\"native_data_snapshot\""));
    for name in ["exactly", "child", "parent"] {
        assert!(snapshot("postgres", "public", name, "table").contains("\"native_data_snapshot\""), "{name}");
    }
    // A cascading foreign key into the table rules out reviewed deletions.
    assert!(snapshot("postgres", "public", "parent", "table").contains("\"deletion_supported\":false"));
    for (user, name, kind, code) in [
        ("postgres", "nokey", "table", "unsupported_key"),
        ("postgres", "floatkey", "table", "unsupported_key"),
        ("postgres", "expression_key", "table", "unsupported_key"),
        ("postgres", "oddtype", "table", "unsupported_type"),
        ("postgres", "fixedchar", "table", "unsupported_type"),
        ("postgres", "nan", "table", "unsupported_type"),
        ("postgres", "infinite", "table", "unsupported_type"),
        ("postgres", "big", "table", "limit"),
        ("postgres", "many", "table", "limit"),
        ("postgres", "wide", "table", "limit"),
        ("postgres", "quotes", "table", "limit"),
        ("postgres", "parted", "table", "target_unavailable"),
        ("postgres", "missing", "table", "target_unavailable"),
        ("postgres", "v", "table", "target_unavailable"),
        ("postgres", "v", "view", "invalid_request"),
        ("postgres", "", "table", "invalid_request"),
        ("reader", "secured", "table", "target_unavailable"),
        ("reader", "nokey", "table", "target_unavailable"),
    ] {
        let schema = if name.is_empty() { "" } else { "public" };
        assert_eq!(snapshot(user, schema, if name.is_empty() { "x" } else { name }, kind), issue(code), "{user} {name} {kind}");
    }
    // Requests the Rust driver does not take still get the Go answer.
    let object = serde_json::json!({"schema": "public", "name": "everything", "kind": "table"});
    compare_delegated(&cluster, "native-data-snapshot", serde_json::json!({"object": object, "sql": ""}));
    compare_delegated(&cluster, "native-data-snapshot", serde_json::json!({"object": object, "filters": []}));
}

#[test]
fn object_lookups_and_searches_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start() else { return };
    for sql in BROWSE_FIXTURE {
        cluster.psql_in("app", sql);
    }
    cluster.psql_in(
        "app",
        "DO $$ BEGIN FOR i IN 1..120 LOOP EXECUTE format('CREATE TABLE public.%I (id int)', 'bulk_' || lpad(i::text, 3, '0')); END LOOP; END $$",
    );
    cluster.psql_in("app", "CREATE SCHEMA \"Şema\"; CREATE TABLE \"Şema\".\"Tablo Bir\" (id int); CREATE VIEW \"Şema\".\"görünüm\" AS SELECT 1 AS x");
    let run = |user: &str, op: &str, fields: serde_json::Value| compare(&cluster, user, "app", op, fields).unwrap();
    let lookup = |user: &str, schema: &str, name: &str, kind: &str| {
        run(user, "lookup-object", serde_json::json!({"object": {"schema": schema, "name": name, "kind": kind}}))
    };
    assert!(lookup("postgres", "Şema", "Tablo Bir", "").contains("\"objects\""));
    for (user, schema, name, kind) in [
        ("postgres", "public", "bulk_001", ""),
        ("postgres", "Şema", "görünüm", ""),
        ("postgres", "public", "BULK_001", ""),
        ("postgres", "public", "missing", ""),
        ("postgres", "public", "bulk_001", "table"),
        ("postgres", "", "bulk_001", ""),
        ("postgres", "public", "", ""),
        ("postgres", "public", "a\tb", ""),
        ("postgres", "public", &"x".repeat(513), ""),
        ("reader", "public", "bulk_001", ""),
    ] {
        lookup(user, schema, name, kind);
    }
    let search = |user: &str, fields: serde_json::Value| run(user, "search-objects", serde_json::json!({"object_search": fields}));
    let first = search("postgres", serde_json::json!({"query": "bulk"}));
    assert!(first.contains("\"more_objects\":true"), "{first}");
    for fields in [
        serde_json::json!({"query": ""}),
        serde_json::json!({"query": "BULK_1"}),
        serde_json::json!({"query": "view"}),
        serde_json::json!({"query": "şema.t"}),
        serde_json::json!({"query": "%"}),
        serde_json::json!({"query": "bulk", "schema": "public"}),
        serde_json::json!({"query": "bulk", "schema": "Şema"}),
        serde_json::json!({"query": "bulk", "after": {"schema": "public", "name": "bulk_100", "kind": "table"}}),
        serde_json::json!({"query": "", "schema": "public", "after": {"schema": "public", "name": "bulk_050", "kind": "table"}}),
        serde_json::json!({"query": "", "schema": "public", "after": {"schema": "other", "name": "x", "kind": "table"}}),
        serde_json::json!({"query": "", "after": {"schema": "public", "name": "", "kind": "table"}}),
        serde_json::json!({"query": "a\u{0}b"}),
        serde_json::json!({"query": "x".repeat(1025)}),
        serde_json::json!({"query": "x".repeat(1024)}),
    ] {
        search("postgres", fields);
    }
    search("reader", serde_json::json!({"query": "bulk"}));
    // The request is checked after connecting, so connection failures come first, as in Go.
    let closed = serde_json::json!({"port": 1});
    let bad_name = serde_json::json!({"schema": "public", "name": ""});
    for (user, source) in [("nobody", serde_json::json!({})), ("postgres", closed.clone()), ("postgres", serde_json::json!({"password": "wrong"}))] {
        run(user, "lookup-object", serde_json::json!({"object": bad_name, "source": source}));
        run(user, "search-objects", serde_json::json!({"object_search": {"query": "a\u{0}"}, "source": source}));
        run(user, "sql-catalog", serde_json::json!({"object": bad_name, "source": source}));
        run(user, "native-data-snapshot", serde_json::json!({"object": {"schema": "public", "name": "x", "kind": "view"}, "source": source}));
        run(user, "explain", serde_json::json!({"sql": "DELETE FROM x", "source": source}));
    }
    run("postgres", "search-objects", serde_json::json!({}));
    lookup("postgres", "public", "a\u{200b}b", "");
    lookup("postgres", "public", "a\u{2028}b", "");
    lookup("postgres", "public", "a\u{85}b", "");
    lookup("postgres", "public", "a\u{e0041}b", "");
    compare_delegated(&cluster, "search-objects", serde_json::json!({"object_search": {"query": "a", "limit": 1}}));
}

#[test]
fn query_plans_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start() else { return };
    cluster.psql_in("app", "CREATE TABLE public.items (id int PRIMARY KEY, name text); INSERT INTO public.items SELECT x, 'n' || x FROM generate_series(1, 500) x; ANALYZE public.items");
    let plan = |sql: &str| sql_operation(&cluster, "explain", "app", sql, &[]);
    let Some(stdout) = plan("SELECT * FROM public.items WHERE id = 7") else { return };
    assert!(stdout.contains("Index Scan") && stdout.contains("\"query_elapsed_ms\""), "{stdout}");
    let wide: Vec<String> = (0..120).map(|index| format!("SELECT {index} AS x")).collect();
    for sql in [
        "WITH a AS (SELECT 1 AS x) SELECT * FROM a",
        // More than 200 plan lines, and long lines past the query preview byte budget.
        &wide.join(" UNION ALL "),
        "  /* c */ select name from public.items order by name",
    ] {
        assert!(plan(sql).unwrap().contains("\"grid\""), "{sql}");
    }
    for (sql, code) in [
        ("VALUES (1)", "failed"),
        ("SHOW work_mem", "failed"),
        ("TABLE public.items", "failed"),
        ("EXPLAIN SELECT 1", "failed"),
        ("SELECT 1; SELECT 2", "failed"),
        ("SELECT * FROM public.missing", "failed"),
        ("DELETE FROM public.items", "failed"),
        ("", "failed"),
    ] {
        assert_eq!(plan(sql).unwrap(), issue(code), "{sql}");
    }
    // The single statement check of a plan: each reply only has to match the Go one.
    for sql in [
        "SELECT 1;",
        "SELECT 1; -- note",
        "SELECT 1;;",
        "SELECT 1; /* c */ ",
        "(SELECT 1)",
        "SELECT * FROM public.items FOR SHARE",
        "SELECT * FROM public.items FOR /* c */ SHARE",
        "SELECT * FROM public.items FOR KEY SHARE",
        "SELECT * FROM public.items FOR UPDATE",
        "SELECT 'delete', $$update$$",
        "WITH d AS (DELETE FROM public.items RETURNING 1) SELECT 1",
        "SELECT 1 AS merge",
        "SELECT $1",
        "SELECT 1 /* unclosed",
    ] {
        plan(sql);
    }
}

#[test]
fn sql_catalogs_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start() else { return };
    for sql in BROWSE_FIXTURE {
        cluster.psql_in("app", sql);
    }
    cluster.psql_in("app", "CREATE SCHEMA \"Şema\"; CREATE TABLE \"Şema\".\"Tablo\" (\"sütun\" int, b text)");
    cluster.psql_in("app", "CREATE TABLE public.\"odd\u{200b}name\" (a int); CREATE TABLE public.oddcol (\"a\u{2028}b\" int, c int)");
    cluster.psql_in("app", "CREATE SCHEMA closed; CREATE TABLE closed.t (a int); CREATE TABLE public.partial (open int, closed int); GRANT SELECT (open) ON public.partial TO reader");
    let catalog = |user: &str, fields: serde_json::Value| compare(&cluster, user, "app", "sql-catalog", fields).unwrap();
    let all = catalog("postgres", serde_json::json!({}));
    assert!(all.contains("\"sql_catalog\"") && all.contains("\"unqualified_visible\":true") && all.contains("\"truncated\":true"), "{all}");
    for object in [
        serde_json::json!({"schema": "Şema", "name": "Tablo"}),
        serde_json::json!({"schema": "", "name": "v"}),
        serde_json::json!({"schema": "public", "name": "bad\u{200b}"}),
        serde_json::json!({"schema": "missing", "name": "x", "kind": "table"}),
    ] {
        catalog("postgres", serde_json::json!({"object": object}));
    }
    catalog("reader", serde_json::json!({}));
    // Past the column limit: 4096 columns are kept and the rest truncated.
    for table in 0..3 {
        let columns: Vec<String> = (0..1500).map(|index| format!("c{index} int")).collect();
        cluster.psql_in("app", &format!("CREATE TABLE public.wide{table} ({})", columns.join(", ")));
    }
    let wide = catalog("postgres", serde_json::json!({"object": {"schema": "public", "name": "wide2"}}));
    assert!(wide.contains("\"truncated\":true"), "{wide}");
}

#[test]
fn client_certificates_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start_with(true, true) else { return };
    cluster.psql("CREATE ROLE certuser LOGIN PASSWORD 'secret'; GRANT CONNECT ON DATABASE app TO certuser");
    let (certificate, key) = (cluster.ca("client"), std::fs::read_to_string(cluster.dir.path().join("client.key")).unwrap());
    let (stranger, stranger_key) = (cluster.ca("stranger"), std::fs::read_to_string(cluster.dir.path().join("stranger.key")).unwrap());
    let other_key = std::fs::read_to_string(cluster.dir.path().join("ca.key")).unwrap();
    let identity = |certificate: &str, key: &str| serde_json::json!({"client_certificate_pem": certificate, "client_private_key_pem": key});
    let run = |operation: &str, source: serde_json::Value, fields: serde_json::Value| {
        let mut fields = fields;
        fields["source"] = source;
        compare(&cluster, "certuser", "app", operation, fields).unwrap()
    };
    let valid = identity(&certificate, &key);
    assert!(run("verify-profile", valid.clone(), serde_json::json!({})).contains("profile_verified"));
    let answer = run("query", valid.clone(), serde_json::json!({"sql": "SELECT current_user, 42"}));
    assert!(answer.contains("certuser"), "{answer}");
    run("objects", valid.clone(), serde_json::json!({}));
    for source in [
        serde_json::json!({}),
        serde_json::json!({"client_certificate_pem": certificate}),
        serde_json::json!({"client_private_key_pem": key}),
        identity(&certificate, &other_key),
        identity(&stranger, &stranger_key),
        identity(&format!("{certificate}{}", cluster.ca("ca")), &key),
        identity(&format!("{}{certificate}", cluster.ca("ca")), &key),
        identity(&certificate, &format!("{key}{key}")),
        serde_json::json!({"client_certificate_pem": certificate, "client_private_key_pem": key, "password": "wrong"}),
        serde_json::json!({"client_certificate_pem": certificate, "client_private_key_pem": key, "ca_certificate_pem": cluster.ca("other-ca")}),
        serde_json::json!({"client_certificate_pem": certificate, "client_private_key_pem": key, "host": "localhost"}),
    ] {
        run("verify-profile", source, serde_json::json!({}));
    }
    // A server that does not ask for a client certificate: the configured one is never presented.
    let Some(plain) = Cluster::start() else { return };
    let request =
        |cluster: &Cluster| compare(cluster, "postgres", "app", "verify-profile", serde_json::json!({"source": identity(&certificate, &key)})).unwrap();
    assert_eq!(request(&plain), issue("tls_failed"));
}

#[test]
fn ssh_bastions_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start() else { return };
    let Some(bastion) = Bastion::start() else { return };
    for sql in BROWSE_FIXTURE {
        cluster.psql_in("app", sql);
    }
    let config = bastion.config();
    let env = [("DATAFLECT_SSH_CONFIG", config.as_str())];
    let run = |operation: &str, source: serde_json::Value, fields: serde_json::Value, env: &[(&str, &str)]| {
        let mut fields = fields;
        fields["source"] = source;
        compare_in(&cluster, "postgres", "app", operation, fields, true, env).unwrap()
    };
    let jump = serde_json::json!({"ssh_bastion": "jump"});
    assert!(run("verify-profile", jump.clone(), serde_json::json!({}), &env).contains("profile_verified"));
    assert!(run("query", jump.clone(), serde_json::json!({"sql": "SELECT 7"}), &env).contains("\"grid\""));
    assert!(run("native-schema-names", jump.clone(), serde_json::json!({}), &env).contains("schema_names"));
    run("objects", jump.clone(), serde_json::json!({}), &env);
    cluster.psql_in("app", "CREATE TABLE public.items (id int PRIMARY KEY, name text); INSERT INTO public.items VALUES (1, 'a'), (2, 'b')");
    let object = serde_json::json!({"schema": "public", "name": "items", "kind": "table"});
    let snapshot = run("native-data-snapshot", jump.clone(), serde_json::json!({"object": object}), &env);
    assert!(snapshot.contains("native_data_snapshot"), "{snapshot}");
    let bad_name = serde_json::json!({"schema": "public", "name": ""});
    // Operations answered here after the bastion: each through the bastion and with each failure below.
    let later = [
        ("diagnose-query", serde_json::json!({"sql": "SELECT nope FROM items"})),
        ("native-postgres-session-activity", serde_json::json!({})),
        ("relation-structure", serde_json::json!({"object": object})),
        ("object-relationships", serde_json::json!({"object": object})),
        ("native-query-script", serde_json::json!({"sql": "SELECT 1", "sql_script": [{"start": 0, "end": 8}]})),
        ("sql-catalog", serde_json::json!({})),
        ("query", serde_json::json!({"sql": "SELECT 1; SELECT {{v}}", "sql_cursor": 10})),
        ("native-data-scan", serde_json::json!({"object": object, "native_data_scan": {"limit": 1}})),
    ];
    for (operation, fields) in &later {
        let reply = run(operation, jump.clone(), fields.clone(), &env);
        assert!(!reply.contains("issue") && !reply.contains("error"), "{operation}: {reply}");
    }
    // Staged edits on a writable connection through the bastion: a plan, and an apply whose plan changed, which
    // leaves the table as it was for the other driver.
    let writable = serde_json::json!({"ssh_bastion": "jump", "read_only": false});
    let changes = serde_json::json!([{"kind": "update", "column": "name", "original": {"id": {"kind": "text", "text": "1"}, "name": {"kind": "text", "text": "a"}},
        "replacement": {"kind": "text", "text": "z"}}]);
    let staged = serde_json::json!({"object": object, "changes": changes, "write_environment": "development"});
    let plan = run("plan", writable.clone(), staged.clone(), &env);
    assert!(plan.contains("change_digest"), "{plan}");
    let mut stale = staged.clone();
    stale["reviewed_change_digest"] = "0".repeat(64).into();
    assert!(run("apply", writable.clone(), stale, &env).contains("The staged plan changed after review."));
    let layout: serde_json::Value = serde_json::from_str(snapshot.split_once('\n').unwrap().1).unwrap();
    let probe =
        serde_json::json!({"object": object, "native_data_probe": {"layout_revision": layout["native_data_snapshot"]["layout_revision"], "keys": [[1]]}});
    let reply = run("native-data-probe", jump.clone(), probe.clone(), &env);
    assert!(reply.contains("\"revisions\":[\""), "{reply}");
    let export = |operation: &str, source: &serde_json::Value, env: &[(&str, &str)]| {
        for fields in [serde_json::json!({"object": object}), serde_json::json!({"sql": "SELECT * FROM public.items"})] {
            let mut fields = fields;
            fields["source"] = source.clone();
            compare_export(&cluster, "postgres", operation, fields, true, env);
        }
    };
    for operation in ["native-export-csv", "native-export-jsonl"] {
        export(operation, &jump, &env);
    }
    let ssh = |code: &str| {
        let text = match code {
            "invalid_alias" => "Enter a valid OpenSSH host alias.",
            "client_unavailable" => "The system OpenSSH client or selected configuration is unavailable.",
            _ => "The SSH bastion could not connect to the database endpoint.",
        };
        format!("dataflect-database-driver native-protocol=32\n{{\"ssh_issue\":{{\"code\":\"{code}\"}},\"error\":\"{text}\"}}\n")
    };
    for (alias, code) in [("unknown", "connection_failed"), ("changed", "connection_failed"), ("-jump", "invalid_alias")] {
        assert_eq!(run("verify-profile", serde_json::json!({"ssh_bastion": alias}), serde_json::json!({}), &env), ssh(code), "{alias}");
    }
    assert_eq!(run("query", serde_json::json!({"ssh_bastion": "jump", "port": 1}), serde_json::json!({"sql": "SELECT 1"}), &env), ssh("connection_failed"));
    for (source, env) in [
        (serde_json::json!({"ssh_bastion": "unknown"}), &env[..]),
        (serde_json::json!({"ssh_bastion": "changed"}), &env[..]),
        (serde_json::json!({"ssh_bastion": "-jump"}), &env[..]),
        (serde_json::json!({"ssh_bastion": "jump"}), &[("DATAFLECT_SSH_CONFIG", "relative/config")][..]),
        (serde_json::json!({"ssh_bastion": "jump"}), &[("DATAFLECT_SSH_CONFIG", "/missing/config")][..]),
        (serde_json::json!({"ssh_bastion": "jump", "password": "wrong"}), &env[..]),
        (serde_json::json!({"ssh_bastion": "jump", "host": "localhost"}), &env[..]),
        (serde_json::json!({"ssh_bastion": "jump", "port": 1}), &env[..]),
        (serde_json::json!({"ssh_bastion": "jump", "ca_certificate_pem": cluster.ca("other-ca")}), &env[..]),
    ] {
        let verified = run("verify-profile", source.clone(), serde_json::json!({}), env);
        // Schema replies word connection failures generically (a deliberate difference); SSH failures are exact.
        if verified.contains("ssh_issue") {
            assert_eq!(run("native-schema-names", source.clone(), serde_json::json!({}), env), verified, "{source}");
        }
        run("native-data-snapshot", source.clone(), serde_json::json!({"object": object}), env);
        run("lookup-object", source.clone(), serde_json::json!({"object": bad_name}), env);
        run("query", source.clone(), serde_json::json!({"sql": ""}), env);
        // The reply to an SSH failure differs by operation: a script names the code in its own issue.
        for (operation, fields) in &later {
            run(operation, source.clone(), fields.clone(), env);
        }
        run("native-data-probe", source.clone(), probe.clone(), env);
        for operation in ["native-export-csv", "native-export-jsonl"] {
            export(operation, &source, env);
        }
    }
}

/// Jump hosts before the bastion, which the Go driver never had: the fixture's server is every hop, chained through
/// itself. Each chain reaches the database over verified TLS, a bad host key on the first hop or on the bastion is
/// the bastion's own failure, and no OpenSSH client outlives its run, not even one stuck in a key exchange.
#[test]
fn ssh_jump_chains_reach_the_database() {
    let Some(cluster) = Cluster::start() else { return };
    let Some(bastion) = Bastion::start() else { return };
    let config = bastion.config();
    let env = [("DATAFLECT_SSH_CONFIG", config.as_str())];
    let run = |operation: &str, route: serde_json::Value, fields: serde_json::Value| {
        let mut request = serde_json::json!({"operation": operation, "source": {
            "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": "app",
            "user": "postgres", "password": "secret", "read_only": true, "ca_certificate_pem": cluster.ca("ca"),
        }});
        for (key, value) in route.as_object().unwrap() {
            request["source"][key] = value.clone();
        }
        for (key, value) in fields.as_object().unwrap() {
            request[key] = value.clone();
        }
        let request = request.to_string();
        common::run_timed(&common::rust_driver(), &["--native-protocol=32", operation], request.as_bytes(), true, None, &env).0
    };
    let reply = |operation: &str, route: serde_json::Value, fields: serde_json::Value| {
        let outcome = run(operation, route.clone(), fields);
        assert_eq!(outcome.code, Some(0), "{route}: {}", outcome.stdout);
        outcome.stdout
    };
    let quick = std::time::Duration::from_secs(1);
    for count in 1..=3 {
        let route = serde_json::json!({"ssh_bastion": "jump", "ssh_jumps": vec!["jump"; count]});
        let verified = reply("verify-profile", route.clone(), serde_json::json!({}));
        assert!(verified.contains("profile_verified"), "{route}: {verified}");
        let grid = reply("query", route.clone(), serde_json::json!({"sql": "SELECT 7 AS seven"}));
        assert!(grid.contains("\"grid\"") && grid.contains("seven"), "{route}: {grid}");
        bastion.assert_no_clients(quick, &route.to_string());
    }
    // The failures are the bastion's: the same reply as a bastion alone with the same bad key.
    let failed = reply("verify-profile", serde_json::json!({"ssh_bastion": "unknown"}), serde_json::json!({}));
    assert!(failed.contains(r#""ssh_issue":{"code":"connection_failed"}"#), "{failed}");
    for (jumps, alias) in [
        (vec!["unknown"], "jump"),
        (vec!["changed"], "jump"),
        (vec!["unknown", "jump", "jump"], "jump"),
        (vec!["jump"], "unknown"),
        (vec!["jump"], "changed"),
        (vec!["jump", "jump", "jump"], "changed"),
        (vec!["jump", "changed"], "jump"),
    ] {
        let route = serde_json::json!({"ssh_bastion": alias, "ssh_jumps": jumps});
        assert_eq!(reply("verify-profile", route.clone(), serde_json::json!({})), failed, "{route}");
        assert_eq!(reply("native-schema-names", route.clone(), serde_json::json!({})), failed, "{route}");
        bastion.assert_no_clients(quick, &route.to_string());
    }
    // A hop that never finishes its key exchange: the driver gives up after its connect timeout and takes the
    // whole chain down with it, where the inner client would otherwise linger for its own timeouts.
    for jumps in [vec!["stall"], vec!["jump", "stall"]] {
        let route = serde_json::json!({"ssh_bastion": "jump", "ssh_jumps": jumps});
        let stalled = reply("verify-profile", route.clone(), serde_json::json!({}));
        assert!(!stalled.contains("profile_verified"), "{route}: {stalled}");
        bastion.assert_no_clients(quick, &route.to_string());
    }
    // The app stops a driver by killing its process group: a chain in its own group goes with it, in a running
    // query or stuck in a key exchange.
    #[cfg(unix)]
    for (jumps, sql) in [(vec!["jump", "jump"], "SELECT pg_sleep(30)"), (vec!["jump", "stall"], "SELECT 1")] {
        let route = serde_json::json!({"ssh_bastion": "jump", "ssh_jumps": jumps});
        let request = serde_json::json!({"operation": "query", "sql": sql, "source": {
            "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": "app", "user": "postgres", "password": "secret",
            "read_only": true, "ca_certificate_pem": cluster.ca("ca"), "ssh_bastion": "jump", "ssh_jumps": route["ssh_jumps"],
        }});
        let hops = route["ssh_jumps"].as_array().unwrap().len() + 1;
        common::run_group_killed(&["--native-protocol=32", "query"], request.to_string().as_bytes(), &env, || bastion.clients().len() >= hops, quick);
        bastion.assert_no_clients(quick, &format!("{route} after the driver's group was killed"));
    }
    let invalid = r#""ssh_issue":{"code":"invalid_alias"}"#;
    for route in [
        serde_json::json!({"ssh_jumps": ["jump"]}),
        serde_json::json!({"ssh_bastion": "jump", "ssh_jumps": [""]}),
        serde_json::json!({"ssh_bastion": "jump", "ssh_jumps": ["-jump"]}),
        serde_json::json!({"ssh_bastion": "jump", "ssh_jumps": ["jump", "jump", "jump", "jump"]}),
    ] {
        let refused = reply("verify-profile", route.clone(), serde_json::json!({}));
        assert!(refused.contains(invalid), "{route}: {refused}");
    }
    // Where a bastion is refused, jump hosts are too: a backup ends as it ends for a bastion, with only the banner.
    let backup = |route: serde_json::Value| run("native-postgres-backup", route, serde_json::json!({}));
    let refused = backup(serde_json::json!({"ssh_bastion": "jump"}));
    assert!(refused.code != Some(0) && refused.raw == common::BANNER.as_bytes(), "{refused:?}");
    for route in [serde_json::json!({"ssh_jumps": ["jump"]}), serde_json::json!({"ssh_bastion": "jump", "ssh_jumps": ["jump"]})] {
        assert_eq!(backup(route.clone()), refused, "{route}");
    }
    bastion.assert_no_clients(quick, "the end");
}

/// In-app host key approval (stage 2): unknown and changed keys on any hop are told apart from every other failure,
/// and a key written to the app's own file lets the same routes reach the database. See

/// SSH password sign-in (stage 1 of `docs/design/2026-12-21-ssh-parola-2fa.md`) against real servers that take
/// passwords: a Linux container with a password-only server (`pw`), a keyboard-interactive one (`kbd`) and one that
/// asks for a one-time code after the password (`otp`), chained with the local key-only fixture (`jump`). Each hop
/// gets only its own password; a wrong one ends at once with one failed attempt on the server and no client left; a
/// code question ends as `ssh_interactive_required`; a hop with a password whose key the server takes never prompts.
#[test]
fn ssh_password_hops_sign_in() {
    use common::{SSH_KBD_USER, SSH_OTP_USER, SSH_PASSWORD_USER};
    let Some(cluster) = Cluster::start() else { return };
    let Some(local) = Bastion::start_without_penalties() else { return };
    let Some(server) = common::PasswordServer::start(&local, &[cluster.port, local.port()]) else { return };
    let config = server.config();
    let env = [("DATAFLECT_SSH_CONFIG", config.as_str())];
    let run = |route: &serde_json::Value| {
        let mut request = serde_json::json!({"operation": "verify-profile", "source": {
            "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": "app",
            "user": "postgres", "password": "secret", "read_only": true, "ca_certificate_pem": cluster.ca("ca"),
        }});
        for (key, value) in route.as_object().unwrap() {
            request["source"][key] = value.clone();
        }
        let (outcome, elapsed) =
            common::run_timed(&common::rust_driver(), &["--native-protocol=32", "verify-profile"], request.to_string().as_bytes(), true, None, &env);
        assert_eq!(outcome.code, Some(0), "{route}: {}", outcome.stdout);
        (outcome.stdout, elapsed)
    };
    let quick = std::time::Duration::from_secs(1);
    let auth = |entries: &[(usize, &str, &str)]| {
        entries.iter().map(|(hop, alias, password)| serde_json::json!({"hop": hop, "alias": alias, "password": password})).collect::<Vec<_>>()
    };
    let verified = |route: serde_json::Value| {
        let (reply, _) = run(&route);
        assert!(reply.contains("profile_verified"), "{route}: {reply}");
        server.assert_no_clients(quick, &route.to_string());
    };
    // The password method, keyboard-interactive's `Password:`, and both chained with the key-only fixture either way.
    verified(serde_json::json!({"ssh_bastion": "pw", "ssh_auth": auth(&[(0, "pw", SSH_PASSWORD_USER.1)])}));
    verified(serde_json::json!({"ssh_bastion": "kbd", "ssh_auth": auth(&[(0, "kbd", SSH_KBD_USER.1)])}));
    verified(serde_json::json!({"ssh_bastion": "jump", "ssh_jumps": ["pw"], "ssh_auth": auth(&[(0, "pw", SSH_PASSWORD_USER.1)])}));
    verified(serde_json::json!({"ssh_bastion": "pw", "ssh_jumps": ["jump"], "ssh_auth": auth(&[(1, "pw", SSH_PASSWORD_USER.1)])}));
    // Two password hops with different passwords and a key hop between them: each hop gets its own.
    verified(serde_json::json!({"ssh_bastion": "kbd", "ssh_jumps": ["pw", "jump"],
        "ssh_auth": auth(&[(0, "pw", SSH_PASSWORD_USER.1), (2, "kbd", SSH_KBD_USER.1)])}));
    assert_eq!((server.failures("pw"), server.failures("kbd")), (0, 0), "no hop was ever sent another hop's password");
    // A password on a hop whose key the server takes: public keys come first, so it is never asked for.
    let before = local.accepted();
    verified(serde_json::json!({"ssh_bastion": "jump", "ssh_auth": auth(&[(0, "jump", "never-used")])}));
    assert_eq!(local.accepted(), before + 1);
    // A wrong password: one attempt reaches the server, the second prompt is never answered, the chain ends at once.
    let rejected = |route: serde_json::Value, name: &str, hop: usize| {
        let failures = server.failures(name);
        let (reply, elapsed) = run(&route);
        let issue = format!(r#""ssh_issue":{{"code":"ssh_auth_rejected","hop":{hop}}}"#);
        assert!(reply.contains(&issue) && reply.contains("The SSH server did not accept the password."), "{route}: {reply}");
        assert!(elapsed < std::time::Duration::from_secs(8), "{route}: {elapsed:?}");
        server.assert_no_clients(quick, &route.to_string());
        // The server may log the failure a moment after the client is gone.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while server.failures(name) == failures && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(server.failures(name), failures + 1, "{route}: exactly one failed attempt on {name}");
    };
    rejected(serde_json::json!({"ssh_bastion": "pw", "ssh_auth": auth(&[(0, "pw", "wrong-password")])}), "pw", 0);
    rejected(serde_json::json!({"ssh_bastion": "kbd", "ssh_auth": auth(&[(0, "kbd", "wrong-password")])}), "kbd", 0);
    rejected(serde_json::json!({"ssh_bastion": "jump", "ssh_jumps": ["pw"], "ssh_auth": auth(&[(0, "pw", SSH_KBD_USER.1)])}), "pw", 0);
    // The container reaches the host only through its forwarded ports, so `kbd` after `pw` goes by way of `jump`.
    rejected(
        serde_json::json!({"ssh_bastion": "kbd", "ssh_jumps": ["pw", "jump"],
        "ssh_auth": auth(&[(0, "pw", SSH_PASSWORD_USER.1), (2, "kbd", SSH_PASSWORD_USER.1)])}),
        "kbd",
        2,
    );
    // A one-time code after the password: the code question is never answered and the chain ends.
    for route in [
        serde_json::json!({"ssh_bastion": "otp", "ssh_auth": auth(&[(0, "otp", SSH_OTP_USER.1)])}),
        serde_json::json!({"ssh_bastion": "otp", "ssh_jumps": ["jump"], "ssh_auth": auth(&[(1, "otp", SSH_OTP_USER.1)])}),
    ] {
        let hop = route["ssh_jumps"].as_array().map_or(0, Vec::len);
        let (reply, elapsed) = run(&route);
        let issue = format!(r#""ssh_issue":{{"code":"ssh_interactive_required","hop":{hop}}}"#);
        assert!(reply.contains(&issue), "{route}: {reply}");
        assert!(elapsed < std::time::Duration::from_secs(8), "{route}: {elapsed:?}");
        server.assert_no_clients(quick, &route.to_string());
    }
    assert_eq!(server.accepted("otp"), 0);
    // Without `ssh_auth` a password server stays closed: batch mode, public keys only, no prompt at all.
    let failures = server.failures("pw");
    let (reply, _) = run(&serde_json::json!({"ssh_bastion": "pw"}));
    assert!(reply.contains(r#""ssh_issue":{"code":"connection_failed"}"#), "{reply}");
    assert_eq!(server.failures("pw"), failures);
    // Requests the route does not support.
    for route in [
        serde_json::json!({"ssh_auth": auth(&[(0, "pw", "x")])}),
        serde_json::json!({"ssh_bastion": "pw", "ssh_auth": auth(&[(1, "pw", "x")])}),
        serde_json::json!({"ssh_bastion": "pw", "ssh_auth": auth(&[(0, "kbd", "x")])}),
    ] {
        let (reply, _) = run(&route);
        assert!(reply.contains(r#""ssh_issue":{"code":"invalid_alias"}"#), "{route}: {reply}");
    }
    // The app stops a driver by killing its process group: a password sign-in's chain, in a group of its own even
    // through a bastion alone, goes with it.
    #[cfg(unix)]
    {
        let request = serde_json::json!({"operation": "query", "sql": "SELECT pg_sleep(30)", "source": {
            "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": "app", "user": "postgres", "password": "secret",
            "read_only": true, "ca_certificate_pem": cluster.ca("ca"), "ssh_bastion": "pw", "ssh_auth": auth(&[(0, "pw", SSH_PASSWORD_USER.1)]),
        }});
        common::run_group_killed(&["--native-protocol=32", "query"], request.to_string().as_bytes(), &env, || !server.clients().is_empty(), quick);
        server.assert_no_clients(quick, "after the driver's group was killed");
    }
    server.assert_no_clients(quick, "the end");
}

/// SSH masters and server questions (stage 2 of `docs/design/2026-12-21-ssh-parola-2fa.md`) against the container's
/// `code` server, which asks only for a fixed one-time code. A master start reports the question, sanitized and with
/// its digest, and leaves nothing running; started again with the answer it signs in once, and runs after that go
/// through the master without the server being asked again; a wrong code is refused after one attempt; a code on a
/// jump and on the target are asked one at a time, the jump never again; stop closes the masters and a sweep
/// removes what a killed app left.
#[cfg(unix)]
#[test]
fn ssh_masters_answer_server_questions() {
    use common::{SSH_CODE, SSH_CODE_QUESTION, SSH_CODE_USER};
    let Some(cluster) = Cluster::start() else { return };
    let Some(local) = Bastion::start_without_penalties() else { return };
    let Some(server) = common::PasswordServer::start(&local, &[cluster.port, local.port()]) else { return };
    let config = server.config();
    let env = [("DATAFLECT_SSH_CONFIG", config.as_str())];
    // The app's directory: short, as the sockets must fit `sun_path`, and owner-only.
    let dir = tempfile::Builder::new().prefix("dfm").tempdir_in("/tmp").unwrap();
    std::fs::set_permissions(dir.path(), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
    let dir_text = dir.path().to_str().unwrap().to_owned();
    let line = |operation: &str, request: serde_json::Value| {
        let (outcome, elapsed) =
            common::run_timed(&common::rust_driver(), &["--native-protocol=32", operation], request.to_string().as_bytes(), true, None, &env);
        assert_eq!(outcome.code, Some(0), "{request}: {}", outcome.stdout);
        let reply = outcome.stdout.strip_prefix(common::BANNER).unwrap_or_else(|| panic!("{}", outcome.stdout));
        (serde_json::from_str::<serde_json::Value>(reply).unwrap_or_else(|_| panic!("{reply}")), elapsed)
    };
    let source = |route: &serde_json::Value| {
        let mut source = serde_json::json!({
            "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": "app",
            "user": "postgres", "password": "secret", "read_only": true, "ca_certificate_pem": cluster.ca("ca"),
        });
        for (key, value) in route.as_object().unwrap() {
            source[key] = value.clone();
        }
        source
    };
    let master = |operation: &str, route: &serde_json::Value, input: serde_json::Value| {
        let mut input = input;
        input["dir"] = serde_json::json!(dir_text);
        line(operation, serde_json::json!({"operation": operation, "source": source(route), "ssh_master": input})).0
    };
    // Whatever a failed assertion leaves running goes with the directory's sweep.
    struct Sweep<'a>(&'a dyn Fn());
    impl Drop for Sweep<'_> {
        fn drop(&mut self) {
            (self.0)();
        }
    }
    let sweep = || line("ssh-master-sweep", serde_json::json!({"operation": "ssh-master-sweep", "ssh_master": {"dir": dir_text}})).0;
    let _guard = Sweep(&|| {
        sweep();
    });
    let query = |route: &serde_json::Value, id: &str| {
        let mut route = route.clone();
        route["ssh_master"] = serde_json::json!({"dir": dir_text, "id": id});
        line("query", serde_json::json!({"operation": "query", "sql": "SELECT 7 AS seven", "source": source(&route)})).0
    };
    let quick = std::time::Duration::from_secs(1);
    let id_of = |reply: &serde_json::Value| reply["ssh_master"]["id"].as_str().unwrap_or_else(|| panic!("{reply}")).to_owned();
    // The question as the app gets it: the hop, the client's own `user@host`, the server's text and its digest.
    let asked = |reply: &serde_json::Value, hop: usize| {
        assert_eq!(reply["ssh_issue"], serde_json::json!({"code": "ssh_interactive_required", "hop": hop}), "{reply}");
        let question = &reply["ssh_question"];
        assert_eq!(question["hop"], hop, "{reply}");
        assert_eq!(question["client"], format!("{}@127.0.0.1", SSH_CODE_USER.0), "{reply}");
        assert_eq!(question["server_text"], SSH_CODE_QUESTION, "{reply}");
        assert_eq!(reply["ssh_master"]["live"], false, "{reply}");
        question["digest"].as_str().unwrap().to_owned()
    };
    let answer = |hop: usize, digest: &str, code: &str| serde_json::json!([{"hop": hop, "prompt_digest": digest, "answer": code}]);

    // A code on the target: asked, nothing left running and nothing signed in.
    let target = serde_json::json!({"ssh_bastion": "code"});
    let interactive = serde_json::json!([{"hop": 0, "alias": "code"}]);
    let (first, elapsed) = {
        let started = std::time::Instant::now();
        (master("ssh-master-start", &target, serde_json::json!({"interactive": interactive})), started.elapsed())
    };
    let digest = asked(&first, 0);
    let id = id_of(&first);
    assert!(elapsed < std::time::Duration::from_secs(8), "{elapsed:?}");
    server.assert_no_clients(quick, "after the question");
    assert_eq!(server.accepted("code"), 0);
    // Answered: one sign-in, then queries through the master without the server asking again.
    let started = master("ssh-master-start", &target, serde_json::json!({"id": id, "interactive": interactive, "answers": answer(0, &digest, SSH_CODE)}));
    assert_eq!(started, serde_json::json!({"ssh_master": {"id": id, "live": true}}));
    assert_eq!(server.accepted("code"), 1);
    let failures = server.failures("code");
    for _ in 0..2 {
        let grid = query(&target, &id);
        assert!(grid["grid"].to_string().contains("seven"), "{grid}");
    }
    assert_eq!((server.accepted("code"), server.failures("code")), (1, failures), "the master was reused, the server never asked again");
    assert_eq!(master("ssh-master-check", &target, serde_json::json!({"id": id})), serde_json::json!({"ssh_master": {"id": id, "live": true}}));
    // A start again finds the master running and asks nothing.
    assert_eq!(master("ssh-master-start", &target, serde_json::json!({"id": id, "interactive": interactive})), started);
    assert_eq!(server.accepted("code"), 1);
    // Another route never finds this route's master.
    let other = query(&serde_json::json!({"ssh_bastion": "jump"}), &id);
    assert_eq!(other["ssh_issue"], serde_json::json!({"code": "ssh_master_unavailable"}), "{other}");
    // Stop closes it: no client left, and runs through it are told it is gone.
    assert_eq!(master("ssh-master-stop", &target, serde_json::json!({"id": id})), serde_json::json!({"ssh_master": {"id": id, "live": false}}));
    server.assert_no_clients(quick, "after stop");
    assert_eq!(master("ssh-master-check", &target, serde_json::json!({"id": id})), serde_json::json!({"ssh_master": {"id": id, "live": false}}));
    let gone = query(&target, &id);
    assert_eq!(gone["ssh_issue"], serde_json::json!({"code": "ssh_master_unavailable"}), "{gone}");
    assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none(), "the sockets go with their masters");

    // A wrong code: refused after one attempt on the server, nothing left running.
    let first = master("ssh-master-start", &target, serde_json::json!({"interactive": interactive}));
    let (digest, id) = (asked(&first, 0), id_of(&first));
    let failures = server.failures("code");
    let wrong = master("ssh-master-start", &target, serde_json::json!({"id": id, "interactive": interactive, "answers": answer(0, &digest, "135791")}));
    assert_eq!(wrong["ssh_issue"], serde_json::json!({"code": "ssh_auth_rejected", "hop": 0}), "{wrong}");
    assert!(wrong.get("ssh_question").is_none(), "{wrong}");
    server.assert_no_clients(quick, "after a wrong code");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while server.failures("code") == failures && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(server.failures("code"), failures + 1, "exactly one failed attempt");
    // An answer for another question is never sent: the question is asked again.
    let stale = master("ssh-master-start", &target, serde_json::json!({"id": id, "interactive": interactive, "answers": answer(0, &"0".repeat(64), SSH_CODE)}));
    assert_eq!(asked(&stale, 0), digest);
    server.assert_no_clients(quick, "after an answer for another question");

    // A password and then a code on one hop (`otp`): the password goes out from `ssh_auth` as in stage 1, the code
    // question comes back to the app.
    let otp = serde_json::json!({"ssh_bastion": "otp", "ssh_auth": [{"hop": 0, "alias": "otp", "password": common::SSH_OTP_USER.1}]});
    let asked_otp = master("ssh-master-start", &otp, serde_json::json!({"interactive": [{"hop": 0, "alias": "otp"}]}));
    assert_eq!(asked_otp["ssh_issue"], serde_json::json!({"code": "ssh_interactive_required", "hop": 0}), "{asked_otp}");
    assert_eq!(asked_otp["ssh_question"]["client"], format!("{}@127.0.0.1", common::SSH_OTP_USER.0), "{asked_otp}");
    assert_eq!(asked_otp["ssh_question"]["server_text"], "Verification code:", "{asked_otp}");
    server.assert_no_clients(quick, "after the code question of a password hop");
    assert_eq!(server.failures("otp"), 0, "the password was right; the code was never answered");

    // A code on a jump before a key-only target, and on both a jump and the target: asked one hop at a time, and the
    // jump's master is kept while the target's question is answered.
    let jump = serde_json::json!({"ssh_bastion": "jump", "ssh_jumps": ["code"]});
    let first = master("ssh-master-start", &jump, serde_json::json!({"interactive": interactive}));
    let (digest, id) = (asked(&first, 0), id_of(&first));
    let started = master("ssh-master-start", &jump, serde_json::json!({"id": id, "interactive": interactive, "answers": answer(0, &digest, SSH_CODE)}));
    assert_eq!(started["ssh_master"]["live"], true, "{started}");
    let accepted = server.accepted("code");
    for _ in 0..2 {
        let grid = query(&jump, &id);
        assert!(grid["grid"].to_string().contains("seven"), "{grid}");
    }
    assert_eq!(server.accepted("code"), accepted);
    assert_eq!(master("ssh-master-stop", &jump, serde_json::json!({"id": id}))["ssh_master"]["live"], false);
    server.assert_no_clients(quick, "after stopping the jump's masters");
    // The container reaches the host only through its forwarded ports, so the target `code` after the jump `code`
    // goes by way of the local `jump`.
    let both = serde_json::json!({"ssh_bastion": "code", "ssh_jumps": ["code", "jump"]});
    let interactive = serde_json::json!([{"hop": 0, "alias": "code"}, {"hop": 2, "alias": "code"}]);
    let first = master("ssh-master-start", &both, serde_json::json!({"interactive": interactive}));
    let (jump_digest, id) = (asked(&first, 0), id_of(&first));
    let second = master("ssh-master-start", &both, serde_json::json!({"id": id, "interactive": interactive, "answers": answer(0, &jump_digest, SSH_CODE)}));
    let target_digest = asked(&second, 2);
    assert_ne!(target_digest, jump_digest, "the digest names the hop");
    let accepted = server.accepted("code");
    let started = master("ssh-master-start", &both, serde_json::json!({"id": id, "interactive": interactive, "answers": answer(2, &target_digest, SSH_CODE)}));
    assert_eq!(started, serde_json::json!({"ssh_master": {"id": id, "live": true}}));
    assert_eq!(server.accepted("code"), accepted + 1, "only the target signed in again; the jump's master was kept");
    let grid = query(&both, &id);
    assert!(grid["grid"].to_string().contains("seven"), "{grid}");

    // A sweep at app start: it closes masters a killed app left running and removes a stale socket.
    let stale_socket = dir.path().join(format!("{}-3", "f".repeat(24)));
    drop(std::os::unix::net::UnixListener::bind(&stale_socket).unwrap());
    let swept = sweep();
    assert_eq!(swept, serde_json::json!({"ssh_master": {"swept": 4}}), "three masters and the stale socket");
    server.assert_no_clients(quick, "after the sweep");
    assert!(std::fs::read_dir(dir.path()).unwrap().next().is_none());
    assert_eq!(query(&both, &id)["ssh_issue"], serde_json::json!({"code": "ssh_master_unavailable"}));
}

/// [`common::check_host_key_approval`].
#[test]
fn ssh_host_keys_can_be_approved_in_the_app() {
    common::check_report_mode();
    let Some(cluster) = Cluster::start() else { return };
    let Some(bastion) = Bastion::start_without_penalties() else { return };
    let run = |operation: &str, route: serde_json::Value, fields: serde_json::Value, env: &[(&str, &str)]| {
        let mut request = serde_json::json!({"operation": operation, "source": {
            "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": "app",
            "user": "postgres", "password": "secret", "read_only": true, "ca_certificate_pem": cluster.ca("ca"),
        }});
        for (key, value) in fields.as_object().unwrap() {
            request[key] = value.clone();
        }
        for (key, value) in route.as_object().unwrap() {
            request["source"][key] = value.clone();
        }
        common::run_timed(&common::rust_driver(), &["--native-protocol=32", operation], request.to_string().as_bytes(), true, None, env).0
    };
    let object = serde_json::json!({"schema": "public", "name": "items", "kind": "table"});
    let probes = [
        ("query", serde_json::json!({"sql": "SELECT 1"})),
        ("native-schema-names", serde_json::json!({})),
        ("native-query-script", serde_json::json!({"sql": "SELECT 1", "sql_script": [{"start": 0, "end": 8}]})),
        ("native-data-snapshot", serde_json::json!({"object": object})),
        ("native-export-csv", serde_json::json!({"sql": "SELECT 1"})),
    ];
    common::check_host_key_approval(&bastion, &run, "profile_verified", &probes);
}

#[test]
fn sigterm_cancels_a_query_through_a_bastion_as_in_go() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start() else { return };
    let Some(bastion) = Bastion::start() else { return };
    let go = common::reference();
    let config = bastion.config();
    let env = [("DATAFLECT_SSH_CONFIG", config.as_str())];
    let request = serde_json::json!({"operation": "query", "source": {
        "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": "app", "ssh_bastion": "jump",
        "user": "postgres", "password": "secret", "read_only": true, "ca_certificate_pem": cluster.ca("ca"),
    }, "sql": "SELECT pg_sleep(30)"})
    .to_string();
    let args = ["--native-protocol=32", "query"];
    let delay = Some(std::time::Duration::from_millis(2000));
    let (want, go_time) = common::run_timed(&go, &args, request.as_bytes(), false, delay, &env);
    let (have, rust_time) = common::run_timed(&common::rust_driver(), &args, request.as_bytes(), true, delay, &env);
    assert_eq!(have, want);
    assert_eq!(want.stdout, issue("cancelled"));
    let go_time = common::go_time(go_time, delay);
    assert!(rust_time.abs_diff(go_time) < std::time::Duration::from_millis(1500), "Go took {go_time:?}, Rust {rust_time:?}");
    // Both reached the server through a second forwarding to stop the statement, each waiting for the server to
    // take the request before closing the forwarding.
    let log = cluster.log();
    assert_eq!(log.matches("canceling statement due to user request").count(), 2, "{log}");
    // No forwarding outlives the driver.
    std::thread::sleep(std::time::Duration::from_millis(300));
    let leftover = Command::new("pgrep").args(["-f", &format!("-F {config}")]).output().unwrap();
    assert!(leftover.stdout.is_empty(), "{}", String::from_utf8_lossy(&leftover.stdout));
}

const STRUCTURE_FIXTURE: &[&str] = &[
    "CREATE ROLE reader LOGIN PASSWORD 'secret'",
    "CREATE SCHEMA shop",
    "CREATE SCHEMA closed",
    "GRANT USAGE ON SCHEMA shop TO reader",
    "CREATE TABLE shop.customers (tenant int, id int GENERATED ALWAYS AS IDENTITY, email text UNIQUE, \
     note text DEFAULT 'é<&>' || repeat('x', 5000), score int CHECK (score > 0), double_score int GENERATED ALWAYS AS (score * 2) STORED, \
     during tstzrange, PRIMARY KEY (tenant, id), EXCLUDE USING gist (during WITH &&))",
    "CREATE INDEX customers_note ON shop.customers (lower(note) DESC NULLS LAST) INCLUDE (email) WHERE score > 10",
    "CREATE TABLE shop.orders (id int PRIMARY KEY, tenant int, customer int, parent int REFERENCES shop.orders ON DELETE CASCADE, \
     FOREIGN KEY (tenant, customer) REFERENCES shop.customers (tenant, id) MATCH FULL ON UPDATE SET NULL)",
    "CREATE TABLE closed.audit (id int PRIMARY KEY, order_id int REFERENCES shop.orders)",
    "CREATE VIEW shop.recent AS SELECT id, tenant FROM shop.orders WHERE id > 10",
    "CREATE MATERIALIZED VIEW shop.totals AS SELECT tenant, count(*) AS n FROM shop.orders GROUP BY tenant",
    "CREATE UNIQUE INDEX totals_tenant ON shop.totals (tenant)",
    "GRANT SELECT ON shop.customers, shop.orders, shop.recent TO reader",
];

#[test]
fn relation_structures_and_relationships_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start() else { return };
    for sql in STRUCTURE_FIXTURE {
        cluster.psql_in("app", sql);
    }
    cluster.psql_in("app", &format!("ALTER TABLE shop.customers ADD COLUMN memo text DEFAULT 'é{}'", "x".repeat(5000)));
    let wide: Vec<String> = (0..250).map(|index| format!("c{index} int CHECK (c{index} <> {index})")).collect();
    cluster.psql_in("app", &format!("CREATE TABLE shop.wide (id int PRIMARY KEY, {})", wide.join(", ")));
    let hub: Vec<String> = (0..120)
        .map(|index| {
            format!(
                "CREATE TABLE shop.spoke{index} (id int PRIMARY KEY, a int, b int, c int, d int, e int, f int, g int, h int, i int, \
        FOREIGN KEY (a, b, c, d, e, f, g, h, i) REFERENCES shop.hub)"
            )
        })
        .collect();
    cluster.psql_in("app", "CREATE TABLE shop.hub (a int, b int, c int, d int, e int, f int, g int, h int, i int, PRIMARY KEY (a, b, c, d, e, f, g, h, i))");
    for statement in hub {
        cluster.psql_in("app", &statement);
    }
    let run = |user: &str, operation: &str, schema: &str, name: &str, kind: &str| {
        let object = serde_json::json!({"schema": schema, "name": name, "kind": kind});
        compare(&cluster, user, "app", operation, serde_json::json!({"object": object})).unwrap()
    };
    // Long defaults fill a section's 256 KiB before its 200 rows.
    let heavy: Vec<String> = (0..80).map(|index| format!("c{index} text DEFAULT '{}'", "y".repeat(5000))).collect();
    cluster.psql_in("app", &format!("CREATE TABLE shop.heavy ({})", heavy.join(", ")));
    let heavy = run("postgres", "relation-structure", "shop", "heavy", "table");
    assert!(heavy.contains("\"columns_truncated\":true") && heavy.matches("\"name\":\"c").count() < 80, "{}", heavy.len());
    let customers = run("postgres", "relation-structure", "shop", "customers", "table");
    assert!(customers.contains("\"structure\"") && customers.contains("Exclusion") && customers.contains("\"truncated\":true"), "{customers}");
    let orders = run("postgres", "object-relationships", "shop", "orders", "table");
    assert!(orders.contains("\"snapshot\"") && orders.contains("CASCADE") && orders.contains("closed"), "{orders}");
    for (user, schema, name, kind) in [
        ("postgres", "shop", "orders", "table"),
        ("postgres", "shop", "recent", "view"),
        ("postgres", "shop", "totals", "materialized view"),
        ("postgres", "shop", "wide", "table"),
        ("postgres", "shop", "hub", "table"),
        ("postgres", "shop", "orders", "view"),
        ("postgres", "shop", "missing", "table"),
        ("postgres", "shop", "", "table"),
        ("reader", "shop", "orders", "table"),
        ("reader", "shop", "customers", "table"),
        ("reader", "closed", "audit", "table"),
    ] {
        run(user, "relation-structure", schema, name, kind);
        run(user, "object-relationships", schema, name, kind);
    }
    // Requests the Rust driver does not take still get the Go answer.
    let object = serde_json::json!({"schema": "shop", "name": "orders", "kind": "table"});
    compare_delegated(&cluster, "relation-structure", serde_json::json!({"object": object, "sql": "x"}));
}

/// The client backends of `postgres` in `app` other than the asking one, as the activity views count them.
fn client_sessions(cluster: &Cluster) -> usize {
    let output = Command::new(cluster.bin.join("psql"))
        .env("PGPASSWORD", "secret")
        .args(["-X", "-A", "-t", "-h"])
        .arg(cluster.dir.path())
        .args(["-p", &cluster.port.to_string(), "-U", "postgres", "-d", "app", "-c"])
        .arg(
            "SELECT count(*) FROM pg_stat_activity WHERE datname = 'app' AND usename = 'postgres' \
             AND backend_type = 'client backend' AND pid <> pg_backend_pid()",
        )
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).trim().parse().unwrap()
}

#[test]
fn session_activity_matches_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start() else { return };
    let go = common::reference();
    cluster.psql_in("app", "CREATE TABLE t (id int)");
    let psql = |sql: &str| {
        Command::new(cluster.bin.join("psql"))
            .env("PGPASSWORD", "secret")
            .args(["-X", "-q", "-h"])
            .arg(cluster.dir.path())
            .args(["-p", &cluster.port.to_string(), "-U", "postgres", "-d", "app", "-c", sql])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut holder = psql("BEGIN; LOCK TABLE t; SELECT pg_sleep(60)");
    std::thread::sleep(std::time::Duration::from_millis(300));
    let mut waiter = psql("SELECT * FROM t");
    let mut sleeper = psql("SELECT pg_sleep(60)");
    // Wait until the three sessions are there and the second waits on the lock.
    for _ in 0..100 {
        if client_sessions(&cluster) == 3 {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    // Session ages tick between the two runs, so the age column is compared as present or not.
    let masked = |stdout: &str| {
        let body = stdout.split_once('\n').unwrap().1;
        let mut reply: serde_json::Value = serde_json::from_str(body).unwrap();
        if let Some(rows) = reply["grid"]["rows"].as_array_mut() {
            for row in rows {
                row[2] = serde_json::Value::Bool(!row[2].is_null());
            }
        }
        reply
    };
    for operation in ["native-postgres-session-activity", "session-activity"] {
        let request = serde_json::json!({"operation": operation, "source": {
            "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": "app",
            "user": "postgres", "password": "secret", "read_only": true, "ca_certificate_pem": cluster.ca("ca"),
        }})
        .to_string();
        let args = ["--native-protocol=32", operation];
        let want = common::run_timed(&go, &args, request.as_bytes(), false, None, &[]).0;
        // The Go driver's own session must be gone before the Rust driver looks.
        for _ in 0..100 {
            if client_sessions(&cluster) == 3 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        let have = common::run_timed(&common::rust_driver(), &args, request.as_bytes(), true, None, &[]).0;
        assert_eq!(have.code, want.code);
        assert_eq!(masked(&have.stdout), masked(&want.stdout), "{}", want.stdout);
        if operation == "native-postgres-session-activity" {
            assert!(want.stdout.contains("Lock: relation") && want.stdout.contains("Blocking sessions"), "{}", want.stdout);
        }
    }
    for child in [&mut holder, &mut waiter, &mut sleeper] {
        let _ = child.kill();
        let _ = child.wait();
    }
    // A failure is a native read issue in both.
    let object = serde_json::json!({"source": {"port": 1}});
    compare(&cluster, "postgres", "app", "native-postgres-session-activity", object).unwrap();
}

#[test]
fn query_diagnoses_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start() else { return };
    for sql in [
        "CREATE ROLE reader LOGIN PASSWORD 'secret'",
        "CREATE TABLE public.orders (id int, \"Ünlü\" text)",
        "CREATE ROLE oldstrings LOGIN PASSWORD 'secret'",
        "ALTER ROLE oldstrings SET standard_conforming_strings = off",
        "CREATE SCHEMA closed",
        "CREATE TABLE closed.secret (id int)",
    ] {
        cluster.psql_in("app", sql);
    }
    let run = |user: &str, sql: &str| compare(&cluster, user, "app", "diagnose-query", serde_json::json!({"sql": sql})).unwrap();
    assert!(run("postgres", "SELECT id FROM orders").contains("\"kind\":\"valid\""));
    assert!(run("postgres", "SELECT nope FROM orders").contains("\"kind\":\"unknown_column\",\"position\":7"));
    // Positions are UTF-8 byte offsets in the editor's text, `{{name}}` included.
    let named = "SELECT * FROM orders WHERE id = {{id}} AND nope = {{name_with_length}}";
    let reply = run("postgres", named);
    assert!(reply.contains(&format!("\"position\":{}", named.find("nope").unwrap())), "{reply}");
    assert!(run("postgres", "SELECT 'é' AS a, nope FROM orders").contains("\"position\":18"));
    assert!(run("postgres", "SELECT * FROM orders WHERE {{x}} IS NULL").contains("indeterminate_parameter"));
    assert!(run("postgres", "SELECT 'open").contains("\"kind\":\"syntax\"}"));
    assert!(run("postgres", "DELETE FROM orders").contains("unsupported"));
    let long = format!("SELECT {}", "x".repeat(128 * 1024));
    for sql in [
        "SELECT \"Ünlü\", nope FROM orders",
        "SELECT 'é' AS a, nope FROM orders",
        "SELECT * FROM missing",
        "SELECT * FROM orders WHERE id = {{id}} AND nope = {{name_with_length}}",
        "SELECT {{a}}, {{b}}, missing_col FROM orders",
        "SELECT * FROM orders WHERE {{x}} IS NULL",
        "SELECT * FROM orders WHERE id = {{id}}",
        "SELECT * FROM orders WHERE id = {{id}} AND {{id}} > 0",
        "SELECT {{only}}",
        "SELECT * FORM orders",
        "SELECT (",
        "SELECT 1 /* open",
        "SELECT 'open",
        "SELECT $q$ open",
        "SELECT E'open",
        "SELECT {{a}}, 'open",
        "SELECT {{a}}, $1",
        "SELECT {{1a}}",
        "SELECT $1",
        "DELETE FROM orders",
        "SHOW search_path",
        "VALUES (1)",
        "SELECT 1; SELECT 2",
        "SELECT * FROM orders FOR SHARE",
        "SELECT pg_sleep(1) INTO x",
        "WITH w AS (SELECT 1) SELECT * FROM w",
        "SELECT nosuchfunction(1)",
        "SELECT 1/0",
        "   ",
        "",
        long.as_str(),
        "SELECT '\u{0}'",
        "SELECT * FROM closed.secret",
    ] {
        run("postgres", sql);
        run("reader", sql);
    }
    // Both drivers ask for standard_conforming_strings at startup, so a role that turns it off is still diagnosed.
    assert!(run("oldstrings", "SELECT nope FROM orders").contains("unknown_column"));
    // Failures before and after connecting, and text checked before the connection settings are.
    for (source, sql) in [
        (serde_json::json!({"port": 1}), "SELECT 1"),
        (serde_json::json!({"password": "wrong"}), "SELECT 1"),
        (serde_json::json!({"host": "", "port": 1}), "SELECT 'open"),
        (serde_json::json!({"host": "", "port": 1}), "SELECT 1"),
        (serde_json::json!({"ca_certificate_pem": "nope"}), "SELECT 1"),
    ] {
        compare(&cluster, "postgres", "app", "diagnose-query", serde_json::json!({"source": source, "sql": sql})).unwrap();
    }
    // Requests the Go driver decodes strictly, or with other fields, go to the Go build.
    let source = serde_json::json!({
        "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": "app",
        "user": "postgres", "password": "secret", "read_only": true, "ca_certificate_pem": cluster.ca("ca"),
    });
    let go = common::reference();
    let args = ["--native-protocol=32", "diagnose-query"];
    for request in [
        format!(r#"{{"operation":"diagnose-query","source":{source},"sql":"SELECT 1","sql":"SELECT 2"}}"#),
        format!(r#"{{"operation":"diagnose-query","source":{source},"sql":null}}"#),
        format!(r#"{{"operation":"diagnose-query","source":{source}}}"#),
        format!(r#"{{"operation":"diagnose-query","source":{source},"sql":"SELECT 1","object":{{"schema":"a","name":"b","kind":"table"}}}}"#),
        format!(
            r#"{{"operation":"diagnose-query","source":{},"sql":"SELECT 1"}}"#,
            source.to_string().replacen("\"engine\"", "\"password\":null,\"engine\"", 1)
        ),
    ] {
        let want = common::run_timed(&go, &args, request.as_bytes(), false, None, &[]).0;
        let have = common::run_timed(&common::rust_driver(), &args, request.as_bytes(), false, None, &[]).0;
        if common::compare_left_to_go(&have, &want, "diagnose-query", false, &request) {
            assert_eq!(have, want, "{request}");
        }
    }
}

#[test]
fn bound_and_cursor_queries_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start() else { return };
    for sql in [
        "CREATE TABLE public.orders (id int, label text, price numeric, paid bool, made timestamptz, blob bytea)",
        "INSERT INTO public.orders VALUES (1, 'O''Brien', 9.5, true, '2024-01-01 00:00+00', '\\x00'), (2, 'Ünlü', NULL, false, NULL, NULL)",
    ] {
        cluster.psql_in("app", sql);
    }
    let run = |operation: &str, fields: serde_json::Value| compare(&cluster, "postgres", "app", operation, fields).unwrap();
    let param = |kind: &str, text: &str| serde_json::json!({"kind": kind, "text": text});
    // Every value kind, typed by the statement or by the cast for untyped projections.
    let typed = run(
        "query",
        serde_json::json!({
            "sql": "SELECT * FROM orders WHERE id = {{id}} OR label = {{label}} OR price > {{price}} OR paid = {{paid}} OR made IS NOT DISTINCT FROM {{made}}",
            "parameters": {"id": param("integer", "2"), "label": param("text", "O'Brien"), "price": param("real", "1e1"),
                "paid": param("boolean", "false"), "made": param("null", "")},
        }),
    );
    assert!(typed.contains("O'Brien") && typed.contains("Ünlü"), "{typed}");
    let untyped = run(
        "query",
        serde_json::json!({
            "sql": "SELECT {{i}}, {{r}}, {{b}}, {{t}}, {{n}}, {{i}} + 1",
            "parameters": {"i": param("integer", "-9223372036854775808"), "r": param("real", "0.1"), "b": param("boolean", "true"),
                "t": param("text", "é"), "n": param("null", "")},
        }),
    );
    assert!(untyped.contains("\"grid\""), "{untyped}");
    // Names the editor still has to fill in, in order of first use.
    let required = run("query", serde_json::json!({"sql": "SELECT * FROM orders WHERE id = {{b}} AND label = {{a}} OR id = {{b}}"}));
    assert!(required.contains(r#""required_parameters":["b","a"]"#), "{required}");
    let required = run("explain", serde_json::json!({"sql": "SELECT * FROM orders WHERE id = {{b}} AND label = {{a}}"}));
    assert!(required.contains(r#""required_parameters":["b","a"]"#), "{required}");
    for (sql, parameters) in [
        ("SELECT {{v}}::int", serde_json::json!({"v": param("text", "12")})),
        ("SELECT {{v}}::int", serde_json::json!({"v": param("text", "twelve")})),
        ("SELECT {{v}}", serde_json::json!({"v": param("integer", " 1")})),
        ("SELECT {{v}}", serde_json::json!({"v": param("integer", "+7")})),
        ("SELECT {{v}}", serde_json::json!({"v": param("integer", "9223372036854775808")})),
        ("SELECT {{v}}", serde_json::json!({"v": param("real", "1e400")})),
        ("SELECT {{v}}", serde_json::json!({"v": param("real", "0x10")})),
        ("SELECT {{v}}", serde_json::json!({"v": param("real", "inf")})),
        ("SELECT {{v}}", serde_json::json!({"v": param("real", "-0")})),
        ("SELECT {{v}}", serde_json::json!({"v": param("real", "1e-320")})),
        ("SELECT {{v}}", serde_json::json!({"v": param("real", "123456789012345678901234567890")})),
        ("SELECT {{v}}", serde_json::json!({"v": param("boolean", "TRUE")})),
        ("SELECT {{v}}", serde_json::json!({"v": param("null", "x")})),
        ("SELECT {{v}}", serde_json::json!({"v": param("date", "x")})),
        ("SELECT {{v}}", serde_json::json!({"v": {"kind": "text"}})),
        ("SELECT {{v}}", serde_json::json!({"v": {"kind": "text", "text": null}})),
        ("SELECT {{v}}", serde_json::json!({"v": {}})),
        ("SELECT {{v}}", serde_json::json!({"v": param("text", &"x".repeat(4097))})),
        ("SELECT {{v}}", serde_json::json!({"v": param("text", "a\u{0}b")})),
        ("SELECT {{v}}", serde_json::json!({})),
        ("SELECT {{v}}", serde_json::json!({"v": param("text", "a"), "w": param("text", "b")})),
        ("SELECT 1", serde_json::json!({"v": param("text", "a")})),
        ("SELECT 1", serde_json::json!({})),
        ("SELECT {{v}}; SELECT 2", serde_json::json!({"v": param("text", "a")})),
        ("SELECT {{v}}, $1", serde_json::json!({"v": param("text", "a")})),
        ("DELETE FROM orders WHERE id = {{v}}", serde_json::json!({"v": param("integer", "1")})),
        ("SHOW search_path", serde_json::json!({})),
        ("SELECT {{v}} FROM orders WHERE blob = {{v}}", serde_json::json!({"v": param("text", "\\x00")})),
        ("SELECT * FROM orders WHERE id = {{v}}", serde_json::json!({"v": param("text", "1")})),
        ("SELECT * FROM orders WHERE {{v}} IS NULL", serde_json::json!({"v": param("text", "1")})),
    ] {
        run("query", serde_json::json!({"sql": sql, "parameters": parameters}));
        run("explain", serde_json::json!({"sql": sql, "parameters": parameters}));
    }
    let many: Vec<String> = (0..25).map(|index| format!("{{{{p{index}}}}}")).collect();
    run("query", serde_json::json!({"sql": format!("SELECT {}", many.join(", "))}));
    let total: serde_json::Map<String, serde_json::Value> = (0..13).map(|index| (format!("p{index}"), param("text", &"x".repeat(4000)))).collect();
    let names: Vec<String> = (0..13).map(|index| format!("{{{{p{index}}}}}")).collect();
    run("query", serde_json::json!({"sql": format!("SELECT {}", names.join(", ")), "parameters": total}));
    // The statement at the cursor, with and without the span the editor expects.
    let script = "SELECT 1 AS first;\nSELECT label FROM orders WHERE id = {{id}};\n-- note\nSELECT 'é' AS third";
    let second = script.find("SELECT label").unwrap();
    let second_end = script.find(";\n-- note").unwrap() + 1;
    let third = script.find("SELECT 'é'").unwrap();
    let with_span = run("query", serde_json::json!({"sql": script, "sql_cursor": third + 2, "sql_span": {"start": third, "end": script.len()}}));
    assert!(with_span.contains("\"sql_span\"") && with_span.contains("third"), "{with_span}");
    for fields in [
        serde_json::json!({"sql_cursor": 0}),
        serde_json::json!({"sql_cursor": 0, "sql_span": {"start": 0, "end": 18}}),
        serde_json::json!({"sql_cursor": 0, "sql_span": {"start": 0, "end": 17}}),
        serde_json::json!({"sql_cursor": second}),
        serde_json::json!({"sql_cursor": second, "parameters": {"id": param("integer", "1")}}),
        serde_json::json!({"sql_cursor": second, "sql_span": {"start": second, "end": second_end}, "parameters": {"id": param("integer", "1")}}),
        serde_json::json!({"sql_cursor": second_end + 2}),
        serde_json::json!({"sql_cursor": script.len()}),
        serde_json::json!({"sql_cursor": script.len() + 1}),
        serde_json::json!({"sql_cursor": third + 9}),
        serde_json::json!({"sql_span": {"start": 0, "end": 1}}),
    ] {
        let mut request = fields.clone();
        request["sql"] = serde_json::json!(script);
        run("query", request);
    }
    for (sql, cursor) in [
        ("CREATE TABLE x (a int)", 0),
        ("SELECT (1; 2)", 0),
        ("\\dt", 0),
        ("SELECT 1; DELETE FROM orders", 12),
        ("SELECT 1; TABLE orders", 12),
        ("SELECT 1; VALUES (1)", 12),
        ("SELECT 1; SHOW search_path", 12),
        ("SELECT 1; EXPLAIN SELECT 1", 12),
        ("SELECT 'open", 0),
        ("SELECT 1 /* open", 0),
    ] {
        run("query", serde_json::json!({"sql": sql, "sql_cursor": cursor}));
    }
    // An explain at the cursor still goes to the Go build.
    compare_delegated(&cluster, "explain", serde_json::json!({"sql": "SELECT 1", "sql_cursor": 0}));
}

#[test]
fn query_scripts_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start() else { return };
    let go = common::reference();
    for sql in [
        "CREATE ROLE reader LOGIN PASSWORD 'secret'",
        "CREATE TABLE public.orders (id int, label text)",
        "INSERT INTO public.orders SELECT x, 'label ' || x FROM generate_series(1, 600) x",
        "CREATE SCHEMA closed",
        "CREATE TABLE closed.secret (id int)",
    ] {
        cluster.psql_in("app", sql);
    }
    let source = serde_json::json!({
        "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": "app",
        "user": "postgres", "password": "secret", "read_only": true, "ca_certificate_pem": cluster.ca("ca"),
    });
    let args = ["--native-protocol=32", "native-query-script"];
    let exchange = |request: &serde_json::Value, answer_here: bool| {
        let request = request.to_string();
        let want = common::run_timed(&go, &args, request.as_bytes(), false, None, &[]).0;
        let have = common::run_timed(&common::rust_driver(), &args, request.as_bytes(), answer_here, None, &[]).0;
        assert_eq!(have.code, want.code, "{request}");
        assert_eq!(without_script_elapsed(&have.stdout), without_script_elapsed(&want.stdout), "{request}");
        want.stdout
    };
    // Statement spans as the editor computes them: each up to and including its semicolon.
    let spans = |script: &str| -> serde_json::Value {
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
    };
    let script = |sql: &str, extra: serde_json::Value| {
        let mut request = serde_json::json!({"operation": "native-query-script", "source": source, "sql": sql, "sql_script": spans(sql)});
        for (key, value) in extra.as_object().unwrap() {
            request[key] = value.clone();
        }
        request
    };
    let param = |kind: &str, text: &str| serde_json::json!({"kind": kind, "text": text});
    let ran = exchange(
        &script(
            "SELECT 1 AS one; SELECT label FROM orders WHERE id = {{id}}; VALUES ('é')",
            serde_json::json!({
                "parameters": {"id": param("integer", "7")},
            }),
        ),
        true,
    );
    assert!(ran.contains("\"query_script\"") && ran.contains("label 7") && ran.contains(r#""parameter_names":["id"]"#), "{ran}");
    let required = exchange(&script("SELECT {{b}}; SELECT {{a}}, {{b}}", serde_json::json!({})), true);
    assert!(required.contains(r#""required_parameters":["b","a"]"#), "{required}");
    for (sql, extra) in [
        ("SELECT * FROM orders", serde_json::json!({"query_row_limit": 500})),
        ("SELECT * FROM orders", serde_json::json!({"query_row_limit": 1000})),
        ("SELECT * FROM orders", serde_json::json!({"query_row_limit": 50})),
        ("SELECT * FROM orders", serde_json::json!({"query_row_limit": 7})),
        ("SELECT repeat('x', 400000) FROM generate_series(1, 4)", serde_json::json!({})),
        ("SELECT 1", serde_json::json!({"query_timeout_seconds": 5})),
        ("SELECT 1", serde_json::json!({"query_timeout_seconds": 91})),
        ("SELECT 1", serde_json::json!({"query_timeout_seconds": 0})),
        ("SELECT pg_sleep(3)", serde_json::json!({"query_timeout_seconds": 1})),
        ("SELECT 1; SELECT 1/0; SELECT 3", serde_json::json!({})),
        ("SELECT 1; SELECT nope FROM orders", serde_json::json!({})),
        ("SELECT 1; SELECT * FROM closed.secret", serde_json::json!({})),
        ("SELECT 1; DELETE FROM orders", serde_json::json!({})),
        ("SELECT 1; SELECT $1", serde_json::json!({})),
        ("SELECT {{a}}", serde_json::json!({"parameters": {"a": param("text", "x"), "b": param("text", "y")}})),
        ("SELECT {{a}}", serde_json::json!({"parameters": {"b": param("text", "y")}})),
        ("SELECT {{a}}", serde_json::json!({"parameters": {"a": param("integer", "x")}})),
        ("SELECT {{a}}", serde_json::json!({"parameters": {"a": {}}})),
        ("SELECT 1", serde_json::json!({"parameters": {"a": param("text", "x")}})),
        (
            "SELECT {{a}}::int + {{b}}, {{c}}",
            serde_json::json!({"parameters": {
            "a": param("text", "4"), "b": param("real", "0.5"), "c": param("boolean", "true")}}),
        ),
        ("SELECT {{a}}", serde_json::json!({"parameters": {"a": param("null", "")}})),
        ("SELECT 1; SELECT 2; SELECT 3; SELECT 4; SELECT 5; SELECT 6; SELECT 7; SELECT 8", serde_json::json!({})),
        ("CREATE TABLE x (a int)", serde_json::json!({})),
        ("SELECT (1; 2)", serde_json::json!({})),
        ("SELECT 'open", serde_json::json!({})),
        ("SHOW search_path; TABLE orders LIMIT 1", serde_json::json!({})),
    ] {
        exchange(&script(sql, extra), true);
    }
    let many: Vec<String> = (0..25).map(|index| format!("{{{{p{index}}}}}")).collect();
    exchange(&script(&format!("SELECT {}", many.join(", ")), serde_json::json!({})), true);
    let occurrences = vec!["{{p}}"; 129].join(", ");
    exchange(&script(&format!("SELECT {occurrences}"), serde_json::json!({})), true);
    let half = vec!["{{p}}"; 70].join(", ");
    exchange(&script(&format!("SELECT {half}; SELECT {half}"), serde_json::json!({})), true);
    // Spans that do not match the script's statements.
    let mut wrong = script("SELECT 1; SELECT 2", serde_json::json!({}));
    wrong["sql_script"] = serde_json::json!([{"start": 0, "end": 18}]);
    exchange(&wrong, true);
    wrong["sql_script"] = serde_json::json!([{"start": 10, "end": 18}, {"start": 0, "end": 9}]);
    exchange(&wrong, true);
    // Connection failures carry no statement; other users see their own permissions.
    exchange(&script("SELECT 1", serde_json::json!({"source": {"port": 1}})).tap_source(&source, 1), true);
    let mut reader = script("SELECT 1; SELECT * FROM closed.secret", serde_json::json!({}));
    reader["source"]["user"] = serde_json::json!("reader");
    exchange(&reader, true);
    reader["source"]["password"] = serde_json::json!("wrong");
    exchange(&reader, true);
    // Requests Go decodes as invalid, strictly at every level, go to the Go build.
    for request in [
        script("SELECT {{a}}", serde_json::json!({"parameters": {"a": {"kind": "text", "text": null}}})),
        script("SELECT {{a}}", serde_json::json!({"parameters": {}})),
        script("SELECT {{a}}", serde_json::json!({"parameters": {"1a": param("text", "x")}})),
        script("SELECT 1", serde_json::json!({"sql_script": []})),
        script("SELECT 1", serde_json::json!({"sql_cursor": 0})),
        script("SELECT 1", serde_json::json!({"query_row_limit": null})),
        script("SELECT 1; SELECT 2; SELECT 3; SELECT 4; SELECT 5; SELECT 6; SELECT 7; SELECT 8; SELECT 9", serde_json::json!({})),
    ] {
        exchange(&request, false);
    }
    // A signal during the second statement stops it on the server and names it.
    let sleeping = script("SELECT 1; SELECT pg_sleep(8)", serde_json::json!({})).to_string();
    let delay = Some(std::time::Duration::from_millis(1500));
    let before = cluster.log().matches("canceling statement due to user request").count();
    let (want, _) = common::run_timed(&go, &args, sleeping.as_bytes(), false, delay, &[]);
    let (have, _) = common::run_timed(&common::rust_driver(), &args, sleeping.as_bytes(), true, delay, &[]);
    assert_eq!(have, want);
    assert!(want.stdout.contains(r#"{"query_script_issue":{"code":"cancelled","statement":2}}"#), "{}", want.stdout);
    assert_eq!(cluster.log().matches("canceling statement due to user request").count(), before + 2);
    // With progress asked for, the driver says on stderr when the statements start, as the Go build did.
    let request = script("SELECT 1", serde_json::json!({})).to_string();
    let mut command = Command::new(common::rust_driver());
    command.args(args).env_clear().env("DATAFLECT_SQL_SCRIPT_PROGRESS", "1");
    let mut child = command.stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped()).spawn().unwrap();
    std::io::Write::write_all(&mut child.stdin.take().unwrap(), request.as_bytes()).unwrap();
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.stderr, b"DATAFLECT_SQL_SCRIPT_STARTED\n");
    assert!(String::from_utf8_lossy(&output.stdout).contains("\"query_script\""));
}

trait TapSource {
    fn tap_source(self, source: &serde_json::Value, port: u16) -> serde_json::Value;
}

impl TapSource for serde_json::Value {
    /// The request with the connection's port changed, the rest of the connection kept.
    fn tap_source(mut self, source: &serde_json::Value, port: u16) -> serde_json::Value {
        self["source"] = source.clone();
        self["source"]["port"] = serde_json::json!(port);
        self
    }
}

#[test]
fn data_scans_and_probes_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start() else { return };
    for sql in [
        "CREATE ROLE reader LOGIN PASSWORD 'secret'",
        "CREATE TABLE public.single (id int PRIMARY KEY, note text)",
        "INSERT INTO public.single SELECT x * 3, 'n' || x FROM generate_series(-5, 40) x",
        "CREATE TABLE public.pair (tenant smallint, id bigint, payload bytea, PRIMARY KEY (tenant, id))",
        "INSERT INTO public.pair SELECT x % 3, x * 1000000000000, decode('00ff', 'hex') FROM generate_series(1, 30) x",
        "CREATE TABLE public.ids (id uuid PRIMARY KEY, n int)",
        "INSERT INTO public.ids SELECT ('00000000-0000-0000-0000-' || lpad(to_hex(x), 12, '0'))::uuid, x FROM generate_series(1, 25) x",
        "CREATE TABLE public.empty (id int PRIMARY KEY)",
        "CREATE TABLE public.texts (code text PRIMARY KEY)",
        "INSERT INTO public.texts VALUES ('a')",
        "CREATE TABLE public.nokey (id int)",
        "GRANT SELECT ON public.single TO reader",
    ] {
        cluster.psql_in("app", sql);
    }
    let run = |user: &str, operation: &str, fields: serde_json::Value| compare(&cluster, user, "app", operation, fields).unwrap();
    let table = |name: &str| serde_json::json!({"schema": "public", "name": name, "kind": "table"});
    let reply = |stdout: &str| -> serde_json::Value { serde_json::from_str(stdout.split_once('\n').unwrap().1).unwrap() };
    // Every page of each table, following the cursor the first page hands out.
    for (name, limit) in [("single", 7), ("pair", 4), ("ids", 10), ("empty", 5), ("single", 1024)] {
        let first = reply(&run("postgres", "native-data-scan", serde_json::json!({"object": table(name), "native_data_scan": {"limit": limit}})));
        let page = &first["native_data_scan"];
        assert!(page.is_object(), "{first}");
        let (through, shape) = (page["through"].clone(), page["shape"].clone());
        let mut after = page["rows"].as_array().unwrap().last().map(|row| row["key"].clone());
        let mut more = page["has_more"].as_bool().unwrap();
        while more {
            let next = reply(&run(
                "postgres",
                "native-data-scan",
                serde_json::json!({"object": table(name),
                "native_data_scan": {"limit": limit, "after": after, "through": through, "shape": shape}}),
            ));
            let page = &next["native_data_scan"];
            assert!(page.is_object(), "{next}");
            after = page["rows"].as_array().unwrap().last().map(|row| row["key"].clone());
            more = page["has_more"].as_bool().unwrap();
        }
        // Probes of present and missing rows by the first page's layout.
        if let Some(layout) = page["layout_revision"].as_str() {
            let rows = page["rows"].as_array().unwrap();
            if let Some(row) = rows.first() {
                let mut missing = row["key"].clone();
                if let Some(number) = missing[0].as_i64() {
                    missing[0] = serde_json::json!(number - 1);
                } else {
                    missing[0] = serde_json::json!({"uuid": "00000000-0000-0000-0000-00000000ffff"});
                }
                let probe = run(
                    "postgres",
                    "native-data-probe",
                    serde_json::json!({"object": table(name),
                    "native_data_probe": {"layout_revision": layout, "keys": [row["key"], missing]}}),
                );
                let revisions = reply(&probe)["native_data_probe"]["revisions"].clone();
                assert!(revisions[0] == row["revision"] && revisions[1].is_null(), "{name} {row} {missing} {probe}");
                for keys in [serde_json::json!([row["key"], row["key"]]), serde_json::json!([[2147483648i64]]), serde_json::json!([[1, 2, 3]])] {
                    run(
                        "postgres",
                        "native-data-probe",
                        serde_json::json!({"object": table(name),
                        "native_data_probe": {"layout_revision": layout, "keys": keys}}),
                    );
                }
                run(
                    "postgres",
                    "native-data-probe",
                    serde_json::json!({"object": table(name),
                    "native_data_probe": {"layout_revision": "0".repeat(64), "keys": [row["key"]]}}),
                );
            }
        }
    }
    let shape = "a".repeat(64);
    for (name, input) in [
        ("texts", serde_json::json!({"limit": 5})),
        ("nokey", serde_json::json!({"limit": 5})),
        ("missing", serde_json::json!({"limit": 5})),
        ("single", serde_json::json!({"limit": 0})),
        ("single", serde_json::json!({"limit": 1025})),
        ("single", serde_json::json!({"limit": 5, "after": [3], "through": [9], "shape": shape})),
        ("single", serde_json::json!({"limit": 5, "after": [9], "through": [3], "shape": shape})),
        ("single", serde_json::json!({"limit": 5, "after": [3], "through": [3, 4], "shape": shape})),
        ("single", serde_json::json!({"limit": 5, "after": [{"unsigned": "3"}], "through": [{"unsigned": "9"}], "shape": shape})),
        ("texts", serde_json::json!({"limit": 5, "after": [1], "through": [2], "shape": shape})),
        ("ids", serde_json::json!({"limit": 5, "after": [1], "through": [2], "shape": shape})),
    ] {
        run("postgres", "native-data-scan", serde_json::json!({"object": table(name), "native_data_scan": input}));
    }
    // A changed table makes the next page stale.
    let first = reply(&run("postgres", "native-data-scan", serde_json::json!({"object": table("single"), "native_data_scan": {"limit": 5}})));
    let page = &first["native_data_scan"];
    cluster.psql_in("app", "ALTER TABLE public.single ADD COLUMN extra int");
    let stale = run(
        "postgres",
        "native-data-scan",
        serde_json::json!({"object": table("single"),
        "native_data_scan": {"limit": 5, "after": page["rows"][4]["key"], "through": page["through"], "shape": page["shape"]}}),
    );
    assert!(stale.contains("stale"), "{stale}");
    run(
        "postgres",
        "native-data-probe",
        serde_json::json!({"object": table("single"),
        "native_data_probe": {"layout_revision": page["layout_revision"], "keys": [page["rows"][0]["key"]]}}),
    );
    // Another user, a closed port, and requests Go decodes loosely, which go to the Go build.
    run("reader", "native-data-scan", serde_json::json!({"object": table("single"), "native_data_scan": {"limit": 5}}));
    run("reader", "native-data-scan", serde_json::json!({"object": table("pair"), "native_data_scan": {"limit": 5}}));
    run("postgres", "native-data-scan", serde_json::json!({"object": table("single"), "native_data_scan": {"limit": 5}, "source": {"port": 1}}));
    run(
        "postgres",
        "native-data-probe",
        serde_json::json!({"object": table("single"), "source": {"port": 1},
        "native_data_probe": {"layout_revision": shape, "keys": [[3]]}}),
    );
    for fields in [
        serde_json::json!({"object": table("single"), "native_data_scan": {"limit": 5, "after": null}}),
        serde_json::json!({"object": table("single"), "native_data_scan": {"limit": 5, "after": [3]}}),
        serde_json::json!({"object": table("single"), "native_data_scan": {"limit": 5}, "sql": "SELECT 1"}),
        serde_json::json!({"object": table("single"), "native_data_scan": {"limit": 5, "extra": 1}}),
        serde_json::json!({"object": table("single"), "native_data_probe": {"layout_revision": shape, "keys": []}}),
    ] {
        let operation = if fields.get("native_data_probe").is_some() { "native-data-probe" } else { "native-data-scan" };
        compare_delegated(&cluster, operation, fields);
    }
}

/// The file inside an export's frames, and its row count; `None` for an export without a trailer.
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
fn compare_export(cluster: &Cluster, user: &str, operation: &str, fields: serde_json::Value, answer_here: bool, env: &[(&str, &str)]) -> Option<(String, u32)> {
    let go = common::reference();
    let mut request = serde_json::json!({
        "operation": operation,
        "source": {
            "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": "app",
            "user": user, "password": "secret", "read_only": true, "ca_certificate_pem": cluster.ca("ca"),
        },
    });
    for (key, value) in fields.as_object().unwrap() {
        if key == "source" {
            for (key, value) in value.as_object().unwrap() {
                request["source"][key] = value.clone();
            }
        } else {
            request[key] = value.clone();
        }
    }
    let request = request.to_string();
    let args = ["--native-protocol=32", operation];
    let want = common::run_timed(&go, &args, request.as_bytes(), false, None, env).0;
    let have = common::run_timed(&common::rust_driver(), &args, request.as_bytes(), answer_here, None, env).0;
    if !common::compare_left_to_go(&have, &want, operation, answer_here, &request) {
        return None;
    }
    assert_eq!(have.code, want.code, "{request}");
    assert_eq!(have.raw.is_empty(), want.raw.is_empty(), "{request}");
    let (want, have) = (deframe(&want.raw), deframe(&have.raw));
    assert_eq!(have.is_some(), want.is_some(), "{request}");
    let (want_file, want_count) = want?;
    let (have_file, have_count) = have.unwrap();
    assert_eq!(String::from_utf8_lossy(&have_file), String::from_utf8_lossy(&want_file), "{request}");
    assert_eq!(have_count, want_count, "{request}");
    Some((String::from_utf8(want_file).unwrap(), want_count))
}

#[test]
fn exports_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start() else { return };
    for sql in [
        "CREATE ROLE reader LOGIN PASSWORD 'secret'",
        "CREATE TABLE public.kinds (id int PRIMARY KEY, small smallint, big bigint, num numeric, f4 real, f8 float8, flag bool, \
         note text, day date, at timestamp, zoned timestamptz, doc jsonb, raw json, x xml, u uuid, span interval, list int[], \
         addr inet, cash money)",
        "INSERT INTO public.kinds VALUES \
         (1, -3, 9007199254740993, -12.50, 0.1, 1e20, true, '=SUM(A1)', '2024-02-29', '2024-02-29 13:14:15.123456', \
          '2024-02-29 13:14:15.5+03', '{\"a\": \"<b>&\"}', '[1, 2]', '<a>x</a>', 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11', \
          '1 day 02:00', '{1,NULL,3}', '10.0.0.1/8', 12.5), \
         (2, NULL, NULL, 'NaN', 'Infinity', '-1e-7', false, E'line\\r\\nnext', 'infinity', '-infinity', 'infinity', \
          'null', '\"s\"', NULL, NULL, NULL, '{}', NULL, -3), \
         (3, 0, 0, '1e5', '-0', 1e21, NULL, E'\\\\back', '0044-03-15 BC', '0001-01-01 00:00:00', '0001-01-01 00:00:00+00', \
          NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL), \
         (4, 1, 1, '-7', NULL, NULL, NULL, '', '10000-01-01', '1999-12-31 23:59:59', '2000-01-01 00:00:00+00', \
          NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL), \
         (5, 2, 2, '0.000', NULL, NULL, NULL, E' \\u200b-lead, \"q\"', '1999-01-01', '0044-03-15 12:00 BC', '1900-06-01 12:00+00', \
          NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL)",
        "CREATE TABLE public.blobs (id int PRIMARY KEY, b bytea)",
        "INSERT INTO public.blobs VALUES (1, '\\x00ff10'), (2, ''), (3, NULL)",
        "CREATE VIEW public.kinds_view AS SELECT id, note FROM public.kinds",
        "CREATE MATERIALIZED VIEW public.kinds_mv AS SELECT id, num FROM public.kinds",
        "CREATE TABLE public.\"=odd\" (\"=name\" text, \" spaced\" int, \"dup\" int)",
        "INSERT INTO public.\"=odd\" VALUES ('@a', 1, 2)",
        "CREATE TABLE public.secret (a int)",
        "GRANT SELECT ON public.kinds TO reader",
    ] {
        cluster.psql_in("app", sql);
    }
    let table = |name: &str, kind: &str| serde_json::json!({"schema": "public", "name": name, "kind": kind});
    let both = |fields: serde_json::Value| {
        let csv = compare_export(&cluster, "postgres", "native-export-csv", fields.clone(), true, &[]);
        let jsonl = compare_export(&cluster, "postgres", "native-export-jsonl", fields, true, &[]);
        (csv, jsonl)
    };
    // Every type, both ways; NaN numeric and infinite floats cannot be JSON, bytea cannot be CSV.
    let (csv, jsonl) = both(serde_json::json!({"object": table("kinds", "table")}));
    assert_eq!(csv.expect("the kinds table as CSV").1, 5);
    assert!(jsonl.is_none());
    let (csv, jsonl) = both(serde_json::json!({"sql": "SELECT * FROM public.kinds WHERE id <> 2 ORDER BY id"}));
    assert!(csv.is_some() && jsonl.is_none());
    let (_, jsonl) = both(serde_json::json!({"sql": "SELECT * FROM public.kinds WHERE id = 1"}));
    assert_eq!(jsonl.unwrap().1, 1);
    let (csv, jsonl) = both(serde_json::json!({"object": table("blobs", "table")}));
    assert!(csv.is_none() && jsonl.unwrap().0.contains("$binary"));
    // The local zone of the driver shapes timestamptz values.
    for zone in ["Asia/Kolkata", "America/St_Johns", "UTC"] {
        for operation in ["native-export-csv", "native-export-jsonl"] {
            compare_export(&cluster, "postgres", operation, serde_json::json!({"sql": "SELECT zoned FROM public.kinds WHERE id <> 2"}), true, &[("TZ", zone)]);
        }
    }
    // Relations with the grid's settings, other kinds, odd names, and refusals.
    for fields in [
        serde_json::json!({"object": table("kinds", "table"), "browse": {"filters": [{"column": "note", "value": "e"}], "sorts": [{"column": "big", "descending": true}], "page": 0, "search": ""}}),
        serde_json::json!({"object": table("kinds", "table"), "browse": {"filters": [], "sorts": [], "page": 0, "search": "2"}}),
        serde_json::json!({"object": table("kinds", "table"), "browse": {"filters": [], "sorts": [], "page": 1, "search": ""}}),
        serde_json::json!({"object": table("kinds", "table"), "browse": {"filters": [{"column": "missing", "value": "e"}], "sorts": [], "page": 0, "search": ""}}),
        serde_json::json!({"object": table("kinds_view", "view")}),
        serde_json::json!({"object": table("kinds_mv", "materialized view")}),
        serde_json::json!({"object": table("kinds_view", "table")}),
        serde_json::json!({"object": table("missing", "table")}),
        serde_json::json!({"object": table("kinds", "sequence")}),
        serde_json::json!({"object": table("=odd", "table")}),
        serde_json::json!({"sql": "SELECT 1 AS a, 2 AS a"}),
        serde_json::json!({"sql": "SELECT '=1' AS \"=x\", '-2'::numeric AS n, '-x'::numeric AS bad"}),
        serde_json::json!({"sql": "SELECT x FROM generate_series(1, 100000) x"}),
        serde_json::json!({"sql": "SELECT x FROM generate_series(1, 100001) x"}),
        serde_json::json!({"sql": "SELECT repeat('a', 70000) AS long, 'tail' AS t"}),
        serde_json::json!({"sql": "SELECT 1 WHERE false"}),
        serde_json::json!({"sql": "DELETE FROM public.kinds"}),
        serde_json::json!({"sql": "SELECT 1; SELECT 2"}),
        serde_json::json!({"sql": "   "}),
        serde_json::json!({"sql": "SELECT {{n}}::int + 1 AS n"}),
        serde_json::json!({"sql": "SELECT {{n}}::int + 1 AS n", "parameters": {"n": {"kind": "integer", "text": "41"}}}),
        serde_json::json!({"sql": "SELECT {{t}} AS t", "parameters": {"t": {"kind": "text", "text": "=hi"}}}),
        serde_json::json!({"sql": "SELECT 1 AS n", "parameters": {"n": {"kind": "integer", "text": "41"}}}),
        serde_json::json!({"sql": "SELECT 1/0 AS boom"}),
    ] {
        both(fields);
    }
    let (csv, _) = both(serde_json::json!({"sql": "SELECT x FROM generate_series(1, 100000) x"}));
    assert_eq!(csv.unwrap().1, 100_000);
    // Another user, a closed port, and requests left to the Go build.
    for operation in ["native-export-csv", "native-export-jsonl"] {
        compare_export(&cluster, "reader", operation, serde_json::json!({"object": table("kinds", "table")}), true, &[]);
        compare_export(&cluster, "reader", operation, serde_json::json!({"object": table("secret", "table")}), true, &[]);
        compare_export(&cluster, "reader", operation, serde_json::json!({"sql": "SELECT * FROM public.secret"}), true, &[]);
        for fields in [
            serde_json::json!({"sql": "SELECT 1", "parameters": {}}),
            serde_json::json!({"sql": "SELECT 1", "object": table("kinds", "table")}),
            serde_json::json!({"sql": "SELECT 1", "browse": {"filters": [], "sorts": [], "page": 0, "search": ""}}),
            serde_json::json!({"object": table("kinds", "table"), "parameters": {"n": {"kind": "integer", "text": "1"}}}),
            serde_json::json!({"sql": null, "object": table("kinds", "table")}),
            serde_json::json!({}),
        ] {
            compare_export(&cluster, "postgres", operation, fields, false, &[]);
        }
    }
    compare_export(&cluster, "postgres", "native-export-csv", serde_json::json!({"sql": "SELECT 1", "source": {"port": 1}}), true, &[]);
}

#[test]
fn sigterm_stops_an_export_on_the_server_as_in_go() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start() else { return };
    let go = common::reference();
    let request = serde_json::json!({"operation": "native-export-jsonl", "source": {
        "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": "app",
        "user": "postgres", "password": "secret", "read_only": true, "ca_certificate_pem": cluster.ca("ca"),
    }, "sql": "SELECT x, pg_sleep(CASE WHEN x = 2 THEN 8 ELSE 0 END) FROM generate_series(1, 3) x"})
    .to_string();
    let args = ["--native-protocol=32", "native-export-jsonl"];
    let delay = Some(std::time::Duration::from_millis(1500));
    let (want, go_time) = common::run_timed(&go, &args, request.as_bytes(), false, delay, &[]);
    let (have, rust_time) = common::run_timed(&common::rust_driver(), &args, request.as_bytes(), true, delay, &[]);
    assert_eq!((have.code, want.code), (Some(1), Some(1)));
    assert!(deframe(&have.raw).is_none() && deframe(&want.raw).is_none());
    let go_time = common::go_time(go_time, delay);
    assert!(rust_time.abs_diff(go_time) < std::time::Duration::from_millis(1500), "Go took {go_time:?}, Rust {rust_time:?}");
    let log = cluster.log();
    assert_eq!(log.matches("canceling statement due to user request").count(), 2, "{log}");
}

/// Tables for staged edits, kept in a template so each run starts from the same state with the same OIDs.
const STAGED_FIXTURE: &[&str] = &[
    "CREATE TABLE items (id integer PRIMARY KEY, name text NOT NULL, note varchar(5), amount numeric(6,2), flag boolean,
       ratio float8, day date, at timestamptz, doc jsonb, raw bytea, code integer UNIQUE DEFERRABLE INITIALLY DEFERRED,
       doubled integer GENERATED ALWAYS AS (id * 2) STORED)",
    "INSERT INTO items (id, name, note, amount, flag, ratio, day, at, doc, code) VALUES
       (1, 'one', 'a', 1.50, true, 1.5, '2024-01-02', '2024-01-02 03:04:05+00', '{\"a\": 1}', 10),
       (2, 'two', NULL, NULL, false, NULL, NULL, NULL, NULL, 20),
       (3, 'three', 'c', 3.00, NULL, 0.25, '1999-12-31', '1999-12-31 23:59:59.5+00', '[1, 2]', 30)",
    "CREATE TABLE pairs (left_id integer, right_id text, value text, PRIMARY KEY (right_id, left_id))",
    "INSERT INTO pairs VALUES (1, 'x', 'first'), (2, 'y', 'second')",
    "CREATE TABLE loose (id integer, value text)",
    "INSERT INTO loose VALUES (1, 'a')",
    "CREATE TABLE counters (id integer GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, created timestamptz DEFAULT '2020-01-01 00:00:00+00')",
    "CREATE VIEW item_names AS SELECT id, name FROM items",
    "CREATE TABLE parents (id integer PRIMARY KEY, code integer UNIQUE NOT NULL, label text)",
    "INSERT INTO parents VALUES (1, 10, 'a'), (2, 20, 'b')",
    "CREATE TABLE kids (id integer PRIMARY KEY, parent_code integer REFERENCES parents (code) ON UPDATE CASCADE ON DELETE CASCADE)",
    "INSERT INTO kids VALUES (1, 10)",
    "CREATE TABLE slow (id integer PRIMARY KEY, value text)",
    "INSERT INTO slow VALUES (1, 'a')",
    "CREATE FUNCTION slow_down() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN PERFORM pg_sleep(3); RETURN NEW; END'",
    "CREATE TRIGGER slow_update BEFORE UPDATE ON slow FOR EACH ROW EXECUTE FUNCTION slow_down()",
    "CREATE TABLE committing (id integer PRIMARY KEY, value text)",
    "INSERT INTO committing VALUES (1, 'a')",
    "CREATE FUNCTION sleep_at_commit() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN PERFORM pg_sleep(3); RETURN NULL; END'",
    "CREATE CONSTRAINT TRIGGER committing_sleep AFTER UPDATE ON committing DEFERRABLE INITIALLY DEFERRED
       FOR EACH ROW EXECUTE FUNCTION sleep_at_commit()",
    "CREATE TABLE \"odd&<>\u{2028}\" (id integer PRIMARY KEY, \"na<me>&\u{2028}\u{1F600}\" text)",
    "INSERT INTO \"odd&<>\u{2028}\" VALUES (1, 'x\u{1}y')",
];

fn staged_cluster() -> Option<Cluster> {
    template_cluster(STAGED_FIXTURE)
}

/// A cluster whose `pristine` template holds `fixture`.
fn template_cluster(fixture: &[&str]) -> Option<Cluster> {
    let cluster = Cluster::start()?;
    cluster.psql("CREATE DATABASE pristine");
    for statement in fixture {
        cluster.psql_in("pristine", statement);
    }
    Some(cluster)
}

impl Cluster {
    /// Replace `app` with a fresh copy of the template.
    fn reset_app(&self) {
        self.psql("DROP DATABASE IF EXISTS app WITH (FORCE)");
        self.psql("CREATE DATABASE app TEMPLATE pristine");
    }

    fn dump_app(&self) -> String {
        let output = Command::new(self.bin.join("pg_dump"))
            .env("PGPASSWORD", "secret")
            .args(["--no-owner", "--restrict-key=dataflect", "-h"])
            .arg(self.dir.path())
            .args(["-p", &self.port.to_string(), "-U", "postgres", "-d", "app"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let dump = String::from_utf8(output.stdout).unwrap();
        common::observed(&dump);
        dump
    }
}

/// A staged-edit request on a writable connection to `app`.
fn staged_request(cluster: &Cluster, operation: &str, fields: &serde_json::Value) -> String {
    let mut request = serde_json::json!({
        "operation": operation,
        "source": {
            "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": "app",
            "user": "postgres", "password": "secret", "ca_certificate_pem": cluster.ca("ca"),
        },
        "write_environment": "development",
    });
    for (key, value) in fields.as_object().unwrap() {
        if key == "source" {
            for (key, value) in value.as_object().unwrap() {
                request["source"][key] = value.clone();
            }
        } else if value.is_null() {
            request.as_object_mut().unwrap().remove(key);
        } else {
            request[key] = value.clone();
        }
    }
    request.to_string()
}

/// Run `operation` with each driver on a fresh `app`, and check that both replies and both end states agree. Returns
/// the Go reply.
fn compare_staged(cluster: &Cluster, operation: &str, fields: serde_json::Value, answer_here: bool, env: &[(&str, &str)]) -> Option<String> {
    let go = common::reference();
    let request = staged_request(cluster, operation, &fields);
    let args = ["--native-protocol=32", operation];
    let mut env = env.to_vec();
    env.push(("TZ", "UTC"));
    cluster.reset_app();
    let want = common::run_timed(&go, &args, request.as_bytes(), false, None, &env).0;
    let go_state = cluster.dump_app();
    cluster.reset_app();
    let have = common::run_timed(&common::rust_driver(), &args, request.as_bytes(), answer_here, None, &env).0;
    let rust_state = cluster.dump_app();
    if !common::compare_left_to_go(&have, &want, operation, answer_here, &request) {
        return Some(have.stdout);
    }
    assert_eq!(have.code, want.code, "{request}");
    assert_eq!(have.stdout, want.stdout, "{request}");
    assert!(rust_state == go_state, "{request}: the end states differ");
    Some(want.stdout)
}

/// The digest of the Go driver's plan for `changes` on `object`.
fn reviewed_digest(cluster: &Cluster, object: &serde_json::Value, changes: &serde_json::Value) -> Option<String> {
    let reply = compare_staged(cluster, "plan", serde_json::json!({"object": object, "changes": changes}), true, &[])?;
    let reply: serde_json::Value = serde_json::from_str(reply.lines().last().unwrap()).unwrap();
    Some(reply["change_digest"].as_str().unwrap_or("0".repeat(64).as_str()).to_owned())
}

fn reply_of(stdout: &str) -> serde_json::Value {
    serde_json::from_str(stdout.lines().last().unwrap()).unwrap()
}

fn text(value: &str) -> serde_json::Value {
    serde_json::json!({"kind": "text", "text": value})
}

fn null_cell() -> serde_json::Value {
    serde_json::json!({"kind": "null", "text": ""})
}

#[test]
fn staged_edits_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = staged_cluster() else { return };
    let items = serde_json::json!({"schema": "public", "name": "items", "kind": "table"});
    let pairs = serde_json::json!({"schema": "public", "name": "pairs", "kind": "table"});
    let loose = serde_json::json!({"schema": "public", "name": "loose", "kind": "table"});
    let counters = serde_json::json!({"schema": "public", "name": "counters", "kind": "table"});
    let view = serde_json::json!({"schema": "public", "name": "item_names", "kind": "table"});
    let missing = serde_json::json!({"schema": "public", "name": "absent", "kind": "table"});
    let item_row = |id: &str| {
        let mut row = serde_json::Map::new();
        row.insert("id".into(), text(id));
        row
    };
    let full_row_one = serde_json::json!({
        "id": text("1"), "name": text("one"), "note": text("a"), "amount": text("1.50"), "flag": text("true"),
        "ratio": text("1.5"), "day": text("2024-01-02T00:00:00Z"), "at": text("2024-01-02T03:04:05Z"),
        "doc": text("{\"a\": 1}"), "raw": null_cell(), "code": text("10"), "doubled": text("2"),
    });
    let update = |column: &str, original: serde_json::Value, replacement: serde_json::Value| serde_json::json!({"kind": "update", "column": column, "original": original, "replacement": replacement});
    let mut name_one = item_row("1");
    name_one.insert("name".into(), text("one"));
    let mut note_two = item_row("2");
    note_two.insert("note".into(), null_cell());
    let mut stale_name = item_row("1");
    stale_name.insert("name".into(), text("uno"));
    let mut code_one = item_row("1");
    code_one.insert("code".into(), text("10"));
    let mut at_one = item_row("1");
    at_one.insert("at".into(), text("2024-01-02T03:04:05Z"));
    let mut day_three = item_row("3");
    day_three.insert("day".into(), text("1999-12-31T00:00:00Z"));
    let mut ratio_three = item_row("3");
    ratio_three.insert("ratio".into(), text("0.25"));
    let mut doc_one = item_row("1");
    doc_one.insert("doc".into(), text("{\"a\": 1}"));

    // Plans: each kind of edit, and every refusal before the server is asked to write.
    let plans = [
        (items.clone(), serde_json::json!([update("name", name_one.clone().into(), text("ONE"))])),
        (items.clone(), serde_json::json!([update("note", note_two.clone().into(), text("b")), update("name", name_one.clone().into(), null_cell())])),
        (items.clone(), serde_json::json!([{"column": "note", "original": note_two, "replacement": text("x")}])),
        (
            items.clone(),
            serde_json::json!([{"kind": "insert", "column": "", "original": {}, "replacement": null_cell(), "values": {"id": text("9"), "name": text("nine"), "doc": text("{}"), "note": null_cell()}}]),
        ),
        (
            items.clone(),
            serde_json::json!([{"kind": "insert", "column": "", "original": {}, "replacement": null_cell(), "values": {"id": text("9"), "doubled": text("18")}}]),
        ),
        (
            items.clone(),
            serde_json::json!([{"kind": "insert", "column": "", "original": {}, "replacement": null_cell(), "values": {"id": text("9"), "nope": text("1")}}]),
        ),
        (
            items.clone(),
            serde_json::json!([{"kind": "insert", "column": "", "original": {}, "replacement": null_cell(), "values": {"id": null_cell(), "name": text("x")}}]),
        ),
        (
            items.clone(),
            serde_json::json!([{"kind": "insert", "column": "", "original": {}, "replacement": null_cell(), "values": {"id": text("9"), "name": null_cell()}}]),
        ),
        (counters.clone(), serde_json::json!([{"kind": "insert", "column": "", "original": {}, "replacement": null_cell(), "values": {}}])),
        (items.clone(), serde_json::json!([{"kind": "delete", "column": "", "original": full_row_one, "replacement": null_cell()}])),
        (items.clone(), serde_json::json!([{"kind": "delete", "column": "", "original": {"id": text("1")}, "replacement": null_cell()}])),
        (
            items.clone(),
            serde_json::json!([{"kind": "delete", "column": "", "original": full_row_one, "replacement": null_cell()}, update("name", name_one.clone().into(), text("x"))]),
        ),
        (items.clone(), serde_json::json!([update("name", name_one.clone().into(), text("x")), update("name", name_one.clone().into(), text("y"))])),
        (items.clone(), serde_json::json!([update("id", name_one.clone().into(), text("5"))])),
        (items.clone(), serde_json::json!([update("doubled", name_one.clone().into(), text("5"))])),
        (items.clone(), serde_json::json!([update("nope", name_one.clone().into(), text("5"))])),
        (items.clone(), serde_json::json!([update("name", name_one.clone().into(), null_cell())])),
        (items.clone(), serde_json::json!([update("name", name_one.clone().into(), text(&"x".repeat(1025)))])),
        (items.clone(), serde_json::json!([update("name", name_one.clone().into(), text("a\u{0}b"))])),
        (items.clone(), serde_json::json!([update("name", name_one.clone().into(), serde_json::json!({"kind": "binary", "text": "00"}))])),
        (items.clone(), serde_json::json!([update("name", name_one.clone().into(), serde_json::json!({"kind": "null", "text": "x"}))])),
        (items.clone(), serde_json::json!([update("name", serde_json::json!({"name": text("one")}), text("x"))])),
        (items.clone(), serde_json::json!([{"kind": "upsert", "column": "name", "original": name_one, "replacement": text("x")}])),
        (items.clone(), serde_json::json!([])),
        (items.clone(), serde_json::Value::Array((0..51).map(|_| update("name", name_one.clone().into(), text("x"))).collect())),
        (
            pairs.clone(),
            serde_json::json!([update("value", serde_json::json!({"left_id": text("1"), "right_id": text("x"), "value": text("first")}), text("changed"))]),
        ),
        (loose.clone(), serde_json::json!([update("value", serde_json::json!({"id": text("1"), "value": text("a")}), text("b"))])),
        (loose.clone(), serde_json::json!([{"kind": "delete", "column": "", "original": {"id": text("1"), "value": text("a")}, "replacement": null_cell()}])),
        (view.clone(), serde_json::json!([update("name", name_one.clone().into(), text("x"))])),
        (missing.clone(), serde_json::json!([update("name", name_one.clone().into(), text("x"))])),
        (serde_json::json!({"schema": "public", "name": "items", "kind": "view"}), serde_json::json!([update("name", name_one.clone().into(), text("x"))])),
        (serde_json::json!({"schema": "public", "name": "it\"ems", "kind": "table"}), serde_json::json!([update("name", name_one.clone().into(), text("x"))])),
    ];
    for (object, changes) in &plans {
        compare_staged(&cluster, "plan", serde_json::json!({"object": object, "changes": changes}), true, &[]);
    }

    // Applies with the reviewed digest, which both drivers compute the same.
    let applies = [
        (items.clone(), serde_json::json!([update("name", name_one.clone().into(), text("ONE"))]), true),
        (items.clone(), serde_json::json!([update("note", note_two.clone().into(), text("b")), update("name", name_one.clone().into(), text("uno"))]), true),
        (items.clone(), serde_json::json!([update("name", stale_name.into(), text("x"))]), false),
        (items.clone(), serde_json::json!([update("note", serde_json::json!({"id": text("1"), "note": text("a")}), text("toolong"))]), false),
        (items.clone(), serde_json::json!([update("amount", serde_json::json!({"id": text("1"), "amount": text("1.50")}), text("abc"))]), false),
        (items.clone(), serde_json::json!([update("code", code_one.into(), text("20"))]), false),
        (items.clone(), serde_json::json!([update("at", at_one.into(), text("2030-01-01 00:00:00+00"))]), true),
        (items.clone(), serde_json::json!([update("day", day_three.into(), text("2001-02-03"))]), true),
        (items.clone(), serde_json::json!([update("ratio", ratio_three.into(), text("2.75"))]), true),
        (items.clone(), serde_json::json!([update("doc", doc_one.into(), text("{\"b\": [true]}"))]), true),
        (
            items.clone(),
            serde_json::json!([{"kind": "insert", "column": "", "original": {}, "replacement": null_cell(), "values": {"id": text("9"), "name": text("nine"), "doc": text("{}"), "note": null_cell()}}]),
            true,
        ),
        (
            items.clone(),
            serde_json::json!([{"kind": "insert", "column": "", "original": {}, "replacement": null_cell(), "values": {"id": text("1"), "name": text("dup")}}]),
            false,
        ),
        (items.clone(), serde_json::json!([{"kind": "delete", "column": "", "original": full_row_one, "replacement": null_cell()}]), true),
        (counters.clone(), serde_json::json!([{"kind": "insert", "column": "", "original": {}, "replacement": null_cell(), "values": {}}]), true),
        (
            pairs.clone(),
            serde_json::json!([update("value", serde_json::json!({"left_id": text("1"), "right_id": text("x"), "value": text("first")}), text("changed"))]),
            true,
        ),
        (
            pairs.clone(),
            serde_json::json!([update("value", serde_json::json!({"left_id": text("1"), "right_id": text("y"), "value": text("first")}), text("changed"))]),
            false,
        ),
    ];
    for (object, changes, applied) in &applies {
        let Some(digest) = reviewed_digest(&cluster, object, changes) else { return };
        let reply =
            compare_staged(&cluster, "apply", serde_json::json!({"object": object, "changes": changes, "reviewed_change_digest": digest}), true, &[]).unwrap();
        assert_eq!(reply_of(&reply) == serde_json::json!({}), *applied, "{changes}: {reply}");
    }

    let changes = serde_json::json!([update("name", name_one.clone().into(), text("ONE"))]);
    let digest = reviewed_digest(&cluster, &items, &changes).unwrap();
    let apply = |extra: serde_json::Value| {
        let mut fields = serde_json::json!({"object": items, "changes": changes, "reviewed_change_digest": digest});
        for (key, value) in extra.as_object().unwrap() {
            fields[key] = value.clone();
        }
        fields
    };
    // A plan that changed after review, and the requests the policy refuses before connecting.
    for fields in [
        apply(serde_json::json!({"reviewed_change_digest": "0".repeat(64)})),
        apply(serde_json::json!({"reviewed_change_digest": "A".repeat(64)})),
        apply(serde_json::json!({"reviewed_change_digest": ""})),
        apply(serde_json::json!({"reviewed_change_digest": null})),
        apply(serde_json::json!({"write_environment": "production"})),
        apply(serde_json::json!({"write_environment": "staging"})),
    ] {
        compare_staged(&cluster, "apply", fields, true, &[]);
    }
    // A connection failure has the generic text of the other operations answered here.
    let request = staged_request(&cluster, "apply", &apply(serde_json::json!({"source": {"port": 1}})));
    let refused = common::run(&common::rust_driver(), &["--native-protocol=32", "apply"], request.as_bytes(), true);
    assert_eq!(reply_of(&refused.stdout), serde_json::json!({"error": "failed to connect to the PostgreSQL server"}));
    let reply = compare_staged(&cluster, "apply", apply(serde_json::json!({"write_environment": "production"})), true, &[]).unwrap();
    assert_eq!(reply_of(&reply), serde_json::json!({"policy_denied": true, "error": "This database write is disabled by the managed database policy."}));
    compare_staged(&cluster, "plan", serde_json::json!({"object": items, "changes": changes, "reviewed_change_digest": digest}), true, &[]);
    compare_staged(&cluster, "plan", serde_json::json!({"object": items, "changes": changes, "write_environment": "qa"}), true, &[]);
    // Without an environment, or on a read-only connection, the request stays with the Go build.
    compare_staged(&cluster, "plan", serde_json::json!({"object": items, "changes": changes, "write_environment": null}), false, &[]);
    compare_staged(&cluster, "apply", apply(serde_json::json!({"source": {"read_only": true}})), false, &[]);

    // A supplemental policy narrows the environments; one that classifies endpoints keeps applies with Go.
    let dir = tempfile::tempdir().unwrap();
    let staging_only = dir.path().join("staging.json");
    std::fs::write(&staging_only, r#"{"version":1,"allowed_write_environments":["staging"]}"#).unwrap();
    let broken = dir.path().join("broken.json");
    std::fs::write(&broken, "{").unwrap();
    let classified = dir.path().join("classified.json");
    std::fs::write(
        &classified,
        format!(r#"{{"version":2,"allowed_write_environments":["development"],"endpoints":[{{"engine":"postgres","host":"127.0.0.1","port":{},"database":"app","environment":"development"}}]}}"#, cluster.port),
    )
    .unwrap();
    let policy = |path: &Path| path.to_str().unwrap().to_owned();
    for path in [&staging_only, &broken] {
        let env = [("DATAFLECT_DATABASE_POLICY", policy(path))];
        let env: Vec<(&str, &str)> = env.iter().map(|(key, value)| (*key, value.as_str())).collect();
        let reply = compare_staged(&cluster, "apply", apply(serde_json::json!({})), true, &env).unwrap();
        assert_eq!(reply_of(&reply)["policy_denied"], true);
        compare_staged(&cluster, "plan", serde_json::json!({"object": items, "changes": changes}), true, &env);
    }
    // Under a policy that classifies endpoints, an apply locks the table as an import does and refuses generated,
    // cascading and unsupported targets.
    let env = [("DATAFLECT_DATABASE_POLICY", policy(&classified))];
    let env: Vec<(&str, &str)> = env.iter().map(|(key, value)| (*key, value.as_str())).collect();
    compare_staged(&cluster, "plan", serde_json::json!({"object": items, "changes": changes}), true, &env);
    let parents = serde_json::json!({"schema": "public", "name": "parents", "kind": "table"});
    let parent = |id: &str, column: &str, value: &str| serde_json::json!({"id": text(id), column: text(value)});
    let classified_applies = [
        (parents.clone(), serde_json::json!([update("label", parent("1", "label", "a"), text("changed"))]), true),
        (parents.clone(), serde_json::json!([update("code", parent("1", "code", "10"), text("11"))]), false),
        (
            parents.clone(),
            serde_json::json!([{"kind": "delete", "column": "", "original": {"id": text("2"), "code": text("20"), "label": text("b")}, "replacement": null_cell()}]),
            false,
        ),
        (
            parents.clone(),
            serde_json::json!([{"kind": "insert", "column": "", "original": {}, "replacement": null_cell(), "values": {"id": text("3"), "code": text("30")}}]),
            true,
        ),
        (items.clone(), serde_json::json!([update("name", name_one.clone().into(), text("ONE"))]), false),
    ];
    for (object, changes, applied) in classified_applies.iter().chain(&applies) {
        let Some(digest) = reviewed_digest(&cluster, object, changes) else { return };
        let fields = serde_json::json!({"object": object, "changes": changes, "reviewed_change_digest": digest});
        let reply = compare_staged(&cluster, "apply", fields, true, &env).unwrap();
        let reply = reply_of(&reply);
        eprintln!("classified {changes}: {reply}");
        if *applied && reply != serde_json::json!({}) {
            assert_eq!(reply["policy_denied"], true, "{changes}: {reply}");
        }
    }
    let classified_parents = classified_applies.iter().filter(|(object, ..)| *object == parents);
    for (_, changes, applied) in classified_parents {
        let digest = reviewed_digest(&cluster, &parents, changes).unwrap();
        let fields = serde_json::json!({"object": parents, "changes": changes, "reviewed_change_digest": digest});
        let reply = reply_of(&compare_staged(&cluster, "apply", fields, true, &env).unwrap());
        assert_eq!(reply == serde_json::json!({}), *applied, "{changes}: {reply}");
    }
}

/// Run a staged edit in each driver on a fresh `app`, with SIGTERM after `sigterm` when given, and compare how each
/// ended, whether it reported an unknown outcome, and the end state once the server is done.
fn compare_staged_ending(
    cluster: &Cluster,
    operation: &str,
    fields: serde_json::Value,
    sigterm: Option<std::time::Duration>,
    env: &[(&str, &str)],
) -> Option<(String, String)> {
    let go = common::reference();
    let request = staged_request(cluster, operation, &fields);
    let args = ["--native-protocol=32", operation];
    let mut runs = Vec::new();
    for (driver, answer_here) in [(go, false), (common::rust_driver(), true)] {
        cluster.reset_app();
        let (outcome, _) = common::run_timed(&driver, &args, request.as_bytes(), answer_here, sigterm, env);
        std::thread::sleep(std::time::Duration::from_secs(if sigterm.is_some() { 4 } else { 0 }));
        runs.push((outcome, cluster.dump_app()));
    }
    let (have, rust_state) = runs.pop().unwrap();
    let (want, go_state) = runs.pop().unwrap();
    let unknown = |outcome: &common::Outcome| outcome.stdout.contains("change_outcome_unknown");
    assert_eq!(
        (have.code, have.stdout.lines().count(), unknown(&have)),
        (want.code, want.stdout.lines().count(), unknown(&want)),
        "{}\n{}",
        want.stdout,
        have.stdout
    );
    assert!(rust_state == go_state, "{request}: the end states differ");
    Some((want.stdout, have.stdout))
}

#[test]
fn staged_edits_with_other_text_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = staged_cluster() else { return };
    let object = serde_json::json!({"schema": "public", "name": "odd&<>\u{2028}", "kind": "table"});
    let column = "na<me>&\u{2028}\u{1F600}";
    let changes = serde_json::json!([{"kind": "update", "column": column, "original": {"id": text("1"), column: text("x\u{1}y")},
        "replacement": text("<b>&\u{2028}\u{1F600}\u{7f}\u{1}")}]);
    let Some(digest) = reviewed_digest(&cluster, &object, &changes) else { return };
    let reply =
        compare_staged(&cluster, "apply", serde_json::json!({"object": object, "changes": changes, "reviewed_change_digest": digest}), true, &[]).unwrap();
    assert_eq!(reply_of(&reply), serde_json::json!({}));
    let insert = serde_json::json!([{"kind": "insert", "column": "", "original": {}, "replacement": null_cell(), "values": {"id": text("2"), column: text("\u{2029}")}}]);
    compare_staged(&cluster, "plan", serde_json::json!({"object": object, "changes": insert}), true, &[]);
}

#[test]
fn a_locked_table_ends_a_staged_apply_as_in_go() {
    let _replies = common::replies();
    let Some(cluster) = staged_cluster() else { return };
    let go = common::reference();
    let object = serde_json::json!({"schema": "public", "name": "loose", "kind": "table"});
    let changes = serde_json::json!([{"kind": "insert", "column": "", "original": {}, "replacement": null_cell(), "values": {"id": text("2")}}]);
    let Some(digest) = reviewed_digest(&cluster, &object, &changes) else { return };
    let request = staged_request(&cluster, "apply", &serde_json::json!({"object": object, "changes": changes, "reviewed_change_digest": digest}));
    let args = ["--native-protocol=32", "apply"];
    let mut replies = Vec::new();
    for (driver, answer_here) in [(go, false), (common::rust_driver(), true)] {
        cluster.reset_app();
        // Another session holds the table past the connection's lock timeout.
        let mut locker = Command::new(cluster.bin.join("psql"))
            .env("PGPASSWORD", "secret")
            .args(["-X", "-q", "-h"])
            .arg(cluster.dir.path())
            .args(["-p", &cluster.port.to_string(), "-U", "postgres", "-d", "app", "-c"])
            .arg("BEGIN; LOCK TABLE loose IN ACCESS EXCLUSIVE MODE; SELECT pg_sleep(7); COMMIT")
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(700));
        replies.push(common::run(&driver, &args, request.as_bytes(), answer_here));
        locker.wait().unwrap();
    }
    assert_eq!(replies[1], replies[0]);
    assert!(replies[0].stdout.contains("lock timeout"), "{}", replies[0].stdout);
}

#[test]
fn staged_applies_through_a_bastion_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = staged_cluster() else { return };
    let Some(bastion) = Bastion::start() else { return };
    let config = bastion.config();
    let env = [("DATAFLECT_SSH_CONFIG", config.as_str())];
    let source = serde_json::json!({"ssh_bastion": "jump"});
    let edit = |table: &str| {
        let object = serde_json::json!({"schema": "public", "name": table, "kind": "table"});
        let changes = serde_json::json!([{"kind": "update", "column": "value", "original": {"id": text("1"), "value": text("a")}, "replacement": text("b")}]);
        let plan = compare_staged(&cluster, "plan", serde_json::json!({"object": object, "changes": changes, "source": source}), true, &env)?;
        let digest = reply_of(&plan)["change_digest"].as_str().unwrap().to_owned();
        Some(serde_json::json!({"object": object, "changes": changes, "reviewed_change_digest": digest, "source": source}))
    };
    let Some(plain) = edit("committing") else { return };
    compare_staged_ending(&cluster, "apply", plain, None, &env);
    // The driver listens for SIGTERM through a bastion: during an update the batch is rolled back; during the
    // commit its outcome is unknown.
    let sigterm = Some(std::time::Duration::from_millis(1000));
    let (go, rust) = compare_staged_ending(&cluster, "apply", edit("slow").unwrap(), sigterm, &env).unwrap();
    assert_eq!((reply_of(&go), &rust), (serde_json::json!({"error": "context canceled"}), &go));
    let (go, rust) = compare_staged_ending(&cluster, "apply", edit("committing").unwrap(), sigterm, &env).unwrap();
    let unknown = serde_json::json!({"change_outcome_unknown": true, "error": "The database did not confirm commit: context canceled"});
    assert_eq!((reply_of(&go), &rust), (unknown, &go));
}

#[test]
fn sigterm_ends_a_staged_apply_as_in_go() {
    let _replies = common::replies();
    let Some(cluster) = staged_cluster() else { return };
    let go = common::reference();
    let object = serde_json::json!({"schema": "public", "name": "slow", "kind": "table"});
    let changes = serde_json::json!([{"kind": "update", "column": "value", "original": {"id": text("1"), "value": text("a")}, "replacement": text("b")}]);
    let Some(digest) = reviewed_digest(&cluster, &object, &changes) else { return };
    let request = staged_request(&cluster, "apply", &serde_json::json!({"object": object, "changes": changes, "reviewed_change_digest": digest}));
    let args = ["--native-protocol=32", "apply"];
    let delay = Some(std::time::Duration::from_millis(1000));
    cluster.reset_app();
    let before = cluster.dump_app();
    let (want, _) = common::run_timed(&go, &args, request.as_bytes(), false, delay, &[]);
    std::thread::sleep(std::time::Duration::from_secs(3));
    let go_state = cluster.dump_app();
    cluster.reset_app();
    let (have, _) = common::run_timed(&common::rust_driver(), &args, request.as_bytes(), true, delay, &[]);
    std::thread::sleep(std::time::Duration::from_secs(3));
    let rust_state = cluster.dump_app();
    // Neither driver listens for SIGTERM on a direct writable connection: the process ends with the signal, and
    // the server rolls the open transaction back.
    assert_eq!((have.code, have.stdout.lines().count()), (want.code, want.stdout.lines().count()));
    assert_eq!(want.code, None);
    assert!(go_state == before && rust_state == before);
}

/// Tables for reviewed SQL writes.
const SQL_WRITE_FIXTURE: &[&str] = &[
    "CREATE SCHEMA shop",
    "CREATE DOMAIN shop.label AS text CHECK (VALUE <> '')",
    "CREATE TABLE shop.kinds (id integer PRIMARY KEY, small smallint, big bigint, amount numeric(6,2), loose numeric,
       ratio real, precise double precision, flag boolean, note text, short varchar(5), doc json, body jsonb,
       day date, at timestamp(3), seen timestamptz, uid uuid, raw bytea, required text NOT NULL DEFAULT 'r')",
    "CREATE TABLE shop.labels (id integer PRIMARY KEY, tag shop.label)",
    "CREATE TABLE shop.fixed (id integer PRIMARY KEY, code char(3))",
    "INSERT INTO shop.fixed VALUES (1, 'abc')",
    "INSERT INTO shop.labels VALUES (1, 'a')",
    "INSERT INTO shop.kinds (id, small, amount, flag, note, day, uid) VALUES
       (1, 1, 1.50, true, 'one', '2024-01-02', '6f1c1c0e-1d0e-4c55-9d0e-0a1b2c3d4e5f'),
       (2, 2, NULL, false, 'two', NULL, NULL), (3, 2, 3.00, NULL, NULL, '1999-12-31', NULL)",
    "CREATE TABLE shop.parents (id integer PRIMARY KEY, code text UNIQUE)",
    "INSERT INTO shop.parents VALUES (1, 'a'), (2, 'b')",
    "CREATE TABLE shop.children (id integer PRIMARY KEY, parent integer REFERENCES shop.parents ON DELETE CASCADE,
       code text REFERENCES shop.parents (code) ON UPDATE CASCADE)",
    "INSERT INTO shop.children VALUES (1, 1, 'a')",
    "CREATE TABLE shop.computed (id integer PRIMARY KEY, base integer, twice integer GENERATED ALWAYS AS (base * 2) STORED)",
    "INSERT INTO shop.computed (id, base) VALUES (1, 1)",
    "CREATE TABLE shop.numbered (id integer GENERATED ALWAYS AS IDENTITY PRIMARY KEY, name text)",
    "CREATE TABLE shop.keyless (id integer, name text)",
    "CREATE TABLE shop.watched (id integer PRIMARY KEY, name text)",
    "CREATE FUNCTION shop.noop() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'",
    "CREATE TRIGGER watched_noop BEFORE UPDATE ON shop.watched FOR EACH ROW EXECUTE FUNCTION shop.noop()",
    "CREATE TABLE shop.many (id integer PRIMARY KEY, grp integer)",
    "INSERT INTO shop.many SELECT x, x % 2 FROM generate_series(1, 120) x",
    "CREATE TABLE shop.pairs (a integer, b text, value text, PRIMARY KEY (b, a))",
    "INSERT INTO shop.pairs VALUES (1, 'x', 'first')",
];

/// A reviewed SQL write: `apply` is writable with the digest, a review is read-only.
fn sql_write(sql: &str, apply: Option<&str>, parameters: Option<serde_json::Value>) -> serde_json::Value {
    let mut fields = serde_json::json!({
        "sql": sql, "write_environment": null,
        "native_sql_write": {"environment": "development"},
        "source": {"read_only": apply.is_none()},
    });
    if let Some(digest) = apply {
        fields["native_sql_write"]["digest"] = digest.into();
    }
    if let Some(parameters) = parameters {
        fields["parameters"] = parameters;
    }
    fields
}

/// Review `sql` in both drivers, then apply it with the reviewed digest in both, comparing replies and end states.
fn review_and_apply(cluster: &Cluster, sql: &str, parameters: Option<serde_json::Value>) -> Option<(serde_json::Value, serde_json::Value)> {
    let review = reply_of(&compare_staged(cluster, "native-sql-write-review", sql_write(sql, None, parameters.clone()), true, &[])?);
    let digest = review["native_sql_write"]["digest"].as_str().unwrap_or(&"0".repeat(64)).to_owned();
    let applied = reply_of(&compare_staged(cluster, "native-sql-write-apply", sql_write(sql, Some(&digest), parameters), true, &[])?);
    Some((review, applied))
}

#[test]
fn sql_writes_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = template_cluster(SQL_WRITE_FIXTURE) else { return };
    // Statements that apply.
    let applied = [
        "UPDATE shop.kinds SET note = 'uno', short = 'abcde' WHERE id = 1",
        "update SHOP.KINDS set NOTE = 'x' where SMALL = 2 and AMOUNT is null;",
        "UPDATE shop.kinds SET amount = 1234.56, loose = 1e-30, ratio = 0.1, precise = 1e308, big = -9223372036854775808 WHERE id = 2",
        "UPDATE shop.kinds SET flag = FALSE, doc = '{\"a\": [1, 2]}', body = '[{\"b\": null}]' WHERE id = 1",
        "UPDATE shop.kinds SET day = '2024-02-29', at = '2024-01-02 03:04:05.123', seen = '2024-01-02T03:04:05.5+03:00' WHERE id = 3",
        "UPDATE shop.kinds SET uid = '6F1C1C0E-1D0E-4C55-9D0E-0A1B2C3D4E5F', raw = '\\xDEADbeef' WHERE id = 2",
        "UPDATE shop.kinds SET note = NULL WHERE uid = '6f1c1c0e-1d0e-4c55-9d0e-0a1b2c3d4e5f'",
        "INSERT INTO shop.kinds (id, note, required) VALUES (10, 'ten', 'yes')",
        "INSERT INTO shop.kinds (id) VALUES (11)",
        "DELETE FROM shop.kinds WHERE id = 3",
        "DELETE FROM shop.kinds WHERE note IS NOT NULL AND flag IS NULL",
        "DELETE FROM shop.many WHERE grp = 1 AND id = 7",
        "UPDATE shop.pairs SET value = 'changed' WHERE a = 1 AND b = 'x'",
        "INSERT INTO shop.pairs (a, b, value) VALUES (2, 'y', NULL)",
    ];
    for sql in applied {
        let (review, apply) = review_and_apply(&cluster, sql, None).unwrap();
        assert!(review["native_sql_write"]["digest"].is_string(), "{sql}: {review}");
        assert!(apply["native_sql_write"]["rows"].is_number(), "{sql}: {apply}");
    }
    // Statements refused before or after connecting.
    let refused = [
        "UPDATE shop.kinds SET short = 'abcdef' WHERE id = 1",
        "UPDATE shop.kinds SET small = 32768 WHERE id = 1",
        "UPDATE shop.kinds SET small = 1.5 WHERE id = 1",
        "UPDATE shop.kinds SET small = '1' WHERE id = 1",
        "UPDATE shop.kinds SET amount = 12345.6 WHERE id = 1",
        "UPDATE shop.kinds SET amount = 1.005 WHERE id = 1",
        "UPDATE shop.kinds SET ratio = 0.1000000001 WHERE id = 1",
        "UPDATE shop.kinds SET flag = 1 WHERE id = 1",
        "UPDATE shop.kinds SET note = TRUE WHERE id = 1",
        "UPDATE shop.kinds SET note = 5 WHERE id = 1",
        "UPDATE shop.kinds SET doc = '{bad' WHERE id = 1",
        "UPDATE shop.kinds SET body = '\"\\ud800\"' WHERE id = 1",
        "UPDATE shop.kinds SET day = '2023-02-29' WHERE id = 1",
        "UPDATE shop.kinds SET day = '0000-01-01' WHERE id = 1",
        "UPDATE shop.kinds SET at = '2024-01-02 03:04:05.1234' WHERE id = 1",
        "UPDATE shop.kinds SET seen = '2024-01-02 03:04:05' WHERE id = 1",
        "UPDATE shop.kinds SET uid = 'not-a-uuid' WHERE id = 1",
        "UPDATE shop.kinds SET raw = 'deadbeef' WHERE id = 1",
        "UPDATE shop.kinds SET raw = '\\xabc' WHERE id = 1",
        "UPDATE shop.kinds SET required = NULL WHERE id = 1",
        "UPDATE shop.kinds SET id = 5 WHERE id = 1",
        "UPDATE shop.kinds SET missing = 1 WHERE id = 1",
        "UPDATE shop.kinds SET note = 'x' WHERE missing = 1",
        "UPDATE shop.kinds SET note = 'x' WHERE id = 404",
        "INSERT INTO shop.kinds (id, note) VALUES (1, 'dup')",
        "INSERT INTO shop.kinds (note) VALUES ('no key')",
        "INSERT INTO shop.kinds (id, note) VALUES (NULL, 'null key')",
        "INSERT INTO shop.numbered (id, name) VALUES (1, 'x')",
        "INSERT INTO shop.numbered (name) VALUES ('x')",
        "UPDATE shop.computed SET base = 2 WHERE id = 1",
        "UPDATE shop.parents SET code = 'z' WHERE id = 1",
        "DELETE FROM shop.parents WHERE id = 2",
        "UPDATE shop.keyless SET name = 'x' WHERE id = 1",
        "UPDATE shop.watched SET name = 'x' WHERE id = 1",
        "DELETE FROM shop.many WHERE grp = 0",
        "UPDATE shop.absent SET name = 'x' WHERE id = 1",
        "UPDATE shop.labels SET tag = 'b' WHERE id = 1",
        "UPDATE shop.fixed SET code = 'xy' WHERE id = 1",
        "UPDATE public.kinds SET note = 'x' WHERE id = 1",
        "UPDATE shop.kinds SET note = 'x' WHERE id = 1 OR id = 2",
        "SELECT 1",
        "",
    ];
    for sql in refused {
        let review = reply_of(&compare_staged(&cluster, "native-sql-write-review", sql_write(sql, None, None), true, &[]).unwrap());
        compare_staged(&cluster, "native-sql-write-apply", sql_write(sql, Some(&"0".repeat(64)), None), true, &[]);
        assert!(review.get("native_sql_write").is_none() || sql.contains("404") || sql.contains("many") || sql.contains("children"), "{sql}: {review}");
    }
    // Parameters: discovery, binding, kinds and refusals.
    let with = "UPDATE shop.kinds SET note = {{note}}, amount = {{amount}}, small = {{small}}, flag = {{flag}} WHERE id = {{id}}";
    let values = serde_json::json!({
        "note": {"kind": "text", "text": "<p>&"}, "amount": {"kind": "real", "text": "+.5"},
        "small": {"kind": "integer", "text": "+7"}, "flag": {"kind": "boolean", "text": "true"}, "id": {"kind": "integer", "text": "1"},
    });
    let required = reply_of(&compare_staged(&cluster, "native-sql-write-review", sql_write(with, None, None), true, &[]).unwrap());
    assert_eq!(required["required_parameters"], serde_json::json!(["note", "amount", "small", "flag", "id"]));
    let (_, apply) = review_and_apply(&cluster, with, Some(values.clone())).unwrap();
    assert!(apply["native_sql_write"]["rows"].is_number(), "{apply}");
    review_and_apply(&cluster, "UPDATE shop.kinds SET note = {{v}} WHERE id = 2", Some(serde_json::json!({"v": {"kind": "null"}})));
    let mut changed = values.clone();
    for (name, value) in [
        ("small", serde_json::json!({"kind": "integer", "text": "1.5"})),
        ("amount", serde_json::json!({"kind": "real", "text": "1e400"})),
        ("flag", serde_json::json!({"kind": "boolean", "text": "yes"})),
        ("note", serde_json::json!({"kind": "blob", "text": "x"})),
        ("id", serde_json::json!({"kind": "null"})),
        ("small", serde_json::json!({"kind": "integer", "text": "99999"})),
        ("note", serde_json::json!({"kind": "integer", "text": "1"})),
    ] {
        changed = values.clone();
        changed[name] = value;
        compare_staged(&cluster, "native-sql-write-review", sql_write(with, None, Some(changed.clone())), true, &[]);
    }
    let mut extra = values.clone();
    extra["other"] = serde_json::json!({"kind": "text", "text": "x"});
    compare_staged(&cluster, "native-sql-write-review", sql_write(with, None, Some(extra)), true, &[]);
    compare_staged(&cluster, "native-sql-write-apply", sql_write(with, Some(&"0".repeat(64)), None), true, &[]);
    compare_staged(
        &cluster,
        "native-sql-write-review",
        sql_write("DELETE FROM shop.kinds WHERE id = 1", None, Some(serde_json::json!({"x": {"kind": "text", "text": ""}}))),
        true,
        &[],
    );
    let _ = changed;
    // Request checks, the object, the environment and the policy.
    let fixed = "UPDATE shop.kinds SET note = 'x' WHERE id = 1";
    let mut cases = Vec::new();
    let mut case = |edit: &dyn Fn(&mut serde_json::Value), apply: bool| {
        let mut fields = sql_write(fixed, apply.then_some(&"0".repeat(64)).map(String::as_str), None);
        edit(&mut fields);
        cases.push((if apply { "native-sql-write-apply" } else { "native-sql-write-review" }, fields));
    };
    case(&|fields| fields["source"]["read_only"] = false.into(), false);
    case(&|fields| fields["source"]["read_only"] = true.into(), true);
    case(&|fields| fields["native_sql_write"]["environment"] = "production".into(), false);
    case(&|fields| fields["native_sql_write"]["environment"] = "production".into(), true);
    case(&|fields| fields["native_sql_write"]["digest"] = "0".repeat(64).into(), false);
    case(&|fields| fields["native_sql_write"]["digest"] = "A".repeat(64).into(), true);
    case(&|fields| fields["native_sql_write"] = serde_json::Value::Null, false);
    case(&|fields| fields["native_sql_write"] = serde_json::Value::Null, true);
    case(&|fields| fields["object"] = serde_json::json!({"schema": "shop", "name": "kinds", "kind": "table"}), false);
    case(&|fields| fields["object"] = serde_json::json!({"schema": "shop", "name": "other", "kind": "table"}), false);
    case(&|fields| fields["sql"] = "x".repeat(128 * 1024 + 1).into(), false);
    for (operation, fields) in cases {
        compare_staged(&cluster, operation, fields, true, &[]);
    }
    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join("staging.json");
    std::fs::write(&staging, r#"{"version":1,"allowed_write_environments":["staging"]}"#).unwrap();
    let env = [("DATAFLECT_DATABASE_POLICY", staging.to_str().unwrap())];
    let reply = reply_of(&compare_staged(&cluster, "native-sql-write-apply", sql_write(fixed, Some(&"0".repeat(64)), None), true, &env).unwrap());
    assert_eq!(reply["policy_denied"], true);
    compare_staged(&cluster, "native-sql-write-review", sql_write(fixed, None, None), true, &env);
    let mut bad = sql_write(fixed, Some(&"0".repeat(64)), None);
    bad["native_sql_write"]["environment"] = "production".into();
    compare_staged(&cluster, "native-sql-write-apply", bad, true, &env);
}

impl Cluster {
    /// Hold `table` in `app` from another session for `seconds`.
    fn hold(&self, table: &str, seconds: u32) -> std::process::Child {
        let locker = Command::new(self.bin.join("psql"))
            .env("PGPASSWORD", "secret")
            .args(["-X", "-q", "-h"])
            .arg(self.dir.path())
            .args(["-p", &self.port.to_string(), "-U", "postgres", "-d", "app", "-c"])
            .arg(format!("BEGIN; LOCK TABLE {table} IN ACCESS EXCLUSIVE MODE; SELECT pg_sleep({seconds}); COMMIT"))
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(700));
        locker
    }
}

#[test]
fn interrupted_sql_writes_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = template_cluster(SQL_WRITE_FIXTURE) else { return };
    let go = common::reference();
    let sql = "UPDATE shop.kinds SET note = 'x' WHERE id = 1";
    let review = reply_of(&compare_staged(&cluster, "native-sql-write-review", sql_write(sql, None, None), true, &[]).unwrap());
    let digest = review["native_sql_write"]["digest"].as_str().unwrap().to_owned();
    // A held table: the lock timeout without a signal, SIGTERM on the read-only review, and SIGTERM ending the
    // writable apply's process.
    for (operation, fields, sigterm) in [
        ("native-sql-write-review", sql_write(sql, None, None), None),
        ("native-sql-write-review", sql_write(sql, None, None), Some(std::time::Duration::from_millis(1000))),
        ("native-sql-write-apply", sql_write(sql, Some(&digest), None), Some(std::time::Duration::from_millis(1000))),
    ] {
        let request = staged_request(&cluster, operation, &fields);
        let args = ["--native-protocol=32", operation];
        let mut runs = Vec::new();
        for (driver, answer_here) in [(go.clone(), false), (common::rust_driver(), true)] {
            cluster.reset_app();
            let mut locker = cluster.hold("shop.kinds", 7);
            let (outcome, _) = common::run_timed(&driver, &args, request.as_bytes(), answer_here, sigterm, &[]);
            locker.wait().unwrap();
            runs.push((outcome, cluster.dump_app()));
        }
        assert_eq!(runs[1].0, runs[0].0, "{operation} {sigterm:?}");
        assert!(runs[1].1 == runs[0].1);
        let expected = match (operation, sigterm) {
            (_, None) => Some("{\"native_sql_write_issue\":{\"code\":\"unsupported_target\"}}"),
            ("native-sql-write-review", Some(_)) => Some("{\"native_sql_write_issue\":{\"code\":\"cancelled\"}}"),
            _ => None,
        };
        assert_eq!(runs[0].0.stdout.lines().nth(1), expected, "{operation} {sigterm:?}");
    }
}

/// A source namespace with columns added at the end of tables the target namespace also has.
const MIGRATION_FIXTURE: &[&str] = &[
    "CREATE SCHEMA src",
    "CREATE SCHEMA dst",
    "CREATE TABLE src.t1 (id integer PRIMARY KEY, name text, amount numeric(10,2), at timestamptz(3), flag boolean,
       counter integer NOT NULL DEFAULT 0, big bigint NOT NULL DEFAULT -5, huge bigint NOT NULL DEFAULT 3000000000, doc jsonb,
       plain timestamp, ratio double precision, raw bytea)",
    "CREATE TABLE dst.t1 (id integer PRIMARY KEY, name text)",
    "INSERT INTO dst.t1 VALUES (1, 'one'), (2, 'two')",
    "CREATE TABLE src.t2 (id integer PRIMARY KEY, u uuid, d date, small smallint NOT NULL DEFAULT -1, j json, r real)",
    "CREATE TABLE dst.t2 (id integer PRIMARY KEY)",
    "CREATE TABLE src.same (id integer PRIMARY KEY)",
    "CREATE TABLE dst.same (id integer PRIMARY KEY)",
    "CREATE TABLE src.texts (id integer PRIMARY KEY, body text, wide numeric)",
    "CREATE TABLE dst.texts (id integer PRIMARY KEY)",
    "CREATE TABLE src.checked (id integer PRIMARY KEY, n integer CHECK (n > 0))",
    "CREATE TABLE dst.checked (id integer PRIMARY KEY)",
    "CREATE TABLE src.only_source (id integer PRIMARY KEY, n integer)",
    "CREATE TABLE src.reordered (id integer PRIMARY KEY, a text, b text)",
    "CREATE TABLE dst.reordered (id integer PRIMARY KEY, b text)",
    "CREATE TABLE src.parent (id integer PRIMARY KEY)",
    "CREATE TABLE dst.parent (id integer PRIMARY KEY)",
    "CREATE TABLE src.child (id integer PRIMARY KEY, parent integer REFERENCES src.parent, n integer)",
    "CREATE TABLE dst.child (id integer PRIMARY KEY, parent integer REFERENCES dst.parent)",
    "CREATE TABLE src.\"Odd \"\"name\"\"\" (id integer PRIMARY KEY, \"new <col>\" integer)",
    "CREATE TABLE dst.\"Odd \"\"name\"\"\" (id integer PRIMARY KEY)",
];

/// The connection fields of the migration source: the same database, read-only.
fn migration_source(cluster: &Cluster) -> serde_json::Value {
    serde_json::json!({
        "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": "app",
        "user": "postgres", "password": "secret", "ca_certificate_pem": cluster.ca("ca"), "read_only": true,
    })
}

/// A `native_migration` request field.
fn migration_fields(cluster: &Cluster, steps: &serde_json::Value, digest: Option<&str>) -> serde_json::Value {
    let mut input = serde_json::json!({
        "source": migration_source(cluster), "source_schema": "src", "target_schema": "dst",
        "environment": "development", "steps": steps,
    });
    if let Some(digest) = digest {
        input["digest"] = digest.into();
    }
    serde_json::json!({"write_environment": null, "source": {"read_only": digest.is_none()}, "native_migration": input})
}

/// The tables of a namespace's snapshot, as the Rust driver reads it on a fresh `app`.
fn migration_snapshot(cluster: &Cluster, schema: &str) -> serde_json::Value {
    let request = staged_request(
        cluster,
        "native-schema-snapshot",
        &serde_json::json!({"write_environment": null, "schema_name": schema, "source": {"read_only": true}}),
    );
    let outcome = common::run_timed(&common::rust_driver(), &["--native-protocol=32", "native-schema-snapshot"], request.as_bytes(), true, None, &[]).0;
    reply_of(&outcome.stdout)["snapshot"]["tables"].clone()
}

/// The steps the app derives from both snapshots for `tables`: each column the source table has after the target's.
fn migration_steps(cluster: &Cluster, tables: &[&str]) -> serde_json::Value {
    cluster.reset_app();
    steps_between(&migration_snapshot(cluster, "src"), &migration_snapshot(cluster, "dst"), tables)
}

/// The steps for `tables` between the table lists of two snapshots: each column the source table has after the
/// target's.
fn steps_between(source: &serde_json::Value, target: &serde_json::Value, tables: &[&str]) -> serde_json::Value {
    use sha2::Digest;
    let (source, target) = (source.clone(), target.clone());
    let find = |snapshot: &serde_json::Value, name: &str| snapshot.as_array().unwrap().iter().find(|table| table["object"]["name"] == name).cloned();
    let witness = |proof: &serde_json::Value| {
        let mut hash = sha2::Sha256::new();
        hash.update(b"codeyard-native-migration-append-v1");
        hash.update(proof["structure"].as_str().unwrap_or_default().as_bytes());
        for column in proof["columns"].as_array().into_iter().flatten() {
            hash.update(column["declaration"].as_str().unwrap().as_bytes());
        }
        hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect::<String>()
    };
    let mut steps = Vec::new();
    for name in tables {
        let want = find(&source, name).unwrap_or_else(|| panic!("{name} in src"));
        let n = find(&target, name).map_or(0, |got| got["columns"].as_array().unwrap().len());
        let got_proof = find(&target, name).map(|got| got["migration_append"].clone()).unwrap_or_default();
        let proof = &want["migration_append"];
        for (index, column) in want["columns"].as_array().unwrap().iter().enumerate().skip(n) {
            let added = &proof["columns"][index];
            let mut step = serde_json::json!({
                "table": name, "column": column["name"], "add_type": added["add_type"].as_str().unwrap_or("pg_integer"),
                "data_type": column["type"], "source_witness": witness(proof), "target_witness": witness(&got_proof),
            });
            if let Some(value) = added["add_default"].as_str() {
                step["add_default"] = value.into();
            }
            steps.push(step);
        }
    }
    serde_json::Value::Array(steps)
}

/// One driver's answer to a migration request on the current `app`.
fn migration_run(
    cluster: &Cluster,
    rust: bool,
    operation: &str,
    fields: &serde_json::Value,
    env: &[(&str, &str)],
    sigterm: Option<std::time::Duration>,
) -> common::Outcome {
    let driver = if rust { common::rust_driver() } else { common::reference() };
    let request = staged_request(cluster, operation, fields);
    common::run_timed(&driver, &["--native-protocol=32", operation], request.as_bytes(), rust, sigterm, env).0
}

/// Review `steps` in both drivers on one `app` (the digest binds the database's identity), then apply them in each
/// driver on a fresh `app` with the other driver's review digest. Returns the Go review and apply replies.
fn review_and_apply_migration(cluster: &Cluster, steps: &serde_json::Value, env: &[(&str, &str)]) -> (serde_json::Value, serde_json::Value) {
    let fields = migration_fields(cluster, steps, None);
    cluster.reset_app();
    let want = migration_run(cluster, false, "native-migration-review", &fields, env, None);
    let have = migration_run(cluster, true, "native-migration-review", &fields, env, None);
    assert_eq!((have.code, &have.stdout), (want.code, &want.stdout), "{fields}");
    let review = reply_of(&want.stdout);
    let mut applies = Vec::new();
    for rust in [false, true] {
        cluster.reset_app();
        let reviewed = reply_of(&migration_run(cluster, !rust, "native-migration-review", &fields, env, None).stdout);
        let digest = reviewed["native_migration"]["digest"].as_str().map_or("0".repeat(64), str::to_owned);
        let outcome = migration_run(cluster, rust, "native-migration-apply", &migration_fields(cluster, steps, Some(&digest)), env, None);
        applies.push((outcome, cluster.dump_app()));
    }
    assert_eq!((applies[1].0.code, &applies[1].0.stdout), (applies[0].0.code, &applies[0].0.stdout), "{fields}");
    assert!(applies[1].1 == applies[0].1, "{fields}: the end states differ");
    (review, reply_of(&applies[0].0.stdout))
}

#[test]
fn migrations_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = template_cluster(MIGRATION_FIXTURE) else { return };
    // Migrations that apply.
    for tables in [&["t1", "t2"][..], &["t1"], &["t2"], &["Odd \"name\""], &["child"]] {
        let steps = migration_steps(&cluster, tables);
        let (review, apply) = review_and_apply_migration(&cluster, &steps, &[]);
        assert!(review["native_migration"]["statements"].is_array(), "{tables:?}: {review}");
        assert!(apply["native_migration"]["applied"].is_number(), "{tables:?}: {apply}");
    }
    // Plans the snapshots do not prove, or steps that do not match them.
    let all = migration_steps(&cluster, &["t1", "t2"]);
    let mut cases: Vec<serde_json::Value> = Vec::new();
    cases.push(serde_json::Value::Array(all.as_array().unwrap()[..2].to_vec()));
    let mut reversed = all.as_array().unwrap().clone();
    reversed.reverse();
    cases.push(serde_json::Value::Array(reversed));
    let mut tampered = all.clone();
    tampered[0]["source_witness"] = "0".repeat(64).into();
    cases.push(tampered);
    let mut tampered = all.clone();
    tampered[0]["data_type"] = "numeric(10,3)".into();
    cases.push(tampered);
    let mut tampered = all.clone();
    tampered[3]["add_default"] = "1".into();
    cases.push(tampered);
    let mut tampered = all.clone();
    tampered[0]["column"] = "other".into();
    cases.push(tampered);
    let witness = all[0]["source_witness"].clone();
    let step = |table: &str, column: &str, add_type: &str, data_type: &str| serde_json::json!({"table": table, "column": column, "add_type": add_type, "data_type": data_type, "source_witness": witness, "target_witness": witness});
    for (table, column, add_type, data_type) in [
        ("same", "x", "pg_integer", "integer"),
        ("checked", "n", "pg_integer", "integer"),
        ("only_source", "n", "pg_integer", "integer"),
        ("reordered", "a", "pg_boolean", "boolean"),
        ("absent", "n", "pg_integer", "integer"),
        ("texts", "wide", "pg_numeric", "numeric(10,2)"),
    ] {
        cases.push(serde_json::json!([step(table, column, add_type, data_type)]));
    }
    cases.push(migration_steps(&cluster, &["checked"]));
    cases.push(migration_steps(&cluster, &["reordered"]));
    for steps in &cases {
        review_and_apply_migration(&cluster, steps, &[]);
    }
    // Requests Go refuses before connecting.
    let steps = migration_steps(&cluster, &["t1"]);
    let mut requests = Vec::new();
    let mut case = |edit: &dyn Fn(&mut serde_json::Value), apply: bool| {
        let mut fields = migration_fields(&cluster, &steps, apply.then(|| "0".repeat(64)).as_deref());
        edit(&mut fields);
        requests.push((if apply { "native-migration-apply" } else { "native-migration-review" }, fields));
    };
    case(&|fields| fields["source"]["read_only"] = false.into(), false);
    case(&|fields| fields["source"]["read_only"] = true.into(), true);
    case(&|fields| fields["native_migration"]["source"]["read_only"] = false.into(), false);
    case(&|fields| fields["native_migration"]["target_schema"] = "src".into(), false);
    case(&|fields| fields["native_migration"]["environment"] = "production".into(), false);
    case(&|fields| fields["native_migration"]["environment"] = "".into(), true);
    case(&|fields| fields["native_migration"]["digest"] = "0".repeat(64).into(), false);
    case(&|fields| fields["native_migration"]["digest"] = "A".repeat(64).into(), true);
    case(&|fields| fields["native_migration"]["steps"] = serde_json::json!([]), false);
    case(&|fields| fields["native_migration"]["steps"] = serde_json::Value::Array(vec![fields["native_migration"]["steps"][0].clone(); 51]), false);
    case(&|fields| fields["native_migration"]["steps"][1] = fields["native_migration"]["steps"][0].clone(), false);
    case(&|fields| fields["native_migration"]["steps"][0]["table"] = "x".repeat(64).into(), false);
    case(&|fields| fields["native_migration"]["steps"][0]["column"] = "a\u{85}b".into(), false);
    case(&|fields| fields["native_migration"]["steps"][0]["add_type"] = "pg_text".into(), false);
    case(&|fields| fields["native_migration"]["steps"][0]["add_default"] = "1".into(), false);
    case(&|fields| fields["native_migration"]["steps"][0]["target_witness"] = "g".repeat(64).into(), false);
    case(&|fields| fields["native_migration"]["source_schema"] = "".into(), false);
    case(&|fields| fields["native_migration"]["source"]["port"] = 1.into(), false);
    case(&|fields| fields["native_migration"]["source"]["host"] = "[::1".into(), false);
    case(&|fields| fields["native_migration"]["target_schema"] = "missing".into(), false);
    case(&|fields| fields["native_migration"]["source_schema"] = "missing".into(), false);
    case(&|fields| fields["native_migration"]["source"]["password"] = "wrong".into(), false);
    case(&|fields| fields["source"]["password"] = "wrong".into(), true);
    case(&|fields| fields["object"] = serde_json::json!({"schema": "dst", "name": "t1", "kind": "table"}), false);
    for (operation, fields) in requests {
        // Go refuses any field besides the migration; this program leaves those requests to it.
        let here = fields.get("object").is_none();
        compare_staged(&cluster, operation, fields, here, &[]);
    }
    // The managed policy, for the review and the apply.
    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join("staging.json");
    std::fs::write(&staging, r#"{"version":1,"allowed_write_environments":["staging"]}"#).unwrap();
    let (review, apply) = review_and_apply_migration(&cluster, &steps, &[("DATAFLECT_DATABASE_POLICY", staging.to_str().unwrap())]);
    assert_eq!((review["policy_denied"].clone(), apply["policy_denied"].clone()), (true.into(), true.into()));
    let mut fields = migration_fields(&cluster, &steps, None);
    fields["native_migration"]["environment"] = "staging".into();
    let env = [("DATAFLECT_DATABASE_POLICY", staging.to_str().unwrap())];
    cluster.reset_app();
    let want = migration_run(&cluster, false, "native-migration-review", &fields, &env, None);
    assert_eq!(migration_run(&cluster, true, "native-migration-review", &fields, &env, None).stdout, want.stdout);
    assert!(reply_of(&want.stdout)["native_migration"]["digest"].is_string());
    // An enabled event trigger stops both.
    cluster.psql_in("pristine", "CREATE FUNCTION public.ddl_noop() RETURNS event_trigger LANGUAGE plpgsql AS 'BEGIN END'");
    cluster.psql_in("pristine", "CREATE EVENT TRIGGER ddl_noop ON ddl_command_start EXECUTE FUNCTION public.ddl_noop()");
    let (review, _) = review_and_apply_migration(&cluster, &steps, &[]);
    assert_eq!(review["native_migration_issue"]["code"], "event_triggers");
}

#[test]
fn interrupted_migrations_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = template_cluster(MIGRATION_FIXTURE) else { return };
    let steps = migration_steps(&cluster, &["t1"]);
    // A held table: the apply's own lock timeout, and SIGTERM while it waits.
    for sigterm in [None, Some(std::time::Duration::from_millis(1000))] {
        let mut runs = Vec::new();
        for rust in [false, true] {
            cluster.reset_app();
            let reviewed = reply_of(&migration_run(&cluster, !rust, "native-migration-review", &migration_fields(&cluster, &steps, None), &[], None).stdout);
            let digest = reviewed["native_migration"]["digest"].as_str().unwrap().to_owned();
            let mut locker = cluster.hold("dst.t1", 4);
            let outcome = migration_run(&cluster, rust, "native-migration-apply", &migration_fields(&cluster, &steps, Some(&digest)), &[], sigterm);
            locker.wait().unwrap();
            runs.push((outcome, cluster.dump_app()));
        }
        assert_eq!(runs[1].0, runs[0].0, "{sigterm:?}");
        assert!(runs[1].1 == runs[0].1);
        let code = if sigterm.is_some() { "cancelled" } else { "lock_unavailable" };
        assert_eq!(reply_of(&runs[0].0.stdout)["native_migration_issue"]["code"], code);
    }
}

#[test]
fn migrations_through_a_bastion_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = template_cluster(MIGRATION_FIXTURE) else { return };
    let Some(bastion) = Bastion::start() else { return };
    let config = bastion.config();
    let env = [("DATAFLECT_SSH_CONFIG", config.as_str())];
    let steps = migration_steps(&cluster, &["t1", "t2"]);
    // Both connections, then only the target or only the source, through the jump host: the digest binds each route.
    for (target, source) in [(true, true), (true, false), (false, true)] {
        let mut fields = migration_fields(&cluster, &steps, None);
        if target {
            fields["source"]["ssh_bastion"] = "jump".into();
        }
        if source {
            fields["native_migration"]["source"]["ssh_bastion"] = "jump".into();
        }
        cluster.reset_app();
        let want = migration_run(&cluster, false, "native-migration-review", &fields, &env, None);
        assert_eq!(migration_run(&cluster, true, "native-migration-review", &fields, &env, None).stdout, want.stdout);
        let digest = reply_of(&want.stdout)["native_migration"]["digest"].as_str().unwrap().to_owned();
        let mut apply = fields.clone();
        apply["source"]["read_only"] = false.into();
        apply["native_migration"]["digest"] = digest.into();
        let have = migration_run(&cluster, true, "native-migration-apply", &apply, &env, None);
        assert_eq!(reply_of(&have.stdout)["native_migration"]["applied"], 15, "{}", have.stdout);
        // A digest reviewed over another route is stale.
        cluster.reset_app();
        let mut other = apply.clone();
        other["source"].as_object_mut().unwrap().remove("ssh_bastion");
        other["native_migration"]["source"]["ssh_bastion"] = "jump".into();
        let want = migration_run(&cluster, false, "native-migration-apply", &other, &env, None);
        assert_eq!(migration_run(&cluster, true, "native-migration-apply", &other, &env, None).stdout, want.stdout);
    }
}

/// Tables a document can be imported into.
const IMPORT_FIXTURE: &[&str] = &[
    "CREATE SCHEMA shop",
    "CREATE TABLE shop.items (id integer PRIMARY KEY, name text NOT NULL, price numeric(8,2), qty smallint, ratio real,
       score double precision, flag boolean, born date, at timestamp(3), seen timestamptz, uid uuid, doc jsonb, raw bytea,
       short varchar(4), code char(2), made timestamp DEFAULT '2000-01-01', twice integer GENERATED ALWAYS AS (id * 2) STORED, addr inet)",
    "INSERT INTO shop.items (id, name) VALUES (1, 'existing')",
    "CREATE TABLE shop.copy (id bigint, x double precision, t text, b bytea)",
    "CREATE TABLE shop.serial_copy (id bigserial, t text)",
    "CREATE TABLE shop.needs_inet (id integer, addr inet NOT NULL)",
    "CREATE TABLE shop.watched (id integer PRIMARY KEY)",
    "CREATE FUNCTION shop.noop() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'",
    "CREATE TRIGGER watched_noop BEFORE INSERT ON shop.watched FOR EACH ROW EXECUTE FUNCTION shop.noop()",
    "CREATE VIEW shop.names AS SELECT id, name FROM shop.items",
];

fn import_object(name: &str) -> serde_json::Value {
    serde_json::json!({"schema": "shop", "name": name, "kind": "table"})
}

/// An import request's fields: `document` in base64, each named field mapped to the column of the same name.
fn import_fields(operation: &str, table: &str, format: &str, document: &[u8], mapping: Option<&[&str]>, digest: Option<&str>) -> serde_json::Value {
    use base64::Engine;
    let mut input = serde_json::json!({
        "format": format, "contents": base64::engine::general_purpose::STANDARD.encode(document), "environment": "development",
    });
    if let Some(names) = mapping {
        input["mapping"] = names.iter().map(|name| serde_json::json!({"source": name, "target": name})).collect();
    }
    if let Some(digest) = digest {
        input["digest"] = digest.into();
    }
    serde_json::json!({
        "write_environment": null, "object": import_object(table), "native_import": input,
        "source": {"read_only": operation != "native-import-apply"},
    })
}

const ITEM_FIELDS: &[&str] = &["id", "name", "price", "qty", "ratio", "score", "flag", "born", "at", "seen", "uid", "doc", "raw", "short"];

/// Preview `fields` in both drivers, then apply them with the reviewed digest in both. Returns both replies.
fn preview_and_apply(cluster: &Cluster, preview: serde_json::Value, env: &[(&str, &str)]) -> (serde_json::Value, serde_json::Value) {
    let reviewed = reply_of(&compare_staged(cluster, "native-import-preview", preview.clone(), true, env).unwrap());
    let digest = reviewed["native_import"]["digest"].as_str().map_or("0".repeat(64), str::to_owned);
    let mut apply = preview;
    apply["source"]["read_only"] = false.into();
    apply["native_import"]["digest"] = digest.into();
    let applied = reply_of(&compare_staged(cluster, "native-import-apply", apply, true, env).unwrap());
    (reviewed, applied)
}

#[test]
fn imports_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = template_cluster(IMPORT_FIXTURE) else { return };
    let header = ITEM_FIELDS.join(",");
    let csv_good = format!(
        "\u{feff}{header}\r\n\
         2,plain,12.5,3,0.25,1e300,TRUE,2024-02-29,2024-01-02 03:04:05.123,2024-01-02T03:04:05+03:00,6F1C1C0E-1D0E-4C55-9D0E-0A1B2C3D4E5F,\"{{\"\"a\"\": [1]}}\",\\N,abcd\n\
         3,\"comma, and \"\"quote\"\"\n line\",\\N,\\N,\\N,\\N,false,2024-01-02T00:00:00Z,2024-01-02T03:04:05.5Z,2024-01-02 03:04:05.25Z,\\N,\\N,\\N,\\E\n\
         4,\"\\Q\"\"tab\\there \\u00e9\"\"\",-0.5,-32768,-1.5e-10,-0,False,1999-12-31,2024-01-02T03:04:05,2024-01-02T03:04:05.999999Z,\\N,null,\\N,\\\\ab\n"
    );
    let jsonl_good = concat!(
        r#"{"id": 5, "name": "json", "price": 1.25, "qty": 7, "ratio": 0.5, "score": -2e-5, "flag": true, "born": "2020-01-01", "at": "2020-01-01 00:00:00", "seen": "2020-01-01T00:00:00Z", "uid": null, "doc": "{\"k\": \"v\"}", "raw": {"$binary": "AAEC"}, "short": "é\u00e9"}"#,
        "\n",
        r#"{"short": null, "raw": null, "doc": null, "uid": "6f1c1c0e-1d0e-4c55-9d0e-0a1b2c3d4e5f", "seen": null, "at": null, "born": null, "flag": null, "score": 1, "ratio": 3, "qty": null, "price": 100, "name": "<&>", "id": 6}"#,
        "\r\n",
    );
    // Documents that import.
    for (format, document) in [("csv", csv_good.as_bytes()), ("jsonl", jsonl_good.as_bytes())] {
        for operation in ["native-import-inspect", "native-import-preview"] {
            let mapping = (operation != "native-import-inspect").then_some(ITEM_FIELDS);
            compare_staged(&cluster, operation, import_fields(operation, "items", format, document, mapping, None), true, &[]);
        }
        let (preview, apply) = preview_and_apply(&cluster, import_fields("native-import-preview", "items", format, document, Some(ITEM_FIELDS), None), &[]);
        assert!(preview["native_import"]["digest"].is_string(), "{preview}");
        assert!(apply["native_import"]["rows"].is_number(), "{apply}");
    }
    // A mapping of some fields, in another order and to other names.
    let mut fields = import_fields("native-import-preview", "items", "csv", b"a,b,c\n7,x,1\n8,y,2\n", None, None);
    fields["native_import"]["mapping"] =
        serde_json::json!([{"source": "b", "target": "name"}, {"source": "a", "target": "id"}, {"source": "c", "target": "qty"}]);
    preview_and_apply(&cluster, fields, &[]);
    // Documents and cells refused.
    let one = |cells: &str| format!("id,name,price,qty,flag,born,at,seen,uid,doc,raw,short,ratio\n{cells}\n");
    let mut refused: Vec<(&str, String)> = vec![
        ("csv", one("9,x,abc,1,true,2024-01-01,\\N,\\N,\\N,\\N,\\N,\\N,\\N")),
        ("csv", one("9,x,1.234,1,true,2024-01-01,\\N,\\N,\\N,\\N,\\N,\\N,\\N")),
        ("csv", one("9,x,1,40000,true,2024-01-01,\\N,\\N,\\N,\\N,\\N,\\N,\\N")),
        ("csv", one("9,x,1,1,yes,2024-01-01,\\N,\\N,\\N,\\N,\\N,\\N,\\N")),
        ("csv", one("9,x,1,1,true,2023-02-29,\\N,\\N,\\N,\\N,\\N,\\N,\\N")),
        ("csv", one("9,x,1,1,true,\\N,2024-01-01 00:00:00.1234,\\N,\\N,\\N,\\N,\\N,\\N")),
        ("csv", one("9,x,1,1,true,\\N,\\N,2024-01-01 00:00:00,\\N,\\N,\\N,\\N,\\N")),
        ("csv", one("9,x,1,1,true,\\N,\\N,\\N,nope,\\N,\\N,\\N,\\N")),
        ("csv", one("9,x,1,1,true,\\N,\\N,\\N,\\N,{bad,\\N,\\N,\\N")),
        ("csv", one("9,x,1,1,true,\\N,\\N,\\N,\\N,\\N,beef,\\N,\\N")),
        ("csv", one("9,x,1,1,true,\\N,\\N,\\N,\\N,\\N,\\N,abcde,\\N")),
        ("csv", one("9,x,1,1,true,\\N,\\N,\\N,\\N,\\N,\\N,\\N,0.1000000001")),
        ("csv", one("9,\\N,1,1,true,\\N,\\N,\\N,\\N,\\N,\\N,\\N,\\N")),
        ("csv", one("9,\\Qbad,1,1,true,\\N,\\N,\\N,\\N,\\N,\\N,\\N,\\N")),
        ("csv", one("9,\\Q\"\\x00\",1,1,true,\\N,\\N,\\N,\\N,\\N,\\N,\\N,\\N")),
        ("csv", one("9,x\"y,1,1,true,\\N,\\N,\\N,\\N,\\N,\\N,\\N,\\N")),
        ("csv", one("9,x,1")),
        ("csv", "id,id\n1,2\n".into()),
        ("csv", "id,\n1,2\n".into()),
        ("csv", "id,name\n".into()),
        ("csv", "\n\n".into()),
        ("csv", "id,name\n9,\"open\n".into()),
        ("jsonl", "{\"id\": 9, \"name\": \"x\", \"id\": 9}\n".into()),
        ("jsonl", "{\"id\": [9], \"name\": \"x\"}\n".into()),
        ("jsonl", "{\"id\": 9, \"name\": {\"a\": 1}}\n".into()),
        ("jsonl", "{\"id\": 9, \"name\": \"x\"}\n{\"id\": 10}\n".into()),
        ("jsonl", "{\"id\": 9, \"name\": \"x\"}\n{\"id\": 10, \"nam\": \"y\"}\n".into()),
        ("jsonl", "{\"id\": 9, \"name\": 5}\n".into()),
        ("jsonl", "{\"id\": \"9\", \"name\": \"x\"}\n".into()),
        ("jsonl", "{\"id\": 9.5, \"name\": \"x\"}\n".into()),
        ("jsonl", "{\"id\": 9, \"name\": \"x\"}\n\n".into()),
        ("jsonl", "{\"id\": 9, \"name\": \"x\"} trailing\n".into()),
        ("jsonl", "{\"id\": 9, \"name\": \"\\ud800\"}\n".into()),
        ("jsonl", "{\"id\": 9, \"name\": \"x\", \"raw\": {\"$binary\": \"AA=\"}}\n".into()),
        ("jsonl", "{\"id\": 1, \"name\": \"duplicate key\"}\n".into()),
    ];
    let many: String = (0..10_001).map(|index| format!("{{\"id\": {}, \"name\": \"n\"}}\n", index + 100)).collect();
    refused.push(("jsonl", many));
    for (format, document) in &refused {
        let names: Vec<String> = if *format == "csv" {
            document.trim_start_matches('\n').lines().next().unwrap_or_default().split(',').map(str::to_owned).collect()
        } else {
            vec!["id".into(), "name".into()]
        };
        let names: Vec<&str> = names.iter().map(String::as_str).filter(|name| ITEM_FIELDS.contains(name)).collect();
        let names = if names.is_empty() { vec!["id", "name"] } else { names };
        let names: Vec<&str> = names.into_iter().fold(Vec::new(), |mut seen, name| {
            if !seen.contains(&name) {
                seen.push(name);
            }
            seen
        });
        preview_and_apply(&cluster, import_fields("native-import-preview", "items", format, document.as_bytes(), Some(&names), None), &[]);
    }
    // Mappings refused.
    let doc = b"id,name,twice,addr\n9,x,1,1.2.3.4\n";
    for mapping in [
        serde_json::json!([{"source": "id", "target": "id"}, {"source": "nope", "target": "name"}]),
        serde_json::json!([{"source": "id", "target": "id"}, {"source": "name", "target": "nope"}]),
        serde_json::json!([{"source": "id", "target": "id"}, {"source": "name", "target": "id"}]),
        serde_json::json!([{"source": "id", "target": "id"}, {"source": "id", "target": "name"}]),
        serde_json::json!([{"source": "id", "target": "id"}, {"source": "name", "target": "name"}, {"source": "twice", "target": "twice"}]),
        serde_json::json!([{"source": "id", "target": "id"}, {"source": "name", "target": "name"}, {"source": "addr", "target": "addr"}]),
        serde_json::json!([{"source": "id", "target": "id"}]),
        serde_json::json!([]),
    ] {
        let mut fields = import_fields("native-import-preview", "items", "csv", doc, None, None);
        fields["native_import"]["mapping"] = mapping;
        compare_staged(&cluster, "native-import-preview", fields, true, &[]);
    }
    // Request checks, other tables and the policy.
    let good = |operation: &str| {
        import_fields(operation, "items", "csv", b"id,name\n9,x\n", (operation != "native-import-inspect").then_some(&["id", "name"][..]), None)
    };
    let mut requests: Vec<(&str, serde_json::Value)> = Vec::new();
    for (operation, edit) in [
        ("native-import-preview", &(|fields: &mut serde_json::Value| fields["native_import"]["format"] = "xml".into()) as &dyn Fn(&mut serde_json::Value)),
        ("native-import-preview", &|fields| fields["native_import"]["environment"] = "production".into()),
        ("native-import-preview", &|fields| fields["source"]["read_only"] = false.into()),
        ("native-import-apply", &|fields| fields["source"]["read_only"] = true.into()),
        ("native-import-preview", &|fields| fields["native_import"]["digest"] = "0".repeat(64).into()),
        ("native-import-inspect", &|fields| fields["native_import"]["mapping"] = serde_json::json!([])),
        ("native-import-apply", &|fields| fields["native_import"]["digest"] = "A".repeat(64).into()),
        ("native-import-apply", &|fields| fields["native_import"]["digest"] = "0".repeat(64).into()),
        ("native-import-preview", &|fields| fields["native_import"]["contents"] = "aWQK=".into()),
        ("native-import-preview", &|fields| fields["native_import"]["contents"] = "aWQs\nbmFtZQo5LHgK".into()),
        ("native-import-preview", &|fields| fields["native_import"]["contents"] = "/w==".into()),
        ("native-import-preview", &|fields| fields["native_import"]["contents"] = "".into()),
        ("native-import-preview", &|fields| fields["native_import"]["source_types"] = serde_json::json!({"id": "BIGINT"})),
        ("native-import-preview", &|fields| fields["object"] = import_object("names")),
        ("native-import-preview", &|fields| fields["object"]["kind"] = "view".into()),
        ("native-import-preview", &|fields| fields["object"] = import_object("watched")),
        ("native-import-preview", &|fields| fields["object"] = import_object("needs_inet")),
        ("native-import-preview", &|fields| fields["object"] = import_object("absent")),
        ("native-import-inspect", &|fields| fields["object"] = import_object("watched")),
        ("native-import-preview", &|fields| fields["source"]["password"] = "wrong".into()),
    ] {
        let mut fields = good(operation);
        edit(&mut fields);
        requests.push((operation, fields));
    }
    for (operation, fields) in requests {
        compare_staged(&cluster, operation, fields, true, &[]);
    }
    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join("staging.json");
    std::fs::write(&staging, r#"{"version":1,"allowed_write_environments":["staging"]}"#).unwrap();
    let env = [("DATAFLECT_DATABASE_POLICY", staging.to_str().unwrap())];
    let (preview, apply) = preview_and_apply(&cluster, good("native-import-preview"), &env);
    assert!(preview["native_import"]["digest"].is_string());
    assert_eq!(apply["policy_denied"], true);
    let mut invalid = good("native-import-apply");
    invalid["native_import"]["format"] = "xml".into();
    assert_eq!(reply_of(&compare_staged(&cluster, "native-import-apply", invalid, true, &env).unwrap())["policy_denied"], true);
    let classified = dir.path().join("classified.json");
    std::fs::write(
        &classified,
        r#"{"version":2,"allowed_write_environments":["development"],"endpoints":[{"environment":"development","engine":"postgres","host":"127.0.0.1"}]}"#,
    )
    .unwrap();
    preview_and_apply(&cluster, good("native-import-preview"), &[("DATAFLECT_DATABASE_POLICY", classified.to_str().unwrap())]);
    // A SQLite table copied as JSON Lines.
    let copy = concat!(
        r#"{"id": 1, "x": 1.5, "t": "a", "b": {"$binary": "AAE="}}"#,
        "\n",
        r#"{"id": -9223372036854775808, "x": -0.0, "t": "", "b": null}"#,
        "\n",
        r#"{"id": 1, "x": 1.5, "t": "a", "b": {"$binary": "AAE="}}"#,
        "\n"
    );
    let names = ["id", "x", "t", "b"];
    let copy_fields = |types: Option<serde_json::Value>| {
        let mut fields = import_fields("native-import-preview", "copy", "sqlite-jsonl", copy.as_bytes(), Some(&names), None);
        if let Some(types) = types {
            fields["native_import"]["source_types"] = types;
        }
        fields
    };
    let types = serde_json::json!({"id": "BIGINT", "x": "DOUBLE PRECISION", "t": "TEXT", "b": "BYTEA"});
    for fields in
        [copy_fields(None), copy_fields(Some(types.clone())), copy_fields(Some(serde_json::json!({"id": "BIGINT", "x": "TEXT", "t": "TEXT", "b": "BYTEA"})))]
    {
        preview_and_apply(&cluster, fields, &[]);
    }
    let mut partial = copy_fields(None);
    partial["native_import"]["mapping"] = serde_json::json!([{"source": "id", "target": "id"}]);
    compare_staged(&cluster, "native-import-preview", partial, true, &[]);
    let mut serial = copy_fields(None);
    serial["object"] = import_object("serial_copy");
    compare_staged(&cluster, "native-import-preview", serial, true, &[]);
    // The same rows already in place, other rows in place, and rows in place after the review.
    for (setup, expected) in [
        ("INSERT INTO shop.copy VALUES (1, 1.5, 'a', '\\x0001'), (-9223372036854775808, '-0', '', NULL), (1, 1.5, 'a', '\\x0001')", Some(true)),
        ("INSERT INTO shop.copy VALUES (1, 1.5, 'a', '\\x0001')", None),
        ("INSERT INTO shop.copy VALUES (1, 1.5, 'a', '\\x0001'), (-9223372036854775808, '0', '', NULL), (1, 1.5, 'a', '\\x0001')", None),
    ] {
        cluster.psql_in("pristine", "DELETE FROM shop.copy");
        cluster.psql_in("pristine", setup);
        let (preview, _) = preview_and_apply(&cluster, copy_fields(Some(types.clone())), &[]);
        if expected.is_some() {
            assert_eq!(preview["native_import"]["already_matches"], true, "{preview}");
        }
    }
    cluster.psql_in("pristine", "DELETE FROM shop.copy");
    let reviewed = reply_of(&compare_staged(&cluster, "native-import-preview", copy_fields(None), true, &[]).unwrap());
    cluster.psql_in("pristine", "INSERT INTO shop.copy VALUES (1, 1.5, 'a', '\\x0001'), (-9223372036854775808, '-0', '', NULL), (1, 1.5, 'a', '\\x0001')");
    let mut apply = copy_fields(None);
    apply["source"]["read_only"] = false.into();
    apply["native_import"]["digest"] = reviewed["native_import"]["digest"].clone();
    compare_staged(&cluster, "native-import-apply", apply, true, &[]);
}

#[test]
fn interrupted_imports_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = template_cluster(IMPORT_FIXTURE) else { return };
    let go = common::reference();
    let preview = import_fields("native-import-preview", "items", "csv", b"id,name\n9,x\n", Some(&["id", "name"]), None);
    let reviewed = reply_of(&compare_staged(&cluster, "native-import-preview", preview.clone(), true, &[]).unwrap());
    let mut apply = preview.clone();
    apply["source"]["read_only"] = false.into();
    apply["native_import"]["digest"] = reviewed["native_import"]["digest"].clone();
    // A held table: the session's lock timeout, and SIGTERM while a preview waits.
    for (operation, fields, sigterm) in [
        ("native-import-preview", &preview, None),
        ("native-import-preview", &preview, Some(std::time::Duration::from_millis(1000))),
        ("native-import-apply", &apply, None),
    ] {
        let request = staged_request(&cluster, operation, fields);
        let args = ["--native-protocol=32", operation];
        let mut runs = Vec::new();
        for (driver, answer_here) in [(go.clone(), false), (common::rust_driver(), true)] {
            cluster.reset_app();
            let mut locker = cluster.hold("shop.items", 7);
            let (outcome, _) = common::run_timed(&driver, &args, request.as_bytes(), answer_here, sigterm, &[]);
            locker.wait().unwrap();
            runs.push((outcome, cluster.dump_app()));
        }
        assert_eq!(runs[1].0, runs[0].0, "{operation} {sigterm:?}");
        assert!(runs[1].1 == runs[0].1);
        let code = if sigterm.is_some() { "cancelled" } else { "target_unavailable" };
        assert_eq!(reply_of(&runs[0].0.stdout)["native_import_issue"]["code"], code, "{operation}");
    }
}

/// Tables to transfer rows between, in one database: `src` and `dst` have the same columns.
const TRANSFER_FIXTURE: &[&str] = &[
    "CREATE SCHEMA shop",
    "CREATE TABLE shop.src (id integer PRIMARY KEY, name text NOT NULL, price numeric(8,2), ratio real, score double precision,
       flag boolean, born date, at timestamp(3), seen timestamptz, uid uuid, doc jsonb, raw bytea)",
    "CREATE TABLE shop.dst (LIKE shop.src INCLUDING ALL)",
    "INSERT INTO shop.src VALUES
       (1, 'same', 1.50, 0.1, 1e300, true, '2024-02-29', '2024-01-02 03:04:05.123', '2024-01-02 03:04:05+03', '6f1c1c0e-1d0e-4c55-9d0e-0a1b2c3d4e5f', '{\"a\": [1]}', '\\x00ff'),
       (2, 'changed', -0.5, -0, -2e-5, false, NULL, NULL, NULL, NULL, 'null', '\\x'),
       (3, 'new <&> é', NULL, NULL, NULL, NULL, '1999-12-31', '2000-01-01 00:00:00', '2000-01-01 00:00:00.5+00', NULL, '[]', NULL),
       (5, 'another', 7, 3.4028235e38, -0, true, NULL, NULL, NULL, NULL, NULL, NULL)",
    "INSERT INTO shop.dst SELECT * FROM shop.src WHERE id = 1",
    "INSERT INTO shop.dst VALUES (2, 'old', 9, 1, 1, true, '2020-01-01', NULL, NULL, NULL, NULL, '\\x01'), (4, 'gone', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL)",
    "CREATE TABLE shop.other (id integer PRIMARY KEY, name varchar(20) NOT NULL, price numeric(8,2), ratio real, score double precision,
       flag boolean, born date, at timestamp(3), seen timestamptz, uid uuid, doc jsonb, raw bytea)",
    "CREATE TABLE shop.generated (id integer PRIMARY KEY, name text NOT NULL, price numeric(8,2), ratio real, score double precision,
       flag boolean, born date, at timestamp(3), seen timestamptz, uid uuid, doc jsonb, raw bytea GENERATED ALWAYS AS (NULL::bytea) STORED)",
    "CREATE TABLE shop.unique_dst (LIKE shop.src INCLUDING ALL)",
    "ALTER TABLE shop.unique_dst ADD UNIQUE (name)",
    "INSERT INTO shop.unique_dst (id, name) VALUES (9, 'new <&> é'), (2, 'old')",
    "CREATE TABLE shop.child (name text REFERENCES shop.unique_dst (name) ON UPDATE CASCADE ON DELETE CASCADE)",
    "CREATE TABLE shop.usrc (id uuid PRIMARY KEY, tenant bigint NOT NULL, note text)",
    "CREATE TABLE shop.udst (LIKE shop.usrc INCLUDING ALL)",
    "INSERT INTO shop.usrc VALUES ('00000000-0000-0000-0000-00000000000a', 1, 'a'), ('00000000-0000-0000-0000-00000000000b', 2, 'b')",
    "INSERT INTO shop.udst VALUES ('00000000-0000-0000-0000-00000000000b', 2, 'old'), ('00000000-0000-0000-0000-00000000000c', 3, 'c')",
];

/// `nativeDataDigest`.
fn data_digest(kind: &str, payload: &str) -> String {
    use sha2::Digest;
    let mut hash = sha2::Sha256::new();
    hash.update(format!("codeyard-data-v1\0{kind}\0{payload}").as_bytes());
    hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The Rust driver's snapshot of a table in `app`: its layout and each row's revision by key digest.
fn transfer_snapshot(cluster: &Cluster, table: &str, ssh: bool, env: &[(&str, &str)]) -> (String, std::collections::HashMap<String, String>) {
    let mut fields = serde_json::json!({"write_environment": null, "object": import_object(table), "source": {"read_only": true}});
    if ssh {
        fields["source"]["ssh_bastion"] = "jump".into();
    }
    let request = staged_request(cluster, "native-data-snapshot", &fields);
    let outcome = common::run_timed(&common::rust_driver(), &["--native-protocol=32", "native-data-snapshot"], request.as_bytes(), true, None, env).0;
    let snapshot = &reply_of(&outcome.stdout)["native_data_snapshot"];
    let layout = snapshot["layout_revision"].as_str().unwrap_or_default().to_owned();
    let rows = snapshot["rows"].as_array().map(Vec::as_slice).unwrap_or_default();
    let revisions = rows
        .iter()
        .map(|row| (row["key"].as_array().unwrap().iter().map(|key| key.as_str().unwrap()).collect::<String>(), row["revision"].as_str().unwrap().to_owned()))
        .collect();
    (layout, revisions)
}

/// A row to transfer: its key in one of the request's forms.
#[derive(Clone)]
enum TransferKey {
    Digest(i64),
    Signed(i64),
    Uuid(&'static str),
}

impl TransferKey {
    fn identity(&self) -> String {
        match self {
            Self::Digest(id) | Self::Signed(id) => data_digest("integer", &id.to_string()),
            Self::Uuid(id) => data_digest("uuid", id),
        }
    }

    fn field(&self) -> (&'static str, serde_json::Value) {
        match self {
            Self::Digest(id) => ("key", serde_json::json!([data_digest("integer", &id.to_string())])),
            Self::Signed(id) => ("signed_key", serde_json::json!([id])),
            Self::Uuid(id) => ("typed_key", serde_json::json!([{"uuid": id}])),
        }
    }
}

/// A transfer case: the tables, the rows, and a change to the request once it is built.
struct Transfer {
    from: &'static str,
    to: &'static str,
    rows: Vec<TransferKey>,
    review: bool,
    edit: fn(&mut serde_json::Value),
    /// Whether the target and the source connect through the jump host.
    ssh: (bool, bool),
}

fn no_edit(_: &mut serde_json::Value) {}

/// The request fields for `case` on the current `app`, with the revisions both tables hold now.
fn transfer_fields(cluster: &Cluster, case: &Transfer, env: &[(&str, &str)]) -> serde_json::Value {
    let (source_layout, source_rows) = transfer_snapshot(cluster, case.from, case.ssh.1, env);
    let (target_layout, target_rows) = transfer_snapshot(cluster, case.to, case.ssh.0, env);
    let rows: Vec<serde_json::Value> = case
        .rows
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
    let mut fields = serde_json::json!({
        "write_environment": null,
        "object": import_object(case.to),
        "source": {"read_only": case.review},
        "native_data_transfer": {
            "source": {
                "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": "app",
                "user": "postgres", "password": "secret", "ca_certificate_pem": cluster.ca("ca"), "read_only": true,
            },
            "object": import_object(case.from),
            "environment": "development",
            "source_layout": source_layout,
            "target_layout": target_layout,
            "rows": rows,
            "review": case.review,
        },
    });
    if case.ssh.0 {
        fields["source"]["ssh_bastion"] = "jump".into();
    }
    if case.ssh.1 {
        fields["native_data_transfer"]["source"]["ssh_bastion"] = "jump".into();
    }
    (case.edit)(&mut fields);
    fields
}

/// Run `case` with each driver on a fresh `app`, and check that both replies and end states agree. Returns the Go
/// reply.
fn compare_transfer(cluster: &Cluster, case: &Transfer, env: &[(&str, &str)], sigterm: Option<std::time::Duration>, hold: Option<&str>) -> serde_json::Value {
    let go = common::reference();
    let mut runs = Vec::new();
    for (driver, answer_here) in [(go, false), (common::rust_driver(), true)] {
        cluster.reset_app();
        let fields = transfer_fields(cluster, case, env);
        let request = staged_request(cluster, "native-data-transfer", &fields);
        let mut locker = hold.map(|table| cluster.hold(table, 7));
        let outcome = common::run_timed(&driver, &["--native-protocol=32", "native-data-transfer"], request.as_bytes(), answer_here, sigterm, env).0;
        if let Some(locker) = locker.as_mut() {
            locker.wait().unwrap();
        }
        runs.push((outcome, cluster.dump_app(), request));
    }
    let request = &runs[1].2;
    assert_eq!((runs[1].0.code, &runs[1].0.stdout), (runs[0].0.code, &runs[0].0.stdout), "{request}");
    assert!(runs[1].1 == runs[0].1, "{request}: the end states differ");
    serde_json::from_str(runs[0].0.stdout.lines().last().unwrap_or_default()).unwrap_or(serde_json::Value::Null)
}

fn transfer(from: &'static str, to: &'static str, rows: &[TransferKey], review: bool) -> Transfer {
    Transfer { from, to, rows: rows.to_vec(), review, edit: no_edit, ssh: (false, false) }
}

#[test]
fn data_transfers_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = template_cluster(TRANSFER_FIXTURE) else { return };
    use TransferKey::{Digest, Signed, Uuid};
    let mixed = [Digest(2), Digest(3), Digest(4), Digest(5)];
    let mut cases = Vec::new();
    for review in [true, false] {
        cases.extend([
            (transfer("src", "dst", &mixed, review), if review { "statements" } else { "rows" }),
            (transfer("src", "dst", &[Signed(2), Signed(3), Signed(5)], review), ""),
            (transfer("src", "dst", &[Signed(4)], review), ""),
            (transfer("src", "dst", &[Signed(2), Signed(4)], review), ""),
            (transfer("usrc", "udst", &[Uuid("00000000-0000-0000-0000-00000000000a"), Uuid("00000000-0000-0000-0000-00000000000b")], review), ""),
            (transfer("usrc", "udst", &[Uuid("00000000-0000-0000-0000-00000000000c")], review), ""),
            // Rows already alike, absent on both sides, and incompatible or unwritable tables.
            (transfer("src", "dst", &[Digest(1)], review), "conflict"),
            (transfer("src", "other", &[Digest(3)], review), "incompatible"),
            (transfer("src", "generated", &[Digest(3)], review), "unsupported_target"),
            (transfer("src", "unique_dst", &[Digest(3)], review), ""),
            (transfer("src", "unique_dst", &[Digest(2)], review), "unsupported_target"),
            (transfer("src", "unique_dst", &[Signed(9)], review), ""),
            (transfer("src", "unique_dst", &[Digest(9)], review), if review { "DELETE" } else { "delete_dependencies" }),
            (transfer("usrc", "udst", &[Digest(3)], review), ""),
        ]);
    }
    for (case, expected) in &cases {
        let reply = compare_transfer(&cluster, case, &[], None, None);
        if !expected.is_empty() {
            assert!(reply.to_string().contains(expected), "{}→{} {}: {reply}", case.from, case.to, case.review);
        }
    }
    // Requests refused, and rows whose revisions moved.
    let edits: &[fn(&mut serde_json::Value)] = &[
        |fields| fields["native_data_transfer"]["rows"] = serde_json::json!([]),
        |fields| {
            fields["native_data_transfer"]["rows"] =
                (0..51).map(|id| serde_json::json!({"key": [data_digest("integer", &id.to_string())], "source_revision": "0".repeat(64)})).collect()
        },
        |fields| {
            let row = fields["native_data_transfer"]["rows"][0].clone();
            fields["native_data_transfer"]["rows"].as_array_mut().unwrap().push(row);
        },
        |fields| fields["native_data_transfer"]["review"] = true.into(),
        |fields| fields["native_data_transfer"]["environment"] = "production".into(),
        |fields| fields["native_data_transfer"]["source_layout"] = "A".repeat(64).into(),
        |fields| fields["native_data_transfer"]["source_layout"] = "0".repeat(64).into(),
        |fields| fields["native_data_transfer"]["target_layout"] = "0".repeat(64).into(),
        |fields| fields["native_data_transfer"]["object"] = import_object("dst"),
        |fields| fields["native_data_transfer"]["object"]["kind"] = "view".into(),
        |fields| fields["native_data_transfer"]["source"]["read_only"] = false.into(),
        |fields| fields["native_data_transfer"]["source"]["password"] = "wrong".into(),
        |fields| fields["native_data_transfer"]["source"]["database"] = "absent".into(),
        |fields| fields["source"]["password"] = "wrong".into(),
        |fields| fields["native_data_transfer"]["rows"][0]["target_revision"] = "0".repeat(64).into(),
        |fields| fields["native_data_transfer"]["rows"][0]["source_revision"] = "0".repeat(64).into(),
        |fields| fields["native_data_transfer"]["rows"][1]["target_revision"] = "0".repeat(64).into(),
        |fields| {
            let row = &mut fields["native_data_transfer"]["rows"][0];
            row.as_object_mut().unwrap().remove("source_revision");
            row.as_object_mut().unwrap().remove("target_revision");
        },
        |fields| fields["native_data_transfer"]["rows"][0]["key"] = serde_json::json!(["x"]),
        |fields| fields["native_data_transfer"]["rows"][0]["key"] = serde_json::json!([]),
        |fields| fields["native_data_transfer"]["rows"][0]["key"] = serde_json::json!([data_digest("integer", "77")]),
    ];
    for edit in edits {
        for review in [true, false] {
            let case = Transfer { edit: *edit, ..transfer("src", "dst", &mixed, review) };
            compare_transfer(&cluster, &case, &[], None, None);
        }
    }
    let signed_edits: &[fn(&mut serde_json::Value)] = &[
        |fields| fields["native_data_transfer"]["rows"][1] = serde_json::json!({"signed_key": [3, 1], "source_revision": "0".repeat(64)}),
        |fields| fields["native_data_transfer"]["rows"][1] = serde_json::json!({"key": [data_digest("integer", "3")], "source_revision": "0".repeat(64)}),
        |fields| fields["native_data_transfer"]["rows"][1] = serde_json::json!({"signed_key": [3]}),
        |fields| fields["native_data_transfer"]["rows"][1] = serde_json::json!({"signed_key": [3], "target_revision": "0".repeat(64)}),
        |fields| fields["native_data_transfer"]["rows"][1] = serde_json::json!({"signed_key": [3_000_000_000_i64], "source_revision": "0".repeat(64)}),
        |fields| fields["native_data_transfer"]["rows"][1] = serde_json::json!({"signed_key": [77], "source_revision": "0".repeat(64)}),
        |fields| {
            fields["native_data_transfer"]["rows"][1] =
                serde_json::json!({"typed_key": [{"uuid": "00000000-0000-0000-0000-00000000000a"}], "source_revision": "0".repeat(64)})
        },
    ];
    for edit in signed_edits {
        let case = Transfer { edit: *edit, ..transfer("src", "dst", &[Signed(2), Signed(3)], false) };
        compare_transfer(&cluster, &case, &[], None, None);
    }
    let typed_edits: &[fn(&mut serde_json::Value)] = &[
        |fields| fields["native_data_transfer"]["rows"][0]["typed_key"] = serde_json::json!([1]),
        |fields| fields["native_data_transfer"]["rows"][0]["typed_key"] = serde_json::json!([{"unsigned": "1"}]),
        |fields| fields["native_data_transfer"]["rows"][0]["typed_key"] = serde_json::json!([{"uuid": "00000000-0000-0000-0000-00000000000a"}, 1]),
    ];
    for edit in typed_edits {
        let case = Transfer { edit: *edit, ..transfer("usrc", "udst", &[Uuid("00000000-0000-0000-0000-00000000000a")], false) };
        compare_transfer(&cluster, &case, &[], None, None);
    }
    // The policy.
    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join("staging.json");
    std::fs::write(&staging, r#"{"version":1,"allowed_write_environments":["staging"]}"#).unwrap();
    let classified = dir.path().join("classified.json");
    std::fs::write(
        &classified,
        r#"{"version":2,"allowed_write_environments":["development"],"endpoints":[{"environment":"development","engine":"postgres","host":"127.0.0.1"}]}"#,
    )
    .unwrap();
    for review in [true, false] {
        let reply =
            compare_transfer(&cluster, &transfer("src", "dst", &mixed, review), &[("DATAFLECT_DATABASE_POLICY", staging.to_str().unwrap())], None, None);
        assert_eq!(reply["policy_denied"], true);
        compare_transfer(&cluster, &transfer("src", "dst", &mixed, review), &[("DATAFLECT_DATABASE_POLICY", classified.to_str().unwrap())], None, None);
    }
}

#[test]
fn interrupted_data_transfers_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = template_cluster(TRANSFER_FIXTURE) else { return };
    let rows = [TransferKey::Digest(2), TransferKey::Digest(3)];
    // A held target: the lock timeout, SIGTERM during a review, and SIGTERM ending an apply.
    let soon = Some(std::time::Duration::from_millis(1500));
    for (review, sigterm, code) in [(true, None, "unsupported_target"), (false, None, "unsupported_target"), (true, soon, "cancelled"), (false, soon, "")] {
        let reply = compare_transfer(&cluster, &transfer("src", "dst", &rows, review), &[], sigterm, Some("shop.dst"));
        if code.is_empty() {
            assert!(reply.is_null(), "SIGTERM ends an apply without an SSH hop: {reply}");
        } else {
            assert_eq!(reply["native_data_transfer_issue"]["code"], code, "{review} {sigterm:?}");
        }
    }
}

#[test]
fn data_transfers_through_a_bastion_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = template_cluster(TRANSFER_FIXTURE) else { return };
    let Some(bastion) = Bastion::start() else { return };
    let config = bastion.config();
    let env = [("DATAFLECT_SSH_CONFIG", config.as_str())];
    let rows = [TransferKey::Digest(2), TransferKey::Digest(3), TransferKey::Digest(4)];
    for ssh in [(true, true), (true, false), (false, true)] {
        for review in [true, false] {
            let reply = compare_transfer(&cluster, &Transfer { ssh, ..transfer("src", "dst", &rows, review) }, &env, None, None);
            assert!(reply["native_data_transfer"]["rows"] == 3, "{ssh:?} {review}: {reply}");
        }
        // Layouts read over another route are stale.
        let swapped = Transfer { ssh, edit: |fields| fields["source"]["ssh_bastion"] = "other".into(), ..transfer("src", "dst", &rows, false) };
        compare_transfer(&cluster, &swapped, &env, None, None);
    }
    // SIGTERM through the jump host cancels an apply instead of ending the process.
    let held = Transfer { ssh: (true, false), ..transfer("src", "dst", &rows, false) };
    let reply = compare_transfer(&cluster, &held, &env, Some(std::time::Duration::from_millis(2500)), Some("shop.dst"));
    assert_eq!(reply["native_data_transfer_issue"]["code"], "cancelled", "{reply}");
}

/// What the recovery tests store: a table with an index, a view, a sequence and rows.
const RECOVERY_FIXTURE: &[&str] = &[
    "CREATE TABLE items (id integer PRIMARY KEY, name text NOT NULL, price numeric(8,2))",
    "INSERT INTO items SELECT n, 'item ' || n, n * 1.5 FROM generate_series(1, 500) n",
    "CREATE INDEX items_name ON items (name)",
    "CREATE VIEW cheap AS SELECT id, name FROM items WHERE price < 10",
    "CREATE SEQUENCE tickets START 42",
    // Enough data that the archive needs several frames.
    "CREATE TABLE notes AS SELECT n, md5(n::text) || md5((n * 7)::text) AS body FROM generate_series(1, 6000) n",
];

/// The roles the recovery tests use: a reader for backups, a dedicated creator for restores, and passwords that
/// need escaping in a password file.
const DUMPER_PASSWORD: &str = r"d:u\m*p";
const RESTORER_PASSWORD: &str = r"r:e\s*t";

fn recovery_cluster() -> Option<Cluster> {
    let cluster = Cluster::start()?;
    for statement in RECOVERY_FIXTURE {
        cluster.psql_in("app", statement);
    }
    cluster.psql(&format!("CREATE ROLE dumper LOGIN PASSWORD '{DUMPER_PASSWORD}' IN ROLE pg_read_all_data"));
    cluster.psql(&format!("CREATE ROLE restorer LOGIN CREATEDB PASSWORD '{RESTORER_PASSWORD}'"));
    Some(cluster)
}

/// Run `driver` with a private temporary directory, which must be empty again afterwards: the scratch directory
/// with the password and key files is gone whatever happened.
fn run_scratched(
    driver: &PathBuf,
    args: &[&str],
    input: &[u8],
    answer_here: bool,
    sigterm: Option<std::time::Duration>,
    env: &[(&str, &str)],
) -> common::Outcome {
    let scratch = tempfile::tempdir().unwrap();
    let mut env = env.to_vec();
    env.push(("TMPDIR", scratch.path().to_str().unwrap()));
    let outcome = common::run_timed(driver, args, input, answer_here, sigterm, &env).0;
    let left: Vec<_> = std::fs::read_dir(scratch.path()).unwrap().map(|entry| entry.unwrap().file_name()).collect();
    assert!(left.is_empty(), "{} left {left:?}", driver.display());
    outcome
}

/// The archive inside a backup's frames.
fn backup_archive(raw: &[u8]) -> Option<Vec<u8>> {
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
        assert!(length <= 64 * 1024);
        file.extend_from_slice(rest.get(..length)?);
        rest = &rest[length..];
    }
}

/// The SQL script an archive holds, as `pg_restore` writes it without connecting.
fn archive_script(cluster: &Cluster, archive: &[u8]) -> String {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("archive.dump");
    std::fs::write(&path, archive).unwrap();
    let output = Command::new(cluster.bin.join("pg_restore")).args(["--format=custom", "--restrict-key=dataflect", "--file=-"]).arg(&path).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap()
}

/// A backup request for `app`.
fn backup_request(cluster: &Cluster, edit: Edit) -> String {
    let mut request = serde_json::json!({
        "operation": "native-postgres-backup",
        "source": {
            "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": "app",
            "user": "dumper", "password": DUMPER_PASSWORD, "read_only": true, "ca_certificate_pem": cluster.ca("ca"),
        },
    });
    edit(&mut request);
    request.to_string()
}

/// Run a backup through both drivers: the same exit status, and on success archives of the same script. The Go
/// archive.
fn compare_backup(cluster: &Cluster, request: &str) -> Option<Vec<u8>> {
    let go = common::reference();
    let args = ["--native-protocol=32", "native-postgres-backup"];
    let want = run_scratched(&go, &args, request.as_bytes(), false, None, &[]);
    let have = run_scratched(&common::rust_driver(), &args, request.as_bytes(), true, None, &[]);
    assert_eq!(have.code, want.code, "{request}");
    if want.code != Some(0) {
        assert_eq!(have.raw, b"dataflect-database-driver native-protocol=32\n", "{request}");
        assert_eq!(want.raw, have.raw, "{request}");
        return None;
    }
    let (want, have) = (backup_archive(&want.raw).expect("Go frames"), backup_archive(&have.raw).expect("Rust frames"));
    assert!(want.starts_with(b"PGDMP") && have.starts_with(b"PGDMP"));
    assert_eq!(archive_script(cluster, &have), archive_script(cluster, &want), "{request}");
    Some(want)
}

#[test]
fn backups_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = recovery_cluster() else { return };
    let Some(archive) = compare_backup(&cluster, &backup_request(&cluster, &|_| {})) else { return };
    assert!(archive.len() > 2 * 64 * 1024, "{}", archive.len());
    let script = archive_script(&cluster, &archive);
    assert!(script.contains("CREATE TABLE public.items") && script.contains("COPY public.items"), "{script}");
    let refused: &[Edit] = &[
        &|request| request["source"]["read_only"] = false.into(),
        &|request| request["source"]["engine"] = "mysql".into(),
        &|request| request["operation"] = "native-mysql-backup".into(),
        &|request| request["source"]["ssh_bastion"] = "jump".into(),
        &|request| request["source"]["local_plaintext"] = true.into(),
        &|request| request["source"]["path"] = "/tmp/x".into(),
        &|request| request["source"]["mysql_session_time_zone"] = "+00:00".into(),
        &|request| request["source"]["port"] = 0.into(),
        &|request| request["source"]["user"] = "".into(),
        &|request| request["source"]["password"] = "a\nb".into(),
        &|request| request["source"]["host"] = "".into(),
        &|request| request["extra"] = 1.into(),
        &|request| request["source"]["extra"] = 1.into(),
        &|request| request["source"]["password"] = serde_json::Value::Null,
        &|request| request["source"]["client_certificate_pem"] = "x".into(),
    ];
    for edit in refused {
        let request = backup_request(&cluster, edit);
        assert!(compare_backup(&cluster, &request).is_none(), "{request}");
    }
    // A failing dump, an untrusted server and requests that Go cannot read.
    let failing: &[Edit] =
        &[&|request| request["source"]["password"] = "wrong".into(), &|request| request["source"]["database"] = "missing".into(), &|request| {
            request["source"]["ca_certificate_pem"] = serde_json::Value::String(String::new())
        }];
    for edit in failing {
        let request = backup_request(&cluster, edit);
        assert!(compare_backup(&cluster, &request).is_none(), "{request}");
    }
    let base = backup_request(&cluster, &|_| {});
    for request in [
        format!("{base} x"),
        base.replacen("{", r#"{"operation":"native-postgres-backup","#, 1),
        "[]".to_owned(),
        String::new(),
        format!("{base}{}", " ".repeat(512 * 1024 + 1 - base.len())),
        format!("{base}{}", " ".repeat(512 * 1024 - base.len())),
        base.replace("dumper", "dump\\ud800er"),
    ] {
        // Exactly at the limit a padded request is still a request.
        let at_limit = request.len() == 512 * 1024;
        assert_eq!(compare_backup(&cluster, &request).is_some(), at_limit, "{request:.200}");
    }
}

/// A restore header and its archive, as the app writes them after the banner.
fn restore_input(header: &serde_json::Value, archive: &[u8]) -> Vec<u8> {
    let header = header.to_string();
    let mut input = (header.len() as u32).to_be_bytes().to_vec();
    input.extend_from_slice(header.as_bytes());
    input.extend_from_slice(archive);
    input
}

/// A restore header: a review into `destination`, or an apply of `review`.
fn restore_header(cluster: &Cluster, destination: &str, review: Option<&serde_json::Value>) -> serde_json::Value {
    let mut header = serde_json::json!({
        "operation": if review.is_some() { "native-postgres-restore-apply" } else { "native-postgres-restore-review" },
        "source": {
            "engine": "postgres", "host": "127.0.0.1", "port": cluster.port, "database": "postgres",
            "user": "restorer", "password": RESTORER_PASSWORD, "read_only": review.is_none(), "ca_certificate_pem": cluster.ca("ca"),
        },
        "destination": destination,
        "environment": "development",
    });
    if let Some(review) = review {
        header["review"] = review.clone();
    }
    header
}

/// Run a restore through one driver: its reply.
fn run_restore(driver: &PathBuf, input: &[u8], answer_here: bool, env: &[(&str, &str)], sigterm: Option<std::time::Duration>) -> serde_json::Value {
    let args = ["--native-protocol=32", "--native-postgres-restore"];
    let outcome = run_scratched(driver, &args, input, answer_here, sigterm, env);
    assert_eq!(outcome.code, Some(0), "{}", outcome.stdout);
    let line = outcome.stdout.strip_prefix("dataflect-database-driver native-protocol=32\n").expect("banner");
    assert!(line.ends_with('\n') && line.matches('\n').count() == 1, "{line}");
    serde_json::from_str(line).unwrap()
}

/// The schema and rows of a database, without owners.
fn dump_database(cluster: &Cluster, database: &str) -> String {
    let output = Command::new(cluster.bin.join("pg_dump"))
        .env("PGPASSWORD", "secret")
        .args(["--no-owner", "--no-acl", "--restrict-key=dataflect", "-h"])
        .arg(cluster.dir.path())
        .args(["-p", &cluster.port.to_string(), "-U", "postgres", "-d", database])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    String::from_utf8(output.stdout).unwrap()
}

/// Run the same restore through both drivers, `reset` before each: the same reply, and the Go one.
fn compare_restore(input: &[u8], env: &[(&str, &str)], reset: &dyn Fn()) -> Option<serde_json::Value> {
    let go = common::reference();
    reset();
    let want = run_restore(&go, input, false, env, None);
    reset();
    let have = run_restore(&common::rust_driver(), input, true, env, None);
    assert_eq!(have, want);
    Some(want)
}

#[test]
fn restores_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = recovery_cluster() else { return };
    let Some(archive) = compare_backup(&cluster, &backup_request(&cluster, &|_| {})) else { return };
    let drop_copy = || cluster.psql("DROP DATABASE IF EXISTS copy WITH (FORCE)");
    let nothing = || {};

    // The review binds the server, the login, the archive and the destination; both drivers agree on its digest.
    let review = compare_restore(&restore_input(&restore_header(&cluster, "copy", None), &archive), &[], &nothing).unwrap();
    let review = review["review"].clone();
    assert_eq!(review["bytes"], archive.len() as u64, "{review}");
    assert!(review["objects"].as_u64().unwrap() > 0, "{review}");

    // An apply creates the database and restores into it; both leave the same database.
    let apply = restore_input(&restore_header(&cluster, "copy", Some(&review)), &archive);
    let go = common::reference();
    drop_copy();
    let want = run_restore(&go, &apply, false, &[], None);
    assert_eq!(want["result"]["outcome"], "restored", "{want}");
    let want_dump = dump_database(&cluster, "copy");
    drop_copy();
    let have = run_restore(&common::rust_driver(), &apply, true, &[], None);
    assert_eq!(have, want);
    assert_eq!(dump_database(&cluster, "copy"), want_dump);
    assert!(want_dump.contains("COPY public.items"), "{want_dump}");

    // The destination now exists.
    let occupied = compare_restore(&apply, &[], &nothing).unwrap();
    assert_eq!(occupied["issue"]["code"], "occupied", "{occupied}");
    let occupied = compare_restore(&restore_input(&restore_header(&cluster, "copy", None), &archive), &[], &nothing).unwrap();
    assert_eq!(occupied["issue"]["code"], "occupied", "{occupied}");

    // Requests the drivers refuse, and changed inputs.
    let fresh = compare_restore(&restore_input(&restore_header(&cluster, "fresh", None), &archive), &[], &nothing).unwrap()["review"].clone();
    let mut cases: Vec<Vec<u8>> = Vec::new();
    let mut header_case = |edit: &dyn Fn(&mut serde_json::Value), applied: bool| {
        let mut header = restore_header(&cluster, "fresh", applied.then_some(&fresh));
        edit(&mut header);
        cases.push(restore_input(&header, &archive));
    };
    header_case(&|_| {}, false);
    header_case(&|header| header["review"]["objects"] = (header["review"]["objects"].as_u64().unwrap() + 1).into(), true);
    header_case(&|header| header["review"]["bytes"] = (header["review"]["bytes"].as_u64().unwrap() + 1).into(), true);
    header_case(&|header| header["review"]["digest"] = "0".repeat(64).into(), true);
    header_case(&|header| header["review"]["digest"] = "A".repeat(64).into(), true);
    header_case(&|header| header["review"]["bytes"] = 5.into(), true);
    header_case(&|header| header["review"].as_object_mut().unwrap().remove("objects").map(|_| ()).unwrap(), true);
    header_case(&|header| header["review"]["environment"] = "staging".into(), true);
    header_case(&|header| header["source"]["read_only"] = true.into(), true);
    header_case(&|header| header["source"]["read_only"] = false.into(), false);
    header_case(&|header| header["destination"] = "postgres".into(), false);
    header_case(&|header| header["destination"] = "x".repeat(64).into(), false);
    header_case(&|header| header["destination"] = "a\u{200b}b".into(), false);
    header_case(&|header| header["destination"] = " ".into(), false);
    header_case(
        &|header| {
            header["source"]["user"] = "postgres".into();
            header["source"]["password"] = "secret".into();
        },
        false,
    );
    header_case(
        &|header| {
            header["source"]["user"] = "dumper".into();
            header["source"]["password"] = DUMPER_PASSWORD.into();
        },
        false,
    );
    header_case(&|header| header["source"]["password"] = "wrong".into(), false);
    header_case(&|header| header["source"]["password"] = "a\rb".into(), false);
    header_case(&|header| header["source"]["database"] = "missing".into(), false);
    header_case(&|header| header["source"]["host"] = "localhost".into(), false);
    header_case(&|header| header["source"]["ssh_bastion"] = "jump".into(), false);
    header_case(&|header| header["source"]["path"] = "/tmp/x".into(), false);
    header_case(&|header| header["source"]["engine"] = "mysql".into(), false);
    header_case(&|header| header["source"]["mysql_session_time_zone"] = "+00:00".into(), false);
    header_case(&|header| header["environment"] = "production".into(), false);
    header_case(&|header| header["environment"] = "".into(), false);
    header_case(&|header| header["environment"] = serde_json::Value::Null, false);
    header_case(&|header| header["extra"] = 1.into(), false);
    header_case(&|header| header["operation"] = "native-mysql-restore-review".into(), false);
    let base = restore_header(&cluster, "fresh", None).to_string();
    for raw in [base.replacen("{", r#"{"destination":"other","#, 1), format!("{base} "), "[]".to_owned(), base.replace("fresh", "fr\\ud800esh")] {
        let mut input = (raw.len() as u32).to_be_bytes().to_vec();
        input.extend_from_slice(raw.as_bytes());
        input.extend_from_slice(&archive);
        cases.push(input);
    }
    for broken in [&archive[..5], b"PGDMP-not-an-archive".as_slice(), &archive[..archive.len() / 2], b"".as_slice()] {
        cases.push(restore_input(&restore_header(&cluster, "fresh", None), broken));
    }
    cases.push(vec![0, 0, 0, 0]);
    cases.push(vec![0, 2, 0, 1]);
    cases.push(vec![0, 0, 0, 9, b'{']);
    cases.push(Vec::new());
    let mut codes = std::collections::BTreeSet::new();
    for input in &cases {
        let reply = compare_restore(input, &[], &nothing).unwrap();
        assert!(reply.get("issue").is_some() || reply.get("review").is_some(), "{reply}");
        codes.insert(reply["issue"]["code"].as_str().unwrap_or("review").to_owned());
    }
    let codes: Vec<&str> = codes.iter().map(String::as_str).collect();
    assert_eq!(codes, ["archive_invalid", "failed", "invalid_request", "permissions", "policy_denied", "review", "review_changed"]);
    assert!(cluster_has_no(&cluster, "fresh"));

    // The write policy: a reviewed environment it does not allow is refused before anything else.
    let dir = tempfile::tempdir().unwrap();
    let staging = dir.path().join("staging.json");
    std::fs::write(&staging, r#"{"version":1,"allowed_write_environments":["staging"]}"#).unwrap();
    let env = [("DATAFLECT_DATABASE_POLICY", staging.to_str().unwrap())];
    let denied = compare_restore(&restore_input(&restore_header(&cluster, "fresh", None), &archive), &env, &nothing).unwrap();
    assert_eq!(denied["issue"]["code"], "policy_denied", "{denied}");

    // A permission the server refuses at creation, after the review.
    cluster.psql("DROP DATABASE copy WITH (FORCE)");
    let review = compare_restore(&restore_input(&restore_header(&cluster, "copy", None), &archive), &[], &nothing).unwrap()["review"].clone();
    let apply = restore_input(&restore_header(&cluster, "copy", Some(&review)), &archive);
    let revoked = compare_restore(&apply, &[], &|| {
        cluster.psql("DROP DATABASE IF EXISTS copy WITH (FORCE)");
        cluster.psql("ALTER ROLE restorer NOCREATEDB");
    })
    .unwrap();
    assert_eq!(revoked["issue"]["code"], "permissions", "{revoked}");
    cluster.psql("ALTER ROLE restorer CREATEDB");

    // An archive the server cannot restore leaves the created database behind, unrestored and reported unknown.
    cluster.psql_in("app", "CREATE EXTENSION IF NOT EXISTS dblink");
    let Some(extended) = compare_backup(&cluster, &backup_request(&cluster, &|_| {})) else { panic!("backup") };
    let review = compare_restore(&restore_input(&restore_header(&cluster, "copy", None), &extended), &[], &nothing).unwrap()["review"].clone();
    let failed = compare_restore(&restore_input(&restore_header(&cluster, "copy", Some(&review)), &extended), &[], &drop_copy).unwrap();
    assert_eq!(failed["issue"], serde_json::json!({"code": "failed", "outcome": "unknown"}), "{failed}");
    drop_copy();
}

/// Whether `database` does not exist.
fn cluster_has_no(cluster: &Cluster, database: &str) -> bool {
    let output = Command::new(cluster.bin.join("psql"))
        .env("PGPASSWORD", "secret")
        .args(["-X", "-At", "-h"])
        .arg(cluster.dir.path())
        .args(["-p", &cluster.port.to_string(), "-U", "postgres", "-d", "postgres", "-c"])
        .arg(format!("SELECT count(*) FROM pg_database WHERE datname = '{database}'"))
        .output()
        .unwrap();
    String::from_utf8_lossy(&output.stdout).trim() == "0"
}

#[test]
fn interrupted_restores_match_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = recovery_cluster() else { return };
    let go = common::reference();
    let Some(archive) = compare_backup(&cluster, &backup_request(&cluster, &|_| {})) else { return };
    // SIGTERM before anything ran: cancelled, before creation.
    let review = restore_input(&restore_header(&cluster, "copy", None), &archive);
    let want = run_restore(&go, &review, false, &[], Some(std::time::Duration::ZERO));
    let have = run_restore(&common::rust_driver(), &review, true, &[], Some(std::time::Duration::ZERO));
    assert_eq!(have, want);
    assert_eq!(want["issue"]["code"], "cancelled", "{want}");
    assert!(cluster_has_no(&cluster, "copy"));
    // SIGTERM stops a backup with status 1 and nothing after the banner.
    let request = backup_request(&cluster, &|_| {});
    let args = ["--native-protocol=32", "native-postgres-backup"];
    let want = run_scratched(&go, &args, request.as_bytes(), false, Some(std::time::Duration::ZERO), &[]);
    let have = run_scratched(&common::rust_driver(), &args, request.as_bytes(), true, Some(std::time::Duration::ZERO), &[]);
    assert_eq!((have.code, &have.raw), (want.code, &want.raw));
    assert_eq!(want.code, Some(1));

    // A session on template0 holds CREATE DATABASE for five seconds, and then the server refuses it (55006).
    cluster.psql("ALTER DATABASE template0 ALLOW_CONNECTIONS true");
    let hold = || {
        Command::new(cluster.bin.join("psql"))
            .env("PGPASSWORD", "secret")
            .args(["-X", "-h"])
            .arg(cluster.dir.path())
            .args(["-p", &cluster.port.to_string(), "-U", "postgres", "-d", "template0", "-c", "SELECT pg_sleep(60)"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap()
    };
    let mut holder = hold();
    std::thread::sleep(std::time::Duration::from_millis(500));
    let reviewed = run_restore(&go, &review, false, &[], None)["review"].clone();
    let apply = restore_input(&restore_header(&cluster, "copy", Some(&reviewed)), &archive);
    let want = run_restore(&go, &apply, false, &[], None);
    let have = run_restore(&common::rust_driver(), &apply, true, &[], None);
    assert_eq!(have, want);
    assert_eq!(want["issue"], serde_json::json!({"code": "failed", "outcome": "before_creation"}), "{want}");
    // SIGTERM while the server waits: the creation's outcome is unknown.
    for (driver, answer_here) in [(&go, false), (&common::rust_driver(), true)] {
        let started = std::time::Instant::now();
        let reply = run_restore(driver, &apply, answer_here, &[], Some(std::time::Duration::from_millis(2000)));
        assert_eq!(reply["issue"], serde_json::json!({"code": "failed", "outcome": "unknown"}), "{reply}");
        assert!(started.elapsed() < std::time::Duration::from_millis(4500), "{:?}", started.elapsed());
        // Let the server give up on the creation before the next run.
        std::thread::sleep(std::time::Duration::from_secs(4));
        assert!(cluster_has_no(&cluster, "copy"));
    }
    let _ = holder.kill();
    let _ = holder.wait();
    cluster.psql("SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname = 'template0'");
    cluster.psql("ALTER DATABASE template0 ALLOW_CONNECTIONS false");

    // SIGTERM while pg_restore runs: the materialized view sleeps when it is refreshed anywhere but in `app`.
    cluster.psql_in("app", "CREATE MATERIALIZED VIEW slow AS SELECT 1 AS n FROM pg_catalog.pg_sleep(CASE WHEN current_database() = 'app' THEN 0 ELSE 8 END)");
    let Some(slow) = compare_backup(&cluster, &backup_request(&cluster, &|_| {})) else { panic!("backup") };
    let drop_copy = || cluster.psql("DROP DATABASE IF EXISTS copy WITH (FORCE)");
    drop_copy();
    let reviewed = run_restore(&go, &restore_input(&restore_header(&cluster, "copy", None), &slow), false, &[], None)["review"].clone();
    let apply = restore_input(&restore_header(&cluster, "copy", Some(&reviewed)), &slow);
    let mut replies = Vec::new();
    for (driver, answer_here) in [(&go, false), (&common::rust_driver(), true)] {
        drop_copy();
        let started = std::time::Instant::now();
        replies.push(run_restore(driver, &apply, answer_here, &[], Some(std::time::Duration::from_millis(2500))));
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "{:?}", started.elapsed());
        // The created database stays behind, as in Go.
        assert!(!cluster_has_no(&cluster, "copy"));
        drop_copy();
    }
    assert_eq!(replies[1], replies[0]);
    assert_eq!(replies[0]["issue"], serde_json::json!({"code": "cancelled", "outcome": "unknown"}), "{}", replies[0]);
    drop_copy();
}

#[test]
fn recovery_with_client_certificates_matches_the_go_driver() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start_with(true, true) else { return };
    for statement in RECOVERY_FIXTURE {
        cluster.psql_in("app", statement);
    }
    cluster.psql("CREATE ROLE certuser LOGIN CREATEDB PASSWORD 'secret' IN ROLE pg_read_all_data");
    let (certificate, key) = (cluster.ca("client"), std::fs::read_to_string(cluster.dir.path().join("client.key")).unwrap());
    let request = backup_request(&cluster, &|request| {
        request["source"]["user"] = "certuser".into();
        request["source"]["password"] = "secret".into();
        request["source"]["client_certificate_pem"] = certificate.clone().into();
        request["source"]["client_private_key_pem"] = key.clone().into();
    });
    let Some(archive) = compare_backup(&cluster, &request) else { panic!("the Go driver could not back up with a client certificate") };
    let with_identity = |review: Option<&serde_json::Value>| {
        let mut header = restore_header(&cluster, "copy", review);
        header["source"]["user"] = "certuser".into();
        header["source"]["password"] = "secret".into();
        header["source"]["client_certificate_pem"] = certificate.clone().into();
        header["source"]["client_private_key_pem"] = key.clone().into();
        header
    };
    let nothing = || {};
    let review = compare_restore(&restore_input(&with_identity(None), &archive), &[], &nothing).unwrap();
    let review = review["review"].clone();
    assert!(review.get("digest").is_some(), "{review}");
    let applied =
        compare_restore(&restore_input(&with_identity(Some(&review)), &archive), &[], &|| cluster.psql("DROP DATABASE IF EXISTS copy WITH (FORCE)")).unwrap();
    assert_eq!(applied["result"]["outcome"], "restored", "{applied}");
    // Without the certificate the server refuses the login.
    let mut bare = with_identity(None);
    bare["source"].as_object_mut().unwrap().remove("client_certificate_pem");
    bare["source"].as_object_mut().unwrap().remove("client_private_key_pem");
    cluster.psql("DROP DATABASE IF EXISTS copy WITH (FORCE)");
    let refused = compare_restore(&restore_input(&bare, &archive), &[], &nothing).unwrap();
    assert_eq!(refused["issue"]["code"], "failed", "{refused}");
}

#[test]
fn postgres_tool_identities_match_the_go_driver() {
    let _replies = common::replies();
    let go = common::reference();
    let args = ["--check-database-recovery-tools", "--identity=postgres"];
    let want = common::run_timed(&go, &args, b"", false, None, &[]).0;
    let have = common::run_timed(&common::rust_driver(), &args, b"", true, None, &[]).0;
    assert_eq!(have.code, want.code);
    assert_eq!(have.stdout, want.stdout);
    if want.code == Some(0) {
        let identity: serde_json::Value = serde_json::from_str(&want.stdout).unwrap();
        assert_eq!(identity["engine"], "postgres", "{identity}");
    }
}

/// Shapes beyond the plain case: integer time, a hypertable without chunks, a compressed continuous aggregate, and a
/// continuous aggregate on another one, which names that aggregate as its source rather than its materialization.
#[test]
fn timescaledb_structure_covers_integer_time_empty_and_stacked_aggregates() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start_timescale() else { return };
    for sql in [
        "CREATE EXTENSION timescaledb",
        "CREATE TABLE public.readings (ts timestamptz NOT NULL, v int)",
        "SELECT create_hypertable('public.readings', by_range('ts', interval '1 day'))",
        "INSERT INTO public.readings SELECT '2026-01-01 00:00+00'::timestamptz + x * interval '1 hour', x FROM generate_series(0, 239) x",
        "CREATE TABLE public.ticks (t bigint NOT NULL, v int)",
        "SELECT create_hypertable('public.ticks', by_range('t', 1000))",
        "INSERT INTO public.ticks SELECT x, x FROM generate_series(0, 2500) x",
        "CREATE TABLE public.waiting (ts timestamptz NOT NULL)",
        "SELECT create_hypertable('public.waiting', by_range('ts'))",
        "CREATE MATERIALIZED VIEW public.daily WITH (timescaledb.continuous) AS \
         SELECT time_bucket('1 day', ts) AS day, sum(v) AS total FROM public.readings GROUP BY 1",
        "CREATE MATERIALIZED VIEW public.weekly WITH (timescaledb.continuous) AS \
         SELECT time_bucket('7 days', day) AS week, sum(total) AS total FROM public.daily GROUP BY 1",
        "ALTER MATERIALIZED VIEW public.daily SET (timescaledb.compress = true)",
        "SELECT count(compress_chunk(c)) FROM show_chunks('public.daily') c",
    ] {
        cluster.psql_in("app", sql);
    }
    let details = |name: &str, kind: &str| {
        let reply =
            rust_only(&cluster, "postgres", "app", "relation-structure", serde_json::json!({"object": {"schema": "public", "name": name, "kind": kind}}));
        reply["structure"]["timescale"].clone()
    };
    let ticks = details("ticks", "table");
    assert_eq!(ticks["dimensions"], serde_json::json!([{"column": "t", "data_type": "bigint", "kind": "time", "interval": "1000"}]));
    assert_eq!(ticks["chunks"], 3, "{ticks}");
    let waiting = details("waiting", "table");
    assert_eq!(waiting["chunks"], 0, "{waiting}");
    assert_eq!(waiting["dimensions"][0]["interval"], "7 days", "{waiting}");
    let daily = details("daily", "view");
    assert_eq!(daily["source"], serde_json::json!({"schema": "public", "name": "readings", "kind": "table"}));
    assert_eq!(daily["compression_enabled"], true, "{daily}");
    let chunks = daily["chunks"].as_i64().unwrap();
    assert!(chunks > 0 && daily["compression"]["compressed_chunks"] == chunks, "{daily}");
    let weekly = details("weekly", "view");
    assert_eq!(weekly["source"], serde_json::json!({"schema": "public", "name": "daily", "kind": "view"}));
    assert!(weekly["query"]["text"].as_str().unwrap().contains("FROM public.daily"), "{weekly}");
}

/// Every page of a hypertable opened without sorts, newest first, following each reply's cursor: the rows of each
/// page as the text of their columns, with the time order the last reply named.
fn time_pages(cluster: &Cluster, user: &str, object: serde_json::Value, filters: serde_json::Value) -> (Vec<Vec<Vec<String>>>, Vec<serde_json::Value>) {
    let (mut pages, mut cursors) = (Vec::new(), vec![serde_json::Value::Null]);
    loop {
        let mut browse = serde_json::json!({"filters": filters, "page": pages.len()});
        if let Some(cursor) = cursors.last().filter(|cursor| !cursor.is_null()) {
            browse["after"] = cursor.clone();
        }
        let reply = rust_only(cluster, user, "app", "open-object", serde_json::json!({"object": object, "browse": browse}));
        let rows = reply["grid"]["rows"].as_array().unwrap_or_else(|| panic!("{reply}"));
        pages.push(rows.iter().map(|row| row.as_array().unwrap().iter().map(|cell| cell["text"].as_str().unwrap().to_owned()).collect()).collect());
        let next = &reply["time_order"]["next"];
        assert_eq!(next.is_null(), !reply["grid"]["more_rows"].as_bool().unwrap(), "{reply}");
        if next.is_null() {
            return (pages, cursors);
        }
        cursors.push(next.clone());
    }
}

/// A hypertable opened without sorts reads newest first, and each page after the first starts at the cursor the one
/// before returned: rows sharing a time across a page boundary are neither lost nor repeated, with or without a
/// primary key, with compressed chunks, an integer time column and a filter. Plain tables, sorted opens and other
/// engines keep page numbers.
#[test]
fn timescaledb_hypertables_open_newest_first_with_cursor_pages() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start_timescale() else { return };
    for sql in [
        "CREATE ROLE reader LOGIN PASSWORD 'secret'",
        "CREATE EXTENSION timescaledb",
        // Seven rows share each hour, so page boundaries (every 50 rows) fall inside a run of equal times.
        "CREATE TABLE public.metrics (ts timestamptz NOT NULL, device int, value int)",
        "SELECT create_hypertable('public.metrics', by_range('ts', interval '3 hours'))",
        "INSERT INTO public.metrics SELECT '2026-01-01 00:00+00'::timestamptz + (x / 7) * interval '1 hour', x % 4, x FROM generate_series(0, 129) x",
        "ALTER TABLE public.metrics SET (timescaledb.compress, timescaledb.compress_segmentby = 'device')",
        "SELECT count(compress_chunk(c)) FROM show_chunks('public.metrics', older_than => '2026-01-01 09:00+00'::timestamptz) c",
        "CREATE TABLE public.ticks (t bigint NOT NULL, v int NOT NULL, PRIMARY KEY (v, t))",
        "SELECT create_hypertable('public.ticks', by_range('t', 10))",
        "INSERT INTO public.ticks SELECT x / 3, x FROM generate_series(0, 119) x",
        "CREATE TABLE public.plain (id int PRIMARY KEY)",
        "INSERT INTO public.plain SELECT generate_series(1, 60)",
        "GRANT SELECT ON ALL TABLES IN SCHEMA public TO reader",
    ] {
        cluster.psql_in("app", sql);
    }
    let metrics = serde_json::json!({"schema": "public", "name": "metrics", "kind": "table"});

    let (pages, cursors) = time_pages(&cluster, "postgres", metrics.clone(), serde_json::json!([]));
    assert_eq!(pages.iter().map(Vec::len).collect::<Vec<_>>(), [50, 50, 30]);
    // A user with only SELECT reads the same pages: finding the time column needs no more than that.
    assert_eq!(time_pages(&cluster, "reader", metrics.clone(), serde_json::json!([])), (pages.clone(), cursors.clone()));
    let rows: Vec<&Vec<String>> = pages.iter().flatten().collect();
    let times: Vec<&str> = rows.iter().map(|row| row[0].as_str()).collect();
    assert!(times.windows(2).all(|pair| pair[0] >= pair[1]), "{times:?}");
    assert_eq!(times[0], "2026-01-01T21:00:00+03:00");
    let mut values: Vec<i64> = rows.iter().map(|row| row[2].parse().unwrap()).collect();
    values.sort_unstable();
    assert_eq!(values, (0..130).collect::<Vec<_>>());
    // Row 50 is the fourth of the seven at 11:00 UTC (rows 126..129 at 18:00 come first, then six full hours).
    assert_eq!(cursors[1], serde_json::json!({"time": "2026-01-01 14:00:00+03", "skip": 4}));
    assert_eq!(cursors[2], serde_json::json!({"time": "2026-01-01 07:00:00+03", "skip": 5}));

    // Going back to a page with its cursor gives the same rows.
    let again = rust_only(&cluster, "postgres", "app", "open-object", serde_json::json!({"object": metrics, "browse": {"page": 1, "after": cursors[1]}}));
    let again: Vec<Vec<String>> = again["grid"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row.as_array().unwrap().iter().map(|cell| cell["text"].as_str().unwrap().to_owned()).collect())
        .collect();
    assert_eq!(again, pages[1]);

    // A filter narrows the rows and the cursor still pages them.
    let (pages, _) = time_pages(&cluster, "postgres", metrics.clone(), serde_json::json!([{"column": "value", "value": "1"}]));
    let mut values: Vec<i64> = pages.iter().flatten().map(|row| row[2].parse().unwrap()).collect();
    values.sort_unstable();
    assert_eq!(values, (0..130).filter(|x: &i64| x.to_string().contains('1')).collect::<Vec<_>>());

    // An integer time column, with the time left out of the primary-key tie break.
    let ticks = serde_json::json!({"schema": "public", "name": "ticks", "kind": "table"});
    let (pages, cursors) = time_pages(&cluster, "postgres", ticks, serde_json::json!([]));
    assert_eq!(pages.iter().map(Vec::len).collect::<Vec<_>>(), [50, 50, 20]);
    let flat: Vec<(i64, i64)> = pages.iter().flatten().map(|row| (row[0].parse().unwrap(), row[1].parse().unwrap())).collect();
    let mut want: Vec<(i64, i64)> = (0..120).map(|x| (x / 3, x)).collect();
    want.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    assert_eq!(flat, want);
    assert_eq!(cursors[1], serde_json::json!({"time": "23", "skip": 2}));

    // A plain table and a sorted hypertable keep page numbers and name no time order.
    let plain = rust_only(&cluster, "postgres", "app", "open-object", serde_json::json!({"object": {"schema": "public", "name": "plain", "kind": "table"}}));
    assert!(plain.get("time_order").is_none(), "{plain}");
    assert_eq!(plain["grid"]["rows"][0][0]["text"], "1");
    let sorted =
        rust_only(&cluster, "postgres", "app", "open-object", serde_json::json!({"object": metrics, "browse": {"sorts": [{"column": "value"}], "page": 1}}));
    assert!(sorted.get("time_order").is_none(), "{sorted}");
    assert_eq!(sorted["grid"]["rows"][0][2]["text"], "50");

    // A cursor is refused with sorts, and where there is no time order to continue.
    let cursor = serde_json::json!({"time": "2026-01-01 11:00:00+00", "skip": 4});
    for (object, browse) in [
        (metrics.clone(), serde_json::json!({"sorts": [{"column": "value"}], "after": cursor})),
        (serde_json::json!({"schema": "public", "name": "plain", "kind": "table"}), serde_json::json!({"after": cursor})),
        (metrics.clone(), serde_json::json!({"after": {"time": "", "skip": 0}})),
    ] {
        let refused = rust_only(&cluster, "postgres", "app", "open-object", serde_json::json!({"object": object, "browse": browse}));
        assert!(refused.get("grid").is_none() && refused.get("native_read_issue").is_some(), "{refused}");
    }
}

/// TimescaleDB's own schemas stay out of the schema names, and a snapshot leaves out the chunks and compressed chunks
/// a hypertable keeps in the user's schema, also for a user with only SELECT. A plain table beside hypertables keeps
/// its append proof; a hypertable, a parent of its chunks, gets none, as any table with inheritance. TimescaleDB's
/// own event triggers still stop a migration.
#[test]
fn timescaledb_schema_snapshots_leave_out_chunks() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start_timescale() else { return };
    let hypertable = |schema: &str, extra: &str| {
        [
            format!("CREATE TABLE {schema}.metrics (ts timestamptz NOT NULL, device int, value float8{extra})"),
            format!("SELECT create_hypertable('{schema}.metrics', 'ts', associated_schema_name => '{schema}', chunk_time_interval => interval '1 day')"),
            format!(
                "INSERT INTO {schema}.metrics (ts, device, value) SELECT '2026-01-01 00:00+00'::timestamptz + x * interval '1 hour', x % 4, x FROM generate_series(0, 95) x"
            ),
            format!("ALTER TABLE {schema}.metrics SET (timescaledb.compress, timescaledb.compress_segmentby = 'device')"),
            format!("SELECT count(compress_chunk(c)) FROM show_chunks('{schema}.metrics', older_than => '2026-01-03 00:00+00'::timestamptz) c"),
        ]
    };
    let mut statements = vec!["CREATE ROLE reader LOGIN PASSWORD 'secret'".to_owned(), "CREATE EXTENSION timescaledb".to_owned()];
    statements.extend(["CREATE SCHEMA src", "CREATE SCHEMA dst"].map(str::to_owned));
    statements.extend(hypertable("src", ", note text"));
    statements.extend(hypertable("dst", ""));
    statements.extend(
        [
            "CREATE MATERIALIZED VIEW dst.metrics_hourly WITH (timescaledb.continuous) AS \
             SELECT time_bucket('1 hour', ts) AS bucket, device, avg(value) FROM dst.metrics GROUP BY 1, 2 WITH NO DATA",
            "CREATE TABLE src.plain (id int PRIMARY KEY, note int)",
            "CREATE TABLE dst.plain (id int PRIMARY KEY)",
            "GRANT USAGE ON SCHEMA src, dst TO reader",
            "GRANT SELECT ON ALL TABLES IN SCHEMA src, dst TO reader",
        ]
        .map(str::to_owned),
    );
    for sql in &statements {
        cluster.psql_in("app", sql);
    }
    let tables = |snapshot: &serde_json::Value| -> Vec<String> {
        snapshot["tables"]
            .as_array()
            .unwrap_or_else(|| panic!("{snapshot}"))
            .iter()
            .map(|table| format!("{} {}", table["object"]["name"].as_str().unwrap(), table["object"]["kind"].as_str().unwrap()))
            .collect()
    };
    for user in ["postgres", "reader"] {
        let names = rust_only(&cluster, user, "app", "native-schema-names", serde_json::json!({}));
        assert_eq!(names["schema_names"], serde_json::json!(["dst", "public", "src"]), "{user}");
        let snapshot = rust_only(&cluster, user, "app", "native-schema-snapshot", serde_json::json!({"schema_name": "dst"}))["snapshot"].clone();
        assert_eq!(tables(&snapshot), ["metrics table", "metrics_hourly view", "plain table"], "{user}");
        assert_eq!(snapshot["scope_complete"], true, "{user}");
        assert_eq!(snapshot["namespaces"], serde_json::json!(["dst", "public", "src"]), "{user}");
        // Completion lists neither TimescaleDB's schemas nor chunks, and knows the extension is there.
        let catalog = rust_only(&cluster, user, "app", "sql-catalog", serde_json::json!({}))["sql_catalog"].clone();
        assert_eq!(catalog["timescale"], true, "{catalog}");
        let mut listed: Vec<String> = catalog["tables"]
            .as_array()
            .unwrap()
            .iter()
            .map(|table| format!("{}.{}", table["schema"].as_str().unwrap(), table["name"].as_str().unwrap()))
            .collect();
        listed.sort();
        assert_eq!(listed, ["dst.metrics", "dst.metrics_hourly", "dst.plain", "src.metrics", "src.plain"], "{user}");
        // A plan shows the chunks TimescaleDB leaves out when the query starts.
        let plan = rust_only(
            &cluster,
            user,
            "app",
            "explain",
            serde_json::json!({"sql": "SELECT * FROM dst.metrics WHERE ts > '2026-01-03 00:00+00'::timestamptz + (now() - now())"}),
        );
        let lines: Vec<&str> = plan["grid"]["rows"].as_array().unwrap_or_else(|| panic!("{plan}")).iter().map(|row| row[0]["text"].as_str().unwrap()).collect();
        assert!(lines.iter().any(|line| line.contains("Chunks excluded during startup")), "{lines:#?}");
        // An internal schema can no longer be chosen.
        let internal = rust_only(&cluster, user, "app", "native-schema-snapshot", serde_json::json!({"schema_name": "_timescaledb_internal"}));
        assert!(internal.get("snapshot").is_none(), "{internal}");
    }

    let source = migration_snapshot(&cluster, "src");
    let target = migration_snapshot(&cluster, "dst");
    let proof = |snapshot: &serde_json::Value, name: &str| {
        snapshot.as_array().unwrap().iter().find(|table| table["object"]["name"] == name).map(|table| table["migration_append"].clone()).unwrap()
    };
    assert!(proof(&source, "metrics").is_null() && proof(&target, "metrics").is_null());
    assert!(!proof(&source, "plain").is_null() && !proof(&target, "plain").is_null());
    let steps = steps_between(&source, &target, &["plain"]);
    assert_eq!(steps.as_array().map(Vec::len), Some(1), "{steps}");
    // TimescaleDB's own event triggers do not stop a migration: it reviews and applies.
    let reviewed = reply_of(&migration_run(&cluster, true, "native-migration-review", &migration_fields(&cluster, &steps, None), &[], None).stdout);
    let digest = reviewed["native_migration"]["digest"].as_str().unwrap_or_else(|| panic!("{reviewed}")).to_owned();
    let applied = reply_of(&migration_run(&cluster, true, "native-migration-apply", &migration_fields(&cluster, &steps, Some(&digest)), &[], None).stdout);
    assert!(applied.get("native_migration_issue").is_none(), "{applied}");
    let columns = |schema: &str| {
        let sql = format!("SELECT string_agg(column_name::text, ',' ORDER BY ordinal_position) FROM information_schema.columns WHERE table_schema = '{schema}' AND table_name = 'plain'");
        rust_only(&cluster, "postgres", "app", "query", serde_json::json!({"sql": sql}))["grid"]["rows"][0][0]["text"].as_str().unwrap().to_owned()
    };
    assert_eq!(columns("dst"), columns("src"));
    // Any other enabled trigger still stops it, even one that runs TimescaleDB's own function.
    let (source, target) = (migration_snapshot(&cluster, "src"), migration_snapshot(&cluster, "dst"));
    assert_eq!(steps_between(&source, &target, &["plain"]).as_array().map(Vec::len), Some(0));
    cluster.psql_in("app", "ALTER TABLE src.plain ADD COLUMN later int");
    let steps = steps_between(&migration_snapshot(&cluster, "src"), &migration_snapshot(&cluster, "dst"), &["plain"]);
    let review = || reply_of(&migration_run(&cluster, true, "native-migration-review", &migration_fields(&cluster, &steps, None), &[], None).stdout);
    assert!(review()["native_migration"]["digest"].is_string());
    cluster.psql_in(
        "app",
        "DO $$ DECLARE f regprocedure; BEGIN SELECT evtfoid::regprocedure INTO f FROM pg_event_trigger WHERE evtevent = 'ddl_command_end' LIMIT 1;
         EXECUTE format('CREATE EVENT TRIGGER borrowed ON ddl_command_end EXECUTE FUNCTION %s()', f::regproc); END $$",
    );
    assert_eq!(review()["native_migration_issue"]["code"], "event_triggers");
    cluster.psql_in("app", "DROP EVENT TRIGGER borrowed");
    cluster.psql_in("app", "CREATE FUNCTION public.ddl_noop() RETURNS event_trigger LANGUAGE plpgsql AS 'BEGIN END'");
    cluster.psql_in("app", "CREATE EVENT TRIGGER ddl_noop ON ddl_command_start EXECUTE FUNCTION public.ddl_noop()");
    assert_eq!(review()["native_migration_issue"]["code"], "event_triggers");
    cluster.psql_in("app", "DROP EVENT TRIGGER ddl_noop");

    // Hypertable settings are definitions of the table: the same settings compare equal, a changed chunk interval
    // does not. A plain table gets none.
    let timescale = |snapshot: &serde_json::Value, name: &str| -> Vec<(String, String)> {
        let table = snapshot.as_array().unwrap().iter().find(|table| table["object"]["name"] == name).unwrap();
        table["facets"]
            .as_object()
            .unwrap()
            .iter()
            .filter(|(key, _)| key.starts_with("timescale "))
            .map(|(key, value)| (key.clone(), value.as_str().unwrap().to_owned()))
            .collect()
    };
    let settings = timescale(&target, "metrics");
    assert_eq!(settings.iter().map(|(key, _)| key.as_str()).collect::<Vec<_>>(), ["timescale compression", "timescale dimension ts"]);
    assert_eq!(timescale(&source, "metrics"), settings);
    assert!(timescale(&target, "plain").is_empty() && timescale(&target, "metrics_hourly").is_empty());
    cluster.psql_in("app", "SELECT set_chunk_time_interval('dst.metrics', interval '2 days')");
    let changed = timescale(&migration_snapshot(&cluster, "dst"), "metrics");
    assert_eq!(changed[0], settings[0]);
    assert_ne!(changed[1], settings[1]);
}

/// A TimescaleDB part that runs past its 2-second limit is left out and the rest of the structure report still
/// comes: another session holds a chunk under an exclusive lock, so reading the hypertable's size waits.
#[test]
fn timescaledb_structure_leaves_out_a_part_past_its_time_limit() {
    let _replies = common::replies();
    let Some(cluster) = Cluster::start_timescale() else { return };
    for sql in [
        "CREATE EXTENSION timescaledb",
        "CREATE TABLE public.metrics (ts timestamptz NOT NULL, v int)",
        "SELECT create_hypertable('public.metrics', by_range('ts', interval '1 day'))",
        "INSERT INTO public.metrics SELECT '2026-01-01 00:00+00'::timestamptz + x * interval '1 hour', x FROM generate_series(0, 47) x",
    ] {
        cluster.psql_in("app", sql);
    }
    let object = serde_json::json!({"object": {"schema": "public", "name": "metrics", "kind": "table"}});
    let free = rust_only(&cluster, "postgres", "app", "relation-structure", object.clone())["structure"]["timescale"].clone();
    assert!(free["total_bytes"].as_i64().is_some(), "{free}");

    let mut holder = Command::new(cluster.bin.join("psql"))
        .env("PGPASSWORD", "secret")
        .args(["-X", "-v", "ON_ERROR_STOP=1", "-h"])
        .arg(cluster.dir.path())
        .args(["-p", &cluster.port.to_string(), "-U", "postgres", "-d", "app", "-c"])
        .arg("BEGIN; LOCK TABLE _timescaledb_internal._hyper_1_1_chunk IN ACCESS EXCLUSIVE MODE; SELECT pg_sleep(8); COMMIT;")
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    // Wait until the lock is held.
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let started = std::time::Instant::now();
    let reply = rust_only(&cluster, "postgres", "app", "relation-structure", object);
    let elapsed = started.elapsed();
    let _ = holder.kill();
    let _ = holder.wait();
    let details = &reply["structure"]["timescale"];
    assert!(details["total_bytes"].is_null(), "{reply}");
    assert_eq!(details["dimensions"], free["dimensions"], "{reply}");
    assert!(reply["structure"]["columns"].as_array().is_some_and(|columns| columns.len() == 2), "{reply}");
    assert!(elapsed < std::time::Duration::from_secs(6), "{elapsed:?}");
}
