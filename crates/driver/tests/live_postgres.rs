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
        checked(Command::new(self.bin.join("psql")).env("PGPASSWORD", "secret").args(["-X", "-v", "ON_ERROR_STOP=1", "-h"]).arg(self.dir.path()).args([
            "-p",
            &self.port.to_string(),
            "-U",
            "postgres",
            "-d",
            "postgres",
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
