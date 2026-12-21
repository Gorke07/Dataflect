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

use common::{certificates, reference, run, run_timed, rust_driver};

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
    docker_run(args, limit).and_then(|(success, text)| success.then_some(text))
}

/// Whether a docker command succeeded and its output, or `None` when it could not run or outlived `limit`.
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
        let args =
            ["exec", &self.name, "/opt/mssql-tools18/bin/sqlcmd", "-C", "-b", "-S", "localhost", "-U", "sa", "-P", SA_PASSWORD, "-d", database, "-Q", batch];
        let outcome = docker_run(&args, Duration::from_secs(120));
        assert!(matches!(outcome, Some((true, _))), "{outcome:?}");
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

/// The reply with its varying parts fixed: the connect time of a diagnostics grid and a query's time.
fn stable(stdout: &str) -> String {
    let stdout = &mask_digits(stdout, "\"query_elapsed_ms\":");
    let marker = "\"Connect and verify\"},{\"kind\":\"text\",\"text\":\"";
    let Some(start) = stdout.find(marker) else { return stdout.to_owned() };
    let digits = start + marker.len();
    let end = stdout[digits..].find(|char: char| !char.is_ascii_digit()).map_or(stdout.len(), |end| digits + end);
    format!("{}0{}", &stdout[..digits], &stdout[end..])
}

fn mask_digits(text: &str, marker: &str) -> String {
    let Some(start) = text.find(marker) else { return text.to_owned() };
    let digits = start + marker.len();
    let end = text[digits..].find(|char: char| !char.is_ascii_digit()).map_or(text.len(), |end| digits + end);
    format!("{}0{}", &text[..digits], &text[end..])
}

/// Asserts both drivers give the same reply to `body`, the Rust one without the Go build when `answer_here`, and
/// returns it.
fn compare(operation: &str, body: &[u8], answer_here: bool) -> Option<String> {
    let go = reference();
    let args = ["--native-protocol=32", operation];
    let want = run(&go, &args, body, false);
    let have = run(&rust_driver(), &args, body, answer_here);
    if !common::compare_left_to_go(&have, &want, operation, answer_here, &String::from_utf8_lossy(body)) {
        return Some(have.stdout);
    }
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
IF DB_ID('wide') IS NULL CREATE DATABASE wide;
IF DB_ID('odd') IS NULL CREATE DATABASE odd;
IF SUSER_ID('app') IS NULL CREATE LOGIN app WITH PASSWORD = 'App-Secret-1', CHECK_POLICY = OFF;
IF SUSER_ID('other') IS NULL CREATE LOGIN other WITH PASSWORD = 'Other-Secret-1', CHECK_POLICY = OFF;
";

const APP_FIXTURE: &str = "
CREATE USER app FOR LOGIN app;
ALTER ROLE db_datareader ADD MEMBER app;
CREATE TABLE dbo.items (id int PRIMARY KEY, name nvarchar(20) NOT NULL, total AS id * 2, shape geography NULL, tree hierarchyid NULL, doc xml NULL, anything sql_variant NULL);
INSERT INTO dbo.items (id, name) VALUES (1, N'bir'), (2, N'iki');
EXEC('CREATE SCHEMA [şema]');
EXEC('CREATE SCHEMA [Sales Data]');
CREATE TABLE [şema].[Ürün] ([Adı] nvarchar(40), [fiyat] decimal(10,2));
CREATE TABLE [Sales Data].[Order]] Lines] (id int PRIMARY KEY, [note] varchar(30));
EXEC('CREATE VIEW dbo.item_names AS SELECT id, name FROM dbo.items');
CREATE TABLE dbo.secret (id int, code int);
DENY SELECT ON dbo.secret TO app;
CREATE TABLE dbo.partial (id int, hidden_code int);
DENY SELECT ON dbo.partial (hidden_code) TO app;
CREATE TABLE dbo.history_items (id int PRIMARY KEY, valid_from datetime2 GENERATED ALWAYS AS ROW START, valid_to datetime2 GENERATED ALWAYS AS ROW END, PERIOD FOR SYSTEM_TIME (valid_from, valid_to)) WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = dbo.history_items_old));
";

const BROWSE_FIXTURE: &str = "
CREATE TABLE dbo.kinds (
    id int PRIMARY KEY,
    c_bigint bigint, c_int int, c_smallint smallint, c_tinyint tinyint, c_bit bit,
    c_decimal decimal(38,10), c_numeric numeric(5,0), c_money money, c_smallmoney smallmoney, c_float float, c_real real,
    c_date date, c_time time(7), c_time0 time(0), c_datetime datetime, c_smalldatetime smalldatetime,
    c_datetime2 datetime2(7), c_datetime2_3 datetime2(3), c_dto datetimeoffset(7), c_dto0 datetimeoffset(0),
    c_char char(10), c_varchar varchar(300), c_text text, c_nchar nchar(5), c_nvarchar nvarchar(300), c_ntext ntext,
    c_varcharmax varchar(max), c_nvarcharmax nvarchar(max),
    c_binary binary(4), c_varbinary varbinary(100), c_image image, c_varbinarymax varbinary(max),
    c_rowversion rowversion, c_guid uniqueidentifier, c_xml xml, c_variant sql_variant
);
INSERT INTO dbo.kinds (id, c_bigint, c_int, c_smallint, c_tinyint, c_bit, c_decimal, c_numeric, c_money, c_smallmoney, c_float, c_real,
    c_date, c_time, c_time0, c_datetime, c_smalldatetime, c_datetime2, c_datetime2_3, c_dto, c_dto0,
    c_char, c_varchar, c_text, c_nchar, c_nvarchar, c_ntext, c_varcharmax, c_nvarcharmax,
    c_binary, c_varbinary, c_image, c_varbinarymax, c_guid, c_xml, c_variant)
VALUES
(1, 42, -7, 300, 255, 1, 1234.5600000000, 99999, 12.34, -0.5, 1234567.5, 1.1,
    '2024-02-29', '13:45:56.1234567', '23:59:59', '2024-02-29 13:45:56.997', '2024-02-29 13:46', '2024-02-29 13:45:56.1234567', '2024-02-29 13:45:56.123', '2024-02-29 13:45:56.1234567 +03:00', '2024-02-29 13:45:56 -05:30',
    'abc', 'café', 'long text', N'ğüş', N'Merhaba dünya', N'ntext değer', 'max', N'max ğ',
    0x01020304, 0xDEADBEEF, 0x0A0B, 0x00, '6F9619FF-8B86-D011-B42D-00C04FC964FF', N'<a>b</a>', CAST(5 AS int)),
(2, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
    NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
    NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
    NULL, NULL, NULL, NULL, NULL, NULL, NULL),
(3, -9223372036854775808, -2147483648, -32768, 0, 0, -9999999999999999999999999999.9999999999, -1, -922337203685477.5808, -214748.3648, 1e300, 1.4e-45,
    '0001-01-01', '00:00:00', '00:00:00', '1753-01-01 00:00:00.003', '1900-01-01 00:00', '0001-01-01 00:00:00', '9999-12-31 23:59:59.999', '9999-12-31 23:59:59.9999999 +14:00', '0001-01-01 00:00:00 -14:00',
    '', REPLICATE('x', 300), '', N'', REPLICATE(N'ğ', 150), N'', REPLICATE(CAST('y' AS varchar(max)), 9000), REPLICATE(CAST(N'ü' AS nvarchar(max)), 5000),
    0x00000000, CONVERT(varbinary(100), REPLICATE(CHAR(171), 100)), 0x, CONVERT(varbinary(max), REPLICATE(CAST(CHAR(205) AS varchar(max)), 9000)), '00000000-0000-0000-0000-000000000000', N'', CAST(N'x' AS sql_variant)),
(4, 9223372036854775807, 2147483647, 32767, 128, 1, 0.0000000001, 0, 922337203685477.5807, 214748.3647, -2.5e-300, -3.4e38,
    '9999-12-31', '23:59:59.9999999', '12:00:00', '9999-12-31 23:59:59.997', '2079-06-06 23:59', '2000-01-01 00:00:00.0000001', '2000-01-01 00:00:00.5', '2000-01-01 00:00:00 +00:00', '2000-06-15 12:00:00 +05:45',
    'a	b', CONCAT('line', CHAR(10), 'two'), 'x', N'a', CONCAT(N'zero', NCHAR(0), N'after'), N'y', 'z', N'z',
    0xFFFFFFFF, 0x, 0x00FF, 0x, NEWID(), N'<r/>', CAST(1.5 AS decimal(5,2)));
UPDATE dbo.kinds SET c_guid = '11111111-2222-3333-4444-555555555555' WHERE id = 4;

CREATE TABLE dbo.code_pages (
    id int PRIMARY KEY,
    latin varchar(60) COLLATE Latin1_General_CI_AS, turkish varchar(60) COLLATE Turkish_CI_AS,
    japanese varchar(60) COLLATE Japanese_CI_AS, chinese varchar(60) COLLATE Chinese_PRC_CI_AS,
    korean varchar(60) COLLATE Korean_Wansung_CI_AS, taiwan varchar(60) COLLATE Chinese_Taiwan_Stroke_CI_AS,
    thai varchar(60) COLLATE Thai_CI_AS, cyrillic varchar(60) COLLATE Cyrillic_General_CI_AS,
    greek varchar(60) COLLATE Greek_CI_AS, hebrew varchar(60) COLLATE Hebrew_CI_AS, arabic varchar(60) COLLATE Arabic_CI_AS,
    baltic varchar(60) COLLATE Lithuanian_CI_AS, vietnamese varchar(60) COLLATE Vietnamese_CI_AS,
    czech varchar(60) COLLATE Czech_CI_AS, cp437 varchar(60) COLLATE SQL_Latin1_General_CP437_CI_AS,
    cp850 varchar(60) COLLATE SQL_Latin1_General_CP850_CI_AS, polish varchar(60) COLLATE SQL_Polish_CP1250_CI_AS,
    utf8 varchar(60) COLLATE Latin1_General_100_CI_AS_SC_UTF8, chars char(8) COLLATE Japanese_CI_AS, notes text COLLATE Greek_CI_AS
);
INSERT INTO dbo.code_pages VALUES (1, N'café €', N'ğüşıöçĞÜŞİÖÇ', N'日本語ﾃｷｽﾄ', N'中文测试', N'한국어', N'中文測試', N'ภาษาไทย', N'Привет',
    N'Ελληνικά', N'שלום', N'مرحبا', N'ąčęėįšųūž', N'Tiếng Việt', N'Příliš', N'çüé░▒', N'çüéÆø', N'Zażółć', N'çüé日本', N'日本', N'Ελλάδα');

CREATE TABLE dbo.keyless (n int, label nvarchar(10));
INSERT INTO dbo.keyless SELECT TOP (60) ROW_NUMBER() OVER (ORDER BY (SELECT 1)), N'row' FROM sys.all_objects;
CREATE TABLE dbo.paged (n int PRIMARY KEY, label nvarchar(10), grp int);
INSERT INTO dbo.paged SELECT TOP (120) ROW_NUMBER() OVER (ORDER BY (SELECT 1)), CONCAT(N'row ', ROW_NUMBER() OVER (ORDER BY (SELECT 1))), ROW_NUMBER() OVER (ORDER BY (SELECT 1)) % 7 FROM sys.all_objects;
CREATE TABLE dbo.composite (a int NOT NULL, b nvarchar(5) NOT NULL, v int, CONSTRAINT pk_composite PRIMARY KEY (b, a));
INSERT INTO dbo.composite VALUES (2, N'x', 1), (1, N'y', 2), (1, N'x', 3);
CREATE TABLE dbo.hidden_key (k int PRIMARY KEY, v int);
INSERT INTO dbo.hidden_key VALUES (1, 10), (2, 20);
DENY SELECT ON dbo.hidden_key (k) TO app;
GRANT SHOWPLAN TO app;
";

const STRUCTURE_FIXTURE: &str = "
SET QUOTED_IDENTIFIER ON;
CREATE TABLE dbo.customers (
    id int IDENTITY PRIMARY KEY,
    region char(2) NOT NULL,
    code dbo.money_code,
    label sysname NULL,
    email varchar(200) NULL CONSTRAINT df_email DEFAULT ('none@example.com'),
    score decimal(9,3) NOT NULL DEFAULT 0,
    ratio float(24), created datetime2(3) DEFAULT SYSUTCDATETIME(), offset_at datetimeoffset(0), clock time(5),
    blob varbinary(max), photo varbinary(16), wide nvarchar(max), doubled AS (score * 2) PERSISTED,
    CONSTRAINT uq_customer UNIQUE (region, code),
    CONSTRAINT ck_score CHECK (score >= 0 AND region <> N'XX')
);
CREATE INDEX ix_customer_email ON dbo.customers (email DESC) INCLUDE (score, created) WHERE email IS NOT NULL;
CREATE INDEX ix_disabled ON dbo.customers (ratio);
ALTER INDEX ix_disabled ON dbo.customers DISABLE;
CREATE TABLE dbo.orders (
    order_id int NOT NULL, line int NOT NULL, customer int NOT NULL REFERENCES dbo.customers (id) ON DELETE CASCADE,
    region char(2) NOT NULL, code nvarchar(12) NOT NULL, parent_id int NULL, parent_line int NULL,
    CONSTRAINT pk_orders PRIMARY KEY (order_id, line),
    CONSTRAINT fk_order_customer_code FOREIGN KEY (region, code) REFERENCES dbo.customers (region, code),
    CONSTRAINT fk_parent FOREIGN KEY (parent_id, parent_line) REFERENCES dbo.orders (order_id, line)
);
CREATE TABLE dbo.audit (id int PRIMARY KEY, order_id int, line int, secret_note nvarchar(20),
    CONSTRAINT fk_audit_order FOREIGN KEY (order_id, line) REFERENCES dbo.orders (order_id, line) ON DELETE SET NULL ON UPDATE SET DEFAULT);
DENY SELECT ON dbo.audit (secret_note) TO app;
CREATE TABLE dbo.lonely (id int PRIMARY KEY);
CREATE TABLE dbo.heap (a int, b nvarchar(10));
EXEC('CREATE VIEW dbo.active_customers AS SELECT id, email FROM dbo.customers WHERE score > 0');
EXEC('CREATE VIEW dbo.hidden_view WITH ENCRYPTION AS SELECT id FROM dbo.customers');
GRANT REFERENCES ON TYPE::dbo.money_code TO app;
CREATE TABLE dbo.formulas (id int PRIMARY KEY, a nvarchar(40), b varchar(40), d decimal(9,2), e nvarchar(40));
INSERT INTO dbo.formulas VALUES (1, N'=SUM(A1)', '+1', -5.25, N'line' + NCHAR(13) + NCHAR(10) + N'next'),
    (2, N'@x', '-y', 0, N'\\back'), (3, N' =1', N'', NULL, N'tab' + NCHAR(9)), (4, NCHAR(8203) + N'=2', 'ok', 1.5, N'<b>&amp;</b>');
CREATE TABLE dbo.oversized (id int PRIMARY KEY, body nvarchar(max));
INSERT INTO dbo.oversized VALUES (1, N'small'), (2, REPLICATE(CAST(N'x' AS nvarchar(max)), 300000));
GRANT VIEW DEFINITION ON dbo.customers TO app;
GRANT VIEW DEFINITION ON dbo.active_customers TO app;
";

const WIDE_FIXTURE: &str = "
CREATE USER app FOR LOGIN app;
ALTER ROLE db_datareader ADD MEMBER app;
DECLARE @i int = 0, @statement nvarchar(200);
WHILE @i < 1005 BEGIN
    SET @statement = N'CREATE TABLE dbo.t' + RIGHT('0000' + CAST(@i AS varchar(4)), 4) + N' (a int, b int, c int, d int, e int)';
    EXEC(@statement);
    SET @i += 1;
END;
";

const ODD_FIXTURE: &str = "
CREATE USER app FOR LOGIN app;
ALTER ROLE db_datareader ADD MEMBER app;
DECLARE @statement nvarchar(200) = N'CREATE TABLE dbo.[tab' + CHAR(9) + N'name] (id int)';
EXEC(@statement);
";

#[test]
fn sqlserver_reads_match_the_go_driver() {
    let _replies = common::replies();
    let Some(server) = Server::start() else { return };
    server.exec("master", FIXTURE);
    server.exec("app", APP_FIXTURE);
    server.exec("app", BROWSE_FIXTURE);
    // An alias type must exist before the batch that uses it is compiled.
    server.exec("app", "CREATE TYPE dbo.money_code FROM nvarchar(12) NOT NULL;");
    server.exec("app", STRUCTURE_FIXTURE);
    server.exec("wide", WIDE_FIXTURE);
    server.exec("odd", ODD_FIXTURE);
    connections_match(&server);
    catalogs_match(&server);
    browsing_matches(&server);
    selects_match(&server);
    exports_match(&server);
    structures_match(&server);
    server.exec("app", EDIT_FIXTURE);
    edit_refusals_match(&server);
    #[cfg(feature = "test-machine-policy")]
    edits_apply(&server);
    // CREATE SCHEMA must be alone in its batch.
    server.exec("app", "CREATE SCHEMA snap;");
    server.exec("app", SNAPSHOT_FIXTURE);
    server.exec("app", "CREATE VIEW snap.v AS SELECT id, code FROM snap.parent;");
    server.exec("app", "CREATE TRIGGER snap.parent_audit ON snap.parent AFTER UPDATE AS SET NOCOUNT ON;");
    schema_snapshots_describe_the_schema(&server);
    server.exec("app", SQL_WRITE_FIXTURE);
    sql_writes_need_the_machine_policy(&server);
    #[cfg(feature = "test-machine-policy")]
    sql_writes_apply(&server);
    server.exec("app", "CREATE SCHEMA msrc;");
    server.exec("app", "CREATE SCHEMA mdst;");
    server.exec("app", MIGRATION_FIXTURE);
    server.exec("master", "CREATE DATABASE mig;");
    server.exec("mig", MIGRATION_SOURCE_FIXTURE);
    server.exec("app", MIGRATION_TARGET_FIXTURE);
    migrations_need_the_machine_policy(&server);
    #[cfg(feature = "test-machine-policy")]
    migrations_apply(&server);
    server.exec("app", IMPORT_FIXTURE);
    imports_need_the_machine_policy(&server);
    #[cfg(feature = "test-machine-policy")]
    imports_apply(&server);
    server.exec("app", "CREATE SCHEMA dsa;");
    server.exec("app", "CREATE SCHEMA dsb;");
    server.exec("app", &DATA_FIXTURE.replace("{s}", "dsa"));
    server.exec("app", &DATA_FIXTURE.replace("{s}", "dsb"));
    server.exec("app", "CREATE TYPE dbo.hidden_code FROM int NOT NULL;");
    server.exec("app", DATA_REFUSAL_FIXTURE);
    server.exec("master", "CREATE DATABASE dscopy COLLATE Turkish_CI_AS;");
    server.exec("dscopy", "CREATE USER app FOR LOGIN app;");
    server.exec("dscopy", "CREATE SCHEMA dsa;");
    server.exec(
        "dscopy",
        &format!("{}\nGRANT SELECT ON SCHEMA::dsa TO app;\nCREATE TABLE dbo.ungranted (id int PRIMARY KEY);", DATA_FIXTURE.replace("{s}", "dsa")),
    );
    // Code page 932 maps both the NEC-selected 0xED40 and the IBM 0xFA5C to U+7E8A, which converts back to 0xFA5C:
    // the stored 0xED40 has no exact Unicode text. In a database whose own collation is Japanese, converting bytes to
    // varchar stores them untranslated.
    server.exec("master", "CREATE DATABASE dsjp COLLATE Japanese_CI_AS;");
    server.exec(
        "dsjp",
        "CREATE USER app FOR LOGIN app; ALTER ROLE db_datareader ADD MEMBER app;
        CREATE TABLE dbo.lossy (id int PRIMARY KEY, v varchar(10)); INSERT INTO dbo.lossy VALUES (1, CONVERT(varchar(10), 0xED40));
        CREATE TABLE dbo.exact (id int PRIMARY KEY, v varchar(10)); INSERT INTO dbo.exact VALUES (1, CONVERT(varchar(10), 0x93FA967B));",
    );
    data_snapshots_read_exact_rows(&server);
    server.exec("app", "CREATE SCHEMA sc;");
    server.exec("app", SCAN_FIXTURE);
    data_scans_and_probes_read_exact_pages(&server);
    server.exec("app", SCAN_CLAIM_FIXTURE);
    data_scans_claim_only_their_range(&server);
    server.exec("master", TRANSFER_DATABASES);
    server.exec("tfa", TRANSFER_TABLES);
    server.exec("tfb", TRANSFER_TABLES);
    server.exec("tfa", TRANSFER_SOURCE);
    server.exec("tfb", TRANSFER_TARGET);
    snapshots_offer_deletions_only_without_inbound_foreign_keys(&server);
    transfers_need_the_machine_policy(&server);
    #[cfg(feature = "test-machine-policy")]
    transfers_apply(&server);
}

const MIGRATION_FIXTURE: &str = "
SET QUOTED_IDENTIFIER ON;
CREATE TABLE msrc.orders (id int NOT NULL CONSTRAINT orders_pk PRIMARY KEY, name nvarchar(20) NULL, note nvarchar(40) NULL,
  amount decimal(10,2) NULL, at datetime2(3) NULL, tag varbinary(16) NULL);
CREATE TABLE mdst.orders (id int NOT NULL CONSTRAINT orders_pk PRIMARY KEY, name nvarchar(20) NULL);
INSERT INTO mdst.orders (id, name) VALUES (1, N'bir');
CREATE TABLE msrc.moved (id int NOT NULL CONSTRAINT moved_pk PRIMARY KEY, extra int NULL);
CREATE TABLE mdst.moved (id int NOT NULL CONSTRAINT moved_pk PRIMARY KEY);
CREATE TABLE msrc.locked (id int NOT NULL CONSTRAINT locked_pk PRIMARY KEY, extra int NULL);
CREATE TABLE mdst.locked (id int NOT NULL CONSTRAINT locked_pk PRIMARY KEY);
CREATE TABLE msrc.binary_names (id int NOT NULL CONSTRAINT binary_names_pk PRIMARY KEY, code nvarchar(10) COLLATE Latin1_General_BIN2 NULL);
CREATE TABLE mdst.binary_names (id int NOT NULL CONSTRAINT binary_names_pk PRIMARY KEY);
CREATE TABLE msrc.timed (id int NOT NULL CONSTRAINT timed_pk PRIMARY KEY, valid_from datetime2 GENERATED ALWAYS AS ROW START NOT NULL,
  valid_to datetime2 GENERATED ALWAYS AS ROW END NOT NULL, PERIOD FOR SYSTEM_TIME (valid_from, valid_to), extra int NULL)
  WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = msrc.timed_history));
CREATE TABLE mdst.timed (id int NOT NULL CONSTRAINT timed_pk PRIMARY KEY, valid_from datetime2 GENERATED ALWAYS AS ROW START NOT NULL,
  valid_to datetime2 GENERATED ALWAYS AS ROW END NOT NULL, PERIOD FOR SYSTEM_TIME (valid_from, valid_to))
  WITH (SYSTEM_VERSIONING = ON (HISTORY_TABLE = mdst.timed_history));
CREATE TABLE msrc.plain (id int PRIMARY KEY, qty int NOT NULL DEFAULT 0, CHECK (qty >= 0), code nvarchar(8) NULL UNIQUE, extra int NULL);
CREATE TABLE mdst.plain (id int PRIMARY KEY, qty int NOT NULL DEFAULT 0, CHECK (qty >= 0), code nvarchar(8) NULL UNIQUE);
CREATE TABLE msrc.plain_child (id int PRIMARY KEY, pid int NULL REFERENCES msrc.plain (id), extra int NULL);
CREATE TABLE mdst.plain_child (id int PRIMARY KEY, pid int NULL REFERENCES mdst.plain (id));
CREATE TABLE msrc.denied (id int NOT NULL CONSTRAINT denied_pk PRIMARY KEY, extra int NULL);
CREATE TABLE mdst.denied (id int NOT NULL CONSTRAINT denied_pk PRIMARY KEY);
GRANT SELECT ON SCHEMA::msrc TO app;
GRANT SELECT, ALTER ON SCHEMA::mdst TO app;
DENY ALTER ON mdst.denied TO app;
";

/// A source in another database, and its target in the app database.
const MIGRATION_SOURCE_FIXTURE: &str = "
CREATE USER app FOR LOGIN app;
GRANT VIEW DEFINITION TO app;
EXEC('CREATE SCHEMA xdb');
CREATE TABLE xdb.items (id int PRIMARY KEY, extra int NULL, born datetime NULL, price money NULL);
GRANT SELECT ON SCHEMA::xdb TO app;
";

const MIGRATION_TARGET_FIXTURE: &str = "
EXEC('CREATE SCHEMA xdb');
CREATE TABLE xdb.items (id int PRIMARY KEY);
GRANT SELECT, ALTER ON SCHEMA::xdb TO app;
";

const MIGRATION_REVIEW: &str = "native-migration-review";
const MIGRATION_APPLY: &str = "native-migration-apply";

/// A migration from `msrc` to `mdst` of the app database, read-only for a review and writable for an apply.
fn migration_request(operation: &str, port: u16, ca: &str, steps: &[serde_json::Value], digest: Option<&str>) -> Vec<u8> {
    migration_request_between(operation, port, ca, ("app", "msrc", "mdst"), steps, digest)
}

/// A migration into the app database from `route`: the source database, the source schema and the target schema.
fn migration_request_between(operation: &str, port: u16, ca: &str, route: (&str, &str, &str), steps: &[serde_json::Value], digest: Option<&str>) -> Vec<u8> {
    let (database, source_schema, target_schema) = route;
    request(operation, port, ca, |value| {
        value["source"]["read_only"] = (operation == MIGRATION_REVIEW).into();
        let source = value["source"].clone();
        let mut input = serde_json::json!({"source_schema": source_schema, "target_schema": target_schema, "environment": "staging", "steps": steps});
        input["source"] = source;
        input["source"]["read_only"] = true.into();
        input["source"]["database"] = database.into();
        if let Some(digest) = digest {
            input["digest"] = digest.into();
        }
        value["native_migration"] = input;
    })
}

/// The witness of an append proof, as the app computes it.
fn append_witness(proof: &serde_json::Value) -> String {
    use sha2::Digest;
    let mut hash = sha2::Sha256::new();
    hash.update(b"codeyard-native-migration-append-v1");
    hash.update(proof["structure"].as_str().unwrap().as_bytes());
    for column in proof["columns"].as_array().unwrap() {
        hash.update(column["declaration"].as_str().unwrap().as_bytes());
    }
    hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The steps that add the source table's later columns to the target table, as the app builds them.
fn migration_steps(source: &serde_json::Value, target: &serde_json::Value, table: &str) -> Vec<serde_json::Value> {
    let find = |snapshot: &serde_json::Value| {
        snapshot["snapshot"]["tables"]
            .as_array()
            .unwrap_or_else(|| panic!("{snapshot}"))
            .iter()
            .find(|found| found["object"]["name"] == table)
            .unwrap_or_else(|| panic!("{snapshot}"))
            .clone()
    };
    let (want, got) = (find(source), find(target));
    let witness = |table: &serde_json::Value| table.get("migration_append").map_or_else(|| "0".repeat(64), append_witness);
    let (source_witness, target_witness) = (witness(&want), witness(&got));
    let start = got["columns"].as_array().unwrap().len();
    want["columns"].as_array().unwrap()[start..]
        .iter()
        .enumerate()
        .map(|(offset, column)| {
            let data_type = column["type"].as_str().unwrap();
            let fallback = format!("sqlserver_{}", data_type.split('(').next().unwrap());
            let add_type = want["migration_append"]["columns"][start + offset]["add_type"].as_str().map_or(fallback, str::to_owned);
            serde_json::json!({"table": table, "column": column["name"], "add_type": add_type, "data_type": data_type,
                "source_witness": source_witness, "target_witness": target_witness})
        })
        .collect()
}

/// Without a machine policy a SQL Server migration is refused before it connects, its review included.
fn migrations_need_the_machine_policy(server: &Server) {
    let ca = server.ca("ca");
    let source = snapshot(server, "msrc");
    // A real reply, for checking the app's reading of SQL Server append proofs.
    if let Some(path) = std::env::var_os("DATAFLECT_SQLSERVER_SNAPSHOT_OUT") {
        std::fs::write(path, source.to_string()).unwrap();
    }
    let steps = migration_steps(&source, &snapshot(server, "mdst"), "orders");
    assert_eq!(steps.len(), 4, "{steps:?}");
    for operation in [MIGRATION_REVIEW, MIGRATION_APPLY] {
        let digest = (operation == MIGRATION_APPLY).then(|| "a".repeat(64));
        let body = migration_request(operation, server.port, &ca, &steps, digest.as_deref());
        let outcome = run_timed(&rust_driver(), &["--native-protocol=32", operation], &body, true, None, &[]).0;
        let reply: serde_json::Value = serde_json::from_str(outcome.stdout.lines().nth(1).unwrap_or_default()).unwrap_or_default();
        assert_eq!(reply["policy_denied"], true, "{}", outcome.stdout);
    }
}

#[cfg(feature = "test-machine-policy")]
fn migrations_apply(server: &Server) {
    let ca = server.ca("ca");
    let port = server.port;
    let policy = server.dir.path().join("machine-policy.json");
    let policy = policy.to_str().unwrap().to_owned();
    let send_between = |route: (&str, &str, &str), operation: &str, steps: &[serde_json::Value], digest: Option<&str>| -> serde_json::Value {
        let body = migration_request_between(operation, port, &ca, route, steps, digest);
        let env = [("DATAFLECT_TEST_MACHINE_POLICY", policy.as_str())];
        let outcome = run_timed(&rust_driver(), &["--native-protocol=32", operation], &body, true, None, &env).0;
        assert_eq!(outcome.code, Some(0), "{}", outcome.stdout);
        serde_json::from_str(outcome.stdout.lines().nth(1).unwrap_or_default()).unwrap_or_else(|_| panic!("{}", outcome.stdout))
    };
    let send = |operation: &str, steps: &[serde_json::Value], digest: Option<&str>| send_between(("app", "msrc", "mdst"), operation, steps, digest);
    let issue = |reply: &serde_json::Value| reply["native_migration_issue"]["code"].as_str().unwrap_or_default().to_owned();
    let steps = |table: &str| migration_steps(&snapshot(server, "msrc"), &snapshot(server, "mdst"), table);
    let columns = |schema: &str, table: &str| -> serde_json::Value {
        snapshot(server, schema)["snapshot"]["tables"].as_array().unwrap().iter().find(|found| found["object"]["name"] == table).unwrap()["columns"].clone()
    };

    // Server-level DDL triggers are hidden from the login until it may view any definition.
    let orders = steps("orders");
    assert_eq!(issue(&send(MIGRATION_REVIEW, &orders, None)), "requires_review_privileges");
    server.exec("master", "GRANT VIEW ANY DEFINITION TO app;");

    // A review shows the statements; the apply adds the columns and the target table then matches the source.
    let review = send(MIGRATION_REVIEW, &orders, None);
    let statements: Vec<&str> =
        review["native_migration"]["statements"].as_array().unwrap_or_else(|| panic!("{review}")).iter().map(|s| s.as_str().unwrap()).collect();
    assert_eq!(
        statements,
        [
            "ALTER TABLE [mdst].[orders] ADD [note] nvarchar(40) NULL;",
            "ALTER TABLE [mdst].[orders] ADD [amount] decimal(10,2) NULL;",
            "ALTER TABLE [mdst].[orders] ADD [at] datetime2(3) NULL;",
            "ALTER TABLE [mdst].[orders] ADD [tag] varbinary(16) NULL;",
        ]
    );
    let digest = review["native_migration"]["digest"].as_str().unwrap().to_owned();
    assert_eq!(issue(&send(MIGRATION_APPLY, &orders, Some(&"b".repeat(64)))), "stale");
    let applied = send(MIGRATION_APPLY, &orders, Some(&digest));
    assert_eq!(applied["native_migration"]["applied"], 4, "{applied}");
    assert_eq!(columns("mdst", "orders"), columns("msrc", "orders"));
    // The same steps no longer describe the target.
    assert_eq!(issue(&send(MIGRATION_APPLY, &orders, Some(&digest))), "stale");

    // A target changed after the review is stale, and nothing is added.
    let moved = steps("moved");
    let review = send(MIGRATION_REVIEW, &moved, None);
    let digest = review["native_migration"]["digest"].as_str().unwrap_or_else(|| panic!("{review}")).to_owned();
    server.exec("app", "CREATE INDEX moved_id ON mdst.moved (id);");
    assert_eq!(issue(&send(MIGRATION_APPLY, &moved, Some(&digest))), "stale");
    assert_eq!(columns("mdst", "moved").as_array().unwrap().len(), 1);

    // An enabled database DDL trigger stops both the review and the apply.
    let locked = steps("locked");
    let review = send(MIGRATION_REVIEW, &locked, None);
    let digest = review["native_migration"]["digest"].as_str().unwrap_or_else(|| panic!("{review}")).to_owned();
    server.exec("app", "CREATE TRIGGER ddl_guard ON DATABASE FOR ALTER_TABLE AS SET NOCOUNT ON;");
    assert_eq!(issue(&send(MIGRATION_REVIEW, &locked, None)), "event_triggers");
    assert_eq!(issue(&send(MIGRATION_APPLY, &locked, Some(&digest))), "event_triggers");
    server.exec("app", "DISABLE TRIGGER ddl_guard ON DATABASE;");

    // A table another session holds is a lock that could not be taken, and nothing is added.
    std::thread::scope(|scope| {
        let holder =
            scope.spawn(|| server.sql("app", "BEGIN TRAN; SELECT TOP (1) 1 FROM mdst.locked WITH (TABLOCKX, HOLDLOCK); WAITFOR DELAY '00:00:25'; ROLLBACK;"));
        let held = "SET NOCOUNT ON; SELECT 'n=' + CONVERT(varchar(5), COUNT(*)) FROM sys.dm_tran_locks
            WHERE resource_type = 'OBJECT' AND resource_associated_entity_id = OBJECT_ID('mdst.locked') AND request_mode = 'X'";
        let deadline = Instant::now() + Duration::from_secs(30);
        while !server.sql("app", held).unwrap_or_default().contains("n=1") {
            assert!(Instant::now() < deadline, "the other session never locked the table");
            std::thread::sleep(Duration::from_millis(200));
        }
        assert_eq!(issue(&send(MIGRATION_APPLY, &locked, Some(&digest))), "lock_unavailable");
        holder.join().unwrap();
    });
    assert_eq!(columns("mdst", "locked").as_array().unwrap().len(), 1);
    let applied = send(MIGRATION_APPLY, &locked, Some(&digest));
    assert_eq!(applied["native_migration"]["applied"], 1, "{applied}");

    // A character column whose collation is not the target database's default cannot be added as it is.
    assert_eq!(issue(&send(MIGRATION_REVIEW, &steps("binary_names"), None)), "unsupported_plan");
    // Adding a column to a system-versioned table also alters its history table.
    assert_eq!(issue(&send(MIGRATION_REVIEW, &steps("timed"), None)), "unsupported_plan");

    // Constraints declared without a name get random names, yet identical tables match: a primary key, a default, a
    // check, a unique constraint and a foreign key.
    for table in ["plain", "plain_child"] {
        let added = steps(table);
        let review = send(MIGRATION_REVIEW, &added, None);
        let digest = review["native_migration"]["digest"].as_str().unwrap_or_else(|| panic!("{table}: {review}")).to_owned();
        let applied = send(MIGRATION_APPLY, &added, Some(&digest));
        assert_eq!(applied["native_migration"]["applied"], 1, "{table}: {applied}");
    }

    // A review the login could not apply says so before the apply.
    assert_eq!(issue(&send(MIGRATION_REVIEW, &steps("denied"), None)), "requires_review_privileges");

    // A server DDL trigger stops a migration as a database one does.
    server.exec("master", "CREATE TRIGGER mig_server_guard ON ALL SERVER FOR ALTER_TABLE AS SET NOCOUNT ON;");
    assert_eq!(issue(&send(MIGRATION_REVIEW, &steps("binary_names"), None)), "event_triggers");
    server.exec("master", "DROP TRIGGER mig_server_guard ON ALL SERVER;");

    // A source in another database, with the same schema name on both sides; the policy rule names the target.
    let route = ("mig", "xdb", "xdb");
    let added = migration_steps(&snapshot_in(server, "mig", "xdb"), &snapshot(server, "xdb"), "items");
    assert_eq!(added.len(), 3, "{added:?}");
    let review = send_between(route, MIGRATION_REVIEW, &added, None);
    assert_eq!(
        review["native_migration"]["statements"],
        serde_json::json!([
            "ALTER TABLE [xdb].[items] ADD [extra] int NULL;",
            "ALTER TABLE [xdb].[items] ADD [born] datetime NULL;",
            "ALTER TABLE [xdb].[items] ADD [price] money NULL;"
        ]),
        "{review}"
    );
    let digest = review["native_migration"]["digest"].as_str().unwrap().to_owned();
    let applied = send_between(route, MIGRATION_APPLY, &added, Some(&digest));
    assert_eq!(applied["native_migration"]["applied"], 3, "{applied}");
    let columns_in = |database: &str| snapshot_in(server, database, "xdb")["snapshot"]["tables"][0]["columns"].clone();
    assert_eq!(columns_in("app"), columns_in("mig"));
}

const IMPORT_FIXTURE: &str = "
CREATE TABLE dbo.imp (id int NOT NULL PRIMARY KEY, name nvarchar(6) NULL, price decimal(9,2) NULL, flag bit NOT NULL DEFAULT 0,
  small tinyint NULL, big bigint NULL, rv rowversion, made datetime2 NULL);
CREATE TABLE dbo.imp_auto (id int IDENTITY PRIMARY KEY, name nvarchar(10) NOT NULL);
CREATE TABLE dbo.imp_changed (id int PRIMARY KEY, qty int NOT NULL);
CREATE TABLE dbo.imp_locked (id int PRIMARY KEY, qty int NOT NULL);
CREATE TABLE dbo.imp_triggered (id int PRIMARY KEY, qty int NOT NULL);
EXEC('CREATE TRIGGER dbo.imp_audit ON dbo.imp_triggered AFTER INSERT AS SET NOCOUNT ON');
CREATE TABLE dbo.imp_readonly (id int PRIMARY KEY, qty int NOT NULL);
GRANT SELECT, INSERT ON dbo.imp TO app;
GRANT SELECT, INSERT ON dbo.imp_auto TO app;
GRANT SELECT, INSERT ON dbo.imp_changed TO app;
GRANT SELECT, INSERT ON dbo.imp_locked TO app;
GRANT SELECT, INSERT ON dbo.imp_triggered TO app;
GRANT SELECT ON dbo.imp_readonly TO app;
";

const IMPORT_INSPECT: &str = "native-import-inspect";
const IMPORT_PREVIEW: &str = "native-import-preview";
const IMPORT_APPLY: &str = "native-import-apply";

/// An import of `document` into `dbo.table`, read-only for an inspection or a preview and writable for an apply, each
/// named field mapped to the column of the same name.
#[allow(clippy::too_many_arguments)]
fn import_request(operation: &str, port: u16, ca: &str, table: &str, format: &str, document: &str, mapping: Option<&[&str]>, digest: Option<&str>) -> Vec<u8> {
    use base64::Engine;
    request(operation, port, ca, |value| {
        value["source"]["read_only"] = (operation != IMPORT_APPLY).into();
        value["object"] = serde_json::json!({"schema": "dbo", "name": table, "kind": "table"});
        let contents = base64::engine::general_purpose::STANDARD.encode(document);
        let mut input = serde_json::json!({"format": format, "contents": contents, "environment": "staging"});
        if let Some(names) = mapping {
            input["mapping"] = names.iter().map(|name| serde_json::json!({"source": name, "target": name})).collect();
        }
        if let Some(digest) = digest {
            input["digest"] = digest.into();
        }
        value["native_import"] = input;
    })
}

/// Without a machine policy a SQL Server import is refused before it connects, its inspection and preview included.
fn imports_need_the_machine_policy(server: &Server) {
    let ca = server.ca("ca");
    for operation in [IMPORT_INSPECT, IMPORT_PREVIEW, IMPORT_APPLY] {
        let mapping = (operation != IMPORT_INSPECT).then_some(&["id"][..]);
        let digest = (operation == IMPORT_APPLY).then(|| "a".repeat(64));
        // Nothing listens on the port: a driver that connected first would find the target unavailable.
        let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        for port in [server.port, closed] {
            let body = import_request(operation, port, &ca, "imp", "csv", "id\n9\n", mapping, digest.as_deref());
            let outcome = run_timed(&rust_driver(), &["--native-protocol=32", operation], &body, true, None, &[]).0;
            let reply: serde_json::Value = serde_json::from_str(outcome.stdout.lines().nth(1).unwrap_or_default()).unwrap_or_default();
            assert_eq!(reply["policy_denied"], true, "{}", outcome.stdout);
        }
    }
    let count = server.sql("app", "SET NOCOUNT ON; SELECT 'n=' + CONVERT(varchar(5), COUNT(*)) FROM dbo.imp").unwrap();
    assert!(count.contains("n=0"), "{count}");
}

#[cfg(feature = "test-machine-policy")]
fn imports_apply(server: &Server) {
    let ca = server.ca("ca");
    let port = server.port;
    let policy = server.dir.path().join("machine-policy.json");
    let policy = policy.to_str().unwrap().to_owned();
    let send = |operation: &str, table: &str, format: &str, document: &str, mapping: Option<&[&str]>, digest: Option<&str>| -> serde_json::Value {
        let body = import_request(operation, port, &ca, table, format, document, mapping, digest);
        let env = [("DATAFLECT_TEST_MACHINE_POLICY", policy.as_str())];
        let outcome = run_timed(&rust_driver(), &["--native-protocol=32", operation], &body, true, None, &env).0;
        assert_eq!(outcome.code, Some(0), "{}", outcome.stdout);
        serde_json::from_str(outcome.stdout.lines().nth(1).unwrap_or_default()).unwrap_or_else(|_| panic!("{}", outcome.stdout))
    };
    let issue = |reply: &serde_json::Value| -> (String, u64, u64) {
        let issue = &reply["native_import_issue"];
        (issue["code"].as_str().unwrap_or_default().to_owned(), issue["row"].as_u64().unwrap_or(0), issue["field"].as_u64().unwrap_or(0))
    };
    let code = |reply: &serde_json::Value| issue(reply).0;
    let cell = |sql: &str| -> String {
        let out = server.sql("app", &format!("SET NOCOUNT ON; SELECT 'v=' + {sql}")).unwrap();
        out.lines().find_map(|line| line.trim().strip_prefix("v=").map(str::to_owned)).unwrap_or_else(|| "NULL".into())
    };
    let count = |table: &str| cell(&format!("CONVERT(varchar(10), COUNT(*)) FROM dbo.{table}"));
    let utf16_hex = |text: &str| text.encode_utf16().flat_map(u16::to_le_bytes).map(|byte| format!("{byte:02X}")).collect::<String>();
    // A preview, then the apply with its digest.
    let preview_and_apply = |table: &str, format: &str, document: &str, mapping: &[&str]| -> (serde_json::Value, serde_json::Value) {
        let preview = send(IMPORT_PREVIEW, table, format, document, Some(mapping), None);
        let digest = preview["native_import"]["digest"].as_str().unwrap_or_else(|| panic!("{preview}")).to_owned();
        let applied = send(IMPORT_APPLY, table, format, document, Some(mapping), Some(&digest));
        (preview, applied)
    };

    // An inspection offers the columns a document can fill: not the rowversion, nor a type that is not bound exactly.
    let inspection = send(IMPORT_INSPECT, "imp", "csv", "id,name\n1,a\n", None, None);
    assert_eq!(inspection["native_import"]["rows"], 1, "{inspection}");
    assert_eq!(inspection["native_import"]["source_fields"], serde_json::json!(["id", "name"]));
    assert_eq!(
        inspection["native_import"]["target_fields"],
        serde_json::json!([
            {"name": "id", "data_type": "int", "required": true},
            {"name": "name", "data_type": "nvarchar(6)", "required": false},
            {"name": "price", "data_type": "decimal(9,2)", "required": false},
            {"name": "flag", "data_type": "bit", "required": false},
            {"name": "small", "data_type": "tinyint", "required": false},
            {"name": "big", "data_type": "bigint", "required": false},
        ]),
        "{inspection}"
    );

    // CSV: Unicode text up to the column's UTF-16 length, decimals padded to the scale, Booleans, integer bounds and
    // NULLs, all checked in the database.
    let fields = ["id", "name", "price", "flag", "small", "big"];
    let document =
        "id,name,price,flag,small,big\n1,Zoë 😀,12.5,TRUE,255,-9223372036854775808\n2,\\N,\\N,false,\\N,1.0e1\n3,\"a,b\",-0.10,true,0,9223372036854775807\n";
    let (preview, applied) = preview_and_apply("imp", "csv", document, &fields);
    assert_eq!(preview["native_import"]["rows"], 3, "{preview}");
    assert_eq!(preview["native_import"]["preview"]["columns"], serde_json::json!(fields), "{preview}");
    assert_eq!(preview["native_import"]["preview"]["rows"].as_array().map(Vec::len), Some(3), "{preview}");
    assert_eq!(applied["native_import"]["rows"], 3, "{applied}");
    assert_eq!(cell("CONVERT(varchar(40), CONVERT(varbinary(40), name), 2) FROM dbo.imp WHERE id = 1"), utf16_hex("Zoë 😀"));
    assert_eq!(cell("CONVERT(varchar(20), price) FROM dbo.imp WHERE id = 1"), "12.50");
    assert_eq!(cell("CONVERT(varchar(20), price) FROM dbo.imp WHERE id = 3"), "-0.10");
    assert_eq!(
        cell("CONVERT(varchar(1), flag) + ',' + CONVERT(varchar(3), small) + ',' + CONVERT(varchar(30), big) FROM dbo.imp WHERE id = 1"),
        "1,255,-9223372036854775808"
    );
    assert_eq!(cell("CONVERT(varchar(1), flag) + ',' + CONVERT(varchar(30), big) FROM dbo.imp WHERE id = 2"), "0,10");
    assert_eq!(cell("CONVERT(varchar(5), COUNT(*)) FROM dbo.imp WHERE id = 2 AND name IS NULL AND price IS NULL AND small IS NULL"), "1");
    assert_eq!(cell("name + ',' + CONVERT(varchar(30), big) FROM dbo.imp WHERE id = 3"), "a,b,9223372036854775807");
    // The same rows again break the key: the first refused row stops the import and nothing of it stays.
    let preview = send(IMPORT_PREVIEW, "imp", "csv", document, Some(&fields), None);
    let digest = preview["native_import"]["digest"].as_str().unwrap().to_owned();
    assert_eq!(issue(&send(IMPORT_APPLY, "imp", "csv", document, Some(&fields), Some(&digest))), ("conflict".into(), 1, 0));
    assert_eq!(count("imp"), "3");
    // A row refused after others were inserted takes them back with it.
    let document = "id,name\n90,a\n1,b\n";
    let preview = send(IMPORT_PREVIEW, "imp", "csv", document, Some(&["id", "name"]), None);
    let digest = preview["native_import"]["digest"].as_str().unwrap().to_owned();
    assert_eq!(issue(&send(IMPORT_APPLY, "imp", "csv", document, Some(&["id", "name"]), Some(&digest))), ("conflict".into(), 2, 0));
    assert_eq!(count("imp"), "3");

    // JSON Lines, with columns left to their default and to NULL.
    let document = "{\"id\": 4, \"name\": \"şğ\", \"price\": 1.25e2, \"flag\": true, \"big\": 7}\n{\"id\": 5, \"name\": null, \"price\": 0.05, \"flag\": false, \"big\": null}\n";
    let (_, applied) = preview_and_apply("imp", "jsonl", document, &["id", "name", "price", "big"]);
    assert_eq!(applied["native_import"]["rows"], 2, "{applied}");
    assert_eq!(cell("CONVERT(varchar(40), CONVERT(varbinary(40), name), 2) FROM dbo.imp WHERE id = 4"), utf16_hex("şğ"));
    assert_eq!(cell("CONVERT(varchar(20), price) + ',' + CONVERT(varchar(1), flag) + ',' + CONVERT(varchar(30), big) FROM dbo.imp WHERE id = 4"), "125.00,0,7");
    assert_eq!(cell("CONVERT(varchar(20), price) FROM dbo.imp WHERE id = 5 AND name IS NULL AND big IS NULL AND small IS NULL"), "0.05");
    let (_, applied) = preview_and_apply("imp", "jsonl", "{\"id\": 6, \"flag\": true}\n", &["id", "flag"]);
    assert_eq!(applied["native_import"]["rows"], 1, "{applied}");
    assert_eq!(cell("CONVERT(varchar(1), flag) FROM dbo.imp WHERE id = 6"), "1");

    // Values that do not fit exactly are reported with their row and field, before anything is written.
    for (document, field) in [
        ("id,price\n7,1\n8,1.005\n", 2),
        ("id,name\n7,a\n8,Zoë 😀!\n", 2),
        ("id,small\n7,1\n8,256\n", 2),
        ("id,flag\n7,true\n8,1\n", 2),
        ("id,big\n7,1\n8,1.5\n", 2),
    ] {
        let names: Vec<&str> = document.lines().next().unwrap().split(',').collect();
        assert_eq!(issue(&send(IMPORT_PREVIEW, "imp", "csv", document, Some(&names), None)), ("invalid_value".into(), 2, field), "{document}");
    }
    assert_eq!(issue(&send(IMPORT_PREVIEW, "imp", "jsonl", "{\"id\": 7, \"name\": 5}\n", Some(&["id", "name"]), None)), ("invalid_value".into(), 1, 2));
    assert_eq!(issue(&send(IMPORT_PREVIEW, "imp", "jsonl", "{\"id\": 7, \"price\": \"1.5\"}\n", Some(&["id", "price"]), None)), ("invalid_value".into(), 1, 2));
    // A required column left out, and a column no field may fill.
    assert_eq!(code(&send(IMPORT_PREVIEW, "imp", "csv", "name\na\n", Some(&["name"]), None)), "missing_required");
    assert_eq!(code(&send(IMPORT_PREVIEW, "imp", "csv", "id,rv\n7,1\n", Some(&["id", "rv"]), None)), "invalid_mapping");
    assert_eq!(count("imp"), "6");

    // An identity column is filled by the server.
    let inspection = send(IMPORT_INSPECT, "imp_auto", "jsonl", "{\"name\": \"x\"}\n", None, None);
    assert_eq!(inspection["native_import"]["target_fields"], serde_json::json!([{"name": "name", "data_type": "nvarchar(10)", "required": true}]));
    let (_, applied) = preview_and_apply("imp_auto", "jsonl", "{\"name\": \"bir\"}\n{\"name\": \"iki\"}\n", &["name"]);
    assert_eq!(applied["native_import"]["rows"], 2, "{applied}");
    assert_eq!(code(&send(IMPORT_PREVIEW, "imp_auto", "jsonl", "{\"id\": 9, \"name\": \"x\"}\n", Some(&["id", "name"]), None)), "invalid_mapping");

    // A target changed after the review stops the apply, and nothing is written; so does a digest of another review.
    let document = "id,qty\n1,1\n";
    let preview = send(IMPORT_PREVIEW, "imp_changed", "csv", document, Some(&["id", "qty"]), None);
    let digest = preview["native_import"]["digest"].as_str().unwrap_or_else(|| panic!("{preview}")).to_owned();
    assert_eq!(code(&send(IMPORT_APPLY, "imp_changed", "csv", document, Some(&["id", "qty"]), Some(&"b".repeat(64)))), "review_changed");
    server.exec("app", "ALTER TABLE dbo.imp_changed ADD extra int NULL;");
    assert_eq!(code(&send(IMPORT_APPLY, "imp_changed", "csv", document, Some(&["id", "qty"]), Some(&digest))), "review_changed");
    assert_eq!(count("imp_changed"), "0");

    // Tables a SQL Server write refuses: one with a trigger, one the login may not insert into.
    assert_eq!(code(&send(IMPORT_INSPECT, "imp_triggered", "csv", document, None, None)), "target_unavailable");
    assert_eq!(code(&send(IMPORT_PREVIEW, "imp_triggered", "csv", document, Some(&["id", "qty"]), None)), "target_unavailable");
    assert_eq!(code(&send(IMPORT_PREVIEW, "imp_readonly", "csv", document, Some(&["id", "qty"]), None)), "target_unavailable");

    // A table another session holds cannot be locked within the lock timeout, and nothing is written.
    let preview = send(IMPORT_PREVIEW, "imp_locked", "csv", document, Some(&["id", "qty"]), None);
    let digest = preview["native_import"]["digest"].as_str().unwrap_or_else(|| panic!("{preview}")).to_owned();
    std::thread::scope(|scope| {
        let holder = scope
            .spawn(|| server.sql("app", "BEGIN TRAN; SELECT TOP (1) 1 FROM dbo.imp_locked WITH (TABLOCKX, HOLDLOCK); WAITFOR DELAY '00:00:25'; ROLLBACK;"));
        let held = "SET NOCOUNT ON; SELECT 'n=' + CONVERT(varchar(5), COUNT(*)) FROM sys.dm_tran_locks
            WHERE resource_type = 'OBJECT' AND resource_associated_entity_id = OBJECT_ID('dbo.imp_locked') AND request_mode = 'X'";
        let deadline = Instant::now() + Duration::from_secs(30);
        while !server.sql("app", held).unwrap_or_default().contains("n=1") {
            assert!(Instant::now() < deadline, "the other session never locked the table");
            std::thread::sleep(Duration::from_millis(200));
        }
        assert_eq!(code(&send(IMPORT_APPLY, "imp_locked", "csv", document, Some(&["id", "qty"]), Some(&digest))), "target_unavailable");
        holder.join().unwrap();
    });
    assert_eq!(count("imp_locked"), "0");
    let applied = send(IMPORT_APPLY, "imp_locked", "csv", document, Some(&["id", "qty"]), Some(&digest));
    assert_eq!(applied["native_import"]["rows"], 1, "{applied}");
    assert_eq!(count("imp_locked"), "1");

    // SQLite copies stay PostgreSQL's.
    assert_eq!(code(&send(IMPORT_PREVIEW, "imp", "sqlite-jsonl", "{\"id\": 9}\n", Some(&["id"]), None)), "invalid_request");
}

const SNAPSHOT_FIXTURE: &str = "
SET QUOTED_IDENTIFIER ON;
CREATE TABLE snap.parent (id int IDENTITY(5,2) NOT NULL, code nvarchar(10) NOT NULL, price decimal(9,2) NULL CONSTRAINT parent_price DEFAULT 0,
  total AS price * 2 PERSISTED, note varchar(max) NULL, CONSTRAINT parent_pk PRIMARY KEY (id), CONSTRAINT parent_code UNIQUE (code),
  CONSTRAINT parent_positive CHECK (price >= 0));
CREATE INDEX parent_price_ix ON snap.parent (price) INCLUDE (note) WHERE price IS NOT NULL;
CREATE TABLE snap.child (pid int NOT NULL, seq int NOT NULL, label nchar(3) NULL, CONSTRAINT child_pk PRIMARY KEY (seq, pid),
  CONSTRAINT child_parent FOREIGN KEY (pid) REFERENCES snap.parent (id) ON DELETE CASCADE);
GRANT SELECT ON SCHEMA::snap TO app;
";

/// A snapshot as the app's login takes it.
fn snapshot(server: &Server, schema: &str) -> serde_json::Value {
    snapshot_in(server, "app", schema)
}

fn snapshot_in(server: &Server, database: &str, schema: &str) -> serde_json::Value {
    let body = request("native-schema-snapshot", server.port, &server.ca("ca"), |value| {
        value["schema_name"] = schema.into();
        value["source"]["database"] = database.into();
    });
    let outcome = run_timed(&rust_driver(), &["--native-protocol=32", "native-schema-snapshot"], &body, true, None, &[]).0;
    assert_eq!(outcome.code, Some(0), "{}", outcome.stdout);
    serde_json::from_str(outcome.stdout.lines().nth(1).unwrap_or_default()).unwrap_or_else(|_| panic!("{}", outcome.stdout))
}

fn schema_snapshots_describe_the_schema(server: &Server) {
    let reply = snapshot(server, "snap");
    let snap = &reply["snapshot"];
    assert_eq!((&snap["engine"], &snap["schema_name"], &snap["scope_complete"]), (&"sqlserver".into(), &"snap".into(), &true.into()), "{reply}");
    assert!(snap["namespaces"].as_array().unwrap().iter().any(|name| name == "snap"), "{reply}");
    let table = |name: &str| {
        snap["tables"].as_array().unwrap().iter().find(|table| table["object"]["name"] == name).cloned().unwrap_or_else(|| panic!("{name}: {reply}"))
    };
    let names: Vec<_> = snap["tables"].as_array().unwrap().iter().map(|table| table["object"]["name"].as_str().unwrap().to_owned()).collect();
    assert_eq!(names, ["child", "parent", "v"]);

    let parent = table("parent");
    let columns: Vec<_> = parent["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|column| {
            (column["name"].as_str().unwrap(), column["type"].as_str().unwrap(), column["nullable"].as_bool().unwrap(), column["primary_key"].as_i64().unwrap())
        })
        .collect();
    assert_eq!(
        columns,
        [
            ("id", "int", false, 1),
            ("code", "nvarchar(10)", false, 0),
            ("price", "decimal(9,2)", true, 0),
            ("total", "decimal(11,2)", true, 0),
            ("note", "varchar(max)", true, 0)
        ]
    );
    assert_eq!(parent["columns"][0]["options"], "[\"IDENTITY(5,2)\",\"\",\"\"]");
    assert_eq!(parent["columns"][2]["default"], "((0))");
    assert_eq!(parent["columns"][3]["options"], "[\"PERSISTED\",\"([price]*(2))\",\"\"]");
    assert!(parent["limitations"].is_null(), "{parent}");
    let facets: Vec<_> = parent["facets"].as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        facets,
        [
            "constraint parent_positive",
            "constraint parent_price",
            "index parent_code",
            "index parent_pk",
            "index parent_price_ix",
            "object definition",
            "trigger parent_audit"
        ]
    );
    assert!(parent["facets"].as_object().unwrap().values().all(|digest| digest.as_str().unwrap().len() == 64), "{parent}");

    let child = table("child");
    let keys: Vec<_> = child["columns"].as_array().unwrap().iter().map(|column| column["primary_key"].as_i64().unwrap()).collect();
    assert_eq!(keys, [2, 1, 0]);
    assert_eq!(
        child["foreign_keys"],
        serde_json::json!([{"name": "child_parent", "target_schema": "snap", "target_name": "parent", "columns": [{"from": "pid", "to": "id"}], "on_update": "NO ACTION", "on_delete": "CASCADE", "match": "NONE"}])
    );
    assert_eq!(table("v")["object"]["kind"], "view");
    assert_eq!(table("v")["columns"].as_array().unwrap().len(), 2);

    // Each definition change changes its facet and nothing else.
    let facet = |reply: &serde_json::Value, table: &str, name: &str| -> String {
        reply["snapshot"]["tables"].as_array().unwrap().iter().find(|item| item["object"]["name"] == table).unwrap()["facets"][name]
            .as_str()
            .unwrap()
            .to_owned()
    };
    for (change, table, name) in [
        (
            "DROP INDEX parent_price_ix ON snap.parent; CREATE INDEX parent_price_ix ON snap.parent (price DESC) INCLUDE (note) WHERE price IS NOT NULL;",
            "parent",
            "index parent_price_ix",
        ),
        ("ALTER VIEW snap.v AS SELECT id, code FROM snap.parent WHERE id > 0;", "v", "object definition"),
        ("DISABLE TRIGGER snap.parent_audit ON snap.parent;", "parent", "trigger parent_audit"),
        ("ALTER TABLE snap.parent NOCHECK CONSTRAINT parent_positive;", "parent", "constraint parent_positive"),
        ("ALTER TABLE snap.parent SET (LOCK_ESCALATION = DISABLE);", "parent", "object definition"),
    ] {
        let before = snapshot(server, "snap");
        // A filtered index needs QUOTED_IDENTIFIER; ALTER VIEW must start its batch.
        let batch = if change.starts_with("ALTER VIEW") { change.to_owned() } else { format!("SET QUOTED_IDENTIFIER ON; {change}") };
        server.exec("app", &batch);
        let after = snapshot(server, "snap");
        assert_ne!(facet(&before, table, name), facet(&after, table, name), "{change}");
        // A table's append proof covers its facets, so its structure changes with them.
        let structure = |reply: &serde_json::Value| {
            reply["snapshot"]["tables"].as_array().unwrap().iter().find(|item| item["object"]["name"] == table).unwrap()["migration_append"]["structure"]
                .clone()
        };
        assert_eq!(structure(&before).is_null(), table == "v", "{change}");
        assert!(table == "v" || structure(&before) != structure(&after), "{change}");
        let mut unchanged = after.clone();
        let mut previous = before.clone();
        for reply in [&mut unchanged, &mut previous] {
            let target = reply["snapshot"]["tables"].as_array_mut().unwrap().iter_mut().find(|item| item["object"]["name"] == table).unwrap();
            target["facets"].as_object_mut().unwrap().remove(name);
            if let Some(proof) = target.get_mut("migration_append") {
                proof.as_object_mut().unwrap().remove("structure");
            }
        }
        assert_eq!(unchanged, previous, "{change}");
    }

    // A schema the login cannot read is refused.
    let missing = snapshot(server, "nosuch");
    assert!(missing.get("snapshot").is_none() && missing["error"].is_string(), "{missing}");
}

const SQL_WRITE_FIXTURE: &str = "
CREATE TABLE dbo.sw (id int PRIMARY KEY, name nvarchar(40) NULL, price decimal(9,2) NULL, flag bit NOT NULL DEFAULT 0, rv rowversion);
INSERT INTO dbo.sw (id, name, price) VALUES (1, N'bir', 1.50), (2, N'iki', NULL), (3, NULL, 3.00);
CREATE TABLE dbo.sw_many (id int PRIMARY KEY, grp int NOT NULL);
INSERT INTO dbo.sw_many (id, grp) SELECT TOP (60) ROW_NUMBER() OVER (ORDER BY (SELECT NULL)), 1 FROM sys.all_objects;
CREATE TABLE dbo.sw_triggered (id int PRIMARY KEY, qty int NOT NULL);
INSERT INTO dbo.sw_triggered (id, qty) VALUES (1, 1);
EXEC('CREATE TRIGGER dbo.sw_audit ON dbo.sw_triggered AFTER UPDATE AS SET NOCOUNT ON');
CREATE TABLE dbo.sw_dated (id int PRIMARY KEY, at datetime2 NULL);
INSERT INTO dbo.sw_dated (id) VALUES (1);
CREATE TABLE dbo.sw_wide (id int PRIMARY KEY, qty int NOT NULL, at datetime2 NULL, code varchar(10) NULL, body nvarchar(max) NULL,
  doc xml NULL, blob varbinary(max) NULL, ratio float NULL, cash money NULL, uid uniqueidentifier NULL, day date NULL,
  offset datetimeoffset NULL, letter nchar(2) NULL, created datetime NOT NULL DEFAULT '2026-01-01');
INSERT INTO dbo.sw_wide (id, qty, at, code, body, doc, blob, ratio, cash, uid, day, offset, letter)
  VALUES (1, 1, '2026-02-03T04:05:06.1234567', 'abc', REPLICATE(CONVERT(nvarchar(max), N'ü'), 9000), N'<a b=''1''/>', 0x00ff,
  0.1, 1.2345, NEWID(), '2026-02-03', '2026-02-03T04:05:06+03:00', N'xy');
CREATE TABLE dbo.sw_variant (id int PRIMARY KEY, qty int NOT NULL, v sql_variant NULL);
INSERT INTO dbo.sw_variant (id, qty) VALUES (1, 1);
CREATE TABLE dbo.sw_identity (id int IDENTITY PRIMARY KEY, name nvarchar(10) NULL);
CREATE TABLE dbo.sw_readonly (id int PRIMARY KEY, qty int NOT NULL);
INSERT INTO dbo.sw_readonly (id, qty) VALUES (1, 1);
GRANT SELECT, INSERT, UPDATE, DELETE ON dbo.sw TO app;
GRANT SELECT, UPDATE ON dbo.sw_many TO app;
GRANT SELECT, UPDATE ON dbo.sw_triggered TO app;
GRANT SELECT, UPDATE ON dbo.sw_dated TO app;
GRANT SELECT, INSERT, UPDATE ON dbo.sw_wide TO app;
GRANT SELECT, UPDATE ON dbo.sw_variant TO app;
GRANT SELECT, INSERT ON dbo.sw_identity TO app;
GRANT SELECT ON dbo.sw_readonly TO app;
";

const SQL_WRITE_REVIEW: &str = "native-sql-write-review";
const SQL_WRITE_APPLY: &str = "native-sql-write-apply";

/// A SQL write request, read-only for a review and writable for an apply.
fn sql_write_request(operation: &str, port: u16, ca: &str, sql: &str, digest: Option<&str>, parameters: Option<serde_json::Value>) -> Vec<u8> {
    request(operation, port, ca, |value| {
        value["source"]["read_only"] = (operation == SQL_WRITE_REVIEW).into();
        value["sql"] = sql.into();
        let mut input = serde_json::json!({"environment": "staging"});
        if let Some(digest) = digest {
            input["digest"] = digest.into();
        }
        value["native_sql_write"] = input;
        if let Some(parameters) = parameters {
            value["parameters"] = parameters;
        }
    })
}

/// Without a machine policy a SQL Server write is refused before it connects, its review included.
fn sql_writes_need_the_machine_policy(server: &Server) {
    let ca = server.ca("ca");
    for operation in [SQL_WRITE_REVIEW, SQL_WRITE_APPLY] {
        let digest = (operation == SQL_WRITE_APPLY).then(|| "a".repeat(64));
        let body = sql_write_request(operation, server.port, &ca, "UPDATE dbo.sw SET name = N'x' WHERE id = 1", digest.as_deref(), None);
        let outcome = run_timed(&rust_driver(), &["--native-protocol=32", operation], &body, true, None, &[]).0;
        let reply: serde_json::Value = serde_json::from_str(outcome.stdout.lines().nth(1).unwrap_or_default()).unwrap_or_default();
        assert_eq!(reply["policy_denied"], true, "{}", outcome.stdout);
    }
}

#[cfg(feature = "test-machine-policy")]
fn sql_writes_apply(server: &Server) {
    let ca = server.ca("ca");
    let port = server.port;
    let policy = server.dir.path().join("machine-policy.json");
    let policy = policy.to_str().unwrap().to_owned();
    let send = |operation: &str, sql: &str, digest: Option<&str>, parameters: Option<serde_json::Value>| -> serde_json::Value {
        let body = sql_write_request(operation, port, &ca, sql, digest, parameters);
        let env = [("DATAFLECT_TEST_MACHINE_POLICY", policy.as_str())];
        let outcome = run_timed(&rust_driver(), &["--native-protocol=32", operation], &body, true, None, &env).0;
        assert_eq!(outcome.code, Some(0), "{}", outcome.stdout);
        serde_json::from_str(outcome.stdout.lines().nth(1).unwrap_or_default()).unwrap_or_else(|_| panic!("{}", outcome.stdout))
    };
    let issue = |reply: &serde_json::Value| reply["native_sql_write_issue"]["code"].as_str().unwrap_or_default().to_owned();
    let cell = |sql: &str| -> String {
        let out = server.sql("app", &format!("SET NOCOUNT ON; SELECT 'v=' + {sql}")).unwrap();
        out.lines().find_map(|line| line.trim().strip_prefix("v=").map(str::to_owned)).unwrap_or_else(|| "NULL".into())
    };
    let utf16_hex = |text: &str| text.encode_utf16().flat_map(u16::to_le_bytes).map(|byte| format!("{byte:02X}")).collect::<String>();
    let review_and_apply = |sql: &str, parameters: Option<serde_json::Value>| -> (serde_json::Value, serde_json::Value) {
        let review = send(SQL_WRITE_REVIEW, sql, None, parameters.clone());
        let digest = review["native_sql_write"]["digest"].as_str().unwrap_or_else(|| panic!("{review}")).to_owned();
        let applied = send(SQL_WRITE_APPLY, sql, Some(&digest), parameters);
        (review, applied)
    };

    // An update: review, apply, then the same apply again conflicts because the row changed.
    let sql = "UPDATE dbo.sw SET name = N'yeni ü', price = 2 WHERE id = 1";
    let review = send(SQL_WRITE_REVIEW, sql, None, None);
    assert_eq!(review["native_sql_write"]["matched_rows"], 1, "{review}");
    assert_eq!(review["native_sql_write"]["action"], "update");
    let digest = review["native_sql_write"]["digest"].as_str().unwrap().to_owned();
    let applied = send(SQL_WRITE_APPLY, sql, Some(&digest), None);
    assert_eq!(applied["native_sql_write"]["rows"], 1, "{applied}");
    assert_eq!(cell("CONVERT(varchar(80), CONVERT(varbinary(80), name), 2) FROM dbo.sw WHERE id = 1"), utf16_hex("yeni ü"));
    assert_eq!(cell("CONVERT(varchar(20), price) FROM dbo.sw WHERE id = 1"), "2.00");
    assert_eq!(issue(&send(SQL_WRITE_APPLY, sql, Some(&digest), None)), "conflict");

    // A row changed between review and apply is a conflict, and nothing is written.
    let sql = "UPDATE dbo.sw SET [flag] = 1 WHERE id = 2";
    let review = send(SQL_WRITE_REVIEW, sql, None, None);
    let digest = review["native_sql_write"]["digest"].as_str().unwrap().to_owned();
    server.exec("app", "UPDATE dbo.sw SET name = N'other' WHERE id = 2");
    assert_eq!(issue(&send(SQL_WRITE_APPLY, sql, Some(&digest), None)), "conflict");
    assert_eq!(cell("CONVERT(varchar(1), flag) FROM dbo.sw WHERE id = 2"), "0");
    assert_eq!(issue(&send(SQL_WRITE_APPLY, sql, Some(&"b".repeat(64)), None)), "conflict");

    // An insert with parameters, then the same insert again finds the row and conflicts.
    let parameters = serde_json::json!({"id": {"kind": "integer", "text": "4"}, "name": {"kind": "text", "text": "dört"}});
    let sql = "INSERT INTO dbo.sw (id, name) VALUES ({{id}}, {{name}})";
    let needs = send(SQL_WRITE_REVIEW, sql, None, None);
    assert!(needs.to_string().contains("\"id\""), "{needs}");
    let (review, applied) = review_and_apply(sql, Some(parameters.clone()));
    assert_eq!(review["native_sql_write"]["matched_rows"], 1, "{review}");
    assert_eq!(applied["native_sql_write"]["rows"], 1, "{applied}");
    assert_eq!(cell("CONVERT(varchar(80), CONVERT(varbinary(80), name), 2) FROM dbo.sw WHERE id = 4"), utf16_hex("dört"));
    assert_eq!(issue(&send(SQL_WRITE_REVIEW, sql, None, Some(parameters))), "conflict");

    // A delete.
    let (review, applied) = review_and_apply("DELETE FROM dbo.sw WHERE name IS NULL AND price = 3", None);
    assert_eq!(review["native_sql_write"]["matched_rows"], 1, "{review}");
    assert_eq!(applied["native_sql_write"]["rows"], 1, "{applied}");
    assert_eq!(cell("CONVERT(varchar(5), COUNT(*)) FROM dbo.sw WHERE id = 3"), "0");

    // Columns of other types are fingerprinted: a table with them is written through its exact columns, and a change
    // to one of them after the review is a conflict.
    let sql = "UPDATE dbo.sw_wide SET qty = 2 WHERE id = 1 AND at IS NOT NULL";
    let (review, applied) = review_and_apply(sql, None);
    assert_eq!(review["native_sql_write"]["matched_rows"], 1, "{review}");
    assert_eq!(applied["native_sql_write"]["rows"], 1, "{applied}");
    assert_eq!(cell("CONVERT(varchar(5), qty) FROM dbo.sw_wide WHERE id = 1"), "2");
    let sql = "UPDATE dbo.sw_wide SET qty = 3 WHERE id = 1";
    for change in ["at = DATEADD(nanosecond, 100, at)", "body = body + N'x'", "doc = N'<a b=''2''/>'", "ratio = 0.1000000000000001", "letter = N'xz'"] {
        let review = send(SQL_WRITE_REVIEW, sql, None, None);
        let digest = review["native_sql_write"]["digest"].as_str().unwrap_or_else(|| panic!("{review}")).to_owned();
        server.exec("app", &format!("UPDATE dbo.sw_wide SET {change} WHERE id = 1"));
        assert_eq!(issue(&send(SQL_WRITE_APPLY, sql, Some(&digest), None)), "conflict", "{change}");
    }
    assert_eq!(cell("CONVERT(varchar(5), qty) FROM dbo.sw_wide WHERE id = 1"), "2");
    // An insert may leave fingerprinted columns to their defaults, but not assign or compare them.
    let (_, applied) = review_and_apply("INSERT INTO dbo.sw_wide (id, qty) VALUES (2, 5)", None);
    assert_eq!(applied["native_sql_write"]["rows"], 1, "{applied}");
    assert_eq!(issue(&send(SQL_WRITE_REVIEW, "UPDATE dbo.sw_wide SET code = N'x' WHERE id = 1", None, None)), "unsupported_target");
    assert_eq!(issue(&send(SQL_WRITE_REVIEW, "UPDATE dbo.sw_wide SET qty = 4 WHERE code = N'abc'", None, None)), "unsupported_target");
    // A type that cannot be fingerprinted still refuses the table.
    assert_eq!(issue(&send(SQL_WRITE_REVIEW, "UPDATE dbo.sw_variant SET qty = 2 WHERE id = 1", None, None)), "unsupported_target");

    // More than 50 matched rows.
    assert_eq!(issue(&send(SQL_WRITE_REVIEW, "UPDATE dbo.sw_many SET grp = 2 WHERE grp = 1", None, None)), "limit");
    // Tables it does not write: a trigger, a type it cannot read exactly, an identity key to insert.
    assert_eq!(issue(&send(SQL_WRITE_REVIEW, "UPDATE dbo.sw_triggered SET qty = 2 WHERE id = 1", None, None)), "unsupported_target");
    assert_eq!(issue(&send(SQL_WRITE_REVIEW, "UPDATE dbo.sw_dated SET at = NULL WHERE id = 1", None, None)), "unsupported_target");
    assert_eq!(issue(&send(SQL_WRITE_REVIEW, "INSERT INTO dbo.sw_identity (name) VALUES (N'x')", None, None)), "unsupported_target");
    // A key column, a value that does not fit, a table the login may not change.
    assert_eq!(issue(&send(SQL_WRITE_REVIEW, "UPDATE dbo.sw SET id = 9 WHERE id = 1", None, None)), "unsupported_target");
    assert_eq!(issue(&send(SQL_WRITE_REVIEW, "UPDATE dbo.sw SET price = 1.005 WHERE id = 1", None, None)), "unsupported_sql");
    assert_eq!(issue(&send(SQL_WRITE_REVIEW, "UPDATE dbo.sw_readonly SET qty = 2 WHERE id = 1", None, None)), "target_unavailable");
}

const EDIT_FIXTURE: &str = "
CREATE TABLE dbo.edits (id int PRIMARY KEY, qty int NOT NULL, note nvarchar(40) NULL, price decimal(9,2) NULL, rv rowversion);
INSERT INTO dbo.edits (id, qty, note, price) VALUES (1, 10, N'eski', 1.50), (2, 20, NULL, NULL);
CREATE TABLE dbo.edit_locked (id int PRIMARY KEY, qty int NOT NULL, rv rowversion);
INSERT INTO dbo.edit_locked (id, qty) VALUES (1, 1);
CREATE TABLE dbo.edit_triggered (id int PRIMARY KEY, qty int NOT NULL, rv rowversion);
INSERT INTO dbo.edit_triggered (id, qty) VALUES (1, 1);
EXEC('CREATE TRIGGER dbo.edit_audit ON dbo.edit_triggered AFTER UPDATE AS SET NOCOUNT ON');
GRANT UPDATE ON dbo.edits TO app;
GRANT UPDATE ON dbo.edit_triggered TO app;
GRANT VIEW DEFINITION TO app;
";

const EDIT_REVIEW: &str = "native-sqlserver-row-review";
const EDIT_APPLY: &str = "native-sqlserver-row-apply";

/// A SQL Server edit request of `edit` to `table`, read-only for a review and writable for an apply.
fn edit_request(operation: &str, port: u16, ca: &str, table: &str, edit: &serde_json::Value) -> Vec<u8> {
    request(operation, port, ca, |value| {
        value["source"]["read_only"] = (operation == EDIT_REVIEW).into();
        value["object"] = serde_json::json!({"schema": "dbo", "name": table, "kind": "table"});
        value["native_sqlserver_edit"] = edit.clone();
    })
}

/// Without a machine policy no SQL Server edit reaches the server: each request is `invalid_request` or
/// `policy_denied` in both drivers.
fn edit_refusals_match(server: &Server) {
    let ca = server.ca("ca");
    let port = server.port;
    let edit = serde_json::json!({"environment": "staging", "key_column": "id", "column": "qty", "rowversion_column": "rv", "key": "1", "before": "10", "after": "11", "rowversion": "00000000000007d1"});
    let mut denied = 0;
    let mut check = |operation: &str, body: Vec<u8>| {
        let reply = compare(operation, &body, true).unwrap();
        assert!(reply.contains("\"policy_denied\":true") || reply.contains("\"code\":\"invalid_request\""), "{reply}");
        denied += usize::from(reply.contains("policy_denied"));
    };
    let changed = |change: &dyn Fn(&mut serde_json::Value)| {
        let mut edit = edit.clone();
        change(&mut edit);
        edit
    };
    let digest = "a".repeat(64);
    let cases: Vec<(&str, serde_json::Value)> = vec![
        (EDIT_REVIEW, edit.clone()),
        (EDIT_APPLY, changed(&|edit| edit["digest"] = digest.clone().into())),
        (EDIT_APPLY, edit.clone()),
        (EDIT_REVIEW, changed(&|edit| edit["digest"] = digest.clone().into())),
        (EDIT_REVIEW, changed(&|edit| edit["environment"] = "production".into())),
        (EDIT_REVIEW, changed(&|edit| edit["after"] = "+11".into())),
        (EDIT_REVIEW, changed(&|edit| edit["after"] = "011".into())),
        (EDIT_REVIEW, changed(&|edit| edit["after"] = "10".into())),
        (EDIT_REVIEW, changed(&|edit| edit["key"] = "-0".into())),
        (EDIT_REVIEW, changed(&|edit| edit["after"] = "".into())),
        (EDIT_REVIEW, changed(&|edit| edit["after"] = 11.into())),
        (EDIT_REVIEW, changed(&|edit| edit["after"] = serde_json::Value::Null)),
        (EDIT_REVIEW, changed(&|edit| edit["rowversion"] = "00000000000007D1".into())),
        (EDIT_REVIEW, changed(&|edit| edit["rowversion"] = "07d1".into())),
        (EDIT_REVIEW, changed(&|edit| edit["column"] = "id".into())),
        (EDIT_REVIEW, changed(&|edit| edit["rowversion_column"] = "id".into())),
        (EDIT_REVIEW, changed(&|edit| edit["extra"] = "x".into())),
        (
            EDIT_REVIEW,
            changed(&|edit| {
                edit.as_object_mut().unwrap().remove("before");
                edit.as_object_mut().unwrap().remove("after");
                edit["text_values"] = serde_json::json!({"before": null, "after": "<yeni>"});
            }),
        ),
        (
            EDIT_REVIEW,
            changed(&|edit| {
                edit.as_object_mut().unwrap().remove("before");
                edit.as_object_mut().unwrap().remove("after");
                edit["text_values"] = serde_json::json!({"before": null});
            }),
        ),
        (
            EDIT_REVIEW,
            changed(&|edit| {
                edit.as_object_mut().unwrap().remove("before");
                edit.as_object_mut().unwrap().remove("after");
                edit["decimal_values"] = serde_json::json!({"before": "-0.0", "after": null});
            }),
        ),
        (
            EDIT_REVIEW,
            changed(&|edit| {
                edit.as_object_mut().unwrap().remove("before");
                edit.as_object_mut().unwrap().remove("after");
                edit["text_values"] = serde_json::json!({"before": "a", "after": "b"});
                edit["decimal_values"] = serde_json::json!({"before": "1", "after": "2"});
            }),
        ),
        (
            EDIT_REVIEW,
            changed(&|edit| {
                for key in ["column", "before", "after"] {
                    edit.as_object_mut().unwrap().remove(key);
                }
                edit["changes"] =
                    serde_json::json!([{"column": "qty", "before": "1", "after": "2"}, {"column": "note", "text_values": {"before": "", "after": null}}]);
            }),
        ),
        (
            EDIT_REVIEW,
            changed(&|edit| {
                for key in ["column", "before", "after"] {
                    edit.as_object_mut().unwrap().remove(key);
                }
                edit["changes"] = serde_json::json!([{"column": "qty", "before": "1", "after": "2"}, {"column": "QTY", "before": "1", "after": "2"}]);
            }),
        ),
        (
            EDIT_REVIEW,
            changed(&|edit| {
                for key in ["column", "before", "after"] {
                    edit.as_object_mut().unwrap().remove(key);
                }
                edit["changes"] = serde_json::json!([{"column": "qty", "before": "1", "after": "2"}]);
            }),
        ),
        (
            EDIT_REVIEW,
            changed(&|edit| {
                for key in ["column", "before", "after"] {
                    edit.as_object_mut().unwrap().remove(key);
                }
                edit["changes"] = serde_json::Value::Null;
            }),
        ),
        (
            EDIT_REVIEW,
            changed(&|edit| {
                edit["changes"] = serde_json::json!([{"column": "a", "before": "1", "after": "2"}, {"column": "b", "before": "1", "after": "2"}]);
            }),
        ),
    ];
    for (operation, edit) in &cases {
        check(operation, edit_request(operation, port, &ca, "edits", edit));
    }
    // Nine changes, a view, a missing read-only flag, a wrong operation, repeated keys and odd JSON.
    let nine: Vec<serde_json::Value> = (0..9).map(|index| serde_json::json!({"column": format!("c{index}"), "before": "1", "after": "2"})).collect();
    let mut batch = edit.clone();
    for key in ["column", "before", "after"] {
        batch.as_object_mut().unwrap().remove(key);
    }
    batch["changes"] = nine.into();
    check(EDIT_REVIEW, edit_request(EDIT_REVIEW, port, &ca, "edits", &batch));
    check(
        EDIT_REVIEW,
        request(EDIT_REVIEW, port, &ca, |value| {
            value["object"] = serde_json::json!({"schema": "dbo", "name": "item_names", "kind": "view"});
            value["native_sqlserver_edit"] = edit.clone();
        }),
    );
    check(
        EDIT_REVIEW,
        request(EDIT_REVIEW, port, &ca, |value| {
            value["source"].as_object_mut().unwrap().remove("read_only");
            value["object"] = serde_json::json!({"schema": "dbo", "name": "edits", "kind": "table"});
            value["native_sqlserver_edit"] = edit.clone();
        }),
    );
    check(EDIT_APPLY, edit_request(EDIT_REVIEW, port, &ca, "edits", &edit));
    let body = String::from_utf8(edit_request(EDIT_REVIEW, port, &ca, "edits", &edit)).unwrap();
    for odd in [
        body.replacen("\"key\":\"1\"", "\"key\":\"1\",\"key\":\"1\"", 1),
        body.replacen("\"after\":\"11\"", "\"after\":\"\\ud800\"", 1),
        body.replacen("\"engine\":\"sqlserver\"", "\"engine\":\"sqlserver\",\"mysql_session_time_zone\":\"+00:00\"", 1),
        body.replacen("\"engine\":\"sqlserver\"", "\"engine\":\"sqlserver\",\"path\":\"\"", 1),
        body.replacen("\"port\":", "\"port\":1e0,\"x\":", 1),
        format!("{body} "),
        format!("{body}{{}}"),
        format!("{} {}", body, " ".repeat(64 * 1024)),
        "[]".to_owned(),
        String::new(),
    ] {
        check(EDIT_REVIEW, odd.into_bytes());
    }
    assert!(denied >= 6, "{denied} requests reached the policy");
}

/// With a machine policy of the test build, edits reach the server: a review, its apply, a replay and the refusals
/// of a table that cannot be edited.
#[cfg(feature = "test-machine-policy")]
fn edits_apply(server: &Server) {
    let ca = server.ca("ca");
    let port = server.port;
    let policy = server.dir.path().join("machine-policy.json");
    let policy_text = serde_json::json!({
        "version": 2,
        "allowed_write_environments": ["staging"],
        "endpoints": [{"engine": "sqlserver", "host": "127.0.0.1", "port": port, "database": "app", "environment": "staging"}],
    });
    std::fs::write(&policy, policy_text.to_string()).unwrap();
    let policy = policy.to_str().unwrap().to_owned();
    let send = |operation: &str, table: &str, edit: &serde_json::Value| -> serde_json::Value {
        let body = edit_request(operation, port, &ca, table, edit);
        let env = [("DATAFLECT_TEST_MACHINE_POLICY", policy.as_str())];
        let outcome = run_timed(&rust_driver(), &["--native-protocol=32", operation], &body, true, None, &env).0;
        assert_eq!(outcome.code, Some(0), "{}", outcome.stdout);
        let line = outcome.stdout.lines().nth(1).unwrap_or_default();
        serde_json::from_str(line).unwrap_or_else(|_| panic!("{}", outcome.stdout))
    };
    let row_version = |table: &str, id: i64| -> String {
        let out = server
            .sql("app", &format!("SET NOCOUNT ON; SELECT 'rv=' + LOWER(CONVERT(varchar(16), CONVERT(binary(8), rv), 2)) FROM dbo.{table} WHERE id = {id}"))
            .unwrap();
        let version = out.lines().find_map(|line| line.trim().strip_prefix("rv=")).unwrap_or_default().to_owned();
        assert_eq!(version.len(), 16, "{out:?}");
        version
    };
    let cell = |sql: &str| -> String {
        let out = server.sql("app", &format!("SET NOCOUNT ON; SELECT 'v=' + {sql}")).unwrap();
        out.lines().find_map(|line| line.trim().strip_prefix("v=").map(str::to_owned)).unwrap_or_else(|| "NULL".into())
    };
    let issue = |reply: &serde_json::Value| reply["native_sqlserver_edit_issue"]["code"].as_str().unwrap_or_default().to_owned();

    // One integer cell: review, apply, then the same apply again is stale.
    let version = row_version("edits", 1);
    let mut edit = serde_json::json!({"environment": "staging", "key_column": "id", "column": "qty", "rowversion_column": "rv", "key": "1", "before": "10", "after": "11", "rowversion": version});
    let review = send(EDIT_REVIEW, "edits", &edit);
    let receipt = &review["native_sqlserver_edit"];
    assert_eq!(
        receipt["statement"], "UPDATE [dbo].[edits] SET [qty]=@value OUTPUT INSERTED.[id],INSERTED.[qty],INSERTED.[rv] WHERE [id]=@key AND [rv]=@rowversion",
        "{review}"
    );
    edit["digest"] = receipt["digest"].clone();
    let applied = send(EDIT_APPLY, "edits", &edit);
    assert_eq!(applied, serde_json::json!({"native_sqlserver_edit": {"applied": true}}));
    assert_eq!(cell("CONVERT(varchar(20), qty) FROM dbo.edits WHERE id = 1"), "11");
    assert_ne!(row_version("edits", 1), version);
    assert_eq!(issue(&send(EDIT_APPLY, "edits", &edit)), "stale");
    // A digest that is not the review's.
    let mut forged = edit.clone();
    forged["rowversion"] = row_version("edits", 1).into();
    forged["before"] = "11".into();
    forged["after"] = "12".into();
    forged["digest"] = "b".repeat(64).into();
    assert_eq!(issue(&send(EDIT_APPLY, "edits", &forged)), "stale");
    assert_eq!(cell("CONVERT(varchar(20), qty) FROM dbo.edits WHERE id = 1"), "11");

    // A batch of an integer, a text to NULL and a NULL decimal to a value.
    let version = row_version("edits", 1);
    let mut batch = serde_json::json!({"environment": "staging", "key_column": "id", "rowversion_column": "rv", "key": "1", "rowversion": version, "changes": [
        {"column": "qty", "before": "11", "after": "-5"},
        {"column": "note", "text_values": {"before": "eski", "after": "yeni <b>😀</b>"}},
        {"column": "price", "decimal_values": {"before": "1.50", "after": null}},
    ]});
    let review = send(EDIT_REVIEW, "edits", &batch);
    batch["digest"] = review["native_sqlserver_edit"]["digest"].clone();
    assert!(batch["digest"].is_string(), "{review}");
    assert_eq!(send(EDIT_APPLY, "edits", &batch), serde_json::json!({"native_sqlserver_edit": {"applied": true}}));
    assert_eq!(cell("CONVERT(varchar(20), qty) FROM dbo.edits WHERE id = 1"), "-5");
    assert_eq!(cell("CONVERT(varchar(80), CONVERT(varbinary(80), note), 2) FROM dbo.edits WHERE id = 1"), {
        "yeni <b>😀</b>".encode_utf16().flat_map(u16::to_le_bytes).map(|byte| format!("{byte:02X}")).collect::<String>()
    });
    assert_eq!(cell("ISNULL(CONVERT(varchar(20), price), 'NULL') FROM dbo.edits WHERE id = 1"), "NULL");

    // A NULL text to empty text, and an empty text is not NULL.
    let version = row_version("edits", 2);
    let mut text = serde_json::json!({"environment": "staging", "key_column": "id", "column": "note", "rowversion_column": "rv", "key": "2", "text_values": {"before": null, "after": ""}, "rowversion": version});
    let review = send(EDIT_REVIEW, "edits", &text);
    text["digest"] = review["native_sqlserver_edit"]["digest"].clone();
    assert_eq!(send(EDIT_APPLY, "edits", &text), serde_json::json!({"native_sqlserver_edit": {"applied": true}}));
    assert_eq!(cell("ISNULL(CONVERT(varchar(20), LEN(note)), 'NULL') FROM dbo.edits WHERE id = 2"), "0");
    let mut stale = text.clone();
    stale["rowversion"] = row_version("edits", 2).into();
    stale["text_values"] = serde_json::json!({"before": null, "after": "x"});
    stale.as_object_mut().unwrap().remove("digest");
    assert_eq!(issue(&send(EDIT_REVIEW, "edits", &stale)), "stale");

    // Refusals: another environment, a value that does not fit, a table with a trigger, one without UPDATE, a key
    // that is no primary key.
    let base = serde_json::json!({"environment": "staging", "key_column": "id", "column": "qty", "rowversion_column": "rv", "key": "1", "before": "1", "after": "2", "rowversion": row_version("edit_triggered", 1)});
    let mut development = base.clone();
    development["environment"] = "development".into();
    assert_eq!(send(EDIT_REVIEW, "edit_triggered", &development)["policy_denied"], true);
    assert_eq!(issue(&send(EDIT_REVIEW, "edit_triggered", &base)), "unsupported");
    let mut locked = base.clone();
    locked["rowversion"] = row_version("edit_locked", 1).into();
    assert_eq!(issue(&send(EDIT_REVIEW, "edit_locked", &locked)), "requires_review_privileges");
    let mut wide = edit.clone();
    wide.as_object_mut().unwrap().remove("digest");
    wide["rowversion"] = row_version("edits", 1).into();
    wide["before"] = "-5".into();
    wide["after"] = "3000000000".into();
    assert_eq!(issue(&send(EDIT_REVIEW, "edits", &wide)), "unsupported");
    let mut keyless = wide.clone();
    keyless["after"] = "6".into();
    keyless["key_column"] = "qty".into();
    keyless["column"] = "id".into();
    keyless["before"] = "1".into();
    keyless["key"] = "-5".into();
    assert_eq!(issue(&send(EDIT_REVIEW, "edits", &keyless)), "unsupported");
}

/// The file and row count of a complete export, without its frames.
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

fn exports_match(server: &Server) {
    let ca = server.ca("ca");
    let port = server.port;
    let go = reference();
    let export = |operation: &str, edit: &dyn Fn(&mut serde_json::Value)| -> (bool, String) {
        let body = request(operation, port, &ca, edit);
        let args = ["--native-protocol=32", operation];
        let want = run(&go, &args, &body, false);
        let have = run(&rust_driver(), &args, &body, true);
        // Frame boundaries may differ, and a failed export's partial frames are discarded: the status, and on
        // success the file and its row count, must match.
        let request = String::from_utf8_lossy(&body);
        assert_eq!(have.code, want.code, "request {request}: {}", have.stdout);
        let (want_file, have_file) = (deframe(&want.raw), deframe(&have.raw));
        assert_eq!(have_file.is_some(), want_file.is_some(), "request {request}");
        assert_eq!(have_file, want_file, "request {request}: the Rust export differs from the Go reference");
        (want.code == Some(0), want_file.map(|(file, _)| String::from_utf8_lossy(&file).into_owned()).unwrap_or_default())
    };
    let table = |name: &str| serde_json::json!({"schema": "dbo", "name": name, "kind": "table"});
    let mut exported = 0;
    for operation in ["native-export-csv", "native-export-jsonl"] {
        let relations = [
            ("paged", None),
            ("paged", Some(serde_json::json!({"sorts": [{"column": "label", "descending": true}], "filters": [{"column": "label", "value": "row 1"}]}))),
            ("paged", Some(serde_json::json!({"search": "ROW 11"}))),
            ("paged", Some(serde_json::json!({"page": 1}))),
            ("paged", Some(serde_json::json!({"filters": [{"column": "missing", "value": "x"}]}))),
            ("composite", None),
            ("keyless", None),
            ("hidden_key", None),
            ("code_pages", None),
            ("customers", None),
            ("orders", Some(serde_json::json!({"sorts": [{"column": "code"}]}))),
            ("kinds", None),
            ("formulas", None),
            ("oversized", None),
            ("missing", None),
        ];
        for (name, browse) in relations {
            let (ok, _) = export(operation, &|value| {
                value["object"] = table(name);
                if let Some(browse) = &browse {
                    value["browse"] = browse.clone();
                }
            });
            exported += usize::from(ok);
        }
        let statements = [
            "SELECT id, c_bigint, c_int, c_bit, c_decimal, c_numeric, c_money, c_smallmoney, c_float, c_real, c_date, c_time, c_datetime, c_smalldatetime, c_datetime2, c_dto, c_dto0, c_char, c_varchar, c_text, c_nchar, c_nvarchar, c_ntext, c_varcharmax, c_binary, c_varbinary, c_image, c_rowversion, c_guid FROM dbo.kinds ORDER BY id",
            "SELECT id, c_bigint, c_int, c_bit, c_decimal, c_numeric, c_money, c_smallmoney, c_float, c_real, c_date, c_time, c_datetime, c_smalldatetime, c_datetime2, c_dto, c_dto0, c_char, c_varchar, c_text, c_nchar, c_nvarchar, c_ntext, c_varcharmax, c_binary, c_varbinary, c_image, c_rowversion, c_guid FROM dbo.kinds WHERE id <> 4 ORDER BY id DESC",
            "SELECT * FROM dbo.code_pages",
            "SELECT * FROM dbo.formulas",
            "SELECT COUNT(*) AS total, COUNT_BIG(DISTINCT grp) AS groups FROM dbo.paged",
            "SELECT grp, COUNT(*) AS c FROM dbo.paged GROUP BY grp ORDER BY c DESC",
            "SELECT n FROM dbo.paged ORDER BY n OFFSET 3 ROWS FETCH NEXT 4 ROWS ONLY",
            "SELECT * FROM dbo.oversized",
            "SELECT n FROM dbo.paged WHERE n > {{floor}}",
            "DELETE FROM dbo.paged",
            "   ",
        ];
        for statement in statements {
            let (ok, _) = export(operation, &|value| value["sql"] = statement.into());
            exported += usize::from(ok);
        }
        export(operation, &|value| {
            value["sql"] = "SELECT n FROM dbo.paged WHERE n > {{floor}}".into();
            value["parameters"] = serde_json::json!({"floor": {"kind": "integer", "text": "100"}});
        });
        export(operation, &|value| {
            value["sql"] = "SELECT n FROM dbo.paged".into();
            value["object"] = table("paged");
        });
        export(operation, &|value| {
            value["object"] = serde_json::json!({"schema": "dbo", "name": "item_names", "kind": "view"});
        });
    }
    assert!(exported >= 26, "{exported} exports succeeded");
    let (ok, csv) = export("native-export-csv", &|value| {
        value["sql"] = "SELECT id, c_decimal, c_money, c_real, c_dto, c_varbinary, c_guid FROM dbo.kinds WHERE id <> 4 ORDER BY id".into();
    });
    assert!(ok && csv.contains("\\Bdeadbeef") && csv.contains("12.3400") && csv.contains("+03:00"), "{csv}");
    let (ok, jsonl) = export("native-export-jsonl", &|value| value["sql"] = "SELECT * FROM dbo.formulas".into());
    assert!(ok && jsonl.contains("\\u003cb\\u003e") && jsonl.contains("-5.25"), "{jsonl}");
}

fn structures_match(server: &Server) {
    let ca = server.ca("ca");
    let port = server.port;
    let run = |operation: &str, schema: &str, name: &str, kind: &str| {
        let body = request(operation, port, &ca, |value| value["object"] = serde_json::json!({"schema": schema, "name": name, "kind": kind}));
        compare(operation, &body, true).unwrap()
    };
    let customers = run("relation-structure", "dbo", "customers", "table");
    assert!(customers.contains("[dbo].[money_code]") && customers.contains("ix_customer_email") && customers.contains("CHECK"), "{customers}");
    let orders = run("object-relationships", "dbo", "orders", "table");
    assert!(orders.contains("fk_parent") && orders.contains("CASCADE"), "{orders}");
    for (schema, name, kind) in [
        ("dbo", "orders", "table"),
        ("dbo", "audit", "table"),
        ("dbo", "lonely", "table"),
        ("dbo", "heap", "table"),
        ("dbo", "kinds", "table"),
        ("dbo", "items", "table"),
        ("dbo", "partial", "table"),
        ("dbo", "secret", "table"),
        ("dbo", "hidden_key", "table"),
        ("dbo", "active_customers", "view"),
        ("dbo", "hidden_view", "view"),
        ("dbo", "item_names", "view"),
        ("dbo", "customers", "view"),
        ("dbo", "missing", "table"),
        ("şema", "Ürün", "table"),
        ("Sales Data", "Order] Lines", "table"),
        ("dbo", "customers", "index"),
        ("dbo", "", "table"),
    ] {
        run("relation-structure", schema, name, kind);
        run("object-relationships", schema, name, kind);
    }
    run("object-relationships", "dbo", "customers", "table");
    run("object-relationships", "dbo", "active_customers", "view");
    let view = run("relation-structure", "dbo", "active_customers", "view");
    assert!(view.contains("\"definition\""), "{view}");
    // With the database's definitions visible the relationships are complete.
    server.exec("app", "GRANT VIEW DEFINITION TO app;");
    for name in ["customers", "orders", "audit", "lonely"] {
        let snapshot = run("object-relationships", "dbo", name, "table");
        if name == "orders" {
            assert!(!snapshot.contains("relationships_limited"), "{snapshot}");
        }
        run("relation-structure", "dbo", name, "table");
    }
}

fn selects_match(server: &Server) {
    let ca = server.ca("ca");
    let port = server.port;
    let run = |operation: &str, sql: &str, parameters: Option<serde_json::Value>| {
        let body = request(operation, port, &ca, |value| {
            value["sql"] = sql.into();
            if let Some(parameters) = &parameters {
                value["parameters"] = parameters.clone();
            }
        });
        compare(operation, &body, true).unwrap()
    };
    let statements = [
        "SELECT * FROM dbo.paged",
        "select top 5 n, label from dbo.paged where n > 3 and label like N'row 1%' order by label desc",
        "SELECT p.n, p.grp FROM dbo.paged AS p WHERE (p.grp = 3 OR p.grp IN (1, NULL)) AND p.n BETWEEN 10 AND 90 ORDER BY p.n OFFSET 5 ROWS FETCH NEXT 7 ROWS ONLY",
        "SELECT n FROM dbo.paged WHERE n NOT BETWEEN 5 AND NULL ORDER BY n OFFSET 100 ROWS",
        "SELECT n FROM dbo.paged WHERE label = NULL",
        "SELECT n FROM dbo.paged WHERE label NOT LIKE 'row 1%' AND n <> 4 AND n != 5 AND n <= 20 AND n >= 2;",
        "SELECT COUNT(*) FROM dbo.paged",
        "SELECT COUNT_BIG(DISTINCT grp) AS groups, COUNT(label) AS labelled FROM dbo.paged WHERE n > 10",
        "SELECT grp, COUNT(*) AS rows_in FROM dbo.paged GROUP BY grp ORDER BY rows_in DESC",
        "SELECT grp, label, COUNT(*) FROM dbo.paged GROUP BY label, grp",
        "SELECT TOP (3) grp, COUNT(*) AS c FROM dbo.paged GROUP BY grp",
        "SELECT * FROM dbo.code_pages",
        "SELECT id, c_decimal, c_money, c_float, c_real, c_date, c_datetime2, c_dto, c_guid, c_varbinary, c_bit FROM dbo.kinds ORDER BY id",
        "SELECT id FROM dbo.kinds WHERE c_decimal BETWEEN -1.5 AND 1234.56 OR c_numeric = 99999",
        "SELECT id FROM dbo.kinds WHERE c_date = '2024-02-29' OR c_datetime2 > '2000-01-01T00:00:00.0000001'",
        "SELECT id FROM dbo.kinds WHERE c_guid = '6f9619ff-8b86-d011-b42d-00c04fc964ff' OR c_guid = '6F9619FF-8B86-D011-B42D-00C04FC964FF'",
        "SELECT id FROM dbo.kinds WHERE c_varchar LIKE '%é%' OR c_nvarchar = N'Merhaba dünya'",
        "SELECT id, c_text FROM dbo.kinds",
        "SELECT id FROM dbo.kinds ORDER BY c_text",
        "SELECT * FROM dbo.kinds",
        "SELECT * FROM dbo.keyless",
        "SELECT k, v FROM dbo.hidden_key",
        "SELECT v FROM dbo.hidden_key",
        "SELECT * FROM dbo.hidden_key",
        "SELECT id FROM dbo.secret",
        "SELECT id FROM dbo.item_names",
        "SELECT n FROM dbo.missing",
        "SELECT [Ürün].* FROM [şema].[Ürün] AS [Ürün]",
        "SELECT * FROM [Sales Data].[Order] Lines]",
        "DELETE FROM dbo.paged",
        "SELECT n FROM dbo.paged WHERE n = 'x'",
        "SELECT TOP 100001 n FROM dbo.paged",
        "SELECT n FROM dbo.paged OFFSET 1 ROWS",
        "SELECT a.n FROM dbo.paged AS b",
        "",
    ];
    let mut previews = 0;
    let mut plans = 0;
    for statement in statements {
        previews += usize::from(run("query", statement, None).contains("\"query_elapsed_ms\""));
        plans += usize::from(run("explain", statement, None).contains("Physical operator"));
    }
    // Most statements are read; the rest are refused as Go refuses them.
    assert!(previews >= 20 && plans >= 20, "{previews} previews, {plans} plans");
    let grouped = run("query", "SELECT grp, COUNT(*) AS rows_in FROM dbo.paged GROUP BY grp ORDER BY rows_in DESC", None);
    assert!(grouped.contains("\"rows_in\""), "{grouped}");
    let refused = run("query", "DELETE FROM dbo.paged", None);
    assert!(refused.contains("syntax_error"), "{refused}");
    let named = "SELECT n, label FROM dbo.paged WHERE n > {{floor}} AND label LIKE {{pattern}} ORDER BY n OFFSET {{skip}} ROWS FETCH NEXT {{take}} ROWS ONLY";
    let required = run("query", named, None);
    assert!(required.contains("required_parameters"), "{required}");
    for parameters in [
        serde_json::json!({"floor": {"kind": "integer", "text": "10"}, "pattern": {"kind": "text", "text": "row 2%"}, "skip": {"kind": "integer", "text": "1"}, "take": {"kind": "integer", "text": "3"}}),
        serde_json::json!({"floor": {"kind": "real", "text": "1.5"}, "pattern": {"kind": "text", "text": "row%"}, "skip": {"kind": "integer", "text": "0"}, "take": {"kind": "integer", "text": "2"}}),
        serde_json::json!({"floor": {"kind": "null"}, "pattern": {"kind": "null"}, "skip": {"kind": "integer", "text": "0"}, "take": {"kind": "integer", "text": "2"}}),
        serde_json::json!({"floor": {"kind": "integer", "text": "1"}, "pattern": {"kind": "text", "text": "x"}, "skip": {"kind": "integer", "text": "0"}, "take": {"kind": "integer", "text": "0"}}),
        serde_json::json!({"floor": {"kind": "integer", "text": "1"}, "pattern": {"kind": "text", "text": "x"}, "skip": {"kind": "real", "text": "1"}, "take": {"kind": "integer", "text": "2"}}),
        serde_json::json!({"floor": {"kind": "integer", "text": "1"}}),
        serde_json::json!({"floor": {"kind": "boolean", "text": "true"}, "pattern": {"kind": "text", "text": "x"}, "skip": {"kind": "integer", "text": "0"}, "take": {"kind": "integer", "text": "2"}}),
    ] {
        run("query", named, Some(parameters.clone()));
        run("explain", named, Some(parameters));
    }
    for (statement, parameters) in [
        (
            "SELECT id FROM dbo.kinds WHERE c_real = {{x}} OR c_float = {{y}} OR c_bit = {{z}}",
            serde_json::json!({"x": {"kind": "real", "text": "1.1"}, "y": {"kind": "real", "text": "1234567.5"}, "z": {"kind": "boolean", "text": "true"}}),
        ),
        (
            "SELECT id FROM dbo.kinds WHERE c_nvarchar IN ({{a}}, {{b}})",
            serde_json::json!({"a": {"kind": "text", "text": "Merhaba dünya"}, "b": {"kind": "text", "text": "x".repeat(4096)}}),
        ),
        (
            "SELECT id FROM dbo.kinds WHERE c_date BETWEEN {{low}} AND {{high}}",
            serde_json::json!({"low": {"kind": "text", "text": "0001-01-01"}, "high": {"kind": "text", "text": "2024-02-29"}}),
        ),
        ("SELECT n FROM dbo.paged", serde_json::json!({"x": {"kind": "integer", "text": "1"}})),
    ] {
        run("query", statement, Some(parameters.clone()));
        run("explain", statement, Some(parameters));
    }
    // Shapes Go refuses before reading them.
    let edits: [fn(&mut serde_json::Value); 4] = [
        |value| value["browse"] = serde_json::json!({"page": 0}),
        |value| value["parameters"] = serde_json::json!({}),
        |value| value["source"]["mysql_session_time_zone"] = "+00:00".into(),
        |value| value["sql"] = serde_json::Value::Null,
    ];
    for edit in edits {
        let body = request("query", port, &ca, |value| {
            value["sql"] = "SELECT n FROM dbo.paged".into();
            edit(value);
        });
        compare("query", &body, false).unwrap();
    }
}

fn browsing_matches(server: &Server) {
    let ca = server.ca("ca");
    let port = server.port;
    let open = |object: serde_json::Value, browse: Option<serde_json::Value>| {
        let body = request("open-object", port, &ca, |value| {
            value["object"] = object.clone();
            if let Some(browse) = &browse {
                value["browse"] = browse.clone();
            }
        });
        compare("open-object", &body, true).unwrap()
    };
    let table = |name: &str| serde_json::json!({"schema": "dbo", "name": name, "kind": "table"});
    let kinds = open(table("kinds"), None);
    assert!(kinds.contains("2024-02-29T13:45:56.1234567+03:00") && kinds.contains("\"hidden_columns\":"), "{kinds}");
    let pages = open(table("code_pages"), None);
    assert!(pages.contains("日本語") && pages.contains("Привет"), "{pages}");
    open(serde_json::json!({"schema": "dbo", "name": "item_names", "kind": "view"}), None);
    for name in ["keyless", "composite", "hidden_key", "items", "partial", "secret"] {
        open(table(name), None);
    }
    open(serde_json::json!({"schema": "şema", "name": "Ürün", "kind": "table"}), None);
    open(serde_json::json!({"schema": "Sales Data", "name": "Order] Lines", "kind": "table"}), None);
    for page in [0, 1, 2, 3] {
        open(table("paged"), Some(serde_json::json!({"page": page})));
    }
    let settings = [
        serde_json::json!({"sorts": [{"column": "label", "descending": true}]}),
        serde_json::json!({"sorts": [{"column": "grp"}, {"column": "label", "descending": true}], "page": 1}),
        serde_json::json!({"filters": [{"column": "label", "value": "row 1"}]}),
        serde_json::json!({"filters": [{"column": "grp", "value": "3"}, {"column": "label", "value": "1"}]}),
        serde_json::json!({"search": "ROW 11"}),
        serde_json::json!({"search": "nothing"}),
        serde_json::json!({"filters": [{"column": "missing", "value": "1"}]}),
        serde_json::json!({"filters": [{"column": "label", "value": ""}]}),
        serde_json::json!({"filters": [{"column": "label", "value": "x".repeat(257)}]}),
        serde_json::json!({"sorts": [{"column": "label"}, {"column": "label"}]}),
        serde_json::json!({"sorts": [{"column": "missing"}]}),
        serde_json::json!({"page": -1}),
        serde_json::json!({"page": 1000001}),
        serde_json::json!({"filters": [{"column": "n", "value": "1"}, {"column": "n", "value": "1"}, {"column": "n", "value": "1"}, {"column": "n", "value": "1"}, {"column": "n", "value": "1"}, {"column": "n", "value": "1"}]}),
        serde_json::json!({"search": "x".repeat(257)}),
    ];
    for browse in &settings {
        open(table("paged"), Some(browse.clone()));
    }
    for browse in [
        serde_json::json!({"sorts": [{"column": "c_text"}]}),
        serde_json::json!({"sorts": [{"column": "c_ntext"}]}),
        serde_json::json!({"sorts": [{"column": "c_dto", "descending": true}]}),
        serde_json::json!({"filters": [{"column": "c_varbinary", "value": "de"}]}),
        serde_json::json!({"filters": [{"column": "c_nvarchar", "value": "DÜNYA"}]}),
        serde_json::json!({"search": "café"}),
    ] {
        open(table("kinds"), Some(browse));
    }
    open(table("keyless"), Some(serde_json::json!({"filters": [{"column": "n", "value": "5"}]})));
    open(table("keyless"), Some(serde_json::json!({"page": 1})));
    // Objects that cannot be opened.
    for object in [
        serde_json::json!({"schema": "dbo", "name": "kinds", "kind": "view"}),
        serde_json::json!({"schema": "dbo", "name": "kinds", "kind": ""}),
        serde_json::json!({"schema": "dbo", "name": "missing", "kind": "table"}),
        serde_json::json!({"schema": "dbo", "name": "x".repeat(129), "kind": "table"}),
    ] {
        open(object, None);
    }
}

/// Sets the request's database.
fn database(name: &'static str) -> impl Fn(&mut serde_json::Value) {
    move |value| value["source"]["database"] = name.into()
}

fn catalogs_match(server: &Server) {
    let ca = server.ca("ca");
    let port = server.port;
    let check = |operation: &str, edit: &dyn Fn(&mut serde_json::Value), answer_here: bool| {
        let body = request(operation, port, &ca, edit);
        compare(operation, &body, answer_here).unwrap()
    };
    for name in ["app", "wide", "odd"] {
        for operation in ["objects", "native-schema-names", "sql-catalog"] {
            let reply = check(operation, &database(name), true);
            assert!(!reply.contains("native_read_issue") || name == "odd", "{name} {operation}: {reply}");
        }
    }
    let objects = check("objects", &|_| {}, true);
    assert!(objects.contains("Order] Lines") && objects.contains("Ürün") && objects.contains("item_names"), "{objects}");
    assert!(!objects.contains("secret") && objects.contains("partial"), "{objects}");
    assert!(check("objects", &database("wide"), true).contains("\"more_objects\":true"));
    assert!(check("sql-catalog", &database("wide"), true).contains("\"truncated\":true"));
    // The selected relation's columns first; an invalid selection is ignored.
    for object in [
        serde_json::json!({"schema": "şema", "name": "Ürün"}),
        serde_json::json!({"schema": "dbo", "name": "partial", "kind": "table"}),
        serde_json::json!({"schema": "dbo", "name": "bad\u{200b}"}),
        serde_json::json!({"schema": "", "name": ""}),
    ] {
        check("sql-catalog", &|value| value["object"] = object.clone(), true);
    }
    // Lookups: exact names only, with Go's refusals after connecting.
    for object in [
        serde_json::json!({"schema": "dbo", "name": "items"}),
        serde_json::json!({"schema": "DBO", "name": "ITEMS"}),
        serde_json::json!({"schema": "Sales Data", "name": "Order] Lines"}),
        serde_json::json!({"schema": "dbo", "name": "item_names"}),
        serde_json::json!({"schema": "dbo", "name": "secret"}),
        serde_json::json!({"schema": "dbo", "name": "missing"}),
        serde_json::json!({"schema": "dbo", "name": "items", "kind": "table"}),
        serde_json::json!({"schema": "", "name": "items"}),
        serde_json::json!({"schema": "dbo", "name": "x".repeat(129)}),
    ] {
        check("lookup-object", &|value| value["object"] = object.clone(), true);
    }
    // Searches, ignoring case; Go refuses paging, a schema, an empty or overlong text, and NUL.
    for search in [
        serde_json::json!({"query": "item"}),
        serde_json::json!({"query": "ITEM"}),
        serde_json::json!({"query": "ÜRÜN"}),
        serde_json::json!({"query": "sales data.order]"}),
        serde_json::json!({"query": "nothing"}),
        serde_json::json!({"query": "item", "schema": "dbo"}),
        serde_json::json!({"query": "item", "after": {"schema": "dbo", "name": "items"}}),
        serde_json::json!({"query": ""}),
        serde_json::json!({"query": "x".repeat(1025)}),
        serde_json::json!({"query": "a\u{0}b"}),
    ] {
        check("search-objects", &|value| value["object_search"] = search.clone(), true);
    }
    let wide = check(
        "search-objects",
        &|value| {
            value["source"]["database"] = "wide".into();
            value["object_search"] = serde_json::json!({"query": "t0"});
        },
        true,
    );
    assert!(wide.contains("\"more_objects\":true"), "{wide}");
    // A search without its input is left to Go.
    check("search-objects", &|_| {}, false);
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
        let go = reference();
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

/// The same table in each schema `{s}`: every kind of value the snapshot digests, a composite key whose text part
/// differs only in case, NULLs, Unicode outside the BMP, and code-page text in an explicit collation.
const DATA_FIXTURE: &str = "
CREATE TABLE {s}.t (id int NOT NULL, region nvarchar(10) NOT NULL, name nvarchar(40) NULL, latin varchar(20) COLLATE Latin1_General_CI_AS NULL,
  price decimal(12,4) NULL, cash money NULL, ratio float NULL, small real NULL, blob varbinary(max) NULL, fixed binary(4) NULL,
  made datetime2(7) NULL, day date NULL, clock time(3) NULL, at datetimeoffset(2) NULL, legacy datetime NULL, guid uniqueidentifier NULL,
  flag bit NULL, big bigint NULL, CONSTRAINT t_pk PRIMARY KEY (region, id));
INSERT INTO {s}.t VALUES
 (1, N'b', N'Ğüş 日本 😀', 'café', 12.5, 12.34, 1234567.5, 1.1, 0xDEADBEEF, 0x01020304, '2024-02-29 13:45:56.1234567', '2024-02-29',
  '13:45:56.5', '2024-02-29 13:45:56.12 +03:00', '2024-02-29 13:45:56.997', '6F9619FF-8B86-D011-B42D-00C04FC964FF', 1, -9223372036854775808),
 (2, N'a', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL),
 (3, N'B', N'', '', 0, -0.5, -2.5e-300, 0, 0x, 0x00000000, '0001-01-01', '9999-12-31', '00:00:00', '9999-12-31 23:59:59.99 +14:00',
  '1753-01-01', '00000000-0000-0000-0000-000000000000', 0, 9223372036854775807),
 (10, N'a', N'iki', 'x', -99999999.9999, 922337203685477.5807, 0, -3.4e38, 0x00, 0xFFFFFFFF, '2000-01-01 00:00:00.0000001', '2000-01-01',
  '23:59:59.999', '2000-01-01 00:00:00 +00:00', '2000-01-01', '11111111-2222-3333-4444-555555555555', 1, 0);
";

/// Tables a snapshot refuses, each for one reason.
const DATA_REFUSAL_FIXTURE: &str = "
CREATE TABLE dbo.ds_float_key (f float PRIMARY KEY, v int);
CREATE TABLE dbo.ds_surrogate (id int PRIMARY KEY, v nvarchar(5));
INSERT INTO dbo.ds_surrogate VALUES (1, NCHAR(55296));
CREATE TABLE dbo.ds_long (id int PRIMARY KEY, body nvarchar(max));
INSERT INTO dbo.ds_long VALUES (1, REPLICATE(CAST(N'y' AS nvarchar(max)), 1048577));
CREATE TABLE dbo.ds_long_text (id int PRIMARY KEY, body nvarchar(max));
INSERT INTO dbo.ds_long_text VALUES (1, REPLICATE(CAST(N'ğ' AS nvarchar(max)), 524289));
CREATE TABLE dbo.ds_many (id int PRIMARY KEY);
INSERT INTO dbo.ds_many SELECT TOP (10001) ROW_NUMBER() OVER (ORDER BY (SELECT 1)) FROM sys.all_objects AS a CROSS JOIN sys.all_objects AS b;
CREATE TABLE dbo.ds_masked (id int PRIMARY KEY, email nvarchar(40) MASKED WITH (FUNCTION = 'email()') NULL);
INSERT INTO dbo.ds_masked VALUES (1, N'someone@example.com');
CREATE TABLE dbo.ds_hidden_type (id int PRIMARY KEY, code dbo.hidden_code);
CREATE TABLE dbo.ds_hidden_type_key (code dbo.hidden_code PRIMARY KEY, v int);
CREATE TABLE dbo.ds_rowversion (id int PRIMARY KEY, rv rowversion);
INSERT INTO dbo.ds_rowversion (id) VALUES (1);
CREATE TABLE dbo.ds_exactly (id int PRIMARY KEY);
INSERT INTO dbo.ds_exactly SELECT TOP (10000) ROW_NUMBER() OVER (ORDER BY (SELECT 1)) FROM sys.all_objects AS a CROSS JOIN sys.all_objects AS b;
";

/// A data snapshot of `schema.name` in `database` as the app's login takes it, with the request changed by `edit`.
fn data_snapshot(server: &Server, database: &str, schema: &str, name: &str, edit: impl FnOnce(&mut serde_json::Value)) -> serde_json::Value {
    let body = request("native-data-snapshot", server.port, &server.ca("ca"), |value| {
        value["source"]["database"] = database.into();
        value["object"] = serde_json::json!({"schema": schema, "name": name, "kind": "table"});
        edit(value);
    });
    let outcome = run_timed(&rust_driver(), &["--native-protocol=32", "native-data-snapshot"], &body, true, None, &[]).0;
    assert_eq!(outcome.code, Some(0), "{}", outcome.stdout);
    serde_json::from_str(outcome.stdout.lines().nth(1).unwrap_or_default()).unwrap_or_else(|_| panic!("{}", outcome.stdout))
}

/// `nativeDataDigest`, as the app checks a key against its cells.
fn data_digest(kind: &str, payload: &[u8]) -> String {
    use sha2::Digest;
    let mut hash = sha2::Sha256::new();
    hash.update(b"codeyard-data-v1\0");
    hash.update(kind.as_bytes());
    hash.update([0]);
    hash.update(payload);
    hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The receipt as the app validates it: known kinds, a blob display exactly for binary columns, every key the digests
/// of its key cells (never NULL), unique keys in ascending order, and a revision on every row exactly when there is a
/// layout revision.
fn assert_valid_receipt(snapshot: &serde_json::Value) {
    let columns = snapshot["columns"].as_array().unwrap();
    let kinds = ["integer", "decimal", "float", "boolean", "text", "binary", "date", "time", "datetime", "timestamp", "uuid", "json"];
    let mut key_columns: Vec<(u64, usize)> = Vec::new();
    for (index, column) in columns.iter().enumerate() {
        assert!(kinds.contains(&column["kind"].as_str().unwrap()), "{column}");
        let ordinal = column["primary_key"].as_u64().unwrap();
        if ordinal > 0 {
            assert!(!matches!(column["kind"].as_str(), Some("float" | "json")), "{column}");
            key_columns.push((ordinal, index));
        }
    }
    key_columns.sort_unstable();
    assert!(!key_columns.is_empty() && key_columns.iter().map(|(ordinal, _)| *ordinal).eq(1..=key_columns.len() as u64), "{snapshot}");
    let layout = snapshot.get("layout_revision").is_some();
    let mut previous: Option<Vec<String>> = None;
    for row in snapshot["rows"].as_array().unwrap() {
        let cells = row["cells"].as_array().unwrap();
        assert_eq!(cells.len(), columns.len());
        assert_eq!(row.get("revision").is_some(), layout, "{row}");
        let key: Vec<String> = row["key"].as_array().unwrap().iter().map(|digest| digest.as_str().unwrap().to_owned()).collect();
        for (part, (_, column)) in key.iter().zip(&key_columns) {
            assert_eq!(*part, cells[*column]["digest"].as_str().unwrap(), "{row}");
            assert_ne!(cells[*column]["display"]["kind"], "null", "{row}");
        }
        for (cell, column) in cells.iter().zip(columns) {
            let blob = cell["display"]["kind"] == "blob";
            assert!(cell["display"]["kind"] == "null" || blob == (column["kind"] == "binary"), "{cell} {column}");
        }
        assert!(previous.as_ref().is_none_or(|previous| *previous < key), "{snapshot}");
        previous = Some(key);
    }
}

fn data_rows(snapshot: &serde_json::Value) -> &Vec<serde_json::Value> {
    snapshot["rows"].as_array().unwrap()
}

fn data_issue(reply: &serde_json::Value) -> &str {
    reply["native_data_issue"]["code"].as_str().unwrap_or_else(|| panic!("{reply}"))
}

fn data_snapshots_read_exact_rows(server: &Server) {
    let none = |_: &mut serde_json::Value| {};
    let a = data_snapshot(server, "app", "dsa", "t", none)["native_data_snapshot"].clone();
    let b = data_snapshot(server, "app", "dsb", "t", none)["native_data_snapshot"].clone();
    let copy = data_snapshot(server, "dscopy", "dsa", "t", none)["native_data_snapshot"].clone();
    for snapshot in [&a, &b, &copy] {
        assert_valid_receipt(snapshot);
        assert_eq!(data_rows(snapshot).len(), 4, "{snapshot}");
    }
    // A transfer may offer to delete rows of a table no foreign key refers to, as far as a login that sees every
    // foreign key tells: only a login with VIEW DEFINITION in the database (which earlier steps may have granted) is
    // offered it. A referenced table is checked with the transfers.
    for (database, snapshot) in [("app", &a), ("app", &b), ("dscopy", &copy)] {
        let views =
            "SET NOCOUNT ON; EXECUTE AS LOGIN = 'app'; SELECT 'v=' + CONVERT(varchar(1), HAS_PERMS_BY_NAME(NULL, 'DATABASE', 'VIEW DEFINITION')); REVERT;";
        let sees_every_key = server.sql(database, views).unwrap().contains("v=1");
        assert_eq!(snapshot["deletion_supported"], sees_every_key, "{database}: {snapshot}");
    }
    // The same rows in another schema or another database (with another default collation) are equal, cell for cell
    // and row for row; only the layout, which binds the table and the database, differs.
    assert_eq!((&a["columns"], &a["rows"]), (&b["columns"], &b["rows"]));
    assert_eq!((&a["columns"], &a["rows"]), (&copy["columns"], &copy["rows"]));
    let layouts = [&a, &b, &copy].map(|snapshot| snapshot["layout_revision"].as_str().unwrap().to_owned());
    assert!(layouts.iter().all(|layout| layout.len() == 64) && layouts[0] != layouts[1] && layouts[0] != layouts[2] && layouts[1] != layouts[2]);
    // Taken again, nothing changes.
    assert_eq!(data_snapshot(server, "app", "dsa", "t", none)["native_data_snapshot"], a);

    let columns: Vec<(String, String, String, u64)> = a["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|column| {
            let text = |field: &str| column[field].as_str().unwrap().to_owned();
            (text("name"), text("data_type"), text("kind"), column["primary_key"].as_u64().unwrap())
        })
        .collect();
    let spelled: Vec<(&str, &str, &str, u64)> =
        columns.iter().map(|(name, data_type, kind, key)| (name.as_str(), data_type.as_str(), kind.as_str(), *key)).collect();
    assert_eq!(
        spelled,
        [
            ("id", "int", "integer", 2),
            ("region", "nvarchar(10)", "text", 1),
            ("name", "nvarchar(40)", "text", 0),
            ("latin", "varchar(20)", "text", 0),
            ("price", "decimal(12,4)", "decimal", 0),
            ("cash", "money", "decimal", 0),
            ("ratio", "float", "float", 0),
            ("small", "real", "float", 0),
            ("blob", "varbinary(max)", "binary", 0),
            ("fixed", "binary(4)", "binary", 0),
            ("made", "datetime2(7)", "datetime", 0),
            ("day", "date", "date", 0),
            ("clock", "time(3)", "time", 0),
            ("at", "datetimeoffset(2)", "timestamp", 0),
            ("legacy", "datetime", "datetime", 0),
            ("guid", "uniqueidentifier", "uuid", 0),
            ("flag", "bit", "boolean", 0),
            ("big", "bigint", "integer", 0),
        ]
    );
    let row = |snapshot: &serde_json::Value, id: i64, region: &str| -> serde_json::Value {
        let key = vec![data_digest("text", region.as_bytes()), data_digest("integer", id.to_string().as_bytes())];
        data_rows(snapshot).iter().find(|row| row["key"] == serde_json::json!(key)).cloned().unwrap_or_else(|| panic!("({region}, {id}): {snapshot}"))
    };
    let digests =
        |row: &serde_json::Value| -> Vec<String> { row["cells"].as_array().unwrap().iter().map(|cell| cell["digest"].as_str().unwrap().to_owned()).collect() };
    // Exact canonical values: Unicode text, digits and power of ten, the bits of a float, ISO times without trailing
    // zeros, a datetimeoffset with its offset, lowercase GUIDs.
    let first = digests(&row(&a, 1, "b"));
    let want: [(&str, &[u8]); 18] = [
        ("integer", b"1"),
        ("text", b"b"),
        ("text", "Ğüş 日本 😀".as_bytes()),
        ("text", "café".as_bytes()),
        ("decimal", b"125e-1"),
        ("decimal", b"1234e-2"),
        ("float", &1234567.5f64.to_bits().to_be_bytes()),
        ("float", &f64::from(1.1f32).to_bits().to_be_bytes()),
        ("binary", &[0xDE, 0xAD, 0xBE, 0xEF]),
        ("binary", &[1, 2, 3, 4]),
        ("datetime", b"2024-02-29 13:45:56.1234567"),
        ("date", b"2024-02-29"),
        ("time", b"13:45:56.5"),
        ("timestamp", b"2024-02-29 13:45:56.12 +03:00"),
        ("datetime", b"2024-02-29 13:45:56.997"),
        ("uuid", b"6f9619ff-8b86-d011-b42d-00c04fc964ff"),
        ("boolean", b"true"),
        ("integer", b"-9223372036854775808"),
    ];
    for (index, (kind, payload)) in want.iter().enumerate() {
        assert_eq!(first[index], data_digest(kind, payload), "{}", columns[index].0);
    }
    let nulls = digests(&row(&a, 2, "a"));
    assert!(nulls[2..].iter().all(|digest| *digest == data_digest("null", &[])), "{nulls:?}");
    let empty = digests(&row(&a, 3, "B"));
    assert_eq!((&empty[2], &empty[3], &empty[8]), (&data_digest("text", b""), &data_digest("text", b""), &data_digest("binary", b"")));
    assert_eq!((&empty[10], &empty[13]), (&data_digest("datetime", b"0001-01-01 00:00:00"), &data_digest("timestamp", b"9999-12-31 23:59:59.99 +14:00")));
    // Displays: text cut as the other engines cut it, binary as a blob.
    let shown = row(&a, 1, "b");
    assert_eq!(shown["cells"][2]["display"], serde_json::json!({"kind": "text", "text": "Ğüş 日本 😀"}));
    assert_eq!(shown["cells"][7]["display"], serde_json::json!({"kind": "text", "text": "1.1"}));
    assert_eq!(shown["cells"][8]["display"]["kind"], "blob");

    // One changed value changes exactly that cell and that row's revision.
    server.exec("app", "UPDATE dsb.t SET price = 12.5001 WHERE id = 1 AND region = N'b';");
    let changed = data_snapshot(server, "app", "dsb", "t", none)["native_data_snapshot"].clone();
    assert_valid_receipt(&changed);
    assert_eq!(changed["layout_revision"], b["layout_revision"]);
    for (before, after) in data_rows(&b).iter().zip(data_rows(&changed)) {
        assert_eq!(before["key"], after["key"]);
        if before["key"] == row(&b, 1, "b")["key"] {
            assert_ne!(before["revision"], after["revision"]);
            let (old, new) = (digests(before), digests(after));
            let differing: Vec<usize> = (0..old.len()).filter(|&index| old[index] != new[index]).collect();
            assert_eq!(differing, [4]);
        } else {
            assert_eq!(before, after);
        }
    }
    // Trailing zeros of a decimal are not a change; DDL is a new layout.
    server.exec("app", "UPDATE dsb.t SET price = 12.50 WHERE id = 1 AND region = N'b';");
    assert_eq!(data_snapshot(server, "app", "dsb", "t", none)["native_data_snapshot"], b);
    server.exec("app", "ALTER TABLE dsb.t ADD extra int NULL; ALTER TABLE dsb.t DROP COLUMN extra;");
    let altered = data_snapshot(server, "app", "dsb", "t", none)["native_data_snapshot"].clone();
    assert_eq!(altered["rows"], b["rows"]);
    assert_ne!(altered["layout_revision"], b["layout_revision"]);

    // Refusals, as PostgreSQL and MySQL refuse: no key, a float key, a type without an exact digest, a value without
    // exact text, the limits, and tables the login cannot read in full.
    for (database, schema, name, code) in [
        ("app", "dbo", "keyless", "unsupported_key"),
        ("app", "dbo", "heap", "unsupported_key"),
        ("app", "dbo", "ds_float_key", "unsupported_key"),
        ("app", "dbo", "items", "unsupported_type"),
        ("app", "dbo", "kinds", "unsupported_type"),
        ("app", "dbo", "ds_surrogate", "unsupported_type"),
        ("dsjp", "dbo", "lossy", "unsupported_type"),
        ("app", "dbo", "ds_long", "limit"),
        ("app", "dbo", "ds_long_text", "limit"),
        ("app", "dbo", "ds_many", "limit"),
        ("app", "dbo", "secret", "target_unavailable"),
        ("app", "dbo", "ds_masked", "target_unavailable"),
        ("app", "dbo", "partial", "target_unavailable"),
        ("app", "dbo", "hidden_key", "target_unavailable"),
        ("app", "dbo", "history_items", "target_unavailable"),
        ("app", "dbo", "item_names", "target_unavailable"),
        ("app", "dbo", "missing", "target_unavailable"),
        ("dscopy", "dbo", "ungranted", "target_unavailable"),
    ] {
        assert_eq!(data_issue(&data_snapshot(server, database, schema, name, none)), code, "{database}.{schema}.{name}");
    }
    // Code-page text that survives its round trip is its Unicode text: 0x93FA967B is 日本 in code page 932.
    let japanese = data_snapshot(server, "dsjp", "dbo", "exact", none);
    assert_eq!(data_rows(&japanese["native_data_snapshot"])[0]["cells"][1]["digest"], data_digest("text", "日本".as_bytes()), "{japanese}");
    // An alias type is read as its base type and spelled by its name, as a key too.
    for (name, position) in [("ds_hidden_type", 1), ("ds_hidden_type_key", 0)] {
        let aliased = data_snapshot(server, "app", "dbo", name, none);
        let column = &aliased["native_data_snapshot"]["columns"][position];
        assert_eq!((&column["data_type"], &column["kind"]), (&"dbo.hidden_code".into(), &"integer".into()), "{aliased}");
    }
    // A rowversion is its stored bytes, a binary column.
    let versioned = data_snapshot(server, "app", "dbo", "ds_rowversion", none);
    assert_eq!(versioned["native_data_snapshot"]["columns"][1]["kind"], "binary", "{versioned}");
    assert_eq!(versioned["native_data_snapshot"]["rows"][0]["cells"][1]["display"]["kind"], "blob", "{versioned}");
    let exactly = data_snapshot(server, "app", "dbo", "ds_exactly", none);
    assert_eq!(data_rows(&exactly["native_data_snapshot"]).len(), 10_000);
    assert_valid_receipt(&exactly["native_data_snapshot"]);
    // A login without a user in the database cannot connect to it.
    let stranger = data_snapshot(server, "app", "dsa", "t", |value| {
        value["source"]["user"] = "other".into();
        value["source"]["password"] = "Other-Secret-1".into();
    });
    assert_eq!(data_issue(&stranger), "target_unavailable");
    // Only a read-only direct connection is read; a view is not a table.
    for edit in [
        (|value: &mut serde_json::Value| value["source"]["read_only"] = false.into()) as fn(&mut serde_json::Value),
        |value| value["source"]["ssh_bastion"] = "jump".into(),
        |value| value["object"]["kind"] = "view".into(),
    ] {
        assert_eq!(data_issue(&data_snapshot(server, "app", "dsa", "t", edit)), "invalid_request");
    }
}

/// Integer-keyed tables for scans and probes: boundary keys, a 1,500-row table that takes two pages, a composite key of
/// `tinyint` and `bigint`, and a text key that is refused.
const SCAN_FIXTURE: &str = "
CREATE TABLE sc.items (id int NOT NULL PRIMARY KEY, label nvarchar(40) NULL, price decimal(12,4) NULL);
INSERT INTO sc.items VALUES (-2147483648, N'low', 1.5), (2147483647, NULL, NULL), (0, N'zero', 0);
CREATE TABLE sc.many (id smallint NOT NULL PRIMARY KEY, v int NULL);
INSERT INTO sc.many SELECT TOP (1500) CAST(ROW_NUMBER() OVER (ORDER BY (SELECT 1)) AS smallint), 0
  FROM sys.all_objects AS a CROSS JOIN sys.all_objects AS b;
CREATE TABLE sc.tenants (tenant tinyint NOT NULL, id bigint NOT NULL, note varchar(20) NULL, CONSTRAINT sc_tenants_pk PRIMARY KEY (tenant, id));
INSERT INTO sc.tenants VALUES (0, -9223372036854775808, 'low'), (0, 5, NULL), (255, 6, 'high'), (255, 9223372036854775807, NULL);
CREATE TABLE sc.keyed_text (code nvarchar(10) NOT NULL PRIMARY KEY, v int NULL);
INSERT INTO sc.keyed_text VALUES (N'a', 1);
";

/// One scan request of `schema.name` in `database`, through the app's read-only login.
fn data_operation(server: &Server, operation: &str, database: &str, schema: &str, name: &str, field: &str, input: serde_json::Value) -> serde_json::Value {
    let body = request(operation, server.port, &server.ca("ca"), |value| {
        value["source"]["database"] = database.into();
        value["object"] = serde_json::json!({"schema": schema, "name": name, "kind": "table"});
        value[field] = input;
    });
    let outcome = run_timed(&rust_driver(), &["--native-protocol=32", operation], &body, true, None, &[]).0;
    assert_eq!(outcome.code, Some(0), "{}", outcome.stdout);
    serde_json::from_str(outcome.stdout.lines().nth(1).unwrap_or_default()).unwrap_or_else(|_| panic!("{}", outcome.stdout))
}

/// Every page of a scan in key order, as the app reads them: the keys, their revisions, the layout and the shape. Each
/// continued page must name the same shape and through key, and the scan must end.
struct Scanned {
    keys: Vec<serde_json::Value>,
    revisions: Vec<String>,
    layout: Option<String>,
    shape: String,
    pages: usize,
}

fn scan_all(server: &Server, database: &str, schema: &str, name: &str, limit: usize) -> Scanned {
    let mut scanned = Scanned { keys: Vec::new(), revisions: Vec::new(), layout: None, shape: String::new(), pages: 0 };
    let mut cursor: Option<(serde_json::Value, serde_json::Value)> = None;
    loop {
        let input = match &cursor {
            None => serde_json::json!({"limit": limit}),
            Some((after, through)) => serde_json::json!({"limit": limit, "after": after, "through": through, "shape": scanned.shape}),
        };
        let reply = data_operation(server, "native-data-scan", database, schema, name, "native_data_scan", input)["native_data_scan"].clone();
        assert!(reply.is_object(), "{reply}");
        scanned.pages += 1;
        assert!(scanned.pages < 100, "the scan never ends");
        if cursor.is_none() {
            scanned.shape = reply["shape"].as_str().unwrap().to_owned();
            scanned.layout = reply.get("layout_revision").map(|layout| layout.as_str().unwrap().to_owned());
        } else {
            assert_eq!(reply["shape"], scanned.shape, "{reply}");
            assert!(reply.get("layout_revision").is_none(), "{reply}");
        }
        let rows = reply["rows"].as_array().unwrap();
        assert!(rows.len() <= limit, "{reply}");
        for row in rows {
            scanned.keys.push(row["key"].clone());
            scanned.revisions.push(row["revision"].as_str().unwrap().to_owned());
        }
        if !reply["has_more"].as_bool().unwrap() {
            return scanned;
        }
        assert_eq!(rows.len(), limit, "{reply}");
        cursor = Some((rows.last().unwrap()["key"].clone(), reply["through"].clone()));
    }
}

fn data_scans_and_probes_read_exact_pages(server: &Server) {
    let none = |_: &mut serde_json::Value| {};
    let snapshot = data_snapshot(server, "app", "sc", "many", none)["native_data_snapshot"].clone();
    assert_valid_receipt(&snapshot);
    let whole = data_rows(&snapshot);
    assert_eq!(whole.len(), 1500, "{snapshot}");
    // The snapshot orders rows by key digest; the scan orders them by key. Each row is matched by its key digest.
    let revision_of = |id: i64| -> String {
        let digest = data_digest("integer", id.to_string().as_bytes());
        whole.iter().find(|row| row["key"][0] == digest.as_str()).unwrap_or_else(|| panic!("{id}: {snapshot}"))["revision"].as_str().unwrap().to_owned()
    };
    // Pages of 1,024 and of 300 rows each take the snapshot's keys and revisions, in key order, with its layout.
    for limit in [1024, 300] {
        let scanned = scan_all(server, "app", "sc", "many", limit);
        assert_eq!(scanned.keys.len(), whole.len(), "limit {limit}");
        assert_eq!(scanned.pages, whole.len().div_ceil(limit), "limit {limit}");
        assert_eq!(scanned.layout.as_deref(), snapshot["layout_revision"].as_str(), "limit {limit}");
        for (index, key) in scanned.keys.iter().enumerate() {
            let id = index as i64 + 1;
            assert_eq!(key, &serde_json::json!([id]), "limit {limit} row {index}");
            assert_eq!(scanned.revisions[index], revision_of(id), "limit {limit} row {id}");
        }
    }
    // Probes read the same revisions, and an absent key has none; the layout proof is the scan's.
    let layout = snapshot["layout_revision"].as_str().unwrap().to_owned();
    let probe = |keys: serde_json::Value| -> Vec<serde_json::Value> {
        let reply =
            data_operation(server, "native-data-probe", "app", "sc", "many", "native_data_probe", serde_json::json!({"layout_revision": layout, "keys": keys}));
        reply["native_data_probe"]["revisions"].as_array().unwrap().clone()
    };
    let known = |id: i64| serde_json::Value::from(revision_of(id));
    assert_eq!(probe(serde_json::json!([[5], [1500], [2000], [1]])), [known(5), known(1500), serde_json::Value::Null, known(1)]);

    // A changed row changes its revision only; a deleted row is absent to a probe, and the layout is unchanged.
    server.exec("app", "UPDATE sc.many SET v = 7 WHERE id = 700; DELETE FROM sc.many WHERE id = 1500;");
    let changed = scan_all(server, "app", "sc", "many", 1024);
    assert_eq!(changed.layout.as_deref(), Some(layout.as_str()));
    assert_eq!(changed.keys.len(), 1499);
    for (index, revision) in changed.revisions.iter().enumerate() {
        let id = index as i64 + 1;
        if id == 700 {
            assert_ne!(revision, &revision_of(700), "row 700 changed");
        } else {
            assert_eq!(revision, &revision_of(id), "row {id} is unchanged");
        }
    }
    assert_eq!(probe(serde_json::json!([[700], [1500]])), [serde_json::Value::from(changed.revisions[699].clone()), serde_json::Value::Null]);

    // Composite keys and boundary values, through pages of one row.
    let tenants = scan_all(server, "app", "sc", "tenants", 1);
    assert_eq!(
        tenants.keys,
        [
            serde_json::json!([0, -9223372036854775808i64]),
            serde_json::json!([0, 5]),
            serde_json::json!([255, 6]),
            serde_json::json!([255, 9223372036854775807i64])
        ]
    );
    assert_eq!(tenants.pages, 4);
    let items = scan_all(server, "app", "sc", "items", 1024);
    assert_eq!(items.keys, [serde_json::json!([-2147483648]), serde_json::json!([0]), serde_json::json!([2147483647])]);
    let tenant_probe = data_operation(
        server,
        "native-data-probe",
        "app",
        "sc",
        "tenants",
        "native_data_probe",
        serde_json::json!({"layout_revision": tenants.layout, "keys": [[255, 6], [0, 6]]}),
    );
    let revisions = tenant_probe["native_data_probe"]["revisions"].as_array().unwrap();
    assert_eq!((revisions[0].is_string(), revisions[1].is_null()), (true, true), "{tenant_probe}");
    assert_eq!(revisions[0], tenants.revisions[2]);

    // A stale layout or shape is refused, and a change of the table's columns is a new layout.
    server.exec("app", "ALTER TABLE sc.many ADD extra int NULL;");
    assert_eq!(
        data_issue(&data_operation(
            server,
            "native-data-probe",
            "app",
            "sc",
            "many",
            "native_data_probe",
            serde_json::json!({"layout_revision": layout, "keys": [[5]]})
        )),
        "stale"
    );
    let continued = serde_json::json!({"limit": 5, "after": [5], "through": [9], "shape": changed.shape});
    assert_eq!(data_issue(&data_operation(server, "native-data-scan", "app", "sc", "many", "native_data_scan", continued)), "stale");
    server.exec("app", "ALTER TABLE sc.many DROP COLUMN extra;");

    // Keys the scan refuses, as the snapshot refuses them, and a table of more rows than a snapshot holds, paged.
    for (schema, name, code) in [
        ("sc", "keyed_text", "unsupported_key"),
        ("dbo", "ds_hidden_type_key", "unsupported_key"),
        ("dbo", "ds_float_key", "unsupported_key"),
        ("dbo", "keyless", "unsupported_key"),
        ("dbo", "ds_masked", "target_unavailable"),
        ("dbo", "ds_long", "limit"),
    ] {
        let reply = data_operation(server, "native-data-scan", "app", schema, name, "native_data_scan", serde_json::json!({"limit": 10}));
        assert_eq!(data_issue(&reply), code, "{schema}.{name}");
    }
    let many = data_operation(server, "native-data-scan", "app", "dbo", "ds_many", "native_data_scan", serde_json::json!({"limit": 1024}));
    assert_eq!(many["native_data_scan"]["rows"].as_array().unwrap().len(), 1024, "{many}");
    assert_eq!(many["native_data_scan"]["has_more"], true, "{many}");
}

/// A table whose first scan page (1,024 rows and one more) another session can hold up at its last row.
const SCAN_CLAIM_FIXTURE: &str = "
CREATE TABLE sc.claim (id int NOT NULL PRIMARY KEY, v int NOT NULL);
INSERT INTO sc.claim SELECT TOP (3000) ROW_NUMBER() OVER (ORDER BY (SELECT 1)), 0 FROM sys.all_objects AS a CROSS JOIN sys.all_objects AS b;
";

/// A scan page claims exactly the key range it reads. The driver's scan runs in one request whose transaction ends
/// with its reply, so another session holds the transaction open: it locks the page's last row (the 1,025th, the one
/// more a page of 1,024 reads), waits until the scan waits for it, and then, while the scan's transaction is open with
/// the first 1,024 rows read, tries a row inside the range and one outside it without waiting. Then it lets the scan
/// finish, which must return its full page.
fn data_scans_claim_only_their_range(server: &Server) {
    let holder_batch = "SET NOCOUNT ON; SET XACT_ABORT OFF;
BEGIN TRAN;
UPDATE sc.claim SET v = v + 1 WHERE id = 1025;
DECLARE @deadline datetime2 = DATEADD(second, 60, SYSDATETIME());
WHILE NOT EXISTS (SELECT 1 FROM sys.dm_os_waiting_tasks WHERE blocking_session_id = @@SPID) AND SYSDATETIME() < @deadline WAITFOR DELAY '00:00:00.020';
DECLARE @scan int = (SELECT TOP (1) session_id FROM sys.dm_os_waiting_tasks WHERE blocking_session_id = @@SPID);
SET LOCK_TIMEOUT 0;
BEGIN TRY UPDATE sc.claim SET v = v + 1 WHERE id = 500; PRINT 'inside=written'; END TRY BEGIN CATCH PRINT 'inside=' + CONVERT(varchar(10), ERROR_NUMBER()); END CATCH;
BEGIN TRY UPDATE sc.claim SET v = v + 1 WHERE id = 2000; PRINT 'outside=written'; END TRY BEGIN CATCH PRINT 'outside=' + CONVERT(varchar(10), ERROR_NUMBER()); END CATCH;
DECLARE @keys int = (SELECT COUNT(*) FROM sys.dm_tran_locks AS l JOIN sys.partitions AS p ON p.hobt_id = l.resource_associated_entity_id
  WHERE l.request_session_id = @scan AND l.resource_type = 'KEY' AND l.request_status = 'GRANT' AND p.object_id = OBJECT_ID('sc.claim'));
DECLARE @table int = (SELECT COUNT(*) FROM sys.dm_tran_locks WHERE request_session_id = @scan AND resource_type = 'OBJECT'
  AND resource_associated_entity_id = OBJECT_ID('sc.claim') AND request_mode IN ('S', 'X', 'SIX', 'U'));
PRINT 'scan=' + ISNULL(CONVERT(varchar(10), @scan), 'none');
PRINT 'keys=' + CONVERT(varchar(10), @keys);
PRINT 'table=' + CONVERT(varchar(10), @table);
ROLLBACK;";
    let held = "SET NOCOUNT ON; SELECT 'n=' + CONVERT(varchar(5), COUNT(*)) FROM sys.dm_tran_locks AS l JOIN sys.partitions AS p
        ON p.hobt_id = l.resource_associated_entity_id WHERE l.resource_type = 'KEY' AND l.request_mode = 'X' AND p.object_id = OBJECT_ID('sc.claim')";
    let (page, report) = std::thread::scope(|scope| {
        let holder = scope.spawn(|| server.sql("app", holder_batch).unwrap_or_default());
        let deadline = Instant::now() + Duration::from_secs(30);
        while !server.sql("app", held).unwrap_or_default().contains("n=1") {
            assert!(Instant::now() < deadline, "the other session never locked the row");
            std::thread::sleep(Duration::from_millis(100));
        }
        let page = data_operation(server, "native-data-scan", "app", "sc", "claim", "native_data_scan", serde_json::json!({"limit": 1024}));
        (page, holder.join().unwrap())
    });
    let line = |name: &str| report.lines().find_map(|line| line.trim().strip_prefix(&format!("{name}=")).map(str::to_owned)).unwrap_or_default();
    assert_ne!(line("scan"), "none", "the scan never waited for the held row: {report}");
    // A writer inside the scanned range waits for the scan's transaction (1222: the lock request timed out at once).
    assert_eq!(line("inside"), "1222", "{report}");
    // A writer outside it is not held up: no lock escalation and no table lock.
    assert_eq!(line("outside"), "written", "{report}");
    assert_eq!(line("table"), "0", "{report}");
    let keys: usize = line("keys").parse().unwrap_or_default();
    assert!(keys >= 1024, "the scan held {keys} key locks: {report}");
    let rows = page["native_data_scan"]["rows"].as_array().unwrap_or_else(|| panic!("{page}"));
    assert_eq!(rows.len(), 1024, "{page}");
    assert_eq!(page["native_data_scan"]["has_more"], true, "{page}");
}

/// Two databases on one server, each with the same tables: a transfer reads `tfa` and writes `tfb`.
const TRANSFER_DATABASES: &str = "
IF DB_ID('tfa') IS NULL CREATE DATABASE tfa;
IF DB_ID('tfb') IS NULL CREATE DATABASE tfb;
";

const TRANSFER_TABLES: &str = "
CREATE USER app FOR LOGIN app;
GRANT VIEW DEFINITION TO app;
GRANT SELECT ON sys.sql_expression_dependencies TO app;
CREATE TABLE dbo.vals (id int NOT NULL PRIMARY KEY, name nvarchar(40) NULL, latin varchar(20) COLLATE Turkish_CI_AS NULL, price decimal(12,4) NULL,
  made datetime2(7) NULL, at datetimeoffset(2) NULL, ratio float NULL, small real NULL, guid uniqueidentifier NULL, blob varbinary(max) NULL,
  flag bit NULL, day date NULL, fixed char(4) COLLATE Turkish_CI_AS NULL);
CREATE TABLE dbo.auto (id int IDENTITY(1,1) NOT NULL PRIMARY KEY, note nvarchar(20) NULL);
CREATE TABLE dbo.auto_noalter (id int IDENTITY(1,1) NOT NULL PRIMARY KEY, note nvarchar(20) NULL);
CREATE TABLE dbo.locked (id int NOT NULL PRIMARY KEY, qty int NOT NULL);
CREATE TABLE dbo.stale (id int NOT NULL PRIMARY KEY, qty int NOT NULL);
CREATE TABLE dbo.paged (id bigint NOT NULL PRIMARY KEY, v nvarchar(10) NULL);
CREATE TABLE dbo.versioned (id int NOT NULL PRIMARY KEY, rv rowversion);
";

const TRANSFER_SOURCE: &str = "
ALTER ROLE db_datareader ADD MEMBER app;
CREATE TABLE dbo.collated (id int NOT NULL PRIMARY KEY, code varchar(10) COLLATE Turkish_CI_AS NULL);
CREATE TABLE dbo.scaled (id int NOT NULL PRIMARY KEY, amount decimal(10,2) NULL);
CREATE TABLE dbo.referenced (id int NOT NULL PRIMARY KEY);
INSERT INTO dbo.vals VALUES
 (1, N'Ğüş 日本 😀', CONVERT(varchar(20), N'ğışçö' COLLATE Turkish_CI_AS), 12.5, '2024-02-29 13:45:56.1234567', '2024-02-29 13:45:56.12 +03:00',
  0.1, 1.1, '6F9619FF-8B86-D011-B42D-00C04FC964FF', 0xDEADBEEF, 1, '2024-02-29', CONVERT(char(4), N'şğ' COLLATE Turkish_CI_AS)),
 (2, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL),
 (3, N'', '', -99999999.9999, '0001-01-01', '9999-12-31 23:59:59.99 +14:00', -2.5e-300, -3.4e38, '00000000-0000-0000-0000-000000000000', 0x, 0,
  '9999-12-31', 'ab'),
 (5, N'aynı', 'x', 1, '2000-01-01', '2000-01-01 00:00:00 +00:00', 1, 1, '11111111-2222-3333-4444-555555555555', 0x00, 1, '2000-01-01', 'x');
SET IDENTITY_INSERT dbo.auto ON; INSERT INTO dbo.auto (id, note) VALUES (1000, N'bin'); SET IDENTITY_INSERT dbo.auto OFF;
SET IDENTITY_INSERT dbo.auto_noalter ON; INSERT INTO dbo.auto_noalter (id, note) VALUES (7, N'yedi'); SET IDENTITY_INSERT dbo.auto_noalter OFF;
INSERT INTO dbo.locked VALUES (1, 1);
INSERT INTO dbo.stale VALUES (1, 1);
INSERT INTO dbo.paged SELECT TOP (20) ROW_NUMBER() OVER (ORDER BY (SELECT 1)), N'kaynak' FROM sys.all_objects;
INSERT INTO dbo.versioned (id) VALUES (1);
INSERT INTO dbo.collated VALUES (1, 'a');
INSERT INTO dbo.scaled VALUES (1, 1.5);
INSERT INTO dbo.referenced VALUES (1);
CREATE TABLE dbo.padded (id int NOT NULL PRIMARY KEY, b varbinary(10) NULL);
INSERT INTO dbo.padded VALUES (1, 0x0100), (2, 0x01);
";

const TRANSFER_TARGET: &str = "
CREATE TABLE dbo.collated (id int NOT NULL PRIMARY KEY, code varchar(10) COLLATE Latin1_General_CI_AS NULL);
CREATE TABLE dbo.scaled (id int NOT NULL PRIMARY KEY, amount decimal(10,3) NULL);
CREATE TABLE dbo.referenced (id int NOT NULL PRIMARY KEY);
CREATE TABLE dbo.referrer (id int NOT NULL PRIMARY KEY, parent int NULL REFERENCES dbo.referenced (id));
INSERT INTO dbo.vals (id, name, price) VALUES (3, N'eski', 1), (4, N'silinecek', 2);
INSERT INTO dbo.vals SELECT * FROM tfa.dbo.vals WHERE id = 5;
INSERT INTO dbo.paged SELECT TOP (10) ROW_NUMBER() OVER (ORDER BY (SELECT 1)), N'hedef' FROM sys.all_objects;
UPDATE dbo.paged SET v = N'kaynak' WHERE id <> 3;
GRANT SELECT, INSERT, UPDATE, DELETE ON dbo.vals TO app;
GRANT SELECT, INSERT, ALTER ON dbo.auto TO app;
GRANT SELECT, INSERT ON dbo.auto_noalter TO app;
GRANT SELECT, INSERT, UPDATE ON dbo.locked TO app;
GRANT SELECT, INSERT, UPDATE ON dbo.stale TO app;
GRANT SELECT, INSERT, UPDATE ON dbo.paged TO app;
GRANT SELECT, INSERT ON dbo.versioned TO app;
GRANT SELECT, INSERT ON dbo.collated TO app;
GRANT SELECT, INSERT ON dbo.scaled TO app;
GRANT SELECT, INSERT, DELETE ON dbo.referenced TO app;
SET ANSI_PADDING OFF;
CREATE TABLE dbo.padded (id int NOT NULL PRIMARY KEY, b varbinary(10) NULL);
SET ANSI_PADDING ON;
GRANT SELECT, INSERT ON dbo.padded TO app;
";

const TRANSFER: &str = "native-data-transfer";

/// A transfer of `rows` of `dbo.table` from `tfa` to `tfb`: the target read-only for a review and writable for an
/// apply, the source always read-only.
fn transfer_request(server: &Server, table: &str, review: bool, layouts: (&str, &str), rows: serde_json::Value) -> Vec<u8> {
    request(TRANSFER, server.port, &server.ca("ca"), |value| {
        let mut source = value["source"].clone();
        source["database"] = "tfa".into();
        value["source"]["database"] = "tfb".into();
        value["source"]["read_only"] = review.into();
        let object = serde_json::json!({"schema": "dbo", "name": table, "kind": "table"});
        value["object"] = object.clone();
        value["native_data_transfer"] = serde_json::json!({
            "source": source, "object": object, "environment": "staging", "source_layout": layouts.0, "target_layout": layouts.1,
            "rows": rows, "review": review,
        });
    })
}

/// The layout and each row's key digests and revision, by integer key, of a snapshot of `dbo.table` in `database`.
fn transfer_snapshot(server: &Server, database: &str, table: &str) -> (String, std::collections::HashMap<i64, (serde_json::Value, String)>) {
    let snapshot = data_snapshot(server, database, "dbo", table, |_| {})["native_data_snapshot"].clone();
    let layout = snapshot["layout_revision"].as_str().unwrap_or_else(|| panic!("{snapshot}")).to_owned();
    let columns = snapshot["columns"].as_array().unwrap();
    let id = columns.iter().position(|column| column["name"] == "id").unwrap();
    let rows = data_rows(&snapshot)
        .iter()
        .map(|row| {
            let text = row["cells"][id]["display"]["text"].as_str().unwrap();
            (text.parse::<i64>().unwrap(), (row["key"].clone(), row["revision"].as_str().unwrap().to_owned()))
        })
        .collect();
    (layout, rows)
}

/// A snapshot offers no deletion from a table another table refers to, and offers it from a table no foreign key
/// refers to.
fn snapshots_offer_deletions_only_without_inbound_foreign_keys(server: &Server) {
    let referenced = data_snapshot(server, "tfb", "dbo", "referenced", |_| {})["native_data_snapshot"].clone();
    assert_eq!(referenced["deletion_supported"], false, "{referenced}");
    let unreferenced = data_snapshot(server, "tfa", "dbo", "referenced", |_| {})["native_data_snapshot"].clone();
    assert_eq!(unreferenced["deletion_supported"], true, "{unreferenced}");
}

/// Without a machine policy a SQL Server transfer is refused before it connects, its review included.
fn transfers_need_the_machine_policy(server: &Server) {
    let digest = "a".repeat(64);
    let rows = serde_json::json!([{"signed_key": [1], "source_revision": digest}]);
    let closed = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    for review in [true, false] {
        for port in [server.port, closed] {
            let mut body: serde_json::Value = serde_json::from_slice(&transfer_request(server, "locked", review, (&digest, &digest), rows.clone())).unwrap();
            body["source"]["port"] = port.into();
            body["native_data_transfer"]["source"]["port"] = port.into();
            let outcome = run_timed(&rust_driver(), &["--native-protocol=32", TRANSFER], &serde_json::to_vec(&body).unwrap(), true, None, &[]).0;
            let reply: serde_json::Value = serde_json::from_str(outcome.stdout.lines().nth(1).unwrap_or_default()).unwrap_or_default();
            assert_eq!(reply["policy_denied"], true, "{}", outcome.stdout);
        }
    }
    let count = server.sql("tfb", "SET NOCOUNT ON; SELECT 'n=' + CONVERT(varchar(5), COUNT(*)) FROM dbo.locked").unwrap();
    assert!(count.contains("n=0"), "{count}");
}

#[cfg(feature = "test-machine-policy")]
fn transfers_apply(server: &Server) {
    let policy = server.dir.path().join("transfer-policy.json");
    let policy_text = serde_json::json!({
        "version": 2,
        "allowed_write_environments": ["staging"],
        "endpoints": [{"engine": "sqlserver", "host": "127.0.0.1", "port": server.port, "database": "tfb", "environment": "staging"}],
    });
    std::fs::write(&policy, policy_text.to_string()).unwrap();
    let policy = policy.to_str().unwrap().to_owned();
    let send = |table: &str, review: bool, layouts: (&str, &str), rows: serde_json::Value| -> serde_json::Value {
        let body = transfer_request(server, table, review, layouts, rows);
        let env = [("DATAFLECT_TEST_MACHINE_POLICY", policy.as_str())];
        let outcome = run_timed(&rust_driver(), &["--native-protocol=32", TRANSFER], &body, true, None, &env).0;
        assert_eq!(outcome.code, Some(0), "{}", outcome.stdout);
        serde_json::from_str(outcome.stdout.lines().nth(1).unwrap_or_default()).unwrap_or_else(|_| panic!("{}", outcome.stdout))
    };
    let issue = |reply: &serde_json::Value| reply["native_data_transfer_issue"]["code"].as_str().unwrap_or_else(|| panic!("{reply}")).to_owned();
    let cell = |sql: &str| -> String {
        let out = server.sql("tfb", &format!("SET NOCOUNT ON; SELECT 'v=' + {sql}")).unwrap();
        out.lines().find_map(|line| line.trim().strip_prefix("v=").map(str::to_owned)).unwrap_or_else(|| "NULL".into())
    };
    let count = |table: &str| cell(&format!("CONVERT(varchar(10), COUNT(*)) FROM dbo.{table}"));
    // A reviewed digest-key transfer from two snapshots: rows only in the source are inserted, a changed row updated
    // and a row only in the target deleted.
    let snapshots = |table: &str| (transfer_snapshot(server, "tfa", table), transfer_snapshot(server, "tfb", table));
    let ((source_layout, source), (target_layout, target)) = snapshots("vals");
    let layouts = (source_layout.as_str(), target_layout.as_str());
    let rows = serde_json::json!([
        {"key": source[&1].0, "source_revision": source[&1].1},
        {"key": source[&2].0, "source_revision": source[&2].1},
        {"key": source[&3].0, "source_revision": source[&3].1, "target_revision": target[&3].1},
        {"key": target[&4].0, "target_revision": target[&4].1},
    ]);
    let review = send("vals", true, layouts, rows.clone());
    let statements = review["native_data_transfer"]["statements"].as_array().unwrap_or_else(|| panic!("{review}"));
    assert_eq!(statements.len(), 4, "{review}");
    assert!(statements[0].as_str().unwrap().starts_with("INSERT INTO [dbo].[vals] ([id],[name],[latin],"), "{review}");
    assert!(statements[0].as_str().unwrap().contains("CONVERT(varchar(20),CONVERT(nvarchar(max),@p3) COLLATE Turkish_CI_AS)"), "{review}");
    assert!(statements[2].as_str().unwrap().starts_with("UPDATE [dbo].[vals] SET "), "{review}");
    assert_eq!(statements[3], "DELETE FROM [dbo].[vals] WHERE [id]=CONVERT(int,@k1)", "{review}");
    assert!(review["native_data_transfer"].get("identity_insert").is_none(), "{review}");
    assert_eq!(count("vals"), "3", "a review writes nothing");
    let applied = send("vals", false, layouts, rows);
    assert_eq!(applied["native_data_transfer"], serde_json::json!({"rows": 4}), "{applied}");
    // Every stored value is the source's, byte for byte, in the other database: Unicode, Turkish single-byte text,
    // decimals, dates, offsets, floats, a real, a GUID, binary, bits and NULLs.
    let same = "SET NOCOUNT ON; SELECT 'same=' + CONVERT(varchar(5), COUNT(*)) FROM tfa.dbo.vals AS a JOIN tfb.dbo.vals AS b ON b.id = a.id
        WHERE a.id IN (1, 2, 3, 5) AND EXISTS (SELECT CONVERT(varbinary(max), a.name), CONVERT(varbinary(max), a.latin), CONVERT(varbinary(max), a.price),
        CONVERT(varbinary(max), a.made), CONVERT(varbinary(max), a.at), CONVERT(varbinary(max), a.ratio), CONVERT(varbinary(max), a.small),
        CONVERT(varbinary(max), a.guid), a.blob, CONVERT(varbinary(max), a.flag), CONVERT(varbinary(max), a.day), CONVERT(varbinary(max), a.fixed)
        INTERSECT SELECT CONVERT(varbinary(max), b.name), CONVERT(varbinary(max), b.latin), CONVERT(varbinary(max), b.price),
        CONVERT(varbinary(max), b.made), CONVERT(varbinary(max), b.at), CONVERT(varbinary(max), b.ratio), CONVERT(varbinary(max), b.small),
        CONVERT(varbinary(max), b.guid), b.blob, CONVERT(varbinary(max), b.flag), CONVERT(varbinary(max), b.day), CONVERT(varbinary(max), b.fixed))";
    assert!(server.sql("master", same).unwrap().contains("same=4"));
    assert_eq!(cell("CONVERT(varchar(20), CONVERT(varbinary(20), latin), 2) FROM dbo.vals WHERE id = 1"), "F0FDFEE7F6");
    assert_eq!(cell("CONVERT(varchar(20), CONVERT(varbinary(20), fixed), 2) FROM dbo.vals WHERE id = 1"), "FEF02020");
    assert_eq!(cell("CONVERT(varchar(5), COUNT(*)) FROM dbo.vals WHERE id = 2 AND name IS NULL AND blob IS NULL AND ratio IS NULL"), "1");
    assert_eq!(cell("CONVERT(varchar(5), COUNT(*)) FROM dbo.vals WHERE id = 4"), "0");
    assert_eq!(count("vals"), "4");
    let (_, after) = transfer_snapshot(server, "tfb", "vals");
    for id in [1, 2, 3, 5] {
        assert_eq!(after[&id].1, source[&id].1, "row {id}");
    }

    // An identity key is inserted as the source has it, under IDENTITY_INSERT, which the review announces. The
    // target's identity counter moves to the inserted value, so the next generated key follows it.
    let ((source_layout, source), (target_layout, _)) = snapshots("auto");
    let rows = serde_json::json!([{"key": source[&1000].0, "source_revision": source[&1000].1}]);
    let review = send("auto", true, (&source_layout, &target_layout), rows.clone());
    assert_eq!(review["native_data_transfer"]["identity_insert"], true, "{review}");
    assert_eq!(
        review["native_data_transfer"]["statements"],
        serde_json::json!(["INSERT INTO [dbo].[auto] ([id],[note]) VALUES (CONVERT(int,@p1),CONVERT(nvarchar(20),@p2))"])
    );
    assert_eq!(send("auto", false, (&source_layout, &target_layout), rows)["native_data_transfer"]["rows"], 1);
    assert_eq!(cell("note FROM dbo.auto WHERE id = 1000"), "bin");
    assert_eq!(cell("CONVERT(varchar(20), IDENT_CURRENT('dbo.auto'))"), "1000");
    server.exec("tfb", "INSERT INTO dbo.auto (note) VALUES (N'sonraki');");
    assert_eq!(cell("CONVERT(varchar(20), id) FROM dbo.auto WHERE note = N'sonraki'"), "1001");
    // Without ALTER on the table the review refuses the identity insert.
    let ((source_layout, source), (target_layout, _)) = snapshots("auto_noalter");
    let rows = serde_json::json!([{"key": source[&7].0, "source_revision": source[&7].1}]);
    assert_eq!(issue(&send("auto_noalter", true, (&source_layout, &target_layout), rows)), "target_unavailable");

    // Columns of another collation or scale are refused; so are a rowversion and a table another table refers to.
    for table in ["collated", "scaled"] {
        let ((source_layout, source), (target_layout, _)) = snapshots(table);
        let rows = serde_json::json!([{"key": source[&1].0, "source_revision": source[&1].1}]);
        assert_eq!(issue(&send(table, true, (&source_layout, &target_layout), rows)), "incompatible", "{table}");
    }
    let ((source_layout, source), (target_layout, _)) = snapshots("versioned");
    let rows = serde_json::json!([{"key": source[&1].0, "source_revision": source[&1].1}]);
    assert_eq!(issue(&send("versioned", true, (&source_layout, &target_layout), rows)), "unsupported_target");
    let ((source_layout, source), (target_layout, _)) = snapshots("referenced");
    let rows = serde_json::json!([{"key": source[&1].0, "source_revision": source[&1].1}]);
    assert_eq!(issue(&send("referenced", true, (&source_layout, &target_layout), rows)), "unsupported_target");
    assert_eq!(count("collated"), "0");
    assert_eq!(count("referenced"), "0");

    // A source row changed after the review is a conflict, and nothing is written.
    let ((source_layout, source), (target_layout, _)) = snapshots("stale");
    let rows = serde_json::json!([{"key": source[&1].0, "source_revision": source[&1].1}]);
    assert_eq!(send("stale", true, (&source_layout, &target_layout), rows.clone())["native_data_transfer"]["rows"], 1);
    server.exec("tfa", "UPDATE dbo.stale SET qty = 2 WHERE id = 1;");
    assert_eq!(issue(&send("stale", false, (&source_layout, &target_layout), rows)), "conflict");
    assert_eq!(count("stale"), "0");

    // A target column created with ANSI_PADDING OFF declares the same varbinary(10), but drops the trailing zero bytes of
    // what it stores. Its declaration passes the review; the read-back after the write differs from the source, so the
    // transaction is rolled back and nothing is written. A value without trailing zeros is stored as it is.
    let ((source_layout, source), (target_layout, _)) = snapshots("padded");
    let padded = |id: i64| serde_json::json!([{"key": source[&id].0, "source_revision": source[&id].1}]);
    let statements = send("padded", true, (&source_layout, &target_layout), padded(1));
    assert_eq!(statements["native_data_transfer"]["rows"], 1, "{statements}");
    assert_eq!(issue(&send("padded", false, (&source_layout, &target_layout), padded(1))), "conflict");
    assert_eq!(count("padded"), "0");
    assert_eq!(send("padded", false, (&source_layout, &target_layout), padded(2))["native_data_transfer"]["rows"], 1);
    assert_eq!(cell("CONVERT(varchar(10), b, 1) FROM dbo.padded WHERE id = 2"), "0x01");
    assert_eq!(count("padded"), "1");

    // A target table another session holds cannot be locked within the lock timeout, and nothing is written.
    let ((source_layout, source), (target_layout, _)) = snapshots("locked");
    let rows = serde_json::json!([{"key": source[&1].0, "source_revision": source[&1].1}]);
    std::thread::scope(|scope| {
        let holder =
            scope.spawn(|| server.sql("tfb", "BEGIN TRAN; SELECT TOP (1) 1 FROM dbo.locked WITH (TABLOCKX, HOLDLOCK); WAITFOR DELAY '00:00:20'; ROLLBACK;"));
        let held = "SET NOCOUNT ON; SELECT 'n=' + CONVERT(varchar(5), COUNT(*)) FROM sys.dm_tran_locks
            WHERE resource_type = 'OBJECT' AND resource_associated_entity_id = OBJECT_ID('dbo.locked') AND request_mode = 'X'";
        let deadline = Instant::now() + Duration::from_secs(30);
        while !server.sql("tfb", held).unwrap_or_default().contains("n=1") {
            assert!(Instant::now() < deadline, "the other session never locked the table");
            std::thread::sleep(Duration::from_millis(200));
        }
        assert_eq!(issue(&send("locked", false, (&source_layout, &target_layout), rows.clone())), "target_unavailable");
        holder.join().unwrap();
    });
    assert_eq!(count("locked"), "0");
    assert_eq!(send("locked", false, (&source_layout, &target_layout), rows)["native_data_transfer"]["rows"], 1);
    assert_eq!(count("locked"), "1");

    // Integer keys from scan pages: an insert past the target's rows and an update, proved by the scans' layouts.
    let source_scan = scan_all_as(server, "tfa", "paged");
    let target_scan = scan_all_as(server, "tfb", "paged");
    let revision = |scanned: &Scanned, id: i64| scanned.revisions[scanned.keys.iter().position(|key| *key == serde_json::json!([id])).unwrap()].clone();
    let rows = serde_json::json!([
        {"signed_key": [11], "source_revision": revision(&source_scan, 11)},
        {"signed_key": [3], "source_revision": revision(&source_scan, 3), "target_revision": revision(&target_scan, 3)},
    ]);
    let layouts = (source_scan.layout.as_deref().unwrap(), target_scan.layout.as_deref().unwrap());
    let review = send("paged", true, layouts, rows.clone());
    assert_eq!(
        review["native_data_transfer"]["statements"],
        serde_json::json!([
            "INSERT INTO [dbo].[paged] ([id],[v]) VALUES (CONVERT(bigint,@p1),CONVERT(nvarchar(10),@p2))",
            "UPDATE [dbo].[paged] SET [v]=CONVERT(nvarchar(10),@p1) WHERE [id]=CONVERT(bigint,@k1)"
        ]),
        "{review}"
    );
    assert_eq!(send("paged", false, layouts, rows)["native_data_transfer"]["rows"], 2);
    assert_eq!(cell("CONVERT(varchar(5), COUNT(*)) FROM dbo.paged WHERE v = N'kaynak'"), "11");
    let after = scan_all_as(server, "tfb", "paged");
    assert_eq!(revision(&after, 11), revision(&source_scan, 11));
    assert_eq!(revision(&after, 3), revision(&source_scan, 3));
}

/// Every page of a scan of `dbo.table` in `database`.
#[cfg(feature = "test-machine-policy")]
fn scan_all_as(server: &Server, database: &str, table: &str) -> Scanned {
    scan_all(server, database, "dbo", table, 1024)
}
