//! Shared by the driver's integration tests: the two drivers and a way to run one as the app does.
//!
//! The Go build is the reference while the port is in progress. `scripts/build-driver.sh` puts it in
//! `target/<profile>/dataflect-database-driver-go`; `DATAFLECT_GO_DRIVER` overrides the path. Without it, tests skip
//! with a visible line, unless `DATAFLECT_REQUIRE_GO_DRIVER=1`.

#![allow(dead_code)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

pub fn rust_driver() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_dataflect-database-driver"))
}

pub fn go_driver() -> Option<PathBuf> {
    let path = std::env::var_os("DATAFLECT_GO_DRIVER")
        .map(PathBuf::from)
        .unwrap_or_else(|| rust_driver().with_file_name(format!("dataflect-database-driver-go{}", std::env::consts::EXE_SUFFIX)));
    if path.is_file() {
        return Some(path);
    }
    assert!(std::env::var_os("DATAFLECT_REQUIRE_GO_DRIVER").is_none(), "the Go driver is missing at {}", path.display());
    eprintln!("SKIPPED: build the Go reference driver with scripts/build-driver.sh ({} is missing)", path.display());
    None
}

/// What one run printed and how it ended.
#[derive(Debug, PartialEq, Eq)]
pub struct Outcome {
    pub stdout: String,
    pub code: Option<i32>,
    /// The exact bytes, for output that is not text.
    pub raw: Vec<u8>,
}

/// How long a driver may take to print its first line before the test gives up on it.
const FIRST_LINE_TIMEOUT: Duration = Duration::from_secs(10);

/// One run as the app does it: a cleared environment, and the request written only after the driver's first line
/// (or its exit), because the app reads the protocol banner before it sends the request. `answer_here` stops the
/// Rust driver from handing the request to the Go build, so a reply proves the Rust code answered it.
pub fn run(driver: &PathBuf, args: &[&str], stdin: &[u8], answer_here: bool) -> Outcome {
    run_timed(driver, args, stdin, answer_here, None, &[]).0
}

/// [`run`], sending SIGTERM `sigterm_after` the request was written, as the app does when the user cancels. Also
/// returns how long the run took from the request to the exit.
/// `env` adds variables to the cleared environment, such as `TZ` to run in another local zone.
pub fn run_timed(
    driver: &PathBuf,
    args: &[&str],
    stdin: &[u8],
    answer_here: bool,
    sigterm_after: Option<Duration>,
    env: &[(&str, &str)],
) -> (Outcome, Duration) {
    let mut command = Command::new(driver);
    command.args(args).env_clear().stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    if answer_here {
        command.env("DATAFLECT_DRIVER_NO_DELEGATION", "1");
    }
    command.envs(env.iter().copied());
    let mut child = command.spawn().unwrap();
    let mut output = child.stdout.take().unwrap();
    let (first_line, waited) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut stdout = Vec::new();
        let mut byte = [0];
        let mut signalled = false;
        while let Ok(1) = output.read(&mut byte) {
            stdout.push(byte[0]);
            if byte[0] == b'\n' && !signalled {
                signalled = true;
                let _ = first_line.send(());
            }
        }
        // EOF also releases the request: the driver ended without a banner.
        let _ = first_line.send(());
        stdout
    });
    if waited.recv_timeout(FIRST_LINE_TIMEOUT).is_err() {
        let _ = child.kill();
        panic!("{} {args:?} printed nothing within {FIRST_LINE_TIMEOUT:?} while waiting for the request", driver.display());
    }
    let mut input = child.stdin.take().unwrap();
    // The driver may exit before reading: a closed pipe is not a failure here.
    let _ = input.write_all(stdin);
    drop(input);
    let started = Instant::now();
    if let Some(delay) = sigterm_after {
        std::thread::sleep(delay);
        #[cfg(unix)]
        // SAFETY: the PID of our own unreaped child.
        unsafe {
            libc::kill(child.id() as i32, libc::SIGTERM)
        };
    }
    let status = child.wait().unwrap();
    let elapsed = started.elapsed();
    let stdout = reader.join().unwrap();
    (Outcome { stdout: String::from_utf8_lossy(&stdout).into_owned(), code: status.code(), raw: stdout }, elapsed)
}

/// The Go reply, after checking that the Rust driver gives the same one. `answer_here` also requires that the Rust
/// code produced it without the Go build.
pub fn same(args: &[&str], stdin: &[u8], answer_here: bool) -> Option<Outcome> {
    let go = go_driver()?;
    let want = run(&go, args, stdin, false);
    let have = run(&rust_driver(), args, stdin, answer_here);
    assert_eq!(have, want, "args {args:?}, request {}: the Rust driver differs from the Go reference", String::from_utf8_lossy(stdin));
    Some(want)
}

pub fn checked(command: &mut Command) {
    let output = command.output().unwrap();
    assert!(output.status.success(), "{command:?}: {}", String::from_utf8_lossy(&output.stderr));
}

pub fn openssl(dir: &Path, args: &[&str]) {
    checked(Command::new("openssl").current_dir(dir).args(args));
}

/// A test CA and a server certificate it signed for `127.0.0.1` only, plus an unrelated CA.
pub fn certificates(dir: &Path) {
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

/// Client certificates: `client` for `certuser` from the test CA, and `stranger` for `certuser` from the other CA.
pub fn client_certificates(dir: &Path) {
    std::fs::write(dir.join("client.ext"), "basicConstraints=CA:FALSE\nextendedKeyUsage=clientAuth\n").unwrap();
    for (name, ca) in [("client", "ca"), ("stranger", "other-ca")] {
        openssl(
            dir,
            &["req", "-new", "-newkey", "rsa:2048", "-nodes", "-keyout", &format!("{name}.key"), "-out", &format!("{name}.csr"), "-subj", "/CN=certuser"],
        );
        openssl(
            dir,
            &[
                "x509",
                "-req",
                "-in",
                &format!("{name}.csr"),
                "-CA",
                &format!("{ca}.pem"),
                "-CAkey",
                &format!("{ca}.key"),
                "-CAcreateserial",
                "-out",
                &format!("{name}.pem"),
                "-days",
                "2",
                "-extfile",
                "client.ext",
            ],
        );
    }
}

/// The reply with the elapsed time, which differs between any two runs, set to 0.
pub fn without_elapsed(stdout: &str) -> String {
    let Some(start) = stdout.find("\"query_elapsed_ms\":") else { return stdout.to_owned() };
    let digits = start + "\"query_elapsed_ms\":".len();
    let end = stdout[digits..].find(|char: char| !char.is_ascii_digit()).map_or(stdout.len(), |end| digits + end);
    format!("{}0{}", &stdout[..digits], &stdout[end..])
}

/// A reply with each statement's elapsed milliseconds set to zero, since they differ from run to run.
pub fn without_script_elapsed(stdout: &str) -> String {
    let mut text = stdout.to_owned();
    let mut from = 0;
    while let Some(found) = text[from..].find("\"query_elapsed_ms\":") {
        let digits = from + found + "\"query_elapsed_ms\":".len();
        let end = text[digits..].find(|char: char| !char.is_ascii_digit()).map_or(text.len(), |end| digits + end);
        text.replace_range(digits..end, "0");
        from = digits;
    }
    text
}

/// A disposable OpenSSH server on loopback that only lets this user in with a test key, and the client
/// configuration for it: `jump` trusts its host key, `unknown` has no host key on file and `changed` another key.
pub struct Bastion {
    dir: tempfile::TempDir,
    sshd: std::process::Child,
}

impl Bastion {
    pub fn start() -> Option<Self> {
        if !Path::new("/usr/sbin/sshd").exists() || !Path::new("/usr/bin/ssh").exists() {
            return None;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).display().to_string();
        for key in ["host_key", "other_host_key", "client_key"] {
            checked(Command::new("ssh-keygen").args(["-q", "-t", "ed25519", "-N", "", "-C", "", "-f", &path(key)]));
        }
        std::fs::copy(path("client_key.pub"), path("authorized_keys")).unwrap();
        let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        std::fs::write(
            path("sshd_config"),
            format!(
                "Port {port}\nListenAddress 127.0.0.1\nHostKey {}\nAuthorizedKeysFile {}\nPidFile {}\nStrictModes no\nPasswordAuthentication no\nKbdInteractiveAuthentication no\nUsePAM no\nAllowTcpForwarding yes\nPermitTTY no\n",
                path("host_key"),
                path("authorized_keys"),
                path("sshd.pid")
            ),
        )
        .unwrap();
        let host_key = |name: &str| std::fs::read_to_string(path(&format!("{name}.pub"))).unwrap();
        std::fs::write(path("known_hosts"), format!("[127.0.0.1]:{port} {}", host_key("host_key"))).unwrap();
        std::fs::write(path("changed_hosts"), format!("[127.0.0.1]:{port} {}", host_key("other_host_key"))).unwrap();
        std::fs::write(path("no_hosts"), "").unwrap();
        let user = std::env::var("USER").unwrap();
        let mut config = String::new();
        for (alias, known) in [("jump", "known_hosts"), ("unknown", "no_hosts"), ("changed", "changed_hosts")] {
            config.push_str(&format!(
                "Host {alias}\n  HostName 127.0.0.1\n  Port {port}\n  User {user}\n  IdentityFile {}\n  IdentitiesOnly yes\n  UserKnownHostsFile {}\n  GlobalKnownHostsFile /dev/null\n",
                path("client_key"),
                path(known)
            ));
        }
        std::fs::write(path("ssh_config"), config).unwrap();
        let sshd = Command::new("/usr/sbin/sshd").args(["-D", "-f", &path("sshd_config"), "-E", &path("sshd.log")]).spawn().unwrap();
        // The bastion owns the process from here, so dropping it stops sshd even if it never listens.
        let bastion = Self { dir, sshd };
        for _ in 0..100 {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return Some(bastion);
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        panic!("sshd did not start: {}", std::fs::read_to_string(bastion.dir.path().join("sshd.log")).unwrap_or_default());
    }

    pub fn config(&self) -> String {
        self.dir.path().join("ssh_config").display().to_string()
    }
}

impl Drop for Bastion {
    fn drop(&mut self) {
        let _ = self.sshd.kill();
        let _ = self.sshd.wait();
    }
}

/// The banner every native invocation writes first.
pub const BANNER: &str = "dataflect-database-driver native-protocol=32\n";

/// Go answered some request shapes the app never sends (extra or missing fields it ignored, older paging, a
/// writable SQL Server profile). The Rust driver refuses those as Go refuses a request it cannot read: the issue of
/// the operation's family, the general refusal, or for an export a failure without frames.
pub fn refusal(operation: &str) -> Outcome {
    let line = match operation {
        "native-export-csv" | "native-export-jsonl" => {
            return Outcome { stdout: BANNER.into(), code: Some(1), raw: BANNER.as_bytes().to_vec() };
        }
        "native-sqlserver-row-review" | "native-sqlserver-row-apply" => r#"{"native_sqlserver_edit_issue":{"code":"invalid_request"}}"#,
        "native-query-script" => r#"{"query_script_issue":{"code":"invalid_request"}}"#,
        "native-sql-write-review" | "native-sql-write-apply" => r#"{"native_sql_write_issue":{"code":"invalid_request"}}"#,
        "native-migration-review" | "native-migration-apply" => r#"{"native_migration_issue":{"code":"invalid_request"}}"#,
        "native-import-inspect" | "native-import-preview" | "native-import-apply" => r#"{"native_import_issue":{"code":"invalid_request"}}"#,
        "native-data-transfer" => r#"{"native_data_transfer_issue":{"code":"invalid_request"}}"#,
        "native-data-snapshot" | "native-data-scan" | "native-data-probe" => r#"{"native_data_issue":{"code":"invalid_request"}}"#,
        _ => r#"{"error":"Invalid database request."}"#,
    };
    let stdout = format!("{BANNER}{line}\n");
    Outcome { raw: stdout.as_bytes().to_vec(), stdout, code: Some(0) }
}

/// Whether Go's reply to a shape the Rust driver does not take was itself a refusal.
pub fn refused(want: &Outcome) -> bool {
    let reply = want.stdout.strip_prefix(BANNER).unwrap_or(&want.stdout);
    (want.code == Some(1) && reply.is_empty())
        || reply.contains(r#""error":"Invalid database request.""#)
        || reply.contains(r#"{"code":"invalid_request"}"#)
        || reply.contains(r#"{"code":"invalid_parameters"}"#)
}

/// For a request the Rust driver used to hand to Go (`answer_here` false): when Go refused it too, nothing more to
/// check here (the caller compares both replies); otherwise the Rust driver must give its refusal. True when the
/// caller should still compare the replies.
pub fn compare_left_to_go(have: &Outcome, want: &Outcome, operation: &str, answer_here: bool, request: &str) -> bool {
    if answer_here || refused(want) {
        return true;
    }
    assert_eq!(*have, refusal(operation), "{request}: a shape the app never sends is refused");
    false
}
