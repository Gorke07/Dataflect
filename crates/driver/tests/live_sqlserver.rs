//! Differential tests against a real SQL Server: a disposable SQL Server 2022 container (`DATAFLECT_TEST_MSSQL_IMAGE`,
//! else `mcr.microsoft.com/mssql/server:2022-latest`) that forces encryption with a certificate from the test CA,
//! run with `docker` (`DATAFLECT_TEST_DOCKER` names another binary). The image is never pulled here: without Docker
//! or the image the tests skip with a visible line, unless `DATAFLECT_REQUIRE_TOOLS=1`.

mod common;

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use common::{certificates, go_driver, run, run_timed, rust_driver};

const IMAGE: &str = "mcr.microsoft.com/mssql/server:2022-latest";
const SA_PASSWORD: &str = "Dataflect-Test-1";
const APP_PASSWORD: &str = "App-Secret-1";

fn docker() -> PathBuf {
    std::env::var_os("DATAFLECT_TEST_DOCKER").map_or_else(|| PathBuf::from("docker"), PathBuf::from)
}

fn image() -> String {
    std::env::var("DATAFLECT_TEST_MSSQL_IMAGE").unwrap_or_else(|_| IMAGE.to_owned())
}

/// A docker command's output, or `None` when it failed or outlived `limit`: the CLI has hung on a wedged engine.
fn docker_output(args: &[&str], limit: Duration) -> Option<String> {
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
            return status.success().then_some(text);
        }
        if started.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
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
    dir: tempfile::TempDir,
}

impl Server {
    fn start() -> Option<Self> {
        if docker_output(&["info", "--format", "{{.ServerVersion}}"], Duration::from_secs(20)).is_none() {
            return skip("docker is not running (set DATAFLECT_TEST_DOCKER)");
        }
        let image = image();
        if docker_output(&["image", "inspect", "--format", "{{.Id}}", &image], Duration::from_secs(20)).is_none() {
            return skip(&format!("the image {image} is missing (docker pull --platform linux/amd64 {image})"));
        }
        let dir = tempfile::tempdir().unwrap();
        certificates(dir.path());
        // The server runs as its own user in the container.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path().join("server.key"), std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        std::fs::write(
            dir.path().join("mssql.conf"),
            "[network]\ntlscert = /var/opt/dataflect/server.pem\ntlskey = /var/opt/dataflect/server.key\ntlsprotocols = 1.2\nforceencryption = 1\n",
        )
        .unwrap();
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let name = format!("dataflect-mssql-test-{}-{port}", std::process::id());
        let mount = format!("{}:/var/opt/dataflect:ro", dir.path().display());
        let config = format!("{}:/var/opt/mssql/mssql.conf:ro", dir.path().join("mssql.conf").display());
        let publish = format!("127.0.0.1:{port}:1433");
        let password = format!("MSSQL_SA_PASSWORD={SA_PASSWORD}");
        let started = docker_output(
            &[
                "run",
                "-d",
                "--rm",
                "--platform",
                "linux/amd64",
                "--name",
                &name,
                "-e",
                "ACCEPT_EULA=Y",
                "-e",
                &password,
                "-p",
                &publish,
                "-v",
                &mount,
                "-v",
                &config,
                &image,
            ],
            Duration::from_secs(60),
        );
        let server = Self { name, port, dir };
        assert!(started.is_some(), "the SQL Server container did not start");
        let deadline = Instant::now() + Duration::from_secs(180);
        loop {
            let logs = docker_output(&["logs", &server.name], Duration::from_secs(20)).unwrap_or_default();
            if logs.contains("SQL Server is now ready for client connections") {
                break;
            }
            assert!(Instant::now() < deadline, "SQL Server did not become ready:\n{logs}");
            std::thread::sleep(Duration::from_secs(2));
        }
        // Recovery of the system databases can still be running: retry the first statement for a while.
        let deadline = Instant::now() + Duration::from_secs(60);
        while server.sql("master", "SELECT 1").is_none() {
            assert!(Instant::now() < deadline, "SQL Server did not accept the administrator");
            std::thread::sleep(Duration::from_secs(1));
        }
        Some(server)
    }

    /// Runs a batch as the administrator, returning its output, or `None` when it failed.
    fn sql(&self, database: &str, batch: &str) -> Option<String> {
        docker_output(
            &["exec", &self.name, "/opt/mssql-tools18/bin/sqlcmd", "-C", "-b", "-S", "localhost", "-U", "sa", "-P", SA_PASSWORD, "-d", database, "-Q", batch],
            Duration::from_secs(60),
        )
    }

    fn exec(&self, database: &str, batch: &str) {
        assert!(self.sql(database, batch).is_some(), "{batch}");
    }

    fn ca(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(format!("{name}.pem"))).unwrap()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = docker_output(&["rm", "-f", &self.name], Duration::from_secs(30));
    }
}

/// The base request for `operation` against `port`, with source fields changed by `edit`.
fn request(operation: &str, port: u16, ca: &str, edit: impl FnOnce(&mut serde_json::Value)) -> Vec<u8> {
    let mut value = serde_json::json!({
        "operation": operation,
        "source": {
            "engine": "sqlserver",
            "host": "127.0.0.1",
            "port": port,
            "database": "app",
            "user": "app",
            "password": APP_PASSWORD,
            "read_only": true,
            "ca_certificate_pem": ca,
        },
    });
    edit(&mut value);
    serde_json::to_vec(&value).unwrap()
}

/// The reply with its varying parts fixed: the connect time of a diagnostics grid.
fn stable(stdout: &str) -> String {
    let marker = "\"Connect and verify\"},{\"kind\":\"text\",\"text\":\"";
    let Some(start) = stdout.find(marker) else { return stdout.to_owned() };
    let digits = start + marker.len();
    let end = stdout[digits..].find(|char: char| !char.is_ascii_digit()).map_or(stdout.len(), |end| digits + end);
    format!("{}0{}", &stdout[..digits], &stdout[end..])
}

/// Asserts both drivers give the same reply to `body`, the Rust one without the Go build when `answer_here`, and
/// returns it.
fn compare(operation: &str, body: &[u8], answer_here: bool) -> Option<String> {
    let go = go_driver()?;
    let args = ["--native-protocol=32", operation];
    let want = run(&go, &args, body, false);
    let have = run(&rust_driver(), &args, body, answer_here);
    assert_eq!(
        (stable(&have.stdout), have.code),
        (stable(&want.stdout), want.code),
        "request {}: the Rust driver differs from the Go reference",
        String::from_utf8_lossy(body)
    );
    Some(want.stdout)
}

/// A server that answers each connection with `reply` (`None`: closes it, `Some(empty)`: says nothing) after
/// reading the client's first packet.
fn fake_server(reply: Option<Vec<u8>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let reply = reply.clone();
            std::thread::spawn(move || answer(&mut stream, reply));
        }
    });
    port
}

fn answer(stream: &mut TcpStream, reply: Option<Vec<u8>>) {
    let mut header = [0u8; 8];
    if stream.read_exact(&mut header).is_err() {
        return;
    }
    let size = usize::from(u16::from_be_bytes([header[2], header[3]]));
    let mut body = vec![0u8; size.saturating_sub(8)];
    let _ = stream.read_exact(&mut body);
    match reply {
        None => {}
        Some(reply) if reply.is_empty() => std::thread::sleep(Duration::from_secs(30)),
        Some(reply) => {
            let _ = stream.write_all(&reply);
            let mut rest = Vec::new();
            let _ = stream.read_to_end(&mut rest);
        }
    }
}

/// A PRELOGIN reply packet holding `options` (token and value), with `kind` as its packet type.
fn prelogin_reply(kind: u8, options: &[(u8, &[u8])]) -> Vec<u8> {
    let mut body = Vec::new();
    let mut offset = (5 * options.len() + 1) as u16;
    for (token, value) in options {
        body.push(*token);
        body.extend_from_slice(&offset.to_be_bytes());
        body.extend_from_slice(&(value.len() as u16).to_be_bytes());
        offset += value.len() as u16;
    }
    body.push(0xFF);
    for (_, value) in options {
        body.extend_from_slice(value);
    }
    let size = (body.len() + 8) as u16;
    let mut packet = vec![kind, 1, (size >> 8) as u8, size as u8, 0, 0, 1, 0];
    packet.extend(body);
    packet
}

const FIXTURE: &str = "
IF DB_ID('app') IS NULL CREATE DATABASE app;
IF SUSER_ID('app') IS NULL CREATE LOGIN app WITH PASSWORD = 'App-Secret-1', CHECK_POLICY = OFF;
IF SUSER_ID('other') IS NULL CREATE LOGIN other WITH PASSWORD = 'Other-Secret-1', CHECK_POLICY = OFF;
";

const APP_FIXTURE: &str = "
CREATE USER app FOR LOGIN app;
ALTER ROLE db_datareader ADD MEMBER app;
CREATE TABLE dbo.items (id int PRIMARY KEY, name nvarchar(20) NOT NULL);
INSERT INTO dbo.items VALUES (1, N'bir'), (2, N'iki');
";

#[test]
fn sqlserver_reads_match_the_go_driver() {
    let Some(server) = Server::start() else { return };
    if go_driver().is_none() {
        return;
    }
    server.exec("master", FIXTURE);
    server.exec("app", APP_FIXTURE);
    connections_match(&server);
}

/// A change to a request.
type Edit = Box<dyn Fn(&mut serde_json::Value)>;

fn connections_match(server: &Server) {
    let ca = server.ca("ca");
    let port = server.port;
    for operation in ["verify-profile", "connection-diagnostics"] {
        let reply = compare(operation, &request(operation, port, &ca, |_| {}), true).unwrap();
        assert!(reply.contains("profile_verified") || reply.contains("TLS (verified)"), "{reply}");
        // Every way the connection can fail, each with Go's issue.
        let other_ca = server.ca("other-ca");
        let cases: Vec<(&str, Edit)> = vec![
            ("wrong password", Box::new(|value| value["source"]["password"] = "wrong".into())),
            ("unknown login", Box::new(|value| value["source"]["user"] = "nobody".into())),
            (
                "login without a user",
                Box::new(|value| {
                    value["source"]["user"] = "other".into();
                    value["source"]["password"] = "Other-Secret-1".into();
                }),
            ),
            ("unknown database", Box::new(|value| value["source"]["database"] = "nodb".into())),
            ("database in another case", Box::new(|value| value["source"]["database"] = "APP".into())),
            ("another database", Box::new(|value| value["source"]["database"] = "master".into())),
            ("another CA", Box::new(move |value| value["source"]["ca_certificate_pem"] = other_ca.clone().into())),
            ("host not in the certificate", Box::new(|value| value["source"]["host"] = "localhost".into())),
            ("system trust store", Box::new(|value| value["source"]["ca_certificate_pem"] = serde_json::Value::Null)),
            (
                "CA that is not one",
                Box::new(|value| value["source"]["ca_certificate_pem"] = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n".into()),
            ),
            ("closed port", Box::new(|value| value["source"]["port"] = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port().into())),
        ];
        for (name, edit) in &cases {
            let body = request(operation, port, &ca, edit);
            let reply = compare(operation, &body, true).unwrap();
            assert!(reply.contains("native_read_issue") || name.contains("another database"), "{name}: {reply}");
        }
        // Servers that end the exchange early or will not encrypt.
        let fakes: Vec<(&str, Option<Vec<u8>>)> = vec![
            ("closed after prelogin", None),
            ("encryption not supported", Some(prelogin_reply(4, &[(0, &[16, 0, 0, 0, 0, 0]), (1, &[2])]))),
            ("encryption off", Some(prelogin_reply(4, &[(0, &[16, 0, 0, 0, 0, 0]), (1, &[0])]))),
            ("no encryption option", Some(prelogin_reply(4, &[(0, &[16, 0, 0, 0, 0, 0])]))),
            ("prelogin packet type", Some(prelogin_reply(18, &[(1, &[1])]))),
            ("option outside the reply", Some(prelogin_reply(4, &[(1, &[1])]).into_iter().take(14).collect())),
            ("encryption on, then nothing", Some(prelogin_reply(4, &[(0, &[16, 0, 0, 0, 0, 0]), (1, &[1])]))),
        ];
        for (name, reply) in fakes {
            let fake = fake_server(reply);
            let body = request(operation, fake, &ca, |_| {});
            let reply = compare(operation, &body, true).unwrap();
            assert!(reply.contains("native_read_issue"), "{name}: {reply}");
        }
        // A server that never answers: SIGTERM cancels the read in both drivers.
        let silent = fake_server(Some(Vec::new()));
        let body = request(operation, silent, &ca, |_| {});
        let args = ["--native-protocol=32", operation];
        let go = go_driver().unwrap();
        let (want, _) = run_timed(&go, &args, &body, false, Some(Duration::from_millis(500)), &[]);
        let (have, elapsed) = run_timed(&rust_driver(), &args, &body, true, Some(Duration::from_millis(500)), &[]);
        assert_eq!(have, want);
        assert!(want.stdout.contains("cancelled"), "{}", want.stdout);
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        // Requests the Rust driver leaves to Go: still the same reply through the Go build.
        let delegated: Vec<Edit> = vec![
            Box::new(|value| value["source"]["read_only"] = false.into()),
            Box::new(|value| value["source"]["user"] = "dom\\app".into()),
            Box::new(|value| value["source"]["local_plaintext"] = true.into()),
            Box::new(|value| value["source"]["ssh_bastion"] = "jump".into()),
            Box::new(|value| value["sql"] = "SELECT 1".into()),
        ];
        for edit in &delegated {
            compare(operation, &request(operation, port, &ca, edit), false);
        }
    }
}
